use std::sync::{Arc, LazyLock};

use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, header};
use axum::middleware::Next;
use axum::response::{Json, Response};
use serde::Serialize;

use crate::auth::AppState;
use crate::endpoints::Scope;
use crate::tools::truncate_chars;

/// Authorization-server URL advertised to clients that reached us through the
/// global single-domain entry (allowlisted `X-Host`, see [`public_hosts`]).
/// Unset/empty = such requests keep advertising the running environment's OAuth
/// base URL (see [`crate::endpoints`]).
///
/// Deliberately kept out of [`crate::endpoints`]: this is the public edge
/// domain, whereas the environment's OAuth base is also this server's own
/// upstream, so conflating them would reroute our upstream calls through the
/// public edge.
fn global_oauth_url() -> Option<String> {
    std::env::var("LONGBRIDGE_GLOBAL_OAUTH_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Hostnames that may be asserted via the edge-injected `X-Host` header
/// (comma-separated env `LONGBRIDGE_PUBLIC_HOSTS`). Unset/empty = the `X-Host`
/// path is disabled entirely and behavior is unchanged.
///
/// The allowlist is what makes `X-Host` trustworthy: the DC ingress rewrites
/// `Host`/`X-Forwarded-Host` to the origin hostname but passes custom headers
/// through — from the edge *and* from anyone hitting the origin directly.
/// Without the gate, a direct caller could make the 401 challenge / RFC 9728
/// metadata advertise an attacker-controlled domain.
fn public_hosts() -> Vec<String> {
    std::env::var("LONGBRIDGE_PUBLIC_HOSTS")
        .map(|v| {
            v.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Registrable domains whose subdomains may be asserted via `X-Forwarded-Host`.
/// Longbridge's own gateways set that header when they route a public path
/// (e.g. `openapi.longbridge.cn/mcp`) to this server; some ingresses also pass
/// a client-supplied value through untouched, so anything outside these
/// domains is ignored rather than echoed into OAuth metadata.
const TRUSTED_FORWARDED_DOMAINS: &[&str] = &[
    "longbridge.com",
    "longbridge.cn",
    "longbridge.xyz",
    "longbridge-staging.com",
    "longportapp.com",
    "longportapp.cn",
];

/// Built-in [`TRUSTED_FORWARDED_DOMAINS`] plus any extra domains from the
/// comma-separated env `LONGBRIDGE_TRUSTED_FORWARDED_DOMAINS`.
fn trusted_forwarded_domains() -> Vec<String> {
    let mut domains: Vec<String> = TRUSTED_FORWARDED_DOMAINS
        .iter()
        .map(|d| d.to_string())
        .collect();
    if let Ok(extra) = std::env::var("LONGBRIDGE_TRUSTED_FORWARDED_DOMAINS") {
        domains.extend(
            extra
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        );
    }
    domains
}

/// `Vary` value for responses whose content depends on the request's host
/// headers (see [`public_url_from_headers`]).
const HOST_DEPENDENT_VARY: &str = "Host, X-Host, X-Forwarded-Host, X-Forwarded-Proto";

/// Longest header value echoed into a warning; the headers are
/// caller-controlled on unauthenticated requests.
pub(crate) const MAX_LOGGED_HEADER_CHARS: usize = 100;

/// Headers for responses built from [`public_url_from_headers`]: never cache
/// them, and if a cache does, key it on the headers the URL came from.
pub(crate) const HOST_DEPENDENT_HEADERS: [(HeaderName, &str); 2] = [
    (header::CACHE_CONTROL, "no-store"),
    (header::VARY, HOST_DEPENDENT_VARY),
];

/// Middleware adding [`HOST_DEPENDENT_HEADERS`] to every response.
pub(crate) async fn host_dependent_headers(req: Request, next: Next) -> Response {
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    for (name, value) in HOST_DEPENDENT_HEADERS {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

/// A syntactically valid `host[:port]` authority taken from a request header.
struct HostAuthority<'a> {
    /// The full value as received, safe to place after `scheme://`.
    authority: &'a str,
    /// Lowercased hostname without port or trailing dot (IPv6 keeps brackets).
    name: String,
}

/// Parses `value` as `hostname[:port]` (or `[ipv6][:port]`) and nothing else.
///
/// Anything that could change how the URL built from it is parsed — a path,
/// userinfo, query, fragment, whitespace, backslash or any other character
/// outside the hostname alphabet — makes the whole value invalid.
fn parse_host_authority(value: &str) -> Option<HostAuthority<'_>> {
    if value.is_empty() || value.len() > 255 {
        return None;
    }
    let (name, port) = if let Some(rest) = value.strip_prefix('[') {
        let (inner, after) = rest.split_once(']')?;
        let valid_ipv6 = !inner.is_empty()
            && inner.contains(':')
            && inner
                .chars()
                .all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.');
        if !valid_ipv6 {
            return None;
        }
        let port = match after {
            "" => None,
            _ => Some(after.strip_prefix(':')?),
        };
        (&value[..inner.len() + 2], port)
    } else {
        match value.split_once(':') {
            Some((name, port)) => (name, Some(port)),
            None => (value, None),
        }
    };
    if let Some(port) = port {
        let valid_port = !port.is_empty()
            && port.len() <= 5
            && port.chars().all(|c| c.is_ascii_digit())
            && port.parse::<u32>().is_ok_and(|p| p <= 65535);
        if !valid_port {
            return None;
        }
    }
    if !name.starts_with('[') {
        let trimmed = name.strip_suffix('.').unwrap_or(name);
        let valid_name = !trimmed.is_empty()
            && trimmed.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            });
        if !valid_name {
            return None;
        }
    }
    Some(HostAuthority {
        authority: value,
        name: name.trim_end_matches('.').to_ascii_lowercase(),
    })
}

/// Whether `name` (a lowercased hostname from [`parse_host_authority`]) is
/// one of `domains` or a subdomain of one on a label boundary.
fn is_trusted_domain(name: &str, domains: &[String]) -> bool {
    domains.iter().any(|domain| {
        let domain = domain.trim_end_matches('.').to_ascii_lowercase();
        !domain.is_empty()
            && (name == domain
                || name
                    .strip_suffix(domain.as_str())
                    .is_some_and(|prefix| prefix.ends_with('.')))
    })
}

/// The scheme from `X-Forwarded-Proto`: its first comma-separated value when
/// that is `http` or `https` (any case), otherwise `fallback`.
fn forwarded_scheme(headers: &HeaderMap, fallback: &'static str) -> &'static str {
    let first = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(str::trim);
    match first {
        Some(p) if p.eq_ignore_ascii_case("https") => "https",
        Some(p) if p.eq_ignore_ascii_case("http") => "http",
        Some(p) => {
            tracing::warn!(
                x_forwarded_proto = %truncate_chars(p, MAX_LOGGED_HEADER_CHARS),
                "ignoring X-Forwarded-Proto that is not http or https"
            );
            fallback
        }
        None => fallback,
    }
}

/// Public URL resolved for a request, plus whether the host was asserted
/// through the global single-domain entry (allowlisted `X-Host`).
pub(crate) struct PublicUrl {
    /// `scheme://host` to echo in the 401 challenge and RFC 9728 metadata.
    pub url: String,
    /// True when the host came from an allowlisted `X-Host`; switches the
    /// advertised authorization server to [`global_oauth_url`].
    pub via_global_entry: bool,
}

/// Derives the public `scheme://host` a request should be answered with.
///
/// Header priority for the host:
///   1. `X-Host` — injected by the global edge (Lambda@Edge) with the single
///      public domain (e.g. `mcp-global.longbridge.xyz`); only honoured when it
///      matches the `LONGBRIDGE_PUBLIC_HOSTS` allowlist. Needed because the DC
///      ingress rewrites `Host`/`X-Forwarded-Host` back to the origin hostname,
///      while custom headers pass through untouched.
///   2. `X-Forwarded-Host` — set by the reverse proxy to the external hostname
///      (e.g. `openapi.longbridge.xyz` when the proxy rewrites the Host); only
///      honoured inside [`TRUSTED_FORWARDED_DOMAINS`] (plus
///      `LONGBRIDGE_TRUSTED_FORWARDED_DOMAINS`), since an ingress that passes
///      the header through would otherwise let any caller pick the advertised
///      issuer and token endpoint.
///   3. `Host` — the hostname the client actually connected to (correct for
///      direct connections; may be the internal backend host behind a proxy).
///   4. Falls back to `fallback` (`--base-url`) when all are absent.
///
/// Every host value must parse as a bare `hostname[:port]`: a malformed
/// `X-Forwarded-Host` is ignored like an untrusted one, and a malformed `Host`
/// makes the result `fallback`.
///
/// Scheme priority: `X-Forwarded-Proto` (only `http`/`https`) → scheme of
/// `--base-url`.
pub(crate) fn public_url_from_headers(headers: &HeaderMap, fallback: &str) -> PublicUrl {
    resolve_public_url(
        headers,
        fallback,
        &public_hosts(),
        &trusted_forwarded_domains(),
    )
}

fn resolve_public_url(
    headers: &HeaderMap,
    fallback: &str,
    allowed_x_hosts: &[String],
    trusted_forwarded_domains: &[String],
) -> PublicUrl {
    // Prefer the proxy-set header; fall back to the scheme in --base-url so
    // that local HTTP deployments without a reverse proxy still return "http".
    let fallback_scheme = if fallback.starts_with("https://") {
        "https"
    } else {
        "http"
    };
    let scheme = forwarded_scheme(headers, fallback_scheme);
    let configured = || PublicUrl {
        url: fallback.to_string(),
        via_global_entry: false,
    };

    let x_host = headers
        .get("x-host")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|h| !h.is_empty());
    if let Some(raw) = x_host
        && allowed_x_hosts.iter().any(|a| a.eq_ignore_ascii_case(raw))
    {
        match parse_host_authority(raw) {
            Some(host) => {
                return PublicUrl {
                    url: format!("{scheme}://{}", host.authority),
                    via_global_entry: true,
                };
            }
            // Only reachable when LONGBRIDGE_PUBLIC_HOSTS itself holds a
            // non-host entry, which would otherwise disable the global entry
            // silently.
            None => tracing::warn!(
                x_host = %truncate_chars(raw, MAX_LOGGED_HEADER_CHARS),
                "allowlisted X-Host is not a valid host; check LONGBRIDGE_PUBLIC_HOSTS"
            ),
        }
    }

    // A value that is not visible ASCII is kept (as a non-host placeholder)
    // so it counts as malformed rather than absent.
    let forwarded_host = headers
        .get("x-forwarded-host")
        .map(|v| v.to_str().unwrap_or("\u{fffd}").trim())
        .filter(|h| !h.is_empty());
    if let Some(raw) = forwarded_host {
        match parse_host_authority(raw) {
            Some(host) if is_trusted_domain(&host.name, trusted_forwarded_domains) => {
                return PublicUrl {
                    url: format!("{scheme}://{}", host.authority),
                    via_global_entry: false,
                };
            }
            // A legitimate gateway on a new domain lands here too; the fix is
            // to add it to LONGBRIDGE_TRUSTED_FORWARDED_DOMAINS.
            Some(_) => tracing::warn!(
                x_forwarded_host = %truncate_chars(raw, MAX_LOGGED_HEADER_CHARS),
                "ignoring X-Forwarded-Host outside trusted domains; using Host"
            ),
            // E.g. a proxy chain's comma list; Host still names this entry.
            None => tracing::warn!(
                x_forwarded_host = %truncate_chars(raw, MAX_LOGGED_HEADER_CHARS),
                "ignoring malformed X-Forwarded-Host; using Host"
            ),
        }
    }

    let Some(host) = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|h| !h.is_empty())
    else {
        return configured();
    };
    let Some(host) = parse_host_authority(host) else {
        tracing::warn!(
            host = %truncate_chars(host, MAX_LOGGED_HEADER_CHARS),
            "malformed Host header; using the configured base URL"
        );
        return configured();
    };
    PublicUrl {
        url: format!("{scheme}://{}", host.authority),
        via_global_entry: false,
    }
}

#[derive(Serialize)]
pub(crate) struct ProtectedResourceMetadata {
    resource: String,
    authorization_servers: Vec<String>,
    scopes_supported: Vec<String>,
}

/// OAuth scopes advertised by this server. The concepts live in
/// [`crate::endpoints::Scope`]; the numeric ids the authorization server
/// expects are environment-specific and resolved there.
const SCOPES_SUPPORTED: &[Scope] = crate::endpoints::SCOPES;
const V2_SCOPES_SUPPORTED: &[Scope] = crate::endpoints::V2_SCOPES;

/// Picks the authorization server to advertise: requests that came through the
/// global single-domain entry get [`global_oauth_url`] (when configured) so the
/// whole OAuth bootstrap stays on the global domains; everything else keeps the
/// running environment's OAuth base URL.
pub(crate) fn select_authorization_server(
    via_global_entry: bool,
    global: Option<String>,
    fallback: String,
) -> String {
    match (via_global_entry, global) {
        (true, Some(url)) => url,
        _ => fallback,
    }
}

fn build_resource_metadata(
    authorization_server: String,
    resource: String,
    scopes_supported: &[Scope],
) -> ProtectedResourceMetadata {
    ProtectedResourceMetadata {
        resource,
        authorization_servers: vec![authorization_server],
        scopes_supported: crate::endpoints::scope_ids(scopes_supported),
    }
}

pub async fn protected_resource_metadata(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Json<ProtectedResourceMetadata> {
    let public = public_url_from_headers(&headers, &state.base_url);
    Json(build_resource_metadata(
        public.url.clone(),
        public.url,
        SCOPES_SUPPORTED,
    ))
}

/// Protected-resource metadata for the restricted `/v2` endpoint (RFC 9728
/// resource-specific document at `/.well-known/oauth-protected-resource/v2`).
///
/// The `resource` identifier is the `/v2` URL. Scopes stay aligned with the
/// authorization server metadata instead of advertising an endpoint marker.
/// Scope 11 is intentionally excluded because `/v2` must not request trade
/// execution permissions.
pub async fn protected_resource_metadata_v2(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Json<ProtectedResourceMetadata> {
    let public = public_url_from_headers(&headers, &state.base_url);
    let resource = format!("{}/v2", public.url);
    Json(build_resource_metadata(
        public.url,
        resource,
        V2_SCOPES_SUPPORTED,
    ))
}

/// Longbridge OAuth upstream selected for this public entry point.
pub(crate) fn oauth_upstream_url(via_global_entry: bool) -> String {
    select_authorization_server(
        via_global_entry,
        global_oauth_url(),
        crate::endpoints::oauth_url(),
    )
}

/// RFC 8414 metadata for the minimal OAuth facade hosted by this MCP server.
/// Registration remains a direct Longbridge endpoint. Authorization is a
/// same-origin redirect to Longbridge so the endpoint shares the issuer's
/// origin, which clients enforcing issuer binding (e.g. Codex) require. Token
/// exchange and revocation return through this server so it can attach
/// Longbridge's private DC routing header.
///
/// The `issuer` is derived from request headers, so it must stay stable per
/// public entry point: Codex binds refresh tokens to the issuer and forces a
/// fresh login when it changes (e.g. after a Host-forwarding or
/// `LONGBRIDGE_PUBLIC_HOSTS` change).
#[derive(Serialize)]
pub(crate) struct AuthorizationServerMetadata {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    revocation_endpoint: String,
    registration_endpoint: String,
    jwks_uri: String,
    scopes_supported: Vec<String>,
    response_types_supported: Vec<&'static str>,
    grant_types_supported: Vec<&'static str>,
    token_endpoint_auth_methods_supported: Vec<&'static str>,
    code_challenge_methods_supported: Vec<&'static str>,
}

fn build_authorization_server_metadata(
    issuer: String,
    upstream: String,
) -> AuthorizationServerMetadata {
    let issuer = issuer.trim_end_matches('/');
    let upstream = upstream.trim_end_matches('/');
    AuthorizationServerMetadata {
        issuer: issuer.to_string(),
        authorization_endpoint: format!("{issuer}/oauth2/authorize"),
        token_endpoint: format!("{issuer}/oauth2/token"),
        revocation_endpoint: format!("{issuer}/oauth2/revoke"),
        registration_endpoint: format!("{upstream}/oauth2/register"),
        jwks_uri: format!("{upstream}/.well-known/jwks.json"),
        scopes_supported: crate::endpoints::scope_ids(SCOPES_SUPPORTED),
        response_types_supported: vec!["code"],
        grant_types_supported: vec!["authorization_code", "refresh_token"],
        token_endpoint_auth_methods_supported: vec!["none"],
        code_challenge_methods_supported: vec!["S256", "plain"],
    }
}

/// Serve the MCP OAuth facade's RFC 8414 authorization-server metadata.
pub async fn authorization_server_metadata(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Json<AuthorizationServerMetadata> {
    let public = public_url_from_headers(&headers, &state.base_url);
    let upstream = oauth_upstream_url(public.via_global_entry);
    Json(build_authorization_server_metadata(public.url, upstream))
}

#[derive(Serialize)]
struct ServerInfoCard {
    name: &'static str,
    version: &'static str,
}

#[derive(Serialize)]
struct AuthCard {
    required: bool,
    schemes: Vec<&'static str>,
}

#[derive(Serialize)]
pub(crate) struct ServerCard {
    #[serde(rename = "serverInfo")]
    server_info: ServerInfoCard,
    authentication: AuthCard,
    tools: Vec<rmcp::model::Tool>,
}

static SERVER_CARD: LazyLock<ServerCard> = LazyLock::new(|| ServerCard {
    server_info: ServerInfoCard {
        name: "Longbridge MCP",
        version: env!("CARGO_PKG_VERSION"),
    },
    authentication: AuthCard {
        required: true,
        schemes: vec!["oauth2"],
    },
    tools: crate::tools::list_tools(),
});

/// Static MCP server card served at `/.well-known/mcp/server-card.json`.
///
/// Lets MCP directory scanners discover server metadata and the
/// full tool list without performing the authenticated `tools/list` probe.
/// Declaring `authentication.schemes = ["oauth2"]` signals that the client
/// should follow the RFC 9728 protected-resource-metadata flow rather than
/// attempting Dynamic Client Registration directly.
pub async fn server_card() -> Json<&'static ServerCard> {
    Json(&*SERVER_CARD)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::capture_logs;

    const BASE: &str = "https://localhost:8000";

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                axum::http::HeaderName::try_from(*k).expect("valid header name"),
                v.parse().expect("valid header value"),
            );
        }
        h
    }

    fn allow(hosts: &[&str]) -> Vec<String> {
        hosts.iter().map(|s| s.to_string()).collect()
    }

    fn trusted() -> Vec<String> {
        allow(TRUSTED_FORWARDED_DOMAINS)
    }

    fn is_trusted_forwarded_host(host: &str, domains: &[String]) -> bool {
        parse_host_authority(host).is_some_and(|h| is_trusted_domain(&h.name, domains))
    }

    #[test]
    fn x_host_in_allowlist_wins_over_rewritten_host() {
        // Mirrors the production chain: the DC ingress has rewritten Host/XFH
        // back to the origin hostname; only the edge-injected X-Host still
        // carries the global single domain.
        let h = headers(&[
            ("x-host", "mcp-global.longbridge.xyz"),
            ("x-forwarded-host", "mcp.longbridge.xyz"),
            ("host", "mcp.longbridge.xyz"),
            ("x-forwarded-proto", "https"),
        ]);
        let got = resolve_public_url(&h, BASE, &allow(&["mcp-global.longbridge.xyz"]), &trusted());
        assert_eq!(got.url, "https://mcp-global.longbridge.xyz");
        assert!(got.via_global_entry);
    }

    #[test]
    fn x_host_not_in_allowlist_is_ignored() {
        // A forged X-Host on a direct-to-origin request must not change the
        // echoed domain.
        let h = headers(&[
            ("x-host", "evil.example.com"),
            ("host", "mcp.longbridge.xyz"),
            ("x-forwarded-proto", "https"),
        ]);
        let got = resolve_public_url(&h, BASE, &allow(&["mcp-global.longbridge.xyz"]), &trusted());
        assert_eq!(got.url, "https://mcp.longbridge.xyz");
        assert!(!got.via_global_entry);
    }

    #[test]
    fn x_host_disabled_when_allowlist_empty() {
        // LONGBRIDGE_PUBLIC_HOSTS unset = the feature is off entirely and
        // behavior matches the previous release.
        let h = headers(&[
            ("x-host", "mcp-global.longbridge.xyz"),
            ("host", "mcp.longbridge.xyz"),
            ("x-forwarded-proto", "https"),
        ]);
        let got = resolve_public_url(&h, BASE, &[], &trusted());
        assert_eq!(got.url, "https://mcp.longbridge.xyz");
        assert!(!got.via_global_entry);
    }

    #[test]
    fn x_host_match_is_case_insensitive() {
        let h = headers(&[
            ("x-host", "MCP-Global.Longbridge.XYZ"),
            ("host", "mcp.longbridge.xyz"),
            ("x-forwarded-proto", "https"),
        ]);
        let got = resolve_public_url(&h, BASE, &allow(&["mcp-global.longbridge.xyz"]), &trusted());
        assert_eq!(got.url, "https://MCP-Global.Longbridge.XYZ");
        assert!(got.via_global_entry);
    }

    #[test]
    fn falls_back_to_xfh_then_host_then_base_url() {
        let allowlist = allow(&["mcp-global.longbridge.xyz"]);

        let xfh = headers(&[
            ("x-forwarded-host", "openapi.longbridge.xyz"),
            ("host", "backend.internal"),
        ]);
        let got = resolve_public_url(&xfh, BASE, &allowlist, &trusted());
        assert_eq!(got.url, "https://openapi.longbridge.xyz");
        assert!(!got.via_global_entry);

        let host_only = headers(&[("host", "backend.internal")]);
        assert_eq!(
            resolve_public_url(&host_only, BASE, &allowlist, &trusted()).url,
            "https://backend.internal"
        );

        let empty = headers(&[]);
        assert_eq!(
            resolve_public_url(&empty, BASE, &allowlist, &trusted()).url,
            BASE
        );
    }

    #[test]
    fn untrusted_x_forwarded_host_falls_back_to_host() {
        // Mirrors the mainland ingress, which passes a client-supplied XFH
        // through: a forged value must not become the advertised issuer.
        for forged in [
            "evil.example",
            "longbridge.cn.evil.example",
            "evillongbridge.cn",
        ] {
            let h = headers(&[
                ("x-forwarded-host", forged),
                ("host", "mcp.longbridge.cn"),
                ("x-forwarded-proto", "https"),
            ]);
            let got = resolve_public_url(&h, BASE, &[], &trusted());
            assert_eq!(got.url, "https://mcp.longbridge.cn", "forged XFH {forged}");
        }
    }

    /// End-to-end through the metadata handler: a forged `X-Forwarded-Host`
    /// must not reach any advertised OAuth endpoint, including the
    /// authorization endpoint users type their credentials into.
    #[tokio::test]
    async fn forged_forwarded_host_never_reaches_oauth_metadata() {
        let h = headers(&[
            ("x-forwarded-host", "evil.example"),
            ("host", "mcp.longbridge.cn"),
            ("x-forwarded-proto", "https"),
        ]);
        let state = Arc::new(AppState {
            base_url: BASE.to_string(),
        });
        let Json(metadata) = authorization_server_metadata(State(state), h).await;

        assert_eq!(metadata.issuer, "https://mcp.longbridge.cn");
        for endpoint in [
            &metadata.issuer,
            &metadata.authorization_endpoint,
            &metadata.token_endpoint,
            &metadata.revocation_endpoint,
            &metadata.registration_endpoint,
            &metadata.jwks_uri,
        ] {
            assert!(
                !endpoint.contains("evil.example"),
                "forged host leaked into {endpoint}"
            );
        }
    }

    #[test]
    fn malformed_forwarded_host_falls_back_to_host() {
        for forged in [
            "attacker.example/.longbridge.cn",
            "attacker.example#.longbridge.cn",
            "attacker.example?.longbridge.cn",
            "user@mcp.longbridge.cn",
            "attacker.example\\.longbridge.cn",
            "attacker.example .longbridge.cn",
            "mcp.longbridge.cn/path",
            "mcp.longbridge.cn:99999",
            "mcp.longbridge.cn:",
            "mcp.longbridge.cn, attacker.example",
            "mcp..longbridge.cn",
        ] {
            let h = headers(&[
                ("x-forwarded-host", forged),
                ("host", "mcp.longbridge.cn"),
                ("x-forwarded-proto", "https"),
            ]);
            let got = resolve_public_url(&h, BASE, &[], &trusted());
            assert_eq!(
                got.url, "https://mcp.longbridge.cn",
                "malformed XFH {forged:?}"
            );
            assert!(!got.via_global_entry);

            // Without a usable Host, only the configured URL remains.
            let h = headers(&[("x-forwarded-host", forged), ("x-forwarded-proto", "https")]);
            assert_eq!(
                resolve_public_url(&h, BASE, &[], &trusted()).url,
                BASE,
                "malformed XFH {forged:?} without Host"
            );
        }
    }

    /// A proxy chain's comma list in `X-Forwarded-Host` keeps the entry the
    /// client connected to rather than switching to the configured URL.
    #[test]
    fn comma_listed_forwarded_host_keeps_the_host_entry() {
        let h = headers(&[
            (
                "x-forwarded-host",
                "openapi.longbridge.com, mcp-ingress.internal",
            ),
            ("host", "mcp.longbridge.com"),
            ("x-forwarded-proto", "https"),
        ]);
        assert_eq!(
            resolve_public_url(&h, "http://localhost:8000", &[], &trusted()).url,
            "https://mcp.longbridge.com"
        );
    }

    #[tokio::test]
    async fn allowlisted_but_malformed_x_host_is_ignored_with_a_warning() {
        let bad = "mcp-global.longbridge.xyz/x";
        let h = headers(&[
            ("x-host", bad),
            ("host", "mcp.longbridge.xyz"),
            ("x-forwarded-proto", "https"),
        ]);
        let allowlist = allow(&[bad]);
        let (got, logged) =
            capture_logs(|| async { resolve_public_url(&h, BASE, &allowlist, &trusted()) }).await;
        assert_eq!(got.url, "https://mcp.longbridge.xyz");
        assert!(!got.via_global_entry);
        assert!(
            logged.contains("WARN") && logged.contains("allowlisted X-Host is not a valid host"),
            "{logged}"
        );
    }

    #[tokio::test]
    async fn logged_header_values_are_truncated() {
        let long = format!("{}.example", "a".repeat(5000));
        let malformed = format!("{long}/x");
        let h = headers(&[
            ("x-forwarded-host", malformed.as_str()),
            ("host", "mcp.longbridge.cn"),
            ("x-forwarded-proto", malformed.as_str()),
        ]);
        let (got, logged) =
            capture_logs(|| async { resolve_public_url(&h, BASE, &[], &trusted()) }).await;
        assert_eq!(got.url, "https://mcp.longbridge.cn");
        assert!(
            logged.contains("ignoring malformed X-Forwarded-Host"),
            "{logged}"
        );
        assert!(logged.contains("X-Forwarded-Proto"), "{logged}");
        assert!(
            !logged.contains(&"a".repeat(MAX_LOGGED_HEADER_CHARS + 1)),
            "{logged}"
        );
    }

    #[test]
    fn malformed_host_header_uses_configured_base_url() {
        for forged in ["attacker.example/#", "a@b", "a b", "a<b>"] {
            let h = headers(&[("host", forged), ("x-forwarded-proto", "https")]);
            assert_eq!(
                resolve_public_url(&h, BASE, &[], &trusted()).url,
                BASE,
                "malformed Host {forged:?}"
            );
        }
    }

    #[test]
    fn invalid_forwarded_proto_uses_configured_scheme() {
        for proto in [
            "https://attacker.example/#",
            "javascript",
            "ftp",
            "https:",
            "",
        ] {
            let h = headers(&[("host", "mcp.longbridge.cn"), ("x-forwarded-proto", proto)]);
            assert_eq!(
                resolve_public_url(&h, "http://localhost:8000", &[], &trusted()).url,
                "http://mcp.longbridge.cn",
                "proto {proto:?}"
            );
            assert_eq!(
                resolve_public_url(&h, BASE, &[], &trusted()).url,
                "https://mcp.longbridge.cn",
                "proto {proto:?}"
            );
        }
        for (proto, expected) in [
            ("HTTPS", "https"),
            ("Http", "http"),
            ("https, http", "https"),
            (" http ,https", "http"),
        ] {
            let h = headers(&[("host", "mcp.longbridge.cn"), ("x-forwarded-proto", proto)]);
            assert_eq!(
                resolve_public_url(&h, BASE, &[], &trusted()).url,
                format!("{expected}://mcp.longbridge.cn"),
                "proto {proto:?}"
            );
        }
    }

    #[test]
    fn legitimate_forwarded_subdomains_are_still_honoured() {
        for host in [
            "x.longbridge.cn",
            "openapi.longbridge.cn",
            "a.b.longbridge.com:8443",
            "longbridge.xyz",
        ] {
            let h = headers(&[
                ("x-forwarded-host", host),
                ("host", "backend.internal"),
                ("x-forwarded-proto", "https"),
            ]);
            assert_eq!(
                resolve_public_url(&h, BASE, &[], &trusted()).url,
                format!("https://{host}")
            );
        }
        let h = headers(&[
            ("x-forwarded-host", "evil-longbridge.cn"),
            ("host", "mcp.longbridge.cn"),
            ("x-forwarded-proto", "https"),
        ]);
        assert_eq!(
            resolve_public_url(&h, BASE, &[], &trusted()).url,
            "https://mcp.longbridge.cn"
        );
    }

    #[test]
    fn host_authority_parsing() {
        for valid in [
            "localhost",
            "127.0.0.1:8000",
            "mcp.longbridge.com.",
            "[::1]",
            "[::1]:8000",
            "a-b.example:65535",
        ] {
            assert!(parse_host_authority(valid).is_some(), "{valid}");
        }
        for invalid in [
            "",
            "a/b",
            "a@b",
            "a#b",
            "a?b",
            "a\\b",
            "a b",
            "a\tb",
            "-a.example",
            "a.example:0x1",
            "[::1",
            "[::1]x",
            "[zz::1]",
            "a:1:2",
            "\u{fffd}",
        ] {
            assert!(parse_host_authority(invalid).is_none(), "{invalid:?}");
        }
        assert_eq!(
            parse_host_authority("MCP.Longbridge.CN.:443")
                .expect("valid host")
                .name,
            "mcp.longbridge.cn"
        );
    }

    /// End-to-end through the metadata handler: malformed host or scheme
    /// headers leave only configured values in the advertised endpoints.
    #[tokio::test]
    async fn malformed_forwarding_headers_never_reach_oauth_metadata() {
        let h = headers(&[
            ("x-forwarded-host", "attacker.example/.longbridge.cn"),
            ("host", "mcp.longbridge.cn"),
            ("x-forwarded-proto", "https://attacker.example/#"),
        ]);
        let state = Arc::new(AppState {
            base_url: BASE.to_string(),
        });
        let Json(metadata) = authorization_server_metadata(State(state.clone()), h).await;
        assert_eq!(metadata.issuer, "https://mcp.longbridge.cn");
        assert_eq!(
            metadata.authorization_endpoint,
            "https://mcp.longbridge.cn/oauth2/authorize"
        );

        let h = headers(&[
            ("host", "mcp.longbridge.cn"),
            ("x-forwarded-proto", "https://attacker.example/#"),
        ]);
        let Json(metadata) = authorization_server_metadata(State(state), h).await;
        assert_eq!(metadata.issuer, "https://mcp.longbridge.cn");
        assert!(!metadata.token_endpoint.contains("attacker"));
    }

    #[test]
    fn trusted_forwarded_host_matching() {
        let domains = trusted();
        for host in [
            "openapi.longbridge.cn",
            "OpenAPI.Longbridge.COM",
            "longbridge.xyz",
            "mcp.longportapp.com:443",
            "mcp.longbridge.com.",
        ] {
            assert!(is_trusted_forwarded_host(host, &domains), "{host}");
        }
        for host in ["evil.example", "longbridge.com.evil", "xlongbridge.com", ""] {
            assert!(!is_trusted_forwarded_host(host, &domains), "{host}");
        }
        assert!(is_trusted_forwarded_host(
            "mcp.partner.example",
            &allow(&["partner.example"])
        ));
    }

    #[test]
    fn scheme_prefers_x_forwarded_proto_then_base_url_scheme() {
        let allowlist = allow(&["mcp-global.longbridge.xyz"]);
        let h = headers(&[
            ("x-host", "mcp-global.longbridge.xyz"),
            ("x-forwarded-proto", "http"),
        ]);
        assert_eq!(
            resolve_public_url(&h, BASE, &allowlist, &trusted()).url,
            "http://mcp-global.longbridge.xyz"
        );

        let no_proto = headers(&[("x-host", "mcp-global.longbridge.xyz")]);
        assert_eq!(
            resolve_public_url(&no_proto, "http://localhost:8000", &allowlist, &trusted()).url,
            "http://mcp-global.longbridge.xyz"
        );
    }

    #[test]
    fn authorization_server_selection_matrix() {
        let global = || Some("https://openapi-global.longbridge.xyz".to_string());
        let fallback = || {
            crate::endpoints::Environment::Canary
                .oauth_url()
                .to_string()
        };

        // Global entry + configured → advertise the global AS.
        assert_eq!(
            select_authorization_server(true, global(), fallback()),
            "https://openapi-global.longbridge.xyz"
        );
        // Global entry but LONGBRIDGE_GLOBAL_OAUTH_URL unset → keep the default.
        assert_eq!(
            select_authorization_server(true, None, fallback()),
            fallback()
        );
        // Direct-to-origin (not the global entry) → always the default,
        // existing clients see no change.
        assert_eq!(
            select_authorization_server(false, global(), fallback()),
            fallback()
        );
    }

    #[test]
    fn oauth_facade_keeps_authorize_on_issuer_origin() {
        let metadata = build_authorization_server_metadata(
            "https://mcp.longbridge.com/".to_string(),
            "https://openapi.longbridge.com/".to_string(),
        );

        assert_eq!(metadata.issuer, "https://mcp.longbridge.com");
        assert_eq!(
            metadata.authorization_endpoint,
            "https://mcp.longbridge.com/oauth2/authorize"
        );
        assert_eq!(
            metadata.registration_endpoint,
            "https://openapi.longbridge.com/oauth2/register"
        );
        assert_eq!(
            metadata.token_endpoint,
            "https://mcp.longbridge.com/oauth2/token"
        );
        assert_eq!(
            metadata.revocation_endpoint,
            "https://mcp.longbridge.com/oauth2/revoke"
        );
    }
}
