#![recursion_limit = "256"]
// Nothing in this crate needs `unsafe`. It is forbidden mainly to keep tests
// from reaching for `std::env::set_var` to redirect upstream URLs — see
// `crate::endpoints::UPSTREAM_OVERRIDE` for the supported way to do that.
#![forbid(unsafe_code)]

mod auth;
mod endpoints;
mod error;
mod logging;
mod metrics;
mod serialize;
#[cfg(test)]
mod test_support;
mod tools;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

use clap::Parser;
use serde::Deserialize;
use tokio::net::TcpListener;

use crate::endpoints::Environment;

fn default_bind() -> SocketAddr {
    "127.0.0.1:8000".parse().unwrap()
}

/// Port of the internal metrics listener when `--metrics-bind` is not given.
const DEFAULT_METRICS_PORT: u16 = 9090;

/// `--metrics-bind` / `metrics_bind`: the internal metrics listener's
/// address, or `off` for none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MetricsBind {
    Off,
    At(SocketAddr),
}

impl FromStr for MetricsBind {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let value = value.trim();
        if value.eq_ignore_ascii_case("off") {
            return Ok(Self::Off);
        }
        value.parse().map(Self::At).map_err(|err| {
            format!("invalid metrics address '{value}': {err}; expected e.g. 0.0.0.0:9090, or off")
        })
    }
}

impl<'de> Deserialize<'de> for MetricsBind {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        value.parse().map_err(serde::de::Error::custom)
    }
}

/// The metrics listener's default address. Without TLS it is the main
/// listener's IP on [`DEFAULT_METRICS_PORT`]: a container bound to
/// `0.0.0.0:8000` serves metrics to the pod network on `:9090` while its
/// Service and ingress route port 8000 only. With TLS the server faces the
/// internet directly, so the default is loopback only.
fn default_metrics_bind(bind: SocketAddr, tls: bool) -> SocketAddr {
    let ip = if tls {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    } else {
        bind.ip()
    };
    SocketAddr::new(ip, DEFAULT_METRICS_PORT)
}

/// Where the metrics listener's address came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricsSource {
    /// `--metrics-bind`.
    Cli,
    /// `metrics_bind` in the config file.
    Config,
    /// Not set: derived from `--bind`.
    Default,
}

impl MetricsSource {
    /// How an error names the setting, so it points at what the operator set.
    fn setting(self) -> &'static str {
        match self {
            Self::Cli => "--metrics-bind",
            Self::Config => "metrics_bind (config file)",
            Self::Default => "the default metrics address",
        }
    }
}

/// Where the metrics listener binds, and where that address came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetricsTarget {
    pub addr: SocketAddr,
    pub source: MetricsSource,
}

/// The metrics listener's target (CLI > config file > default), or `None`
/// when it is turned off.
fn resolve_metrics_bind(
    cli: Option<MetricsBind>,
    file: Option<MetricsBind>,
    bind: SocketAddr,
    tls: bool,
) -> Option<MetricsTarget> {
    let (setting, source) = match (cli, file) {
        (Some(setting), _) => (Some(setting), MetricsSource::Cli),
        (None, Some(setting)) => (Some(setting), MetricsSource::Config),
        (None, None) => (None, MetricsSource::Default),
    };
    match setting {
        Some(MetricsBind::Off) => None,
        Some(MetricsBind::At(addr)) => Some(MetricsTarget { addr, source }),
        None => Some(MetricsTarget {
            addr: default_metrics_bind(bind, tls),
            source,
        }),
    }
}

/// Whether two listeners would claim the same port: the same port on the
/// same IP (an IPv4-mapped IPv6 address counts as its IPv4 address), or on
/// any IP when either is a wildcard. Port 0 (a port the OS picks) never
/// overlaps.
fn listeners_overlap(a: SocketAddr, b: SocketAddr) -> bool {
    if a.port() == 0 || a.port() != b.port() {
        return false;
    }
    let (a, b) = (a.ip().to_canonical(), b.ip().to_canonical());
    a == b || a.is_unspecified() || b.is_unspecified()
}

/// Checks, binds and starts the metrics listener, returning the startup
/// banner's status for it. An address the operator set (CLI or config file)
/// that overlaps the public listener or cannot be bound stops startup, with
/// an error naming that setting. The defaulted address never stops startup:
/// if it overlaps `--bind` or cannot be bound, the server runs without
/// metrics and the banner says why.
async fn start_metrics_listener(
    target: Option<MetricsTarget>,
    public: SocketAddr,
) -> anyhow::Result<String> {
    let Some(MetricsTarget { addr, source }) = target else {
        return Ok("off".to_string());
    };
    let explicit = source != MetricsSource::Default;
    if listeners_overlap(addr, public) {
        if explicit {
            anyhow::bail!(
                "{} {addr} overlaps --bind {public}; choose another port, or set it to off",
                source.setting()
            );
        }
        tracing::error!(%addr, %public, "the default metrics address overlaps --bind; serving without metrics");
        return Ok(format!(
            "unavailable (default {addr} overlaps --bind; set --metrics-bind)"
        ));
    }
    let listener = match TcpListener::bind(addr).await {
        Ok(listener) => listener,
        Err(err) if explicit => {
            return Err(anyhow::Error::new(err).context(format!(
                "{} {addr} could not be bound; choose another address, or set it to off",
                source.setting()
            )));
        }
        Err(err) => {
            tracing::error!(error = %err, %addr, "metrics listener failed to bind; serving without metrics");
            return Ok(format!("unavailable (could not bind {addr})"));
        }
    };
    let bound = listener.local_addr().unwrap_or(addr);
    tracing::info!("metrics on http://{bound}/metrics");
    tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, crate::metrics::router()).await {
            tracing::error!(error = %err, "metrics listener stopped");
        }
    });
    Ok(format!("http://{bound}/metrics"))
}

#[derive(Debug, Deserialize, Default)]
struct FileConfig {
    bind: Option<SocketAddr>,
    metrics_bind: Option<MetricsBind>,
    base_url: Option<String>,
    log_dir: Option<PathBuf>,
    tls_cert: Option<PathBuf>,
    tls_key: Option<PathBuf>,
    canary: Option<bool>,
}

#[derive(Debug, Parser)]
// A repeated flag takes its last value: the Docker image's ENTRYPOINT already
// passes `--bind`, and a client appending the package arguments from
// `server.json` (e.g. `--bind 0.0.0.0:8000` again) must not fail startup.
#[command(
    name = "Longbridge",
    about = "Longbridge MCP Server",
    args_override_self = true
)]
struct Cli {
    /// HTTP server bind address
    #[arg(long)]
    bind: Option<SocketAddr>,

    /// Bind address of the internal Prometheus listener serving `/metrics`,
    /// or `off` (default: the `--bind` IP on port 9090; 127.0.0.1:9090 with
    /// TLS). Never route it publicly.
    #[arg(long)]
    metrics_bind: Option<MetricsBind>,

    /// Public base URL (e.g. https://mcp.example.com)
    #[arg(long)]
    base_url: Option<String>,

    /// Log directory (stderr if not specified)
    #[arg(long)]
    log_dir: Option<PathBuf>,

    /// TLS certificate file (PEM format)
    #[arg(long)]
    tls_cert: Option<PathBuf>,

    /// TLS private key file (PEM format)
    #[arg(long)]
    tls_key: Option<PathBuf>,

    /// Talk to the canary Longbridge environment (`*.longbridge.xyz`) instead
    /// of production (`*.longbridge.com`). `--canary=false` disables canary even
    /// when the config file enables it (the mainland environment is still
    /// auto-selected from `LONGBRIDGE_REGION=cn` independently of this flag).
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    canary: Option<bool>,

    /// Run as a stdio MCP server instead of HTTP.
    /// Exposes tools/list without authentication for directory scanners
    /// (e.g. Glama).  tools/call will return auth errors for upstream
    /// calls that require credentials.
    #[arg(long)]
    stdio: bool,
}

/// Resolved configuration (CLI > config file > defaults)
pub struct AppConfig {
    pub bind: SocketAddr,
    /// `None` when the metrics listener is turned off.
    pub metrics_bind: Option<MetricsTarget>,
    pub base_url: String,
    pub log_dir: Option<PathBuf>,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub environment: Environment,
    pub stdio: bool,
}

fn config_path() -> PathBuf {
    let dir = std::env::var("LONGBRIDGE_MCP_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME")
                .or_else(|_| std::env::var("USERPROFILE"))
                .unwrap_or_else(|_| ".".to_string());
            PathBuf::from(home).join(".longbridge").join("mcp")
        });
    dir.join("config.json")
}

fn load_config() -> AppConfig {
    let cli = Cli::parse();

    let config_path = config_path();
    let file_config: FileConfig = if config_path.exists() {
        let content = std::fs::read_to_string(&config_path).expect("failed to read config.json");
        serde_json::from_str(&content).expect("failed to parse config.json")
    } else {
        FileConfig::default()
    };

    let bind = cli.bind.or(file_config.bind).unwrap_or_else(default_bind);
    let tls_cert = cli.tls_cert.or(file_config.tls_cert);
    let tls_key = cli.tls_key.or(file_config.tls_key);

    let has_tls = tls_cert.is_some() && tls_key.is_some();
    let metrics_bind =
        resolve_metrics_bind(cli.metrics_bind, file_config.metrics_bind, bind, has_tls);
    let scheme = if has_tls { "https" } else { "http" };

    let base_url = cli
        .base_url
        .or(file_config.base_url)
        .unwrap_or_else(|| format!("{scheme}://localhost:{}", bind.port()));

    AppConfig {
        bind,
        metrics_bind,
        base_url,
        log_dir: cli.log_dir.or(file_config.log_dir),
        tls_cert,
        tls_key,
        environment: resolve_environment(cli.canary, file_config.canary, region_env().as_deref()),
        stdio: cli.stdio,
    }
}

/// The region-selector env value, mirroring the SDK's `is_cn()`:
/// `LONGBRIDGE_REGION` first, then the `LONGPORT_REGION` alias. Read once at
/// startup — the only environment variable that influences routing (see
/// [`crate::endpoints`]). Consulting both names keeps this consistent with the
/// SDK's own resolution, so a `cn` alias cannot select mainland for the SDK
/// while leaving this process on production.
fn region_env() -> Option<String> {
    std::env::var("LONGBRIDGE_REGION")
        .or_else(|_| std::env::var("LONGPORT_REGION"))
        .ok()
}

/// Pick the upstream environment. `--canary` (CLI over config file) selects
/// canary; otherwise `region == "cn"` selects the mainland environment, so a
/// mainland cluster needs no dedicated flag; everything else is production.
/// `--canary=false` turns canary off but does not by itself force production —
/// the region selector still applies.
fn resolve_environment(
    cli_canary: Option<bool>,
    file_canary: Option<bool>,
    region: Option<&str>,
) -> Environment {
    if cli_canary.or(file_canary).unwrap_or(false) {
        Environment::Canary
    } else if region.is_some_and(|r| r.trim().eq_ignore_ascii_case("cn")) {
        Environment::Mainland
    } else {
        Environment::Production
    }
}

/// Human-facing startup summary printed to stderr.
///
/// Structured `tracing` events go to the log file and are meant for machines;
/// this block is what an operator reads when starting the server by hand, so it
/// also carries the client install commands (kept in sync with
/// `src/auth/landing.html`).
fn print_startup_banner(config: &AppConfig, metrics: &str, tools: usize, v2_tools: usize) {
    use std::io::IsTerminal;

    let color = std::io::stderr().is_terminal();
    let (b, d, c, y, r) = if color {
        ("\x1b[1m", "\x1b[2m", "\x1b[36m", "\x1b[33m", "\x1b[0m")
    } else {
        ("", "", "", "", "")
    };

    let base = &config.base_url;
    let scheme = if config.tls_cert.is_some() && config.tls_key.is_some() {
        "https"
    } else {
        "http"
    };
    let logs = config
        .log_dir
        .as_ref()
        .map_or_else(|| "stderr".to_string(), |d| d.display().to_string());

    eprintln!();
    eprintln!(
        "  {b}Longbridge MCP Server{r} {d}v{}{r}",
        env!("CARGO_PKG_VERSION")
    );
    eprintln!();
    eprintln!("  {d}Listening{r}  {scheme}://{}", config.bind);
    eprintln!("  {d}Metrics{r}    {metrics}");
    eprintln!("  {d}Base URL{r}   {base}");
    eprintln!("  {d}Logs{r}       {logs}");
    eprintln!(
        "  {d}Upstream{r}   {}  {d}{}{r}",
        crate::endpoints::http_url(),
        crate::endpoints::quote_ws_url()
    );
    match config.environment {
        Environment::Canary => eprintln!(
            "  {d}Mode{r}       {y}CANARY{r} {d}— upstream is the Longbridge canary environment, not production{r}"
        ),
        Environment::Mainland => eprintln!(
            "  {d}Mode{r}       {y}MAINLAND{r} {d}— upstream is the mainland-China environment (*.longbridge.cn){r}"
        ),
        Environment::Production => {}
    }
    eprintln!();
    eprintln!("  {b}Endpoints{r}");
    eprintln!(
        "    {c}{base}/mcp{r}  {d}{tools} tools — direct users (all tools, incl. trading & DCA){r}"
    );
    eprintln!(
        "    {c}{base}/v2{r}   {d}{v2_tools} tools — app directories (read-only; no trade execution / DCA / IPO orders / money movement){r}"
    );
    eprintln!("    {c}{base}/mcp/tools.json{r}  {d}tool schema{r}");
    eprintln!();
    eprintln!("  {b}Add to your client{r}");
    eprintln!("    {d}Claude Code{r}  claude mcp add --transport http longbridge-dev {base}");
    eprintln!("    {d}Codex{r}        codex mcp add longbridge-dev --url {base}");
    eprintln!(
        "    {d}Others{r}       {{\"mcpServers\": {{\"longbridge-dev\": {{\"url\": \"{base}\"}}}}}}  {d}(Claude Desktop · Cursor · Zed){r}"
    );
    eprintln!();
}

async fn shutdown_signal() {
    tokio::signal::ctrl_c().await.ok();
    tracing::info!("shutting down");
    // SSE/streaming connections can linger indefinitely; force-exit after 5 s
    // so the port is released and a new instance can start immediately.
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        std::process::exit(0);
    });
}

fn main() -> anyhow::Result<()> {
    // A `_jq` sandbox worker (see `tools::jq_sandbox`): evaluate one filter
    // and exit, before any runtime, logging, config or network setup.
    if crate::tools::is_jq_worker_invocation() {
        crate::tools::jq_worker_main();
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve())
}

async fn serve() -> anyhow::Result<()> {
    // rustls 0.23.48 deprecated the ring provider because it lacks
    // post-quantum key exchange; switching to aws-lc-rs is a separate change
    // (it needs a C toolchain for the static musl release builds).
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("failed to install rustls crypto provider");

    // Configuration is resolved before the transport branch so `--canary` and
    // the config file apply to stdio mode too, and so the upstream endpoints
    // are fixed before the first `list_tools()` bakes the tool descriptors.
    let config = load_config();
    if config.stdio {
        // In stdio mode stdout is the MCP transport; send all logs to stderr.
        crate::logging::init_stdio();
    } else {
        crate::logging::init(config.log_dir.as_deref());
    }
    crate::endpoints::init(config.environment);

    // stdio mode: serve via stdin/stdout for directory scanners like Glama.
    // tools/list works without credentials; tools/call returns auth errors.
    if config.stdio {
        let tools = crate::tools::list_tools();
        // count includes all registered tools; authenticated clients on /mcp see one fewer
        // (the `authenticate` tool is only surfaced on the unauthenticated /agent endpoint).
        tracing::info!(count = tools.len(), "tools registered");
        use rmcp::transport::async_rw::AsyncRwTransport;
        let transport = AsyncRwTransport::<rmcp::RoleServer, _, _>::new(
            tokio::io::stdin(),
            tokio::io::stdout(),
        );
        if let Ok(service) = rmcp::serve_server(crate::tools::Longbridge, transport).await {
            service.waiting().await.ok();
        }
        return Ok(());
    }

    // Load the skills now, so a bad skills directory shows in the startup
    // log rather than on the first request, and keep them fresh if asked to.
    crate::tools::init_skills();

    let app_state = Arc::new(crate::auth::AppState {
        base_url: config.base_url.clone(),
    });

    let app =
        auth::create_router(app_state.clone()).layer(tower_http::cors::CorsLayer::permissive());

    // `/metrics` is served only on its own listener, never on the public
    // one. It is bound before the banner so the banner tells the truth.
    let metrics_status = start_metrics_listener(config.metrics_bind, config.bind).await?;

    // Counts include all registered tools; authenticated clients on /mcp see one
    // fewer (the `authenticate` tool is only surfaced on the unauthenticated
    // /agent endpoint).
    let tools = crate::tools::list_tools();
    let v2_tools = crate::tools::v2_list_tools();
    print_startup_banner(&config, &metrics_status, tools.len(), v2_tools.len());

    if let (Some(cert), Some(key)) = (&config.tls_cert, &config.tls_key) {
        let tls_config = axum_server::tls_rustls::RustlsConfig::from_pem_file(cert, key).await?;
        let handle = axum_server::Handle::new();
        let shutdown_handle = handle.clone();
        tokio::spawn(async move {
            shutdown_signal().await;
            shutdown_handle.graceful_shutdown(Some(std::time::Duration::from_secs(5)));
        });
        tracing::info!("listening on https://{}", config.bind);
        axum_server::bind_rustls(config.bind, tls_config)
            .handle(handle)
            .serve(app.into_make_service())
            .await?;
    } else {
        tracing::info!("listening on http://{}", config.bind);
        let listener = TcpListener::bind(config.bind).await?;
        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown_signal())
            .await?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(value: &str) -> SocketAddr {
        value.parse().expect("valid socket address")
    }

    /// Without TLS the metrics listener defaults to the `--bind` IP on 9090
    /// (the container's `0.0.0.0:8000` gives the pod network `:9090`); with
    /// TLS the server faces the internet, so it defaults to loopback.
    #[test]
    fn metrics_bind_defaults() {
        assert_eq!(
            default_metrics_bind(addr("0.0.0.0:8000"), false),
            addr("0.0.0.0:9090"),
            "container default"
        );
        assert_eq!(
            default_metrics_bind(addr("[::]:8000"), false),
            addr("[::]:9090"),
            "IPv6 wildcard"
        );
        assert_eq!(
            default_metrics_bind(addr("0.0.0.0:8443"), true),
            addr("127.0.0.1:9090"),
            "TLS stays on loopback"
        );
    }

    /// CLI over config file over the default; `off` turns the listener off.
    /// The target records where its address came from.
    #[test]
    fn metrics_bind_precedence() {
        let bind = addr("0.0.0.0:8000");
        let at = |v: &str| Some(MetricsBind::At(addr(v)));
        let from = |v: &str, source| {
            Some(MetricsTarget {
                addr: addr(v),
                source,
            })
        };
        assert_eq!(
            resolve_metrics_bind(None, None, bind, false),
            from("0.0.0.0:9090", MetricsSource::Default),
            "default"
        );
        assert_eq!(
            resolve_metrics_bind(None, at("10.0.0.1:9100"), bind, false),
            from("10.0.0.1:9100", MetricsSource::Config),
            "config file"
        );
        assert_eq!(
            resolve_metrics_bind(at("127.0.0.1:9200"), at("10.0.0.1:9100"), bind, false),
            from("127.0.0.1:9200", MetricsSource::Cli),
            "CLI wins"
        );
        assert_eq!(
            resolve_metrics_bind(Some(MetricsBind::Off), at("10.0.0.1:9100"), bind, false),
            None,
            "CLI off wins"
        );
        assert_eq!(
            resolve_metrics_bind(None, Some(MetricsBind::Off), bind, false),
            None,
            "config off"
        );
    }

    /// A flag repeated after the image's ENTRYPOINT takes its last value
    /// instead of failing startup.
    #[test]
    fn a_repeated_flag_takes_its_last_value() {
        let cli = Cli::try_parse_from([
            "longbridge-mcp",
            "--bind",
            "0.0.0.0:8000",
            "--bind",
            "127.0.0.1:8100",
            "--metrics-bind",
            "0.0.0.0:9100",
            "--metrics-bind",
            "off",
        ])
        .expect("repeated flags parse");
        assert_eq!(cli.bind, Some(addr("127.0.0.1:8100")), "last --bind wins");
        assert_eq!(
            cli.metrics_bind,
            Some(MetricsBind::Off),
            "last --metrics-bind wins"
        );
    }

    #[test]
    fn metrics_bind_parses_an_address_or_off() {
        assert_eq!("off".parse(), Ok(MetricsBind::Off), "off");
        assert_eq!(" OFF ".parse(), Ok(MetricsBind::Off), "case and spaces");
        assert_eq!(
            "127.0.0.1:9090".parse(),
            Ok(MetricsBind::At(addr("127.0.0.1:9090"))),
            "address"
        );
        assert!(
            "9090".parse::<MetricsBind>().is_err(),
            "a bare port is refused"
        );
        let file: FileConfig =
            serde_json::from_str(r#"{"metrics_bind":"off"}"#).expect("config parses");
        assert_eq!(file.metrics_bind, Some(MetricsBind::Off), "config file off");
    }

    /// A metrics address that would claim the public port is refused.
    #[test]
    fn overlapping_listeners_are_detected() {
        assert!(
            listeners_overlap(addr("0.0.0.0:8000"), addr("0.0.0.0:8000")),
            "same address"
        );
        assert!(
            listeners_overlap(addr("127.0.0.1:8000"), addr("0.0.0.0:8000")),
            "wildcard covers loopback"
        );
        assert!(
            !listeners_overlap(addr("0.0.0.0:9090"), addr("0.0.0.0:8000")),
            "different ports"
        );
        assert!(
            !listeners_overlap(addr("127.0.0.1:8000"), addr("10.0.0.1:8000")),
            "different concrete IPs"
        );
        assert!(
            listeners_overlap(addr("[::ffff:127.0.0.1]:8000"), addr("127.0.0.1:8000")),
            "an IPv4-mapped address is its IPv4 address"
        );
        assert!(
            listeners_overlap(addr("[::]:8000"), addr("0.0.0.0:8000")),
            "IPv6 and IPv4 wildcards"
        );
        assert!(
            !listeners_overlap(addr("127.0.0.1:0"), addr("127.0.0.1:0")),
            "port 0 is picked by the OS, never shared"
        );
    }

    fn target(value: &str, source: MetricsSource) -> Option<MetricsTarget> {
        Some(MetricsTarget {
            addr: addr(value),
            source,
        })
    }

    /// A started metrics listener answers `GET /metrics` with 200 and the
    /// banner shows its real address.
    #[tokio::test]
    async fn started_metrics_listener_serves_metrics() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let status = start_metrics_listener(
            target("127.0.0.1:0", MetricsSource::Cli),
            addr("127.0.0.1:8000"),
        )
        .await
        .expect("listener starts");
        let bound = status
            .strip_prefix("http://")
            .and_then(|s| s.strip_suffix("/metrics"))
            .expect("status is the metrics URL");
        assert!(
            !bound.ends_with(":0"),
            "the banner shows the bound port: {status}"
        );
        let mut stream = tokio::net::TcpStream::connect(bound)
            .await
            .expect("connect to the metrics listener");
        stream
            .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .expect("send request");
        let mut response = Vec::new();
        stream
            .read_to_end(&mut response)
            .await
            .expect("read response");
        let response = String::from_utf8_lossy(&response);
        assert!(
            response.starts_with("HTTP/1.1 200"),
            "metrics response: {response}"
        );
    }

    /// `off`; an overlap with the public port and a busy port: an address the
    /// operator set stops startup with an error naming the setting, the
    /// defaulted one degrades to no metrics.
    #[tokio::test]
    async fn metrics_listener_startup_outcomes() {
        let public = addr("127.0.0.1:8000");
        assert_eq!(
            start_metrics_listener(None, public)
                .await
                .expect("off is fine"),
            "off",
            "off"
        );

        let overlap = |source| {
            start_metrics_listener(target("0.0.0.0:28001", source), addr("127.0.0.1:28001"))
        };
        let cli = overlap(MetricsSource::Cli)
            .await
            .expect_err("CLI overlap is refused");
        assert!(
            cli.to_string()
                .starts_with("--metrics-bind 0.0.0.0:28001 overlaps --bind"),
            "CLI overlap names the flag: {cli}"
        );
        let config = overlap(MetricsSource::Config)
            .await
            .expect_err("config overlap is refused");
        assert!(
            config.to_string().starts_with("metrics_bind (config file)"),
            "config overlap names the config key: {config}"
        );
        let defaulted = overlap(MetricsSource::Default)
            .await
            .expect("a defaulted overlap degrades");
        assert!(
            defaulted.starts_with("unavailable (default 0.0.0.0:28001 overlaps --bind"),
            "defaulted overlap status: {defaulted}"
        );

        let busy = std::net::TcpListener::bind("127.0.0.1:0").expect("occupy a port");
        let busy_addr = busy.local_addr().expect("occupied address").to_string();
        let explicit = start_metrics_listener(target(&busy_addr, MetricsSource::Cli), public).await;
        assert!(
            format!("{:#}", explicit.expect_err("an explicit busy port fails"))
                .contains("could not be bound"),
            "explicit busy port message"
        );
        let defaulted = start_metrics_listener(target(&busy_addr, MetricsSource::Default), public)
            .await
            .expect("a defaulted busy port degrades");
        assert!(
            defaulted.starts_with("unavailable (could not bind"),
            "defaulted busy port status: {defaulted}"
        );
    }

    #[test]
    fn canary_precedence_matrix() {
        // (cli_canary, file_canary, expected) with no mainland flag / region.
        let cases = [
            (None, None, Environment::Production),
            (Some(true), None, Environment::Canary),
            (None, Some(true), Environment::Canary),
            (None, Some(false), Environment::Production),
            // The CLI wins in both directions, which is why both sides are
            // `Option<bool>`: `--canary=false` must be able to force production
            // on a host whose config file enables canary.
            (Some(false), Some(true), Environment::Production),
            (Some(true), Some(false), Environment::Canary),
        ];

        for (cli, file, expected) in cases {
            assert_eq!(
                resolve_environment(cli, file, None),
                expected,
                "canary cli={cli:?} file={file:?}"
            );
        }
    }

    #[test]
    fn region_env_auto_selects_mainland() {
        // With no canary flag, LONGBRIDGE_REGION=cn (case-insensitive) selects
        // mainland — a mainland cluster needs no dedicated flag.
        assert_eq!(
            resolve_environment(None, None, Some("cn")),
            Environment::Mainland
        );
        assert_eq!(
            resolve_environment(None, None, Some("CN")),
            Environment::Mainland
        );
        // Any other region (or none) stays production.
        assert_eq!(
            resolve_environment(None, None, Some("hk")),
            Environment::Production
        );
        assert_eq!(
            resolve_environment(None, None, None),
            Environment::Production
        );
        // Surrounding whitespace (common in k8s configmaps / .env) is tolerated.
        assert_eq!(
            resolve_environment(None, None, Some("cn\n")),
            Environment::Mainland
        );
        // `--canary` wins over the region auto-detect.
        assert_eq!(
            resolve_environment(Some(true), None, Some("cn")),
            Environment::Canary
        );
        // `--canary=false` disables canary but does not suppress the region
        // auto-detect: a mainland pod still resolves to mainland.
        assert_eq!(
            resolve_environment(Some(false), None, Some("cn")),
            Environment::Mainland
        );
    }
}
