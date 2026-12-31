use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use prometheus::{Encoder, HistogramVec, IntCounter, IntCounterVec, Opts, Registry, TextEncoder};

use std::sync::LazyLock;

static REGISTRY: LazyLock<Registry> = LazyLock::new(Registry::new);

tokio::task_local! {
    /// 当前 MCP 请求的来源产品桶(见 [`classify_client`]:`claude_ai` /
    /// `claude_code` / `claude_desktop` / `claude_vscode` / `claude` /
    /// `chatgpt` / `other` / `unknown`),由 `mcp_auth_layer` 在每个 MCP 请求
    /// 外层设置,供 [`record_tool_call`] 给工具指标打 `client` label。在 MCP
    /// 请求之外(如服务初始化或单元测试)未设置,此时回落为 `"unknown"`。
    pub(crate) static CURRENT_CLIENT: &'static str;
}

/// 把 MCP 客户端的 `User-Agent` 映射到一个有界的产品桶,以便作为低基数的
/// Prometheus label。大小写不敏感的子串匹配;缺失或空白归为 `"unknown"`。
///
/// Claude 各产品发的 UA 有区分度(实测):claude.ai 网页/connector 发
/// `Mozilla/5.0 ... Claude-User/1.0 ... +claude-user@anthropic.com`;其余
/// 是 `claude-code/<ver> (<surface>)`,`<surface>` 标明宿主(cli、sdk-cli、
/// sdk-ts、local-agent、claude-desktop、claude-vscode)。匹配顺序从具体到
/// 笼统:先认 claude.ai / desktop / vscode,再落到通用的 claude_code。
/// 「全部 Claude 流量」在查询侧用 `client=~"claude.*"` 聚合。
pub fn classify_client(user_agent: Option<&str>) -> &'static str {
    match user_agent {
        Some(ua) if !ua.trim().is_empty() => {
            let ua = ua.to_ascii_lowercase();
            if ua.contains("claude-user") {
                "claude_ai"
            } else if ua.contains("claude-desktop") {
                "claude_desktop"
            } else if ua.contains("claude-vscode") {
                "claude_vscode"
            } else if ua.contains("claude-code") {
                "claude_code"
            } else if ua.contains("claude") || ua.contains("anthropic") {
                "claude"
            } else if ua.contains("chatgpt") || ua.contains("openai") {
                "chatgpt"
            } else {
                "other"
            }
        }
        _ => "unknown",
    }
}

static TOOL_CALLS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new("mcp_tool_calls_total", "Total tool calls"),
        &["tool_name", "client"],
    )
    .unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

static TOOL_CALL_ERRORS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new("mcp_tool_call_errors_total", "Total tool call errors"),
        &["tool_name", "client"],
    )
    .unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

static TOOL_CALL_DURATION: LazyLock<HistogramVec> = LazyLock::new(|| {
    let histogram = HistogramVec::new(
        prometheus::HistogramOpts::new(
            "mcp_tool_call_duration_seconds",
            "Tool call duration in seconds",
        )
        // Extend the default buckets' 10s ceiling: some tools (candlesticks,
        // financial reports) can exceed 10s against upstream, and without tail
        // buckets every such call lands in +Inf, making p99 uncomputable above
        // 10s.
        .buckets(vec![
            0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 20.0, 30.0, 60.0,
        ]),
        &["tool_name", "client"],
    )
    .unwrap();
    REGISTRY.register(Box::new(histogram.clone())).unwrap();
    histogram
});

static OAUTH_TOKEN_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "mcp_oauth_token_total",
            "OAuth token exchanges proxied through this server",
        ),
        &["grant_type", "result"],
    )
    .unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

static OAUTH_AUTHORIZE_TOTAL: LazyLock<IntCounter> = LazyLock::new(|| {
    let counter = IntCounter::new(
        "mcp_oauth_authorize_total",
        "OAuth authorization requests redirected to the upstream authorize endpoint",
    )
    .unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

static OAUTH_REVOKE_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "mcp_oauth_revoke_total",
            "OAuth token revocations proxied through this server",
        ),
        &["result"],
    )
    .unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

static TOOL_OUTPUT_SCHEMA_VIOLATIONS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "mcp_tool_output_schema_violations_total",
            "Successful tool results that did not match the tool's published \
             outputSchema and were passed through as `unvalidated`. Each one is \
             a schema to fix: code-mode clients typed against it read the wrong \
             fields.",
        ),
        &["tool_name"],
    )
    .unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

static TOOL_TERMINAL_DEGRADED_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "mcp_tool_terminal_degraded_total",
            "Tool calls that returned a terminal no-access/no-data placeholder \
             (isError:false success) instead of an error. NOT counted in \
             mcp_tool_call_errors_total, but each one is still a real \
             permission/quota/no-data gap — watch this to see conditions the \
             error rate no longer surfaces.",
        ),
        &["tool_name", "code", "client"],
    )
    .unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

static TOOL_JQ_ERRORS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "mcp_tool_jq_errors_total",
            "Tool calls whose `_jq` response filter failed (stage=compile|runtime|\
             timeout|sandbox|busy; timeout = the filter held the worker until its \
             deadline, sandbox = the worker process crashed or could not start, \
             busy = no worker slot was free). Returned to the client as isError:true (a write tool \
             instead returns its unfiltered result with a `jq_warning`), but NOT \
             counted in mcp_tool_call_errors_total, because the filter runs \
             outside the measured tool body.",
        ),
        &["tool_name", "stage", "client"],
    )
    .unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

static TOOL_BACKOFF_RETRIES_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "mcp_tool_backoff_retries_total",
            "Read-only tool calls retried once by the server after an upstream \
             rate-limit (backoff-class) error. The first, retried attempt is not \
             counted in mcp_tool_call_errors_total.",
        ),
        &["tool_name", "client"],
    )
    .unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

static ENRICHMENT_FAILURES_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "mcp_enrichment_failures_total",
            "Tool calls whose optional enrichment (an extra upstream lookup that \
             adds fields to the rows) failed; the tool still returned its result \
             without those fields. enrichment names the lookup, e.g. pe_ttm.",
        ),
        &["tool", "enrichment"],
    )
    .unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

static SKILL_REQUESTS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "mcp_skill_requests_total",
            "Skills-over-MCP requests: `kind` is list / get / read, `skill` the skill \
             asked for (`*` for list)",
        ),
        &["kind", "skill", "client"],
    )
    .unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

static TASK_REQUESTS_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "mcp_task_requests_total",
            "MCP Tasks requests on order tasks: `method` is get / cancel, `result` \
             the task status returned, `refused` or `error`",
        ),
        &["method", "result"],
    )
    .unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

static FX_RATE_CACHE_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "mcp_fx_rate_cache_total",
            "fx_rate lookups by cache outcome: `hit` served from memory (including \
             callers that waited on an identical in-flight request), `miss` sent \
             upstream to the rate source",
        ),
        &["result"],
    )
    .unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

static AUTH_EXPIRED_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "mcp_auth_expired_total",
            "MCP requests rejected (or, on /agent, downgraded to unauthenticated) \
             because the bearer JWT had expired",
        ),
        &["client"],
    )
    .unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

static TOOL_LEGACY_PARAM_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "mcp_tool_legacy_param_total",
            "Tool calls that passed a parameter under an older name, rewritten to \
             the current name before the call ran. When a `param` stays at zero \
             for a release cycle its alias can be removed.",
        ),
        &["tool", "param"],
    )
    .unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

/// Record one older parameter name rewritten to its current name on `tool`.
pub fn record_legacy_param(tool: &str, param: &str) {
    TOOL_LEGACY_PARAM_TOTAL
        .with_label_values(&[tool, param])
        .inc();
}

/// Record a request whose bearer token had expired. `client` is a
/// [`classify_client`] bucket (the HTTP layer has no `CURRENT_CLIENT` yet).
pub fn record_auth_expired(client: &str) {
    AUTH_EXPIRED_TOTAL.with_label_values(&[client]).inc();
}

static TOOL_RESPONSE_BYTES: LazyLock<HistogramVec> = LazyLock::new(|| {
    let histogram = HistogramVec::new(
        prometheus::HistogramOpts::new(
            "mcp_tool_response_bytes",
            "Size of the result text a tool call returned, before any size trimming. Clients \
             cap a single tool result (Claude Code: 25k tokens), so the upper buckets are calls \
             that would fail client-side without trimming.",
        )
        .buckets(vec![
            1_000.0,
            4_000.0,
            16_000.0,
            60_000.0,
            100_000.0,
            250_000.0,
            1_000_000.0,
        ]),
        &["tool_name", "client"],
    )
    .unwrap();
    REGISTRY.register(Box::new(histogram.clone())).unwrap();
    histogram
});

static TOOL_RESPONSE_TRUNCATED_TOTAL: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let counter = IntCounterVec::new(
        Opts::new(
            "mcp_tool_response_truncated_total",
            "Tool results trimmed to the server's size limit before being returned",
        ),
        &["tool_name", "client"],
    )
    .unwrap();
    REGISTRY.register(Box::new(counter.clone())).unwrap();
    counter
});

/// Record a tool result's size, and whether it had to be trimmed.
pub fn record_response_size(tool_name: &str, bytes: usize, truncated: bool) {
    let client = CURRENT_CLIENT.try_with(|c| *c).unwrap_or("unknown");
    TOOL_RESPONSE_BYTES
        .with_label_values(&[tool_name, client])
        .observe(bytes as f64);
    if truncated {
        TOOL_RESPONSE_TRUNCATED_TOTAL
            .with_label_values(&[tool_name, client])
            .inc();
    }
}

/// Record a failed `_jq` filter. `stage` is `"compile"` (the expression was
/// rejected before the tool ran) or `"runtime"` (the tool ran but the filter
/// failed on its response).
pub fn record_jq_error(tool_name: &str, stage: &str) {
    let client = CURRENT_CLIENT.try_with(|c| *c).unwrap_or("unknown");
    TOOL_JQ_ERRORS_TOTAL
        .with_label_values(&[tool_name, stage, client])
        .inc();
}

/// Record a server-side retry of a read-only tool after a rate-limit error.
pub fn record_backoff_retry(tool_name: &str) {
    let client = CURRENT_CLIENT.try_with(|c| *c).unwrap_or("unknown");
    TOOL_BACKOFF_RETRIES_TOTAL
        .with_label_values(&[tool_name, client])
        .inc();
}

/// Record a failed optional enrichment of `tool`'s result, e.g. the `pe_ttm`
/// lookup of `industry_valuation`; the tool still answered without it.
pub fn record_enrichment_failure(tool: &str, enrichment: &str) {
    ENRICHMENT_FAILURES_TOTAL
        .with_label_values(&[tool, enrichment])
        .inc();
}

/// Record one skills-over-MCP request.
pub fn record_skill_request(kind: &str, skill: &str) {
    let client = CURRENT_CLIENT.try_with(|c| *c).unwrap_or("unknown");
    SKILL_REQUESTS_TOTAL
        .with_label_values(&[kind, skill, client])
        .inc();
}

/// Record one `tasks/get` or `tasks/cancel` on an order task.
pub fn record_task_request(method: &str, result: &str) {
    TASK_REQUESTS_TOTAL
        .with_label_values(&[method, result])
        .inc();
}

/// Record whether an `fx_rate` lookup was served from its cache.
pub fn record_fx_rate_cache(hit: bool) {
    FX_RATE_CACHE_TOTAL
        .with_label_values(&[if hit { "hit" } else { "miss" }])
        .inc();
}

/// Record a tool call that resolved to a terminal degraded result (e.g. 301604
/// no quote access, 301607 with zero history quota). These are deliberately not
/// counted as errors so `mcp_tool_call_errors_total` reflects actionable
/// failures — but they still mean a user got no data, so they get their own
/// counter for observability. `code` is the upstream `openapi_error_code`.
pub fn record_terminal_degraded(tool_name: &str, code: Option<i64>) {
    let client = CURRENT_CLIENT.try_with(|c| *c).unwrap_or("unknown");
    let code = code.map_or_else(|| "unknown".to_string(), |c| c.to_string());
    TOOL_TERMINAL_DEGRADED_TOTAL
        .with_label_values(&[tool_name, &code, client])
        .inc();
}

/// Records a tool result that did not match its published output schema.
pub fn record_output_schema_violation(tool_name: &str) {
    TOOL_OUTPUT_SCHEMA_VIOLATIONS_TOTAL
        .with_label_values(&[tool_name])
        .inc();
}

pub fn record_tool_call(tool_name: &str, duration_secs: f64, is_error: bool) {
    let client = CURRENT_CLIENT.try_with(|c| *c).unwrap_or("unknown");
    TOOL_CALLS_TOTAL
        .with_label_values(&[tool_name, client])
        .inc();
    TOOL_CALL_DURATION
        .with_label_values(&[tool_name, client])
        .observe(duration_secs);
    if is_error {
        TOOL_CALL_ERRORS_TOTAL
            .with_label_values(&[tool_name, client])
            .inc();
    }
}

/// 记录一次经本服务代理的 OAuth token 交换。`grant_type` 已由调用方归到有界桶,
/// `result` 为 `"success"`(上游 2xx)或 `"error"`。
pub fn record_oauth_token(grant_type: &str, result: &str) {
    OAUTH_TOKEN_TOTAL
        .with_label_values(&[grant_type, result])
        .inc();
}

/// 记录一次经本服务重定向到上游的 OAuth 授权请求(新登录发起信号)。
pub fn record_oauth_authorize() {
    OAUTH_AUTHORIZE_TOTAL.inc();
}

/// 记录一次经本服务代理的 OAuth token 撤销(断连信号)。`result` 为
/// `"success"`(上游 2xx)或 `"error"`。
pub fn record_oauth_revoke(result: &str) {
    OAUTH_REVOKE_TOTAL.with_label_values(&[result]).inc();
}

/// The internal metrics listener's routes: `GET /metrics` only. It is served
/// on its own address (`--metrics-bind`), never on the public router, so the
/// metrics are not reachable through the ingress.
pub fn router() -> Router {
    Router::new().route("/metrics", axum::routing::get(metrics_handler))
}

pub async fn metrics_handler() -> impl IntoResponse {
    let encoder = TextEncoder::new();
    let metric_families = REGISTRY.gather();
    let mut buffer = Vec::new();
    match encoder.encode(&metric_families, &mut buffer) {
        Ok(()) => (
            StatusCode::OK,
            [("content-type", "text/plain; version=0.0.4")],
            buffer,
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            [("content-type", "text/plain; version=0.0.4")],
            format!("encode error: {e}").into_bytes(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;

    /// The internal metrics listener serves the Prometheus text format.
    #[tokio::test]
    async fn metrics_router_serves_prometheus_text() {
        record_tool_call("quote", 0.001, false);
        let response = router()
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .expect("request should build"),
            )
            .await
            .expect("router should respond");
        assert_eq!(response.status(), StatusCode::OK, "metrics status");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body should read");
        assert!(
            String::from_utf8_lossy(&body).contains("mcp_tool_calls_total"),
            "metrics body lists the tool-call counter"
        );
    }

    #[test]
    fn classify_client_buckets() {
        // Real UAs observed hitting the server (401-rejection logs).
        assert_eq!(
            classify_client(Some(
                "Mozilla/5.0 AppleWebKit/537.36 (KHTML, like Gecko; compatible; Claude-User/1.0; +claude-user@anthropic.com)"
            )),
            "claude_ai"
        );
        assert_eq!(
            classify_client(Some(
                "claude-code/2.1.260 (claude-desktop, agent-sdk/0.3.260)"
            )),
            "claude_desktop"
        );
        assert_eq!(
            classify_client(Some(
                "claude-code/2.1.263 (claude-vscode, agent-sdk/0.3.263)"
            )),
            "claude_vscode"
        );
        assert_eq!(
            classify_client(Some("claude-code/2.1.220 (cli)")),
            "claude_code"
        );
        assert_eq!(
            classify_client(Some("claude-code/2.1.218 (sdk-ts, agent-sdk/0.3.218)")),
            "claude_code"
        );
        assert_eq!(classify_client(Some("Anthropic-Internal")), "claude");
        assert_eq!(classify_client(Some("ChatGPT-User/1.0")), "chatgpt");
        assert_eq!(classify_client(Some("x-openai-mcp/2")), "chatgpt");
        assert_eq!(classify_client(Some("curl/8.0")), "other");
        assert_eq!(classify_client(Some("")), "unknown");
        assert_eq!(classify_client(Some("   ")), "unknown");
        assert_eq!(classify_client(None), "unknown");
    }

    #[test]
    fn record_tool_call_labels_by_client() {
        let before = TOOL_CALLS_TOTAL
            .with_label_values(&["telemetry_test_tool", "chatgpt"])
            .get();
        CURRENT_CLIENT.sync_scope("chatgpt", || {
            record_tool_call("telemetry_test_tool", 0.01, false);
        });
        let after = TOOL_CALLS_TOTAL
            .with_label_values(&["telemetry_test_tool", "chatgpt"])
            .get();
        assert_eq!(after - before, 1);
    }

    #[test]
    fn record_tool_call_falls_back_to_unknown_outside_scope() {
        let before = TOOL_CALLS_TOTAL
            .with_label_values(&["telemetry_test_tool2", "unknown"])
            .get();
        record_tool_call("telemetry_test_tool2", 0.01, true);
        let calls = TOOL_CALLS_TOTAL
            .with_label_values(&["telemetry_test_tool2", "unknown"])
            .get();
        let errs = TOOL_CALL_ERRORS_TOTAL
            .with_label_values(&["telemetry_test_tool2", "unknown"])
            .get();
        assert_eq!(calls - before, 1);
        assert!(errs >= 1);
    }

    #[test]
    fn record_oauth_token_increments() {
        let before = OAUTH_TOKEN_TOTAL
            .with_label_values(&["authorization_code", "success"])
            .get();
        record_oauth_token("authorization_code", "success");
        let after = OAUTH_TOKEN_TOTAL
            .with_label_values(&["authorization_code", "success"])
            .get();
        assert_eq!(after - before, 1);
    }

    #[test]
    fn record_legacy_param_increments() {
        let before = TOOL_LEGACY_PARAM_TOTAL
            .with_label_values(&["legacy_test_tool", "size"])
            .get();
        record_legacy_param("legacy_test_tool", "size");
        let after = TOOL_LEGACY_PARAM_TOTAL
            .with_label_values(&["legacy_test_tool", "size"])
            .get();
        assert_eq!(after - before, 1, "one rewrite counts once");
    }

    #[test]
    fn record_enrichment_failure_increments() {
        let labels = ["enrichment_test_tool", "pe_ttm"];
        let before = ENRICHMENT_FAILURES_TOTAL.with_label_values(&labels).get();
        record_enrichment_failure("enrichment_test_tool", "pe_ttm");
        let after = ENRICHMENT_FAILURES_TOTAL.with_label_values(&labels).get();
        assert_eq!(after - before, 1, "one failure counts once");
    }

    #[test]
    fn record_oauth_authorize_increments() {
        let before = OAUTH_AUTHORIZE_TOTAL.get();
        record_oauth_authorize();
        assert_eq!(OAUTH_AUTHORIZE_TOTAL.get() - before, 1);
    }

    #[test]
    fn record_oauth_revoke_increments() {
        let before = OAUTH_REVOKE_TOTAL.with_label_values(&["error"]).get();
        record_oauth_revoke("error");
        let after = OAUTH_REVOKE_TOTAL.with_label_values(&["error"]).get();
        assert_eq!(after - before, 1);
    }
}
