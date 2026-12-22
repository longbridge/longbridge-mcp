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

use std::net::SocketAddr;
use std::path::PathBuf;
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

/// The metrics listener's default address: the main listener's IP on
/// [`DEFAULT_METRICS_PORT`], so a container bound to `0.0.0.0:8000` serves
/// metrics to the pod network on `:9090` while its public Service and ingress
/// keep routing port 8000 only.
fn default_metrics_bind(bind: SocketAddr) -> SocketAddr {
    SocketAddr::new(bind.ip(), DEFAULT_METRICS_PORT)
}

#[derive(Debug, Deserialize, Default)]
struct FileConfig {
    bind: Option<SocketAddr>,
    metrics_bind: Option<SocketAddr>,
    base_url: Option<String>,
    log_dir: Option<PathBuf>,
    tls_cert: Option<PathBuf>,
    tls_key: Option<PathBuf>,
    canary: Option<bool>,
}

#[derive(Debug, Parser)]
#[command(name = "Longbridge", about = "Longbridge MCP Server")]
struct Cli {
    /// HTTP server bind address
    #[arg(long)]
    bind: Option<SocketAddr>,

    /// Bind address of the internal Prometheus listener serving `/metrics`
    /// (default: the `--bind` IP on port 9090). It is kept off the public
    /// listener so the metrics are not reachable through the ingress.
    #[arg(long)]
    metrics_bind: Option<SocketAddr>,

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
    pub metrics_bind: SocketAddr,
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
    let metrics_bind = cli
        .metrics_bind
        .or(file_config.metrics_bind)
        .unwrap_or_else(|| default_metrics_bind(bind));
    let tls_cert = cli.tls_cert.or(file_config.tls_cert);
    let tls_key = cli.tls_key.or(file_config.tls_key);

    let has_tls = tls_cert.is_some() && tls_key.is_some();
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
fn print_startup_banner(config: &AppConfig, tools: usize, v2_tools: usize) {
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
    eprintln!("  {d}Metrics{r}    http://{}/metrics", config.metrics_bind);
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

    // `/metrics` is served only here, on its own listener, never on the
    // public one. A listener that cannot bind leaves the server running
    // without metrics rather than taking it down.
    let metrics_bind = config.metrics_bind;
    tokio::spawn(async move {
        match TcpListener::bind(metrics_bind).await {
            Ok(listener) => {
                tracing::info!("metrics on http://{metrics_bind}/metrics");
                if let Err(err) = axum::serve(listener, crate::metrics::router()).await {
                    tracing::error!(error = %err, "metrics listener stopped");
                }
            }
            Err(err) => {
                tracing::error!(error = %err, %metrics_bind, "metrics listener failed to bind");
            }
        }
    });

    // Counts include all registered tools; authenticated clients on /mcp see one
    // fewer (the `authenticate` tool is only surfaced on the unauthenticated
    // /agent endpoint).
    let tools = crate::tools::list_tools();
    let v2_tools = crate::tools::v2_list_tools();
    print_startup_banner(&config, tools.len(), v2_tools.len());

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

    /// The metrics listener defaults to the main listener's IP on port 9090,
    /// so the container (`--bind 0.0.0.0:8000`) serves it to the pod network
    /// only, beside the public port.
    #[test]
    fn metrics_bind_defaults_to_the_bind_ip_on_9090() {
        let bind: SocketAddr = "0.0.0.0:8000".parse().expect("valid address");
        assert_eq!(
            default_metrics_bind(bind),
            "0.0.0.0:9090".parse::<SocketAddr>().expect("valid address"),
            "container default"
        );
        let local: SocketAddr = "127.0.0.1:8000".parse().expect("valid address");
        assert_eq!(
            default_metrics_bind(local).to_string(),
            "127.0.0.1:9090",
            "local default"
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
