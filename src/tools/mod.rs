use std::sync::Arc;

use crate::tools::support::confirm::Confirmer;
use rmcp::ErrorData as McpError;
use rmcp::RoleServer;
use rmcp::ServerHandler;
use rmcp::handler::server::tool::{InputResponses, RequestState};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResponse, CallToolResult, ContentBlock, ErrorData as McpErrorData, ListResourcesResult,
    ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, Resource,
    ResourceContents,
};
use rmcp::service::RequestContext;
use rmcp::tool;
use rmcp::tool_handler;
use rmcp::tool_router;

use crate::auth::jwt;
use crate::auth::middleware::{
    AgentEndpoint, BearerToken, RestrictedEndpoint, RestrictedVersion, UpstreamUnauthorized,
};
use crate::error::Error;
use crate::serialize::to_tool_json;
use crate::tools::support::iso_date::{YearLast, loses_precision, normalize as normalize_dates};
use crate::tools::support::language::{
    client_accept_language, language_tag, upstream_language_for, year_last_for,
};
pub(crate) use crate::tools::support::text::truncate_chars;
use longbridge::Language;

/// Registered name of the reverse-auth tool, used as the filter key in both
/// `tools_main_endpoint` (excluded) and `tools_agent_endpoint` (only this one).
/// Tied to `fn authenticate` via `measured_tool_call(AUTHENTICATE_TOOL_NAME, ...)`.
/// Change this constant if the method is ever renamed so all three sites stay in sync.
const AUTHENTICATE_TOOL_NAME: &str = "authenticate";
const OUTPUT_SCHEMA_RESOURCE_PREFIX: &str = "lb://tools/";
const OUTPUT_SCHEMA_RESOURCE_SUFFIX: &str = "/output-schema";
const OUTPUT_SCHEMA_RESOURCE_MIME: &str = "application/schema+json";

tokio::task_local! {
    /// The name of the tool currently executing, scoped around each tool call by
    /// [`measured_tool_call`]. Read by [`McpContext::create_http_client`] and
    /// [`McpContext::create_config`] to tag every upstream Longbridge request
    /// with an `x-mcp-tool` header (the MCP equivalent of the CLI's `x-cli-cmd`),
    /// so server-side stats can attribute requests per tool. Absent outside a
    /// tool call (e.g. server init), in which case no tag is added.
    pub(crate) static CURRENT_TOOL: &'static str;

    /// Server-side rate-limit retry slot, scoped by `call_tool` around each
    /// attempt of a read-only tool that may still be retried. When that attempt
    /// fails with a backoff-class error, [`measured_tool_call`] records the
    /// suggested delay here *instead of* counting the failure, and `call_tool`
    /// tries again (see [`RATE_LIMIT_ATTEMPTS`]).
    static BACKOFF_RETRY: std::cell::Cell<Option<std::time::Duration>>;
}

/// Delay before a server-side retry when the upstream message gives no usable
/// hint, and the bounds applied to a hint it does give.
const BACKOFF_DEFAULT: std::time::Duration = std::time::Duration::from_millis(500);
const BACKOFF_MIN: std::time::Duration = std::time::Duration::from_millis(200);
const BACKOFF_MAX: std::time::Duration = std::time::Duration::from_millis(1500);

/// Attempts a read-only call gets when the upstream rate-limits it: the first
/// and up to three retries, each after the suggested delay plus a random share
/// of it, all within [`RATE_LIMIT_BUDGET`].
///
/// The gateway limits each member per endpoint (about 2 calls a second for
/// the screener and filings). Clients call tools in parallel, so the calls of
/// one burst failed together and, retried once after the same delay, failed
/// together again: in the week to 2026-12-14 about 95% of `screener_search`
/// and `filings` failures were these 429s. The jitter spreads a burst out.
/// It is per request on purpose: the server keeps no state between calls and
/// runs as several replicas, so it cannot pace a member across them. A member
/// over the limit for longer than the budget still meets the gateway's 429.
const RATE_LIMIT_ATTEMPTS: usize = 4;

/// The longest a read-only call spends waiting on rate-limit retries.
const RATE_LIMIT_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

/// `delay` plus a random share of it, up to double: calls of one burst that
/// were refused together come back at different times.
fn jittered(delay: std::time::Duration) -> std::time::Duration {
    use std::hash::{BuildHasher, Hasher};
    let random = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    delay + delay.mul_f64((random % 1_000) as f64 / 1_000.0)
}

/// How long to wait before retrying a rate-limited call. Reads the wait the
/// upstream suggests — "请 0.4 秒后重试" (429002; also the traditional-Chinese
/// "秒後重試" variant) or "retry after: 1s" — and
/// clamps it; 429003's "minimum interval … 0.02 seconds" is an interval, not a
/// wait, so it (like any unparseable text) falls back to [`BACKOFF_DEFAULT`].
fn backoff_delay(message: &str) -> std::time::Duration {
    fn number_before(text: &str, suffix: &str) -> Option<f64> {
        let head = text[..text.find(suffix)?].trim_end();
        let start = head
            .rfind(|c: char| !(c.is_ascii_digit() || c == '.'))
            .map_or(0, |i| {
                i + head[i..].chars().next().map_or(1, char::len_utf8)
            });
        head[start..].parse().ok()
    }
    fn number_after(text: &str, prefix: &str) -> Option<f64> {
        let tail = text[text.find(prefix)? + prefix.len()..].trim_start();
        let end = tail
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(tail.len());
        tail[..end].parse().ok()
    }
    number_before(message, "秒后重试")
        .or_else(|| number_before(message, "秒後重試"))
        .or_else(|| number_after(message, "retry after:"))
        .filter(|secs| secs.is_finite() && *secs >= 0.0)
        .map_or(BACKOFF_DEFAULT, |secs| {
            std::time::Duration::from_secs_f64(secs).clamp(BACKOFF_MIN, BACKOFF_MAX)
        })
}

/// Cheap per-call correlation id for [`measured_tool_call`]'s log lines.
/// Not a request id — `rmcp`'s `RequestContext::id` isn't in scope this deep
/// without threading it through every one of the ~110 `#[tool]` call sites —
/// just enough to pair up one call's classification and detail log lines
/// when another concurrent call to the same tool interleaves in the stream.
fn next_call_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

async fn measured_tool_call<F, Fut>(
    name: &'static str,
    params: String,
    f: F,
) -> Result<CallToolResult, McpError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<CallToolResult, McpError>>,
{
    CURRENT_TOOL
        .scope(name, async move {
            let start = std::time::Instant::now();
            let result = f().await;
            let duration = start.elapsed().as_secs_f64();
            // A rate-limited first attempt that `call_tool` is about to retry
            // is not a client-visible failure: hand it the delay and record
            // nothing, so the retry's outcome is the one that gets counted.
            let deferred = match &result {
                // A per-tool no-data code (e.g. 2601500 on consensus) is
                // terminal: retrying only delays the placeholder.
                Err(err) if is_backoff(err) && !is_terminal_for(name, err) => BACKOFF_RETRY
                    .try_with(|slot| {
                        let delay =
                            backoff_delay(upstream_message_of(err).unwrap_or(err.message.as_ref()));
                        slot.set(Some(delay));
                    })
                    .is_ok(),
                _ => false,
            };
            if deferred {
                return Ok(tool_error(name, result.as_ref().unwrap_err()));
            }
            // Terminal no-access/no-data conditions reach the client as an
            // `isError:false` placeholder (see `tool_error`), so they are not
            // errors from the client's point of view either; they are counted
            // in `mcp_tool_terminal_degraded_total` instead.
            let is_error = matches!(&result, Err(err) if !is_terminal_for(name, err));
            crate::metrics::record_tool_call(name, duration, is_error);
            // Failures only — this is the choke point every `#[tool]` method
            // routes through via `measured_tool_call(name, ...)`, so it's
            // cheaper to log here once than at each of the 100+ call sites.
            // Success volume (rate, latency) is already covered by the metric
            // just above; a log line per successful call would just duplicate
            // that at far higher, harder-to-query volume for a hosted,
            // multi-tenant server.
            if let Err(err) = &result {
                let code = err.code.0;
                let elapsed_ms = (duration * 1000.0) as u64;
                // Same task-local `record_tool_call` labels the metric with, so
                // failures can be sliced by originating client in logs too (the
                // "error_code drill-down by client" half of the telemetry). It
                // also doubles as a propagation check: if this reads `unknown`
                // in prod, the metric's `client` label is `unknown` as well.
                let client = crate::metrics::CURRENT_CLIENT
                    .try_with(|c| *c)
                    .unwrap_or("unknown");
                // `tool` name alone isn't unique on a hosted, multi-tenant
                // server — two concurrent calls to the same tool can each
                // fail and interleave their log lines. `call_id` is the only
                // field shared between this call's classification line and
                // its detail line below, so a reader can still pair them up.
                let call_id = next_call_id();
                // A bad-argument call (typo'd symbol, malformed date — the
                // kind rmcp's own arg deserialization doesn't catch, so it
                // reaches this closure and comes back as INVALID_PARAMS) is a
                // routine, expected event on a hosted multi-tenant server,
                // not an incident. Logging it at the same severity as a real
                // backend failure would drown WARN-based alerting in normal
                // user typos; downgrade that class — and its detail line
                // below, so enabling payload logging doesn't quietly bring
                // WARN-level noise back — to INFO, and keep WARN for
                // everything else (auth, upstream, internal).
                let routine = err.code == rmcp::model::ErrorCode::INVALID_PARAMS;
                // The message text is our own short, structured error string
                // on almost every path; `src/error.rs` sanitizes the one
                // `longbridge` SDK variant that would otherwise embed a raw
                // upstream HTTP response body verbatim (both here and in
                // `tool_error`'s client-facing text below). `params` is the
                // caller's own input (a symbol, an order quantity, ...) —
                // not upstream content, but still account-identifying enough
                // to withhold by default. This target stays capped off by
                // default (`logging.rs`'s `PAYLOAD_CAPS`) as a second line of
                // defense for any error path that sanitizer doesn't cover.
                // `truncate_chars(...)` is inlined into the macro call, not
                // pre-bound to a local, so it's only evaluated when the
                // target is actually enabled.
                if routine {
                    tracing::info!(
                        tool = name,
                        client,
                        call_id,
                        elapsed_ms,
                        code,
                        "tool call rejected"
                    );
                    tracing::info!(
                        target: "longbridge_mcp::tools::error_detail",
                        tool = name,
                        call_id,
                        params = %truncate_chars(&params, 500),
                        error = %truncate_chars(err.message.as_ref(), 300),
                        "tool call error detail"
                    );
                } else {
                    tracing::warn!(
                        tool = name,
                        client,
                        call_id,
                        elapsed_ms,
                        code,
                        "tool call failed"
                    );
                    tracing::warn!(
                        target: "longbridge_mcp::tools::error_detail",
                        tool = name,
                        call_id,
                        params = %truncate_chars(&params, 500),
                        error = %truncate_chars(err.message.as_ref(), 300),
                        "tool call error detail"
                    );
                }
            }
            // The request was routed and the tool ran, so a failure here is a
            // tool-level error, not a protocol one. MCP clients render protocol
            // errors opaquely ("tool result missing due to internal error"),
            // which hides the reason from the model and denies it any chance to
            // correct the call. Returning `isError` puts the message in front of
            // the model instead. Protocol errors stay with the framework, which
            // rejects unroutable calls (unknown tool, unparseable arguments)
            // before this wrapper is ever reached.
            Ok(result.unwrap_or_else(|err| tool_error(name, &err)))
        })
        .await
}

/// Render a failed tool call as a caller-visible structured envelope.
///
/// Non-terminal errors return an `isError` JSON envelope
/// (`error_code`/`message`/`recoverable`/`hint`/`data`) so the consumer can act
/// on `recoverable`. `structured_content` is left unset on this path: a tool that
/// declares an `outputSchema` must not return structured content that fails to
/// match it, and an error payload never does.
///
/// The two known *terminal* quote conditions (301604 no-access, 301603 no-quotes)
/// instead return a schema-valid `isError:false` success so they are not counted
/// as tool-result errors, with a `note` making clear the empty payload is a
/// permission/no-data placeholder — not real quote data.
fn tool_error(name: &str, err: &McpError) -> CallToolResult {
    let upstream = upstream_message_of(err).unwrap_or_else(|| err.message.as_ref());
    let message = if is_no_data(name, err) && upstream.contains("internal server error") {
        // The gateway's generic text for a masked "record not found".
        "no data available for this symbol"
    } else {
        upstream
    };
    if is_terminal_for(name, err) {
        // Count the degraded condition (tools that return the error to
        // `measured_tool_call` land here instead of calling `terminal_none_ok`).
        crate::metrics::record_terminal_degraded(name, openapi_error_code_of(err));
        let envelope = serde_json::json!({
            "error_code": error_code_of(err),
            "error_reason": error_reason_of(name, err),
            "message": message,
            "recoverable": "none",
            "hint": terminal_hint(name, err),
            "note": terminal_note(name, err),
        });
        return CallToolResult::success(vec![ContentBlock::text(envelope.to_string())]);
    }

    // A write that got no response may still have been executed upstream
    // (the order placed, the alert created); resending it could do it twice.
    // Only a rate limit proves the write was rejected unexecuted; a timeout or
    // a 5xx (also classed "backoff" for reads) leaves it unknown.
    let recoverable = recoverable_of(err);
    let (recoverable, hint) =
        if recoverable == "backoff" && !is_rate_limit(err) && !is_read_only_tool(name) {
            ("none", Some(UNCONFIRMED_WRITE_HINT))
        } else {
            (
                recoverable,
                us_ap_only_hint(name, err)
                    .or_else(|| news_keyword_hint(name, err))
                    .or_else(|| error_hint(err)),
            )
        };
    let envelope = serde_json::json!({
        "error_code": error_code_of(err),
        "error_reason": error_reason_of(name, err),
        "message": message,
        "recoverable": recoverable,
        "hint": hint,
        "data": envelope_data(err),
    });
    CallToolResult::error(vec![ContentBlock::text(envelope.to_string())])
}

/// The `data` of a failed call's envelope: the account channel behind an
/// account-channel restriction, so a client can tell which channel was
/// refused; `null` for every other error.
fn envelope_data(err: &McpError) -> serde_json::Value {
    err.data
        .as_ref()
        .and_then(|d| d.get("account_channel_restricted"))
        .cloned()
        .unwrap_or(serde_json::Value::Null)
}

/// Hint for a write tool whose request got no response.
const UNCONFIRMED_WRITE_HINT: &str = "Hint: this write ended without a confirmed result (no \
     response, a timeout or a server error), so it may or may not have taken effect upstream. \
     Do NOT resend it: first check the current state (e.g. today_orders for an order) and only \
     retry if the change is not there.";

/// A rate-limit rejection (429xxx or its message text): the request was
/// refused before doing anything, so even a write can be resent.
fn is_rate_limit(err: &McpError) -> bool {
    let msg = err.message.to_lowercase();
    openapi_error_code_of(err).is_some_and(|c| (429_000..430_000).contains(&c))
        || [
            "rate limit",
            "too frequent",
            "区间调用上限",
            "最小间隔",
            "區間調用上限",
            "最小間隔",
        ]
        .iter()
        .any(|needle| msg.contains(needle))
}

/// Whether `name` is a registered read-only tool. Unknown names count as
/// writes, the cautious side.
fn is_read_only_tool(name: &str) -> bool {
    cached_router()
        .get(name)
        .and_then(|tool| tool.annotations.as_ref())
        .and_then(|annotations| annotations.read_only_hint)
        == Some(true)
}

/// `(requested, limit)` when `err` is 301607 "history candlestick symbol count
/// out of limit" with a non-zero limit already reached — the account's
/// per-period quota of distinct symbols is used up. (`limit:0` means no history
/// entitlement at all and is handled as a terminal no-access placeholder.)
fn history_quota_exhausted(err: &McpError) -> Option<(u64, u64)> {
    if openapi_error_code_of(err) != Some(301_607) {
        return None;
    }
    let text = upstream_message_of(err).unwrap_or(err.message.as_ref());
    let tail = &text[text.find("requested:")? + "requested:".len()..];
    let (requested, rest) = tail.split_once("/limit:")?;
    let limit: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let (requested, limit) = (requested.trim().parse().ok()?, limit.parse().ok()?);
    (limit > 0 && requested >= limit).then_some((requested, limit))
}

/// The `note` on a terminal no-data placeholder: missing fundamental data is
/// not a permission problem, so it gets its own wording.
fn terminal_note(name: &str, err: &McpError) -> &'static str {
    if is_no_data(name, err) {
        "There is NO such data — this is a no-data placeholder, not an empty result set to \
         retry. Tell the user the data isn't available."
    } else {
        "These fields are EMPTY because access was denied or no data exists — NOT because the \
         values are zero. This is a permission/no-data placeholder, not a real quote. Tell the \
         user they lack the required market-data access (or that no data exists); do not \
         present the empty values as real."
    }
}

/// The hint on a terminal placeholder: per-tool no-data codes get the no-data
/// hint (`error_hint` has no tool name to tell them from internal errors).
fn terminal_hint(name: &str, err: &McpError) -> Option<&'static str> {
    if is_no_data(name, err) {
        Some(NO_DATA_HINT)
    } else {
        error_hint(err)
    }
}

/// Business error codes matched structurally in `error_hint()` — see
/// `Error::openapi_error_code()`, which populates `McpError::data` with
/// `{"openapi_error_code": ...}` for any error that wraps a `longbridge`
/// business error. Preferred over string-matching the display text, which
/// can misfire on an unrelated field (trace id, order id) that happens to
/// contain the same digits.
const NO_QUOTE_ACCESS_CODE: i64 = 301604;

/// `lb-fundamental-app`'s "no record" code: the gateway masks it as HTTP 500
/// `internal server error`, but its logs show only `get company: record not
/// found` (financial statements) and `get security: security meta not found`
/// (institution ratings/views) behind it — the symbol simply has no such data.
const NO_FUNDAMENTAL_DATA_CODE: i64 = 2_601_400;

/// Codes that mean "no such data" only on particular tools. The gateway masks
/// the real reason as `internal server error`; its logs show:
/// - 2601500 on `consensus`: `CompanySecurity not found`
/// - 1901107 on `topic_detail`: "the content does not exist or has been deleted"
///
/// On other tools 2601500 stays a retryable internal error.
const NO_DATA_CODES_BY_TOOL: &[(&str, i64)] =
    &[("consensus", 2_601_500), ("topic_detail", 1_901_107)];

/// True when `err` means "this data does not exist" for this tool: the global
/// no-record code, or a code listed for this tool in [`NO_DATA_CODES_BY_TOOL`].
fn is_no_data(name: &str, err: &McpError) -> bool {
    let code = openapi_error_code_of(err);
    code == Some(NO_FUNDAMENTAL_DATA_CODE)
        || code.is_some_and(|c| NO_DATA_CODES_BY_TOOL.contains(&(name, c)))
}

/// True when `err` is answered with an `isError:false` placeholder instead of
/// an error: terminal quote access/no-data conditions, or [`is_no_data`].
fn is_terminal_for(name: &str, err: &McpError) -> bool {
    is_terminal_none(err) || is_no_data(name, err)
}

const NO_DATA_HINT: &str = "Hint: there is no data of this kind for this symbol or id \
     (nothing filed, no coverage, or it is unknown or was deleted). Retrying or changing \
     parameters won't help — tell the user the data isn't available.";

/// The envelope's `error_code`: the upstream business code (a number) when
/// there is one, else a string — a tool-supplied `data.error_code` (e.g.
/// `invalid_tech_values`), or the MCP error class — never `null`, so a caller
/// can always branch on it.
fn error_code_of(err: &McpError) -> serde_json::Value {
    if let Some(code) = openapi_error_code_of(err) {
        return code.into();
    }
    if let Some(code) = err
        .data
        .as_ref()
        .and_then(|d| d.get("error_code"))
        .and_then(|c| c.as_str())
    {
        return code.into();
    }
    let class = match err.code {
        rmcp::model::ErrorCode::INVALID_PARAMS => "invalid_params",
        rmcp::model::ErrorCode::INVALID_REQUEST => "invalid_request",
        rmcp::model::ErrorCode::METHOD_NOT_FOUND => "method_not_found",
        _ => "internal_error",
    };
    class.into()
}

/// The envelope's `error_reason`: what happened, as one of
/// [`support::output_contract::ERROR_REASONS`], so a caller can branch on it
/// whatever the upstream code. `error_code` keeps the upstream number or the
/// tool's own code; `recoverable` says what to do about it.
fn error_reason_of(name: &str, err: &McpError) -> &'static str {
    if let Some(reason) = err
        .data
        .as_ref()
        .and_then(|d| d.get("error_code"))
        .and_then(|c| c.as_str())
        .and_then(reason_for_code)
    {
        return reason;
    }
    let code = openapi_error_code_of(err);
    if is_no_data(name, err) {
        "no_data"
    } else if history_quota_exhausted(err).is_some() {
        "history_quota_exhausted"
    } else if is_index_unsupported(err) {
        "index_unsupported"
    } else if code == Some(403_308) || err.message.contains("not in authorized scopes") {
        "scope_missing"
    } else if is_terminal_none(err) {
        if code == Some(301_603) {
            "no_quote_data"
        } else if code == Some(301_607) {
            "no_history_access"
        } else {
            "no_quote_access"
        }
    } else if is_rate_limit(err) {
        "rate_limited"
    } else {
        reason_for_recoverable(recoverable_of(err)).unwrap_or(match err.code {
            rmcp::model::ErrorCode::INVALID_PARAMS => "invalid_params",
            rmcp::model::ErrorCode::INVALID_REQUEST => "invalid_request",
            _ if code.is_some() => "upstream_error",
            _ => "internal_error",
        })
    }
}

/// The tool error code of a record-detail lookup upstream failed with an
/// ambiguous code (an unknown id or an outage): `upstream_unavailable`,
/// `backoff`, and never `fix_params` or `no_data`, so a model does not report
/// the record as missing.
pub(crate) const DETAIL_LOOKUP_FAILED: &str = "detail_lookup_failed";

/// The tool error code of a call refused because the session has no bearer
/// token (a token-less `/agent` session): `reauth`, with a hint to call
/// `authenticate`.
const NOT_AUTHENTICATED: &str = "not_authenticated";

/// The tool error code in `err`'s data (e.g. `invalid_tech_values`), if any.
fn tool_error_code_of(err: &McpError) -> Option<&str> {
    err.data.as_ref()?.get("error_code")?.as_str()
}

/// The `error_reason` of an error code this server sets itself.
fn reason_for_code(code: &str) -> Option<&'static str> {
    Some(match code {
        "dc_region_restricted" => "region_restricted",
        "account_channel_restricted" => "account_restricted",
        "papertrading_real_money_token" => "wrong_account_mode",
        "tool_not_on_endpoint" => "not_available",
        NOT_AUTHENTICATED => "unauthorized",
        "news_not_found" => "no_data",
        "no_quote_access" => "no_quote_access",
        "jq_sandbox_busy" | "jq_sandbox_unavailable" | DETAIL_LOOKUP_FAILED => {
            "upstream_unavailable"
        }
        "invalid_arguments"
        | "invalid_tech_values"
        | "too_many_symbols"
        | "screener_rejected"
        | "jq_syntax_error"
        | "jq_filter_error"
        | "invalid_params" => "invalid_params",
        "invalid_request" => "invalid_request",
        "internal_error" => "internal_error",
        _ => return None,
    })
}

/// The `error_reason` implied by a `recoverable` action, for the actions that
/// name one cause.
fn reason_for_recoverable(recoverable: &str) -> Option<&'static str> {
    match recoverable {
        "reauth" => Some("auth_expired"),
        "unauthorized" => Some("unauthorized"),
        "backoff" => Some("upstream_unavailable"),
        "fix_params" => Some("invalid_params"),
        _ => None,
    }
}

/// The structured `openapi_error_code` from `McpError::data`, when present.
fn openapi_error_code_of(err: &McpError) -> Option<i64> {
    err.data.as_ref()?.get("openapi_error_code")?.as_i64()
}

/// The bare upstream message stashed by `Error::clean_message` (see
/// `src/error.rs`), used for the client-facing envelope `message` in place of
/// the SDK's `Debug`-wrapped display text. `None` falls back to `err.message`.
fn upstream_message_of(err: &McpError) -> Option<&str> {
    err.data.as_ref()?.get("upstream_message")?.as_str()
}

/// Needles for [`matches_error_class`]. A named struct (rather than two
/// adjacent `&[&str]` parameters) so a future call site can't silently swap
/// `text`/`numeric` — a transposed pair of same-typed positional args would
/// still compile, quietly reintroducing the numeric-substring false-positive
/// risk this whole mechanism exists to avoid.
struct ErrorClassNeedles<'a> {
    /// Descriptive phrases, safe to match unconditionally: these don't
    /// plausibly appear as substrings of an unrelated field (trace id,
    /// order id) the way a bare 3-6 digit numeric needle can.
    text: &'a [&'a str],
    /// Bare numeric substrings — only matched when no structured code is
    /// present at all, since once we *have* a code, a coincidental digit
    /// match elsewhere in the text is more likely to be a false positive
    /// than a code we simply haven't enumerated.
    numeric: &'a [&'a str],
}

/// True if `err` matches a known error class, either by a structured business
/// code (authoritative — `known_code` decides, e.g. a numeric-range check
/// for a whole code family, not just individually enumerated values) or by
/// `needles` in the display text.
fn matches_error_class(
    code: Option<i64>,
    msg: &str,
    known_code: impl Fn(i64) -> bool,
    needles: ErrorClassNeedles<'_>,
) -> bool {
    code.is_some_and(known_code)
        || needles.text.iter().any(|needle| msg.contains(needle))
        || (code.is_none() && needles.numeric.iter().any(|needle| msg.contains(needle)))
}

/// Actionable follow-up for the error classes users hit most, so the model can
/// either fix the call itself or tell the user what to do.
/// reqwest's text for a request that never got a response (connection reset,
/// DNS or TLS failure, timeout). Transient: read-only tools retry it once, and
/// the model is told to retry rather than give up.
const TRANSPORT_ERROR: &str = "error sending request";

fn error_hint(err: &McpError) -> Option<&'static str> {
    if tool_error_code_of(err) == Some(NOT_AUTHENTICATED) {
        return Some(
            "Hint: this session is not signed in. Call the `authenticate` tool to sign in, then \
             retry this call.",
        );
    }
    if err.code == rmcp::model::ErrorCode::INVALID_PARAMS {
        return Some(
            "Hint: check the argument values against this tool's input schema, then retry.",
        );
    }
    if is_index_unsupported(err) {
        return Some(
            "Hint: this data is not available for an index (e.g. HSI.HK, .DJI.US); the symbol \
             itself is correct. Do not retry with another spelling: use a stock or ETF instead, \
             or tell the user this data isn't available for indices.",
        );
    }

    let code = openapi_error_code_of(err);
    let msg = err.message.to_lowercase();

    if msg.contains(TRANSPORT_ERROR) {
        return Some(
            "Hint: a transient network error reaching the upstream service (the request got no \
             response). Wait a moment and retry the same call.",
        );
    }
    if msg.contains("script syntax error") {
        return Some(
            "Hint: the script did not parse. Scripts are Navi unless `language` is `pine`: \
             start with `indicator(\"Name\");`, end statements with `;`, declare variables with \
             `let`, and pass named arguments as `name: value`. Send PineScript with \
             `language: \"pine\"`.",
        );
    }
    // 301600 is a generic invalid-request code, so this matches on the text.
    if msg.contains("invalid symbol") || msg.contains("symbol not found") {
        return Some(
            "Hint: the symbol is not recognised. Use <CODE>.<MARKET> with market US, HK, SH, \
             SZ or SG — e.g. AAPL.US, 700.HK, 600519.SH, D05.SG; indexes as .SPX.US / \
             HSI.HK / STI.SG. Other markets (.TW, .JP, .KS, FX pairs, crypto) are not \
             covered, and OTC tickers, delisted codes and expired options also fail; tell the \
             user instead of retrying variants.",
        );
    }

    // A paper-trading request refused for a real-money token. Checked first:
    // its message mentions the token, which the auth needles below would
    // otherwise read as "reconnect and re-authorize" — advice that cannot
    // help, since the token is valid; it is the wrong account for the mode.
    if err
        .data
        .as_ref()
        .is_some_and(|d| d.get("papertrading_real_money_token").is_some())
    {
        return Some(
            "Hint: paper trading is on, but the signed-in account trades real money, so this \
             order was not sent. Do not retry. Tell the user: to practise, sign in with their \
             paper-trading account; to trade for real, turn paper trading off first.",
        );
    }

    // A tool withheld from the account's channel: refused before routing, with
    // nothing to substitute, so the model must stop rather than look for an
    // equivalent the way the DC-region hint below suggests.
    if err
        .data
        .as_ref()
        .is_some_and(|d| d.get("account_channel_restricted").is_some())
    {
        return Some(
            "Hint: this tool is not available for this account, and no other tool provides the \
             same data. Do not retry and do not look for a substitute; tell the user this \
             feature is not supported for their account.",
        );
    }

    // Checked before the rate-limit class below: `openapi_error_code()` and
    // `dc_region_restricted()` are mutually exclusive on any given
    // `longbridge::Error`, so a DC-region-restricted error always has
    // `code == None` — if this ran after the rate-limit check, its message
    // text (a route path) would be exposed to that check's numeric-needle
    // fallback before this authoritative structured signal gets a chance.
    let is_dc_region_restricted = err
        .data
        .as_ref()
        .is_some_and(|d| d.get("dc_region_restricted").is_some())
        || ["data center", "dcregionrestricted"]
            .iter()
            .any(|needle| msg.contains(needle));
    if is_dc_region_restricted {
        return Some(
            "Hint: this tool is restricted to accounts in a specific data center \
             (US vs. AP/HK). It cannot succeed for this account regardless of retries or \
             arguments — use the equivalent tool for the account's own region instead, or tell \
             the user this data isn't available for their account.",
        );
    }
    if matches_error_class(
        code,
        &msg,
        // Observed rate-limit codes (429002, 429003) share the HTTP
        // 429-Too-Many-Requests prefix also seen elsewhere in this
        // codebase's other business-code families (401xxx/403xxx) — a
        // range check covers sibling codes in the same family that
        // haven't been individually enumerated, instead of requiring an
        // exact-match list that's one upstream addition away from stale.
        |c| (429_000..430_000).contains(&c),
        ErrorClassNeedles {
            text: &[
                "rate limit",
                "区间调用上限",
                "最小间隔",
                "區間調用上限",
                "最小間隔",
            ],
            numeric: &["429002", "429003"],
        },
    ) {
        return Some(
            "Hint: this call was rate-limited by the upstream API. Wait a moment and retry — \
             if this recurs, space out repeated calls rather than firing them back-to-back.",
        );
    }
    if code == Some(NO_FUNDAMENTAL_DATA_CODE) {
        return Some(NO_DATA_HINT);
    }
    if matches_error_class(
        code,
        &msg,
        |c| c == NO_QUOTE_ACCESS_CODE,
        ErrorClassNeedles {
            text: &["no quote access"],
            numeric: &["301604"],
        },
    ) {
        return Some(
            "Hint: the account lacks a market data subscription/permission for this \
             symbol's market. Retrying won't help — tell the user they need to subscribe to \
             the relevant market data package.",
        );
    }
    // Zero-quota history candlestick (301607 with `limit:0`) is a missing
    // entitlement, not an oversized request — the "use fewer symbols" hint below
    // would be actively misleading, so handle it first. (Matches the terminal
    // branch in `is_terminal_none`.)
    if code == Some(301_607)
        && (msg.contains("limit:0")
            || upstream_message_of(err).is_some_and(|m| m.to_lowercase().contains("limit:0")))
    {
        return Some(
            "Hint: this account has no history-candlestick quota (limit:0). The empty result is a \
             permission/subscription gap, not an oversized request — reducing the number of \
             symbols will NOT help. Tell the user their account lacks history market-data access.",
        );
    }
    // 301600 is a generic invalid-request code, so this is matched on its
    // message text only (`trading_days`' range cap; see its description).
    if msg.contains("too many query days")
        || upstream_message_of(err)
            .is_some_and(|m| m.to_lowercase().contains("too many query days"))
    {
        return Some(
            "Hint: the date range is too long for this endpoint. Split it into consecutive shorter \
             ranges and call once per range.",
        );
    }
    if code == Some(310_010) || msg.contains("date range cannot exceed") {
        // history_market_temperature: "The date range cannot exceed three years."
        return Some(
            "Hint: the date range is longer than this endpoint allows (history_market_temperature: \
             at most 3 years). Narrow it, or split it into consecutive ranges and call once per \
             range.",
        );
    }
    if history_quota_exhausted(err).is_some() {
        // Not a per-call size limit: fewer symbols per call will not help.
        return Some(
            "Hint: this account has used up its history-candlestick symbol quota for the current \
             period (requested:N/limit:N — N distinct symbols). Querying more symbols fails until \
             it resets; splitting or retrying the call will not help, and candlesticks, \
             history_candlesticks_by_date and history_candlesticks_by_offset share the same quota, \
             so switching among them will not help either. Symbols already queried this period \
             still work. Tell the user, and suggest a higher market-data package if they need \
             more symbols.",
        );
    }
    if matches_error_class(
        code,
        &msg,
        |c| matches!(c, 301_607 | 701_007),
        ErrorClassNeedles {
            text: &["too many symbols", "exceed_name_length"],
            numeric: &["301607", "701007"],
        },
    ) {
        return Some(
            "Hint: the request exceeded a size limit (too many symbols in one call, or a name \
             that is too long). Retry with fewer symbols per call, or a shorter name.",
        );
    }
    if matches_error_class(
        code,
        &msg,
        |c| (403_000..404_000).contains(&c),
        ErrorClassNeedles {
            text: &["permission", "forbidden", "not authorized", "scope"],
            numeric: &["403"],
        },
    ) {
        return Some(
            "Hint: this is a permission/scope error. The OAuth authorization does not include the \
             scope this API needs. A plain token refresh returns the same scopes and will not \
             help — ask the user to reconnect this MCP server and re-authorize, approving the \
             full set of permissions (watchlist, portfolio, and trading scopes).",
        );
    }
    if matches_error_class(
        code,
        &msg,
        |c| (401_000..402_000).contains(&c),
        ErrorClassNeedles {
            text: &["unauthorized", "token", "expired"],
            numeric: &["401"],
        },
    ) {
        return Some(
            "Hint: the access token is missing, expired, or invalid. Ask the user to reconnect \
             this MCP server to re-authorize, granting the full set of permissions.",
        );
    }
    None
}

/// Classify a failed call by what the caller should do about it: one of
/// `"reauth"`, `"backoff"`, `"fix_params"`, or `"none"`. Defaults to `"none"`
/// so an unrecognized error is never optimistically retried. Matches on the
/// structured business code first, then message-text needles (the codes behind
/// most real traffic — 401103/403308/429003 — are undocumented, so text is a
/// necessary fallback).
fn recoverable_of(err: &McpError) -> &'static str {
    if tool_error_code_of(err) == Some(NOT_AUTHENTICATED) {
        return "reauth";
    }
    if err.code == rmcp::model::ErrorCode::INVALID_PARAMS {
        return "fix_params";
    }
    if tool_error_code_of(err) == Some(DETAIL_LOOKUP_FAILED) {
        return "backoff";
    }
    if history_quota_exhausted(err).is_some() {
        return "none";
    }
    if is_index_unsupported(err) {
        return "none";
    }
    let code = openapi_error_code_of(err);
    let msg = err.message.to_lowercase();

    if matches_error_class(
        code,
        &msg,
        |c| (401_000..402_000).contains(&c) || c == 403_308,
        ErrorClassNeedles {
            text: &[
                "token is expired",
                "token verification failed",
                "not in authorized scopes",
                "unauthorized",
            ],
            numeric: &["401103", "401102", "401003", "403308"],
        },
    ) {
        return "reauth";
    }
    if matches_error_class(
        code,
        &msg,
        |c| {
            (429_000..430_000).contains(&c)
                || matches!(c, 500 | 500_000 | 2_301_500 | 2_601_500 | 202_203 | 408)
        },
        ErrorClassNeedles {
            text: &[
                "rate limit",
                "too frequent",
                "区间调用上限",
                "最小间隔",
                "區間調用上限",
                "最小間隔",
                TRANSPORT_ERROR,
            ],
            numeric: &["429002", "429003"],
        },
    ) {
        return "backoff";
    }
    if matches_error_class(
        code,
        &msg,
        |c| matches!(c, 400 | 301_600 | 301_607 | 310_010 | 701_007),
        ErrorClassNeedles {
            text: &[
                "too many symbols",
                "invalid request",
                "syntax error",
                "exceed_name_length",
                "date range cannot exceed",
            ],
            numeric: &["301607", "301600", "310010", "701007"],
        },
    ) {
        return "fix_params";
    }
    "none"
}

/// Whether upstream refused `err`'s request because the symbol is an index:
/// it answers with `invalid counter id: IX/…` (the index counter-id prefix),
/// although the symbol is well-formed. Some endpoints, e.g. trade statistics,
/// have no data for indices; reading this as "fix the arguments" made models
/// retry the same index in other spellings.
fn is_index_unsupported(err: &McpError) -> bool {
    err.message
        .to_lowercase()
        .contains("invalid counter id: ix/")
}

/// The wait before retrying `err`, a rate-limited call (see [`is_backoff`]).
pub(crate) fn rate_limit_delay(err: &McpError) -> std::time::Duration {
    backoff_delay(upstream_message_of(err).unwrap_or(err.message.as_ref()))
}

/// True when `err` is a rate-limit / too-frequent condition the caller can
/// resolve by waiting and retrying (i.e. `recoverable_of(err) == "backoff"`).
/// Exposed for tools that want to do their own short in-function retry.
pub(crate) fn is_backoff(err: &McpError) -> bool {
    recoverable_of(err) == "backoff"
}

/// True only for the known *terminal* quote conditions that return
/// `isError:false` with a schema-valid empty result: 301604 (no quote access),
/// 301603 (no quotes), and 301607 *with `limit:0`* (the account has zero
/// history-candlestick quota). Deliberately narrow — a bare "no access" needle
/// is omitted so a 403 permission error can't be mistaken for a terminal quote
/// condition, and the `limit:0` guard keeps the *other* 301607 ("too many
/// symbols", `limit`>0) as `fix_params` + count-boundary retry, not terminal.
fn is_terminal_none(err: &McpError) -> bool {
    let code = openapi_error_code_of(err);
    let msg = err.message.to_lowercase();
    // Zero-quota history candlestick: 301607 whose message reports `limit:0`.
    // (Integers carry no leading zeros, so `limit:0` never matches `limit:10`
    // etc.) Checked on both the display text and the clean upstream message.
    if code == Some(301_607)
        && (msg.contains("limit:0")
            || upstream_message_of(err).is_some_and(|m| m.to_lowercase().contains("limit:0")))
    {
        return true;
    }
    matches_error_class(
        code,
        &msg,
        |c| matches!(c, 301_604 | 301_603 | NO_FUNDAMENTAL_DATA_CODE),
        ErrorClassNeedles {
            text: &["no quote access", "no quotes"],
            numeric: &["301604", "301603", "2601400"],
        },
    )
}

/// For the quote-family tools: when `err` is a terminal no-access/no-data quote
/// condition (301604/301603), return the SAME degraded `isError:false` result
/// `tool_error` produces — but as an `Ok` the tool itself returns, so the call
/// is NOT counted as an error by `measured_tool_call` (which keys off the inner
/// `Result::is_err()`, before `tool_error` runs). Returns `None` for every other
/// error, which the caller must propagate as `Err` unchanged.
///
/// Kept in sync with `tool_error`'s terminal branch: the `note`/`recoverable`
/// fields must match that path. The envelope is matched to the error branch
/// of the tool's output contract when `structuredContent` is attached.
pub(crate) fn terminal_none_ok(name: &str, err: &McpError) -> Option<CallToolResult> {
    if !is_terminal_for(name, err) {
        return None;
    }
    // Observability: the error rate deliberately won't show these, so count them
    // separately — each one is still a user who got no data.
    crate::metrics::record_terminal_degraded(name, openapi_error_code_of(err));
    let message = upstream_message_of(err).unwrap_or_else(|| err.message.as_ref());
    let envelope = serde_json::json!({
        "error_code": error_code_of(err),
        "error_reason": error_reason_of(name, err),
        "message": message,
        "recoverable": "none",
        "hint": terminal_hint(name, err),
        "note": terminal_note(name, err),
    });
    Some(CallToolResult::success(vec![ContentBlock::text(
        envelope.to_string(),
    )]))
}

mod alert;
mod atm;
mod authenticate;
mod calendar;
mod content;
mod dca;
pub(crate) use jq_sandbox::{
    is_worker_invocation as is_jq_worker_invocation, worker_main as jq_worker_main,
};

mod fund;
mod fundamental;
mod fx;
#[cfg(test)]
mod governance;
mod grid;
mod ipo;
mod jq;
mod jq_sandbox;
mod macrodata;
mod market;
mod meta;
mod output;
mod portfolio;
mod profile;
mod quant;
mod quote;
mod reward;
mod screener;
mod search;
mod sharelist;
mod signal;
mod statement;
mod support;

/// What this connection may see of the skills served over MCP: mutating
/// skills are hidden on the read-only endpoint, and the account's data center
/// picks the copy that names the tools it cannot use. Unauthenticated callers
/// get the AP copy, like the default tool list.
async fn skills_view(context: &RequestContext<RoleServer>) -> support::skills::View {
    let region = match extract_context(context) {
        Ok(mctx) => mctx.dc_region().await.into(),
        Err(_) => support::skills::Region::Ap,
    };
    support::skills::View {
        read_only: restricted_version(context).is_some(),
        region,
    }
}

/// Load the skills served over MCP (if configured) and start reloading them
/// on the configured interval. See `support::skills`.
pub fn init_skills() {
    support::skills::enabled();
    support::skills::spawn_reload();
}
mod trade;

/// Helper to build a JSON Schema `Arc<JsonObject>` from a `JsonSchema`-derived
/// type, suitable for passing to `#[tool(output_schema = ...)]`.
fn schema_for<T>() -> std::sync::Arc<rmcp::model::JsonObject>
where
    T: rmcp::schemars::JsonSchema + 'static,
{
    rmcp::handler::server::common::schema_for_output::<T>()
}

/// `tool name -> full output schema`, built once from the uncompacted tool list
/// so nested `properties`/`required` survive. Backs `attach_structured`.
fn output_schema_map()
-> &'static std::collections::HashMap<String, std::sync::Arc<rmcp::model::JsonObject>> {
    static MAP: std::sync::OnceLock<
        std::collections::HashMap<String, std::sync::Arc<rmcp::model::JsonObject>>,
    > = std::sync::OnceLock::new();
    MAP.get_or_init(|| {
        all_tools_full_cached()
            .iter()
            .filter_map(|t| {
                t.output_schema
                    .as_ref()
                    .map(|s| (t.name.to_string(), s.clone()))
            })
            .collect()
    })
}

/// Longbridge MCP tool server (stateless).
#[derive(Debug, Clone)]
pub struct Longbridge;

pub(crate) fn tool_result(json: String) -> CallToolResult {
    // Keep object responses available to clients as structured content.
    // Optional jq projection replaces both representations together.
    let structured = serde_json::from_str::<serde_json::Value>(&json)
        .ok()
        .filter(serde_json::Value::is_object);
    let mut result = CallToolResult::success(vec![ContentBlock::text(json)]);
    result.structured_content = structured;
    result
}

fn tool_json<T>(value: &T) -> Result<CallToolResult, McpError>
where
    T: serde::Serialize,
{
    let json = to_tool_json(value).map_err(Error::Serialize)?;
    Ok(tool_result(json))
}

/// Per-request context extracted from HTTP headers.
pub struct McpContext {
    pub token: String,
    pub language: Option<String>,
    /// The originating MCP client's `User-Agent` (e.g. `claude-code/2.1.89 (cli)`),
    /// when the client sent one. Some clients (e.g. Codex) send none.
    pub client_user_agent: Option<String>,
    /// Extra headers to forward to upstream Longbridge services.
    pub extra_headers: Vec<(String, String)>,
}

impl McpContext {
    /// This server's own identity as an RFC 9110 product token.
    const SELF_USER_AGENT: &'static str = concat!("longbridge-mcp/", env!("CARGO_PKG_VERSION"));

    /// Builds the upstream `User-Agent` as an RFC 9110 product-token chain: the
    /// originating MCP client's UA (when present) followed by this server's own
    /// token, e.g. `claude-code/2.1.89 (cli) longbridge-mcp/0.4.6`. Acting as a
    /// proxy, we append our token rather than inventing a custom header, so the
    /// backend sees both the client and this server in a single standard field.
    /// Falls back to just our token when the client sent no UA.
    fn user_agent(&self) -> String {
        match self.client_user_agent.as_deref() {
            Some(ua) if !ua.trim().is_empty() => format!("{ua} {}", Self::SELF_USER_AGENT),
            _ => Self::SELF_USER_AGENT.to_string(),
        }
    }

    /// Whether the deployment configured an explicit upstream HTTP host, via
    /// either name the SDK honours: `LONGBRIDGE_HTTP_URL` or the legacy
    /// `LONGPORT_HTTP_URL` alias (the SDK's `env_var` tries the former then the
    /// latter). An empty or non-UTF8 value counts as unset — it is not a usable
    /// host, and pinning the global gateway is safer than deferring to a broken
    /// override. The SDK also reads a `.env` file, but that is a dev-only
    /// convenience not present in the deployments this decision protects.
    fn http_url_override_configured() -> bool {
        ["LONGBRIDGE_HTTP_URL", "LONGPORT_HTTP_URL"]
            .iter()
            .filter_map(|name| std::env::var(name).ok())
            .any(|value| !value.is_empty())
    }

    /// Pure pin decision, split out so it can be unit-tested without mutating
    /// the process environment (which the crate forbids via `unsafe`).
    ///
    /// `pinned_env` is true for canary and mainland — dedicated environments
    /// pinned unconditionally (nothing in the environment may influence them),
    /// so both REST and WS share the pinned host. Otherwise (production) pin
    /// only a `us_` credential that has no configured upstream — the safety net
    /// for the global gateway. A configured upstream (a regional `-hk` / `-us`
    /// cluster) always wins, and a non-`us_` credential is always left to the
    /// SDK.
    fn should_pin(pinned_env: bool, override_configured: bool, is_us: bool) -> bool {
        pinned_env || (!override_configured && is_us)
    }

    /// Whether the caller asked for paper trading, via an `x-papertrading`
    /// request header.
    ///
    /// `true` and `1` both count; any other value, and an absent header, mean
    /// real money. Keys arrive lower-cased from [`collect_headers`].
    ///
    /// Trusting a client header is safe in the one direction that matters:
    /// the flag only ever *narrows* what a token may do. Upstream rejects a
    /// paper-trading request made with a real-money token, so a spurious
    /// header fails the call rather than routing it somewhere unexpected.
    fn papertrading_requested(headers: &[(String, String)]) -> bool {
        headers.iter().any(|(key, value)| {
            let value = value.trim();
            key == "x-papertrading" && (value.eq_ignore_ascii_case("true") || value == "1")
        })
    }

    /// Whether this request's upstream must be pinned to [`crate::endpoints`]
    /// rather than left to the SDK's own env/geolocation resolution.
    ///
    /// Canary and mainland pin all three URLs together (deterministic, no
    /// drift). On production, when this declines to pin, the SDK resolves each
    /// URL independently — a deployment that configures only some of them can
    /// split REST and WS across hosts, so a regional cluster should configure
    /// them consistently (or set `LONGBRIDGE_REGION`, which also selects the
    /// pinned mainland environment).
    fn pin_upstream(&self) -> bool {
        let pinned_env = matches!(
            crate::endpoints::current(),
            crate::endpoints::Environment::Canary | crate::endpoints::Environment::Mainland
        );
        Self::should_pin(
            pinned_env,
            Self::http_url_override_configured(),
            longbridge::DcRegion::from_credential(&self.token) == longbridge::DcRegion::Us,
        )
    }

    /// Build an SDK `Config` for this request. See `pin_upstream` for
    /// when the three upstream URLs are pinned versus left to the SDK.
    pub fn create_config(&self) -> Arc<longbridge::Config> {
        Arc::new(self.build_config(false))
    }

    /// Build an `AssetContext` for the AP account tools (bank cards, eDDA,
    /// stock transfers, deposits, withdrawals, rewards).
    ///
    /// These tools used to call the gateway through [`Self::create_http_client`],
    /// so the context forwards the client's headers the same way, including
    /// the [`Self::accept_language`] fallback.
    pub fn create_asset_context(&self) -> longbridge::asset::AssetContext {
        longbridge::asset::AssetContext::new(Arc::new(self.build_config(true)))
    }

    /// The SDK `Config` behind [`Self::create_config`]; with `forward_headers`
    /// it also carries the client's forwarded headers (see
    /// [`Self::create_asset_context`]).
    fn build_config(&self, forward_headers: bool) -> longbridge::Config {
        let mut config =
            longbridge::Config::from_oauth(longbridge::oauth::OAuth::from_token(&self.token))
                .dont_print_quote_packages()
                .enable_overnight();
        if forward_headers {
            // Set before this server's own headers below, which win, as in
            // `create_http_client`.
            for (key, value) in &self.extra_headers {
                config = config.header(key.as_str(), value.as_str());
            }
            config = config.header("accept-language", self.accept_language());
        }
        // Identify MCP-originated requests on the Context path (REST and
        // WebSocket upgrades), mirroring how longbridge-cli tags itself.
        config = config.header("user-agent", self.user_agent());
        if self.pin_upstream() {
            config = config
                .http_url(crate::endpoints::http_url())
                .quote_ws_url(crate::endpoints::quote_ws_url())
                .trade_ws_url(crate::endpoints::trade_ws_url());
        }
        if Self::papertrading_requested(&self.extra_headers) {
            config = config.enable_papertrading();
        }
        config = config.language(self.upstream_language());
        // Tag the originating tool so server-side stats can attribute Context
        // (REST + WS upgrade) requests per tool, mirroring the CLI's x-cli-cmd.
        if let Ok(tool) = CURRENT_TOOL.try_with(|t| *t) {
            config = config.header("x-mcp-tool", tool);
        }
        config
    }

    /// The language upstream answers in, from the preferred tag of the
    /// client's `accept-language`, or [`DEFAULT_ACCEPT_LANGUAGE`](crate::tools::support::language::DEFAULT_ACCEPT_LANGUAGE) when it names
    /// none (upstream's own default is Chinese, which a model answering in
    /// English then has to translate). Anything but Chinese is English.
    pub fn upstream_language(&self) -> Language {
        upstream_language_for(self.language.as_deref())
    }

    /// The `accept-language` sent upstream: [`Self::upstream_language`] as one
    /// tag (`en`, `zh-CN` or `zh-HK`), in place of the client's own header.
    /// Every path then asks for the same language, the SDK contexts and the
    /// forwarded REST calls alike, whatever upstream does with a language it
    /// does not offer (`ja-JP`) or a weighted list.
    pub fn accept_language(&self) -> &'static str {
        language_tag(self.upstream_language())
    }

    /// Build an SDK `HttpClient` for this request. The base URL follows the same
    /// rule as [`McpContext::create_config`] (`pin_upstream`): when pinned, REST
    /// and the WebSocket share the pinned host. When not pinned, both are left to
    /// the SDK, which resolves REST and each WS URL independently — so they only
    /// stay co-located if the deployment configures its upstreams consistently.
    pub fn create_http_client(&self) -> longbridge::httpclient::HttpClient {
        let mut http_config = longbridge::httpclient::HttpClientConfig::from_oauth(
            longbridge::oauth::OAuth::from_token(&self.token),
        );
        if self.pin_upstream() {
            http_config = http_config.http_url(crate::endpoints::http_url());
        }
        let mut client = longbridge::httpclient::HttpClient::new(http_config);
        // NOTE: This is very important for passing headers to upstream Longbridge services.
        // Do not remove this unless you have a good reason and know exactly which headers to forward instead.
        for (key, value) in &self.extra_headers {
            client = client.header(key.as_str(), value.as_str());
        }
        client = client.header("accept-language", self.accept_language());
        // Tag the originating tool so server-side stats can attribute requests
        // per tool, mirroring the CLI's x-cli-cmd.
        if let Ok(tool) = CURRENT_TOOL.try_with(|t| *t) {
            client = client.header("x-mcp-tool", tool);
        }
        // Identify MCP-originated upstream requests. The client's UA is appended
        // with our token by `user_agent`; set last so a forwarded header cannot
        // shadow it.
        client.header("user-agent", self.user_agent())
    }

    /// Build a `QuoteContext` for this request.
    ///
    /// Quote *data* is served over HTTP REST now; the only SDK methods still
    /// reached through a `QuoteContext` (filings / market temperature /
    /// security list / watchlist group CRUD / us-crypto overview) are themselves
    /// HTTP-backed and never open the quote WebSocket — it connects lazily, and
    /// only on a WS request, which these never issue. So there is nothing to
    /// pool: create a fresh, lightweight context per call (its background task
    /// idles without connecting and shuts down when the context drops).
    pub async fn get_quote_context(&self) -> longbridge::quote::QuoteContext {
        let (ctx, _) = longbridge::quote::QuoteContext::new(self.create_config());
        ctx
    }

    /// No-op, retained so error paths can call it unconditionally: quote contexts
    /// are no longer pooled (see [`get_quote_context`]), so there is nothing to
    /// evict.
    pub fn evict_quote_context(&self) {}

    /// The account channel of the bearer token (see
    /// [`crate::auth::jwt::account_channel`]). Falls back to `"lb"` when the
    /// token cannot be decoded or names none.
    pub fn account_channel(&self) -> String {
        crate::auth::jwt::account_channel(&self.token).unwrap_or_else(|| "lb".to_string())
    }

    /// Whether this request runs in paper-trading mode: an `x-papertrading`
    /// header, or `LONGBRIDGE_PAPERTRADING` / `LONGPORT_PAPERTRADING=true` for
    /// the whole deployment (the variables the SDK itself reads).
    pub fn papertrading_enabled(&self) -> bool {
        Self::papertrading_requested(&self.extra_headers)
            || ["LONGBRIDGE_PAPERTRADING", "LONGPORT_PAPERTRADING"]
                .iter()
                .any(|key| std::env::var(key).as_deref() == Ok("true"))
    }

    /// Whether paper trading was asked for while the token is not provably a
    /// paper-trading one (see [`crate::auth::jwt::is_papertrading`]: every
    /// channel claim present must name a paper-trading channel).
    pub fn papertrading_with_real_money_token(&self) -> bool {
        self.papertrading_enabled() && !crate::auth::jwt::is_papertrading(&self.token)
    }

    /// The DC region (`Us` or `Ap`) this session's credentials resolve to,
    /// derived from the bearer token — no network round-trip for token-based
    /// sessions (see `longbridge_httpcli::DcRegion::from_credential`).
    pub async fn dc_region(&self) -> longbridge::DcRegion {
        self.create_http_client().dc_region().await
    }
}

/// Headers that must not be forwarded to upstream Longbridge services.
/// These are either hop-by-hop headers or MCP/HTTP-level headers that only
/// make sense for the client↔MCP-server leg, not the MCP-server↔upstream leg.
const SKIP_FORWARD_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "te",
    "trailer",
    "upgrade",
    "keep-alive",
    "proxy-authorization",
    "proxy-authenticate",
    "content-type",
    "accept",
    "accept-encoding",
    "mcp-session-id",
    "authorization",
    // Alibaba Cloud ALB appends this header to detect routing loops. In the CN
    // deployment, both mcp.longbridge.cn and openapi.longbridge.cn enter through
    // the same public ALB. Forwarding the trace received by MCP back to OpenAPI
    // therefore sends an ALB-generated rule trace through that ALB a second
    // time. A repeated rule ID, or a trace chain over ALB's limit, is rejected
    // at the load balancer with HTTP 463 before the request reaches OpenAPI.
    // This is hop-specific routing metadata and must never cross the MCP-to-
    // OpenAPI boundary.
    "alicloud-alb-trace",
    // Captured separately in `extract_context` and folded into the synthesized
    // upstream User-Agent; never forwarded raw.
    "user-agent",
];

/// The only request headers `/public` forwards upstream. Its caller is a
/// gateway whose own headers (auth, MCP transport, internal routing) mean
/// nothing to OpenAPI, so this endpoint allowlists instead of using the
/// [`SKIP_FORWARD_HEADERS`] blocklist: language, client address and tracing.
const PUBLIC_FORWARD_HEADERS: &[&str] = &[
    "accept-language",
    "x-forwarded-for",
    "x-real-ip",
    "x-request-id",
    "traceparent",
    "tracestate",
];

const MAX_FORWARDED_FOR_ADDRESSES: usize = 10;

/// Request headers to forward upstream: everything but [`SKIP_FORWARD_HEADERS`],
/// or on `/public` (`public`) only [`PUBLIC_FORWARD_HEADERS`].
fn collect_headers(headers: &axum::http::HeaderMap, public: bool) -> Vec<(String, String)> {
    let mut forwarded = Vec::new();
    let mut forwarded_for = Vec::new();

    for (name, value) in headers {
        let key = name.as_str().to_lowercase();
        let skip = if public {
            !PUBLIC_FORWARD_HEADERS.contains(&key.as_str())
        } else {
            SKIP_FORWARD_HEADERS.contains(&key.as_str())
        };
        if skip {
            continue;
        }
        let Ok(value) = value.to_str() else {
            continue;
        };
        if key == "x-forwarded-for" {
            forwarded_for.extend(
                value
                    .split(',')
                    .map(str::trim)
                    .filter(|address| !address.is_empty())
                    .take(MAX_FORWARDED_FOR_ADDRESSES - forwarded_for.len())
                    .map(str::to_owned),
            );
        } else {
            forwarded.push((key, value.to_string()));
        }
    }

    if !forwarded_for.is_empty() {
        forwarded.push(("x-forwarded-for".to_string(), forwarded_for.join(", ")));
    }
    forwarded
}

/// Whether the current request carries Longbridge credentials.
///
/// True when the auth middleware attached a `BearerToken` (i.e. the client sent
/// an `Authorization: Bearer` header). Used to (a) gate the tool list shown to
/// unauthenticated sessions and (b) let `authenticate` report when a session is
/// already authenticated.
fn is_authenticated(ctx: &RequestContext<RoleServer>) -> bool {
    ctx.extensions
        .get::<axum::http::request::Parts>()
        .map(|parts| parts.extensions.get::<BearerToken>().is_some())
        .unwrap_or(false)
}

/// Whether the request arrived on the optional-auth `/agent` endpoint.
///
/// The auth middleware inserts [`AgentEndpoint`] only for token-less requests
/// on `/agent`. On the main endpoint a token-less request is rejected with 401
/// before reaching a handler, so this is never true there. Used to decide
/// whether to surface the `authenticate` tool to an unauthenticated session.
fn is_agent_endpoint(ctx: &RequestContext<RoleServer>) -> bool {
    ctx.extensions
        .get::<axum::http::request::Parts>()
        .map(|parts| parts.extensions.get::<AgentEndpoint>().is_some())
        .unwrap_or(false)
}

/// The restricted public endpoint version this request arrived on, if any.
///
/// The auth middleware inserts [`RestrictedEndpoint`] (carrying a
/// [`RestrictedVersion`]) for every request that proceeds on `/v2`.
/// When `Some`, `list_tools` exposes and `call_tool` accepts only that
/// version's allowlist.
fn restricted_version(ctx: &RequestContext<RoleServer>) -> Option<RestrictedVersion> {
    ctx.extensions
        .get::<axum::http::request::Parts>()
        .and_then(|parts| parts.extensions.get::<RestrictedEndpoint>())
        .map(|marker| marker.0)
}

/// Server instructions on `/public`. Its callers never sign in to us, so the
/// text names no brand (see `public_text_names_no_brand`).
/// How a failed call is reported, appended to the instructions of the
/// restricted endpoints, which replace the main endpoint's instructions (the
/// main endpoint carries the same sentence in its own text).
const ERROR_INSTRUCTIONS: &str = "On failure, tools return a JSON envelope with `error_code`, `error_reason` (what went wrong, e.g. `no_data`, `scope_missing`, `history_quota_exhausted`) and `recoverable`, which says what to do next: `reauth` (re-authenticate, then retry), `backoff` (wait, then retry), `fix_params` (fix the arguments, then retry) or `none` (do not retry; tell the user). `retryable` only says whether the identical call could succeed later; `retryable: false` with `fix_params` still means fix the arguments and call again.";

const PUBLIC_INSTRUCTIONS: &str = "Public market-data endpoint — login-free market data for US, \
     HK and A-share markets: quotes, charts, order-book depth, fundamentals, valuations, \
     analyst research, news, filings and screeners. Singapore (.SG) securities have reference \
     data and fundamentals but no real-time quotes, charts or depth here; for SG quotes, point \
     the user to their broker's app. No account, portfolio, order or \
     watchlist access. On a rate-limit error, wait before retrying.";

/// How a failed call is reported on `/public`, where nobody signs in, so
/// there is nothing to re-authorize.
const PUBLIC_ERROR_INSTRUCTIONS: &str = "On failure, tools return a JSON envelope with \
     `error_code`, `error_reason` (what went wrong, e.g. `no_data`, `rate_limited`) and \
     `recoverable`: `backoff` (wait, then retry), `fix_params` (fix the arguments, then retry) or \
     `none` (do not retry). `retryable: false` with `fix_params` still means fix the arguments \
     and call again.";

/// Brand names that must not reach a `/public` caller, lowercase.
const BRAND_NAMES: [&str; 4] = ["longbridge", "longport", "长桥", "長橋"];

/// Whether `text` names the brand (case-insensitive).
fn names_brand(text: &str) -> bool {
    let lower = text.to_lowercase();
    BRAND_NAMES.iter().any(|brand| lower.contains(brand))
}

/// Drop every whitespace-separated word that names the brand (a name, a host
/// or a URL), with any brackets around it, keeping sentence punctuation after
/// it. A safety net for upstream and transport error text on `/public`; the
/// hints this server writes are brand-free already.
fn scrub_brand(text: &str) -> String {
    const PUNCT: &[char] = &['.', ',', ':', ';', '!', '?'];
    let kept: String = text
        .split_inclusive(char::is_whitespace)
        .map(|chunk| {
            let word = chunk.trim_end_matches(char::is_whitespace);
            if !names_brand(word) {
                return chunk.to_string();
            }
            let space = &chunk[word.len()..];
            // The word goes, brackets and all; punctuation after it stays so
            // the sentence still reads.
            let punct = &word[word.trim_end_matches(PUNCT).len()..];
            format!("{punct}{space}")
        })
        .collect();
    // Tidy what the removals leave: doubled spaces and a space before
    // punctuation.
    let mut out = String::with_capacity(kept.len());
    for c in kept.chars() {
        if c == ' ' && out.ends_with(' ') {
            continue;
        }
        if PUNCT.contains(&c) && out.ends_with(' ') {
            out.pop();
        }
        out.push(c);
    }
    out.trim().to_string()
}

/// Scrub the brand from the text fields of an error envelope (an error, or a
/// no-data / no-access placeholder) on `/public`. Results that are not an
/// envelope are tool data and stay as they are.
fn scrub_envelope_brand(mut result: CallToolResult) -> CallToolResult {
    let Some(mut envelope) = result
        .content
        .first()
        .and_then(|block| block.as_text())
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text.text).ok())
        .filter(|v| v.get("error_code").is_some() && v.get("recoverable").is_some())
    else {
        return result;
    };
    let mut changed = false;
    for key in ["message", "hint", "note"] {
        if let Some(serde_json::Value::String(text)) = envelope.get_mut(key)
            && names_brand(text)
        {
            *text = scrub_brand(text);
            changed = true;
        }
    }
    if changed {
        result.content[0] = ContentBlock::text(envelope.to_string());
    }
    result
}

/// Adapt a tool result to `/public`, whose caller is a gateway with no OAuth
/// flow to rerun:
///
/// - An upstream `401` (the forwarded token was rejected) flags the request so
///   the middleware answers with HTTP `401` instead of this tool error.
/// - A `403308` (the token lacks the scope this API needs, also classed
///   `reauth`) stays an `isError` result, but says the API is not enabled for
///   this caller instead of asking the user to re-authorize.
fn public_result(
    ctx: &RequestContext<RoleServer>,
    name: &str,
    result: CallToolResult,
) -> CallToolResult {
    let result = scrub_envelope_brand(result);
    let Some(envelope) = (result.is_error == Some(true))
        .then_some(&result)
        .and_then(|result| result.content.first())
        .and_then(|block| block.as_text())
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text.text).ok())
        .filter(|v| v["recoverable"] == "reauth")
    else {
        return result;
    };
    if is_scope_error(&envelope) {
        let envelope = serde_json::json!({
            "error_code": envelope["error_code"],
            "error_reason": envelope["error_reason"],
            "message": envelope["message"],
            "recoverable": "none",
            "hint": "The API behind this tool is not enabled for this caller. Do not retry; \
                     tell the user this data is not available here.",
            "data": serde_json::Value::Null,
        });
        return CallToolResult::error(vec![ContentBlock::text(envelope.to_string())]);
    }
    if let Some(flag) = ctx
        .extensions
        .get::<axum::http::request::Parts>()
        .and_then(|parts| parts.extensions.get::<UpstreamUnauthorized>())
    {
        tracing::info!(tool = name, "public endpoint: token rejected upstream");
        flag.set();
    }
    result
}

/// Whether a `reauth` envelope is a missing-scope `403308` rather than a
/// rejected token.
fn is_scope_error(envelope: &serde_json::Value) -> bool {
    envelope["error_code"].as_i64() == Some(403_308)
        || envelope["error_reason"] == "scope_missing"
        || envelope["message"]
            .as_str()
            .is_some_and(|m| m.contains("403308") || m.contains("not in authorized scopes"))
}

/// Whether `name` is on the active restricted endpoint's allowlist.
fn is_restricted_tool_allowed(version: RestrictedVersion, name: &str) -> bool {
    match version {
        RestrictedVersion::V2 => is_v2_public_tool(name),
        RestrictedVersion::Public => is_login_free_tool(name),
    }
}

/// Tools whose underlying SDK method is US-DC-only (calls
/// `.dc_restrict(DcRegion::Us)` internally, confirmed against the SDK
/// source) — hidden from accounts in the AP region. This is a completely
/// separate mechanism from the `/v1`/`/v2` restricted-endpoint allowlists
/// above; it applies only on the main (`/mcp`) and authenticated `/agent`
/// endpoints and never touches `TOOL_ENDPOINTS`/`is_v2_public_tool`.
const US_ONLY_TOOLS: &[&str] = &[
    "profit_analysis_realized",
    "financial_report_key_metrics",
    "etf_docs",
];

/// Tools whose underlying SDK method is AP-DC-only (calls
/// `.dc_restrict(DcRegion::Ap)` / checks `DcRegion::Ap` internally, confirmed
/// against the SDK source: broker queue/holding data, the entire
/// recurring-investment (DCA) API, fund positions and margin ratios, whose
/// endpoints are not deployed in the US data center) — hidden from accounts
/// in the US region.
const AP_ONLY_TOOLS: &[&str] = &[
    "fund_positions",
    "margin_ratio",
    "brokers",
    "broker_holding",
    "broker_holding_detail",
    "broker_holding_daily",
    "operating",
    "dca_list",
    "dca_create",
    "dca_update",
    "dca_pause",
    "dca_resume",
    "dca_stop",
    "dca_history",
    "dca_stats",
    "dca_check",
    // Account tools on lb-portfolio-atm / lb-reward-center routes, which
    // exist only in the AP data center (a US account gets an internal
    // server error from them).
    "bank_cards",
    "deposits",
    "deposit_detail",
    "withdrawals",
    "withdrawal_detail",
    "edda_authorizations",
    "edda_status",
    "stock_transfers_in",
    "stock_transfers_out",
    "reward_records",
    "coupons",
    "coupon_orders",
];

/// Guidance appended to the rejection of an [`AP_ONLY_TOOLS`] tool called by a
/// US account: the US tool that covers the same need, or an instruction to
/// stop when there is none. Either way the call itself cannot succeed, so the
/// envelope stays `recoverable: none`.
fn us_alternative_for_ap_only_tool(name: &str) -> &'static str {
    match name {
        "margin_ratio" => {
            "There is no per-symbol US equivalent of the margin ratio. Account-level margin \
             figures are in account_balance, under us.margin_status."
        }
        "operating" => {
            "There is no US equivalent for operating reviews (management discussion). For a \
             US symbol, financial_report_key_metrics covers key financial metrics only, a \
             partial substitute."
        }
        "fund_positions" => {
            "There is no US equivalent for fund holdings; tell the user and \
             do not retry."
        }
        _ => "There is no US equivalent; tell the user and do not retry.",
    }
}

/// The rejection for a tool hidden from accounts in `region`: the message
/// names the region and, for a US account calling an AP-only tool, the US
/// alternative (or that there is none). [`tool_error`] also delivers that
/// alternative as the envelope's `hint`.
/// Tools that place, change or cancel orders, or set up or change recurring
/// investments: the calls a paper-trading request must never send to a
/// real-money account.
const MONEY_WRITE_TOOLS: &[&str] = &[
    "submit_order",
    "submit_multileg_order",
    "replace_order",
    "cancel_order",
    "grid_submit",
    "grid_replace",
    "grid_cancel",
    "grid_suspend",
    "grid_restart",
    "fund_submit_order",
    "fund_cancel_order",
    "dca_create",
    "dca_update",
    "dca_pause",
    "dca_resume",
    "dca_stop",
];

/// The rejection for a money-moving tool called in paper-trading mode with a
/// real-money token. Upstream does not refuse such a request for OAuth
/// tokens — it runs it against the real-money account — so this server
/// refuses it instead.
fn papertrading_rejection(name: &str, account_channel: &str) -> (String, serde_json::Value) {
    let message = format!(
        "Tool `{name}` was not run: paper trading was requested, but this token belongs to a \
         real-money account ({account_channel}), so the order would have moved real money. \
         Sign in with the paper-trading account, or turn paper trading off to trade for real."
    );
    let data = serde_json::json!({
        "error_code": "papertrading_real_money_token",
        "papertrading_real_money_token": { "account_channel": account_channel },
    });
    (message, data)
}

/// Tools withheld from Longbridge Hong Kong accounts (see
/// [`is_hong_kong_channel`]): hidden from `tools/list` and refused by
/// `call_tool` before any upstream request. A product decision, not a
/// data-center limit, so it is keyed on the token's account channel rather
/// than on [`longbridge::DcRegion`].
const HK_HIDDEN_TOOLS: &[&str] = &["signals", "signal_detail"];

/// The Longbridge Hong Kong account channels, which [`HK_HIDDEN_TOOLS`] are
/// withheld from. Also published as those tools' `excluded_channels` label.
const HK_CHANNELS: &[&str] = &["lb", "lb_hk"];

/// Whether `account_channel` is a Longbridge Hong Kong channel (one of
/// [`HK_CHANNELS`]), case-insensitive and trimmed.
/// [`McpContext::account_channel`] falls back to `lb` for a token that names
/// no channel, so such a token counts as Hong Kong too.
fn is_hong_kong_channel(account_channel: &str) -> bool {
    let channel = account_channel.trim();
    HK_CHANNELS
        .iter()
        .any(|hk| channel.eq_ignore_ascii_case(hk))
}

/// The app id of the Longbridge Hong Kong app. A paper-trading token names
/// the shared `lb_papertrading` channel whatever the user's region, so for a
/// paper-trading account the app the token was issued for is what marks a
/// Hong Kong user.
const HK_APP_IDS: &[&str] = &["longbridge"];

/// Whether a token on `account_channel`, issued for `app_id`, belongs to a
/// Longbridge Hong Kong user: a Hong Kong channel ([`is_hong_kong_channel`]),
/// or a paper-trading account issued for the Hong Kong app ([`HK_APP_IDS`]).
fn is_hong_kong_account(account_channel: &str, app_id: Option<&str>) -> bool {
    let papertrading = account_channel
        .trim()
        .to_ascii_lowercase()
        .contains("papertrading");
    let hk_app = app_id.is_some_and(|app| {
        HK_APP_IDS
            .iter()
            .any(|hk| app.trim().eq_ignore_ascii_case(hk))
    });
    is_hong_kong_channel(account_channel) || (papertrading && hk_app)
}

/// True when `name` is withheld from this account — i.e. it should be hidden
/// from `tools/list` and rejected by `call_tool`.
fn is_hidden_for_account(name: &str, account_channel: &str, app_id: Option<&str>) -> bool {
    HK_HIDDEN_TOOLS.contains(&name) && is_hong_kong_account(account_channel, app_id)
}

/// The rejection for an [`HK_HIDDEN_TOOLS`] tool called by a Hong Kong
/// account. The text does not name the account's region, which is inferred
/// from the token and may be wrong; the channel the token names (`""` when
/// it names none) and the app id it was issued for (`null` when it names
/// none) are returned as structured data. There is no alternative tool, so
/// [`tool_error`] marks it `recoverable: none` with a do-not-retry hint.
fn hk_account_rejection(
    name: &str,
    account_channel: &str,
    app_id: Option<&str>,
) -> (String, serde_json::Value) {
    let message = format!(
        "`{name}` is not available for this account. There is no alternative; do not retry."
    );
    let data = serde_json::json!({
        "error_code": "account_channel_restricted",
        "account_channel_restricted": {
            "account_channel": account_channel,
            "app_id": app_id,
        },
    });
    (message, data)
}

fn dc_region_rejection(name: &str, region: longbridge::DcRegion) -> (String, serde_json::Value) {
    let mut message =
        format!("Tool `{name}` is not available for accounts in the {region} data center.");
    let data = serde_json::json!({
        "error_code": "dc_region_restricted",
        "dc_region_restricted": { "current": region.to_string() },
    });
    if region == longbridge::DcRegion::Us && AP_ONLY_TOOLS.contains(&name) {
        message = format!("{message} {}", us_alternative_for_ap_only_tool(name));
    }
    (message, data)
}

/// `news` takes a security symbol; a keyword or company name passed in its
/// place comes back as an unknown symbol, and an empty one (a client asking
/// for market-wide news) as a missing symbol. Point the model at `news_search`
/// instead of the generic hint, which tells it to give up.
fn news_keyword_hint(name: &str, err: &McpError) -> Option<&'static str> {
    let msg = err.message.to_lowercase();
    let unknown_symbol = msg.contains("symbol not found")
        || msg.contains("invalid symbol")
        || msg.contains("symbol is required");
    (name == "news" && unknown_symbol).then_some(
        "Hint: news takes one security symbol with its market suffix, e.g. AAPL.US or 700.HK. \
         A bare ticker needs the suffix (TSLA -> TSLA.US); for a keyword, topic or company \
         name, call news_search instead. A symbol with its suffix that is still not found is \
         in a market news does not cover: tell the user rather than retrying spellings.",
    )
}

/// The US alternative for `name` when `err` is a DC-region restriction of an
/// AP-only tool for a US account — the specific guidance that replaces the
/// generic "use the equivalent tool" DC-region hint.
fn us_ap_only_hint(name: &str, err: &McpError) -> Option<&'static str> {
    let current = err
        .data
        .as_ref()?
        .get("dc_region_restricted")?
        .get("current")?
        .as_str()?;
    (current.eq_ignore_ascii_case("us") && AP_ONLY_TOOLS.contains(&name))
        .then(|| us_alternative_for_ap_only_tool(name))
}

/// True when `name` is restricted to the DC region opposite `region` — i.e.
/// it should be hidden from `tools/list` and rejected by `call_tool` for an
/// account in `region`.
fn is_hidden_for_dc_region(name: &str, region: longbridge::DcRegion) -> bool {
    match region {
        longbridge::DcRegion::Us => AP_ONLY_TOOLS.contains(&name),
        longbridge::DcRegion::Ap => US_ONLY_TOOLS.contains(&name),
    }
}

/// Drop from `tools` every tool an account in `region` on `account_channel`,
/// issued for `app_id`, cannot call: the other data center's tools and those
/// withheld from Hong Kong accounts. `call_tool` refuses the same tools by
/// name.
fn retain_visible_tools(
    tools: &mut Vec<rmcp::model::Tool>,
    region: longbridge::DcRegion,
    account_channel: &str,
    app_id: Option<&str>,
) {
    tools.retain(|t| {
        !is_hidden_for_dc_region(t.name.as_ref(), region)
            && !is_hidden_for_account(t.name.as_ref(), account_channel, app_id)
    });
}

/// Description phrase marking a tool that returns its US-specific variant for
/// every US account, whatever its arguments. Tools that switch only for `.US`
/// symbols say "US accounts querying a .US symbol" instead.
const US_ACCOUNT_VARIANT_MARKER: &str = "US accounts get a US-specific variant";

/// Names of the tools whose description carries `US_ACCOUNT_VARIANT_MARKER`,
/// sorted — the account-scoped tools whose shape depends on the region alone.
fn us_account_variant_tools() -> impl Iterator<Item = &'static str> {
    all_tools_full_cached()
        .iter()
        .filter(|tool| {
            tool.description
                .as_deref()
                .is_some_and(|d| d.contains(US_ACCOUNT_VARIANT_MARKER))
        })
        .map(|tool| tool.name.as_ref())
}

/// Which response variant this connection's tools return: tools whose
/// description mentions a US-account variant switch on the account's data
/// center, which the model otherwise cannot see.
fn region_note(region: longbridge::DcRegion) -> &'static str {
    static US_NOTE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    match region {
        longbridge::DcRegion::Us => US_NOTE.get_or_init(|| {
            format!(
                "This account is in the US data center: {} return the US-account shape \
                 described in their descriptions; other tools with a US variant switch to it \
                 for .US symbols.",
                us_account_variant_tools().collect::<Vec<_>>().join(", ")
            )
        }),
        longbridge::DcRegion::Ap => {
            "This account is in the AP (Hong Kong) data center: tools whose description \
             mentions a US-account variant return their generic shape, not the US one."
        }
    }
}

/// Record a tool result's size and trim it to what clients accept (see
/// `support::response_limit`). `structured_content` is dropped here and set
/// again from the final text by [`attach_structured`].
fn finish_result(name: &str, result: CallToolResult) -> CallToolResult {
    // A `_jq` output over the limit arrives already trimmed by its worker:
    // count it as trimmed, at the size of the full output.
    let bytes = support::response_limit::full_bytes(&result);
    let trimmed_by_jq = support::response_limit::is_trimmed(&result);
    // A non-read-only tool has already run: the truncation note must not
    // suggest calling it again (with `_jq`) to get the rest.
    let hint = if is_read_only_tool(name) {
        support::response_limit::RestHint::Response
    } else {
        support::response_limit::RestHint::None
    };
    let (mut result, truncated) = support::response_limit::limit_with(result, hint);
    let truncated = truncated || trimmed_by_jq;
    crate::metrics::record_response_size(tool_label(name), bytes, truncated);
    if truncated {
        tracing::info!(
            tool = tool_label(name),
            bytes,
            "tool result trimmed to the size limit"
        );
    }
    result.structured_content = None;
    result
}

/// Completes an error envelope built outside [`tool_error`]: adds
/// `error_reason` when missing, and `retryable`, `true` only when the same
/// call can succeed later unchanged (`recoverable: backoff`), so callers can
/// stop without reading the hint. Results that are not envelopes pass through.
fn complete_envelope(mut result: CallToolResult) -> CallToolResult {
    /// Envelopes are small; larger text is data and is not parsed.
    const MAX_ENVELOPE_BYTES: usize = 8_192;
    let Some(text) = result
        .content
        .first()
        .and_then(|block| block.as_text())
        .filter(|text| {
            text.text.len() <= MAX_ENVELOPE_BYTES && text.text.contains("\"recoverable\"")
        })
    else {
        return result;
    };
    let Ok(serde_json::Value::Object(mut envelope)) =
        serde_json::from_str::<serde_json::Value>(&text.text)
    else {
        return result;
    };
    if !envelope.contains_key("error_code")
        || (envelope.contains_key("retryable") && envelope.contains_key("error_reason"))
    {
        return result;
    }
    let recoverable = envelope
        .get("recoverable")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("none")
        .to_string();
    if !envelope.contains_key("error_reason") {
        let reason = envelope
            .get("error_code")
            .and_then(serde_json::Value::as_str)
            .and_then(reason_for_code)
            .or_else(|| reason_for_recoverable(&recoverable))
            .unwrap_or("upstream_error");
        envelope.insert("error_reason".to_string(), reason.into());
    }
    envelope.insert("retryable".to_string(), (recoverable == "backoff").into());
    result.content[0] = ContentBlock::text(serde_json::Value::Object(envelope).to_string());
    result
}

/// Sets `structuredContent` to match the tool's published output contract
/// (see `support::output_contract`). Tools that publish no output schema, and
/// error results, carry none.
fn attach_structured(name: &str, with_jq: bool, mut result: CallToolResult) -> CallToolResult {
    result.structured_content = None;
    if result.is_error == Some(true) {
        return result;
    }
    let Some(schema) = output_schema_map().get(name) else {
        return result;
    };
    // A trimmed result is a note followed by the data: the data is last.
    let text = result
        .content
        .iter()
        .rev()
        .find_map(|content| content.as_text())
        .map(|text| text.text.clone());
    let (mut structured, violation) = match text.map(|text| (serde_json::from_str(&text), text)) {
        Some((Ok(value), _)) => support::output_contract::structured(schema, value, with_jq),
        // Text that is not JSON only because the size limit cut it is not a
        // schema problem: deliver it as unvalidated without counting it.
        Some((Err(_), text)) if support::response_limit::is_trimmed(&result) => {
            (support::output_contract::clipped_text(text), None)
        }
        // `now` answers with a bare timestamp in its text; its output schema
        // (an object root, as MCP requires) carries it as `{now}`.
        Some((Err(_), now)) if name == "now" && !with_jq => {
            support::output_contract::structured(schema, serde_json::json!({ "now": now }), false)
        }
        Some((Err(_), text)) => {
            support::output_contract::structured(schema, serde_json::Value::String(text), with_jq)
        }
        None => support::output_contract::structured(schema, serde_json::Value::Null, with_jq),
    };
    // A trimmed array (or `_jq`) response carries its truncation marker only
    // in `_meta`.
    if let (Some(marker), Some(object)) = (
        result
            .meta
            .as_ref()
            .and_then(|meta| meta.get(support::response_limit::TRUNCATED)),
        structured.as_object_mut(),
    ) && (object.contains_key(support::output_contract::ITEMS)
        || object.contains_key(support::output_contract::JQ_RESULT))
    {
        object.insert(
            support::response_limit::TRUNCATED.to_string(),
            marker.clone(),
        );
    }
    if let Some(violation) = violation {
        crate::metrics::record_output_schema_violation(tool_label(name));
        tracing::warn!(tool = tool_label(name), %violation, "tool result does not match its output schema");
    }
    result.structured_content = Some(structured);
    result
}

/// The tool name to use as a metric label or log field. Names come from the
/// client, so an unregistered one is collapsed to `unknown_tool`: otherwise a
/// caller looping over made-up names would create new time series (and
/// process memory) without bound.
pub(crate) fn tool_label(name: &str) -> &str {
    if cached_router().has_route(name) {
        name
    } else {
        "unknown_tool"
    }
}

/// Prefix rmcp puts on a tool-argument deserialization failure, which it
/// returns as a plain-text `isError` result before our tool code runs.
const ARGUMENT_ERROR_PREFIX: &str = "failed to deserialize parameters:";

/// Unwraps a router response. This server runs every tool synchronously; the
/// only other outcome, `input_required` from a confirmation-gated write, is
/// taken out before this is called.
///
/// A successful result's date-only fields are rewritten to ISO `yyyy-mm-dd`
/// here (see `support::iso_date`), before `_jq`, the size limit and the
/// output contract see it; `order` is how upstream wrote a year-last date in
/// the language it answered in.
fn complete_result(response: CallToolResponse, order: YearLast) -> CallToolResult {
    match response {
        CallToolResponse::Complete(result) => iso_dates(result, order),
        other => unreachable!("tools in this server always complete synchronously: {other:?}"),
    }
}

/// Rewrite the date-only fields of a successful result to ISO, in every text
/// block that is JSON (a tool may put a note before its data) and in its
/// structured content, which is what `_jq` filters when present (see
/// `jq::take_input`); `attach_structured` later rebuilds the client's copy
/// from the text. An error, or text that is not JSON, is returned as it is.
fn iso_dates(mut result: CallToolResult, order: YearLast) -> CallToolResult {
    if result.is_error == Some(true) {
        return result;
    }
    // Text with no date-like key cannot change; skip parsing it (a large
    // candlestick or fund list has none).
    let mut blocks: Vec<Option<serde_json::Value>> = result
        .content
        .iter()
        .map(|block| {
            block
                .as_text()
                .filter(|text| support::iso_date::may_hold_dates(&text.text))
                .and_then(|text| serde_json::from_str(&text.text).ok())
        })
        .collect();
    // Rewriting re-serializes the whole text; leave a result whose numbers
    // would not survive that (an integer beyond 2^53 parsed as f64) alone,
    // text and structured content alike, so `_jq` and a plain read agree.
    if blocks.iter().flatten().any(loses_precision) {
        return result;
    }
    if let Some(structured) = result.structured_content.as_mut() {
        normalize_dates(structured, order);
    }
    for (block, value) in result.content.iter_mut().zip(blocks.iter_mut()) {
        if let Some(value) = value
            && normalize_dates(value, order)
        {
            *block = ContentBlock::text(value.to_string());
        }
    }
    result
}

/// Replace rmcp's plain-text argument-deserialization error with the standard
/// envelope (so `recoverable` is present), naming the tool's parameters. It
/// never reaches `measured_tool_call`, so count and log it here.
fn wrap_argument_error(name: &str, result: CallToolResult) -> CallToolResult {
    let Some(reason) = (result.is_error == Some(true))
        .then(|| result.content.first().and_then(|c| c.as_text()))
        .flatten()
        .and_then(|text| text.text.strip_prefix(ARGUMENT_ERROR_PREFIX))
    else {
        return result;
    };
    let reason = reason.trim().to_string();
    crate::metrics::record_tool_call(name, 0.0, true);
    let client = crate::metrics::CURRENT_CLIENT
        .try_with(|c| *c)
        .unwrap_or("unknown");
    tracing::info!(tool = name, client, "tool call rejected: invalid arguments");
    // The reason can quote the caller's argument values; it goes to the
    // payload-capped target like every other params/detail field.
    tracing::info!(
        target: "longbridge_mcp::tools::error_detail",
        tool = name,
        reason = %reason,
        "tool call argument error detail"
    );
    let envelope = serde_json::json!({
        "error_code": "invalid_arguments",
        "message": format!("invalid arguments: {reason}"),
        "recoverable": "fix_params",
        "hint": format!(
            "The tool did not run. Parameters (* = required): {}. Fix the arguments and call again.",
            parameter_summary(name)
        ),
        "data": serde_json::Value::Null,
    });
    CallToolResult::error(vec![ContentBlock::text(envelope.to_string())])
}

/// `name*: type, …` for a tool's input parameters (excluding `_jq`), so a
/// bad-argument error tells the model what the call should look like.
fn parameter_summary(name: &str) -> String {
    let Some(tool) = cached_router().get(name) else {
        return "see the tool's input schema".to_string();
    };
    let schema = &tool.input_schema;
    let required: Vec<&str> = schema
        .get("required")
        .and_then(|r| r.as_array())
        .map(|r| r.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    let Some(properties) = schema.get("properties").and_then(|p| p.as_object()) else {
        return "none".to_string();
    };
    let params: Vec<String> = properties
        .iter()
        .filter(|(key, _)| key.as_str() != "_jq")
        .map(|(key, prop)| {
            let ty = match prop.get("type") {
                Some(serde_json::Value::String(t)) => t.clone(),
                Some(serde_json::Value::Array(types)) => types
                    .iter()
                    .filter_map(|t| t.as_str())
                    .filter(|t| *t != "null")
                    .collect::<Vec<_>>()
                    .join("|"),
                _ => "any".to_string(),
            };
            let mark = if required.contains(&key.as_str()) {
                "*"
            } else {
                ""
            };
            format!("{key}{mark}: {ty}")
        })
        .collect();
    if params.is_empty() {
        "none".to_string()
    } else {
        params.join(", ")
    }
}

/// Fix the unambiguous shape mistakes models make with array parameters:
/// passing a single value (`"symbols": "AAPL.US"`), a comma-separated list
/// (`"AAPL.US, MSFT.US"`) or a JSON-encoded array string
/// (`"symbols": "[\"AAPL.US\"]"`). Anything else is left for the
/// deserializer to reject.
fn coerce_array_arguments(name: &str, arguments: &mut serde_json::Map<String, serde_json::Value>) {
    let Some(tool) = cached_router().get(name) else {
        return;
    };
    let Some(properties) = tool
        .input_schema
        .get("properties")
        .and_then(|p| p.as_object())
    else {
        return;
    };
    for (key, value) in arguments.iter_mut() {
        let is_array_param = properties
            .get(key)
            .and_then(|prop| prop.get("type"))
            .is_some_and(|ty| match ty {
                serde_json::Value::String(t) => t == "array",
                serde_json::Value::Array(types) => types.iter().any(|t| t == "array"),
                _ => false,
            });
        let serde_json::Value::String(text) = value else {
            continue;
        };
        if !is_array_param || text.trim().is_empty() {
            continue;
        }
        *value = match serde_json::from_str::<serde_json::Value>(text) {
            Ok(parsed @ serde_json::Value::Array(_)) => parsed,
            // "AAPL.US, MSFT.US" is a list of two, not one bogus symbol; for a
            // write (update_watchlist_group) one bogus entry could replace a
            // whole group.
            _ => {
                let parts: Vec<serde_json::Value> = text
                    .split(',')
                    .map(str::trim)
                    .filter(|part| !part.is_empty())
                    .map(|part| serde_json::Value::String(part.to_string()))
                    .collect();
                // "," names nothing; an empty list could replace a whole
                // watchlist group, so leave it for the deserializer to reject.
                if parts.is_empty() {
                    continue;
                }
                serde_json::Value::Array(parts)
            }
        };
    }
}

/// A call refused before routing (endpoint allowlist, data-center region),
/// as a standard `isError` envelope instead of a JSON-RPC error: clients render
/// protocol errors opaquely, so the model would never see why.
fn rejected_call(
    name: &str,
    client: &'static str,
    message: String,
    data: serde_json::Value,
) -> CallToolResult {
    let label = tool_label(name);
    crate::metrics::CURRENT_CLIENT.sync_scope(client, || {
        crate::metrics::record_tool_call(label, 0.0, true);
    });
    let code = data["error_code"].as_str().unwrap_or("rejected");
    // The account a refusal was decided on, when its structured data names
    // it (the Hong Kong gate names the channel and app id, the paper-trading
    // gate the channel), so refusals by channel and by paper-trading app can
    // be told apart in the logs; "" when the refusal names neither.
    let detail = &data[code];
    let account_channel = detail["account_channel"].as_str().unwrap_or_default();
    let app_id = detail["app_id"].as_str().unwrap_or_default();
    tracing::info!(
        tool = label,
        client,
        code,
        account_channel,
        app_id,
        "tool call rejected before routing"
    );
    complete_envelope(tool_error(
        name,
        &McpError::invalid_request(message, Some(data)),
    ))
}

/// Brings a call's arguments in line with the tool's published schema before
/// it is deserialized: an older parameter name becomes its current name (and
/// is counted), so it goes through the same checks; a string where the
/// parameter takes a number or boolean becomes one; a near-miss enum spelling
/// (`"hk"` for `"HK"`) becomes the advertised value; a size out of range is
/// clamped, and returned to be reported in `_meta`. Any other value out of
/// bounds is refused with the bound named.
fn prepare_arguments(
    name: &str,
    arguments: &mut serde_json::Map<String, serde_json::Value>,
) -> Result<Vec<support::arg_bounds::Clamp>, McpError> {
    let Some(tool) = cached_router().get(name) else {
        return Ok(Vec::new());
    };
    let renamed = support::legacy_params::rewrite(&tool.input_schema, arguments);
    for rename in &renamed {
        crate::metrics::record_legacy_param(tool_label(name), rename.old);
    }
    support::scalar_args::coerce(&tool.input_schema, arguments);
    support::enum_args::normalize_arguments(&tool.input_schema, arguments);
    let mut clamps = support::arg_bounds::check(&tool.input_schema, arguments)?;
    // A clamp names the current parameter; say which name the caller used.
    for clamp in &mut clamps {
        clamp.passed_as = renamed
            .iter()
            .find(|rename| rename.used && rename.new == clamp.param)
            .map(|rename| rename.old.to_string());
    }
    Ok(clamps)
}

/// Key of the size arguments clamped into range, in a result's `_meta`.
const CLAMPED: &str = "clamped";

/// Adds `_meta.clamped: [{param, requested, used}]` to a result whose size
/// arguments were moved into their published range (see
/// `support::arg_bounds`), so the caller can tell it got a different number
/// of rows than it asked for. [`note_meta`] says the same in the text.
fn report_clamps(
    mut result: CallToolResult,
    clamps: &[support::arg_bounds::Clamp],
) -> CallToolResult {
    if clamps.is_empty() {
        return result;
    }
    let list = clamps
        .iter()
        .map(support::arg_bounds::Clamp::to_json)
        .collect();
    result
        .meta
        .get_or_insert_with(rmcp::model::MetaObject::default)
        .insert(CLAMPED.to_string(), serde_json::Value::Array(list));
    result
}

/// Repeats in a text note what a successful result's `_meta` says about rows
/// left out: size arguments clamped (`_meta.clamped`) and an order list cut
/// to a page (`_meta.page`), for clients that show the model the text;
/// clients never show it `_meta`. Clients that show `structuredContent`
/// instead (Claude Code) do not see the note: the order tools' descriptions
/// say how to tell a page is full, and a clamp only happens past a maximum the
/// input schema publishes.
///
/// The first block stays what it was, since some clients show only that one
/// and scripts parse it: on a trimmed result the note joins the truncation
/// note there, and otherwise it goes after the data. Error envelopes and dry
/// runs get no note: nothing ran, so nothing was left out.
fn note_meta(mut result: CallToolResult) -> CallToolResult {
    if result.is_error == Some(true) {
        return result;
    }
    let outcome = result
        .structured_content
        .as_ref()
        .and_then(|structured| structured.get(support::output_contract::OUTCOME))
        .and_then(serde_json::Value::as_str);
    if matches!(outcome, Some("error" | "dry_run")) {
        return result;
    }
    let Some(meta) = result.meta.as_ref() else {
        return result;
    };
    let mut notes = Vec::new();
    if let Some(clamps) = meta.get(CLAMPED).and_then(serde_json::Value::as_array) {
        for clamp in clamps {
            let param = clamp["param"].as_str().unwrap_or("a size argument");
            let named = match clamp["passed_as"].as_str() {
                Some(old) => format!("{param} (passed as {old})"),
                None => param.to_string(),
            };
            notes.push(format!(
                "{named} was {} and ran as {}.",
                plain(&clamp["requested"]),
                plain(&clamp["used"])
            ));
        }
    }
    if let Some(page) = meta.get("page")
        && page["has_more"] == serde_json::Value::Bool(true)
    {
        notes.push(format!(
            "This is page {} ({} per page) of {} items; call again with page={} for more.",
            page["page"],
            page["page_size"],
            page["total"],
            page["page"].as_u64().map_or(2, |p| p + 1)
        ));
    }
    if notes.is_empty() {
        return result;
    }
    let note = format!("Note: {}", notes.join(" "));
    if support::response_limit::is_trimmed(&result)
        && let Some(first) = result.content[0].as_text()
    {
        result.content[0] = ContentBlock::text(format!("{} {note}", first.text));
    } else {
        result.content.push(ContentBlock::text(note));
    }
    result
}

/// A JSON scalar as a person writes it: strings without their quotes.
fn plain(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn extract_context(ctx: &RequestContext<RoleServer>) -> Result<McpContext, McpError> {
    let parts = ctx
        .extensions
        .get::<axum::http::request::Parts>()
        .ok_or_else(|| McpError::internal_error("missing request parts", None))?;
    let token = parts.extensions.get::<BearerToken>().ok_or_else(|| {
        McpError::invalid_request(
            format!(
                "Not authenticated. Provide credentials by calling the `authenticate` tool \
                     with a one-time authorization code generated at {}, or connect with an \
                     `Authorization: Bearer <token>` header obtained via the OAuth flow.",
                crate::tools::authenticate::connect_page_url()
            ),
            None,
        )
    })?;
    let language = client_accept_language(&parts.headers).map(str::to_string);
    let client_user_agent = parts
        .headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    Ok(McpContext {
        token: token.0.clone(),
        language,
        client_user_agent,
        // NOTE: This is very important for passing headers to upstream Longbridge services.
        // Do not remove this unless you have a good reason and know exactly which headers to forward instead.
        extra_headers: collect_headers(
            &parts.headers,
            matches!(
                parts.extensions.get::<RestrictedEndpoint>(),
                Some(RestrictedEndpoint(RestrictedVersion::Public))
            ),
        ),
    })
}

/// Classify the originating client from the request's `User-Agent`, for the
/// `CURRENT_CLIENT` metric/log label. Unlike [`extract_context`] this never
/// fails (a request with no parts or no UA is simply `"unknown"`), so it can
/// run on every `call_tool`, including token-less `authenticate` calls.
fn client_bucket_from_context(ctx: &RequestContext<RoleServer>) -> &'static str {
    let user_agent = ctx
        .extensions
        .get::<axum::http::request::Parts>()
        .and_then(|parts| parts.headers.get("user-agent"))
        .and_then(|value| value.to_str().ok());
    crate::metrics::classify_client(user_agent)
}

/// Returns all registered MCP tools with full schema metadata, sorted by name.
///
/// This is used for documentation resources where verbose field descriptions
/// are useful and do not need to live in the hot `tools/list` descriptor.
fn all_tools_full_cached() -> &'static [rmcp::model::Tool] {
    static TOOLS: std::sync::OnceLock<Vec<rmcp::model::Tool>> = std::sync::OnceLock::new();
    TOOLS.get_or_init(|| {
        // Descriptions and schema docs are literals naming
        // `endpoints::STATIC_CONNECT_PAGE`; retarget them here, the one place
        // every descriptor passes through, so a canary process does not send
        // users to the production connect page. `None` in production, where
        // there is nothing to rewrite. The matching rewrite for the translated
        // descriptions lives in `crate::auth::build_locales_node`.
        let connect_page = crate::endpoints::connect_page_url();
        let retarget =
            (connect_page != crate::endpoints::STATIC_CONNECT_PAGE).then_some(connect_page);
        cached_router()
            .list_all()
            .into_iter()
            .map(|mut tool| {
                let mut schema = serde_json::Value::Object((*tool.input_schema).clone());
                strip_null_from_type_arrays(&mut schema);
                strip_nonstandard_formats(&mut schema);
                if let Some(connect_page) = retarget {
                    replace_in_json_strings(
                        &mut schema,
                        crate::endpoints::STATIC_CONNECT_PAGE,
                        connect_page,
                    );
                    if let Some(description) = &tool.description
                        && description.contains(crate::endpoints::STATIC_CONNECT_PAGE)
                    {
                        tool.description = Some(
                            description
                                .replace(crate::endpoints::STATIC_CONNECT_PAGE, connect_page)
                                .into(),
                        );
                    }
                }
                if let serde_json::Value::Object(obj) = schema {
                    tool.input_schema = std::sync::Arc::new(obj);
                }
                // Output schemas (declared via `schema_for::<T>()`) carry the
                // same schemars-derived numeric formats; sanitize them too so
                // clients validating structured content don't warn either.
                if let Some(output_schema) = &tool.output_schema {
                    let mut schema = serde_json::Value::Object((**output_schema).clone());
                    strip_nonstandard_formats(&mut schema);
                    if let serde_json::Value::Object(obj) = schema {
                        tool.output_schema = Some(std::sync::Arc::new(obj));
                    }
                }
                tool
            })
            .collect()
    })
}

/// Returns all registered MCP tools sorted by name.
///
/// Returns all tools, processed once and cached for the lifetime of the process.
///
/// Building the router (152 entries) and recursively traversing every JSON Schema
/// is expensive; doing it on each `tools/list` request was the primary CPU hotspot.
/// The result is immutable after startup, so a `OnceLock` is safe.
fn all_tools_cached() -> &'static [rmcp::model::Tool] {
    static TOOLS: std::sync::OnceLock<Vec<rmcp::model::Tool>> = std::sync::OnceLock::new();
    TOOLS.get_or_init(|| {
        all_tools_full_cached()
            .iter()
            .cloned()
            .map(|mut tool| {
                jq::describe(&mut tool);
                meta::annotate(&mut tool);
                tool
            })
            .collect()
    })
}

/// Input schemas are post-processed to remove `null` from `type` arrays so that
/// optional parameters are represented as plain scalar types (e.g. `"type": "string"`
/// instead of `"type": ["string", "null"]`).  Optionality is already expressed by
/// the field being absent from the `required` array, which is the MCP convention.
pub fn list_tools() -> Vec<rmcp::model::Tool> {
    all_tools_cached().to_vec()
}

/// Tools for the main endpoint (`/mcp`, root): full set minus `authenticate`.
/// Computed once; every `tools/list` response clones from this slice.
fn tools_main_endpoint() -> &'static [rmcp::model::Tool] {
    static MAIN: std::sync::OnceLock<Vec<rmcp::model::Tool>> = std::sync::OnceLock::new();
    MAIN.get_or_init(|| {
        all_tools_cached()
            .iter()
            .filter(|t| t.name != AUTHENTICATE_TOOL_NAME)
            .cloned()
            .collect()
    })
}

/// Tools for the unauthenticated `/agent` endpoint: only `authenticate`.
/// Computed once; every `tools/list` response clones from this one-element slice.
fn tools_agent_endpoint() -> &'static [rmcp::model::Tool] {
    static AGENT: std::sync::OnceLock<Vec<rmcp::model::Tool>> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| {
        all_tools_cached()
            .iter()
            .filter(|t| is_unauthenticated_agent_tool(&t.name))
            .cloned()
            .collect()
    })
}

/// Whether a token-less request on `/agent` may list and call tool `name`.
/// Shared by `list_tools` (via [`tools_agent_endpoint`]) and `call_tool`, so a
/// tool hidden from such a session is also un-callable by name.
fn is_unauthenticated_agent_tool(name: &str) -> bool {
    name == AUTHENTICATE_TOOL_NAME
}

/// Endpoint version bit flags used by [`TOOL_ENDPOINTS`].
const V2: u8 = 1 << 0;
/// The login-free `/public` endpoint (see
/// [`crate::auth::middleware::public_auth_layer`]). Always a subset of [`V2`]:
/// read-only market data, fundamentals, news and research served by OpenAPI
/// over HTTP — nothing account-bound, no writes, and no tool that calls a
/// third-party service directly.
const PUBLIC: u8 = 1 << 1;

/// Single source of truth for restricted-endpoint membership of every
/// registered tool — the per-tool version annotation.
///
/// `/v2` is a **whitelist**: a tool is exposed only when its flags include the
/// matching bit. This is deliberately **default-out** — a tool absent from this
/// table (or marked `0`) appears on no restricted endpoint, so a newly added
/// tool can never silently leak onto a directory-submitted surface.
///
/// - `/v2` — read-only market/fundamental/research analysis plus read-only
///   account/portfolio, read-only order/execution history, IPO market data,
///   watchlist, alerts, sharelist, and community tools. `/v2` still **never**
///   exposes trade execution (`submit_order`/`cancel_order`/`replace_order`),
///   DCA automation, IPO order management (`ipo_orders`/`ipo_order_detail`/
///   `ipo_profit_loss`), or money movement (`deposits`/`withdrawals`/
///   `bank_cards`).
///
/// - `/public` — the `PUBLIC` bit, a strict subset of `/v2`: market data,
///   fundamentals, news and research. Every `/public` call runs on one shared
///   service credential, so it never includes account, order, watchlist,
///   alert or any other personal or write tool.
///
/// Invariants enforced by unit tests: every name is live, every live tool is
/// listed exactly once, the v2 set is disjoint from the trade-write / DCA /
/// IPO-order / money-movement tools, and the public set is read-only and
/// within v2.
const TOOL_ENDPOINTS: &[(&str, u8)] = &[
    // v2 — read-only market / fundamental / research analysis.
    ("business_segments", V2 | PUBLIC),
    ("calc_indexes", V2 | PUBLIC),
    ("candlesticks", V2 | PUBLIC),
    ("company", V2 | PUBLIC),
    ("consensus", V2 | PUBLIC),
    ("depth", V2 | PUBLIC),
    ("dividend", V2 | PUBLIC),
    ("filings", V2 | PUBLIC),
    ("finance_calendar", V2 | PUBLIC),
    ("financial_report_latest", V2 | PUBLIC),
    ("financial_statement", V2 | PUBLIC),
    ("forecast_eps", V2 | PUBLIC),
    ("institution_rating", V2 | PUBLIC),
    ("intraday", V2 | PUBLIC),
    ("market_status", V2 | PUBLIC),
    ("news", V2 | PUBLIC),
    ("news_detail", V2 | PUBLIC),
    ("news_search", V2 | PUBLIC),
    ("quote", V2 | PUBLIC),
    ("rank_list", V2 | PUBLIC),
    ("screener_search", V2 | PUBLIC),
    ("shareholder_top", V2 | PUBLIC),
    ("short_positions", V2 | PUBLIC),
    ("top_movers", V2 | PUBLIC),
    ("trades", V2 | PUBLIC),
    ("valuation", V2 | PUBLIC),
    ("watchlist", V2),
    // v2 — broader read surface plus non-trade write tools (watchlist,
    // alert, sharelist, community).
    ("account_balance", V2),
    ("ah_premium", V2 | PUBLIC),
    ("ah_premium_intraday", V2 | PUBLIC),
    ("alert_add", V2),
    ("alert_delete", V2),
    ("alert_disable", V2),
    ("alert_enable", V2),
    ("alert_list", V2),
    // Not on `/public`: the upstream needs a member ID.
    ("anomaly", V2),
    ("broker_holding", V2 | PUBLIC),
    ("broker_holding_daily", V2 | PUBLIC),
    ("broker_holding_detail", V2 | PUBLIC),
    ("brokers", V2 | PUBLIC),
    ("business_segments_history", V2 | PUBLIC),
    ("capital_distribution", V2 | PUBLIC),
    ("capital_flow", V2 | PUBLIC),
    ("cash_flow", V2),
    ("constituent", V2 | PUBLIC),
    ("corp_action", V2 | PUBLIC),
    ("create_watchlist_group", V2),
    ("delete_watchlist_group", V2),
    ("dividend_detail", V2 | PUBLIC),
    ("estimate_max_purchase_quantity", V2),
    ("estimate_multileg_available_quantity", V2),
    // Not on `/public`: US-account only.
    ("etf_docs", V2),
    // Not on `/public`: its route sits under an account scope upstream.
    ("exchange_rate", V2),
    // Not on `/public`: it calls Frankfurter directly, not OpenAPI.
    ("fx_rate", V2),
    ("get_me", V2),
    ("executive", V2 | PUBLIC),
    ("financial_report", V2 | PUBLIC),
    // Not on `/public`: US-account only.
    ("financial_report_key_metrics", V2),
    ("financial_report_snapshot", V2 | PUBLIC),
    // Not on `/public`: the funds service needs an account channel.
    ("fund_holder", V2),
    ("fund_positions", V2),
    // fund (mutual fund) channel — read-only.
    // Not on `/public`: the funds service needs an account channel.
    ("fund_hot", V2),
    // Not on `/public`: the funds service needs an account channel.
    ("fund_list", V2),
    // Not on `/public`: the funds service needs an account channel.
    ("fund_filters", V2),
    // Not on `/public`: the funds service needs an account channel.
    ("fund_detail", V2),
    // Not on `/public`: the funds service needs an account channel.
    ("fund_analysis", V2),
    // Not on `/public`: the funds service needs an account channel.
    ("fund_analysis_detail", V2),
    // Not on `/public`: the funds service needs an account channel.
    ("fund_trend", V2),
    // Not on `/public`: the funds service needs an account channel.
    ("fund_annual_returns", V2),
    // Not on `/public`: the funds service needs an account channel.
    ("fund_quarterly_returns", V2),
    // Not on `/public`: the funds service needs an account channel.
    ("fund_performance", V2),
    // Not on `/public`: the funds service needs an account channel.
    ("fund_performance_comparison", V2),
    // Not on `/public`: the funds service needs an account channel.
    ("fund_nav", V2),
    // Not on `/public`: the funds service needs an account channel.
    ("fund_nav_history", V2),
    // Not on `/public`: the funds service needs an account channel.
    ("fund_nav_range", V2),
    // Not on `/public`: the funds service needs an account channel.
    ("fund_holdings", V2),
    // Not on `/public`: the funds service needs an account channel.
    ("fund_stock_holdings", V2),
    ("fund_position_overview", V2),
    ("fund_position", V2),
    ("fund_position_performance", V2),
    ("fund_position_profits", V2),
    ("fund_position_nav", V2),
    ("fund_position_dividends", V2),
    ("fund_orders", V2),
    ("fund_order", V2),
    ("fund_transactions", V2),
    // fund order pre-trade validation places nothing, so it stays on /v2
    // alongside estimate_max_purchase_quantity; the fund writes below do not.
    ("fund_validate_order", V2),
    ("history_candlesticks_by_date", V2 | PUBLIC),
    ("history_candlesticks_by_offset", V2 | PUBLIC),
    ("history_executions", V2),
    ("history_market_temperature", V2 | PUBLIC),
    ("history_orders", V2),
    ("industry_peers", V2 | PUBLIC),
    ("industry_rank", V2 | PUBLIC),
    ("industry_valuation", V2 | PUBLIC),
    ("institution_rating_detail", V2 | PUBLIC),
    ("institution_rating_history", V2 | PUBLIC),
    ("institution_rating_industry_rank", V2 | PUBLIC),
    ("institutional_views", V2 | PUBLIC),
    ("invest_relation", V2 | PUBLIC),
    // Not on `/public`: its route sits under an account scope upstream.
    ("ipo_calendar", V2),
    // Not on `/public`: its route sits under an account scope upstream.
    ("ipo_detail", V2),
    // Not on `/public`: its route sits under an account scope upstream.
    ("ipo_listed", V2),
    ("ipo_subscriptions", V2),
    ("macrodata", V2 | PUBLIC),
    ("macrodata_indicators", V2 | PUBLIC),
    ("margin_ratio", V2),
    ("market_temperature", V2 | PUBLIC),
    ("now", V2 | PUBLIC),
    ("operating", V2 | PUBLIC),
    ("option_chain_expiry_date_list", V2 | PUBLIC),
    ("option_chain_info_by_date", V2 | PUBLIC),
    ("option_quote", V2 | PUBLIC),
    ("option_volume", V2 | PUBLIC),
    ("option_volume_daily", V2 | PUBLIC),
    ("order_detail", V2),
    ("participants", V2 | PUBLIC),
    ("profit_analysis", V2),
    ("profit_analysis_detail", V2),
    ("profit_analysis_realized", V2),
    ("quant_run", V2),
    ("rank_categories", V2 | PUBLIC),
    ("risk_assessment", V2),
    ("screener_indicators", V2 | PUBLIC),
    ("screener_recommend_strategies", V2 | PUBLIC),
    ("screener_strategy", V2 | PUBLIC),
    ("screener_user_strategies", V2),
    ("security_facts", V2 | PUBLIC),
    // Not on `/public`: it sits under the Watchlist scope upstream, and
    // `/public` serves General-scope tools only.
    ("security_list", V2),
    ("shareholder", V2 | PUBLIC),
    ("shareholder_detail", V2 | PUBLIC),
    ("sharelist_add", V2),
    ("sharelist_create", V2),
    ("sharelist_delete", V2),
    ("sharelist_detail", V2),
    ("sharelist_list", V2),
    ("sharelist_popular", V2 | PUBLIC),
    ("sharelist_remove", V2),
    ("sharelist_sort", V2),
    ("short_margin", V2),
    ("short_trades", V2 | PUBLIC),
    ("signal_detail", V2),
    ("signals", V2),
    ("statement_export", V2),
    ("statement_list", V2),
    ("static_info", V2 | PUBLIC),
    ("stock_positions", V2),
    ("today_executions", V2),
    ("today_orders", V2),
    ("topic", V2 | PUBLIC),
    ("topic_create", V2),
    ("topic_create_reply", V2),
    ("topic_detail", V2 | PUBLIC),
    ("topic_replies", V2 | PUBLIC),
    ("topic_search", V2 | PUBLIC),
    ("trade_stats", V2 | PUBLIC),
    ("trading_days", V2 | PUBLIC),
    ("trading_session", V2 | PUBLIC),
    ("update_watchlist_group", V2),
    ("valuation_comparison", V2 | PUBLIC),
    ("valuation_history", V2 | PUBLIC),
    ("valuation_rank", V2 | PUBLIC),
    ("warrant_issuers", V2 | PUBLIC),
    ("warrant_list", V2 | PUBLIC),
    ("warrant_quote", V2 | PUBLIC),
    // Excluded from every restricted endpoint — DCA automation, order-write,
    // IPO order management, money movement / PCI.
    ("bank_cards", 0),
    ("cancel_order", 0),
    ("coupon_orders", 0),
    ("coupons", 0),
    ("dca_check", 0),
    ("dca_create", 0),
    ("dca_history", 0),
    ("dca_list", 0),
    ("dca_pause", 0),
    ("dca_resume", 0),
    ("dca_stats", 0),
    ("dca_stop", 0),
    ("dca_update", 0),
    ("deposit_detail", 0),
    ("deposits", 0),
    ("edda_authorizations", 0),
    ("edda_status", 0),
    ("fund_cancel_order", 0),
    ("fund_submit_order", 0),
    ("grid_cancel", 0),
    ("grid_detail", 0),
    ("grid_list", 0),
    ("grid_list_by_ids", 0),
    ("grid_replace", 0),
    ("grid_restart", 0),
    ("grid_submit", 0),
    ("grid_suspend", 0),
    ("grid_symbol_info", 0),
    ("grid_trigger_history", 0),
    ("ipo_order_detail", 0),
    ("ipo_orders", 0),
    ("ipo_profit_loss", 0),
    ("replace_order", 0),
    ("reward_records", 0),
    ("stock_transfers_in", 0),
    ("stock_transfers_out", 0),
    ("submit_multileg_order", 0),
    ("submit_order", 0),
    ("withdrawal_detail", 0),
    ("withdrawals", 0),
    // Reverse-auth tool — only surfaced on the unauthenticated `/agent`
    // endpoint, never on a restricted endpoint.
    ("authenticate", 0),
];

/// Endpoint membership flags for `name`, or `0` when the tool is on no
/// restricted endpoint (or is unknown).
fn endpoint_flags(name: &str) -> u8 {
    TOOL_ENDPOINTS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, f)| *f)
        .unwrap_or(0)
}

/// Whether `name` is exposed on the restricted public `/v2` endpoint.
fn is_v2_public_tool(name: &str) -> bool {
    endpoint_flags(name) & V2 != 0
}

/// Whether `name` is exposed on the login-free `/public` endpoint.
fn is_login_free_tool(name: &str) -> bool {
    endpoint_flags(name) & PUBLIC != 0
}

/// Tool names exposed on the `/public` endpoint, for `/public/tools.json`.
pub fn public_tool_names() -> Vec<&'static str> {
    TOOL_ENDPOINTS
        .iter()
        .filter(|(_, f)| f & PUBLIC != 0)
        .map(|(n, _)| *n)
        .collect()
}

/// Tools for the login-free `/public` endpoint. Computed once.
fn tools_public_endpoint() -> &'static [rmcp::model::Tool] {
    static PUBLIC_TOOLS: std::sync::OnceLock<Vec<rmcp::model::Tool>> = std::sync::OnceLock::new();
    PUBLIC_TOOLS.get_or_init(|| {
        all_tools_cached()
            .iter()
            .filter(|t| is_login_free_tool(t.name.as_ref()))
            .cloned()
            .collect()
    })
}

/// Tool names exposed on the `/v2` endpoint. Used by the `/v2/tools.json`
/// manifest handler to prune the manifest to the allowlist.
pub fn v2_tool_names() -> Vec<&'static str> {
    TOOL_ENDPOINTS
        .iter()
        .filter(|(_, f)| f & V2 != 0)
        .map(|(n, _)| *n)
        .collect()
}

/// Tools for the restricted public `/v2` endpoint. Computed once; every
/// `tools/list` response clones from this slice.
fn tools_v2_endpoint() -> &'static [rmcp::model::Tool] {
    static V2_TOOLS: std::sync::OnceLock<Vec<rmcp::model::Tool>> = std::sync::OnceLock::new();
    V2_TOOLS.get_or_init(|| {
        all_tools_cached()
            .iter()
            .filter(|t| is_v2_public_tool(t.name.as_ref()))
            .cloned()
            .collect()
    })
}

/// Tool descriptors exposed on the restricted public `/v2` endpoint.
/// Used by the `/v2/tools.json` manifest handler.
pub fn v2_list_tools() -> Vec<rmcp::model::Tool> {
    tools_v2_endpoint().to_vec()
}

/// Returns the tool router, built once and cached for the lifetime of the process.
///
/// Used for dispatch and as the source of the cached public tool descriptors.
/// `get_tool` returns those public descriptors, including the common _jq input.
fn cached_router() -> &'static rmcp::handler::server::router::tool::ToolRouter<Longbridge> {
    use rmcp::handler::server::router::tool::ToolRouter;
    static ROUTER: std::sync::OnceLock<ToolRouter<Longbridge>> = std::sync::OnceLock::new();
    ROUTER.get_or_init(Longbridge::tool_router)
}

/// Replace every occurrence of `from` with `to` in all strings of a JSON value.
/// Used to retarget URLs baked into static tool metadata (see
/// [`all_tools_full_cached`]); descriptions live both at the top level of a
/// schema and nested under `properties`, so the walk has to be recursive.
fn replace_in_json_strings(value: &mut serde_json::Value, from: &str, to: &str) {
    match value {
        serde_json::Value::String(text) => {
            if text.contains(from) {
                *text = text.replace(from, to);
            }
        }
        serde_json::Value::Object(map) => {
            for v in map.values_mut() {
                replace_in_json_strings(v, from, to);
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr.iter_mut() {
                replace_in_json_strings(v, from, to);
            }
        }
        _ => {}
    }
}

/// Recursively remove `"null"` from JSON Schema `type` arrays.
/// When the array is left with a single element it is unwrapped to a plain string.
/// A `"default": null` goes too: with `null` gone from the type it would not
/// match the schema it defaults (and omitting the parameter already means none).
fn strip_null_from_type_arrays(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            if map.get("default").is_some_and(serde_json::Value::is_null) {
                map.remove("default");
            }
            if let Some(serde_json::Value::Array(types)) = map.get_mut("type") {
                let filtered: Vec<serde_json::Value> = types
                    .iter()
                    .filter(|t| t.as_str() != Some("null"))
                    .cloned()
                    .collect();
                if filtered.len() == 1 {
                    *map.get_mut("type").unwrap() = filtered.into_iter().next().unwrap();
                } else if filtered.len() < types.len() {
                    *types = filtered;
                }
            }
            for v in map.values_mut() {
                strip_null_from_type_arrays(v);
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr.iter_mut() {
                strip_null_from_type_arrays(v);
            }
        }
        _ => {}
    }
}

/// The `format` values defined by the JSON Schema 2020-12 format-annotation
/// vocabulary. Everything else — notably the numeric formats schemars derives
/// from Rust integer/float types (`usize` -> `uint`, `u64` -> `uint64`, `i64`
/// -> `int64`, `f64` -> `double`, …) — is non-standard, so strict MCP clients
/// log `unknown format "uint" ignored` for it on every tool call. See
/// longbridge/developers#1264.
const STANDARD_JSON_SCHEMA_FORMATS: &[&str] = &[
    "date-time",
    "date",
    "time",
    "duration",
    "email",
    "idn-email",
    "hostname",
    "idn-hostname",
    "ipv4",
    "ipv6",
    "uri",
    "uri-reference",
    "iri",
    "iri-reference",
    "uuid",
    "uri-template",
    "json-pointer",
    "relative-json-pointer",
    "regex",
];

/// Recursively drop every `format` annotation whose value is not a standard
/// JSON Schema format (see [`STANDARD_JSON_SCHEMA_FORMATS`]). `type` is
/// preserved, so an integer/number is still constrained as such; only the
/// advisory, unrecognized keyword is removed. Standard string formats
/// (`date-time`, `uri`, …) are left untouched.
fn strip_nonstandard_formats(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(serde_json::Value::String(fmt)) = map.get("format")
                && !STANDARD_JSON_SCHEMA_FORMATS.contains(&fmt.as_str())
            {
                map.remove("format");
            }
            for v in map.values_mut() {
                strip_nonstandard_formats(v);
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr.iter_mut() {
                strip_nonstandard_formats(v);
            }
        }
        _ => {}
    }
}

fn output_schema_resource_uri(tool_name: &str) -> String {
    format!("{OUTPUT_SCHEMA_RESOURCE_PREFIX}{tool_name}{OUTPUT_SCHEMA_RESOURCE_SUFFIX}")
}

fn output_schema_tool_name(uri: &str) -> Option<&str> {
    let tool_name = uri
        .strip_prefix(OUTPUT_SCHEMA_RESOURCE_PREFIX)?
        .strip_suffix(OUTPUT_SCHEMA_RESOURCE_SUFFIX)?;
    (!tool_name.is_empty() && !tool_name.contains('/')).then_some(tool_name)
}

fn output_schema_resources() -> Vec<Resource> {
    all_tools_full_cached()
        .iter()
        .filter_map(|tool| {
            let schema = tool.output_schema.as_ref()?;
            let uri = output_schema_resource_uri(&tool.name);
            let size = serde_json::to_vec(schema.as_ref())
                .ok()
                .and_then(|bytes| u32::try_from(bytes.len()).ok());
            let title = tool.title.clone().unwrap_or_else(|| tool.name.to_string());
            let mut raw = Resource::new(uri, format!("{}.output_schema", tool.name))
                .with_title(format!("{title} Output Schema"))
                .with_description(format!(
                    "Full JSON Schema for the `{}` tool before optional jq filtering.",
                    tool.name
                ))
                .with_mime_type(OUTPUT_SCHEMA_RESOURCE_MIME);
            if let Some(size) = size {
                raw = raw.with_size(u64::from(size));
            }
            Some(raw)
        })
        .collect()
}

fn read_output_schema_resource(uri: &str) -> Result<ReadResourceResult, McpError> {
    let Some(tool_name) = output_schema_tool_name(uri) else {
        return Err(McpErrorData::resource_not_found(
            "unknown Longbridge resource URI",
            Some(serde_json::json!({ "uri": uri })),
        ));
    };
    let Some(schema) = all_tools_full_cached()
        .iter()
        .find(|tool| tool.name == tool_name)
        .and_then(|tool| tool.output_schema.as_ref())
    else {
        return Err(McpErrorData::resource_not_found(
            "unknown Longbridge output schema resource",
            Some(serde_json::json!({ "uri": uri })),
        ));
    };
    let text = serde_json::to_string_pretty(schema.as_ref()).map_err(|err| {
        McpErrorData::internal_error(
            "failed to serialize output schema resource",
            Some(serde_json::json!({ "uri": uri, "error": err.to_string() })),
        )
    })?;
    Ok(ReadResourceResult::new(vec![
        ResourceContents::text(text, uri).with_mime_type(OUTPUT_SCHEMA_RESOURCE_MIME),
    ]))
}

use crate::tools::quote::{
    CalcIndexesParam, CandlesticksParam, CreateWatchlistGroupParam, DeleteWatchlistGroupParam,
    HistoryCandlesticksByDateParam, HistoryCandlesticksByOffsetParam, MarketDateRangeParam,
    MarketParam, OptionChainByDateParam, OptionVolumeDailyParam, OptionVolumeParam,
    SecurityListParam, ShortPositionsParam, SymbolCountParam, SymbolParam, SymbolsParam,
    UpdateWatchlistGroupParam, WarrantListParam,
};
use crate::tools::trade::{
    CashFlowParam, EstimateMaxQtyParam, EstimateMultiLegQtyParam, HistoryExecutionsParam,
    HistoryOrdersParam, OrderDetailParam, ReplaceOrderParam, SubmitMultiLegOrderParam,
    SubmitOrderParam,
};

#[tool_router(vis = "pub(crate)")]
impl Longbridge {
    /// Authenticate this MCP session using a one-time authorization code.
    #[tool(
        title = "Authenticate",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::account::AuthenticateResponse>(),
        description = "Authenticate when you have no Longbridge credentials yet (e.g. your client could not complete the browser OAuth flow). The user generates a one-time authorization code at https://open.longbridge.com/connect and pastes it to you; pass it as `auth_code`. On success the server returns an access token to use as the Bearer credential on subsequent requests, unlocking the full tool set. If you are not authenticated and the user has not provided a code, direct them to https://open.longbridge.com/connect to generate one."
    )]
    async fn authenticate(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<authenticate::AuthenticateParam>,
    ) -> Result<CallToolResult, McpError> {
        let already = is_authenticated(&ctx);
        measured_tool_call(AUTHENTICATE_TOOL_NAME, format!("{p:?}"), || {
            authenticate::authenticate(already, p)
        })
        .await
    }

    /// Get current UTC time in RFC3339 format.
    #[tool(
        title = "Current Time",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::NowResponse>(),
        description = "Get the current UTC time as a bare RFC3339 string (e.g. \"2025-01-15T08:30:00Z\"); structured content carries it as {now}. Use to determine current date/time before making date-based queries."
    )]
    async fn now(&self) -> Result<CallToolResult, McpError> {
        let now = time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .map_err(|e| {
                McpError::internal_error(format!("failed to format the time: {e}"), None)
            })?;
        // The text is the bare timestamp; only `structuredContent` wraps it
        // (see `attach_structured`).
        Ok(CallToolResult::success(vec![ContentBlock::text(now)]))
    }

    /// Identify the trading account the bearer token is bound to.
    #[tool(
        title = "Current Account",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        meta = profile::profile_tool_meta(),
        output_schema = schema_for::<output::account::GetMeResponse>(),
        description = "Identify the Longbridge trading account this connection is signed in to (the one account the access token is bound to, not every account the user owns). No parameters. Returns {id, nickname, email, dc_region (AP|US), account_no, member_id}: id is the account's stable identifier (its aaid), nickname a readable name such as \"Longbridge Securities Account H11701971\", email always empty; account_no is null for accounts whose token carries none."
    )]
    async fn get_me(&self, ctx: RequestContext<RoleServer>) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("get_me", String::new(), || profile::get_me(&mctx)).await
    }

    /// Get basic information of securities.
    #[tool(
        title = "Security Static Info",
        output_schema = schema_for::<Vec<output::market_data::StaticInfoRow>>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Get reference data for securities: Chinese, Hong Kong and English names, exchange, currency, lot size, total and circulating shares, EPS, EPS TTM, BPS, dividend per share (dividend_per_share; for the yield use calc_indexes DividendRatioTtm), derivative types and board. Use it for lot size, share counts or the listing exchange; for live prices use quote, for valuation ratios calc_indexes, for a business profile company. Returns a top-level array, one entry per symbol. US accounts get .BKKT crypto symbols from a crypto overview with a different shape."
    )]
    async fn static_info(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SymbolsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("static_info", format!("{p:?}"), || {
            quote::static_info(&mctx, p)
        })
        .await
    }

    /// Get the latest price quotes.
    #[tool(
        title = "Quote",
        output_schema = schema_for::<Vec<output::market_data::QuoteRow>>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Real-time price snapshot of securities: last price, previous close, open, high, low, volume, turnover and trade status, plus pre-market, post-market and overnight sessions with data. Use it for current prices; for change (ChangeValue, ChangeRate), PE or market cap use calc_indexes, for options option_quote, for warrants warrant_quote, for bars candlesticks. Returns a top-level array, one entry per symbol; timestamps are exchange local time. Symbols come back canonical (00700.HK as 700.HK); one unknown or without quote access is left out, no error (a request refused whole returns error_code)."
    )]
    async fn quote(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SymbolsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("quote", format!("{p:?}"), || quote::quote(&mctx, p)).await
    }

    /// Get option quotes.
    #[tool(
        title = "Option Quote",
        output_schema = schema_for::<Vec<output::market_data::OptionQuoteRow>>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Get quotes and Greeks for up to 500 option contracts. Symbols must be contract symbols (e.g. AAPL230317P160000.US) from option_chain_info_by_date, not the underlying; for the stock use quote, for daily call/put totals option_volume. Returns per contract last_done, prev_close, open, high, low, volume, turnover, implied_volatility, open_interest, strike and expiry, delta, gamma, theta (per day), vega and rho (per 1% change); times are exchange local. Without option quote access it returns a do-not-retry notice."
    )]
    async fn option_quote(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<quote::OptionSymbolsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("option_quote", format!("{p:?}"), || {
            quote::option_quote(&mctx, p)
        })
        .await
    }

    /// Get warrant quotes.
    #[tool(
        title = "Warrant Quote",
        output_schema = schema_for::<Vec<output::market_data::WarrantQuoteRow>>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Get warrant quotes. Returns a top-level array, one entry per symbol: last_done, prev_close, open, high, low, volume, turnover, trade_status, timestamp, implied_volatility, category, strike_price, expiry_date, conversion_ratio, outstanding_ratio, underlying_symbol. Delta and leverage are in warrant_list, not here. Timestamps are in the exchange's local time (HK/CN/SG +08:00, US America/New_York)."
    )]
    async fn warrant_quote(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SymbolsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("warrant_quote", format!("{p:?}"), || {
            quote::warrant_quote(&mctx, p)
        })
        .await
    }

    /// Get the order book depth.
    #[tool(
        title = "Order Book Depth",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = true),
        output_schema = schema_for::<output::DepthResponse>(),
        description = "Get order book depth for a symbol. Returns {bids[]{position, price, volume, order_num}, asks[]{position, price, volume, order_num}}. Up to 10 price levels."
    )]
    async fn depth(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("depth", format!("{p:?}"), || quote::depth(&mctx, p)).await
    }

    /// Get broker queue data.
    #[tool(
        title = "Broker Queue",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = true),
        output_schema = schema_for::<output::BrokersResponse>(),
        description = "Get broker queue (HK stocks only). Returns {bid_brokers[], ask_brokers[]}, best price first, each level {position (1-based), broker_ids[]}. Arrays can be empty. Map broker IDs to names via participants."
    )]
    async fn brokers(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("brokers", format!("{p:?}"), || quote::brokers(&mctx, p)).await
    }

    /// Get market participant broker information.
    #[tool(
        title = "Market Participants",
        output_schema = schema_for::<Vec<output::market_data::Participant>>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Get HK market participant broker information. Returns a top-level array of {broker_ids[], name_en, name_cn}. Use broker_ids to interpret broker queue data."
    )]
    async fn participants(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("participants", String::new(), || quote::participants(&mctx)).await
    }

    /// Get recent trades.
    #[tool(
        title = "Recent Trades",
        output_schema = schema_for::<Vec<output::market_data::TradeTick>>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Get recent trades (max 1000). Returns a top-level array of {price, volume, timestamp, trade_type, direction, trade_session} for the symbol. Timestamps are in the exchange's local time (HK/CN/SG +08:00, US America/New_York)."
    )]
    async fn trades(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SymbolCountParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("trades", format!("{p:?}"), || quote::trades(&mctx, p)).await
    }

    /// Get intraday line data.
    #[tool(
        title = "Intraday Line",
        output_schema = schema_for::<Vec<output::market_data::IntradayPoint>>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Get intraday minute-by-minute price/volume data. trade_sessions: \"intraday\" (default, regular hours) or \"all\" (include pre-market and post-market). Returns a top-level array of {timestamp, price, avg_price, volume, turnover}. timestamp is the minute in the exchange's local time (HK/CN/SG +08:00, US America/New_York)."
    )]
    async fn intraday(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<quote::IntradayParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("intraday", format!("{p:?}"), || quote::intraday(&mctx, p)).await
    }

    /// Get candlestick (K-line) data.
    #[tool(
        title = "Candlesticks",
        output_schema = schema_for::<Vec<output::market_data::Candlestick>>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Get the latest OHLCV candlesticks (K-lines) of one symbol, up to the newest bar. Use it for the last N bars; for a calendar range use history_candlesticks_by_date, for bars before or after a given time history_candlesticks_by_offset. Returns a top-level array of bars {timestamp (bar open in exchange local time), open, high, low, close, volume, turnover, trade_session, adjust}; fewer than count if the entitlement caps it. Fails once the history-candlestick symbol quota shared by all three tools is used up for new symbols; without quote or history access it returns an error_code placeholder."
    )]
    async fn candlesticks(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<CandlesticksParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("candlesticks", format!("{p:?}"), || {
            quote::candlesticks(&mctx, p)
        })
        .await
    }

    /// Get historical candlesticks by offset.
    #[tool(
        title = "Historical Candlesticks by Offset",
        output_schema = schema_for::<Vec<output::market_data::Candlestick>>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Get up to count OHLCV candlesticks of one symbol ending at (default) or starting from (forward=true) a reference time. Use it to page through history from a known bar or read bars around an event; for the latest bars use candlesticks, for a date range history_candlesticks_by_date. Returns the same bar array as candlesticks; fewer than count if the entitlement caps it. Fails once the history-candlestick symbol quota shared with candlesticks is used up for new symbols; without quote or history access it returns an error_code placeholder."
    )]
    async fn history_candlesticks_by_offset(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<HistoryCandlesticksByOffsetParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("history_candlesticks_by_offset", format!("{p:?}"), || {
            quote::history_candlesticks_by_offset(&mctx, p)
        })
        .await
    }

    /// Get historical candlesticks by date range.
    #[tool(
        title = "Historical Candlesticks by Date",
        output_schema = schema_for::<Vec<output::market_data::Candlestick>>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Get OHLCV candlesticks of one symbol between a start and an end date. Use it when the question names a calendar period (a year, a quarter, a month); for the latest N bars use candlesticks, for bars before or after a given time history_candlesticks_by_offset. Without start_date and end_date it returns the latest 100 bars. Returns the same bar array as candlesticks, timestamp being the bar open in exchange local time. Fails once the history-candlestick symbol quota shared with candlesticks is used up for new symbols; without quote or history access it returns an error_code placeholder."
    )]
    async fn history_candlesticks_by_date(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<HistoryCandlesticksByDateParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("history_candlesticks_by_date", format!("{p:?}"), || {
            quote::history_candlesticks_by_date(&mctx, p)
        })
        .await
    }

    /// Get trading days between dates.
    #[tool(
        title = "Trading Days",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = true),
        output_schema = schema_for::<output::TradingDaysResponse>(),
        description = "List the trading days and half trading days of one market between two dates. Use it to check whether a date is a trading day, find holidays or count sessions; use trading_session for trading hours, market_status for whether a market is open right now, finance_calendar (closed) for closures across markets. start_date and end_date are yyyy-mm-dd; one call covers at most 400 days and a longer span is refused, so split it into consecutive ranges. Returns {trade_days: [date], half_trade_days: [date]}, dates as yyyy-mm-dd."
    )]
    async fn trading_days(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<MarketDateRangeParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("trading_days", format!("{p:?}"), || {
            quote::trading_days(&mctx, p)
        })
        .await
    }

    /// Get option chain expiry date list.
    #[tool(
        title = "Option Expiry Dates",
        output_schema = schema_for::<Vec<String>>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Get option chain expiry dates for a stock or ETF (e.g. AAPL.US, SPY.US). Returns a top-level array of \"yyyy-mm-dd\" strings, today onward. Use with option_chain_info_by_date to get the contracts for one of those dates. Index options (.SPX.US, .NDX.US, .VIX.US) are not offered and return an empty list: use SPY for .SPX.US and QQQ for .NDX.US; .VIX.US has no ETF equivalent."
    )]
    async fn option_chain_expiry_date_list(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("option_chain_expiry_date_list", format!("{p:?}"), || {
            quote::option_chain_expiry_date_list(&mctx, p)
        })
        .await
    }

    /// Get option chain info by expiry date.
    #[tool(
        title = "Option Chain by Date",
        output_schema = schema_for::<Vec<output::market_data::OptionChainContract>>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Get the option contract list for one expiry date. Returns one entry per contract (calls and puts are NOT paired): {symbol, expiry_date, strike_price, direction (Call/Put), option_type (Monthly/Weekly/Quarterly), standard_attr (Normal/Old), days_to_expiry}. Filter on `direction` to split calls from puts, and pass standard_only=true to drop the legacy post-corporate-action contracts. Carries no prices or Greeks — pass the symbols to option_quote for those."
    )]
    async fn option_chain_info_by_date(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<OptionChainByDateParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("option_chain_info_by_date", format!("{p:?}"), || {
            quote::option_chain_info_by_date(&mctx, p)
        })
        .await
    }

    /// Get capital flow of a security.
    #[tool(
        title = "Capital Flow",
        output_schema = schema_for::<Vec<output::market_data::CapitalFlowPoint>>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Get the minute-by-minute net capital inflow of a symbol for the latest trading day only; there is no history for earlier days (use candlesticks volume and turnover for those). Returns a top-level array of {timestamp, inflow}. inflow is currently about 10,000 times too small (an upstream defect being fixed): compare points with each other, do not quote it as an amount. Timestamps are in the exchange's local time (HK/CN/SG +08:00, US America/New_York)."
    )]
    async fn capital_flow(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("capital_flow", format!("{p:?}"), || {
            quote::capital_flow(&mctx, p)
        })
        .await
    }

    /// Get capital distribution.
    #[tool(
        title = "Capital Distribution",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = true),
        output_schema = schema_for::<output::CapitalDistributionResponse>(),
        description = "Get the large/medium/small order capital split of a symbol for the latest trading day only (no history). Returns {timestamp, capital_in{large, medium, small}, capital_out{large, medium, small}, data_available} (decimal strings; currently about 10,000 times too small, an upstream defect being fixed: use them for the split between sizes, not as amounts). data_available is false for symbols with no capital-flow data (e.g. indices) — the other fields are still present but meaningless zeros in that case. Timestamps are in the exchange's local time (HK/CN/SG +08:00, US America/New_York)."
    )]
    async fn capital_distribution(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("capital_distribution", format!("{p:?}"), || {
            quote::capital_distribution(&mctx, p)
        })
        .await
    }

    /// Get trading session schedule.
    #[tool(
        title = "Trading Sessions",
        output_schema = schema_for::<Vec<output::market_data::MarketTradingSessions>>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Get every market's daily trading session hours: intraday, plus pre-market, post-market and overnight where offered. Use it for when a market opens or closes on a normal day; for whether it is open now use market_status, for holidays and half days trading_days. Returns a top-level array of {market, trade_sessions[]{begin_time, end_time, trade_session}}, times as HH:MM:SS in the market's local time. No parameters."
    )]
    async fn trading_session(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("trading_session", String::new(), || {
            quote::trading_session(&mctx)
        })
        .await
    }

    /// Get market temperature.
    #[tool(
        title = "Market Temperature",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = true),
        output_schema = schema_for::<output::MarketTemperatureResponse>(),
        description = "Get current market sentiment temperature. Returns {temperature (0-100), description, valuation (0-100), sentiment (0-100), timestamp}. market: HK/US/CN/SG. Timestamps are in the market's local time (HK/CN/SG +08:00, US America/New_York)."
    )]
    async fn market_temperature(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<MarketParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("market_temperature", format!("{p:?}"), || {
            quote::market_temperature(&mctx, p)
        })
        .await
    }

    /// Get historical market temperature.
    #[tool(
        title = "Historical Market Temperature",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = true),
        output_schema = schema_for::<output::HistoryMarketTemperatureResponse>(),
        description = "Get historical market temperature time series for a market and date range (at most 3 years per call). Returns {type, list[]{temperature, valuation, sentiment, timestamp}}. Timestamps are in the market's local time (HK/CN/SG +08:00, US America/New_York)."
    )]
    async fn history_market_temperature(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<MarketDateRangeParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("history_market_temperature", format!("{p:?}"), || {
            quote::history_market_temperature(&mctx, p)
        })
        .await
    }

    /// List all supported macro-economic indicators.
    #[tool(
        title = "Macro Indicator List",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = true),
        output_schema = schema_for::<output::macrodata::MacroeconomicIndicatorsResponse>(),
        description = "List macro-economic indicators. Filter by keyword and country (US/CN/HK/EU/JP/SG). Use the returned indicator_code with macrodata. Supports offset/limit pagination. Returns {list: [{indicator_code, name, country, importance, periodicity}], count}."
    )]
    async fn macrodata_indicators(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<macrodata::MacroeconomicIndicatorsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("macrodata_indicators", format!("{p:?}"), || {
            macrodata::macrodata_indicators(&mctx, p)
        })
        .await
    }

    /// Get historical data for a macro-economic indicator.
    #[tool(
        title = "Macro Indicator Data",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = true),
        output_schema = schema_for::<output::macrodata::MacroeconomicResponse>(),
        description = "Get historical observations for one macro-economic indicator. Use indicator_code from macrodata_indicators; start_date/end_date accept YYYY-MM-DD. Supports offset/limit pagination. Returns {info: {indicator_code, name, country, describe, importance, periodicity}, data: [{period, release_at, actual_value, forecast_value, previous_value, unit}], count}."
    )]
    async fn macrodata(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<macrodata::MacroeconomicParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("macrodata", format!("{p:?}"), || {
            macrodata::macrodata(&mctx, p)
        })
        .await
    }

    /// Get watchlist groups.
    #[tool(
        title = "Watchlist",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::quote::WatchlistResponse>(),
        description = "List the user's watchlist: every watched security once, with the groups it is in. Use it to read watchlist contents or find a group id for update_watchlist_group or delete_watchlist_group; community lists are sharelist_list. Returns {groups[]{id, name, all}, securities[]{symbol, name, watched_price, watched_at, is_pinned, group_ids[]}, total, has_more, next_offset}; group_ids omit the all group (all: true), which holds everything. total counts the securities the filters keep. At most 150 per call: while has_more, repeat with offset=next_offset and the same filters."
    )]
    async fn watchlist(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<quote::WatchlistParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("watchlist", format!("{p:?}"), || quote::watchlist(&mctx, p)).await
    }

    /// Get filings for a symbol.
    #[tool(
        title = "Filings",
        output_schema = schema_for::<Vec<output::fundamental::FilingItem>>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Get regulatory filings (8-K, 10-Q, 10-K, etc.) for the symbol. Returns a top-level array of {id, title, description, file_name, file_urls[], publish_at}."
    )]
    async fn filings(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("filings", format!("{p:?}"), || quote::filings(&mctx, p)).await
    }

    /// Get warrant issuers.
    #[tool(
        title = "Warrant Issuers",
        output_schema = schema_for::<Vec<output::market_data::WarrantIssuer>>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "List the Hong Kong warrant issuers with their issuer_id and English and Chinese names. Use it to turn an issuer name into the issuer_id that warrant_list's issuer filter takes; it carries no prices (warrant prices come from warrant_list or warrant_quote). Returns a top-level array of {issuer_id, name_en, name_cn}. HK warrants only; no parameters."
    )]
    async fn warrant_issuers(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("warrant_issuers", String::new(), || {
            quote::warrant_issuers(&mctx)
        })
        .await
    }

    /// Get warrant list for a symbol.
    #[tool(
        title = "Warrant List",
        output_schema = schema_for::<Vec<output::market_data::WarrantListRow>>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Get filtered warrant list for an underlying symbol. Returns a top-level array of {symbol, name, warrant_type, status, last_done, change_rate, volume, expiry_date (yyyy-mm-dd), strike_price, implied_volatility, delta, premium, leverage_ratio, effective_leverage, outstanding_ratio, conversion_ratio, …}."
    )]
    async fn warrant_list(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<WarrantListParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("warrant_list", format!("{p:?}"), || {
            quote::warrant_list(&mctx, p)
        })
        .await
    }

    /// Calculate indexes for symbols.
    #[tool(
        title = "Calc Indexes",
        output_schema = schema_for::<Vec<output::market_data::CalcIndexRow>>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Latest market and valuation indicators for many symbols: price change, volume, turnover rate, market cap, PE TTM, PB, dividend yield, multi-day change rates, and for warrants and options their terms, leverage, implied volatility and Greeks. Use it to compare symbols; for a PE history or fair-value band use valuation, for a price snapshot quote. Returns one row per symbol with the requested indexes (a default set when omitted); null means no such value (e.g. PE of an index). Greeks: theta per day, vega and rho per 1%. An unknown symbol, or one without quote access, gets no row and no error."
    )]
    async fn calc_indexes(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<CalcIndexesParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("calc_indexes", format!("{p:?}"), || {
            quote::calc_indexes(&mctx, p)
        })
        .await
    }

    /// Create a watchlist group.
    #[tool(
        title = "Create Watchlist Group",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::quote::CreateWatchlistGroupResponse>(),
        description = "Create a group in the user's own watchlist, optionally filled with securities (CODE.MARKET symbols). Use update_watchlist_group to rename or refill an existing group, and sharelist_create for a community list other users can see. Group names may repeat, so check watchlist first to avoid a duplicate. Returns {id} of the new group. Runs at once, with no dry run."
    )]
    async fn create_watchlist_group(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<CreateWatchlistGroupParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("create_watchlist_group", format!("{p:?}"), || {
            quote::create_watchlist_group(&mctx, p)
        })
        .await
    }

    /// Delete a watchlist group.
    #[tool(
        title = "Delete Watchlist Group",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::quote::DeleteWatchlistGroupResponse>(),
        description = "Delete a watchlist group by its numeric id from watchlist. purge=true also removes the group's securities from every other group; purge=false leaves them in the other groups. To drop only some securities use update_watchlist_group with mode=remove. Returns {id, deleted: true}. Runs at once, with no dry run."
    )]
    async fn delete_watchlist_group(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<DeleteWatchlistGroupParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("delete_watchlist_group", format!("{p:?}"), || {
            quote::delete_watchlist_group(&mctx, p)
        })
        .await
    }

    /// Update a watchlist group.
    #[tool(
        title = "Update Watchlist Group",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::quote::UpdateWatchlistGroupResponse>(),
        description = "Rename a watchlist group or change its securities, by group id from watchlist. mode applies only with securities: add and remove change just the listed symbols; replace (the default) makes the group hold exactly them and drops the rest. Omit securities to only rename. Use delete_watchlist_group to remove the group itself. Returns {id, updated: true}. Runs at once, with no dry run."
    )]
    async fn update_watchlist_group(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<UpdateWatchlistGroupParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("update_watchlist_group", format!("{p:?}"), || {
            quote::update_watchlist_group(&mctx, p)
        })
        .await
    }

    /// Get security list by market and category.
    #[tool(
        title = "Security List",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::quote::SecurityListResponse>(),
        description = "Get the list of securities in a market (US, HK, CN, SG), for every symbol rather than a filtered set (screener_search filters). Omit category for every security, warrants and other derivatives included; category \"Overnight\" keeps those tradable overnight. page: 1-based page number (default 1). count: records per page (default 50). Returns {total, page, count, items[]{symbol, name_en, name_cn}}."
    )]
    async fn security_list(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SecurityListParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("security_list", format!("{p:?}"), || {
            quote::security_list(&mctx, p)
        })
        .await
    }

    /// Get account balance.
    #[tool(
        title = "Account Balance",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<Vec<output::account::AccountBalanceRow>>(),
        description = "Get the account's cash and asset summary per currency: total cash, net assets, buying power, margin and financing figures, and available, withdrawable, frozen and settling cash. Use it for cash or buying-power questions; holdings are in stock_positions, the most one order can buy in estimate_max_purchase_quantity. currency narrows to one currency. Returns a top-level array, one entry per currency. US accounts get a US-specific variant: one entry for the account currency, without the financing and risk fields, with buying-power and margin detail under us."
    )]
    async fn account_balance(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<trade::AccountBalanceParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("account_balance", format!("{p:?}"), || {
            trade::account_balance(&mctx, p)
        })
        .await
    }

    /// Get stock positions.
    #[tool(
        title = "Stock Positions",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for::<output::StockPositionsResponse>(),
        description = "Get stock holdings across all channels: symbol, quantity, sellable available_quantity (the rest is frozen or pending in open orders), start-of-day quantity, cost price and currency. Cash is in account_balance, funds in fund_positions. No market value: multiply quantity by last_done from quote. cost_price follows the average or diluted cost setting; diluted cost nets realized gains, so it can be 0 or negative (not a data error). No parameters. US accounts get a US-specific variant: no available_quantity, but last price and today's P/L; cash, options, crypto and buying power are under us."
    )]
    async fn stock_positions(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("stock_positions", String::new(), || {
            trade::stock_positions(&mctx)
        })
        .await
    }

    /// Get fund positions.
    #[tool(
        title = "Fund Positions",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for::<output::FundPositionsResponse>(),
        description = "Get current fund positions. Returns list[].fund_info[]{counter_id, symbol_name, currency, holding_units, current_net_asset_value, cost_net_asset_value, net_asset_value_day}. counter_id is the fund id (e.g. UT/FD/HK0000384492); its last /-separated segment is the ISIN."
    )]
    async fn fund_positions(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_positions", String::new(), || {
            trade::fund_positions(&mctx)
        })
        .await
    }

    /// Get margin ratio.
    #[tool(
        title = "Margin Ratio",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for::<output::MarginRatioResponse>(),
        description = "Get margin ratio for a symbol. Returns {im_factor (initial margin), mm_factor (maintenance margin), fm_factor (forced liquidation)} as decimal strings."
    )]
    async fn margin_ratio(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("margin_ratio", format!("{p:?}"), || {
            trade::margin_ratio(&mctx, p)
        })
        .await
    }

    /// Get the member's risk assessment (suitability) profile.
    #[tool(
        title = "Risk Assessment",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for::<output::RiskAssessmentResponse>(),
        description = "Get the signed-in member's risk-assessment (suitability) profile: questionnaire risk level, score and date, professional-investor status, qualification approvals, deadlines and strategy risk levels. No parameters. Report values as returned: the server defines no vocabulary or ordering for them, so never judge product eligibility or suitability from them. approvals values are strings (pass, false); pi_end_at and deadlines are raw values in an undocumented unit (0 means not set)."
    )]
    async fn risk_assessment(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("risk_assessment", String::new(), || {
            trade::risk_assessment(&mctx)
        })
        .await
    }

    /// Get today's orders.
    #[tool(
        title = "Today's Orders",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<Vec<output::account::OrderRow>>(),
        description = "List orders placed today with status, fills and take-profit/stop-loss legs. Use it for open orders and before resending an unconfirmed write; earlier days are in history_orders, fills in today_executions. Filter by symbol, side or order_id (with is_attached=true, an attached leg). Returns a top-level array of every order (US: up to 500) unless page/page_size pick one page (a full page may have more). US accounts get a US-specific variant: today starts 20:00 New York time yesterday, so overnight orders also appear in yesterday's history_orders (dedupe by order_id); is_attached is ignored."
    )]
    async fn today_orders(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<trade::TodayOrdersParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("today_orders", format!("{p:?}"), || {
            trade::today_orders(&mctx, p)
        })
        .await
    }

    /// Get order detail.
    #[tool(
        title = "Order Detail",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for::<output::OrderDetailResponse>(),
        description = "Get one order's full detail by order_id: status, quantities, prices, fills, fees, status history and take-profit/stop-loss legs. To find orders use today_orders or history_orders. One order only: never loop it over many orders to total fees or P&L (it hits rate limits); use profit_analysis or profit_analysis_detail. For an attached leg, pass its ID with is_attached=true (charge_detail null). US accounts get a US-specific variant: order_id must be alphanumeric, is_attached is ignored, time_in_force and the fee fields are absent and fees come under us_charge_detail."
    )]
    async fn order_detail(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<OrderDetailParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("order_detail", format!("{p:?}"), || {
            trade::order_detail(&mctx, p)
        })
        .await
    }

    /// Cancel an order.
    #[tool(
        title = "Cancel Order",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::OrderActionResult>(),
        description = "Cancel an open order by order_id (from today_orders); fails if it is already filled or cancelled. is_attached=true cancels one take-profit/stop-loss leg by its own ID; cancelling a parent cancels its legs. The preview echoes the order. Executed, it returns status \"cancelled\". DRY RUN unless execute is the confirmation_code from its own dry run: show the user the preview and re-send with the code only after they explicitly confirm this exact request, never on your own or in the turn they first ask. A client that can ask the user shows a form instead and ignores execute."
    )]
    async fn cancel_order(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<trade::CancelOrderParam>,
        InputResponses(input_responses): InputResponses,
        RequestState(request_state): RequestState,
    ) -> Result<CallToolResponse, McpError> {
        let mctx = extract_context(&ctx)?;
        let confirm = Confirmer::new(&ctx, input_responses, request_state);
        let result = measured_tool_call("cancel_order", format!("{p:?}"), || {
            trade::cancel_order(&mctx, &confirm, p)
        })
        .await?;
        Ok(confirm.respond(result))
    }

    /// Get today's trade executions.
    #[tool(
        title = "Today's Executions",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<Vec<output::account::ExecutionRow>>(),
        description = "Get today's trade executions (fills). Returns a top-level array of {order_id, trade_id, symbol, side, quantity, price, trade_done_at}; side comes from the fill's order and is \"\" when unresolved (US: the order could not be resolved; call order_detail(order_id) for it). Pass symbol or order_id to filter."
    )]
    async fn today_executions(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<trade::TodayExecutionsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("today_executions", format!("{p:?}"), || {
            trade::today_executions(&mctx, p)
        })
        .await
    }

    /// Get historical orders (not including today).
    #[tool(
        title = "Historical Orders",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<Vec<output::account::OrderRow>>(),
        description = "List orders submitted between start_time and end_time, excluding today (today_orders); fills: history_executions. For fees or P&L over many orders use profit_analysis, not order_detail each. A bare yyyy-mm-dd is a UTC day. Returns a top-level array of {order_id, symbol, side, status, quantity, price, submitted_at}: every order (US: up to 500), or one page via page/page_size (a full page may have more). US accounts get a US-specific variant: a bare date is a New York day, a range covering today includes it, and orders from 20:00 ET yesterday also appear in today_orders (dedupe by order_id)."
    )]
    async fn history_orders(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<HistoryOrdersParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("history_orders", format!("{p:?}"), || {
            trade::history_orders(&mctx, p)
        })
        .await
    }

    /// Get historical executions.
    #[tool(
        title = "Historical Executions",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<Vec<output::account::ExecutionRow>>(),
        description = "List every trade fill between start_time and end_time, all pages joined into one result. Use today_executions for today's fills, history_orders for orders. A bare yyyy-mm-dd is a UTC day, or a New York day for US accounts. Returns a top-level array of {order_id, trade_id, symbol, side, quantity, price, trade_done_at}; trade_id is the dedupe key and side is Unknown when it cannot be resolved. AP accounts filter by fill time; US accounts can lag across days at the range edges, so widen the range by a day each side and filter on trade_done_at."
    )]
    async fn history_executions(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<HistoryExecutionsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("history_executions", format!("{p:?}"), || {
            trade::history_executions(&mctx, p)
        })
        .await
    }

    /// Get cash flow records.
    #[tool(
        title = "Cash Flow",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<Vec<output::account::CashFlowRow>>(),
        description = "List the account's cash flow records (deposits, withdrawals, dividends and other cash movements) between start_time and end_time, newest first. For the status of a deposit or withdrawal application use deposits or withdrawals; for trade fills use history_executions. A bare yyyy-mm-dd is a UTC day. Returns a top-level array of {transaction_flow_name, direction, balance, currency, business_time, symbol, description}; use the sign of balance, not direction. US accounts get a US-specific variant: the same array plus quantity and ref_no, at most 2000 records (narrow the range when 2000 come back)."
    )]
    async fn cash_flow(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<CashFlowParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("cash_flow", format!("{p:?}"), || trade::cash_flow(&mctx, p)).await
    }

    /// Submit an order.
    #[tool(
        title = "Submit Order",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::SubmitOrderResult>(),
        description = "Place a buy or sell order, optionally with take-profit/stop-loss legs (attached_order_type plus leg prices; covered by the preview and code). Option strategies: submit_multileg_order. Price fields follow order_type. After a timeout, check today_orders before resending. Returns {dry_run, order_id}. DRY RUN unless execute is the confirmation_code from its own dry run: show the user the preview and re-send with the code only after they explicitly confirm this exact request, never on your own or in the turn they first ask. A client that can ask the user shows a form instead and ignores execute."
    )]
    async fn submit_order(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SubmitOrderParam>,
        InputResponses(input_responses): InputResponses,
        RequestState(request_state): RequestState,
    ) -> Result<CallToolResponse, McpError> {
        let mctx = extract_context(&ctx)?;
        let confirm = Confirmer::new(&ctx, input_responses, request_state);
        let result = measured_tool_call("submit_order", format!("{p:?}"), || {
            trade::submit_order(&mctx, &confirm, p)
        })
        .await?;
        if let Some(input_required) = confirm.take_input_required() {
            return Ok(input_required.into());
        }
        // A client that declared the tasks extension gets a task that follows
        // the order (see `support::order_task`); everyone else the order ID.
        // `tasks/get` cannot read US orders yet, so a US account keeps the
        // plain order ID rather than a task it could never follow.
        let tasks = ctx
            .client_capabilities()
            .is_some_and(|caps| caps.supports_tasks())
            && mctx.dc_region().await != longbridge::DcRegion::Us;
        let submitted = result
            .structured_content
            .as_ref()
            .filter(|v| v["dry_run"] == false && result.is_error != Some(true))
            .and_then(|v| v["order_id"].as_str());
        Ok(match submitted {
            Some(order_id) if tasks => {
                rmcp::model::CreateTaskResult::new(support::order_task::created(order_id)).into()
            }
            _ => result.into(),
        })
    }

    /// Submit a multi-leg option combination order.
    #[tool(
        title = "Submit Multi-Leg Order",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::SubmitOrderResult>(),
        description = "Place a multi-leg option strategy (spreads, straddles, strangles, collars, covered calls/puts) as one order whose legs fill or rest together. side is the strategy's direction; legs[] list option symbols in strategy order with a positive ratio_quantity. LO needs submitted_price, the net price. DRY RUN unless execute is the confirmation_code from its own dry run: show the user the preview and re-send with the code only after they explicitly confirm this exact request, never on your own or in the turn they first ask. A client that can ask the user shows a form instead and ignores execute."
    )]
    async fn submit_multileg_order(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<SubmitMultiLegOrderParam>,
        InputResponses(input_responses): InputResponses,
        RequestState(request_state): RequestState,
    ) -> Result<CallToolResponse, McpError> {
        let mctx = extract_context(&ctx)?;
        let confirm = Confirmer::new(&ctx, input_responses, request_state);
        let result = measured_tool_call("submit_multileg_order", format!("{p:?}"), || {
            trade::submit_multileg_order(&mctx, &confirm, p)
        })
        .await?;
        Ok(confirm.respond(result))
    }

    /// Replace (modify) an order.
    #[tool(
        title = "Replace Order",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::OrderActionResult>(),
        description = "Modify an open order's quantity, price, trigger, trailing params or take-profit/stop-loss legs (attached_order_type with prices adds or reprices one; attached_profit_taker_id / attached_stop_loss_id pick one; attached_cancel_all=true drops all). The preview shows the current order beside it. Returns status \"replaced\". DRY RUN unless execute is the confirmation_code from its own dry run: show the preview, re-send with the code only after the user explicitly confirms this exact request, never on your own or in the turn they first ask. A client that can ask shows a form and ignores execute."
    )]
    async fn replace_order(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ReplaceOrderParam>,
        InputResponses(input_responses): InputResponses,
        RequestState(request_state): RequestState,
    ) -> Result<CallToolResponse, McpError> {
        let mctx = extract_context(&ctx)?;
        let confirm = Confirmer::new(&ctx, input_responses, request_state);
        let result = measured_tool_call("replace_order", format!("{p:?}"), || {
            trade::replace_order(&mctx, &confirm, p)
        })
        .await?;
        Ok(confirm.respond(result))
    }

    /// Estimate max purchase quantity.
    #[tool(
        title = "Estimate Max Purchase Quantity",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for::<output::EstimateMaxQtyResponse>(),
        description = "Estimate maximum buy/sell quantity for a symbol. Returns {cash_max_qty, margin_max_qty} (decimal strings). Only symbol is required; side (case-insensitive Buy/Sell) defaults to Buy, order_type (case-insensitive) defaults to LO, and price is optional."
    )]
    async fn estimate_max_purchase_quantity(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<EstimateMaxQtyParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("estimate_max_purchase_quantity", format!("{p:?}"), || {
            trade::estimate_max_purchase_quantity(&mctx, p)
        })
        .await
    }

    /// Estimate multi-leg option combination trading info.
    #[tool(
        title = "Estimate Multi-leg Option Trading Info",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for::<output::EstimateMultiLegQtyResponse>(),
        description = "Estimate how many combinations of a US multi-leg option strategy the account can open, and the margin impact, before submit_multileg_order. Returns {max_open_qty, unit_margin, initial_margin_change, maintenance_margin_change} as decimal strings, computed from current market prices. Required: side, order_type (LO or MO), submitted_quantity, strategy and legs (option symbols, plus the underlying for covered strategies; any order). submitted_price is required for LO; use MO to estimate without a price. US market only."
    )]
    async fn estimate_multileg_available_quantity(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<EstimateMultiLegQtyParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call(
            "estimate_multileg_available_quantity",
            format!("{p:?}"),
            || trade::estimate_multileg_available_quantity(&mctx, p),
        )
        .await
    }

    /// Get financial reports (income statement, balance sheet, cash flow).
    #[tool(
        title = "Financial Report",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::us_market::FinancialReportResponse>(),
        description = "Get statement line items as time series: each item's values across periods, with yoy (in percent), share of total and industry ranking. kind picks IS, BS, CF or all (default). Use it to follow items over time or across statements; financial_statement lays out one statement per period, financial_report_latest gives the latest headline figures. Quarterly values are single-quarter; no TTM. periods (default 8) caps each series. Returns {report, list{i_s|b_s|c_f{indicators[]{accounts[]{name, values[]}}}}}. A US account querying a .US symbol without kind gets a US shape (is_list/bs_list/cf_list)."
    )]
    async fn financial_report(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::FinancialReportParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("financial_report", format!("{p:?}"), || {
            fundamental::financial_report(&mctx, p)
        })
        .await
    }

    /// Get institution rating summary (analyst consensus + target price).
    #[tool(
        title = "Institution Rating",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::InstitutionRatingResponse>(),
        description = "Get institution rating summary. Returns analyst{evaluate{buy, over, hold, under, sell, no_opinion, total}, target{highest_price, lowest_price, prev_close}, industry_name, industry_rank, industry_total} and instratings{recommend (consensus recommendation), target (consensus mean target price), change (upside of target vs. the current price, %), updated_at (yyyy-mm-dd)}. If one of the two upstream calls fails, the other half is still returned with warnings[] naming what is missing."
    )]
    async fn institution_rating(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("institution_rating", format!("{p:?}"), || {
            fundamental::institution_rating(&mctx, p)
        })
        .await
    }

    /// Get institution rating detail (historical ratings and target prices).
    #[tool(
        title = "Institution Rating Detail",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::InstitutionRatingDetailResponse>(),
        description = "Get historical rating distribution and consensus target price history. Returns evaluate.list[]{date, strong_buy, buy, hold, under, sell} (rating counts per snapshot), target{updated_at, prediction_accuracy, list[]{date, timestamp, price, avg_target, min_target, max_target, meet}} (consensus target range vs. share price), and ccy_symbol. Aggregated across analysts; no per-firm or per-analyst rows."
    )]
    async fn institution_rating_detail(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("institution_rating_detail", format!("{p:?}"), || {
            fundamental::institution_rating_detail(&mctx, p)
        })
        .await
    }

    /// Get dividend history.
    #[tool(
        title = "Dividend",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::DividendResponse>(),
        description = "Get dividend history for the symbol. Returns {total, list: [{id, desc, counter_id, record_date, ex_date, payment_date (yyyy-mm-dd)}]}; the amount is only in the desc text. US accounts querying a .US symbol get a US-specific variant (e.g. dividend_yield_ttm is a percent value: 0.34 means 0.34%). The region is detected from the account automatically."
    )]
    async fn dividend(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("dividend", format!("{p:?}"), || {
            fundamental::dividend(&mctx, p)
        })
        .await
    }

    /// Get dividend distribution details.
    #[tool(
        title = "Dividend Detail",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::DividendDetailResponse>(),
        description = "Get detailed dividend distribution schemes. Returns list[]{desc, record_date, ex_date, payment_date (yyyy-mm-dd)}, newest first. desc is the localized human-readable scheme (amount and currency in text, may contain a newline); there are no separate cash/stock amount fields."
    )]
    async fn dividend_detail(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("dividend_detail", format!("{p:?}"), || {
            fundamental::dividend_detail(&mctx, p)
        })
        .await
    }

    /// Get EPS forecast data.
    #[tool(
        title = "Forecast EPS",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::ForecastEpsResponse>(),
        description = "Get EPS forecast history. Returns items[], one analyst consensus snapshot per forecast window: {forecast_start_date, forecast_end_date, forecast_eps_mean, forecast_eps_median, forecast_eps_lowest, forecast_eps_highest, institution_total, institution_up, institution_down}. Forecasts only, no actual EPS or surprise; use consensus for estimate-vs-actual."
    )]
    async fn forecast_eps(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("forecast_eps", format!("{p:?}"), || {
            fundamental::forecast_eps(&mctx, p)
        })
        .await
    }

    /// Get financial consensus estimates.
    #[tool(
        title = "Analyst Consensus",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::ConsensusResponse>(),
        description = "Get financial consensus estimates for upcoming periods. Returns {currency, current_period, opt_periods, current_index, list: [{fiscal_year, fiscal_period, period_text, details: [{key (revenue/ebit/net_income/normalized_net_income/eps/normalized_eps), estimate, actual, is_released, comp, comp_value, comp_desc}]}], legend: {<key>: {name, description}}}. US accounts querying a .US symbol get a US-specific variant (adds ai_summary, with different per-period fields). The region is detected from the account automatically."
    )]
    async fn consensus(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("consensus", format!("{p:?}"), || {
            fundamental::consensus(&mctx, p)
        })
        .await
    }

    /// Get valuation overview (PE, PB, PS, dividend yield).
    #[tool(
        title = "Valuation",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::ValuationResponse>(),
        description = "Get where a stock's PE sits in its past year: a daily PE series over 1 year, its median and fair-value band, and a summary with percentile and industry rank. Use it for PE history context. For the current PE use calc_indexes PeTtmRatio (TTM at the latest price); compare peers with industry_valuation. This series is not labelled TTM or static, so its last value can differ from PeTtmRatio: do not mix them. Returns {range, metrics.pe{low, median, high, desc, list[]}}; low/high ≈ 20th/80th percentiles of list, not min/max. A US account querying a .US symbol gets a current-PE snapshot, no series."
    )]
    async fn valuation(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("valuation", format!("{p:?}"), || {
            fundamental::valuation(&mctx, p)
        })
        .await
    }

    /// Get detailed valuation history.
    #[tool(
        title = "Valuation History",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::ValuationHistoryResponse>(),
        description = "Get a stock's PE valuation in long-term context: current PE with a summary, the fair-value band and series over a lookback of range years, and industry peers. Use it for percentile and peer comparison over years; for the 1-year daily PE series use valuation, for the current PE TTM calc_indexes. Returns overview{indicator, metrics.pe, range, date}, history{range, metrics.pe{low, median, high, list[]}}, peers.pe{industry_median, list[]}, stocks. low/high are about the 20th/80th percentiles of the series, not its min/max. PE only: no PB, PS or dividend yield."
    )]
    async fn valuation_history(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("valuation_history", format!("{p:?}"), || {
            fundamental::valuation_history(&mctx, p)
        })
        .await
    }

    /// Get industry valuation comparison.
    #[tool(
        title = "Industry Valuation",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::IndustryValuationResponse>(),
        description = "Get industry valuation comparison for peers in the same industry. Returns list[]{symbol, name, market, currency, price_close, market_value, pe, pe_ttm, pb, ps, div_yld, roe, roa, net_margin, eps, bps, dps, div_payout_ratio, net_income, …, history[]{date, pe, pb, ps}}; div_yld, roe, roa and div_payout_ratio are in percent. pe is the industry dataset's, on an unspecified earnings basis; quote pe_ttm (calc_indexes PeTtmRatio) for the current PE. Timestamps are in the exchange's local time (HK/CN/SG +08:00, US America/New_York)."
    )]
    async fn industry_valuation(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("industry_valuation", format!("{p:?}"), || {
            fundamental::industry_valuation(&mctx, p)
        })
        .await
    }

    /// Get company overview.
    #[tool(
        title = "Company Profile",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::CompanyResponse>(),
        description = "Get company overview. Returns a flat object of strings: name, company_name, ticker, market, sector, category, region, founded, listing_date, employees, chairman, manager, website, address, profile, … US accounts querying a .US symbol get a US-specific variant {intro, market_cap, ccy_symbol, top_rank_tags[], share_list[], detail_url}. The region is detected from the account automatically."
    )]
    async fn company(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("company", format!("{p:?}"), || {
            fundamental::company(&mctx, p)
        })
        .await
    }

    /// Get company executives.
    #[tool(
        title = "Executive",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::ExecutiveResponse>(),
        description = "Get company executive and board member information. Returns professional_list[] (one entry per symbol) {symbol, total, forward_url, professionals[]{id, name, title, biography, wiki_url}}."
    )]
    async fn executive(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("executive", format!("{p:?}"), || {
            fundamental::executive(&mctx, p)
        })
        .await
    }

    /// Get shareholders.
    #[tool(
        title = "Shareholders",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::ShareholderResponse>(),
        description = "Get major shareholders of a symbol with their latest reported holding change. Returns shareholder_list[]{shareholder_name, percent_of_shares, shares_changed (negative = reduced), report_date, stocks[]{symbol, market, code, chg}}; stocks[] lists securities linked to the holder and is often empty."
    )]
    async fn shareholder(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("shareholder", format!("{p:?}"), || {
            fundamental::shareholder(&mctx, p)
        })
        .await
    }

    /// Get fund holders.
    #[tool(
        title = "Fund Holders",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::FundHolderResponse>(),
        description = "Get funds and ETFs that hold a given symbol. Returns lists[]{symbol (the fund's symbol), name, currency, position_ratio (weight of the queried stock in the fund, in percent), report_date}."
    )]
    async fn fund_holder(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_holder", format!("{p:?}"), || {
            fundamental::fund_holder(&mctx, p)
        })
        .await
    }

    /// Get corporate actions.
    #[tool(
        title = "Corporate Actions",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::CorpActionResponse>(),
        description = "Get corporate events for a symbol: earnings dates, dividends, splits, buybacks, name changes, etc. Returns items[]{id, date (yyyy-mm-dd), date_type, act_type, act_desc, action (kind code, e.g. ReportDate, DividendExDate), recent, is_delay, delay_content, live}; date_type / act_type / act_desc are localized text, and live is the linked broadcast (e.g. an earnings call: {name, started_at, symbols[]}) or null."
    )]
    async fn corp_action(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("corp_action", format!("{p:?}"), || {
            fundamental::corp_action(&mctx, p)
        })
        .await
    }

    /// Get the listed companies a symbol's company holds stakes in.
    #[tool(
        title = "Company Equity Holdings",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::InvestRelationResponse>(),
        description = "Get the listed companies that a symbol's company holds stakes in (investment relationships, not investor-relations events). Returns invest_securities[]{company_name, symbol, currency, percent_of_shares (stake, %), shares_value (market value of the stake), shares_rank}, plus forward_url. Empty when the company has no listed holdings."
    )]
    async fn invest_relation(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("invest_relation", format!("{p:?}"), || {
            fundamental::invest_relation(&mctx, p)
        })
        .await
    }

    /// Get operating metrics.
    #[tool(
        title = "Operating Performance",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::OperatingResponse>(),
        description = "Get company operating reviews by reporting period (HK stocks only; other markets return an empty list). Returns list[], newest first (8 reports by default; set count for more), of {id, report (e.g. saf), title, txt (management commentary / operating review), latest, financial{currency, indicators[]{field_name, indicator_name, indicator_value (display string with localized units), yoy (%)}}}."
    )]
    async fn operating(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::OperatingParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("operating", format!("{p:?}"), || {
            fundamental::operating(&mctx, p)
        })
        .await
    }

    /// Get market trading status.
    #[tool(
        title = "Market Status",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::market::MarketStatusResponse>(),
        description = "Get current market trading status for all markets. Returns market_time[]{market, trade_status (Trading/Closed/Mid-Day Break/Pre-Market/Post-Market/Overnight), timestamp}. Timestamps are in the market's local time (HK/CN/SG +08:00, US America/New_York). This is the status now; for holidays and future trading days use trading_days."
    )]
    async fn market_status(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("market_status", String::new(), || {
            market::market_status(&mctx)
        })
        .await
    }

    /// Get broker holding data.
    #[tool(
        title = "Broker Holding",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::market::BrokerHoldingResponse>(),
        description = "Get top broker holding changes for a symbol (HK stocks only; sourced from HKEX CCASS participant disclosure). The period argument picks the window: last 1 (default), 5, 20 or 60 days. Returns {updated_at (disclosure date, e.g. \"2026-01-02\"), buy[], sell[]}: the participants with the largest net increase / decrease over the window, each {name, parti_number, chg (net change in shares held, negative for sellers), strong}. Pass parti_number to broker_holding_daily for one participant's daily history. Non-HK symbols return empty arrays."
    )]
    async fn broker_holding(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<market::BrokerHoldingParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("broker_holding", format!("{p:?}"), || {
            market::broker_holding(&mctx, p)
        })
        .await
    }

    /// Get broker holding detail.
    #[tool(
        title = "Broker Holding Detail",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::market::BrokerHoldingDetailResponse>(),
        description = "Get the broker holding list for a symbol, largest holding first (50 brokers by default; set count for more; HK stocks only; sourced from HKEX CCASS participant disclosure). Returns {updated_at (disclosure date, e.g. \"2026-01-02\"), list[]{name, parti_number, shares{value, chg_1, chg_5, chg_20, chg_60}, ratio{value, chg_1, chg_5, chg_20, chg_60}, strong}}: shares held and the fraction of shares held (ratio, e.g. \"0.0108\"), each with its change over the last 1/5/20/60 days. Non-HK symbols return an empty list."
    )]
    async fn broker_holding_detail(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<market::BrokerHoldingDetailParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("broker_holding_detail", format!("{p:?}"), || {
            market::broker_holding_detail(&mctx, p)
        })
        .await
    }

    /// Get daily broker holding for a specific broker.
    #[tool(
        title = "Broker Holding (Daily)",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::market::BrokerHoldingDailyResponse>(),
        description = "Get daily holding history for a specific broker (by broker_id) in a symbol (HK stocks only; sourced from HKEX CCASS participant disclosure). Returns {list[]{date (e.g. \"2026-10-15\"), holding (shares held), chg (change vs the prior day), ratio (fraction of issued shares)}}, newest first."
    )]
    async fn broker_holding_daily(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<market::BrokerHoldingDailyParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("broker_holding_daily", format!("{p:?}"), || {
            market::broker_holding_daily(&mctx, p)
        })
        .await
    }

    /// Get AH premium K-line data.
    #[tool(
        title = "A/H Premium",
        output_schema = schema_for::<output::market_data::AhPremiumResponse>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Get A/H share premium history for a dual-listed HK symbol (e.g. 939.HK). Returns {klines[]{timestamp, aprice, apreclose, hprice, hpreclose, currency_rate, ahpremium_rate}}; ahpremium_rate is a ratio (-0.27 = H trades 27% below A). Timestamps are in the exchange's local time (HK/CN/SG +08:00, US America/New_York)."
    )]
    async fn ah_premium(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<market::AhPremiumParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("ah_premium", format!("{p:?}"), || {
            market::ah_premium(&mctx, p)
        })
        .await
    }

    /// Get AH premium intraday data.
    #[tool(
        title = "A/H Premium (Intraday)",
        output_schema = schema_for::<output::market_data::AhPremiumIntradayResponse>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Get today's minute-by-minute A/H share premium for a dual-listed HK symbol (e.g. 939.HK). Returns {klines[]{timestamp, aprice, hprice, ahpremium_rate, currency_rate}, apreclose, hpreclose}; ahpremium_rate is a ratio. Timestamps are in the exchange's local time (HK/CN/SG +08:00, US America/New_York)."
    )]
    async fn ah_premium_intraday(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<market::SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("ah_premium_intraday", format!("{p:?}"), || {
            market::ah_premium_intraday(&mctx, p)
        })
        .await
    }

    /// Get trade statistics.
    #[tool(
        title = "Trade Statistics",
        output_schema = schema_for::<output::market_data::TradeStatsResponse>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Get trade statistics (buy/sell/neutral distribution by price) for a price-volume profile. Not available for indices (e.g. HSI.HK, .DJI.US). Returns {trades[]{price, buy_amount, sell_amount, neutral_amount}, statistics{avgprice, trades_count, total_amount, buy, sell, neutral, preclose, timestamp, trade_date[]}}. Timestamps are in the exchange's local time (HK/CN/SG +08:00, US America/New_York)."
    )]
    async fn trade_stats(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<market::SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("trade_stats", format!("{p:?}"), || {
            market::trade_stats(&mctx, p)
        })
        .await
    }

    /// Get market anomalies.
    #[tool(
        title = "Market Anomaly",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::market::AnomalyResponse>(),
        description = "Get market anomaly alerts (unusual price/volume changes). market: HK/US/CN/SG. symbol: optional, filter to a specific stock. count: results per page (default 50, max 100). Returns {changes[]{id, symbol, name, alert_type, alert_name (e.g. rapid rise), alert_time, change_values[] (display strings, e.g. \"+2.04%\"), emotion (1 bullish, 2 bearish)}, all_off}. Timestamps are in the exchange's local time (HK/CN/SG +08:00, US America/New_York)."
    )]
    async fn anomaly(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<market::AnomalyParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("anomaly", format!("{p:?}"), || market::anomaly(&mctx, p)).await
    }

    /// Get index constituents or ETF asset allocation.
    #[tool(
        title = "Index Constituents / ETF Asset Allocation",
        output_schema = schema_for::<output::market_data::ConstituentResponse>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "List the members of an index, or an ETF's asset allocation. Index (e.g. HSI.HK, .NDX.US): {total, rise_num, fall_num, flat_num, stocks[]{symbol, name, last_done, prev_close, chg, inflow, ...}}, largest market cap first, at most 520; returned marks fewer than total (upstream_capped or size_capped). Long lists keep only the row_fields named; use _jq like .stocks|map(.symbol). ETF (e.g. QQQ.US, 2800.HK): info[] grouped by asset_type 1 holdings, 2 region, 3 asset class, 4 industry, each {report_date, lists[]{name, position_ratio}}. ETF tried first. Funds holding a stock: fund_holder."
    )]
    async fn constituent(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<market::IndexSymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("constituent", format!("{p:?}"), || {
            market::constituent(&mctx, p)
        })
        .await
    }

    /// Get finance calendar events.
    #[tool(
        title = "Financial Calendar",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::market::FinanceCalendarResponse>(),
        description = "Scheduled events by day for one category: earnings (report), macro data (macrodata), dividends, splits, IPOs or market closures (closed); one stock's events: corp_action. start_date defaults to today (UTC), end_date to 7 days later; at most 31 days per call (longer: first 31, partial: true). Pass market: unfiltered earnings get truncated. Returns {list[]{date, count, infos[]}}; fewer infos than count: incomplete day. date is a UTC+8 day (US events after noon ET fall a day later); infos[].date is display text, compare datetime. Times are market-local for report, macrodata, closed, else UTC."
    )]
    async fn finance_calendar(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<calendar::FinanceCalendarParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("finance_calendar", format!("{p:?}"), || {
            calendar::finance_calendar(&mctx, p)
        })
        .await
    }

    // ── fund (mutual fund) channel — read-only ───────────────────────────────

    /// Get hot-selling funds.
    #[tool(
        title = "Fund Hot List",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<Vec<output::fund::FundHotItem>>(),
        description = "List hot-selling funds in the fund channel. Each row carries the fund counter_id (e.g. UT/FD/HK0000384492) used by every other fund_* tool. No parameters. Returns a top-level array of {counter_id, name, currency, asset_class_name, risk_level_name, earning_rate, time_interval, purchase_amount, recommendation_text, fund_performances: [{date, last_done}], …}."
    )]
    async fn fund_hot(&self, ctx: RequestContext<RoleServer>) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_hot", String::new(), || fund::fund_hot(&mctx)).await
    }

    /// Get the fund list.
    #[tool(
        title = "Fund List",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<Vec<output::fund::FundListItem>>(),
        description = "Browse/screen mutual funds (unit trusts, counter_id UT/FD/…), not ETFs: for an ETF use quote, static_info and calc_indexes. Filter with asset_class, currency and risk_level (keys or names from fund_filters, e.g. asset_class [\"Equity\"]); time_interval picks the earning-rate windows to fill in. Each row carries the fund counter_id used by other fund_* tools. Returns a top-level array of {counter_id, name, code, isin, currency, asset_class_name, risk_level_name, earning_rate, time_interval, unit_value, holding, purchase_amount, …}."
    )]
    async fn fund_list(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::FundListParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_list", format!("{p:?}"), || fund::fund_list(&mctx, p)).await
    }

    /// Get fund list filter options.
    #[tool(
        title = "Fund Filters",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fund::FundFiltersResponse>(),
        description = "Get the fund filter options. No parameters. Returns {asset_class, company, currency, industry_category_name, risk_level}, each a list of options {key, value}; pass a key or value of asset_class, currency or risk_level to fund_list. company and industry_category_name are for display: fund_list cannot filter on them."
    )]
    async fn fund_filters(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_filters", String::new(), || fund::fund_filters(&mctx)).await
    }

    /// Get fund detail.
    #[tool(
        title = "Fund Detail",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fund::FundDetailResponse>(),
        description = "Get a single fund's profile and key figures. counter_id (e.g. UT/FD/HK0000384492) comes from fund_hot / fund_list. Returns a flat object: name, code, isin, currency, manager, asset_class_name, risk_level/risk_level_name, purchasable, redeemable, purchase_amount, manage_rate, purchase_rate, year_to_date_yield, profile, asset_allocation: {asset_type, report_date, lists: [{name, code, counter_id, position_ratio}]}, …"
    )]
    async fn fund_detail(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::CounterIdParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_detail", format!("{p:?}"), || {
            fund::fund_detail(&mctx, p)
        })
        .await
    }

    /// Get fund analysis (level 1).
    #[tool(
        title = "Fund Analysis",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fund::FundAnalysisResponse>(),
        description = "Get a fund's top-level analysis (risk/return summary). counter_id from fund_hot / fund_list; optional period selector. Returns {visible, actual_period, updated_at, return_ability, risk_ability, cost_level, value_for_money}, each dimension {visible, score_pct, level}."
    )]
    async fn fund_analysis(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::CounterIdPeriodParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_analysis", format!("{p:?}"), || {
            fund::fund_analysis(&mctx, p)
        })
        .await
    }

    /// Get fund analysis detail (level 2).
    #[tool(
        title = "Fund Analysis Detail",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fund::FundAnalysisResponse>(),
        description = "Get a fund's detailed analysis (deeper metrics behind fund_analysis). counter_id from fund_hot / fund_list; optional period selector. Returns the fund_analysis shape plus available_periods, and each dimension also carries items: [ … ] (per-metric breakdown)."
    )]
    async fn fund_analysis_detail(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::CounterIdPeriodParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_analysis_detail", format!("{p:?}"), || {
            fund::fund_analysis_detail(&mctx, p)
        })
        .await
    }

    /// Get fund trend chart.
    #[tool(
        title = "Fund Trend",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fund::FundTrendResponse>(),
        description = "Get a fund's trend chart series. counter_id from fund_hot / fund_list; optional period selector. Returns {actual_period, available_periods, fund_performances: [ … ], category_average_performances: [ … ], contrast_performances: {benchmark_name, performances: [ … ]} or null}."
    )]
    async fn fund_trend(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::CounterIdPeriodParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_trend", format!("{p:?}"), || {
            fund::fund_trend(&mctx, p)
        })
        .await
    }

    /// Get fund annual returns.
    #[tool(
        title = "Fund Annual Returns",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<Vec<output::fund::FundAnnualReturn>>(),
        description = "Get a fund's return for each calendar year. Use fund_quarterly_returns for per-quarter returns, fund_performance for trailing windows (1 month, 1 year, year to date) with peer ranks, and fund_nav_history for the daily net value. counter_id comes from fund_hot or fund_list. Returns a top-level array of {year, change_percent}, where change_percent is a decimal string; page and page_size page through the years."
    )]
    async fn fund_annual_returns(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::CounterIdPageParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_annual_returns", format!("{p:?}"), || {
            fund::fund_annual_returns(&mctx, p)
        })
        .await
    }

    /// Get fund quarterly returns.
    #[tool(
        title = "Fund Quarterly Returns",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<Vec<output::fund::FundQuarterlyReturn>>(),
        description = "Get a fund's return for each calendar quarter. Use fund_annual_returns for per-year returns, fund_performance for trailing windows (1 month, 1 year, year to date) with peer ranks, and fund_nav_history for the daily net value. counter_id comes from fund_hot or fund_list. Returns a top-level array of {year, quarter (1 to 4), change_percent}, where change_percent is a decimal string; page and page_size page through the quarters."
    )]
    async fn fund_quarterly_returns(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::CounterIdPageParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_quarterly_returns", format!("{p:?}"), || {
            fund::fund_quarterly_returns(&mctx, p)
        })
        .await
    }

    /// Get fund daily performance.
    #[tool(
        title = "Fund Performance",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<Vec<output::fund::FundPerformanceRow>>(),
        description = "Get a fund's daily performance figures. counter_id from fund_hot / fund_list. Returns a top-level array of {counter_id, fund_name, performance_return_<period>, performance_rank_<period>, performance_total_<period> (period: one_day … ten_years, ytd), annualized_return_<one…ten>, seven_days_annualized, update_time, …}."
    )]
    async fn fund_performance(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::CounterIdParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_performance", format!("{p:?}"), || {
            fund::fund_performance(&mctx, p)
        })
        .await
    }

    /// Get fund performance comparison.
    #[tool(
        title = "Fund Performance Comparison",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fund::FundPerformanceComparisonResponse>(),
        description = "Compare a fund's performance against its benchmark/peers. counter_id from fund_hot / fund_list; optional period selector. Returns {fund_performances: [ … ], contrast_performances: [{name, performances: [ … ]}]}."
    )]
    async fn fund_performance_comparison(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::CounterIdPeriodParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_performance_comparison", format!("{p:?}"), || {
            fund::fund_performance_comparison(&mctx, p)
        })
        .await
    }

    /// Get fund latest net value.
    #[tool(
        title = "Fund NAV",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<Vec<output::fund::FundNavRow>>(),
        description = "Get a fund's latest net asset value (NAV). counter_id from fund_hot / fund_list. Returns a top-level array of {counter_id, counter_name, isin, currency, value, change, change_percent, date_format, last_update_time, …}."
    )]
    async fn fund_nav(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::CounterIdParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_nav", format!("{p:?}"), || fund::fund_nav(&mctx, p)).await
    }

    /// Get fund historical net value (paged).
    #[tool(
        title = "Fund NAV History",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<Vec<output::fund::FundNavRow>>(),
        description = "Get a fund's historical NAV series, paged. counter_id from fund_hot / fund_list; optional page / page_size. Returns a top-level array of {value, change, change_percent, date_format, last_update_time, …} (same row shape as fund_nav)."
    )]
    async fn fund_nav_history(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::CounterIdPageParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_nav_history", format!("{p:?}"), || {
            fund::fund_nav_history(&mctx, p)
        })
        .await
    }

    /// Get fund historical net value by relative range.
    #[tool(
        title = "Fund NAV Range",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<Vec<output::fund::FundNavRow>>(),
        description = "Get a fund's historical NAV over a relative window. counter_id from fund_hot / fund_list; set month_before or year_before. Returns a top-level array of {value, change, change_percent, date_format, last_update_time, …} (same row shape as fund_nav)."
    )]
    async fn fund_nav_range(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::CounterIdNavRangeParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_nav_range", format!("{p:?}"), || {
            fund::fund_nav_range(&mctx, p)
        })
        .await
    }

    /// Get a fund's top-10 holdings.
    #[tool(
        title = "Fund Holdings",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fund::FundHoldingsResponse>(),
        description = "Get a mutual fund's top-10 holdings (not ETFs). counter_id from fund_hot / fund_list; optional scene selector. Returns {report_date, weighting, holdings: [{name, holding_type, weighting, shares, market_value, share_change, share_change_percent, industry_name, country_name, …}]}."
    )]
    async fn fund_holdings(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::FundHoldingsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_holdings", format!("{p:?}"), || {
            fund::fund_holdings(&mctx, p)
        })
        .await
    }

    /// Get the stocks held by a fund (reverse lookup).
    #[tool(
        title = "Fund Stock Holdings",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<Vec<output::fund::FundStockHolding>>(),
        description = "Reverse-lookup the individual stocks a mutual fund holds (not ETFs). counter_id from fund_hot / fund_list; optional limit. Returns a top-level array of {counter_id, code, name, currency, position_ratio, report_date}."
    )]
    async fn fund_stock_holdings(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::FundStockHoldingsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_stock_holdings", format!("{p:?}"), || {
            fund::fund_stock_holdings(&mctx, p)
        })
        .await
    }

    /// Get the user's fund positions overview.
    #[tool(
        title = "Fund Position Overview",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::account::FundPositionOverviewResponse>(),
        description = "Get the signed-in user's fund positions overview (all held funds). Requires an authenticated token. No parameters. Returns {account_channel, recent_trading_day, pending_buy_orders, sold_pending_credit_orders, list: [{counter_id, name, currency, holding_units, amount, holding_profit, recent_profit, …}]}."
    )]
    async fn fund_position_overview(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_position_overview", String::new(), || {
            fund::fund_position_overview(&mctx)
        })
        .await
    }

    /// Get a single held-fund position detail.
    #[tool(
        title = "Fund Position",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::account::FundPositionResponse>(),
        description = "Get one held fund's position detail. Requires auth. counter_id from fund_position_overview / fund_hot / fund_list; optional start_date / end_date (YYYY-MM-DD). Returns {detail_values: {currency, holding_units, holding_value, holding_cost, holding_profit, holding_profit_rate, recent_profit, recent_unit_value, pending_buy_value, pending_sell_value, …}, sum_profit: [{date, value}], ut_value: [{date, unit_value, total_value, day_increase_rate}]}."
    )]
    async fn fund_position(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::FundPositionParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_position", format!("{p:?}"), || {
            fund::fund_position(&mctx, p)
        })
        .await
    }

    /// Get a held-fund's performance figures.
    #[tool(
        title = "Fund Position Performance",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<Vec<output::account::FundPositionPerformanceRow>>(),
        description = "Get a held fund's performance figures. Requires auth. counter_id from fund_position_overview / fund_hot / fund_list. Returns a top-level array of {counter_id, fund_name, performance_return_<period> (one_day … ten_years, ytd), annualized_return_<one…ten>, update_time}."
    )]
    async fn fund_position_performance(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::CounterIdParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_position_performance", format!("{p:?}"), || {
            fund::fund_position_performance(&mctx, p)
        })
        .await
    }

    /// Get a held-fund's cumulative-profit series.
    #[tool(
        title = "Fund Position Profits",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::account::FundPositionProfitsResponse>(),
        description = "Get a held fund's cumulative-profit detail (paged). Requires auth. counter_id from fund_position_overview; optional start_date / end_date (YYYY-MM-DD), page / page_size. Returns {currency, sum_profit, last_update_time, history_value: [{date, value}]}."
    )]
    async fn fund_position_profits(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::FundPositionProfitsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_position_profits", format!("{p:?}"), || {
            fund::fund_position_profits(&mctx, p)
        })
        .await
    }

    /// Get a held-fund's net-value history.
    #[tool(
        title = "Fund Position NAV",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<Vec<output::account::FundPositionNavRow>>(),
        description = "Get a held fund's NAV history over a relative window. Requires auth. counter_id from fund_position_overview; set month_before or year_before. Returns a top-level array of {counter_id, counter_name, value, change, change_percent, last_update_time}."
    )]
    async fn fund_position_nav(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::CounterIdNavRangeParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_position_nav", format!("{p:?}"), || {
            fund::fund_position_nav(&mctx, p)
        })
        .await
    }

    /// Get a held-fund's dividend records.
    #[tool(
        title = "Fund Position Dividends",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::account::FundPositionDividendsResponse>(),
        description = "Get a held fund's dividend records (paged). Requires auth. counter_id from fund_position_overview; optional currency, start_time / end_time (unix seconds), page / page_size. Returns {currency, total_div_cash, lastest_date, div_cash_infos: [{counter_id, name, amount, currency, date, div_method}]}."
    )]
    async fn fund_position_dividends(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::FundPositionDividendsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_position_dividends", format!("{p:?}"), || {
            fund::fund_position_dividends(&mctx, p)
        })
        .await
    }

    /// Get the user's fund orders (trade/execution records).
    #[tool(
        title = "Fund Orders",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<Vec<output::account::FundOrderRow>>(),
        description = "List the user's fund orders / execution records. Requires auth. Optional counter_ids, actions, states, currency, start_time / end_time (unix seconds), page / page_size. Returns a top-level array of {id, counter_id, fund_name, action, state, state_desc, amount, units, net_worth, currency, created_at, is_auto, product_type}."
    )]
    async fn fund_orders(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::FundOrdersParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_orders", format!("{p:?}"), || {
            fund::fund_orders(&mctx, p)
        })
        .await
    }

    /// Get a fund order detail.
    #[tool(
        title = "Fund Order Detail",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::account::FundOrderResponse>(),
        description = "Get one fund order's detail by order_id (from fund_orders). Requires auth. Returns {order: {id, counter_id, fund_name, action, state, state_desc, amount, units, net_worth, fee, currency, created_at, …}, stages: [{stage, desc, progress, …}], keywords: [{title, content, …}]}."
    )]
    async fn fund_order(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::FundOrderParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_order", format!("{p:?}"), || {
            fund::fund_order(&mctx, p)
        })
        .await
    }

    /// Get the user's fund transactions (cash-flow records).
    #[tool(
        title = "Fund Transactions",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<Vec<output::account::FundTransactionRow>>(),
        description = "List the user's fund cash-flow records. Requires auth. Optional business_type, category, currencies, start_time / end_time (unix seconds), page / page_size. Returns a top-level array of {type_name, tx_type, category, description, amount, currency, stock_quantity, quantity_description, ref_no, created_at, done_at, …}."
    )]
    async fn fund_transactions(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::FundTransactionsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_transactions", format!("{p:?}"), || {
            fund::fund_transactions(&mctx, p)
        })
        .await
    }

    /// Validate a fund order (pre-trade check; places nothing).
    #[tool(
        title = "Validate Fund Order",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::account::FundValidateOrderResponse>(),
        description = "Pre-trade validation for a fund buy/sell order. Places NO order — it only checks the request against the fund channel and returns the validation result (fees, limits, estimated units/amount). Requires auth. counter_id from fund_hot / fund_list; action is buy or sell; currency e.g. HKD/USD; give either amount (cash) or units (shares)."
    )]
    async fn fund_validate_order(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::FundValidateOrderParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("fund_validate_order", format!("{p:?}"), || {
            fund::fund_validate_order(&mctx, p)
        })
        .await
    }

    /// Submit a fund buy/sell order.
    #[tool(
        title = "Submit Fund Order",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::account::FundSubmitOrderResponse>(),
        description = "Submit a fund buy/sell order. DRY RUN unless execute is the confirmation_code from its own dry run: call once without execute, show the preview to the user, then re-call quoting the code only after they explicitly confirm. Requires auth. counter_id from fund_hot / fund_list; action is buy or sell; currency e.g. HKD/USD; give either amount (cash to invest) or units (shares to sell); is_sell_all=true redeems the whole position. Use fund_validate_order first for a safe pre-trade check. When the client can ask the user directly, it shows them a confirmation form instead and execute is ignored."
    )]
    async fn fund_submit_order(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::FundSubmitOrderParam>,
        InputResponses(input_responses): InputResponses,
        RequestState(request_state): RequestState,
    ) -> Result<CallToolResponse, McpError> {
        let mctx = extract_context(&ctx)?;
        let confirm = Confirmer::new(&ctx, input_responses, request_state);
        let result = measured_tool_call("fund_submit_order", format!("{p:?}"), || {
            fund::fund_submit_order(&mctx, &confirm, p)
        })
        .await?;
        Ok(confirm.respond(result))
    }

    /// Cancel a fund order.
    #[tool(
        title = "Cancel Fund Order",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::account::FundCancelOrderResponse>(),
        description = "Cancel a fund order by order_id. DRY RUN unless execute is the confirmation_code from its own dry run: call once without execute, show the returned preview (which echoes the order being cancelled) to the user, then re-call quoting the code only after they explicitly confirm that exact order. Requires auth. order_id from fund_orders. When the client can ask the user directly, it shows them a confirmation form instead and execute is ignored."
    )]
    async fn fund_cancel_order(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fund::FundCancelOrderParam>,
        InputResponses(input_responses): InputResponses,
        RequestState(request_state): RequestState,
    ) -> Result<CallToolResponse, McpError> {
        let mctx = extract_context(&ctx)?;
        let confirm = Confirmer::new(&ctx, input_responses, request_state);
        let result = measured_tool_call("fund_cancel_order", format!("{p:?}"), || {
            fund::fund_cancel_order(&mctx, &confirm, p)
        })
        .await?;
        Ok(confirm.respond(result))
    }

    /// Get exchange rates.
    #[tool(
        title = "Exchange Rate",
        output_schema = schema_for::<output::market_data::ExchangeRateResponse>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Get the broker's account-conversion exchange rates (used to value assets in the account currency). Returns {exchanges[]{base_currency, other_currency, average_rate}}: average_rate is the value of 1 other_currency in base_currency (base USD, other HKD, 0.12743). A paper-trading account gets the simulator's fixed rates (e.g. USD/HKD 7.0001), flagged paper_trading: true with a note: never quote them as market rates. US accounts get a US-specific variant: one row per pair (the reference rate, else am) with spec_key naming the rate type. For market reference rates or history, use fx_rate."
    )]
    async fn exchange_rate(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("exchange_rate", String::new(), || {
            portfolio::exchange_rate(&mctx)
        })
        .await
    }

    /// Get public ECB reference exchange rates.
    #[tool(
        title = "FX Reference Rate",
        output_schema = schema_for::<output::market_data::FxRateResponse>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Public ECB foreign-exchange reference rates (via Frankfurter): one rate per business day, not live or tradable, no bid/ask. Latest by default, or a historical date / daily series. Returns {base, date, rates{CODE: rate}, source}; a series keys rates by yyyy-mm-dd. rate is CODE per 1 base (base USD, HKD 7.8472), the opposite direction to exchange_rate; for a cross rate, set base instead of dividing. Cite date with the rate: it is the publication day, possibly before today."
    )]
    async fn fx_rate(
        &self,
        Parameters(p): Parameters<fx::FxRateParam>,
    ) -> Result<CallToolResult, McpError> {
        measured_tool_call("fx_rate", format!("{p:?}"), || fx::fx_rate(p)).await
    }

    /// Get profit analysis summary.
    #[tool(
        title = "Profit Analysis",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::account::ProfitAnalysisResponse>(),
        description = "Get the account's profit and loss: sum_profit and returns in currency, plus sublist.items[] with each security's P&L and fees in that security's own currency. Items are in mixed currencies and may lag a day (items_updated_date next to updated_date, with a note when they differ), so never sum them to reconcile sum_profit; quote both dates. Use this, not order_detail per order, for fee or P&L summaries. start_date/end_date (yyyy-mm-dd) are optional but must be given together; passing only one returns empty results."
    )]
    async fn profit_analysis(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<portfolio::ProfitAnalysisParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("profit_analysis", format!("{p:?}"), || {
            portfolio::profit_analysis(&mctx, p)
        })
        .await
    }

    /// Get profit analysis detail for a symbol.
    #[tool(
        title = "Profit Analysis Detail",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::account::ProfitAnalysisDetailResponse>(),
        description = "Get one security's profit and loss: profit, underlying and derivative breakdowns with credited/debited amounts, cumulative fees and fee_details (buy and sell fees) in the security's currency. Use it for one symbol's fees and P&L instead of summing order_detail over its orders; profit_analysis lists every security. start_date/end_date (yyyy-mm-dd) are optional but must be given together; passing only one returns empty results."
    )]
    async fn profit_analysis_detail(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<portfolio::ProfitAnalysisDetailParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("profit_analysis_detail", format!("{p:?}"), || {
            portfolio::profit_analysis_detail(&mctx, p)
        })
        .await
    }

    /// Get realized profit-and-loss for a US account (stock/option/crypto breakdown).
    #[tool(
        title = "Profit Analysis (Realized, US)",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::us_market::PortfolioRealizedPlResponse>(),
        description = "Get realized P&L for a US account, broken down by category (stock/option/crypto) and period. Returns {realized_pl_list: [{category, currency, metrics: [{period, amount, rate, rate_unit}]}]}; rate is a decimal fraction. US accounts only; errors with DcRegionRestricted for AP accounts."
    )]
    async fn profit_analysis_realized(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<portfolio::ProfitAnalysisRealizedParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("profit_analysis_realized", format!("{p:?}"), || {
            portfolio::profit_analysis_realized(&mctx, p)
        })
        .await
    }

    /// Get price alert list.
    #[tool(
        title = "List Price Alerts",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::social::AlertListResponse>(),
        description = "List every price alert on the account, grouped by security. Use it to find the alert_id that alert_delete, alert_enable and alert_disable take: indicators[].id. Returns {lists[]{symbol, name, market, price, chg, indicators[]{id, indicator_id, text, value_map, frequency, enabled, state}}}; text is the condition as a readable label (not always English), value_map holds the threshold (price, or chg for percent alerts). Read-only."
    )]
    async fn alert_list(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("alert_list", String::new(), || alert::alert_list(&mctx)).await
    }

    /// Add a price alert.
    #[tool(
        title = "Add Price Alert",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::social::AlertAddResult>(),
        description = "Create a price alert on one security. price_rise/price_fall compare the last price with price; percent_rise/percent_fall compare the day's change in %. To pause or resume one use alert_disable/alert_enable. Returns the alert with status \"added\" (alert_id when the service gives one, else see alert_list). DRY RUN unless execute is this exact request's confirmation_code: show the preview, call again with it only after the user explicitly confirms, never on your own or in the turn they first ask. A client that can ask shows a form and ignores execute."
    )]
    async fn alert_add(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<alert::AlertAddParam>,
        InputResponses(input_responses): InputResponses,
        RequestState(request_state): RequestState,
    ) -> Result<CallToolResponse, McpError> {
        let mctx = extract_context(&ctx)?;
        let confirm = Confirmer::new(&ctx, input_responses, request_state);
        let result = measured_tool_call("alert_add", format!("{p:?}"), || {
            alert::alert_add(&mctx, &confirm, p)
        })
        .await?;
        Ok(confirm.respond(result))
    }

    /// Delete a price alert.
    #[tool(
        title = "Delete Price Alert",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::social::AlertDeleteResult>(),
        description = "Delete one price alert by alert_id (numeric indicators[].id from alert_list). To pause it instead, use alert_disable. Once executed it returns {dry_run: false, alert_id, status: \"deleted\"}; errors if alert_id is invalid. DRY RUN unless execute carries the confirmation_code this exact request's dry run returned: call without execute, show the preview, and call again with execute only after the user explicitly confirms, never on your own initiative or in the turn they first ask. Clients that can ask the user show a confirmation form instead and ignore execute."
    )]
    async fn alert_delete(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<alert::AlertIdParam>,
        InputResponses(input_responses): InputResponses,
        RequestState(request_state): RequestState,
    ) -> Result<CallToolResponse, McpError> {
        let mctx = extract_context(&ctx)?;
        let confirm = Confirmer::new(&ctx, input_responses, request_state);
        let result = measured_tool_call("alert_delete", format!("{p:?}"), || {
            alert::alert_delete(&mctx, &confirm, p)
        })
        .await?;
        Ok(confirm.respond(result))
    }

    /// Enable a price alert.
    #[tool(
        title = "Enable Price Alert",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::social::AlertToggleResponse>(),
        description = "Turn a paused price alert back on by alert_id (indicators[].id from alert_list), keeping its condition and threshold; alert_add creates a new one. Returns {dry_run: false, alert_id, enabled: true}. DRY RUN unless execute carries the confirmation_code this exact request's dry run returned: call without execute, show the preview, and call again with execute only after the user explicitly confirms, never on your own initiative or in the turn they first ask. Clients that can ask the user show a confirmation form instead and ignore execute."
    )]
    async fn alert_enable(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<alert::AlertIdParam>,
        InputResponses(input_responses): InputResponses,
        RequestState(request_state): RequestState,
    ) -> Result<CallToolResponse, McpError> {
        let mctx = extract_context(&ctx)?;
        let confirm = Confirmer::new(&ctx, input_responses, request_state);
        let result = measured_tool_call("alert_enable", format!("{p:?}"), || {
            alert::alert_enable(&mctx, &confirm, p)
        })
        .await?;
        Ok(confirm.respond(result))
    }

    /// Disable a price alert.
    #[tool(
        title = "Disable Price Alert",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::social::AlertToggleResponse>(),
        description = "Pause a price alert by alert_id (indicators[].id from alert_list) without deleting it; alert_enable resumes it. Returns {dry_run: false, alert_id, enabled: false}. DRY RUN unless execute carries the confirmation_code this exact request's dry run returned: call without execute, show the preview, and call again with execute only after the user explicitly confirms, never on your own initiative or in the turn they first ask. Clients that can ask the user show a confirmation form instead and ignore execute."
    )]
    async fn alert_disable(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<alert::AlertIdParam>,
        InputResponses(input_responses): InputResponses,
        RequestState(request_state): RequestState,
    ) -> Result<CallToolResponse, McpError> {
        let mctx = extract_context(&ctx)?;
        let confirm = Confirmer::new(&ctx, input_responses, request_state);
        let result = measured_tool_call("alert_disable", format!("{p:?}"), || {
            alert::alert_disable(&mctx, &confirm, p)
        })
        .await?;
        Ok(confirm.respond(result))
    }

    /// Query strategy signals.
    #[tool(
        title = "Signals",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::signal::SignalsResponse>(),
        description = "Query strategy signals — a strategy's take on a security, triggered by a catalyst. Filter by symbol, strategy, catalyst and time range; page with limit/offset. Returns each signal's title, summary, outlook and conservative/benchmark/optimistic target prices, plus the total for paging. The full strategy analysis is omitted here — fetch it with signal_detail."
    )]
    async fn signals(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<signal::SignalsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("signals", format!("{p:?}"), || signal::signals(&mctx, p)).await
    }

    /// Get one signal by ID.
    #[tool(
        title = "Signal Detail",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::signal::SignalItem>(),
        description = "Get one strategy signal in full by signal_id from signals. Use it after signals, which omits the analysis; for the catalyst events behind a signal use security_facts. Returns the signal's fields (symbol, title, summary, strategy, key catalyst, outlook, conservative/benchmark/optimistic target prices, status, timestamps) plus analysis: confidence, core conclusion, evidence sources, takeaways, related fact ids, strategy fit score and notes. One signal is several KB."
    )]
    async fn signal_detail(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<signal::SignalIdParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("signal_detail", format!("{p:?}"), || {
            signal::signal_detail(&mctx, p)
        })
        .await
    }

    /// Get the fact (catalyst) events for a symbol.
    #[tool(
        title = "Security Facts",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fact::SecurityFactsResponse>(),
        description = "List a security's fact (catalyst) events — anomaly detections, factor readings, data sources and natural-language summaries — filtered by time range and count. Facts are what strategies react to. Returns {facts: [{fact_id, fact_type, direction, occur_time, symbols_info: [{symbol, security_name}], factors: [{name, factor_groups, long_short_direction, trigger_condition, anomaly_detection}], data_source: [{source_name, type, url, icon}], nl_info: {title, sub_title, summary, invest_anal, eli_explain}}]}."
    )]
    async fn security_facts(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<signal::SecurityFactsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("security_facts", format!("{p:?}"), || {
            signal::security_facts(&mctx, p)
        })
        .await
    }

    /// Get news for a symbol.
    #[tool(
        title = "News",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<Vec<output::social::NewsListItem>>(),
        description = "List the latest news articles about one security, newest first. Use news_search to find articles by keyword instead of by symbol, and news_detail to read one article's full body. Returns a top-level array of {id, title, description (summary), url, published_at (RFC3339), comments_count, likes_count, shares_count}, plus content_via (0 = original or licensed, non-zero = third-party repost), source, source_url and source_logo when upstream provides them. count defaults to 20; upstream supplies about 50 articles at most, with no paging."
    )]
    async fn news(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<content::NewsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("news", format!("{p:?}"), || content::news(&mctx, p)).await
    }

    /// Get one news article's full detail.
    #[tool(
        title = "News Detail",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::social::NewsDetailResponse>(),
        description = "Read one news article in full by the id that news or news_search returned. Use it when a list summary is not enough. Returns {id, title, description, body (Markdown), url, author{member_id, name}, images[], tickers[], published_at, comments_count, likes_count, shares_count}, plus content_via (0 = original or licensed, non-zero = third-party repost), source, source_url and source_logo when upstream provides them. An article that was removed or merged after it was listed fails with a not-found error: do not retry that id; take another from a fresh news or news_search call."
    )]
    async fn news_detail(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<content::NewsIdParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("news_detail", format!("{p:?}"), || {
            content::news_detail(&mctx, p)
        })
        .await
    }

    /// Get discussion topics for a symbol.
    #[tool(
        title = "Topic List",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<Vec<output::social::TopicListItem>>(),
        description = "Get discussion topics for a symbol. Returns a top-level array of {id, title, description, url, published_at, comments_count, likes_count, shares_count}."
    )]
    async fn topic(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<content::SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("topic", format!("{p:?}"), || content::topic(&mctx, p)).await
    }

    /// Get topic detail.
    #[tool(
        title = "Topic Detail",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::social::TopicDetailResponse>(),
        description = "Get discussion topic detail by topic_id. Returns {id, title, description, body, author{member_id, name, avatar}, tickers[], hashtags, images[], likes_count, comments_count, shares_count, views_count, created_at, updated_at, detail_url, topic_type}."
    )]
    async fn topic_detail(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<content::TopicIdParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("topic_detail", format!("{p:?}"), || {
            content::topic_detail(&mctx, p)
        })
        .await
    }

    /// Get topic replies.
    #[tool(
        title = "Topic Replies",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<Vec<output::social::TopicReplyItem>>(),
        description = "Get replies to a discussion topic, paginated (page default 1, page_size default 20, range 1-50). Returns a top-level array of {id, topic_id, body, reply_to_id, author: {member_id, name}, images, likes_count, comments_count, created_at}."
    )]
    async fn topic_replies(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<content::TopicRepliesParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("topic_replies", format!("{p:?}"), || {
            content::topic_replies(&mctx, p)
        })
        .await
    }

    /// Create a discussion topic.
    #[tool(
        title = "Create Topic",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::social::TopicCreateResponse>(),
        description = "Publish a new community discussion topic under the user's name, visible to other users. topic_type post (default) takes a plain-text body and an optional title; article requires a non-empty title and takes a Markdown body. symbols tags up to 10 related securities. To answer an existing topic use topic_create_reply. Returns {id} of the new topic, for topic_detail. Publishes at once, with no dry run."
    )]
    async fn topic_create(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<content::TopicCreateParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("topic_create", format!("{p:?}"), || {
            content::topic_create(&mctx, p)
        })
        .await
    }

    /// Reply to a discussion topic.
    #[tool(
        title = "Create Topic Reply",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::social::TopicCreateReplyResponse>(),
        description = "Post a reply to a community topic by topic_id, visible to other users. body is plain text. reply_to_id nests it under another reply (ids from topic_replies); omit it for a top-level reply. To start a new topic use topic_create. Returns the created reply {id, topic_id, body, reply_to_id, author, likes_count, comments_count, created_at}. Posts at once, with no dry run."
    )]
    async fn topic_create_reply(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<content::TopicCreateReplyParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("topic_create_reply", format!("{p:?}"), || {
            content::topic_create_reply(&mctx, p)
        })
        .await
    }

    /// List account statements.
    #[tool(
        title = "Statement List",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::account::StatementListResponse>(),
        description = "List available account statements (daily/monthly). Returns {list[]{dt (statement date: yyyy-mm-dd for daily, yyyy-mm for monthly), file_key}}. Pass file_key to statement_export to download."
    )]
    async fn statement_list(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<statement::StatementListParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("statement_list", format!("{p:?}"), || {
            statement::statement_list(&mctx, p)
        })
        .await
    }

    /// Get the pre-signed download URL for a statement file.
    #[tool(
        title = "Export Statement",
        annotations(read_only_hint = true, destructive_hint = false, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for::<output::StatementUrlResponse>(),
        description = "Get a short-lived pre-signed download URL for one account statement file. file_key comes from statement_list, which lists the daily or monthly statements; call it first. Returns {url}; fetch it promptly to get the statement JSON."
    )]
    async fn statement_export(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<statement::StatementExportParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("statement_export", format!("{p:?}"), || {
            statement::statement_export(&mctx, p)
        })
        .await
    }

    /// Get short position (outstanding short) data for HK or US stocks.
    #[tool(
        title = "Short Positions",
        output_schema = schema_for::<output::market_data::ShortPositionsResponse>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Get the short interest history (outstanding open short positions) of one HK or US stock. Use short_trades instead for daily short-sale volume. .HK symbols read HKEX daily data, .US symbols FINRA (twice a month); other markets are refused. Returns data[]{timestamp (record date, exchange local time), short_shares, rate (decimal ratio, 0.009 = 0.9%), close}; US rows add avg_daily_vol and days_to_cover, HK rows add balance (short value in HKD). Returns the latest count records (default 20, at most 100), with no paging to older data."
    )]
    async fn short_positions(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ShortPositionsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("short_positions", format!("{p:?}"), || {
            quote::short_positions(&mctx, p)
        })
        .await
    }

    /// Get real-time option call/put volume stats.
    #[tool(
        title = "Option Volume",
        output_schema = schema_for::<output::market_data::OptionVolumeResponse>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Get today's total option contract volume for one US underlying, split into calls (c) and puts (p), as strings. Use it for a same-day put/call read; for a daily history with open interest and put/call ratios use option_volume_daily, and for single contracts option_quote. US stocks only, e.g. AAPL.US. Returns {c, p}."
    )]
    async fn option_volume(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<OptionVolumeParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("option_volume", format!("{p:?}"), || {
            quote::option_volume(&mctx, p)
        })
        .await
    }

    /// Get daily historical option volume stats.
    #[tool(
        title = "Option Volume (Daily)",
        output_schema = schema_for::<output::market_data::OptionVolumeDailyResponse>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Get daily historical option stats for a US stock. Returns {stats[]{symbol, timestamp, total_volume, total_call_volume, total_put_volume, put_call_volume_ratio, total_open_interest, total_call_open_interest, total_put_open_interest, put_call_open_interest_ratio}}. Timestamps are in the exchange's local time (HK/CN/SG +08:00, US America/New_York)."
    )]
    async fn option_volume_daily(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<OptionVolumeDailyParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("option_volume_daily", format!("{p:?}"), || {
            quote::option_volume_daily(&mctx, p)
        })
        .await
    }

    /// List DCA (recurring investment) plans.
    #[tool(
        title = "List DCA Plans",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::social::DcaListResponse>(),
        description = "List DCA recurring investment plans. Filter by status (Active/Suspended/Finished) or symbol. Returns plans[]{plan_id, symbol, stock_name, market, status, per_invest_amount, invest_frequency, invest_day_of_week, invest_day_of_month, next_trd_date, cum_amount, cum_profit, average_cost, issue_number, …}. Use plan_id with dca_update / dca_pause / dca_resume / dca_stop."
    )]
    async fn dca_list(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<dca::DcaListParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("dca_list", format!("{p:?}"), || dca::dca_list(&mctx, p)).await
    }

    /// Create a DCA (recurring investment) plan.
    #[tool(
        title = "Create DCA Plan",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::account::DcaWriteResponse>(),
        description = "Create a DCA plan that invests a fixed amount in one symbol on a schedule and buys on its own once created; check the symbol with dca_check first. day_of_week is for Weekly plans, day_of_month (1-28) for Monthly; allow_margin defaults to false. AP accounts only. Returns the new plan_id. DRY RUN unless execute is the confirmation_code from its own dry run: show the user the preview and re-send with the code only after they explicitly confirm this exact request, never on your own or in the turn they first ask. A client that can ask the user shows a form instead and ignores execute."
    )]
    async fn dca_create(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<dca::DcaCreateParam>,
        InputResponses(input_responses): InputResponses,
        RequestState(request_state): RequestState,
    ) -> Result<CallToolResponse, McpError> {
        let mctx = extract_context(&ctx)?;
        let confirm = Confirmer::new(&ctx, input_responses, request_state);
        let result = measured_tool_call("dca_create", format!("{p:?}"), || {
            dca::dca_create(&mctx, &confirm, p)
        })
        .await?;
        Ok(confirm.respond(result))
    }

    /// Update a DCA plan.
    #[tool(
        title = "Update DCA Plan",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::account::DcaWriteResponse>(),
        description = "Change a DCA plan by plan_id (from dca_list): amount, frequency, day_of_week (Weekly), day_of_month (1-28, Monthly) or margin use; omitted fields stay unchanged. To pause, resume or end it use dca_pause, dca_resume or dca_stop. AP accounts only. DRY RUN unless execute is the confirmation_code from its own dry run: show the user the preview and re-send with the code only after they explicitly confirm this exact request, never on your own or in the turn they first ask. A client that can ask the user shows a form instead and ignores execute."
    )]
    async fn dca_update(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<dca::DcaUpdateParam>,
        InputResponses(input_responses): InputResponses,
        RequestState(request_state): RequestState,
    ) -> Result<CallToolResponse, McpError> {
        let mctx = extract_context(&ctx)?;
        let confirm = Confirmer::new(&ctx, input_responses, request_state);
        let result = measured_tool_call("dca_update", format!("{p:?}"), || {
            dca::dca_update(&mctx, &confirm, p)
        })
        .await?;
        Ok(confirm.respond(result))
    }

    /// Pause a DCA plan.
    #[tool(
        title = "Pause DCA Plan",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::account::DcaStatusResult>(),
        description = "Pause a DCA plan by plan_id: it stops investing until dca_resume. To end it for good use dca_stop. AP accounts only. Once executed it returns {dry_run: false, plan_id, status: \"Suspended\"}. DRY RUN unless execute is the confirmation_code from its own dry run: show the user the preview and re-send with the code only after they explicitly confirm this exact request, never on your own or in the turn they first ask. A client that can ask the user shows a form instead and ignores execute."
    )]
    async fn dca_pause(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<dca::DcaPlanIdParam>,
        InputResponses(input_responses): InputResponses,
        RequestState(request_state): RequestState,
    ) -> Result<CallToolResponse, McpError> {
        let mctx = extract_context(&ctx)?;
        let confirm = Confirmer::new(&ctx, input_responses, request_state);
        let result = measured_tool_call("dca_pause", format!("{p:?}"), || {
            dca::dca_pause(&mctx, &confirm, p)
        })
        .await?;
        Ok(confirm.respond(result))
    }

    /// Resume a paused DCA plan.
    #[tool(
        title = "Resume DCA Plan",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::account::DcaStatusResult>(),
        description = "Resume a paused DCA plan by plan_id: it invests again on its configured schedule, on its own. AP accounts only. Once executed it returns {dry_run: false, plan_id, status: \"Active\"}. DRY RUN unless execute is the confirmation_code from its own dry run: show the user the preview and re-send with the code only after they explicitly confirm this exact request, never on your own or in the turn they first ask. A client that can ask the user shows a form instead and ignores execute."
    )]
    async fn dca_resume(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<dca::DcaPlanIdParam>,
        InputResponses(input_responses): InputResponses,
        RequestState(request_state): RequestState,
    ) -> Result<CallToolResponse, McpError> {
        let mctx = extract_context(&ctx)?;
        let confirm = Confirmer::new(&ctx, input_responses, request_state);
        let result = measured_tool_call("dca_resume", format!("{p:?}"), || {
            dca::dca_resume(&mctx, &confirm, p)
        })
        .await?;
        Ok(confirm.respond(result))
    }

    /// Stop a DCA plan permanently.
    #[tool(
        title = "Stop DCA Plan",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::account::DcaStatusResult>(),
        description = "Permanently stop a DCA plan by plan_id. This cannot be undone; to pause temporarily use dca_pause. AP accounts only. Once executed it returns {dry_run: false, plan_id, status: \"Finished\"}. DRY RUN unless execute is the confirmation_code from its own dry run: show the user the preview and re-send with the code only after they explicitly confirm this exact request, never on your own or in the turn they first ask. A client that can ask the user shows a form instead and ignores execute."
    )]
    async fn dca_stop(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<dca::DcaPlanIdParam>,
        InputResponses(input_responses): InputResponses,
        RequestState(request_state): RequestState,
    ) -> Result<CallToolResponse, McpError> {
        let mctx = extract_context(&ctx)?;
        let confirm = Confirmer::new(&ctx, input_responses, request_state);
        let result = measured_tool_call("dca_stop", format!("{p:?}"), || {
            dca::dca_stop(&mctx, &confirm, p)
        })
        .await?;
        Ok(confirm.respond(result))
    }

    /// Get DCA plan execution history.
    #[tool(
        title = "DCA Execution History",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::social::DcaHistoryResponse>(),
        description = "List the executions of one DCA plan by plan_id: time, symbol, order_id, status, executed quantity, price and amount, and any rejection reason. The plans themselves are in dca_list, totals in dca_stats. page counts from 1; limit defaults to 20. Returns {records[], has_more}. AP accounts only."
    )]
    async fn dca_history(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<dca::DcaHistoryParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("dca_history", format!("{p:?}"), || {
            dca::dca_history(&mctx, p)
        })
        .await
    }

    /// Get DCA statistics.
    #[tool(
        title = "DCA Statistics",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::social::DcaStatsResponse>(),
        description = "Get DCA investment statistics. Returns {total_amount, total_profit, active_count, suspended_count, finished_count, rest_days (days until the next scheduled investment), nearest_plans[] (plans with the nearest upcoming execution, same shape as dca_list plans[]), invested_markets[] (market codes, e.g. [\"US\"])}. Amounts and counts are strings."
    )]
    async fn dca_stats(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<dca::DcaStatsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("dca_stats", format!("{p:?}"), || dca::dca_stats(&mctx, p)).await
    }

    /// Check if symbols support DCA.
    #[tool(
        title = "Check DCA Support",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::social::DcaCheckResponse>(),
        description = "Check whether given symbols support DCA recurring investment. Returns {infos[]{symbol, support_regular_saving (bool), regular_saving_plan_type}}, one entry per queried symbol."
    )]
    async fn dca_check(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<dca::DcaCheckParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("dca_check", format!("{p:?}"), || dca::dca_check(&mctx, p)).await
    }

    /// Pre-trade grid setup info for a symbol (lot sizes, price steps, authorization).
    #[tool(
        title = "Grid Symbol Info",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::grid::GridSymbolInfoResponse>(),
        description = "Pre-trade grid setup info for a security (takes a symbol, not an order_id): security name, last price, board lot sizes (buy/sell), price-step (bid_size) table, and channel/authorization info (strategy grant flag, RTH support, supported settlement currencies). Use before grid_submit to learn the symbol's grid constraints. Returns {name, last_done, lot_size, buy_lot_size, sell_lot_size, bid_sizes: [{str_proceed, end_proceed, bid_size}], channel_info: {strategy_granted, support_rth, currency, settlement_currency: [ … ]}}."
    )]
    async fn grid_symbol_info(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<grid::GridSymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("grid_symbol_info", format!("{p:?}"), || {
            grid::grid_symbol_info(&mctx, p)
        })
        .await
    }

    /// List grid trading orders.
    #[tool(
        title = "List Grid Orders",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::grid::GridListResponse>(),
        description = "List grid trading orders. Filter by symbol or comma-joined status (e.g. \"Performing,Suspended\"); supports page/limit and sort_by/sort_order. Returns grid_order[] summaries + has_more."
    )]
    async fn grid_list(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<grid::GridListParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("grid_list", format!("{p:?}"), || grid::grid_list(&mctx, p)).await
    }

    /// Fetch grid orders by IDs.
    #[tool(
        title = "Get Grid Orders By IDs",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::grid::GridOrdersResponse>(),
        description = "Fetch specific grid orders by order ID as summaries: symbol, status, grid status, base and bound prices, quantities bought and sold, realized profit and settlement currency. Use it when the IDs are known; to browse or filter use grid_list, for one order's rule and child orders use grid_detail. Returns {grid_orders[]}."
    )]
    async fn grid_list_by_ids(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<grid::GridIdsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("grid_list_by_ids", format!("{p:?}"), || {
            grid::grid_list_by_ids(&mctx, p)
        })
        .await
    }

    /// Grid order detail.
    #[tool(
        title = "Grid Order Detail",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::grid::GridOrderDetailResponse>(),
        description = "Full detail for one grid order: rule parameters, status, embedded child orders (grid_sub_orders) and lifecycle history (grid_order_history). Supports history_id cursor + limit paging. Returns {order_id, symbol, stock_name, status, grid_status, suspend_reason, submitted_base_price, current_base_price, upper_limit_price, lower_limit_price, trigger_* rule fields, settlement_currency, expire_time, …, grid_sub_orders: [{id, price, quantity, executed_qty, action, status, submitted_at, …}], sub_has_more, grid_order_history: [{history_id, status, reason, created_at, …}], history_has_more}."
    )]
    async fn grid_detail(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<grid::GridDetailParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("grid_detail", format!("{p:?}"), || {
            grid::grid_detail(&mctx, p)
        })
        .await
    }

    /// Grid order trigger history.
    #[tool(
        title = "Grid Trigger History",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::grid::GridTriggerHistoryResponse>(),
        description = "Trigger history for one grid order: each triggered child order with price, quantity, executed price/qty, and trigger time. Supports page/limit. Returns {trigger_orders: [{id, symbol, status, action, price, quantity, executed_price, executed_qty, trigger_price, trigger_at, …}], has_more}."
    )]
    async fn grid_trigger_history(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<grid::GridTriggerHistoryParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("grid_trigger_history", format!("{p:?}"), || {
            grid::grid_trigger_history(&mctx, p)
        })
        .await
    }

    /// Submit a grid trading order.
    #[tool(
        title = "Submit Grid Order",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::grid::GridSubmitResponse>(),
        description = "Start a grid strategy on one symbol; once live it trades on its own. Check its constraints with grid_symbol_info first. Needs settlement_currency and the whole rule (prices, trigger_price_type with matching spread or percent steps, quantities, order types, boundary events) as decimal strings. DRY RUN unless execute is the confirmation_code from its own dry run: show the user the preview and re-send with the code only after they explicitly confirm this exact request, never on your own or in the turn they first ask. A client that can ask the user shows a form instead and ignores execute."
    )]
    async fn grid_submit(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<grid::GridSubmitParam>,
        InputResponses(input_responses): InputResponses,
        RequestState(request_state): RequestState,
    ) -> Result<CallToolResponse, McpError> {
        let mctx = extract_context(&ctx)?;
        let confirm = Confirmer::new(&ctx, input_responses, request_state);
        let result = measured_tool_call("grid_submit", format!("{p:?}"), || {
            grid::grid_submit(&mctx, &confirm, p)
        })
        .await?;
        Ok(confirm.respond(result))
    }

    /// Replace (modify) a grid trading order.
    #[tool(
        title = "Replace Grid Order",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::grid::GridActionResult>(),
        description = "Replace a grid order's rule by order_id with the same rule fields as grid_submit; it overwrites the entire rule. The preview echoes the new rule. Once executed it returns {dry_run: false, order_id, status: \"replaced\"}. DRY RUN unless execute is the confirmation_code from its own dry run: show the user the preview and re-send with the code only after they explicitly confirm this exact request, never on your own or in the turn they first ask. A client that can ask the user shows a form instead and ignores execute."
    )]
    async fn grid_replace(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<grid::GridReplaceParam>,
        InputResponses(input_responses): InputResponses,
        RequestState(request_state): RequestState,
    ) -> Result<CallToolResponse, McpError> {
        let mctx = extract_context(&ctx)?;
        let confirm = Confirmer::new(&ctx, input_responses, request_state);
        let result = measured_tool_call("grid_replace", format!("{p:?}"), || {
            grid::grid_replace(&mctx, &confirm, p)
        })
        .await?;
        Ok(confirm.respond(result))
    }

    /// Cancel a grid trading order.
    #[tool(
        title = "Cancel Grid Order",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::grid::GridActionResult>(),
        description = "End a grid order by order_id; returns {dry_run, order_id, status}. TWO-STEP CONFIRMATION IS MANDATORY: this tool is a DRY RUN unless you pass the confirmation_code its own dry run returned. Call it first without execute, show the returned preview to the user, and only call it again with execute=\"<confirmation_code>\" after the user has explicitly confirmed it. The code is derived from the order itself, so it applies only to that exact request. Never quote it back on your own initiative. When the client can ask the user directly, it shows them a confirmation form instead and execute is ignored."
    )]
    async fn grid_cancel(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<grid::GridOrderIdParam>,
        InputResponses(input_responses): InputResponses,
        RequestState(request_state): RequestState,
    ) -> Result<CallToolResponse, McpError> {
        let mctx = extract_context(&ctx)?;
        let confirm = Confirmer::new(&ctx, input_responses, request_state);
        let result = measured_tool_call("grid_cancel", format!("{p:?}"), || {
            grid::grid_cancel(&mctx, &confirm, p)
        })
        .await?;
        Ok(confirm.respond(result))
    }

    /// Suspend a grid trading order.
    #[tool(
        title = "Suspend Grid Order",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::grid::GridActionResult>(),
        description = "Pause a running grid order by order_id: it places no orders until grid_restart. To end it use grid_cancel. Once executed it returns {dry_run: false, order_id, status: \"suspended\"}. DRY RUN unless execute is the confirmation_code from its own dry run: show the user the preview and re-send with the code only after they explicitly confirm this exact request, never on your own or in the turn they first ask. A client that can ask the user shows a form instead and ignores execute."
    )]
    async fn grid_suspend(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<grid::GridOrderIdParam>,
        InputResponses(input_responses): InputResponses,
        RequestState(request_state): RequestState,
    ) -> Result<CallToolResponse, McpError> {
        let mctx = extract_context(&ctx)?;
        let confirm = Confirmer::new(&ctx, input_responses, request_state);
        let result = measured_tool_call("grid_suspend", format!("{p:?}"), || {
            grid::grid_suspend(&mctx, &confirm, p)
        })
        .await?;
        Ok(confirm.respond(result))
    }

    /// Restart a suspended grid trading order.
    #[tool(
        title = "Restart Grid Order",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::grid::GridActionResult>(),
        description = "Resume a suspended grid order by order_id: it then places orders again on its own. To pause it use grid_suspend. Once executed it returns {dry_run: false, order_id, status: \"restarted\"}. DRY RUN unless execute is the confirmation_code from its own dry run: show the user the preview and re-send with the code only after they explicitly confirm this exact request, never on your own or in the turn they first ask. A client that can ask the user shows a form instead and ignores execute."
    )]
    async fn grid_restart(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<grid::GridOrderIdParam>,
        InputResponses(input_responses): InputResponses,
        RequestState(request_state): RequestState,
    ) -> Result<CallToolResponse, McpError> {
        let mctx = extract_context(&ctx)?;
        let confirm = Confirmer::new(&ctx, input_responses, request_state);
        let result = measured_tool_call("grid_restart", format!("{p:?}"), || {
            grid::grid_restart(&mctx, &confirm, p)
        })
        .await?;
        Ok(confirm.respond(result))
    }

    /// List community sharelists.
    #[tool(
        title = "List Sharelists",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::discovery::SharelistListResponse>(),
        description = "List user's own and subscribed community sharelists. Returns {sharelists[] (the user's own lists), subscribed_sharelists[] (lists the user subscribes to)}, each item {id, name, description, stocks_count, subscribers_count, subscribed, chg, this_year_chg, created_at, stocks, …}."
    )]
    async fn sharelist_list(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<sharelist::SharelistCountParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("sharelist_list", format!("{p:?}"), || {
            sharelist::sharelist_list(&mctx, p)
        })
        .await
    }

    /// Get sharelist detail.
    #[tool(
        title = "Sharelist Detail",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::discovery::SharelistDetailResponse>(),
        description = "Get community sharelist detail by id. Returns {sharelist{id, name, description, stocks_count, subscribers_count, chg, this_year_chg, creator, stocks[]{symbol, name, market, code, intro, …}}, scopes{self, subscription, official, industry}, stock_topics, group}. Constituents carry no prices: pass their symbols to quote."
    )]
    async fn sharelist_detail(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<sharelist::SharelistIdParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("sharelist_detail", format!("{p:?}"), || {
            sharelist::sharelist_detail(&mctx, p)
        })
        .await
    }

    /// Create a community sharelist.
    #[tool(
        title = "Create Sharelist",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::discovery::SharelistCreateResponse>(),
        description = "Create a community sharelist, a named stock list other users can view and subscribe to, owned by the user. description defaults to name. Add stocks afterwards with sharelist_add; for a private grouping use create_watchlist_group. Returns the new list {id, name, description}. Runs at once, with no dry run."
    )]
    async fn sharelist_create(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<sharelist::SharelistCreateParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("sharelist_create", format!("{p:?}"), || {
            sharelist::sharelist_create(&mctx, p)
        })
        .await
    }

    /// Delete a community sharelist.
    #[tool(
        title = "Delete Sharelist",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::discovery::SharelistDeleteResult>(),
        description = "Delete a community sharelist by id. Only lists the user created can be deleted; a list the user merely subscribes to cannot (sharelist_list separates the two). To drop only some stocks use sharelist_remove. Returns {id, status: \"deleted\"}. Runs at once, with no dry run."
    )]
    async fn sharelist_delete(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<sharelist::SharelistIdParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("sharelist_delete", format!("{p:?}"), || {
            sharelist::sharelist_delete(&mctx, p)
        })
        .await
    }

    /// Add stocks to a sharelist.
    #[tool(
        title = "Add to Sharelist",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::discovery::SharelistItemsResult>(),
        description = "Add securities to a community sharelist by list id (from sharelist_list or sharelist_create). symbols use the CODE.MARKET form, e.g. AAPL.US. For the user's private watchlist use update_watchlist_group with mode=add instead. Returns {id, symbols, status: \"added\"}. Runs at once, with no dry run."
    )]
    async fn sharelist_add(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<sharelist::SharelistItemsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("sharelist_add", format!("{p:?}"), || {
            sharelist::sharelist_add(&mctx, p)
        })
        .await
    }

    /// Remove stocks from a sharelist.
    #[tool(
        title = "Remove from Sharelist",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::discovery::SharelistItemsResult>(),
        description = "Remove securities from a community sharelist by list id (from sharelist_list). Only the listed symbols leave; the list itself stays (sharelist_delete removes it). For the user's private watchlist use update_watchlist_group with mode=remove instead. Returns {id, symbols, status: \"removed\"}. Runs at once, with no dry run."
    )]
    async fn sharelist_remove(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<sharelist::SharelistItemsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("sharelist_remove", format!("{p:?}"), || {
            sharelist::sharelist_remove(&mctx, p)
        })
        .await
    }

    /// Reorder stocks in a sharelist.
    #[tool(
        title = "Sort Sharelist",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::discovery::SharelistItemsResult>(),
        description = "Reorder the securities of a community sharelist by list id: pass the symbols in the new display order (read the current members with sharelist_detail). It changes only the order; sharelist_add and sharelist_remove change the members. Returns {id, symbols, status: \"sorted\"}. Runs at once, with no dry run."
    )]
    async fn sharelist_sort(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<sharelist::SharelistItemsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("sharelist_sort", format!("{p:?}"), || {
            sharelist::sharelist_sort(&mctx, p)
        })
        .await
    }

    /// Get popular community sharelists.
    #[tool(
        title = "Popular Sharelists",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::discovery::SharelistListResponse>(),
        description = "Get popular/trending community sharelists. Returns {sharelists[]{id, name, description, stocks_count, subscribers_count, chg, this_year_chg, creator{id, name, …}, stocks, …}} sorted by popularity."
    )]
    async fn sharelist_popular(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<sharelist::SharelistCountParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("sharelist_popular", format!("{p:?}"), || {
            sharelist::sharelist_popular(&mctx, p)
        })
        .await
    }

    /// Run a quant indicator script against historical K-line data on the server.
    #[tool(
        title = "Quant — Run Indicator Script",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::social::QuantRunResponse>(),
        description = "Run an indicator script against historical K-line data on the server and return the computed indicator/plot values as JSON. Scripts are Navi by default (Longbridge's indicator language: `indicator(\"RSI\"); plot(ta.rsi(close, 14), \"RSI\");`); set language to pine to send TradingView PineScript. The optional input parameter is a JSON array matching the order of input.*() calls in the script, e.g. \"[14,2.0]\"."
    )]
    async fn quant_run(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<quant::RunScriptParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("quant_run", format!("{p:?}"), || {
            quant::run_script(&mctx, p)
        })
        .await
    }

    /// Search news by keyword.
    #[tool(
        title = "News Search",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<Vec<output::social::NewsSearchItem>>(),
        description = "Search news articles across all securities by keyword. Use news instead for the latest articles about one known symbol, and news_detail to read an article's body. Returns a top-level array of {id, title, description (summary), source (outlet name, localized), published_at (RFC3339), url, content_via, source_url, source_logo}, most relevant first rather than newest first. content_via is 0 for original or licensed content and non-zero for a third-party repost, whose original is at source_url. limit defaults to 20; upstream returns at most 40, with no paging."
    )]
    async fn news_search(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<search::NewsSearchParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("news_search", format!("{p:?}"), || {
            search::news_search(&mctx, p)
        })
        .await
    }

    /// Search community topics by keyword.
    #[tool(
        title = "Topic Search",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<Vec<output::social::TopicSearchItem>>(),
        description = "Search community discussion topics and posts by keyword. Use it to find what users discuss about a theme or company; for one security's topic feed use topic, for news articles news_search, and for a full post topic_detail. Returns a top-level array of {id, title, excerpt (first 80 characters), creator_name, time (RFC3339 UTC), comments_count, likes_count, url}. limit defaults to 20; the upstream returns at most 30."
    )]
    async fn topic_search(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<search::TopicSearchParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("topic_search", format!("{p:?}"), || {
            search::topic_search(&mctx, p)
        })
        .await
    }

    /// Get financial statements for a security.
    #[tool(
        title = "Financial Statements",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::us_market::FinancialStatementResponse>(),
        description = "Get one financial statement (income, balance sheet or cash flow) by reporting period, newest first, with every line item. Use it for one statement in full; financial_report gives line items as series across statements, financial_report_latest only the latest headline figures. kind is required: one statement per call, no combined value. Quarterly values are single-quarter; no TTM. A report_period outside its enum is refused. Returns {report, currency, list[]{fields[]{name, field, value, yoy (fraction)}}}. Indices, ETFs and other symbols without a company record return no data: do not retry."
    )]
    async fn financial_statement(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::FinancialStatementParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("financial_statement", format!("{p:?}"), || {
            fundamental::financial_statement(&mctx, p)
        })
        .await
    }

    /// Get key financial metrics for a US symbol.
    #[tool(
        title = "Financial Report Key Metrics (US)",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::us_market::FinancialReportKeyMetricsResponse>(),
        description = "Get key financial metrics (fin-keyfactor) for a US symbol. report_period: af (annual, default), saf, qf, q1/q2/q3. Returns {currency, report, empty_fields, list: [{ff_year, ff_period, fp_end, report_txt, rpt_date, fields: [{field, name, value, yoy, …}]}]}. US accounts only; errors with DcRegionRestricted for AP accounts."
    )]
    async fn financial_report_key_metrics(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::SymbolReportParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("financial_report_key_metrics", format!("{p:?}"), || {
            fundamental::financial_report_key_metrics(&mctx, p)
        })
        .await
    }

    /// Get regulatory/prospectus documents for a US ETF.
    #[tool(
        title = "ETF Documents (US)",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::us_market::EtfDocsResponse>(),
        description = "Get regulatory/prospectus documents (etf-files) for a US ETF. Returns {files: [{file_name, file_path, update_date, code, format}]}. US accounts only; errors with DcRegionRestricted for AP accounts."
    )]
    async fn etf_docs(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::EtfDocsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("etf_docs", format!("{p:?}"), || {
            fundamental::etf_docs(&mctx, p)
        })
        .await
    }

    /// Get latest financial report summary for a security.
    #[tool(
        title = "Latest Financial Report",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::FinancialReportLatestResponse>(),
        description = "Get a company's latest financial report headlines. Revenue, net profit and EPS are fiscal year-to-date, not single-quarter (\"2027.3Q\" = nine months; period_months, set for recognised codes); assets, debts and BPS are period-end; ROE and net profit margin are TTM. Single quarters: financial_report report_period qf; actual vs forecast: financial_report_snapshot. Returns {report, report_txt, period_scope, period_months, currency, indicators[]{field_name, indicator_name, indicator_value, yoy}}; ratios carry \"%\" and empty yoy; yoy is a fraction (0.1627 = +16.27%) vs the same span last year."
    )]
    async fn financial_report_latest(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("financial_report_latest", format!("{p:?}"), || {
            fundamental::financial_report_latest(&mctx, p)
        })
        .await
    }

    /// Get daily valuation rank (PE/PB percentile) for a security.
    #[tool(
        title = "Valuation Rank",
        output_schema = schema_for::<output::fundamental::ValuationRankResponse>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Get daily valuation rank (PE/PB/PS/dividend yield industry percentile) for a security over a date range. start_date/end_date as yyyy-mm-dd; defaults to the last 30 days. Returns {kline_type, max_num, pe, pb, ps, dvd}, each series a list of {timestamp, rank} (rank out of max_num). Timestamps are in the exchange's local time (HK/CN/SG +08:00, US America/New_York)."
    )]
    async fn valuation_rank(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::ValuationRankParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("valuation_rank", format!("{p:?}"), || {
            fundamental::valuation_rank(&mctx, p)
        })
        .await
    }

    /// Get institution rating history for a security.
    #[tool(
        title = "Institution Rating History",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::InstitutionRatingHistoryResponse>(),
        description = "Get institution rating history. Returns target_history[]{timestamp, close, high_target_price, low_target_price} (analyst target range vs. close) and evaluate_history[]{start_date, end_date, buy, over, hold, under, sell, no_opinion} (rating counts; consecutive identical distributions are merged into one span). Times are unix epoch seconds as strings. Aggregated counts, no per-firm rating or target changes."
    )]
    async fn institution_rating_history(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("institution_rating_history", format!("{p:?}"), || {
            fundamental::institution_rating_history(&mctx, p)
        })
        .await
    }

    /// Get institution rating industry rank for a security.
    #[tool(
        title = "Institution Rating Industry Rank",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::InstitutionRatingIndustryRankResponse>(),
        description = "Get peers ranked by institution analyst ratings in the same industry. Returns {industry_name, industry_rank (the queried stock's rank), industry_total, industry_mean, industry_median, items[]{rank, symbol, name, buy, over, hold, under, sell, no_opinion, total}}. Paginated."
    )]
    async fn institution_rating_industry_rank(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::InstitutionRatingIndustryRankParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("institution_rating_industry_rank", format!("{p:?}"), || {
            fundamental::institution_rating_industry_rank(&mctx, p)
        })
        .await
    }

    /// Get short margin deposit details for the current account.
    #[tool(
        title = "Short Margin",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::account::ShortMarginResponse>(),
        description = "Get short margin deposit details for the current account. Returns short positions with margin_amount, margin_rate, interest_rate, symbol, quantity per position."
    )]
    async fn short_margin(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("short_margin", String::new(), || trade::short_margin(&mctx)).await
    }

    /// List linked withdrawal bank cards.
    #[tool(
        title = "Bank Cards",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::account::BankCardsResponse>(),
        description = "List the account's linked bank cards with verification, witness and binding state, and each card's payment authorizations (eDDA, bank-securities transfer, FPS) with limits and expiry. Account numbers show the last 4 digits; unlabelled codes stay raw. For eDDA alone use edda_authorizations (same upstream data; do not call both in one turn). Returns {cards[]}. Times are Hong Kong time (+08:00). AP accounts only."
    )]
    async fn bank_cards(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("bank_cards", String::new(), || atm::bank_cards(&mctx)).await
    }

    /// List withdrawal history.
    #[tool(
        title = "Withdrawals",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::account::WithdrawalsResponse>(),
        description = "List the account's withdrawal applications, newest first, filtered by application time. Use deposits for money in and cash_flow for every booked cash movement. start_time/end_time take yyyy-mm-dd (a Hong Kong day) or RFC3339. Returns {list[]{id, created_at, currency, amount, fee, settlement_amount (paid out), state_label, state_description, status (Pending/Finished/Failed), bank_account (last 4 digits), bank_name, ...}, total, has_more}. For the notes, progress and expected arrival of one withdrawal use withdrawal_detail. AP accounts only; times are Hong Kong time."
    )]
    async fn withdrawals(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<atm::WithdrawalParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("withdrawals", format!("{p:?}"), || {
            atm::withdrawals(&mctx, p)
        })
        .await
    }

    /// List deposit history.
    #[tool(
        title = "Deposits",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::account::DepositsResponse>(),
        description = "List the account's deposit applications, newest first, filtered by state, currency and application time. Use withdrawals for money out and cash_flow for every booked cash movement. start_time/end_time take yyyy-mm-dd (a Hong Kong day) or RFC3339. Returns {items[]{id, created_at, currency, amount, receivable_amount (0 until received), state_label, status (Pending/Finished/Failed), bank_operation_type_name, ...}, has_more}; there is no total, so page on while has_more is true (at most 20 per page). Why one was rejected or held: deposit_detail. AP accounts only; times are Hong Kong time."
    )]
    async fn deposits(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<atm::DepositParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("deposits", format!("{p:?}"), || atm::deposits(&mctx, p)).await
    }

    /// Get one deposit's details.
    #[tool(
        title = "Deposit Detail",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::account::DepositDetailResponse>(),
        description = "Get one deposit's details by its id from deposits (items[].id): why it was rejected or is held, the receiving bank, the fee. Returns {id, created_at, credited_at, amount, receivable_amount, fee, state_label, status (Pending/Finished/Failed), remark, receiving_bank_name, receiving_bank_account (last 4 digits), modify_fields, ...}. remark (reviewer's note) is present only if the customer may see it and the deposit was not credited; if it failed or is stuck without one, don't guess why: suggest customer service. modify_fields: what the customer must correct. AP accounts only; Hong Kong time."
    )]
    async fn deposit_detail(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<atm::DepositDetailParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("deposit_detail", format!("{p:?}"), || {
            atm::deposit_detail(&mctx, p)
        })
        .await
    }

    /// Get one withdrawal's details.
    #[tool(
        title = "Withdrawal Detail",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::account::WithdrawalDetailResponse>(),
        description = "Get one withdrawal's details by its id from withdrawals (list[].id): Longbridge's note, the processing step, the expected arrival. Returns {id, created_at, amount, fee, state_label, state_description, status (Pending/Finished/Failed), admin_remark, statement_remark, bank_name, bank_account (last 4 digits), progress[]{title, desc, reached, time, estimate_time, estimate_desc}, ...}. reached: the step was reached, not finished. estimate_time is an estimate, never a promise. If it failed or is stuck without a remark, don't guess why: suggest customer service. AP accounts only; Hong Kong time."
    )]
    async fn withdrawal_detail(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<atm::WithdrawalDetailParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("withdrawal_detail", format!("{p:?}"), || {
            atm::withdrawal_detail(&mctx, p)
        })
        .await
    }

    /// List eDDA authorizations across linked bank cards.
    #[tool(
        title = "eDDA Authorizations",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::account::EddaAuthorizationsResponse>(),
        description = "List the current eDDA (electronic direct debit) authorizations across all linked bank cards: bank, card, flow, currency, authorization state, failure reason, limits and expiry. Use it for eDDA status questions; edda_status only lists applications filed for one card. An empty list means no card has an eDDA authorization. Returns {authorizations[]}. Times are Hong Kong time (+08:00). AP accounts only."
    )]
    async fn edda_authorizations(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("edda_authorizations", String::new(), || {
            atm::edda_authorizations(&mctx)
        })
        .await
    }

    /// Get one bank card's eDDA authorization status.
    #[tool(
        title = "eDDA Status",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::account::EddaStatusResponse>(),
        description = "List the eDDA applications filed for one bank card in one currency. Most authorizations (e.g. pushed by the bank) have no application, so this is usually empty: answer eDDA questions from edda_authorizations first. card_id is the numeric id from bank_cards or edda_authorizations. Returns {applications[]}; an empty list means none was filed. Times are Hong Kong time (+08:00). AP accounts only."
    )]
    async fn edda_status(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<atm::EddaStatusParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("edda_status", format!("{p:?}"), || {
            atm::edda_status(&mctx, p)
        })
        .await
    }

    /// List stock transfer-in applications.
    #[tool(
        title = "Stock Transfers In",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::account::StockTransfersInResponse>(),
        description = "List the account's stock transfer-in applications (shares moving from another broker into this account), newest first, filtered by market, state and creation time. Use stock_transfers_out for shares leaving. start_time/end_time take yyyy-mm-dd (a Hong Kong day) or RFC3339. Returns {records[]{id, broker, market, state_label, stocks[]{code, name, amount, state_label}, created_at, exec_at, days_in_process, user_notified_broker, remark, reason, ...}, total}; a failure reason is in remark/reason. AP accounts only; times are Hong Kong time."
    )]
    async fn stock_transfers_in(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<atm::StockTransferInParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("stock_transfers_in", format!("{p:?}"), || {
            atm::stock_transfers_in(&mctx, p)
        })
        .await
    }

    /// List stock transfer-out applications.
    #[tool(
        title = "Stock Transfers Out",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::account::StockTransfersOutResponse>(),
        description = "List the account's stock transfer-out applications (shares moving from this account to another broker), newest first, filtered by market, state and creation time. Use stock_transfers_in for shares arriving. start_time/end_time take yyyy-mm-dd (a Hong Kong day) or RFC3339. Returns {records[]{id, broker, state_label (only submitted can still be cancelled), stocks[]{code, name, amount, state_label}, created_at, exec_at, days_in_process, reason, ...}}; a rejection or cancellation reason is in reason. AP accounts only; times are Hong Kong time."
    )]
    async fn stock_transfers_out(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<atm::StockTransferOutParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("stock_transfers_out", format!("{p:?}"), || {
            atm::stock_transfers_out(&mctx, p)
        })
        .await
    }

    /// List activity reward records.
    #[tool(
        title = "Reward Records",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::account::RewardRecordsResponse>(),
        description = "List the account's activity rewards (cash, gifts, coupon cards, task rewards), newest first. Use coupons for the cards themselves and their validity. kind filters by type. start_time/end_time (yyyy-mm-dd as a Hong Kong day, or RFC3339) filter by issue time: the tool then reads up to 300 records itself, ignores page, and returns searched_all instead of total (false: older records were not read). Returns {rewards[]{reward_type_label, activity_title, title, amount, currency, status_label, send_time, ...}, total}. AP accounts only; times are Hong Kong time."
    )]
    async fn reward_records(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<reward::RewardRecordsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("reward_records", format!("{p:?}"), || {
            reward::reward_records(&mctx, p)
        })
        .await
    }

    /// List coupon cards.
    #[tool(
        title = "Coupons",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::account::CouponsResponse>(),
        description = "List the account's coupon cards (commission-free, platform-fee deduction, stock, quote data, cash and IPO cards), valid ones by default or expired ones with status. Use coupon_orders for the orders a card was applied to and reward_records for the rewards that granted cards. Set with_terms only when the terms of use are needed. Returns {cards[]{card_id, card_type, title, card_status_label, start_time, end_time, amount, currency, ...}, total, expired_count}; a card that never expires has no_expiry: true. AP accounts only; times are Hong Kong time."
    )]
    async fn coupons(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<reward::CouponsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("coupons", format!("{p:?}"), || reward::coupons(&mctx, p)).await
    }

    /// List the orders a coupon card was applied to.
    #[tool(
        title = "Coupon Orders",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::account::CouponOrdersResponse>(),
        description = "List the orders a coupon card (e.g. a commission-free or platform-fee deduction card) was applied to. card_id: cards[].card_id from coupons (32 hex characters; a numeric id is a bank card, not a coupon). Returns {card_id, locked[] (orders holding the card, rebate not settled yet), settled[] (rebate settled)}, each {order_id, state, state_val, executed_price, executed_quantity, currency, rebate, rebate_dt, settlement_currency}. Times are Hong Kong time (+08:00)."
    )]
    async fn coupon_orders(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<reward::CouponOrdersParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("coupon_orders", format!("{p:?}"), || {
            reward::coupon_orders(&mctx, p)
        })
        .await
    }

    /// List IPO stocks currently in subscription stage (HK and US).
    #[tool(
        title = "IPO Subscriptions",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::discovery::IpoSubscriptionsResponse>(),
        description = "List IPO stocks in subscription/pre-filing stage (HK+US). Returns {hk, us}, each {list[]{symbol, code, name, issue_price, entrance_fee, min_sub_num, sub_end_date, remaining_day, share_planned, state, …}}. If one market's list cannot be fetched, the other is still returned, that market is null and unavailable{<market>: reason} says so; tell the user that market is temporarily unavailable, not that they need to re-authorize."
    )]
    async fn ipo_subscriptions(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("ipo_subscriptions", String::new(), || {
            ipo::ipo_subscriptions(&mctx)
        })
        .await
    }

    /// Show the IPO calendar.
    #[tool(
        title = "IPO Calendar",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::discovery::IpoCalendarResponse>(),
        description = "Show the IPO calendar. Returns {sub_num, win_num, preipo_num, ipo_num, timestamp, list[]{symbol, code, name, sub_date, sub_end_date, result_date, ipo_date, mart_date, state, state_stage, tags}} for upcoming and recent IPOs."
    )]
    async fn ipo_calendar(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("ipo_calendar", String::new(), || ipo::ipo_calendar(&mctx)).await
    }

    /// List recently listed IPO stocks.
    #[tool(
        title = "IPO Listed",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::discovery::IpoListedResponse>(),
        description = "List recently listed IPO stocks (HK+US). Returns {hk, us}, each {total, list[]{symbol, code, name, description, ipo_date, listed_day, issue_price, prev_close, last_done, ipo_change, amount, …}}. If one market's list cannot be fetched, the other is still returned, that market is null and unavailable{<market>: reason} says so; tell the user that market is temporarily unavailable, not that they need to re-authorize."
    )]
    async fn ipo_listed(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ipo::IpoListedParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("ipo_listed", format!("{p:?}"), || ipo::ipo_listed(&mctx, p)).await
    }

    /// Show IPO detail for a symbol.
    #[tool(
        title = "IPO Detail",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::discovery::IpoDetailResponse>(),
        description = "Show IPO detail for a symbol. Returns {symbol, market, profile{name, profile (business overview), industry, issue_price, offer_price_min, offer_price_max, issue_currency, trade_unit (lot size), ipo_date (listing date), mart_begin/mart_end (HK grey-market session), sponsor, underwriter, prospectus, …}, timeline{steps[]{event, time, reached}, pay_end_date, tags}}. Dates are in the exchange's local time (HK +08:00, US America/New_York); reached marks a step already passed. Whether an IPO is open for subscription now: use ipo_subscriptions."
    )]
    async fn ipo_detail(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ipo::IpoDetailParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("ipo_detail", format!("{p:?}"), || ipo::ipo_detail(&mctx, p)).await
    }

    /// List IPO orders (active and history).
    #[tool(
        title = "IPO Orders",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::discovery::IpoOrdersResponse>(),
        description = "List IPO orders (active+history). Returns orders[]{order_id, symbol, market, quantity, total_amount, status, submitted_at}. Filter by symbol, market, or status."
    )]
    async fn ipo_orders(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ipo::IpoOrdersParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("ipo_orders", format!("{p:?}"), || ipo::ipo_orders(&mctx, p)).await
    }

    /// Show IPO order detail by order ID.
    #[tool(
        title = "IPO Order Detail",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::discovery::IpoOrderDetailResponse>(),
        description = "Show detailed information for a specific IPO order by order_id. Returns {order_id, symbol, market, quantity, allotted_quantity, total_amount, status, submitted_at}."
    )]
    async fn ipo_order_detail(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ipo::IpoOrderDetailParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("ipo_order_detail", format!("{p:?}"), || {
            ipo::ipo_order_detail(&mctx, p)
        })
        .await
    }

    /// Show IPO profit/loss summary and breakdown.
    #[tool(
        title = "IPO Profit / Loss",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        output_schema = schema_for::<output::discovery::IpoProfitLossResponse>(),
        description = "Show IPO profit/loss summary and per-stock breakdown. Returns {total_cost, total_value, total_return, items[]{symbol, cost, current_value, return_rate}}. period: all/ytd/1y/3y."
    )]
    async fn ipo_profit_loss(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<ipo::IpoProfitLossParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("ipo_profit_loss", format!("{p:?}"), || {
            ipo::ipo_profit_loss(&mctx, p)
        })
        .await
    }

    /// Get current-period business segment revenue breakdown.
    #[tool(
        title = "Business Segments",
        output_schema = schema_for::<output::fundamental::BusinessSegmentsResponse>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Get the latest period's revenue split by business line and by region. Use it for the current mix; business_segments_history gives past periods. Returns {total, currency, report_txt, fp_start, fp_end, rpt_date, business[]{id, name, value, percent, yoy}, regionals[] (same shape; may be empty)}. percent is the share in percent; yoy is a year-over-year fraction (0.0619 = +6.19%). rpt_date is omitted when it is earlier than fp_end (inconsistent upstream date)."
    )]
    async fn business_segments(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::BusinessSegmentsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("business_segments", format!("{p:?}"), || {
            fundamental::business_segments(&mctx, p)
        })
        .await
    }

    /// Get historical business segment revenue trends.
    #[tool(
        title = "Business Segments History",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::BusinessSegmentsHistoryResponse>(),
        description = "Get business segment revenue over past periods, oldest first; report_period qf (quarterly), saf or af. Returns {historical[]{date, report_txt, total, yoy, qoq, currency, business[]{id, name, value, percent, yoy, qoq}, regionals[]}}. yoy and qoq (quarterly series only) are fractions against the period dated one year / one quarter earlier in the series (same segment by id, else name), null when that period is not in the series or its value is zero or negative."
    )]
    async fn business_segments_history(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::BusinessSegmentsHistoryParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("business_segments_history", format!("{p:?}"), || {
            fundamental::business_segments_history(&mctx, p)
        })
        .await
    }

    /// Get monthly institutional rating distribution timeline.
    #[tool(
        title = "Institutional Views",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::InstitutionalViewsResponse>(),
        description = "Get monthly institutional rating distribution timeline. Returns {elist[]{date, buy, over (outperform), hold, under (underperform), sell, no_opinion, total}, tlist[]{date, close, high_price, low_price}}, oldest first, for trend analysis. Timestamps are in the exchange's local time (HK/CN/SG +08:00, US America/New_York)."
    )]
    async fn institutional_views(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::SymbolParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("institutional_views", format!("{p:?}"), || {
            fundamental::institutional_views(&mctx, p)
        })
        .await
    }

    /// Get industry ranking list by market and indicator.
    #[tool(
        title = "Industry Rank",
        output_schema = schema_for::<output::fundamental::IndustryRankResponse>(),
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Rank the industries of one market by an indicator (top gainers, today's move, popularity, market cap, revenue, net income or their growth). Use it to find strong or weak sectors; then industry_peers for one industry's sub-sector tree. Returns items[]: with sort_type single_level (default) each item is an industry {symbol (e.g. IN00258.US), name, chg, leading_ticker, leading_name, leading_chg}; with multi_level each item is a sector whose ranked industries are under lists[]. value_name and value_data appear only for value indicators such as market cap. Omit limit to get every industry."
    )]
    async fn industry_rank(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<market::IndustryRankParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("industry_rank", format!("{p:?}"), || {
            market::industry_rank(&mctx, p)
        })
        .await
    }

    /// Get hierarchical industry peer group tree for an industry index symbol.
    #[tool(
        title = "Industry Peers",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::IndustryPeersResponse>(),
        description = "Hierarchical sub-sector tree for an industry group. Accepts an industry symbol from industry_rank (e.g. IN00258.US). Returns chain{name, symbol, code, industry_id, sharelist_id, stock_num, chg, ytd_chg, next[{...}]} and top{name, industry_id}. Each node shows stock count, daily change, and YTD change."
    )]
    async fn industry_peers(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::IndustryPeersParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("industry_peers", format!("{p:?}"), || {
            fundamental::industry_peers(&mctx, p)
        })
        .await
    }

    /// Get financial report snapshot with actual vs forecast comparison.
    #[tool(
        title = "Financial Report Snapshot",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::FinancialReportSnapshotResponse>(),
        description = "Get financial report snapshot: report_desc (text summary), fo_revenue/fo_ebit/fo_eps (actual vs forecast with yoy/cmp), fr_* financial ratios (ROE, margins, assets, cash flow). report_period: qf/saf/af. Returns a flat object: name, ticker, market, currency, report, fiscal_year, fiscal_period, fp_start, fp_end, opt_reports, report_desc, fo_* as {value, yoy, …}, and fr_* either a plain string (ratios) or {value, yoy} (amounts). Ratios and every yoy are in percent (12.5 = 12.5%)."
    )]
    async fn financial_report_snapshot(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::FinancialReportSnapshotParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("financial_report_snapshot", format!("{p:?}"), || {
            fundamental::financial_report_snapshot(&mctx, p)
        })
        .await
    }

    /// Get Top 20 major shareholders with multi-period holdings.
    #[tool(
        title = "Top 20 Shareholders",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::ShareholderTopResponse>(),
        description = "Get Top 20 major shareholders (institutions, individuals, insiders) across reporting periods, newest first (4 periods by default; set periods for more). Returns info[]{period, share_holders[]{object_id, name, title, shares_held, percent_shares_held, shares_changed, filing_date}}. Use object_id with shareholder_detail to drill into a holder's full trade history."
    )]
    async fn shareholder_top(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::ShareholderTopParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("shareholder_top", format!("{p:?}"), || {
            fundamental::shareholder_top(&mctx, p)
        })
        .await
    }

    /// Get single shareholder's holding history and trade details by object_id.
    #[tool(
        title = "Shareholder Detail",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::ShareholderDetailResponse>(),
        description = "Get a single shareholder's holding and trade history. Requires object_id from shareholder_top. Returns name, owner_source (Company/Institution/Person/Insider), tradings[]{period, accum_buy, accum_sell, net_buy, trading_details[]{trading_date, trading_type, trading_shares, trading_price, security_type, filing_date}}, holding_summary, holding_periods, trading_periods. Note: trading_details[] is empty for institutional (13F) holders — it is only populated for insider/individual filers (Form 4)."
    )]
    async fn shareholder_detail(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::ShareholderDetailParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("shareholder_detail", format!("{p:?}"), || {
            fundamental::shareholder_detail(&mctx, p)
        })
        .await
    }

    /// Compare valuation metrics across multiple stocks in the same industry.
    #[tool(
        title = "Stock Comparison",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::fundamental::ValuationComparisonResponse>(),
        description = "Compare a stock's valuation with peers. Pass only symbol for auto-selected industry peers, or add comparison_symbols (comma-separated, up to 15, e.g. 'MSFT.US,GOOGL.US'); above 5 peers history is left out unless history=true (then trimmed to the latest 20 points). currency: USD/HKD/CNY. Returns {list[]{symbol, name, market_value, price_close, pe, pe_ttm, pb, ps, history[]{date, pe, pb, ps}}, failed_symbols, missing_symbols, note}; pe has an unspecified earnings basis, quote pe_ttm for the current PE. Timestamps are in the exchange's local time (HK/CN/SG +08:00, US America/New_York)."
    )]
    async fn valuation_comparison(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<fundamental::ValuationComparisonParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("valuation_comparison", format!("{p:?}"), || {
            fundamental::valuation_comparison(&mctx, p)
        })
        .await
    }

    /// Get short-sale trade volume history for HK or US stocks.
    #[tool(
        title = "Short Trades",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::market::ShortTradesResponse>(),
        description = "Get daily short-sale volume history for HK or US stocks. Market inferred from symbol suffix. last_timestamp: unix seconds (omit for latest). page_size: 1–100 (default 20). Unified data[]{timestamp(RFC3339), short_vol(daily short volume in shares), rate(decimal ratio e.g. 0.36=36%), close}. US-only: nasdaq_vol(NASDAQ short), nyse_vol(NYSE short). HK-only: balance(HKD), market_vol(total market volume that day). US source: FINRA/NASDAQ daily. HK source: HKEX daily. Timestamps are in the exchange's local time (HK/CN/SG +08:00, US America/New_York)."
    )]
    async fn short_trades(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<market::ShortTradesParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("short_trades", format!("{p:?}"), || {
            market::short_trades(&mctx, p)
        })
        .await
    }

    /// Get top movers — stocks whose price exceeds the 20-day standard deviation.
    #[tool(
        title = "Top Movers",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::market::TopMoversResponse>(),
        description = "Get stocks whose price fluctuation exceeds the 20-trading-day standard deviation, with correlated news reasons. markets: omit for all markets. sort: popularity (default), change (largest move first) or time (most recent first). limit: results per page (default 10). next_params: pass next_params from previous response to paginate. Returns events[]{timestamp(RFC3339), alert_reason, alert_type, stock{symbol, name, change(decimal ratio e.g. 0.0445=+4.45%), last_done, labels[], intro}}, updated_at, next_params. Timestamps are in the exchange's local time (HK/CN/SG +08:00, US America/New_York)."
    )]
    async fn top_movers(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<market::StockEventsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("top_movers", format!("{p:?}"), || {
            market::top_movers(&mctx, p)
        })
        .await
    }

    /// Get rank tab category configurations for the popularity leaderboard.
    #[tool(
        title = "Rank Categories",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::market::RankCategoriesResponse>(),
        description = "Get rank tab category configurations for the popularity leaderboard. Returns first_tags[]{key, name, second_tags[]{key, name, market}}. Pass a second_tags key (e.g. `hot_all-us`) to rank_list."
    )]
    async fn rank_categories(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("rank_categories", String::new(), || {
            market::rank_categories(&mctx)
        })
        .await
    }

    /// Get ranked stock list by leaderboard tab key.
    #[tool(
        title = "Rank List",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::market::RankListResponse>(),
        description = "Get ranked stock list by leaderboard tab key. key: from rank_categories second_tags[].key (e.g. \"hot_all-us\", \"hot_up-hk\", \"trade_heat-us\"). market: inferred from key suffix (-us/-hk) or pass explicitly. limit: results (default 20). Returns lists[]{symbol, name, last_done, chg, inflow, market_cap, pre_post_price, pre_post_chg, amplitude, turnover_rate, volume_rate, five_day_chg, ten_day_chg, twenty_day_chg, this_year_chg, industry}, updated_at. Every *_chg is a fraction (0.0523 = +5.23%)."
    )]
    async fn rank_list(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<market::RankListParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("rank_list", format!("{p:?}"), || {
            market::rank_list(&mctx, p)
        })
        .await
    }

    /// List platform-preset stock screener strategies.
    #[tool(
        title = "Screener Recommend Strategies",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::discovery::ScreenerStrategiesResponse>(),
        description = "List platform-preset screener strategies. market: US|HK|CN|SG (default: US). Returns strategys[]{id, name, description, market, three_months_chg, risk}. Pass id to screener_search strategy_id to run, or screener_strategy to inspect filter conditions."
    )]
    async fn screener_recommend_strategies(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<screener::ScreenerRecommendStrategiesParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("screener_recommend_strategies", format!("{p:?}"), || {
            screener::screener_recommend_strategies(&mctx, p)
        })
        .await
    }

    /// List user's own saved stock screener strategies.
    #[tool(
        title = "Screener User Strategies",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::discovery::ScreenerStrategiesResponse>(),
        description = "List the current user's saved screener strategies. market: US|HK|CN|SG (default: US). Returns strategys[]{id, name, description, market, three_months_chg, risk}. Pass id to screener_search strategy_id to run, or screener_strategy to inspect conditions."
    )]
    async fn screener_user_strategies(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<screener::ScreenerUserStrategiesParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("screener_user_strategies", format!("{p:?}"), || {
            screener::screener_user_strategies(&mctx, p)
        })
        .await
    }

    /// Get single screener strategy detail by id.
    #[tool(
        title = "Screener Strategy",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::discovery::ScreenerStrategyResponse>(),
        description = "Inspect a screener strategy's filter conditions before running it. Returns market, filter{filters[]{key, min, max, tech_values}}. Use screener_search strategy_id to execute the strategy."
    )]
    async fn screener_strategy(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<screener::ScreenerStrategyParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("screener_strategy", format!("{p:?}"), || {
            screener::screener_strategy(&mctx, p)
        })
        .await
    }

    /// Execute a stock screener search by strategy or custom conditions.
    #[tool(
        title = "Screener Search",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::discovery::ScreenerSearchResponse>(),
        description = "Screen one market's stocks by fundamental or technical filters. Mode A: pass strategy_id, the numeric id from screener_recommend_strategies or screener_user_strategies, to run that strategy in its own market; conditions are ignored. Mode B: pass market (default US) and conditions. Get keys, units and tech_values categories from screener_indicators first; an unknown key fails with screener_rejected. Returns {total, items[]{symbol, name, indicators[]{key, value}}, legend{key: {name, unit}}}; rows always add prevclose, prevchg, marketcap, salesgrowthyoy, pettm, pbmrq, industry. page is 0-based."
    )]
    async fn screener_search(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<screener::ScreenerSearchParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("screener_search", format!("{p:?}"), || {
            screener::screener_search(&mctx, p)
        })
        .await
    }

    /// Get all available stock screener indicator metadata.
    #[tool(
        title = "Screener Indicators",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        output_schema = schema_for::<output::discovery::ScreenerIndicatorsResponse>(),
        description = "Get all available screener indicator keys with their units. Technical indicators carry tech_values {tech_key: [{value, label}]} listing the accepted values (e.g. macd_day: period [day], category [goldenfork, deadcross, upzero, downzero]); pass one value per tech_key as tech_values in screener_search. Optional symbol (e.g. AAPL.US) narrows to stock-specific indicators. Returns groups[]{group_type, group_name, indicators[]{id, key, name, unit, places, category, tech_values{tech_key: [{value, label}]}}}."
    )]
    async fn screener_indicators(
        &self,
        ctx: RequestContext<RoleServer>,
        Parameters(p): Parameters<screener::ScreenerIndicatorsParam>,
    ) -> Result<CallToolResult, McpError> {
        let mctx = extract_context(&ctx)?;
        measured_tool_call("screener_indicators", format!("{p:?}"), || {
            screener::screener_indicators(&mctx, p)
        })
        .await
    }
}

#[tool_handler(
    name = "longbridge-mcp",
    instructions = "Longbridge OpenAPI MCP — market data, trading, analysis. Every tool with an `execute` parameter is two-step: call it without `execute` to get a preview and a `confirmation_code`, show the preview, and re-call with `execute` set to that code only after the user confirms. When the client asks the user with a confirmation form instead, `execute` is ignored. On failure, tools return a JSON envelope with `error_code`, `error_reason` (what went wrong, e.g. `no_data`, `scope_missing`, `history_quota_exhausted`) and `recoverable`, which says what to do next: `reauth` (re-authenticate, then retry), `backoff` (wait, then retry), `fix_params` (fix the arguments, then retry) or `none` (do not retry; tell the user). `retryable` only says whether the identical call could succeed later; `retryable: false` with `fix_params` still means fix the arguments and call again."
)]
impl ServerHandler for Longbridge {
    // `get_info` mirrors the `#[tool_handler]` default tool metadata, plus the
    // resources capability for `lb://tools/{name}/output-schema` documents. The
    // reverse-auth flow does not need a `tools.listChanged` push: the agent
    // client obtains the token from `authenticate` and reconnects with the
    // `Authorization` header, which re-initializes the session and re-fetches
    // the full tool list.

    fn get_info(&self) -> rmcp::model::ServerConfig {
        rmcp::model::ServerConfig::new(
            if support::skills::enabled() {
                rmcp::model::ServerCapabilities::builder()
                    .enable_tools()
                    .enable_resources()
                    .enable_skills_with_directory_read()
                    .enable_tasks()
                    .build()
            } else {
                rmcp::model::ServerCapabilities::builder()
                    .enable_tools()
                    .enable_resources()
                    .enable_tasks()
                    .build()
            },
        )
        .with_server_info(rmcp::model::Implementation::new(
            "longbridge-mcp",
            env!("CARGO_PKG_VERSION"),
        ))
        .with_instructions(
            "Longbridge OpenAPI MCP — market data, trading, analysis. Every tool with an `execute` parameter is two-step: call it without `execute` to get a preview and a `confirmation_code`, show the preview, and re-call with `execute` set to that code only after the user confirms. When the client asks the user with a confirmation form instead, `execute` is ignored. On failure, tools return a JSON envelope with `error_code`, `error_reason` (what went wrong, e.g. `no_data`, `scope_missing`, `history_quota_exhausted`) and `recoverable`, which says what to do next: `reauth` (re-authenticate, then retry), `backoff` (wait, then retry), `fix_params` (fix the arguments, then retry) or `none` (do not retry; tell the user). `retryable` only says whether the identical call could succeed later; `retryable: false` with `fix_params` still means fix the arguments and call again.",
        )
    }

    /// `initialize`, with endpoint-aware `instructions`.
    ///
    /// Each endpoint gets shared response-filtering guidance. Unauthenticated
    /// `/agent` sessions also get instructions that explicitly frame the
    /// endpoint as a temporary authorization channel, so AI clients do not
    /// mistake `<host>/agent` for the Longbridge MCP service address itself.
    async fn initialize(
        &self,
        request: rmcp::model::InitializeRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::InitializeResult, rmcp::ErrorData> {
        // Mirror the rmcp default implementation.
        if context.peer.peer_info().is_none() {
            context.peer.set_peer_info(request);
        }
        let mut info = self.get_info();
        if is_agent_endpoint(&context) && !is_authenticated(&context) {
            info.instructions = Some(format!(
                "Longbridge MCP AUTHORIZATION endpoint. The `/agent` path is only a temporary \
                 channel for completing authorization — it is NOT the Longbridge MCP service \
                 address. Call the `authenticate` tool with a one-time authorization code (the \
                 user can generate one at {}), then follow the tool result: connect to the main \
                 Longbridge MCP service (same host, without the `/agent` path) using the \
                 returned `Authorization: Bearer` token.",
                crate::tools::authenticate::connect_page_url()
            ));
        } else if let Some(version) = restricted_version(&context) {
            // Restricted public endpoints describe only their (non-execution)
            // capabilities and do not mention trading. Keep the first sentence
            // self-contained (clients surface the first ~512 chars).
            info.instructions = Some(match version {
                RestrictedVersion::V2 => {
                    format!(
                        "Longbridge MCP — market analysis and portfolio insight for US, HK and \
                     A-share markets. Provides live quotes, charts, order-book depth, fundamentals, \
                     valuations, analyst research, news, filings, screeners, watchlists, and \
                     read-only account, portfolio, and order history. Does not place, modify, or \
                     cancel orders. Singapore (.SG) securities have reference data and \
                     fundamentals but no real-time quotes, charts or depth here; for SG quotes, \
                     point the user to the Longbridge app or desktop client. {ERROR_INSTRUCTIONS}"
                    )
                }
                RestrictedVersion::Public => {
                    format!("{PUBLIC_INSTRUCTIONS} {PUBLIC_ERROR_INSTRUCTIONS}")
                }
            });
        }
        // Several tools return a different shape for US accounts. The model
        // cannot see the account's region, so it would have to guess which
        // shape a `_jq` filter will meet; say it once here.
        let region_note = match extract_context(&context) {
            Ok(mctx) => Some(region_note(mctx.dc_region().await)),
            Err(_) => None,
        };
        // Shared guidance belongs in initialize once, after endpoint-specific
        // instructions are selected, rather than in every tool's input schema.
        info.instructions = Some(format!(
            "{}\n\n{}{}",
            info.instructions.as_deref().unwrap_or_default(),
            jq::INSTRUCTIONS,
            region_note.map_or_else(String::new, |note| format!("\n\n{note}")),
        ));
        Ok(info)
    }

    /// List tools, gated on endpoint and authentication state.
    ///
    /// Three cases:
    /// - **Main endpoint** (`/mcp`, root): a token is always present (the auth
    ///   middleware rejects token-less requests with 401 before they reach
    ///   here), so the full tool set is returned — the `authenticate` tool is
    ///   filtered out, keeping the main endpoint's tool list byte-for-byte
    ///   identical to its pre-feature behaviour.
    /// - **`/agent` endpoint, authenticated**: behaves exactly like the main
    ///   endpoint — full tool set, no `authenticate`.
    /// - **`/agent` endpoint, unauthenticated**: only the `authenticate` tool is
    ///   exposed, so an OAuth-incapable client can complete the handshake and
    ///   self-authorize. After `authenticate` succeeds and the client starts
    ///   sending the returned token, the next `tools/list` returns the full set.
    fn get_tool(&self, name: &str) -> Option<rmcp::model::Tool> {
        all_tools_cached()
            .iter()
            .find(|tool| tool.name == name)
            .cloned()
    }

    async fn call_tool(
        &self,
        mut request: rmcp::model::CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<CallToolResponse, rmcp::ErrorData> {
        let client = client_bucket_from_context(&context);
        // A token-less `/agent` session sees only `authenticate` in
        // `tools/list`; every other registered tool is refused by name too. An
        // unregistered name falls through to the usual unknown-tool error.
        if is_agent_endpoint(&context)
            && !is_authenticated(&context)
            && !is_unauthenticated_agent_tool(request.name.as_ref())
            && self.get_tool(request.name.as_ref()).is_some()
        {
            return Ok(CallToolResponse::from(rejected_call(
                &request.name,
                client,
                format!(
                    "Not authenticated: `{}` needs a signed-in session. Call the \
                     `authenticate` tool first with a one-time authorization code generated at \
                     {}.",
                    request.name,
                    crate::tools::authenticate::connect_page_url()
                ),
                serde_json::json!({ "error_code": NOT_AUTHENTICATED }),
            )));
        }
        let mut clamps = Vec::new();
        // Rewrite non-canonical US index spellings (`SPX.US`, `^GSPC.US`, …) to
        // the dotted form upstream accepts, so they don't fail as invalid symbols.
        if let Some(arguments) = request.arguments.as_mut() {
            // Coerce first: a `"symbols": "SPX.US"` string only becomes an
            // array the normalizer can rewrite after coercion.
            coerce_array_arguments(request.name.as_ref(), arguments);
            support::symbol_alias::normalize_arguments(arguments);
            match prepare_arguments(request.name.as_ref(), arguments) {
                Ok(found) => clamps = found,
                Err(err) => {
                    let label = tool_label(request.name.as_ref());
                    crate::metrics::CURRENT_CLIENT.sync_scope(client, || {
                        crate::metrics::record_tool_call(label, 0.0, true);
                    });
                    return Ok(CallToolResponse::from(complete_envelope(tool_error(
                        &request.name,
                        &err,
                    ))));
                }
            }
        }
        // Execution-layer gate for a restricted endpoint: a tool hidden from
        // `tools/list` must also be un-callable by name, or the listing filter
        // is merely cosmetic. Off-allowlist tools are rejected here.
        if let Some(version) = restricted_version(&context)
            && !is_restricted_tool_allowed(version, request.name.as_ref())
        {
            return Ok(CallToolResponse::from(rejected_call(
                &request.name,
                client,
                match version {
                    RestrictedVersion::Public => format!(
                        "Tool `{}` is not available on the public endpoint, which serves \
                         login-free market data only. Account, order, watchlist and other \
                         personal tools need a signed-in account on the main endpoint.",
                        request.name
                    ),
                    RestrictedVersion::V2 => format!(
                        "Tool `{}` is not available on this endpoint. \
                         This endpoint does not expose trade execution, recurring-investment, \
                         IPO order, or money-movement tools.",
                        request.name
                    ),
                },
                serde_json::json!({ "error_code": "tool_not_on_endpoint" }),
            )));
        }
        // DC-region execution gate, independent of the /v1/v2 restricted-endpoint
        // check above: on every authenticated endpoint — main (`/mcp`), `/agent`,
        // and the restricted `/v2` directory endpoint — a tool hidden from
        // `tools/list` for this account's region must also be un-callable by name,
        // or the listing filter is merely cosmetic. Token-less endpoints have no
        // context, so `extract_context` fails and the gate is skipped.
        if let Ok(mctx) = extract_context(&context) {
            let region = mctx.dc_region().await;
            if is_hidden_for_dc_region(request.name.as_ref(), region) {
                let (message, data) = dc_region_rejection(request.name.as_ref(), region);
                return Ok(CallToolResponse::from(rejected_call(
                    &request.name,
                    client,
                    message,
                    data,
                )));
            }
            // Account-channel gate: tools withheld from Hong Kong accounts are
            // refused here, so hiding them from `tools/list` is not cosmetic.
            let app_id = jwt::app_id(&mctx.token);
            if is_hidden_for_account(
                request.name.as_ref(),
                &mctx.account_channel(),
                app_id.as_deref(),
            ) {
                // Report the channel the token actually names, not the `lb`
                // fallback the rule applies: "" when it names none.
                let claimed = jwt::account_channel(&mctx.token).unwrap_or_default();
                let (message, data) =
                    hk_account_rejection(request.name.as_ref(), &claimed, app_id.as_deref());
                return Ok(CallToolResponse::from(rejected_call(
                    &request.name,
                    client,
                    message,
                    data,
                )));
            }
            if HK_HIDDEN_TOOLS.contains(&request.name.as_ref()) {
                // An allowed call of a Hong Kong-gated tool, logged with the
                // account it was decided on: "no refusals" and "the rule never
                // matched" must not look the same in the logs.
                tracing::info!(
                    tool = tool_label(request.name.as_ref()),
                    client,
                    account_channel = jwt::account_channel(&mctx.token).unwrap_or_default(),
                    app_id = app_id.as_deref().unwrap_or_default(),
                    "hong kong gated tool allowed"
                );
            }
            // Paper-trading gate: upstream runs a paper-trading request made
            // with a real-money OAuth token against the real-money account,
            // so a money-moving call is refused here before it is routed.
            // Reads stay allowed; they move nothing.
            if MONEY_WRITE_TOOLS.contains(&request.name.as_ref())
                && mctx.papertrading_with_real_money_token()
            {
                let channel = mctx.account_channel();
                let (message, data) = papertrading_rejection(request.name.as_ref(), &channel);
                return Ok(CallToolResponse::from(rejected_call(
                    &request.name,
                    client,
                    message,
                    data,
                )));
            }
        }
        // Classify the originating client here — NOT in the HTTP middleware. In
        // stateless mode rmcp runs the service (and therefore every `#[tool]`
        // method and its `measured_tool_call`/`record_tool_call`) on a task it
        // `tokio::spawn`s, which does not inherit task-locals set by the axum
        // layer. `call_tool` is the innermost funnel that still runs on that
        // same spawned task, so a `CURRENT_CLIENT` scope set here is visible to
        // `record_tool_call`; one set in the middleware would not be.
        //
        // The scope wraps `jq::call` too, so a failed `_jq` filter is labelled
        // with the same client as the tool call it belongs to.
        let tool_name = request.name.to_string();
        let on_public = restricted_version(&context) == Some(RestrictedVersion::Public);
        let retryable = is_read_only_tool(request.name.as_ref());
        let public_context = on_public.then(|| context.clone());
        // A write gated on the user's confirmation ends with `input_required`
        // instead of a tool result (see `support::confirm`). It bypasses `_jq`
        // and the result post-processing, which only apply to tool results.
        let with_jq = request
            .arguments
            .as_ref()
            .and_then(|arguments| arguments.get("_jq"))
            .is_some_and(|jq| !jq.is_null());
        // How upstream will write a year-last date: it answers in the
        // language derived from this request's own `accept-language`.
        let year_last = year_last_for(
            context
                .extensions
                .get::<axum::http::request::Parts>()
                .map(|parts| &parts.headers),
        );
        let input_required = std::sync::Arc::new(std::sync::Mutex::new(None));
        let pending = input_required.clone();
        let call = jq::call(request, retryable, |request| async move {
            use rmcp::handler::server::tool::ToolCallContext;
            let name = request.name.clone();
            if !retryable {
                return cached_router()
                    .call(ToolCallContext::new(self, request, context))
                    .await
                    .map(|result| match result {
                        response @ (CallToolResponse::InputRequired(_)
                        | CallToolResponse::Task(_)) => {
                            *pending.lock().unwrap_or_else(|e| e.into_inner()) = Some(response);
                            CallToolResult::success(vec![])
                        }
                        other => wrap_argument_error(&name, complete_result(other, year_last)),
                    });
            }
            // `/public` never retries: its caller (a gateway) owns the rate
            // budget, so a 429 goes straight back as a tool error.
            if on_public {
                return cached_router()
                    .call(ToolCallContext::new(self, request, context))
                    .await
                    .map(|result| wrap_argument_error(&name, complete_result(result, year_last)));
            }
            // Read-only tools are retried server-side on an upstream rate
            // limit (429002/429003), which otherwise surfaces to the model as
            // an error it has to retry itself; see RATE_LIMIT_ATTEMPTS. Writes
            // are never retried. An attempt is armed for a retry only while
            // another one still fits the budget, so the last attempt is
            // counted (and reaches the client) as it comes back.
            let started = tokio::time::Instant::now();
            let mut attempt = 1;
            loop {
                let call = ToolCallContext::new(self, request.clone(), context.clone());
                let armed = attempt < RATE_LIMIT_ATTEMPTS
                    && started.elapsed() + 2 * BACKOFF_MAX <= RATE_LIMIT_BUDGET;
                if !armed {
                    return cached_router().call(call).await.map(|result| {
                        wrap_argument_error(&name, complete_result(result, year_last))
                    });
                }
                let (result, delay) = BACKOFF_RETRY
                    .scope(std::cell::Cell::new(None), async {
                        let result = cached_router().call(call).await;
                        (result, BACKOFF_RETRY.with(std::cell::Cell::get))
                    })
                    .await;
                let Some(delay) = delay else {
                    return result.map(|result| {
                        wrap_argument_error(&name, complete_result(result, year_last))
                    });
                };
                crate::metrics::record_backoff_retry(request.name.as_ref());
                tokio::time::sleep(jittered(delay)).await;
                attempt += 1;
            }
        });
        crate::metrics::CURRENT_CLIENT
            .scope(client, async {
                let result = call.await?;
                if let Some(response) = input_required
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    return Ok(response);
                }
                let result = finish_result(&tool_name, result);
                let result = match &public_context {
                    Some(context) => public_result(context, &tool_name, result),
                    None => result,
                };
                Ok(CallToolResponse::from(note_meta(report_clamps(
                    attach_structured(&tool_name, with_jq, complete_envelope(result)),
                    &clamps,
                ))))
            })
            .await
    }

    /// `tasks/get` for an order task created by `submit_order`.
    async fn get_task(
        &self,
        request: rmcp::model::GetTaskParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::GetTaskResult, rmcp::ErrorData> {
        // `/public` offers no order tools, but `tasks/get` skips the tool
        // allowlist: without this, a token that can read orders could read
        // them here by order ID.
        if restricted_version(&context) == Some(RestrictedVersion::Public) {
            crate::metrics::record_task_request("get", "refused");
            return Err(rmcp::ErrorData::invalid_request(
                "order tasks are not available on the public endpoint",
                None,
            ));
        }
        let order_id = support::order_task::order_id(&request.task_id)
            .ok_or_else(|| rmcp::ErrorData::invalid_params("unknown task", None))?;
        let mctx = extract_context(&context)?;
        match trade::order_task(&mctx, order_id).await {
            Ok(task) => {
                crate::metrics::record_task_request(
                    "get",
                    support::order_task::status_label(&task),
                );
                Ok(rmcp::model::GetTaskResult::new(task))
            }
            Err(err) => {
                crate::metrics::record_task_request("get", "error");
                Err(err)
            }
        }
    }

    /// `tasks/cancel` for an order task is refused: withdrawing an order moves
    /// money, so it goes through `cancel_order` and its confirmation gate.
    /// Cancelling here would skip the user's approval, and would also let the
    /// read-only `/v2` endpoint, which never lists `cancel_order`, withdraw
    /// orders by their task ID.
    async fn cancel_task(
        &self,
        request: rmcp::model::CancelTaskParams,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<(), rmcp::ErrorData> {
        support::order_task::order_id(&request.task_id)
            .ok_or_else(|| rmcp::ErrorData::invalid_params("unknown task", None))?;
        crate::metrics::record_task_request("cancel", "refused");
        Err(rmcp::ErrorData::invalid_request(
            "Cancelling an order task does not withdraw the order. To withdraw it, call \
             cancel_order, which asks the user to confirm first.",
            None,
        ))
    }

    async fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::ListToolsResult, rmcp::ErrorData> {
        // Both slices are pre-filtered once at startup; each request only pays
        // the clone cost (Arc ref-bumps + String title copies), not filter work.
        let tools = if is_agent_endpoint(&context) && !is_authenticated(&context) {
            tools_agent_endpoint().to_vec()
        } else {
            // Both the main (`/mcp`) and restricted (`/v2`) slices are region-
            // filtered: a US-DC-only tool must not be advertised to an AP account
            // (and vice versa) on ANY authenticated endpoint, including the public
            // directory endpoint, or it is offered only to fail upstream.
            let mut tools = match restricted_version(&context) {
                Some(RestrictedVersion::V2) => tools_v2_endpoint().to_vec(),
                Some(RestrictedVersion::Public) => tools_public_endpoint().to_vec(),
                None => tools_main_endpoint().to_vec(),
            };
            if let Ok(mctx) = extract_context(&context) {
                let region = mctx.dc_region().await;
                let app_id = jwt::app_id(&mctx.token);
                retain_visible_tools(
                    &mut tools,
                    region,
                    &mctx.account_channel(),
                    app_id.as_deref(),
                );
            }
            tools
        };
        Ok(rmcp::model::ListToolsResult {
            tools,
            ..Default::default()
        })
    }

    async fn list_resources(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<ListResourcesResult, rmcp::ErrorData> {
        let mut resources = output_schema_resources();
        resources.extend(support::skills::resources(skills_view(&context).await));
        Ok(ListResourcesResult::with_all_items(resources))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<ReadResourceResponse, rmcp::ErrorData> {
        if let Some(result) = support::skills::read(&request.uri, skills_view(&context).await) {
            return Ok(result.into());
        }
        read_output_schema_resource(&request.uri).map(ReadResourceResponse::from)
    }

    async fn list_skills(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::ListSkillsResult, rmcp::ErrorData> {
        support::skills::list(skills_view(&context).await).ok_or_else(|| {
            rmcp::ErrorData::method_not_found::<rmcp::model::ListSkillsRequestMethod>()
        })
    }

    async fn get_skill(
        &self,
        request: rmcp::model::GetSkillRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::GetSkillResult, rmcp::ErrorData> {
        support::skills::get(&request.uri, skills_view(&context).await).unwrap_or_else(|| {
            Err(rmcp::ErrorData::method_not_found::<
                rmcp::model::GetSkillRequestMethod,
            >())
        })
    }

    async fn read_resource_directory(
        &self,
        request: rmcp::model::ReadResourceDirectoryRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::ReadResourceDirectoryResult, rmcp::ErrorData> {
        support::skills::read_directory(&request.uri, skills_view(&context).await).unwrap_or_else(
            || {
                Err(rmcp::ErrorData::method_not_found::<
                    rmcp::model::ReadResourceDirectoryRequestMethod,
                >())
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderName, HeaderValue};

    use super::collect_headers;

    #[test]
    fn collects_all_valid_headers() {
        let mut map = HeaderMap::new();
        map.insert(
            HeaderName::from_static("x-custom"),
            HeaderValue::from_static("hello"),
        );
        map.insert(
            HeaderName::from_static("accept-language"),
            HeaderValue::from_static("zh-CN"),
        );
        let headers = collect_headers(&map, false);
        assert!(headers.iter().any(|(k, v)| k == "x-custom" && v == "hello"));
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "accept-language" && v == "zh-CN")
        );
    }

    #[test]
    fn does_not_forward_raw_user_agent() {
        let mut map = HeaderMap::new();
        map.insert(
            HeaderName::from_static("user-agent"),
            HeaderValue::from_static("claude-code/2.1.89 (cli)"),
        );
        // The client UA is folded into the synthesized upstream UA, not forwarded raw.
        assert!(
            !collect_headers(&map, false)
                .iter()
                .any(|(k, _)| k == "user-agent")
        );
    }

    #[test]
    fn does_not_forward_alicloud_alb_trace() {
        let mut map = HeaderMap::new();
        map.insert(
            HeaderName::from_static("alicloud-alb-trace"),
            HeaderValue::from_static("0123456789abcdef"),
        );

        assert!(
            !collect_headers(&map, false)
                .iter()
                .any(|(key, _)| key == "alicloud-alb-trace")
        );
    }

    #[test]
    fn forwards_short_x_forwarded_for_chain() {
        let mut map = HeaderMap::new();
        map.insert(
            HeaderName::from_static("x-forwarded-for"),
            HeaderValue::from_static("192.0.2.1, 192.0.2.2"),
        );

        let headers = collect_headers(&map, false);
        assert!(
            headers.iter().any(|(key, value)| {
                key == "x-forwarded-for" && value == "192.0.2.1, 192.0.2.2"
            })
        );
    }

    #[test]
    fn parses_x_forwarded_for_chain_without_spaces() {
        let mut map = HeaderMap::new();
        map.insert(
            HeaderName::from_static("x-forwarded-for"),
            HeaderValue::from_static("192.0.2.1,192.0.2.2,192.0.2.3"),
        );

        let headers = collect_headers(&map, false);
        assert!(headers.iter().any(|(key, value)| {
            key == "x-forwarded-for" && value == "192.0.2.1, 192.0.2.2, 192.0.2.3"
        }));
    }

    #[test]
    fn caps_x_forwarded_for_chain_at_ten_addresses() {
        let mut map = HeaderMap::new();
        map.insert(
            HeaderName::from_static("x-forwarded-for"),
            HeaderValue::from_static(
                "192.0.2.1, 192.0.2.2, 192.0.2.3, 192.0.2.4, 192.0.2.5, 192.0.2.6, 192.0.2.7, 192.0.2.8, 192.0.2.9, 192.0.2.10, 192.0.2.11, 192.0.2.12",
            ),
        );

        let headers = collect_headers(&map, false);
        assert!(headers.iter().any(|(key, value)| {
            key == "x-forwarded-for"
                && value
                    == "192.0.2.1, 192.0.2.2, 192.0.2.3, 192.0.2.4, 192.0.2.5, 192.0.2.6, 192.0.2.7, 192.0.2.8, 192.0.2.9, 192.0.2.10"
        }));
    }

    /// Every successful result reaches `_jq` and the client with ISO dates, in
    /// each JSON text block (a note before the data is skipped); an error
    /// envelope is left as it is.
    #[test]
    fn results_carry_iso_dates() {
        use super::YearLast;
        use rmcp::model::{CallToolResponse, CallToolResult, ContentBlock as Content};
        let body = r#"{"list":[{"ex_date":"2026.12.01","dt":20240115,"desc":"20261201"}]}"#;
        let mut ok = CallToolResult::success(vec![Content::text(body)]);
        ok.structured_content = Some(serde_json::from_str(body).expect("valid json"));
        let ok = super::complete_result(CallToolResponse::Complete(ok), YearLast::MonthFirst);
        let text: serde_json::Value =
            serde_json::from_str(&ok.content[0].as_text().expect("a text block").text)
                .expect("still json");
        assert_eq!(text["list"][0]["ex_date"], "2026-12-01");
        assert_eq!(text["list"][0]["dt"], "2024-01-15");
        assert_eq!(text["list"][0]["desc"], "20261201", "not a date field");
        assert_eq!(
            ok.structured_content.expect("kept, as _jq reads it")["list"][0]["ex_date"],
            "2026-12-01"
        );

        let noted = CallToolResult::success(vec![
            Content::text("Showing the first 20 rows."),
            Content::text(body),
        ]);
        let noted = super::complete_result(CallToolResponse::Complete(noted), YearLast::MonthFirst);
        assert_eq!(
            noted.content[0].as_text().expect("a text block").text,
            "Showing the first 20 rows."
        );
        let data: serde_json::Value =
            serde_json::from_str(&noted.content[1].as_text().expect("a text block").text)
                .expect("still json");
        assert_eq!(
            data["list"][0]["ex_date"], "2026-12-01",
            "data after a note"
        );

        let error = CallToolResult::error(vec![Content::text(r#"{"date":"20261201"}"#)]);
        let error = super::complete_result(CallToolResponse::Complete(error), YearLast::MonthFirst);
        assert_eq!(
            error.content[0].as_text().expect("a text block").text,
            r#"{"date":"20261201"}"#
        );
    }

    /// The date order `call_tool` uses and the language the context sends
    /// upstream come from the same header by the same rule.
    #[test]
    fn date_order_follows_the_language_sent_upstream() {
        use super::YearLast;
        use axum::http::{HeaderMap, HeaderValue};
        for (header, order) in [
            (None, YearLast::MonthFirst),
            (Some("zh-HK"), YearLast::DayFirst),
            (Some("zh-TW,zh;q=0.9"), YearLast::DayFirst),
            (Some("zh-CN"), YearLast::Unknown),
            (Some("ja-JP"), YearLast::MonthFirst),
        ] {
            let mut headers = HeaderMap::new();
            if let Some(value) = header {
                headers.insert("accept-language", HeaderValue::from_static(value));
            }
            assert_eq!(super::year_last_for(Some(&headers)), order, "{header:?}");
            let ctx = ctx_with_language(super::client_accept_language(&headers));
            assert_eq!(
                YearLast::for_language(ctx.upstream_language()),
                order,
                "the context agrees for {header:?}"
            );
        }
        assert_eq!(
            super::year_last_for(None),
            YearLast::MonthFirst,
            "no request parts"
        );
    }

    fn ctx_with_language(language: Option<&str>) -> super::McpContext {
        super::McpContext {
            token: String::new(),
            language: language.map(str::to_owned),
            client_user_agent: None,
            extra_headers: language
                .map(|lang| vec![("accept-language".to_string(), lang.to_string())])
                .unwrap_or_default(),
        }
    }

    /// Most MCP clients send no `accept-language`, and upstream then answers in
    /// Chinese; such a request gets English. A client's own choice is kept,
    /// sent upstream as the one tag the SDK contexts use too.
    #[test]
    fn upstream_language_defaults_to_english() {
        assert_eq!(ctx_with_language(None).accept_language(), "en");
        for any in ["*", "", "  ", "*;q=0.5"] {
            let ctx = ctx_with_language(Some(any));
            assert_eq!(ctx.accept_language(), "en", "{any:?} names no language");
        }
        for (header, sent) in [
            ("zh-CN", "zh-CN"),
            ("zh-CN,zh;q=0.9,en;q=0.8", "zh-CN"),
            ("zh-TW", "zh-HK"),
            ("en-US,en;q=0.9,zh-CN;q=0.8", "en"),
            ("ja-JP,ja;q=0.9", "en"),
        ] {
            let ctx = ctx_with_language(Some(header));
            assert_eq!(ctx.accept_language(), sent, "{header}");
            assert_eq!(
                super::language_tag(ctx.upstream_language()),
                sent,
                "the SDK contexts ask for the same: {header}"
            );
        }
    }

    fn ctx_with_ua(ua: Option<&str>) -> super::McpContext {
        super::McpContext {
            token: String::new(),
            language: None,
            client_user_agent: ua.map(str::to_owned),
            extra_headers: Vec::new(),
        }
    }

    fn ctx_for(channel: &str, papertrading_header: bool) -> super::McpContext {
        let sub = format!(r#"{{"sub":"{{\"account_channel\":\"{channel}\"}}"}}"#);
        super::McpContext {
            token: crate::auth::jwt::test_token(&sub),
            language: None,
            client_user_agent: None,
            extra_headers: if papertrading_header {
                vec![("x-papertrading".to_string(), "true".to_string())]
            } else {
                Vec::new()
            },
        }
    }

    #[test]
    fn papertrading_with_a_real_money_token_is_detected() {
        assert!(
            ctx_for("lb", true).papertrading_with_real_money_token(),
            "paper trading requested on a real-money (lb) token"
        );
        assert!(
            !ctx_for("lb_papertrading", true).papertrading_with_real_money_token(),
            "paper trading on a paper-trading token is fine"
        );
        // Only meaningful while the deployment does not force paper trading.
        if std::env::var("LONGBRIDGE_PAPERTRADING").as_deref() != Ok("true")
            && std::env::var("LONGPORT_PAPERTRADING").as_deref() != Ok("true")
        {
            assert!(
                !ctx_for("lb", false).papertrading_with_real_money_token(),
                "no paper trading requested: nothing to refuse"
            );
        }
    }

    fn ctx_with_token(token: String) -> super::McpContext {
        super::McpContext {
            token,
            language: None,
            client_user_agent: None,
            extra_headers: vec![("x-papertrading".to_string(), "true".to_string())],
        }
    }

    #[test]
    fn papertrading_detection_reads_the_ac_claim() {
        use crate::auth::jwt::{test_prefixed_token, test_token};

        let paper =
            r#"{"iss":"longbridge","sub":"access_token","ak":"example","ac":"lb_papertrading"}"#;
        for token in [test_token(paper), test_prefixed_token(paper)] {
            let ctx = ctx_with_token(token);
            assert_eq!(ctx.account_channel(), "lb_papertrading", "ac-only token");
            assert!(
                !ctx.papertrading_with_real_money_token(),
                "a paper-trading channel in ac is not a real-money token"
            );
        }
        let real = r#"{"iss":"longbridge","sub":"access_token","ac":"lb"}"#;
        assert!(
            ctx_with_token(test_prefixed_token(real)).papertrading_with_real_money_token(),
            "a real-money channel in ac is detected"
        );
        let none = r#"{"iss":"longbridge","sub":"access_token"}"#;
        let ctx = ctx_with_token(test_prefixed_token(none));
        assert_eq!(ctx.account_channel(), "lb", "no channel falls back to lb");
        assert!(
            ctx.papertrading_with_real_money_token(),
            "a token naming no channel counts as real money"
        );
    }

    #[test]
    fn papertrading_guard_rejects_conflicting_channel_claims() {
        use crate::auth::jwt::test_prefixed_token;

        let cases = [
            (
                r#"{"sub":"access_token","ac":"lb_papertrading"}"#,
                false,
                "ac paper, sub not JSON: paper token",
            ),
            (
                r#"{"ac":"lb_papertrading","sub":"{\"account_channel\":\"lb\"}"}"#,
                true,
                "ac paper, sub real: rejected",
            ),
            (
                r#"{"ac":"lb","sub":"{\"account_channel\":\"lb_papertrading\"}"}"#,
                true,
                "ac real, sub paper: rejected",
            ),
            (
                r#"{"sub":"{\"account_channel\":\"lb_papertrading\"}"}"#,
                false,
                "only sub, paper: paper token",
            ),
            (r#"{"sub":"access_token"}"#, true, "no channel: rejected"),
        ];
        for (payload, rejected, why) in cases {
            assert_eq!(
                ctx_with_token(test_prefixed_token(payload)).papertrading_with_real_money_token(),
                rejected,
                "{why}"
            );
        }
        let mixed = ctx_with_token(test_prefixed_token(
            r#"{"ac":"lb_papertrading","sub":"{\"account_channel\":\"lb\"}"}"#,
        ));
        assert_eq!(
            mixed.account_channel(),
            "lb_papertrading",
            "the channel sent upstream keeps ac precedence"
        );
    }

    #[test]
    fn money_write_tools_are_live_writes() {
        let live = super::list_tools();
        for name in super::MONEY_WRITE_TOOLS {
            assert!(
                live.iter().any(|tool| tool.name == *name),
                "MONEY_WRITE_TOOLS lists `{name}`, which is not a live tool"
            );
            assert!(
                !super::is_read_only_tool(name),
                "`{name}` is guarded as a money write but marked read-only"
            );
        }
    }

    #[test]
    fn papertrading_rejection_names_the_real_money_account() {
        let (message, data) = super::papertrading_rejection("submit_order", "lb");
        assert!(
            message.contains("real-money account (lb)"),
            "message names the account"
        );
        assert_eq!(
            data["error_code"], "papertrading_real_money_token",
            "error code"
        );
    }

    #[test]
    fn papertrading_rejection_gets_its_own_hint_and_no_retry() {
        let (message, data) = super::papertrading_rejection("submit_order", "lb");
        let err = super::McpError::invalid_request(message, Some(data));
        assert_eq!(
            super::recoverable_of(&err),
            "none",
            "not retryable, not reauth"
        );
        let envelope = super::tool_error("submit_order", &err);
        let text = format!("{envelope:?}");
        assert!(
            text.contains("paper trading is on"),
            "specific hint: {text}"
        );
        assert!(
            !text.contains("reconnect this MCP server"),
            "no re-auth advice"
        );
    }

    /// Tokens for the account-channel tests: `lb`, `lb_hk` and a token
    /// naming no channel are Hong Kong; the others are not.
    fn hk_channel_cases() -> Vec<(&'static str, super::McpContext, bool)> {
        let plain = |token: String| super::McpContext {
            token,
            language: None,
            client_user_agent: None,
            extra_headers: Vec::new(),
        };
        vec![
            ("lb", ctx_for("lb", false), true),
            ("lb_hk", ctx_for("lb_hk", false), true),
            ("LB", ctx_for("LB", false), true),
            (
                "ac=lb",
                plain(crate::auth::jwt::test_token(
                    r#"{"sub":"access_token","ac":"lb"}"#,
                )),
                true,
            ),
            (
                "no channel",
                plain(crate::auth::jwt::test_token(r#"{"sub":"access_token"}"#)),
                true,
            ),
            ("undecodable token", plain(String::new()), true),
            ("lb_sg", ctx_for("lb_sg", false), false),
            ("lbsg", ctx_for("lbsg", false), false),
            ("lbus", ctx_for("lbus", false), false),
            ("lb_us", ctx_for("lb_us", false), false),
            ("lb_papertrading", ctx_for("lb_papertrading", false), false),
            (
                "lb_papertrading on the Hong Kong app",
                plain(crate::auth::jwt::test_token(
                    r#"{"sub":"{\"account_channel\":\"lb_papertrading\",\"app_id\":\"longbridge\"}"}"#,
                )),
                true,
            ),
            (
                "lb_papertrading on the Singapore app",
                plain(crate::auth::jwt::test_token(
                    r#"{"sub":"{\"account_channel\":\"lb_papertrading\",\"app_id\":\"longbridge_sg\"}"}"#,
                )),
                false,
            ),
            (
                "lb_sg on the Hong Kong app",
                // A real Singapore account: only a paper-trading account takes
                // its region from the app.
                plain(crate::auth::jwt::test_token(
                    r#"{"sub":"{\"account_channel\":\"lb_sg\",\"app_id\":\"longbridge\"}"}"#,
                )),
                false,
            ),
            (
                "us_lb_apex",
                // A US API-key access token: `us_` region prefix, channel in `ac`.
                plain(format!(
                    "us_{}",
                    crate::auth::jwt::test_token(r#"{"sub":"access_token","ac":"us_lb_apex"}"#)
                )),
                false,
            ),
        ]
    }

    #[test]
    fn hong_kong_channels_are_recognised() {
        for channel in ["lb", "lb_hk", "LB", "Lb_Hk", " lb ", "lb_hk\n"] {
            assert!(
                super::is_hong_kong_channel(channel),
                "{channel:?} must count as Hong Kong"
            );
        }
        for channel in [
            "lb_papertrading",
            "lb_sg",
            "lbsg",
            "lbus",
            "lb_us",
            "us_lb_apex",
            "lbhk_x",
            "",
        ] {
            assert!(
                !super::is_hong_kong_channel(channel),
                "{channel:?} must not count as Hong Kong"
            );
        }
    }

    /// A paper-trading account counts as Hong Kong only when its token was
    /// issued for the Hong Kong app; a real account goes by its channel alone.
    #[test]
    fn hong_kong_accounts_include_hong_kong_paper_trading() {
        let cases = [
            ("lb", None, true),
            ("lb_hk", Some("longbridge_sg"), true),
            ("lb_papertrading", Some("longbridge"), true),
            ("LB_PaperTrading", Some(" Longbridge "), true),
            ("lb_papertrading", Some("longbridge_sg"), false),
            ("lb_papertrading", None, false),
            ("lb_sg", Some("longbridge"), false),
            ("lbus", Some("longbridge"), false),
        ];
        for (channel, app_id, hk) in cases {
            assert_eq!(
                super::is_hong_kong_account(channel, app_id),
                hk,
                "{channel} / {app_id:?}"
            );
        }
    }

    #[test]
    fn hk_hidden_tools_are_registered() {
        let live = super::list_tools();
        for name in super::HK_HIDDEN_TOOLS {
            assert!(
                live.iter().any(|t| t.name == *name),
                "`{name}` is withheld from Hong Kong accounts but is not a registered tool"
            );
        }
    }

    #[test]
    fn signals_are_hidden_from_hong_kong_accounts_only() {
        use longbridge::DcRegion;

        let listed = |tools: &[rmcp::model::Tool], name: &str| tools.iter().any(|t| t.name == name);
        for (label, ctx, hk) in hk_channel_cases() {
            let channel = ctx.account_channel();
            let app_id = crate::auth::jwt::app_id(&ctx.token);
            // US channels (`lbus`, `lb_us`, `us_lb_apex`) live in the US data
            // center; every other case here is an AP account.
            let region = if channel.to_ascii_lowercase().contains("us") {
                DcRegion::Us
            } else {
                DcRegion::Ap
            };
            for (endpoint, base) in [
                ("main", super::tools_main_endpoint()),
                ("v2", super::tools_v2_endpoint()),
            ] {
                let mut tools = base.to_vec();
                super::retain_visible_tools(&mut tools, region, &channel, app_id.as_deref());
                for name in ["signals", "signal_detail"] {
                    assert_eq!(
                        listed(&tools, name),
                        !hk,
                        "{label}: `{name}` listed on the {endpoint} endpoint"
                    );
                }
                assert_eq!(
                    listed(&tools, "security_facts"),
                    listed(base, "security_facts"),
                    "{label}: security_facts is unaffected on the {endpoint} endpoint"
                );
                // Nothing else is withheld by channel: the only difference from
                // the region-only filter is the two signal tools.
                let mut region_only = base.to_vec();
                super::retain_visible_tools(&mut region_only, region, "lb_sg", None);
                let expected = region_only.len() - if hk { 2 } else { 0 };
                assert_eq!(
                    tools.len(),
                    expected,
                    "{label}: {endpoint} endpoint withholds only the signal tools"
                );
            }
        }
    }

    #[test]
    fn signals_calls_are_refused_for_hong_kong_accounts_only() {
        for (label, ctx, hk) in hk_channel_cases() {
            let channel = ctx.account_channel();
            let app_id = crate::auth::jwt::app_id(&ctx.token);
            for name in ["signals", "signal_detail"] {
                assert_eq!(
                    super::is_hidden_for_account(name, &channel, app_id.as_deref()),
                    hk,
                    "{label}: `{name}` refused"
                );
            }
            for name in ["security_facts", "quote", "submit_order"] {
                assert!(
                    !super::is_hidden_for_account(name, &channel, app_id.as_deref()),
                    "{label}: `{name}` must stay callable"
                );
            }
        }
    }

    #[test]
    fn hk_account_rejection_is_terminal_with_a_no_retry_hint() {
        let (message, data) = super::hk_account_rejection("signals", "lb", None);
        assert_eq!(
            message,
            "`signals` is not available for this account. There is no alternative; do not retry.",
            "message"
        );
        let result = super::rejected_call("signals", "test", message, data);
        assert_eq!(
            result.is_error,
            Some(true),
            "rejection is an isError result"
        );
        let text = result
            .content
            .first()
            .and_then(|c| c.as_text())
            .map(|t| t.text.clone())
            .expect("rejection carries a text envelope");
        let envelope: serde_json::Value =
            serde_json::from_str(&text).expect("rejection envelope is JSON");
        assert_eq!(
            envelope["error_code"], "account_channel_restricted",
            "error code"
        );
        assert_eq!(envelope["recoverable"], "none", "not retryable");
        assert_eq!(
            envelope["data"],
            serde_json::json!({ "account_channel": "lb", "app_id": null }),
            "the refused channel is returned as structured data"
        );
        assert!(
            !text.contains("Hong Kong"),
            "the text does not assert the account's region: {text}"
        );
        let hint = envelope["hint"].as_str().expect("rejection carries a hint");
        assert!(
            hint.contains("Do not retry") && hint.contains("no other tool"),
            "hint says stop and that nothing substitutes: {hint}"
        );
        assert!(
            !hint.contains("reconnect") && !hint.contains("equivalent tool"),
            "no re-auth or substitute advice: {hint}"
        );
    }

    /// A local stand-in for the upstream gateway: counts every connection it
    /// accepts and answers each request with an empty `200`.
    async fn spawn_counting_upstream() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a local port for the fake upstream");
        let url = format!(
            "http://{}",
            listener.local_addr().expect("fake upstream has an address")
        );
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = socket.read(&mut buf).await;
                    let _ = socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                        .await;
                });
            }
        });
        (url, hits)
    }

    /// Drive `ServerHandler::call_tool` the way the HTTP transport does: a
    /// real in-process MCP session supplies the peer, and the request `Parts`
    /// carry the bearer token the auth middleware would attach. Upstream
    /// requests are redirected to `upstream` (the token must be `us_`-prefixed
    /// so its upstream is pinned to the overridable URL).
    async fn call_tool_end_to_end(
        token: String,
        name: &str,
        upstream: &str,
    ) -> rmcp::model::CallToolResult {
        use rmcp::ServerHandler;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (client, server) = tokio::io::duplex(64 * 1024);
        let serving = tokio::spawn(async move {
            rmcp::serve_server(super::Longbridge, server)
                .await
                .expect("in-process MCP session starts")
        });
        let (reader, mut writer) = tokio::io::split(client);
        let mut reader = BufReader::new(reader);
        let initialize = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"hk-test","version":"1"}
        }});
        writer
            .write_all(format!("{initialize}\n").as_bytes())
            .await
            .expect("send initialize");
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .await
            .expect("read initialize response");
        writer
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
            .await
            .expect("send initialized");
        let running = serving.await.expect("MCP session task joins");

        let mut parts = axum::http::Request::builder()
            .uri("/mcp")
            .body(())
            .expect("request builds")
            .into_parts()
            .0;
        parts
            .extensions
            .insert(crate::auth::middleware::BearerToken(token));
        let mut context = rmcp::service::RequestContext::new(
            rmcp::model::NumberOrString::Number(2),
            running.peer().clone(),
        );
        context.extensions.insert(parts);
        let request: rmcp::model::CallToolRequestParams = serde_json::from_value(
            serde_json::json!({ "name": name, "arguments": { "symbol": "AAPL.US" } }),
        )
        .expect("tool call request parses");

        let response = crate::endpoints::UPSTREAM_OVERRIDE
            .scope(
                upstream.to_string(),
                super::Longbridge.call_tool(request, context),
            )
            .await
            .expect("call_tool returns a tool result");
        match response {
            rmcp::model::CallToolResponse::Complete(result) => result,
            other => panic!("expected a completed tool result, got {other:?}"),
        }
    }

    /// End to end through `call_tool`: a Hong Kong token is refused without a
    /// single upstream connection, while the same call with a non-Hong Kong
    /// token does reach the (fake) upstream, proving the harness would see
    /// one.
    #[tokio::test]
    async fn call_tool_refuses_signals_for_hong_kong_before_any_upstream_request() {
        use std::sync::atomic::Ordering;

        if super::McpContext::http_url_override_configured() {
            eprintln!(
                "skipping call_tool_refuses_signals_for_hong_kong_before_any_upstream_request: an \
                 HTTP upstream override is set, which unpins the us_ path"
            );
            return;
        }
        let token = |payload: &str| format!("us_{}", crate::auth::jwt::test_token(payload));
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            let (upstream, hits) = spawn_counting_upstream().await;
            for (label, payload) in [
                ("ac=lb", r#"{"sub":"access_token","ac":"lb"}"#),
                ("ac=lb_hk", r#"{"sub":"access_token","ac":"lb_hk"}"#),
                ("ac=LB_HK", r#"{"sub":"access_token","ac":"LB_HK"}"#),
                ("no channel", r#"{"sub":"access_token"}"#),
                (
                    "lb_papertrading on the Hong Kong app",
                    r#"{"sub":"{\"account_channel\":\"lb_papertrading\",\"app_id\":\"longbridge\"}"}"#,
                ),
            ] {
                // The channel the token really names; "" for none, not the
                // `lb` fallback the rule applies.
                let reported = match label {
                    "ac=lb" => "lb",
                    "ac=lb_hk" => "lb_hk",
                    "ac=LB_HK" => "LB_HK",
                    "lb_papertrading on the Hong Kong app" => "lb_papertrading",
                    _ => "",
                };
                let app_id = (label == "lb_papertrading on the Hong Kong app").then_some("longbridge");
                for name in ["signals", "signal_detail"] {
                    let result = call_tool_end_to_end(token(payload), name, &upstream).await;
                    assert_eq!(result.is_error, Some(true), "{label}: `{name}` refused");
                    let text = result
                        .content
                        .first()
                        .and_then(|c| c.as_text())
                        .map(|t| t.text.clone())
                        .expect("refusal carries a text envelope");
                    let envelope: serde_json::Value =
                        serde_json::from_str(&text).expect("refusal envelope is JSON");
                    assert_eq!(
                        envelope["error_code"], "account_channel_restricted",
                        "{label}: `{name}` error code"
                    );
                    assert_eq!(envelope["recoverable"], "none", "{label}: `{name}`");
                    assert_eq!(
                        envelope["data"],
                        serde_json::json!({ "account_channel": reported, "app_id": app_id }),
                        "{label}: `{name}` reports the token's own channel and app"
                    );
                }
            }
            assert_eq!(
                hits.load(Ordering::SeqCst),
                0,
                "a refused call must not open any upstream connection"
            );

            for payload in [
                r#"{"sub":"access_token","ac":"us_lb_apex"}"#,
                // Paper trading on the Singapore app is not a Hong Kong account.
                r#"{"sub":"{\"account_channel\":\"lb_papertrading\",\"app_id\":\"longbridge_sg\"}"}"#,
            ] {
                let allowed = call_tool_end_to_end(token(payload), "signals", &upstream).await;
                let text = format!("{allowed:?}");
                assert!(
                    !text.contains("account_channel_restricted"),
                    "a non-Hong Kong token is not refused ({payload}): {text}"
                );
            }
            assert!(
                hits.load(Ordering::SeqCst) > 0,
                "an allowed call reaches the fake upstream, so the zero above is meaningful"
            );
        })
        .await
        .expect("end-to-end call_tool test timed out");
    }

    #[test]
    fn papertrading_is_requested_only_by_an_affirmative_header() {
        let header = |key: &str, value: &str| vec![(key.to_string(), value.to_string())];
        for value in ["true", "TRUE", "True", " true ", "1", " 1 "] {
            assert!(
                super::McpContext::papertrading_requested(&header("x-papertrading", value)),
                "x-papertrading: {value:?} must enable paper trading"
            );
        }
        for value in ["false", "", "0", "yes", "true-ish"] {
            assert!(
                !super::McpContext::papertrading_requested(&header("x-papertrading", value)),
                "x-papertrading: {value:?} must not enable paper trading"
            );
        }
        assert!(!super::McpContext::papertrading_requested(&[]));
        assert!(!super::McpContext::papertrading_requested(&header(
            "x-papertrading-mode",
            "true"
        )));
    }

    #[test]
    fn user_agent_chains_client_then_self() {
        let ua = ctx_with_ua(Some("claude-code/2.1.89 (cli)")).user_agent();
        assert!(ua.starts_with("claude-code/2.1.89 (cli) longbridge-mcp/"));
    }

    #[test]
    fn user_agent_falls_back_to_self_when_client_absent() {
        assert!(
            ctx_with_ua(None)
                .user_agent()
                .starts_with("longbridge-mcp/")
        );
        assert!(
            ctx_with_ua(Some("   "))
                .user_agent()
                .starts_with("longbridge-mcp/")
        );
    }

    /// End-to-end: the client produced by `create_http_client` must put the
    /// synthesized `User-Agent` (client UA + our token) on the wire as the
    /// primary value. A minimal TCP server captures the real request headers;
    /// the SDK base URL is redirected to it via `UPSTREAM_OVERRIDE` (which only
    /// takes effect on the pinned path, hence the `us_` token below).
    #[tokio::test]
    async fn upstream_request_carries_synthesized_user_agent() {
        // The `us_` token pins the upstream so `UPSTREAM_OVERRIDE` can redirect
        // it. A shell that exports an HTTP override would leave the token
        // unpinned, so skip (visibly) rather than fire at a real host.
        if super::McpContext::http_url_override_configured() {
            eprintln!(
                "skipping upstream_request_carries_synthesized_user_agent: an HTTP upstream \
                 override is set, which unpins the us_ path"
            );
            return;
        }
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let cap = Arc::clone(&captured);
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let mut data = Vec::new();
                // Accumulate until the full HTTP header block arrives (matching
                // the async spawn_capture_server pattern used in quote_cmd_tests).
                loop {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    data.extend_from_slice(&buf[..n]);
                    if data.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let req = String::from_utf8_lossy(&data);
                for line in req.lines() {
                    if line.to_ascii_lowercase().starts_with("user-agent:") {
                        *cap.lock().unwrap() = Some(line["user-agent:".len()..].trim().to_string());
                        break;
                    }
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}",
                );
            }
        });

        let mctx = super::McpContext {
            // `us_` prefix makes DcRegion::Us, so the upstream is pinned to
            // `endpoints::http_url()` — which the UPSTREAM_OVERRIDE below then
            // redirects to the local echo server. A region-less token would be
            // left to the SDK's own resolution and skip the override.
            token: "us_dummy-token".to_string(),
            language: None,
            client_user_agent: Some("claude-code/2.1.89 (cli)".to_string()),
            extra_headers: Vec::new(),
        };
        // Build the client with the SDK base URL redirected at the local server.
        // The override only has to cover construction: `HttpClientConfig`
        // snapshots the base URL, so the later send needs no scope.
        let client = crate::endpoints::UPSTREAM_OVERRIDE
            .sync_scope(format!("http://{addr}"), || mctx.create_http_client());
        let _ = client
            .request(reqwest::Method::GET, "/v1/ping")
            .response::<String>()
            .send()
            .await;

        let ua = captured
            .lock()
            .unwrap()
            .clone()
            .expect("echo server did not receive a request");
        assert!(
            ua.starts_with("claude-code/2.1.89 (cli) longbridge-mcp/"),
            "unexpected upstream User-Agent: {ua}"
        );
    }

    /// The pin decision, exhaustively. This is the regression guard for the
    /// mainland connection-refused incident: it pins the SDK only for canary and
    /// for an un-configured `us_` credential, and leaves every other case to the
    /// SDK (which is how the mainland cluster reaches `.cn`). Tested through the
    /// pure `should_pin` so it needs no `unsafe` env mutation and covers the
    /// "configured upstream suppresses the us_ pin" branch that a live env cannot.
    #[test]
    fn should_pin_covers_every_case() {
        use super::McpContext;
        // (pinned_env, override_configured, is_us) -> pinned?
        // `pinned_env` = canary or mainland (both pinned unconditionally).
        let cases = [
            // A pinned environment pins no matter what.
            ((true, false, false), true),
            ((true, true, false), true),
            ((true, true, true), true),
            // Production: only an un-configured us_ credential is pinned.
            ((false, false, true), true),
            // A configured upstream suppresses the us_ pin (regional host wins).
            ((false, true, true), false),
            // Non-us credentials on production are always left to the SDK.
            ((false, false, false), false),
            ((false, true, false), false),
        ];
        for ((pinned_env, override_configured, is_us), expected) in cases {
            assert_eq!(
                McpContext::should_pin(pinned_env, override_configured, is_us),
                expected,
                "should_pin(pinned_env={pinned_env}, override={override_configured}, us={is_us})"
            );
        }
    }

    /// End-to-end sanity through `pin_upstream`: on production (the test
    /// default), an `ap_` credential is never pinned regardless of ambient env,
    /// so a regional cluster's configured upstream is honoured. (In the mainland
    /// environment the same credential *would* be pinned to `.cn`; that path is
    /// covered by `should_pin_covers_every_case`'s `pinned_env` cases.)
    #[test]
    fn pin_upstream_defers_ap_credentials_on_production() {
        let ctx = super::McpContext {
            token: "ap_token".to_string(),
            language: None,
            client_user_agent: None,
            extra_headers: Vec::new(),
        };
        assert!(
            !ctx.pin_upstream(),
            "ap credentials on production must be left to the SDK's own upstream"
        );
    }

    #[test]
    fn skips_non_utf8_values() {
        let mut map = HeaderMap::new();
        map.insert(
            HeaderName::from_static("x-valid"),
            HeaderValue::from_static("ok"),
        );
        map.insert(
            HeaderName::from_static("x-binary"),
            HeaderValue::from_bytes(&[0x80, 0x81]).unwrap(),
        );
        let headers = collect_headers(&map, false);
        assert!(headers.iter().any(|(k, v)| k == "x-valid" && v == "ok"));
        assert!(!headers.iter().any(|(k, _)| k == "x-binary"));
    }

    #[test]
    fn public_forwards_only_the_allowlisted_headers() {
        let mut map = HeaderMap::new();
        for (name, value) in [
            ("authorization", "Bearer gw-token"),
            ("x-api-key", "key"),
            ("mcp-method", "tools/call"),
            ("mcp-protocol-version", "2026-07-28"),
            ("x-internal-route", "a"),
            ("accept-language", "zh-CN"),
            ("x-forwarded-for", "203.0.113.7"),
            ("x-request-id", "req-1"),
            ("traceparent", "00-abc-def-01"),
        ] {
            map.insert(
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            );
        }
        let mut names: Vec<String> = collect_headers(&map, true)
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "accept-language",
                "traceparent",
                "x-forwarded-for",
                "x-request-id"
            ],
            "/public must forward only its allowlist"
        );
    }

    #[test]
    fn empty_map_returns_empty() {
        assert!(collect_headers(&HeaderMap::new(), false).is_empty());
    }

    /// Read the `tools` array of one scope from `data/scopes.json`.
    fn scope_tools(key: &str) -> Vec<String> {
        let scopes: serde_json::Value =
            serde_json::from_str(include_str!("../../data/scopes.json"))
                .expect("scopes.json must be valid JSON");
        scopes["scopes"]
            .as_array()
            .expect("scopes array")
            .iter()
            .find(|s| s["key"].as_str() == Some(key))
            .and_then(|s| s["tools"].as_array())
            .unwrap_or_else(|| panic!("scope `{key}` must exist with a tools array"))
            .iter()
            .map(|t| t.as_str().expect("tool name must be a string").to_string())
            .collect()
    }

    /// The version table is the single source of truth for `/v1` and `/v2`
    /// membership. It must classify every live tool exactly once and reference
    /// only live tools, so adding or renaming a tool forces an explicit
    /// classification (and can never silently leak onto a restricted endpoint).
    #[test]
    fn endpoint_table_is_complete_and_live() {
        use std::collections::HashSet;

        let live: HashSet<String> = crate::tools::list_tools()
            .iter()
            .map(|t| t.name.to_string())
            .collect();

        let mut seen = HashSet::new();
        for (name, _) in super::TOOL_ENDPOINTS {
            assert!(
                seen.insert(*name),
                "TOOL_ENDPOINTS lists `{name}` more than once"
            );
            assert!(
                live.contains(*name),
                "TOOL_ENDPOINTS references unknown tool `{name}` (renamed or removed?)"
            );
        }

        for name in &live {
            assert!(
                seen.contains(name.as_str()),
                "live tool `{name}` is not classified in TOOL_ENDPOINTS \
                 (add it with V2 or 0)"
            );
        }
    }

    /// The restricted endpoints replace the main instructions, so they carry
    /// their own copy of how errors are reported; `/public` has no sign-in,
    /// so it never mentions re-authorizing, and it names no brand.
    #[test]
    fn restricted_endpoints_explain_the_error_envelope() {
        for text in [super::ERROR_INSTRUCTIONS, super::PUBLIC_ERROR_INSTRUCTIONS] {
            assert!(
                text.contains("error_reason") && text.contains("fix_params"),
                "{text}"
            );
        }
        assert!(
            !super::PUBLIC_ERROR_INSTRUCTIONS.contains("reauth"),
            "nothing to re-authorize on /public"
        );
        assert!(
            !super::names_brand(super::PUBLIC_ERROR_INSTRUCTIONS),
            "public error instructions"
        );
    }

    /// `/public` callers never sign in to us: the text this server writes for
    /// them names no brand, and upstream text that does is scrubbed.
    #[test]
    fn public_text_names_no_brand() {
        assert!(
            !super::names_brand(super::PUBLIC_INSTRUCTIONS),
            "public instructions"
        );
        // The no-data placeholder, e.g. valuation_comparison for a symbol
        // without coverage.
        let no_data = super::tool_error(
            "valuation_comparison",
            &super::McpError::internal_error(
                "openapi error: code=2601400: no data".to_string(),
                Some(serde_json::json!({ "openapi_error_code": super::NO_FUNDAMENTAL_DATA_CODE })),
            ),
        );
        let text = &no_data.content[0].as_text().expect("text").text;
        assert!(
            text.contains("no data of this kind"),
            "no-data hint: {text}"
        );
        assert!(!super::names_brand(text), "no-data placeholder: {text}");
        let dc = super::error_hint(&super::McpError::internal_error(
            "DcRegionRestricted: data center".to_string(),
            None,
        ))
        .expect("a data-center hint");
        assert!(!super::names_brand(dc), "data-center hint: {dc}");
    }

    #[test]
    fn scrub_brand_drops_brand_words_and_hosts() {
        let brand = super::BRAND_NAMES[0];
        let url = format!("https://openapi.{brand}.com/v1/x");
        assert_eq!(
            super::scrub_brand(&format!(
                "error sending request for url ({url}): client error"
            )),
            "error sending request for url: client error",
            "the address goes, brackets and all"
        );
        assert_eq!(
            super::scrub_brand(&format!("Reconnect {brand} to sign in")),
            "Reconnect to sign in",
            "a brand word goes"
        );
        assert_eq!(super::scrub_brand("no brand here"), "no brand here");
    }

    #[test]
    fn scrub_envelope_brand_touches_envelopes_only() {
        let envelope = super::CallToolResult::error(vec![super::ContentBlock::text(
            serde_json::json!({
                "error_code": "internal_error",
                "message": format!("error sending request for url (https://openapi.{}.com/v1/x)", super::BRAND_NAMES[0]),
                "recoverable": "backoff",
                "hint": null,
            })
            .to_string(),
        )]);
        let scrubbed = super::scrub_envelope_brand(envelope);
        let text = &scrubbed.content[0].as_text().expect("text").text;
        assert!(!super::names_brand(text), "envelope scrubbed: {text}");
        assert_eq!(scrubbed.is_error, Some(true), "still an error");
        // Tool data may name the brand (a news headline); it is not touched.
        let data = super::CallToolResult::success(vec![super::ContentBlock::text(
            r#"[{"title":"Longbridge launches a feature"}]"#,
        )]);
        let kept = super::scrub_envelope_brand(data);
        assert!(
            kept.content[0]
                .as_text()
                .expect("text")
                .text
                .contains("Longbridge"),
            "data is left alone"
        );
    }

    /// On `/public` a rejected token becomes HTTP 401, but a missing scope
    /// (`403308`, also classed `reauth`) stays a tool error like any 403.
    #[test]
    fn public_401_flag_skips_missing_scope_errors() {
        let envelope = |message: &str| -> serde_json::Value {
            let result = super::tool_error(
                "quote",
                &super::McpError::internal_error(message.to_string(), None),
            );
            serde_json::from_str(&result.content[0].as_text().expect("text content").text).unwrap()
        };
        let expired = envelope("openapi error: code=401103: token is expired");
        assert_eq!(expired["recoverable"], "reauth");
        assert!(!super::is_scope_error(&expired));
        let scope =
            envelope("openapi error: code=403308: Target API's scope is not in authorized scopes");
        assert_eq!(scope["recoverable"], "reauth");
        assert!(super::is_scope_error(&scope));
    }

    /// `/public` serves login-free callers, so its allowlist must stay within
    /// `/v2`, be read-only, never include a tool that reads or changes an
    /// account, and only include tools served by OpenAPI.
    #[test]
    fn public_allowlist_is_read_only_market_data() {
        use std::collections::HashSet;

        let public: Vec<&str> = super::public_tool_names();
        assert!(!public.is_empty());
        let v2: HashSet<&str> = super::v2_tool_names().into_iter().collect();
        for name in &public {
            assert!(
                v2.contains(name),
                "/public tool `{name}` must also be on /v2"
            );
            assert!(
                super::is_read_only_tool(name),
                "/public tool `{name}` must be annotated read-only"
            );
        }
        let public: HashSet<&str> = public.into_iter().collect();
        // Only General-scope tools: every other scope needs a signed-in user.
        let general: HashSet<String> = scope_tools("").into_iter().collect();
        for name in &public {
            assert!(
                general.contains(*name),
                "/public tool `{name}` must be in the General scope"
            );
        }
        // No tool tied to an account scope (watchlist, account.read,
        // trade.read, trade.write).
        for scope in ["watchlist", "account.read", "trade.read", "trade.write"] {
            for tool in scope_tools(scope) {
                assert!(
                    !public.contains(tool.as_str()),
                    "/public must not contain `{tool}` from scope `{scope}`"
                );
            }
        }
        // Account-bound or writing tools, independent of scope grouping.
        for tool in [
            "authenticate",
            "account_balance",
            "stock_positions",
            "fund_positions",
            "cash_flow",
            "margin_ratio",
            "short_margin",
            "estimate_max_purchase_quantity",
            "get_me",
            "risk_assessment",
            "today_orders",
            "history_orders",
            "order_detail",
            "today_executions",
            "history_executions",
            "statement_list",
            "statement_export",
            "profit_analysis",
            "ipo_subscriptions",
            "watchlist",
            "alert_list",
            "alert_add",
            "sharelist_list",
            "sharelist_create",
            "topic_create",
            "topic_create_reply",
            "screener_user_strategies",
            "quant_run",
            "submit_order",
            // Calls Frankfurter directly, not OpenAPI.
            "fx_rate",
            // US-account only; not served on `/public`.
            "etf_docs",
            "financial_report_key_metrics",
            // Routes under the order / portfolio-asset scopes upstream.
            "ipo_calendar",
            "ipo_detail",
            "ipo_listed",
            "exchange_rate",
            // Not offered on `/public`.
            "signals",
            "signal_detail",
            // Upstreams that need an account channel or a member ID, which
            // a partner token does not carry.
            "anomaly",
            "fund_analysis",
            "fund_analysis_detail",
            "fund_annual_returns",
            "fund_detail",
            "fund_filters",
            "fund_holder",
            "fund_holdings",
            "fund_hot",
            "fund_list",
            "fund_nav",
            "fund_nav_history",
            "fund_nav_range",
            "fund_performance",
            "fund_performance_comparison",
            "fund_quarterly_returns",
            "fund_stock_holdings",
            "fund_trend",
        ] {
            assert!(!public.contains(tool), "/public must not contain `{tool}`");
        }
    }

    /// `/public` serves callers who never sign in to us, so the tool
    /// definitions it lists (title, description, input and output schema)
    /// must not name our own brand.
    #[test]
    fn public_tool_definitions_carry_no_brand_name() {
        const BRANDS: [&str; 4] = ["longbridge", "longport", "长桥", "長橋"];
        let mut hits = Vec::new();
        for tool in super::tools_public_endpoint() {
            let text = serde_json::to_string(tool)
                .expect("a tool definition serializes to JSON")
                .to_lowercase();
            for brand in BRANDS {
                if text.contains(brand) {
                    hits.push(format!("{} mentions `{brand}`", tool.name));
                }
            }
        }
        assert!(
            hits.is_empty(),
            "/public tool definitions must not name the brand:\n{}",
            hits.join("\n")
        );
    }

    /// The public `/v2` allowlist must never expose trade execution, DCA
    /// automation, IPO order management, or money movement / PCI tools — the
    /// hard-exclusion set, even though `/v2` is otherwise a near-full surface.
    #[test]
    fn v2_allowlist_excludes_execution_dca_ipo_orders_and_money_movement() {
        use std::collections::HashSet;

        let allow: HashSet<&str> = super::v2_tool_names().into_iter().collect();

        // trade.write (submit/cancel/replace + DCA writes) must be fully absent.
        for tool in scope_tools("trade.write") {
            assert!(
                !allow.contains(tool.as_str()),
                "/v2 allowlist must not contain `{tool}` from scope `trade.write`"
            );
        }

        // Explicit hard-exclusion set, independent of scope grouping.
        let hard_excluded = [
            // All DCA automation.
            "dca_check",
            "dca_history",
            "dca_list",
            "dca_stats",
            "dca_create",
            "dca_pause",
            "dca_resume",
            "dca_stop",
            "dca_update",
            // Order write operations.
            "submit_order",
            "submit_multileg_order",
            "cancel_order",
            "replace_order",
            // Fund order write operations.
            "fund_submit_order",
            "fund_cancel_order",
            // IPO order management.
            "ipo_orders",
            "ipo_order_detail",
            "ipo_profit_loss",
            // Money movement / PCI.
            "deposits",
            "withdrawals",
            "deposit_detail",
            "withdrawal_detail",
            "bank_cards",
            "edda_authorizations",
            "edda_status",
            "stock_transfers_in",
            "stock_transfers_out",
            "reward_records",
            "coupons",
            "coupon_orders",
        ];
        for tool in hard_excluded {
            assert!(
                !allow.contains(tool),
                "/v2 allowlist must not contain hard-excluded tool `{tool}`"
            );
        }
    }

    #[test]
    fn dc_region_tool_lists_reference_live_tools() {
        use std::collections::HashSet;

        let live: HashSet<String> = crate::tools::list_tools()
            .iter()
            .map(|t| t.name.to_string())
            .collect();

        for name in super::US_ONLY_TOOLS.iter().chain(super::AP_ONLY_TOOLS) {
            assert!(
                live.contains(*name),
                "US_ONLY_TOOLS/AP_ONLY_TOOLS references unknown tool `{name}` (renamed or removed?)"
            );
        }
    }

    #[test]
    fn dc_region_hiding_is_symmetric_and_disjoint() {
        use longbridge::DcRegion;

        for name in super::US_ONLY_TOOLS {
            assert!(
                super::is_hidden_for_dc_region(name, DcRegion::Ap),
                "US-only tool `{name}` must be hidden for AP accounts"
            );
            assert!(
                !super::is_hidden_for_dc_region(name, DcRegion::Us),
                "US-only tool `{name}` must not be hidden for US accounts"
            );
        }
        for name in super::AP_ONLY_TOOLS {
            assert!(
                super::is_hidden_for_dc_region(name, DcRegion::Us),
                "AP-only tool `{name}` must be hidden for US accounts"
            );
            assert!(
                !super::is_hidden_for_dc_region(name, DcRegion::Ap),
                "AP-only tool `{name}` must not be hidden for AP accounts"
            );
        }
        assert!(
            super::US_ONLY_TOOLS
                .iter()
                .all(|n| !super::AP_ONLY_TOOLS.contains(n)),
            "US_ONLY_TOOLS and AP_ONLY_TOOLS must be disjoint"
        );
    }

    #[test]
    fn ap_only_asset_tools_are_hidden_for_us_accounts() {
        use longbridge::DcRegion;

        // Their endpoints are not deployed in the US data center, so a US
        // account could only ever get `code 12 internal server error`.
        for name in ["fund_positions", "margin_ratio"] {
            assert!(
                super::is_hidden_for_dc_region(name, DcRegion::Us),
                "`{name}` must be hidden for US accounts"
            );
            assert!(
                !super::is_hidden_for_dc_region(name, DcRegion::Ap),
                "`{name}` must stay visible for AP accounts"
            );
        }
        // These are routed to US endpoints instead, so both regions keep them.
        for name in [
            "account_balance",
            "stock_positions",
            "cash_flow",
            "exchange_rate",
        ] {
            for region in [DcRegion::Us, DcRegion::Ap] {
                assert!(
                    !super::is_hidden_for_dc_region(name, region),
                    "`{name}` must stay visible for {region:?} accounts"
                );
            }
        }
    }

    #[test]
    fn stock_positions_schema_shares_the_list_shape_across_regions() {
        let schema = super::output_schema_map()
            .get("stock_positions")
            .expect("stock_positions schema");
        let properties = schema
            .get("properties")
            .and_then(|p| p.as_object())
            .expect("stock_positions schema must list properties");
        for key in ["list", "us"] {
            assert!(
                properties.contains_key(key),
                "stock_positions schema must describe `{key}`"
            );
        }
        let required: Vec<_> = schema
            .get("required")
            .and_then(|r| r.as_array())
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            required,
            [serde_json::json!("list")],
            "both regions return `list`; only US adds `us`"
        );
    }

    #[test]
    fn v2_endpoint_region_filtering_hides_us_only_tools_for_ap() {
        use longbridge::DcRegion;

        // `list_tools` now applies the same region retain to the /v2 slice as to
        // the main slice. Guards against the /v2 directory endpoint regressing to
        // advertise US-DC-only tools (e.g. financial_report_key_metrics) to AP
        // accounts, which then 100%-fail upstream.
        let in_v2 = |name: &str| {
            super::tools_v2_endpoint()
                .iter()
                .any(|t| t.name.as_ref() == name)
        };

        // At least one US-only tool is v2-public, so the /v2 retain is load-bearing.
        assert!(
            super::US_ONLY_TOOLS.iter().any(|n| in_v2(n)),
            "expected a US-only tool to be v2-public (e.g. financial_report_key_metrics)"
        );
        for name in super::US_ONLY_TOOLS.iter().filter(|n| in_v2(n)) {
            assert!(
                super::is_hidden_for_dc_region(name, DcRegion::Ap),
                "US-only tool `{name}` on /v2 must be hidden for AP accounts"
            );
            assert!(
                !super::is_hidden_for_dc_region(name, DcRegion::Us),
                "US-only tool `{name}` on /v2 must stay visible for US accounts"
            );
        }
    }

    #[test]
    fn region_scoped_us_params_are_optional() {
        // A `us_*` input is region-scoped (meaningful only for US accounts). It must never be `required` — an AP-account session cannot
        // satisfy it, and the region is inferred from the account rather than
        // passed by the caller. Guards against a future region-scoped param
        // being added as required.
        for tool in crate::tools::list_tools() {
            let required: std::collections::HashSet<&str> = tool
                .input_schema
                .get("required")
                .and_then(|r| r.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default();
            let Some(props) = tool
                .input_schema
                .get("properties")
                .and_then(|p| p.as_object())
            else {
                continue;
            };
            for name in props.keys() {
                if name.starts_with("us_") {
                    assert!(
                        !required.contains(name.as_str()),
                        "tool `{}`: region-scoped param `{}` must be optional, not required",
                        tool.name,
                        name
                    );
                }
            }
        }
    }

    #[test]
    fn tool_schemas_carry_no_nonstandard_numeric_format() {
        // JSON Schema defines no numeric `format`s, so schemars-derived values
        // like `uint`/`uint64`/`int64`/`double` make strict clients log
        // `unknown format "..." ignored` on every call. Every non-standard
        // `format` must be stripped (keeping only the JSON Schema standard ones)
        // from both the input schemas exposed in `tools/list` AND the output
        // schemas exposed as resources. `list_tools()` nulls `output_schema`
        // (a jq projection can return any shape), so the output-schema contract
        // is served from `all_tools_full_cached()` instead — check both.
        // Regression: developers#1264.
        fn offending_formats(value: &serde_json::Value, out: &mut Vec<String>) {
            match value {
                serde_json::Value::Object(map) => {
                    if let Some(serde_json::Value::String(fmt)) = map.get("format")
                        && !super::STANDARD_JSON_SCHEMA_FORMATS.contains(&fmt.as_str())
                    {
                        out.push(fmt.clone());
                    }
                    for v in map.values() {
                        offending_formats(v, out);
                    }
                }
                serde_json::Value::Array(arr) => {
                    for v in arr {
                        offending_formats(v, out);
                    }
                }
                _ => {}
            }
        }

        // Input schemas as the client sees them in `tools/list`.
        for tool in crate::tools::list_tools() {
            let mut found = Vec::new();
            offending_formats(
                &serde_json::Value::Object((*tool.input_schema).clone()),
                &mut found,
            );
            assert!(
                found.is_empty(),
                "tool `{}` input schema exposes non-standard format(s) {:?}",
                tool.name,
                found
            );
        }

        // Output schemas as the client fetches them via resources.
        for tool in super::all_tools_full_cached() {
            let Some(output_schema) = &tool.output_schema else {
                continue;
            };
            let mut found = Vec::new();
            offending_formats(
                &serde_json::Value::Object((**output_schema).clone()),
                &mut found,
            );
            assert!(
                found.is_empty(),
                "tool `{}` output schema exposes non-standard format(s) {:?}",
                tool.name,
                found
            );
        }
    }

    #[test]
    fn region_branching_fundamental_output_schemas_have_no_required_fields() {
        // dividend/consensus/valuation/company branch by DC region and return a
        // US-specific field set (ai_summary, details[], intro, …). Their output
        // schema must impose no required fields — every field optional and no
        // `deny_unknown_fields` — so BOTH the generic and the US variant conform.
        // Otherwise the US structuredContent would violate the declared schema.
        // Region-branching account tools that keep required fields
        // (stock_positions, order_detail) are instead validated value-by-value
        // against their schema in `us_golden_outputs_conform_to_their_output_schemas`.
        let tools = super::all_tools_full_cached();
        for name in ["dividend", "consensus", "valuation", "company"] {
            let tool = tools
                .iter()
                .find(|t| t.name == name)
                .unwrap_or_else(|| panic!("tool `{name}` not found"));
            let schema = tool
                .output_schema
                .as_ref()
                .unwrap_or_else(|| panic!("tool `{name}` must declare an output_schema"));
            let required = schema.get("required").and_then(|r| r.as_array());
            assert!(
                required.is_none_or(|a| a.is_empty()),
                "tool `{name}`: output_schema must have no required fields so both the generic \
                 and US variants conform, got required={required:?}"
            );
        }
    }

    /// Validates `value` against the subset of JSON Schema that schemars
    /// emits for output schemas (`$ref` into `$defs`, `type`, `properties`,
    /// `required`, `items`, `additionalProperties`, `anyOf`/`oneOf`/`allOf`,
    /// `enum`, `const`), pushing one message per violation into `errors`.
    fn schema_violations(
        root: &serde_json::Value,
        schema: &serde_json::Value,
        value: &serde_json::Value,
        path: &str,
        errors: &mut Vec<String>,
    ) {
        use serde_json::Value;

        let Value::Object(schema_map) = schema else {
            if schema == &Value::Bool(false) {
                errors.push(format!("{path}: schema `false` rejects every value"));
            }
            return;
        };
        if let Some(Value::String(reference)) = schema_map.get("$ref") {
            let pointer = reference.trim_start_matches('#');
            match root.pointer(pointer) {
                Some(target) => schema_violations(root, target, value, path, errors),
                None => errors.push(format!("{path}: unresolvable $ref `{reference}`")),
            }
        }
        if let Some(types) = schema_map.get("type") {
            let allowed: Vec<&str> = match types {
                Value::String(t) => vec![t.as_str()],
                Value::Array(ts) => ts.iter().filter_map(Value::as_str).collect(),
                _ => Vec::new(),
            };
            let matches = |t: &str| match t {
                "null" => value.is_null(),
                "boolean" => value.is_boolean(),
                "string" => value.is_string(),
                "number" => value.is_number(),
                "integer" => value.is_i64() || value.is_u64(),
                "array" => value.is_array(),
                "object" => value.is_object(),
                _ => true,
            };
            if !allowed.iter().any(|t| matches(t)) {
                errors.push(format!("{path}: expected type {types}, got {value}"));
                return;
            }
        }
        if let Some(Value::Array(options)) = schema_map.get("enum")
            && !options.contains(value)
        {
            errors.push(format!("{path}: {value} is not one of {options:?}"));
        }
        if let Some(expected) = schema_map.get("const")
            && expected != value
        {
            errors.push(format!("{path}: expected const {expected}, got {value}"));
        }
        if let Some(Value::Array(all)) = schema_map.get("allOf") {
            for sub in all {
                schema_violations(root, sub, value, path, errors);
            }
        }
        for key in ["anyOf", "oneOf"] {
            if let Some(Value::Array(options)) = schema_map.get(key) {
                let any_ok = options.iter().any(|sub| {
                    let mut sub_errors = Vec::new();
                    schema_violations(root, sub, value, path, &mut sub_errors);
                    sub_errors.is_empty()
                });
                if !any_ok {
                    errors.push(format!("{path}: matches no `{key}` branch"));
                }
            }
        }
        if let Value::Object(object) = value {
            if let Some(Value::Array(required)) = schema_map.get("required") {
                for key in required.iter().filter_map(Value::as_str) {
                    if !object.contains_key(key) {
                        errors.push(format!("{path}: missing required `{key}`"));
                    }
                }
            }
            let properties = schema_map.get("properties").and_then(Value::as_object);
            for (key, field) in object {
                let field_path = format!("{path}.{key}");
                match properties.and_then(|p| p.get(key)) {
                    Some(field_schema) => {
                        schema_violations(root, field_schema, field, &field_path, errors)
                    }
                    None => {
                        if let Some(extra) = schema_map.get("additionalProperties") {
                            schema_violations(root, extra, field, &field_path, errors);
                        }
                    }
                }
            }
        }
        if let (Value::Array(items), Some(item_schema)) = (value, schema_map.get("items")) {
            for (i, item) in items.iter().enumerate() {
                schema_violations(root, item_schema, item, &format!("{path}[{i}]"), errors);
            }
        }
    }

    /// Asserts `value` — a tool's structured output — conforms to that tool's
    /// declared `output_schema`.
    pub(crate) fn assert_conforms_to_output_schema(
        tool: &str,
        label: &str,
        value: &serde_json::Value,
    ) {
        let schema = super::output_schema_map()
            .get(tool)
            .unwrap_or_else(|| panic!("tool `{tool}` must declare an output_schema"));
        let root = serde_json::Value::Object((**schema).clone());
        let mut errors = Vec::new();
        schema_violations(&root, &root, value, "$", &mut errors);
        assert!(
            errors.is_empty(),
            "{label} violates the `{tool}` output_schema:\n{}",
            errors.join("\n")
        );
    }

    #[test]
    fn us_golden_outputs_conform_to_their_output_schemas() {
        // Every US golden (the structured output a US account receives),
        // paired with the tool that returns it. Array-rooted outputs carry no
        // structuredContent, so only tools that declare an output_schema are
        // checked; stock_positions and order_detail must be among them.
        let goldens: [(&str, &[&str], &str); 6] = [
            (
                "account_balance",
                &["account_balance"],
                include_str!("support/fixtures/us_align/account_balance.expected.json"),
            ),
            (
                "stock_positions",
                &["stock_positions"],
                include_str!("support/fixtures/us_align/stock_positions.expected.json"),
            ),
            (
                "cash_flow",
                &["cash_flow"],
                include_str!("support/fixtures/us_align/cash_flow.expected.json"),
            ),
            (
                "exchange_rate",
                &["exchange_rate"],
                include_str!("support/fixtures/us_align/exchange_rate.expected.json"),
            ),
            (
                "orders",
                &["today_orders", "history_orders"],
                include_str!("support/fixtures/us_align/orders.expected.json"),
            ),
            (
                "order_detail",
                &["order_detail"],
                include_str!("support/fixtures/us_align/order_detail.expected.json"),
            ),
        ];
        let mut checked = Vec::new();
        for (golden, tools, text) in goldens {
            let value: serde_json::Value =
                serde_json::from_str(text).expect("US golden is valid JSON");
            for tool in tools {
                if super::output_schema_map().contains_key(*tool) {
                    assert_conforms_to_output_schema(
                        tool,
                        &format!("US golden `{golden}`"),
                        &value,
                    );
                    checked.push(*tool);
                }
            }
        }
        for tool in ["stock_positions", "order_detail"] {
            assert!(
                checked.contains(&tool),
                "`{tool}` US golden must be validated against its output_schema"
            );
        }
    }

    #[test]
    fn us_stock_positions_with_blank_fields_conform_to_the_output_schema() {
        use longbridge::trade::{USAssetOverview, USStockEntry};

        let src = USAssetOverview {
            stock_list: vec![USStockEntry::default()],
            ..Default::default()
        };
        let mut value =
            crate::tools::support::us_align::stock_positions(&src).expect("US positions map");
        crate::serialize::strip_trailing_zeros(&mut value);
        let json = crate::serialize::to_tool_json(&value).expect("tool JSON serializes");
        let value: serde_json::Value = serde_json::from_str(&json).expect("tool JSON parses");
        assert_conforms_to_output_schema(
            "stock_positions",
            "US positions with a blank stock entry",
            &value,
        );
    }

    #[test]
    fn schema_validator_rejects_a_golden_missing_a_required_key() {
        let schema = super::output_schema_map()
            .get("stock_positions")
            .expect("stock_positions must declare an output_schema");
        let root = serde_json::Value::Object((**schema).clone());
        let mut value: serde_json::Value =
            serde_json::from_str(include_str!("fixtures/ap/stock_positions.expected.json"))
                .expect("AP golden is valid JSON");
        let mut errors = Vec::new();
        schema_violations(&root, &root, &value, "$", &mut errors);
        assert!(errors.is_empty(), "the intact golden must pass: {errors:?}");
        value["list"][0]["stock_info"][0]
            .as_object_mut()
            .expect("the golden holds a stock_info entry")
            .remove("symbol")
            .expect("the golden stock_info entry carries symbol");
        schema_violations(&root, &root, &value, "$", &mut errors);
        assert!(
            errors
                .iter()
                .any(|e| e == "$.list[0].stock_info[0]: missing required `symbol`"),
            "dropping the required stock_info symbol must fail validation, got: {errors:?}"
        );
    }

    #[test]
    fn ap_golden_outputs_conform_to_their_output_schemas() {
        for (tool, text) in [
            (
                "stock_positions",
                include_str!("fixtures/ap/stock_positions.expected.json"),
            ),
            (
                "order_detail",
                include_str!("fixtures/ap/order_detail.expected.json"),
            ),
            (
                "risk_assessment",
                include_str!("fixtures/ap/risk_assessment.expected.json"),
            ),
        ] {
            let value: serde_json::Value =
                serde_json::from_str(text).expect("AP golden is valid JSON");
            assert_conforms_to_output_schema(tool, &format!("AP golden `{tool}`"), &value);
        }
    }

    #[test]
    fn region_account_terminology_is_standardized() {
        // Region-account terminology is standardized on "US accounts" / "AP
        // accounts". The earlier mixed forms ("US-data-center accounts",
        // "HK/CN/SG accounts") must not reappear in any tool description.
        // (A bare market list like "US/HK/CN/SG" is fine — only the
        // *-accounts* forms are checked.)
        for tool in crate::tools::list_tools() {
            let desc = tool.description.as_deref().unwrap_or_default();
            assert!(
                !desc.contains("US-data-center accounts"),
                "tool `{}`: use 'US accounts', not 'US-data-center accounts'",
                tool.name
            );
            assert!(
                !desc.contains("HK/CN/SG accounts"),
                "tool `{}`: use 'AP accounts', not 'HK/CN/SG accounts'",
                tool.name
            );
        }
    }
}

#[cfg(test)]
mod quote_cmd_tests {
    use super::{CURRENT_TOOL, McpContext};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Start a throwaway HTTP server on an ephemeral port that captures the raw
    /// bytes of the first request, replies `200`, and hands the request back over
    /// a oneshot channel. A real socket — no HTTP mocking — so the test exercises
    /// the actual SDK `HttpClient` send path and survives future refactors.
    async fn spawn_capture_server() -> (u16, tokio::sync::oneshot::Receiver<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0u8; 4096];
            let mut data = Vec::new();
            // Read until the end of the request headers.
            while !data.windows(4).any(|w| w == b"\r\n\r\n") {
                match socket.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => data.extend_from_slice(&buf[..n]),
                }
            }
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await;
            let _ = socket.flush().await;
            let _ = tx.send(String::from_utf8_lossy(&data).into_owned());
        });
        (port, rx)
    }

    /// Every upstream request built within a tool scope must carry both the
    /// synthesized `user-agent` (client UA chained with this server's token) and
    /// an `x-mcp-tool` header naming the tool, so the server can attribute the
    /// call per tool. Drives the real `create_http_client` path (which reads the
    /// `CURRENT_TOOL` task-local set by `measured_tool_call`) and sends the beacon
    /// to `GET /v1/quote/cmd` against a local server — no HTTP mocking.
    #[tokio::test]
    async fn upstream_request_carries_x_mcp_tool_and_user_agent() {
        // The `us_` token pins the upstream so `UPSTREAM_OVERRIDE` can redirect
        // it; a shell that exports an HTTP override would leave it unpinned, so
        // skip (visibly) rather than fire at a real host.
        if super::McpContext::http_url_override_configured() {
            eprintln!(
                "skipping upstream_request_carries_x_mcp_tool_and_user_agent: an HTTP upstream \
                 override is set, which unpins the us_ path"
            );
            return;
        }
        let (port, rx) = spawn_capture_server().await;

        let mctx = McpContext {
            // `us_` prefix pins the upstream to `endpoints::http_url()`, which the
            // UPSTREAM_OVERRIDE below redirects to the local capture server.
            token: "us_test-token".to_string(),
            language: None,
            client_user_agent: Some("claude-test/1.0 (cli)".to_string()),
            extra_headers: Vec::new(),
        };

        // Build the client inside a `CURRENT_TOOL` scope (as `measured_tool_call`
        // does for real tool calls), with the SDK base URL redirected at the
        // local server.
        let client = crate::endpoints::UPSTREAM_OVERRIDE
            .sync_scope(format!("http://127.0.0.1:{port}"), || {
                CURRENT_TOOL.sync_scope("depth", || mctx.create_http_client())
            });

        // Any GET through the client exercises the same header path; use an
        // arbitrary path against the local capture server.
        let _ = client
            .request(reqwest::Method::GET, "/v1/ping")
            .response::<String>()
            .send()
            .await;

        let request = tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .expect("capture server did not receive a request in time")
            .expect("capture server dropped the request");
        let lower = request.to_lowercase();

        let request_line = request.lines().next().unwrap_or_default();
        assert!(
            request_line.starts_with("GET /v1/ping"),
            "expected `GET /v1/ping`, got request line: {request_line}"
        );
        assert!(
            lower.contains("x-mcp-tool: depth"),
            "x-mcp-tool tracking header missing; request was:\n{request}"
        );
        let expected_ua = format!(
            "user-agent: claude-test/1.0 (cli) longbridge-mcp/{}",
            env!("CARGO_PKG_VERSION")
        );
        assert!(
            lower.contains(&expected_ua.to_lowercase()),
            "synthesized user-agent missing; request was:\n{request}"
        );
    }

    /// Recursively collect `.rs` files under `dir`.
    fn rs_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    out.extend(rs_files(&path));
                } else if path.extension().is_some_and(|e| e == "rs") {
                    out.push(path);
                }
            }
        }
        out
    }

    /// Guard: every quote tool must obtain its `QuoteContext` via
    /// `mctx.get_quote_context()`, never `QuoteContext::new(...)` directly, so all
    /// quote access funnels through one place. The sole sanctioned constructor call
    /// lives in `src/tools/mod.rs` (`get_quote_context`); every other file must be
    /// free of `QuoteContext::new(`.
    #[test]
    fn quote_tools_use_tracking_context_constructor() {
        // Scan all of src/ so files outside src/tools/ (e.g. a future
        // src/subscriptions.rs) are also caught.
        // Allowed construction site:
        //   - src/tools/mod.rs — defines get_quote_context (the sole constructor).
        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let allowed: std::collections::HashSet<_> = [src_dir.join("tools").join("mod.rs")].into();
        let mut offenders = Vec::new();
        for file in rs_files(&src_dir) {
            if allowed.contains(&file) {
                continue;
            }
            let src = std::fs::read_to_string(&file).unwrap();
            for (i, line) in src.lines().enumerate() {
                if line.contains("QuoteContext::new(") {
                    offenders.push(format!("{}:{}", file.display(), i + 1));
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "QuoteContext::new() is only allowed in src/tools/mod.rs \
             (get_quote_context). All other code must use \
             `mctx.get_quote_context()`. Direct constructor at:\n{}",
            offenders.join("\n")
        );
    }

    /// Guard: this crate reads only a small, deliberate allowlist of upstream
    /// env vars; the quote/trade WS URLs must be resolved by the SDK, not read
    /// back here, or the per-host ambiguity would creep back in. The allowlist
    /// (both `LONGBRIDGE_`/`LONGPORT_` spellings, matching the SDK's own
    /// resolution) is `HTTP_URL` — the override `McpContext::pin_upstream`
    /// consults so a regional `-hk`/`-us` cluster keeps its own upstream — and
    /// `REGION`, the startup environment selector read once in
    /// `main::region_env` (`cn` selects the mainland environment). Structural
    /// rather than behavioral on purpose — asserting it by setting the variables
    /// would need `unsafe` env mutation, which the crate forbids.
    #[test]
    fn upstream_urls_are_never_read_from_the_environment() {
        // Assembled from parts so this test does not match its own source.
        const PREFIXES: &[&str] = &["LONGBRIDGE", "LONGPORT"];
        const SUFFIXES: &[&str] = &["HTTP_URL", "QUOTE_WS_URL", "TRADE_WS_URL", "REGION"];
        let forbidden: Vec<String> = PREFIXES
            .iter()
            .flat_map(|prefix| {
                SUFFIXES.iter().filter_map(move |suffix| {
                    // Allowlist (see doc above): the HTTP override and the REGION
                    // selector, in both spellings the SDK honours.
                    let allowed = *suffix == "HTTP_URL" || *suffix == "REGION";
                    if allowed {
                        None
                    } else {
                        Some(format!("{prefix}_{suffix}"))
                    }
                })
            })
            .collect();
        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        // endpoints.rs names them in its module docs, as the variables it
        // deliberately does not consult.
        let allowed = src_dir.join("endpoints.rs");
        let mut offenders = Vec::new();
        for file in rs_files(&src_dir) {
            if file == allowed {
                continue;
            }
            let src = std::fs::read_to_string(&file).unwrap();
            for (i, line) in src.lines().enumerate() {
                if let Some(name) = forbidden.iter().find(|name| line.contains(name.as_str())) {
                    offenders.push(format!("{}:{} ({name})", file.display(), i + 1));
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "upstream endpoint selection must come from `crate::endpoints`, not \
             the environment. Remove these references:\n{}",
            offenders.join("\n")
        );
    }

    fn schema_contains_key(value: &serde_json::Value, key: &str) -> bool {
        match value {
            serde_json::Value::Object(map) => {
                map.contains_key(key) || map.values().any(|v| schema_contains_key(v, key))
            }
            serde_json::Value::Array(values) => values.iter().any(|v| schema_contains_key(v, key)),
            _ => false,
        }
    }

    #[test]
    fn macrodata_tools_expose_chatgpt_required_metadata() {
        for name in ["macrodata", "macrodata_indicators"] {
            let tool = super::list_tools()
                .into_iter()
                .find(|tool| tool.name == name)
                .unwrap_or_else(|| panic!("{name} tool must be registered"));
            let annotations = tool
                .annotations
                .as_ref()
                .unwrap_or_else(|| panic!("{name} must declare annotations"));

            assert_eq!(annotations.read_only_hint, Some(true));
            assert_eq!(annotations.destructive_hint, Some(false));
            assert_eq!(annotations.open_world_hint, Some(true));
            assert!(
                super::output_schema_map().contains_key(name),
                "{name} must provide an unfiltered output schema resource"
            );
        }
    }

    #[test]
    fn us_market_tools_expose_required_metadata() {
        for name in [
            "financial_statement",
            "financial_report",
            "financial_report_key_metrics",
            "profit_analysis_realized",
            "etf_docs",
            "stock_positions",
            "order_detail",
            "dividend",
            "consensus",
            "valuation",
            "company",
        ] {
            let tool = super::list_tools()
                .into_iter()
                .find(|tool| tool.name == name)
                .unwrap_or_else(|| panic!("{name} tool must be registered"));
            let annotations = tool
                .annotations
                .as_ref()
                .unwrap_or_else(|| panic!("{name} must declare annotations"));

            assert_eq!(annotations.read_only_hint, Some(true));
            assert_eq!(annotations.destructive_hint, Some(false));
            // openWorldHint follows the domain; see meta::open_world_hint_follows_the_domain.
            assert!(
                super::output_schema_map().contains_key(name),
                "{name} must provide an unfiltered output schema resource"
            );
        }
    }

    #[test]
    fn tool_descriptions_are_present_and_bounded() {
        // Descriptions are the model's main contract for each tool (the
        // outputSchema is not listed), so they must exist, but each one is
        // also paid for in every client's context window.
        const MAX_CHARS: usize = 1200;
        let offenders: Vec<String> = super::list_tools()
            .into_iter()
            .filter_map(|tool| {
                let chars = tool
                    .description
                    .as_deref()
                    .unwrap_or_default()
                    .chars()
                    .count();
                (chars == 0 || chars > MAX_CHARS).then(|| format!("{}: {chars} chars", tool.name))
            })
            .collect();
        assert!(
            offenders.is_empty(),
            "tool descriptions must be non-empty and at most {MAX_CHARS} chars:\n{}",
            offenders.join("\n")
        );
    }

    #[test]
    fn output_schema_resources_expose_full_lb_schema_documents() {
        let resources = super::output_schema_resources();
        let depth_resource = resources
            .iter()
            .find(|resource| resource.uri == "lb://tools/depth/output-schema")
            .expect("depth output schema resource must be listed");

        assert_eq!(depth_resource.name, "depth.output_schema");
        assert_eq!(
            depth_resource.mime_type.as_deref(),
            Some("application/schema+json")
        );

        let result = super::read_output_schema_resource("lb://tools/depth/output-schema")
            .expect("depth output schema resource must be readable");
        let [
            rmcp::model::ResourceContents::TextResourceContents {
                uri,
                mime_type,
                text,
                ..
            },
        ] = result.contents.as_slice()
        else {
            panic!("expected one text resource content");
        };

        assert_eq!(uri, "lb://tools/depth/output-schema");
        assert_eq!(mime_type.as_deref(), Some("application/schema+json"));
        let schema: serde_json::Value =
            serde_json::from_str(text.as_str()).expect("resource text must be JSON schema");
        assert!(
            schema_contains_key(&schema, "$schema"),
            "resource should keep full schema metadata"
        );
        assert!(
            schema_contains_key(&schema, "description"),
            "resource should keep field descriptions"
        );
        assert!(
            schema.get("properties").is_some(),
            "resource should keep validation structure"
        );
    }

    #[test]
    fn unknown_output_schema_resource_returns_not_found() {
        let err = super::read_output_schema_resource("lb://tools/not_a_tool/output-schema")
            .expect_err("unknown output schema resource must fail");

        assert_eq!(err.code, rmcp::model::ErrorCode::RESOURCE_NOT_FOUND);
    }

    #[test]
    fn server_info_declares_tools_and_resources_capabilities() {
        let info = <super::Longbridge as rmcp::ServerHandler>::get_info(&super::Longbridge);

        assert!(
            info.capabilities.tools.is_some(),
            "tool capability must remain advertised"
        );
        assert!(
            info.capabilities.resources.is_some(),
            "lb:// schema documents require the resources capability"
        );
    }

    /// Measures the speedup of the cached tool list vs. the old rebuild-on-every-call path.
    /// Also benchmarks the actual production hot path (`tools_main_endpoint().to_vec()`).
    ///
    /// Run with:
    ///   cargo test bench_list_tools_speedup -- --nocapture --ignored
    #[test]
    #[ignore]
    fn bench_list_tools_speedup() {
        use super::{Longbridge, list_tools, strip_null_from_type_arrays, tools_main_endpoint};
        use std::hint::black_box;
        use std::time::Instant;

        let n = 500u32;

        // Warm up all OnceLock caches (ROUTER → TOOLS → MAIN).
        for _ in 0..10 {
            let _ = list_tools();
            let _ = tools_main_endpoint();
        }

        // ── Production hot path: tools_main_endpoint().to_vec() ─────────────
        let start = Instant::now();
        for _ in 0..n {
            let _ = black_box(tools_main_endpoint().to_vec());
        }
        let hot_elapsed = start.elapsed();

        // ── list_tools() path: all_tools_cached().to_vec() (all 152 tools) ──
        let start = Instant::now();
        for _ in 0..n {
            let _ = black_box(list_tools());
        }
        let cached_elapsed = start.elapsed();

        // ── Rebuild path (old behaviour: build router + traverse every schema) ─
        let start = Instant::now();
        for _ in 0..n {
            let _ = black_box(
                Longbridge::tool_router()
                    .list_all()
                    .into_iter()
                    .map(|mut tool| {
                        let mut schema = serde_json::Value::Object((*tool.input_schema).clone());
                        strip_null_from_type_arrays(&mut schema);
                        if let serde_json::Value::Object(obj) = schema {
                            tool.input_schema = std::sync::Arc::new(obj);
                        }
                        tool
                    })
                    .collect::<Vec<_>>(),
            );
        }
        let rebuild_elapsed = start.elapsed();

        let hot_us = hot_elapsed.as_micros() as f64 / n as f64;
        let cached_us = cached_elapsed.as_micros() as f64 / n as f64;
        let rebuild_us = rebuild_elapsed.as_micros() as f64 / n as f64;

        eprintln!(
            "\nhot path (tools_main_endpoint): {:>8.1} µs/call  ({n} calls, {:?} total)",
            hot_us, hot_elapsed
        );
        eprintln!(
            "list_tools (all 152 tools):     {:>8.1} µs/call  ({n} calls, {:?} total)",
            cached_us, cached_elapsed
        );
        eprintln!(
            "rebuild path (old behaviour):   {:>8.1} µs/call  ({n} calls, {:?} total)",
            rebuild_us, rebuild_elapsed
        );
        eprintln!("speedup (hot vs rebuild): {:.1}×", rebuild_us / hot_us);

        assert!(
            hot_us * 5.0 < rebuild_us,
            "expected hot path ({hot_us:.1}µs) to be at least 5× faster \
             than rebuild ({rebuild_us:.1}µs)"
        );
    }
}

#[cfg(test)]
mod tool_error_tests {
    use super::{
        BACKOFF_DEFAULT, BACKOFF_MAX, BACKOFF_MIN, backoff_delay, error_hint, measured_tool_call,
        tool_error, tool_result,
    };
    use rmcp::ErrorData as McpError;
    use rmcp::model::CallToolResult;

    // Tests that capture logs from `measured_tool_call` serialize on the
    // process-global `crate::test_support::LOG_CAPTURE_LOCK` (see its docs for
    // why the callsite interest cache forces this). Shared across modules so
    // these can't race `auth::middleware`'s log-capturing test either.
    use crate::test_support::{LOG_CAPTURE_LOCK, capture_logs};

    fn text_of(result: &CallToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(|c| c.as_text().map(|t| t.text.clone()))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn tool_error_emits_a_structured_envelope() {
        let err = McpError::internal_error("upstream exploded", None);
        let result = tool_error("finance_calendar", &err);
        assert_eq!(result.is_error, Some(true));
        assert!(result.structured_content.is_none());
        let v: serde_json::Value =
            serde_json::from_str(&text_of(&result)).expect("content must be JSON");
        assert_eq!(v["message"], "upstream exploded");
        assert_eq!(v["recoverable"], "none");
        assert_eq!(v["error_code"], "internal_error");
        assert!(v["data"].is_null());
    }

    #[test]
    fn tool_error_reauth_envelope_carries_code_and_hint() {
        let err = McpError::internal_error(
            "openapi error: code=401103: token is expired".to_string(),
            None,
        );
        let result = tool_error("quote", &err);
        assert_eq!(result.is_error, Some(true));
        let v: serde_json::Value = serde_json::from_str(&text_of(&result)).unwrap();
        assert_eq!(v["recoverable"], "reauth");
        assert!(
            v["hint"]
                .as_str()
                .is_some_and(|h| h.contains("re-auth") || h.contains("reconnect"))
        );
    }

    #[test]
    fn terminal_envelope_is_the_structured_content() {
        let err = McpError::internal_error(
            "WsResponseErrorDetail { code: 301604, msg: \"no quote access\" }".to_string(),
            None,
        );
        let result = tool_error("depth", &err);
        assert_eq!(
            result.is_error,
            Some(false),
            "terminal condition must be isError:false"
        );
        let v: serde_json::Value = serde_json::from_str(&text_of(&result)).unwrap();
        assert_eq!(v["recoverable"], "none");
        assert!(
            v["note"].as_str().is_some(),
            "must carry an explanatory note"
        );
        // The envelope itself becomes `structuredContent`, matching the error
        // branch of the output contract.
        let sc = super::attach_structured("depth", false, result)
            .structured_content
            .expect("a terminal envelope must carry structuredContent");
        assert_eq!(sc["error_reason"], "no_quote_access", "{sc}");
        assert_eq!(sc["recoverable"], "none", "{sc}");
    }

    #[test]
    fn terminal_array_rooted_returns_success_without_structured_content() {
        let err = McpError::internal_error(
            "WsResponseErrorDetail { code: 301603, msg: \"no quotes\" }".to_string(),
            Some(serde_json::json!({ "openapi_error_code": 301603 })),
        );
        let result = tool_error("option_quote", &err);
        assert_eq!(result.is_error, Some(false));
        assert!(
            result.structured_content.is_none(),
            "array-rooted terminal must leave structuredContent unset"
        );
        let v: serde_json::Value = serde_json::from_str(&text_of(&result)).unwrap();
        assert_eq!(v["error_code"], 301603);
        assert_eq!(v["error_reason"], "no_quote_data");
    }

    #[test]
    fn terminal_none_ok_degrades_terminal_but_propagates_others() {
        // 301604 (no quote access) is terminal → Some(isError:false), so a tool
        // returning it via `Ok(terminal_none_ok(..))` is NOT counted as an error.
        let terminal = McpError::internal_error(
            "WsResponseErrorDetail { code: 301604, msg: \"no quote access\" }".to_string(),
            Some(serde_json::json!({ "openapi_error_code": 301604 })),
        );
        let ok = super::terminal_none_ok("option_quote", &terminal).expect("301604 must degrade");
        assert_ne!(
            ok.is_error,
            Some(true),
            "terminal degraded result must be a success"
        );
        let v: serde_json::Value = serde_json::from_str(&text_of(&ok)).unwrap();
        assert_eq!(v["error_code"], 301604);
        assert_eq!(v["error_reason"], "no_quote_access");
        assert_eq!(v["recoverable"], "none");

        // 301607 with a zero history-candlestick quota (limit:0) is also terminal.
        let zero_quota = McpError::internal_error(
            "history candlestick symbol count out of limit, requested:0/limit:0".to_string(),
            Some(serde_json::json!({
                "openapi_error_code": 301607,
                "upstream_message": "history candlestick symbol count out of limit, requested:0/limit:0"
            })),
        );
        assert!(
            super::terminal_none_ok("history_candlesticks_by_date", &zero_quota).is_some(),
            "301607 with limit:0 (no history quota) must degrade to Ok"
        );

        // But 301607 with a non-zero limit ("too many symbols") is NOT terminal —
        // it is fix_params + count-boundary retry, and must still propagate.
        let too_many = McpError::internal_error(
            "WsResponseErrorDetail { code: 301607, msg: \"requested:200/limit:100\" }".to_string(),
            Some(serde_json::json!({ "openapi_error_code": 301607 })),
        );
        assert!(
            super::terminal_none_ok("history_candlesticks_by_offset", &too_many).is_none(),
            "301607 with limit>0 must stay a real error, not be swallowed"
        );

        // A reauth error (401103) is not terminal → None; the caller must
        // propagate it as `Err` (so it stays a real, counted error).
        let reauth = McpError::internal_error(
            "token is expired".to_string(),
            Some(serde_json::json!({ "openapi_error_code": 401103 })),
        );
        assert!(
            super::terminal_none_ok("stock_positions", &reauth).is_none(),
            "non-terminal errors must not be swallowed into an Ok"
        );
    }

    #[test]
    fn envelope_message_uses_clean_upstream_message_when_present() {
        // Real errors stash a clean `upstream_message` in data (see
        // `Error::clean_message`); the envelope must surface that, not the
        // SDK's Debug-wrapped display text.
        let err = McpError::internal_error(
            "response error: 7: detail:Some(WsResponseErrorDetail { code: 301604, \
             msg: \"no quote access\" })"
                .to_string(),
            Some(serde_json::json!({
                "openapi_error_code": 301604,
                "upstream_message": "no quote access"
            })),
        );
        let result = tool_error("option_quote", &err);
        let v: serde_json::Value = serde_json::from_str(&text_of(&result)).unwrap();
        assert_eq!(
            v["message"], "no quote access",
            "envelope should use the clean upstream message, not the raw debug string"
        );
        assert!(
            v["note"]
                .as_str()
                .is_some_and(|n| n.contains("EMPTY") && n.contains("access")),
            "terminal note should stress the empty values are an access/no-data placeholder"
        );
    }

    #[test]
    fn envelope_message_falls_back_to_display_when_no_clean_message() {
        let err = McpError::internal_error("some raw failure".to_string(), None);
        let result = tool_error("quote", &err);
        let v: serde_json::Value = serde_json::from_str(&text_of(&result)).unwrap();
        assert_eq!(v["message"], "some raw failure");
    }

    #[test]
    fn news_unknown_symbol_points_at_news_search() {
        let hint_of = |tool: &str, err: &McpError| {
            let v: serde_json::Value =
                serde_json::from_str(&text_of(&tool_error(tool, err))).unwrap();
            v["hint"].as_str().unwrap_or_default().to_owned()
        };
        let upstream = McpError::internal_error(
            "openapi error: code=400: symbol not found".to_string(),
            None,
        );
        // A keyword with a space or in CJK fails `path_segment` locally with
        // "invalid symbol"; it gets the same hint.
        let local = crate::tools::support::parse::path_segment("symbol", "Tesla stock")
            .expect_err("a space is not allowed in a symbol");
        let cjk = crate::tools::support::parse::path_segment("symbol", "海南自贸区")
            .expect_err("a CJK keyword is not a symbol");
        // An empty symbol (a client asking for market-wide news) too.
        let empty = crate::tools::support::parse::path_segment("symbol", "")
            .expect_err("an empty symbol is refused");
        for err in [&upstream, &local, &cjk, &empty] {
            let hint = hint_of("news", err);
            assert!(
                hint.contains("news_search") && hint.contains("TSLA.US"),
                "news should suggest a market suffix and news_search: {hint}"
            );
        }
        assert!(
            !hint_of("quote", &upstream).contains("news_search"),
            "other tools keep the generic symbol hint"
        );
    }

    #[test]
    fn invalid_params_hint_points_at_the_input_schema() {
        let err = McpError::invalid_params("invalid period 'daily'", None);
        assert!(
            error_hint(&err).is_some_and(|h| h.contains("input schema")),
            "expected an input-schema hint"
        );
    }

    #[test]
    fn permission_errors_hint_at_reconnecting_for_full_scopes() {
        for message in [
            "403 Forbidden",
            "no permission for this endpoint",
            "missing scope: trade",
        ] {
            let err = McpError::internal_error(message.to_string(), None);
            let hint = error_hint(&err).unwrap_or_else(|| panic!("no hint for {message:?}"));
            assert!(
                hint.contains("reconnect") && hint.contains("scopes"),
                "hint for {message:?} should mention reconnecting for full scopes, got: {hint}"
            );
        }
    }

    #[test]
    fn expired_token_errors_hint_at_reauthorizing() {
        let err = McpError::internal_error("access token expired", None);
        assert!(
            error_hint(&err).is_some_and(|h| h.contains("reconnect")),
            "expected a re-authorization hint"
        );
    }

    #[test]
    fn rate_limit_errors_hint_at_backing_off() {
        for message in [
            "openapi error: code=429002: 已达到 1S 区间调用上限，请 0.4 秒后重试",
            "openapi error: code=429003: minimum interval between two calls should be 0.02 seconds",
            "rate limit of 1-second interval has been reached, please retry after: 1s",
        ] {
            let err = McpError::internal_error(message.to_string(), None);
            let hint = error_hint(&err).unwrap_or_else(|| panic!("no hint for {message:?}"));
            assert!(
                hint.contains("rate-limited"),
                "hint for {message:?} should mention rate limiting, got: {hint}"
            );
        }
    }

    #[test]
    fn dc_region_restricted_errors_hint_at_using_the_account_own_region() {
        let err = McpError::internal_error(
            "this API (/v1/us/stock-info/fin-keyfactor) is only available in the US data \
             center and is not supported for your AP-region account"
                .to_string(),
            None,
        );
        let hint = error_hint(&err).expect("expected a DC-region hint");
        assert!(
            hint.contains("data center") && hint.contains("region"),
            "unexpected hint: {hint}"
        );
    }

    #[test]
    fn no_quote_access_errors_hint_at_a_missing_subscription() {
        let err = McpError::internal_error(
            "response error: 7: detail:Some(WsResponseErrorDetail { code: 301604, msg: \
             \"no quote access\" })"
                .to_string(),
            None,
        );
        let hint = error_hint(&err).expect("expected a no-quote-access hint");
        assert!(hint.contains("subscription"), "unexpected hint: {hint}");
    }

    #[test]
    fn structured_error_code_is_preferred_over_substring_matching() {
        // A message that happens to embed "301604" in an unrelated field
        // (e.g. a trace id) must NOT get the no-quote-access hint once a
        // structured code is available and says otherwise.
        let err = McpError::internal_error(
            "openapi error: code=401103: token is expired (trace_id=301604-abc)".to_string(),
            Some(serde_json::json!({ "openapi_error_code": 401103 })),
        );
        let hint = error_hint(&err).expect("expected a hint");
        assert!(
            hint.contains("reconnect") && !hint.contains("subscription"),
            "structured code 401103 should win over the substring '301604' in the trace id, got: {hint}"
        );
    }

    #[test]
    fn structured_rate_limit_code_is_matched_even_without_matching_text() {
        let err = McpError::internal_error(
            "openapi error: unexpected rejection".to_string(),
            Some(serde_json::json!({ "openapi_error_code": 429002 })),
        );
        let hint = error_hint(&err).expect("expected a rate-limit hint from the structured code");
        assert!(hint.contains("rate-limited"), "unexpected hint: {hint}");
    }

    #[test]
    fn descriptive_text_still_hints_under_an_unenumerated_error_code() {
        // Regression test: an earlier version of error_hint() only fell back
        // to string matching when `code` was entirely absent, so any
        // structured code not in RATE_LIMIT_CODES/NO_QUOTE_ACCESS_CODE
        // silently disabled the hint even when the message text plainly
        // said "rate limit" / "no quote access".
        let rate_limited = McpError::internal_error(
            "openapi error: code=429001: rate limit exceeded".to_string(),
            Some(serde_json::json!({ "openapi_error_code": 429001 })),
        );
        let hint = error_hint(&rate_limited)
            .expect("an unenumerated rate-limit code with descriptive text must still hint");
        assert!(hint.contains("rate-limited"), "unexpected hint: {hint}");

        let no_quote_access = McpError::internal_error(
            "response error: 7: detail:Some(WsResponseErrorDetail { code: 301609, \
             msg: \"no quote access\" })"
                .to_string(),
            Some(serde_json::json!({ "openapi_error_code": 301609 })),
        );
        let hint = error_hint(&no_quote_access)
            .expect("an unenumerated no-quote-access code with descriptive text must still hint");
        assert!(hint.contains("subscription"), "unexpected hint: {hint}");
    }

    #[test]
    fn structured_dc_region_restriction_hints_without_matching_text() {
        let err = McpError::internal_error(
            "openapi error: unexpected rejection".to_string(),
            Some(serde_json::json!({
                "dc_region_restricted": { "path": "/v1/us/foo", "required": "us", "current": "ap" }
            })),
        );
        let hint = error_hint(&err).expect("expected a DC-region hint from the structured field");
        assert!(hint.contains("data center"), "unexpected hint: {hint}");
    }

    #[test]
    fn dc_region_check_runs_before_rate_limit_so_it_cannot_be_shadowed() {
        // A DC-region-restricted error always has code=None (mutually
        // exclusive with openapi_error_code on any given longbridge::Error),
        // so its message text is visible to the rate-limit check's
        // numeric-needle fallback. If the DC-region check ran second, this
        // message (which happens to contain "429002" in its path) would get
        // the wrong hint.
        let err = McpError::internal_error(
            "this API (/v1/us/429002/foo) is only available in the US data center".to_string(),
            Some(serde_json::json!({
                "dc_region_restricted": { "path": "/v1/us/429002/foo", "required": "us", "current": "ap" }
            })),
        );
        let hint = error_hint(&err).expect("expected a hint");
        assert!(
            hint.contains("data center") && !hint.contains("rate-limited"),
            "DC-region's structured signal must win even though the path contains a \
             rate-limit-looking numeric needle, got: {hint}"
        );
    }

    #[tokio::test]
    async fn rate_limited_first_attempt_is_deferred_not_counted_when_retry_is_armed() {
        let rate_limited = || async {
            Err(McpError::internal_error(
                "openapi error: code=429002: 已达到 1S 区间调用上限，请 0.4 秒后重试",
                Some(serde_json::json!({ "openapi_error_code": 429002 })),
            ))
        };
        let delay = super::BACKOFF_RETRY
            .scope(std::cell::Cell::new(None), async {
                let result = measured_tool_call("retry_probe", String::new(), rate_limited)
                    .await
                    .unwrap();
                assert_eq!(result.is_error, Some(true));
                super::BACKOFF_RETRY.with(std::cell::Cell::get)
            })
            .await;
        assert_eq!(delay, Some(std::time::Duration::from_millis(400)));

        // Outside an armed scope (writes, or the retry itself) nothing is deferred.
        let result = measured_tool_call("retry_probe", String::new(), rate_limited)
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(true));
    }

    #[test]
    fn a_retry_waits_the_suggested_delay_plus_a_random_share_of_it() {
        let delay = std::time::Duration::from_millis(400);
        let waits: std::collections::BTreeSet<_> =
            (0..50).map(|_| super::jittered(delay)).collect();
        assert!(
            waits.iter().all(|w| *w >= delay && *w <= 2 * delay),
            "between the delay and twice it: {waits:?}"
        );
        assert!(
            waits.len() > 1,
            "calls refused together come back at different times"
        );
        assert!(
            super::RATE_LIMIT_ATTEMPTS > 2 && super::RATE_LIMIT_BUDGET >= 2 * super::BACKOFF_MAX,
            "room for more than one retry within the budget"
        );
    }

    #[test]
    fn a_transport_failure_is_retryable_and_says_so() {
        let err = McpError::internal_error(
            "error sending request for url (https://openapi.longbridge.com/v1/x): client error (SendRequest)",
            None,
        );
        assert_eq!(
            super::recoverable_of(&err),
            "backoff",
            "a request with no response is transient"
        );
        assert!(
            error_hint(&err).is_some_and(|h| h.contains("retry")),
            "the hint must tell the model to retry"
        );
    }

    #[test]
    fn a_write_with_no_response_is_not_retried() {
        let err = McpError::internal_error(
            "error sending request for url (https://openapi.longbridge.com/v1/trade/order): client error (SendRequest)",
            None,
        );
        let v: serde_json::Value =
            serde_json::from_str(&text_of(&tool_error("submit_order", &err)))
                .expect("the envelope must be JSON");
        assert_eq!(
            v["recoverable"], "none",
            "an unconfirmed write must not be resent"
        );
        assert!(
            v["hint"]
                .as_str()
                .is_some_and(|h| h.contains("Do NOT resend")),
            "the hint must warn against resending: {v}"
        );
        let v: serde_json::Value = serde_json::from_str(&text_of(&tool_error("quote", &err)))
            .expect("the envelope must be JSON");
        assert_eq!(v["recoverable"], "backoff", "a read can be retried");

        let server_error = McpError::internal_error(
            "openapi error: code=500000: internal server error",
            Some(serde_json::json!({ "openapi_error_code": 500000 })),
        );
        let v: serde_json::Value =
            serde_json::from_str(&text_of(&tool_error("submit_order", &server_error)))
                .expect("the envelope must be JSON");
        assert_eq!(
            v["recoverable"], "none",
            "a 5xx on a write leaves its outcome unknown"
        );

        let rate_limited = McpError::internal_error(
            "openapi error: code=429002: rate limit",
            Some(serde_json::json!({ "openapi_error_code": 429002 })),
        );
        let v: serde_json::Value =
            serde_json::from_str(&text_of(&tool_error("submit_order", &rate_limited)))
                .expect("the envelope must be JSON");
        assert_eq!(
            v["recoverable"], "backoff",
            "a rate-limited write was refused, so it can be resent"
        );
    }

    #[test]
    fn an_unknown_symbol_names_the_covered_markets() {
        let err = McpError::internal_error(
            "openapi error: code=301600: invalid symbol",
            Some(serde_json::json!({ "openapi_error_code": 301600 })),
        );
        let hint = error_hint(&err).expect("an invalid symbol must carry a hint");
        assert!(
            hint.contains("US, HK, SH, SZ or SG") && hint.contains(".TW"),
            "{hint}"
        );
        assert_eq!(
            super::recoverable_of(&err),
            "fix_params",
            "it stays a parameter problem"
        );
    }

    #[test]
    fn too_many_query_days_hints_at_splitting_the_range() {
        let err = McpError::internal_error(
            "openapi error: code=301600: too many query days",
            Some(serde_json::json!({ "openapi_error_code": 301600 })),
        );
        let hint = error_hint(&err).expect("301600 too many query days must carry a hint");
        assert!(hint.contains("Split"), "{hint}");
    }

    #[test]
    fn missing_fundamental_data_is_a_terminal_no_data_result() {
        let err = McpError::internal_error(
            "openapi error: code=2601400: internal server error",
            Some(serde_json::json!({ "openapi_error_code": 2601400 })),
        );
        let result = tool_error("financial_statement", &err);
        assert_eq!(result.is_error, Some(false));
        let text = &result.content[0].as_text().unwrap().text;
        assert!(text.contains("no data available"), "{text}");
        assert!(!text.contains("internal server error"), "{text}");
        assert!(
            error_hint(&err).is_some_and(|h| h.contains("Retrying")),
            "2601400 needs a do-not-retry hint"
        );
    }

    #[test]
    fn exhausted_history_quota_is_not_a_fix_params_size_error() {
        let err = |msg: &str| {
            McpError::internal_error(
                format!("openapi error: code=301607: {msg}"),
                Some(serde_json::json!({ "openapi_error_code": 301607 })),
            )
        };
        let exhausted =
            err("history candlestick symbol count out of limit, requested:600/limit:600");
        assert_eq!(super::history_quota_exhausted(&exhausted), Some((600, 600)));
        assert_eq!(super::recoverable_of(&exhausted), "none");
        let hint = error_hint(&exhausted).unwrap();
        assert!(
            hint.contains("quota") && !hint.contains("fewer symbols per call"),
            "{hint}"
        );

        // A per-call size limit stays fix_params; limit:0 stays terminal.
        assert_eq!(
            super::history_quota_exhausted(&err("too many symbols in one page")),
            None
        );
        assert_eq!(
            super::history_quota_exhausted(&err("symbol count out of limit, requested:1/limit:0")),
            None
        );
    }

    #[test]
    fn region_note_names_which_variant_tools_return() {
        let us = super::region_note(longbridge::DcRegion::Us);
        assert!(
            us.contains("return the US-account shape") && us.contains("for .US symbols"),
            "US accounts are told which tools switch by account and which by symbol: {us}"
        );
        assert!(
            super::region_note(longbridge::DcRegion::Ap).contains("generic shape"),
            "AP accounts are told they get the generic shape"
        );
    }

    #[test]
    fn region_note_names_every_account_scoped_us_variant_tool() {
        // These switch on the account region alone (no symbol argument), so
        // the US note must name them rather than imply a .US-symbol switch.
        let us = super::region_note(longbridge::DcRegion::Us);
        let names: Vec<_> = super::us_account_variant_tools().collect();
        for tool in [
            "account_balance",
            "stock_positions",
            "cash_flow",
            "exchange_rate",
            "order_detail",
            "today_orders",
            "history_orders",
        ] {
            assert!(names.contains(&tool), "`{tool}` must carry the marker");
            assert!(us.contains(tool), "US note must name `{tool}`: {us}");
        }
        // Symbol-scoped variants stay out of the account list.
        for tool in [
            "dividend",
            "consensus",
            "valuation",
            "company",
            "financial_report",
        ] {
            assert!(
                !names.contains(&tool),
                "`{tool}` switches only for .US symbols and must not be listed"
            );
        }
    }

    #[test]
    fn error_code_is_never_null() {
        let upstream = McpError::internal_error(
            "x",
            Some(serde_json::json!({ "openapi_error_code": 301600 })),
        );
        assert_eq!(super::error_code_of(&upstream), serde_json::json!(301600));
        let tagged = McpError::invalid_params(
            "x",
            Some(serde_json::json!({ "error_code": "invalid_tech_values" })),
        );
        assert_eq!(
            super::error_code_of(&tagged),
            serde_json::json!("invalid_tech_values")
        );
        let plain = McpError::invalid_params("x", None);
        assert_eq!(
            super::error_code_of(&plain),
            serde_json::json!("invalid_params")
        );
        let internal = McpError::internal_error("x", None);
        assert_eq!(
            super::error_code_of(&internal),
            serde_json::json!("internal_error")
        );
    }

    #[test]
    fn error_reason_is_stable() {
        let code = |data: serde_json::Value, message: &str| {
            super::error_reason_of(
                "quote",
                &McpError::internal_error(message.to_string(), Some(data)),
            )
        };
        assert_eq!(
            code(
                serde_json::json!({ "openapi_error_code": 429002 }),
                "rate limit"
            ),
            "rate_limited",
            "a 429 is rate_limited"
        );
        assert_eq!(
            code(
                serde_json::json!({ "openapi_error_code": 301604 }),
                "no quote access"
            ),
            "no_quote_access",
            "301604 is no_quote_access"
        );
        assert_eq!(
            code(serde_json::json!({ "openapi_error_code": 403308 }), "x"),
            "scope_missing",
            "403308 is scope_missing"
        );
        assert_eq!(
            code(
                serde_json::json!({ "openapi_error_code": 13 }),
                "internal server error"
            ),
            "upstream_error",
            "an unclassified upstream code is upstream_error"
        );
        let tagged = McpError::invalid_params(
            "x",
            Some(serde_json::json!({ "error_code": "invalid_tech_values" })),
        );
        assert_eq!(
            super::error_reason_of("screener_search", &tagged),
            "invalid_params",
            "a tool's own code is classed by its MCP error kind"
        );
        assert_eq!(
            super::error_reason_of("quote", &McpError::invalid_params("x", None)),
            "invalid_params",
            "an argument error is invalid_params"
        );
        assert_eq!(
            super::error_reason_of("quote", &McpError::internal_error("x", None)),
            "internal_error",
            "a server fault with no upstream code is internal_error"
        );
    }

    #[test]
    fn every_error_reason_is_published() {
        use crate::tools::support::output_contract::ERROR_REASONS;
        let codes = [
            "dc_region_restricted",
            "account_channel_restricted",
            "papertrading_real_money_token",
            "tool_not_on_endpoint",
            "news_not_found",
            "no_quote_access",
            "jq_sandbox_busy",
            "invalid_arguments",
            "invalid_request",
            "internal_error",
        ];
        for code in codes {
            let reason = super::reason_for_code(code).expect("a known code has a reason");
            assert!(
                ERROR_REASONS.contains(&reason),
                "{reason} is not in ERROR_REASONS"
            );
        }
        for recoverable in ["reauth", "unauthorized", "backoff", "fix_params"] {
            let reason =
                super::reason_for_recoverable(recoverable).expect("an action with a cause");
            assert!(
                ERROR_REASONS.contains(&reason),
                "{reason} is not in ERROR_REASONS"
            );
        }
    }

    #[test]
    fn error_envelopes_say_whether_to_retry() {
        let envelope = |recoverable: &str| {
            rmcp::model::CallToolResult::error(vec![rmcp::model::ContentBlock::text(
                serde_json::json!({"error_code": "x", "recoverable": recoverable}).to_string(),
            )])
        };
        let retryable = |result: rmcp::model::CallToolResult| {
            let text = &result.content[0].as_text().expect("text").text;
            serde_json::from_str::<serde_json::Value>(text).expect("json")["retryable"].clone()
        };
        assert_eq!(
            retryable(super::complete_envelope(envelope("backoff"))),
            true,
            "backoff can be retried"
        );
        assert_eq!(
            retryable(super::complete_envelope(envelope("none"))),
            false,
            "none must not be retried"
        );
        let data =
            rmcp::model::CallToolResult::success(vec![rmcp::model::ContentBlock::text("[1,2]")]);
        assert_eq!(
            super::complete_envelope(data.clone()),
            data,
            "data passes through untouched"
        );
    }

    #[test]
    fn argument_errors_become_an_envelope_naming_the_parameters() {
        // Logs through `tracing`; serialize with the log-capturing tests so this
        // callsite's registration cannot race their interest-cache rebuild.
        let _lock = crate::test_support::LOG_CAPTURE_LOCK.blocking_lock();
        let raw = CallToolResult::error(vec![rmcp::model::ContentBlock::text(
            "failed to deserialize parameters: missing field `symbol`",
        )]);
        let wrapped = super::wrap_argument_error("candlesticks", raw);
        assert_eq!(wrapped.is_error, Some(true));
        let v: serde_json::Value =
            serde_json::from_str(&wrapped.content[0].as_text().unwrap().text).unwrap();
        assert_eq!(v["error_code"], "invalid_arguments");
        assert_eq!(v["recoverable"], "fix_params");
        assert!(
            v["message"]
                .as_str()
                .unwrap()
                .contains("missing field `symbol`")
        );
        let hint = v["hint"].as_str().unwrap();
        assert!(hint.contains("symbol*: string"), "{hint}");
        assert!(!hint.contains("_jq"), "{hint}");

        // Other error results pass through untouched.
        let other =
            CallToolResult::error(vec![rmcp::model::ContentBlock::text("{\"error_code\":1}")]);
        assert_eq!(
            super::wrap_argument_error("candlesticks", other.clone()),
            other
        );
    }

    #[test]
    fn single_values_for_array_parameters_are_wrapped() {
        let mut args = serde_json::json!({"symbols": "AAPL.US"})
            .as_object()
            .unwrap()
            .clone();
        super::coerce_array_arguments("quote", &mut args);
        assert_eq!(args["symbols"], serde_json::json!(["AAPL.US"]));

        let mut args = serde_json::json!({"symbols": "[\"AAPL.US\",\"700.HK\"]"})
            .as_object()
            .unwrap()
            .clone();
        super::coerce_array_arguments("quote", &mut args);
        assert_eq!(args["symbols"], serde_json::json!(["AAPL.US", "700.HK"]));

        let mut args = serde_json::json!({"symbols": "AAPL.US, MSFT.US"})
            .as_object()
            .unwrap()
            .clone();
        super::coerce_array_arguments("quote", &mut args);
        assert_eq!(
            args["symbols"],
            serde_json::json!(["AAPL.US", "MSFT.US"]),
            "a comma-separated list must become one element per symbol"
        );

        // Scalars stay scalars.
        let mut args = serde_json::json!({"symbol": "AAPL.US"})
            .as_object()
            .unwrap()
            .clone();
        super::coerce_array_arguments("candlesticks", &mut args);
        assert_eq!(args["symbol"], "AAPL.US");
    }

    #[test]
    fn region_rejection_is_an_envelope_with_the_region_hint() {
        // Logs through `tracing`; serialize with the log-capturing tests so this
        // callsite's registration cannot race their interest-cache rebuild.
        let _lock = crate::test_support::LOG_CAPTURE_LOCK.blocking_lock();
        let result = super::rejected_call(
            "profit_analysis_realized",
            "unknown",
            "Tool `profit_analysis_realized` is not available for accounts in the AP data center."
                .to_string(),
            serde_json::json!({
                "error_code": "dc_region_restricted",
                "dc_region_restricted": { "current": "AP" },
            }),
        );
        assert_eq!(result.is_error, Some(true));
        let v: serde_json::Value =
            serde_json::from_str(&result.content[0].as_text().unwrap().text).unwrap();
        assert_eq!(v["error_code"], "dc_region_restricted");
        assert_eq!(v["recoverable"], "none");
        assert!(v["hint"].as_str().unwrap().contains("data center"), "{v}");
    }

    #[test]
    fn ap_only_rejections_name_the_us_alternative() {
        use longbridge::DcRegion;

        // Logs through `tracing`; see region_rejection_is_an_envelope_with_the_region_hint.
        let _lock = crate::test_support::LOG_CAPTURE_LOCK.blocking_lock();
        for name in super::AP_ONLY_TOOLS {
            let (message, data) = super::dc_region_rejection(name, DcRegion::Us);
            let alternative = super::us_alternative_for_ap_only_tool(name);
            assert!(
                message.ends_with(alternative),
                "`{name}`: the message must spell out the alternative: {message}"
            );
            let result = super::rejected_call(name, "unknown", message, data);
            let v: serde_json::Value =
                serde_json::from_str(&result.content[0].as_text().unwrap().text).unwrap();
            assert_eq!(v["error_code"], "dc_region_restricted", "{name}: {v}");
            assert_eq!(
                v["recoverable"], "none",
                "{name}: retrying cannot help: {v}"
            );
            assert!(
                v["message"].as_str().unwrap().contains(alternative),
                "{name}: the envelope message must carry the alternative: {v}"
            );
            assert_eq!(
                v["hint"], alternative,
                "{name}: the delivered hint must be the alternative, not the generic \
                 \"use the equivalent tool\" DC-region hint: {v}"
            );
            assert!(
                v.get("alternative").is_none() && v["data"].is_null(),
                "{name}: no field is dropped in transit: {v}"
            );
        }
        let (margin, _) = super::dc_region_rejection("margin_ratio", DcRegion::Us);
        assert!(
            margin.contains("no per-symbol US equivalent")
                && margin.contains("account_balance")
                && margin.contains("us.margin_status"),
            "margin_ratio has no per-symbol US equivalent; account-level figures are in \
             account_balance's us.margin_status: {margin}"
        );
        let (operating, _) = super::dc_region_rejection("operating", DcRegion::Us);
        assert!(
            operating.contains("no US equivalent")
                && operating.contains("financial_report_key_metrics"),
            "operating has no US equivalent; key metrics are only partial: {operating}"
        );
        let (funds, _) = super::dc_region_rejection("fund_positions", DcRegion::Us);
        assert!(
            funds.contains("no US equivalent") && funds.contains("do not retry"),
            "fund_positions has no US alternative: {funds}"
        );
        let (us_only, data) = super::dc_region_rejection("etf_docs", DcRegion::Ap);
        assert!(
            us_only.ends_with("data center."),
            "US-only tools rejected for AP accounts keep the plain message: {us_only}"
        );
        let result = super::rejected_call("etf_docs", "unknown", us_only, data);
        let v: serde_json::Value =
            serde_json::from_str(&result.content[0].as_text().unwrap().text).unwrap();
        assert!(
            v["hint"].as_str().unwrap().contains("equivalent tool"),
            "US-only tools rejected for AP accounts keep the generic DC-region hint: {v}"
        );
    }

    #[test]
    fn per_tool_no_data_codes_become_placeholders_only_on_their_tool() {
        let masked = McpError::internal_error(
            "openapi error: code=2601500: internal server error",
            Some(serde_json::json!({ "openapi_error_code": 2601500 })),
        );
        // No-data on the tool whose gateway logs show "CompanySecurity not found" ...
        let result = tool_error("consensus", &masked);
        assert_eq!(result.is_error, Some(false));
        let text = &result.content[0].as_text().unwrap().text;
        assert!(text.contains("no data available"), "{text}");
        // ... but a retryable internal error everywhere else.
        let result = tool_error("valuation_comparison", &masked);
        assert_eq!(result.is_error, Some(true));

        let deleted = McpError::internal_error(
            "openapi error: code=1901107: The content does not exist or has been deleted",
            Some(serde_json::json!({ "openapi_error_code": 1901107 })),
        );
        let result = tool_error("topic_detail", &deleted);
        assert_eq!(result.is_error, Some(false));
        assert!(
            result.content[0]
                .as_text()
                .unwrap()
                .text
                .contains("deleted")
        );
    }

    #[test]
    fn date_range_too_long_is_fix_params_with_a_hint() {
        let err = McpError::internal_error(
            "openapi error: code=310010: The date range cannot exceed three years.",
            Some(serde_json::json!({ "openapi_error_code": 310010 })),
        );
        assert_eq!(super::recoverable_of(&err), "fix_params");
        assert!(
            error_hint(&err).is_some_and(|h| h.contains("3 years")),
            "310010 must hint at the 3-year cap"
        );
    }

    #[test]
    fn unregistered_tool_names_share_one_metric_label() {
        assert_eq!(
            super::tool_label("quote"),
            "quote",
            "registered names are kept"
        );
        for made_up in ["made_up_tool", "quote ", "", &"x".repeat(10_000)] {
            assert_eq!(
                super::tool_label(made_up),
                "unknown_tool",
                "client-supplied unknown names must not become new label values"
            );
        }
    }

    #[test]
    fn backoff_delay_reads_the_upstream_hint_and_clamps_it() {
        use std::time::Duration;
        for (message, expected) in [
            (
                "已达到 1S 区间调用上限，请 0.4 秒后重试",
                Duration::from_millis(400),
            ),
            (
                "已达到 1S 区间调用上限，请 1 秒后重试",
                Duration::from_secs(1),
            ),
            (
                "rate limit of 1-second interval has been reached, please retry after: 1s",
                Duration::from_secs(1),
            ),
            (
                "已達到 1s 區間調用上限，請 1 秒後重試",
                Duration::from_secs(1),
            ),
            ("请 0.05 秒后重试", BACKOFF_MIN),
            ("请 30 秒后重试", BACKOFF_MAX),
            (
                "minimum interval between two calls should be 0.02 seconds",
                BACKOFF_DEFAULT,
            ),
            ("两次调用之间的最小间隔应为 0.02 秒", BACKOFF_DEFAULT),
            ("", BACKOFF_DEFAULT),
        ] {
            assert_eq!(backoff_delay(message), expected, "{message}");
        }
    }

    #[test]
    fn a_rate_limit_code_outside_the_hardcoded_list_still_matches_via_the_429_range() {
        // No text needle matches here on purpose — this must be caught by
        // the numeric-range check on the structured code, not by string
        // matching, unlike descriptive_text_still_hints_under_an_unenumerated_error_code
        // above which covers the text-needle path for an unenumerated code.
        let err = McpError::internal_error(
            "openapi error: code=429001: too many concurrent connections".to_string(),
            Some(serde_json::json!({ "openapi_error_code": 429001 })),
        );
        let hint = error_hint(&err).expect("429xxx codes must match via the range check");
        assert!(hint.contains("rate-limited"), "unexpected hint: {hint}");
    }

    #[test]
    fn a_bare_401_substring_does_not_misfire_when_a_different_code_is_present() {
        // Same false-positive class the rate-limit/no-quote-access branches
        // were hardened against: a bare "401" can appear in an unrelated
        // field (here, a trace id) — it must not win once a different,
        // authoritative structured code is present.
        let err = McpError::internal_error(
            "openapi error: code=403308: scope not authorized (trace_id=401-abc)".to_string(),
            Some(serde_json::json!({ "openapi_error_code": 403308 })),
        );
        let hint = error_hint(&err).expect("expected a permission hint");
        assert!(
            hint.contains("scopes") && !hint.contains("access token"),
            "structured code 403308 should win over the substring '401' in the trace id (403 \
             scope hint, not the 401 token hint), got: {hint}"
        );
    }

    #[test]
    fn a_permission_code_outside_the_hardcoded_needles_still_matches_via_the_403_range() {
        let err = McpError::internal_error(
            "openapi error: code=403309: unexpected access rejection".to_string(),
            Some(serde_json::json!({ "openapi_error_code": 403309 })),
        );
        let hint = error_hint(&err).expect("403xxx codes must match via the range check");
        assert!(hint.contains("scopes"), "unexpected hint: {hint}");
    }

    #[test]
    fn a_token_code_outside_the_hardcoded_needles_still_matches_via_the_401_range() {
        let err = McpError::internal_error(
            "openapi error: code=401104: session invalid".to_string(),
            Some(serde_json::json!({ "openapi_error_code": 401104 })),
        );
        let hint = error_hint(&err).expect("401xxx codes must match via the range check");
        assert!(hint.contains("re-authorize"), "unexpected hint: {hint}");
    }

    #[test]
    fn ordinary_errors_get_no_hint() {
        let err = McpError::internal_error("order already filled", None);
        assert!(
            error_hint(&err).is_none(),
            "an error with no known remedy carries no hint"
        );
    }

    #[tokio::test]
    async fn measured_tool_call_reports_failures_as_tool_errors() {
        let _lock = LOG_CAPTURE_LOCK.lock().await;
        let result = measured_tool_call("some_tool", "test-params".to_string(), || async {
            Err(McpError::internal_error("upstream 500", None))
        })
        .await
        .expect("a failing tool must not surface as a protocol error");

        assert_eq!(result.is_error, Some(true));
        assert!(text_of(&result).contains("upstream 500"));
    }

    #[tokio::test]
    async fn measured_tool_call_passes_success_through_untouched() {
        let _lock = LOG_CAPTURE_LOCK.lock().await;
        let result = measured_tool_call("some_tool", "test-params".to_string(), || async {
            Ok(tool_result(r#"{"ok":true}"#.to_string()))
        })
        .await
        .expect("successful call");

        assert_eq!(result.is_error, Some(false));
        assert_eq!(
            result.structured_content,
            Some(serde_json::json!({"ok": true}))
        );
    }

    #[tokio::test]
    async fn measured_tool_call_logs_failures_only() {
        // The capturing subscriber has no `payload_guard`, so the
        // off-by-default `error_detail` target is NOT capped here — that cap
        // is asserted separately in `logging.rs`'s tests, against the real
        // filter stack.
        let ((), logged) = capture_logs(|| async {
            // Success logs nothing — volume for successful calls is covered
            // by the metric recorded alongside, not by a per-call log line.
            measured_tool_call("logged_ok_tool", "test-params".to_string(), || async {
                Ok(tool_result(r#"{"ok":true}"#.to_string()))
            })
            .await
            .expect("successful call");

            measured_tool_call(
                "logged_failing_tool",
                "sym=BADSTOCK".to_string(),
                || async { Err(McpError::internal_error("upstream 500", None)) },
            )
            .await
            .expect("a failing tool must not surface as a protocol error");

            measured_tool_call("logged_bad_params_tool", "sym=???".to_string(), || async {
                Err(McpError::invalid_params("bad symbol", None))
            })
            .await
            .expect("a failing tool must not surface as a protocol error");
        })
        .await;

        let lines: Vec<&str> = logged.lines().collect();
        let line_with = |needle: &str, other: &str| -> &str {
            lines
                .iter()
                .find(|l| l.contains(needle) && l.contains(other))
                .unwrap_or_else(|| panic!("no line containing {needle:?} and {other:?}: {logged}"))
        };
        fn call_id_of(line: &str) -> &str {
            line.split("call_id=")
                .nth(1)
                .and_then(|rest| rest.split_whitespace().next())
                .unwrap_or_else(|| panic!("no call_id field in line: {line}"))
        }

        assert!(
            !logged.contains("logged_ok_tool"),
            "successful call must not be logged: {logged}"
        );

        // Backend/upstream failures stay at WARN on both lines.
        let failed = line_with("logged_failing_tool", "tool call failed");
        assert!(failed.contains("WARN"), "expected WARN: {failed}");
        // Message text lives on the separate, cappable `error_detail` target
        // (see logging.rs's PAYLOAD_CAPS), not on the safe `tool call failed`
        // event itself.
        let failed_detail = line_with("logged_failing_tool", "tool call error detail");
        assert!(
            failed_detail.contains("WARN") && failed_detail.contains("upstream 500"),
            "expected WARN detail line: {failed_detail}"
        );
        assert!(
            failed_detail.contains("sym=BADSTOCK"),
            "expected the caller's input params on the detail line: {failed_detail}"
        );
        // Both of this call's lines carry the same call_id, so a reader can
        // pair them up even if another call's lines interleave.
        assert_eq!(call_id_of(failed), call_id_of(failed_detail));

        // A caller mistake (INVALID_PARAMS) is routine, not an incident — both
        // its classification and detail line are downgraded to INFO, not WARN,
        // so enabling payload logging doesn't reintroduce WARN-level noise for
        // routine typos.
        let rejected = line_with("logged_bad_params_tool", "tool call rejected");
        assert!(rejected.contains("INFO"), "expected INFO: {rejected}");
        let rejected_detail = line_with("logged_bad_params_tool", "tool call error detail");
        assert!(
            rejected_detail.contains("INFO"),
            "expected INFO detail line: {rejected_detail}"
        );
        assert!(
            rejected_detail.contains("sym=???"),
            "expected the caller's input params on the detail line: {rejected_detail}"
        );
        assert_eq!(call_id_of(rejected), call_id_of(rejected_detail));

        // Different calls get different ids.
        assert_ne!(call_id_of(failed), call_id_of(rejected));
    }

    /// An index the endpoint has no data for is not an argument error: the
    /// envelope says so and tells the model not to retry other spellings.
    #[test]
    fn index_unsupported_is_terminal_with_a_hint() {
        let err = McpError::internal_error(
            "openapi error: code=400 message=invalid counter id: IX/HK/HSI".to_string(),
            Some(serde_json::json!({ "openapi_error_code": 400 })),
        );
        assert_eq!(super::recoverable_of(&err), "none", "not fix_params");
        let hint = super::error_hint(&err).expect("an index hint");
        assert!(hint.contains("not available for an index"), "{hint}");
        // A stock's invalid counter id stays an argument error.
        let stock = McpError::internal_error(
            "openapi error: code=400 message=invalid counter id: ST/HK/99999".to_string(),
            Some(serde_json::json!({ "openapi_error_code": 400 })),
        );
        assert_eq!(
            super::recoverable_of(&stock),
            "fix_params",
            "stock stays fix_params"
        );
    }

    #[test]
    fn recoverable_of_classifies_each_action_class() {
        use super::recoverable_of;
        let cases = [
            ("openapi error: code=401103: token is expired", "reauth"),
            (
                "openapi error: code=403308: Target API's scope is not in authorized scopes",
                "reauth",
            ),
            (
                "openapi error: code=429003: minimum interval between two calls",
                "backoff",
            ),
            (
                "response error: 7: detail:Some(WsResponseErrorDetail { code: 301607, msg: \"too many symbols in one page\" })",
                "fix_params",
            ),
            (
                "response error: 7: detail:Some(WsResponseErrorDetail { code: 301604, msg: \"no quote access\" })",
                "none",
            ),
            (
                "response error: 7: detail:Some(WsResponseErrorDetail { code: 301603, msg: \"no quotes\" })",
                "none",
            ),
            ("something we have never seen code=999999", "none"),
        ];
        for (message, expected) in cases {
            let err = McpError::internal_error(message.to_string(), None);
            assert_eq!(recoverable_of(&err), expected, "message: {message:?}");
        }
        assert_eq!(
            recoverable_of(&McpError::invalid_params("bad period", None)),
            "fix_params",
            "INVALID_PARAMS must be fix_params"
        );
    }

    #[test]
    fn is_terminal_none_only_for_no_access_and_no_quotes() {
        use super::is_terminal_none;
        for msg in ["no quote access", "no quotes"] {
            let err = McpError::internal_error(
                format!("WsResponseErrorDetail {{ code: 301604, msg: \"{msg}\" }}"),
                None,
            );
            assert!(is_terminal_none(&err), "should be terminal: {msg}");
        }
        for msg in [
            "token is expired",
            "no access to trade",
            "rate limit reached",
        ] {
            let err = McpError::internal_error(msg.to_string(), None);
            assert!(!is_terminal_none(&err), "should NOT be terminal: {msg}");
        }
    }

    #[test]
    fn scope_error_hint_warns_a_plain_refresh_wont_help() {
        let err = McpError::internal_error(
            "openapi error: code=403308: Target API's scope is not in authorized scopes"
                .to_string(),
            None,
        );
        let hint = error_hint(&err).expect("expected a scope hint");
        assert!(
            hint.contains("re-authorize") && hint.contains("scope"),
            "scope hint should tell the user to re-authorize granting the scope, got: {hint}"
        );
    }

    #[test]
    fn too_many_symbols_hint_tells_caller_to_reduce_symbols() {
        let err = McpError::internal_error(
            "WsResponseErrorDetail { code: 301607, msg: \"too many symbols in one page\" }"
                .to_string(),
            None,
        );
        let hint = error_hint(&err).expect("expected a 301607 hint");
        assert!(
            hint.contains("fewer") || hint.contains("reduce"),
            "got: {hint}"
        );
    }

    #[test]
    fn zero_history_quota_hint_does_not_tell_caller_to_reduce_symbols() {
        // 301607 with limit:0 is a missing entitlement, not an oversized request.
        // Its hint must NOT tell the model to retry with fewer symbols — that
        // would pair a "reduce symbols" hint with the "no access" terminal note
        // and mislead the client.
        let err = McpError::internal_error(
            "history candlestick symbol count out of limit, requested:0/limit:0".to_string(),
            Some(serde_json::json!({
                "openapi_error_code": 301607,
                "upstream_message":
                    "history candlestick symbol count out of limit, requested:0/limit:0"
            })),
        );
        let hint = error_hint(&err).expect("expected a 301607 limit:0 hint");
        assert!(
            !hint.to_lowercase().contains("fewer"),
            "zero-quota hint must not say 'fewer symbols', got: {hint}"
        );
        assert!(
            hint.contains("quota") || hint.contains("access"),
            "zero-quota hint should name the missing quota/access, got: {hint}"
        );
    }
}

#[cfg(test)]
mod jq_catalog_tests {
    use super::*;

    #[test]
    fn jq_is_optional_on_every_public_tool_and_lookup() {
        for tool in list_tools() {
            assert_eq!(
                tool.input_schema["properties"]["_jq"]["type"], "string",
                "{}",
                tool.name
            );
            assert!(
                !tool
                    .input_schema
                    .get("required")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|fields| fields.iter().any(|field| field == "_jq"))
            );
            if let Some(schema) = &tool.output_schema {
                let branches = schema["anyOf"]
                    .as_array()
                    .expect("published schema has branches");
                assert!(
                    branches.iter().any(|branch| {
                        branch["properties"]["_outcome"]["const"] == "jq"
                            && branch["required"].as_array().is_some_and(|required| {
                                required.contains(&serde_json::json!("jq_result"))
                            })
                    }),
                    "{} must publish a jq_result branch for arbitrary _jq output",
                    tool.name
                );
            }
            assert!(
                tool.input_schema["properties"]["_jq"]["description"]
                    .as_str()
                    .is_some_and(|d| d.contains("jq")),
                "{} _jq must carry a self-contained description",
                tool.name
            );
            let lookup = Longbridge.get_tool(&tool.name).unwrap();
            assert_eq!(lookup.input_schema, tool.input_schema);
            assert_eq!(lookup.output_schema, tool.output_schema);
        }
    }
}

#[cfg(test)]
mod finish_result_tests {
    use rmcp::model::{CallToolResult, ContentBlock};
    use serde_json::json;

    fn oversized() -> CallToolResult {
        let rows: Vec<_> = (0..3000)
            .map(|i| json!({"id": i, "name": "x".repeat(20)}))
            .collect();
        CallToolResult::success(vec![ContentBlock::text(json!({"list": rows}).to_string())])
    }

    fn note(result: &CallToolResult) -> &str {
        result.content[0]
            .as_text()
            .map(|text| text.text.as_str())
            .unwrap_or_default()
    }

    /// A trimmed write result must not suggest calling the tool again (with
    /// `_jq`) to get the rest: the write already ran.
    #[test]
    fn a_trimmed_write_result_does_not_suggest_calling_again() {
        let result = super::finish_result("submit_order", oversized());
        assert!(note(&result).starts_with("[TRUNCATED"), "{}", note(&result));
        assert!(
            note(&result).contains("has already run"),
            "{}",
            note(&result)
        );
        assert!(!note(&result).contains("_jq `"), "{}", note(&result));
    }

    /// A read-only result keeps its `_jq` slice suggestion.
    #[test]
    fn a_trimmed_read_result_suggests_a_jq_slice() {
        let result = super::finish_result("quote", oversized());
        assert!(note(&result).contains("_jq `.list["), "{}", note(&result));
    }
}

#[cfg(test)]
mod tool_data_tests {
    //! The tool counts and lists published outside the code (README,
    //! `server.json`, `data/scopes.json`) drifted for several releases.
    //! These fail as soon as a tool is added without updating them.

    fn tool_names() -> Vec<String> {
        super::all_tools_full_cached()
            .iter()
            .map(|t| t.name.to_string())
            .collect()
    }

    #[test]
    fn scopes_json_lists_every_tool() {
        let scopes: serde_json::Value =
            serde_json::from_str(include_str!("../../data/scopes.json"))
                .expect("data/scopes.json must be valid JSON");
        let listed: Vec<&str> = scopes["scopes"]
            .as_array()
            .expect("scopes array")
            .iter()
            .flat_map(|s| s["tools"].as_array().into_iter().flatten())
            .filter_map(|t| t.as_str())
            .collect();
        // `authenticate` only exists on the unauthenticated `/agent` endpoint
        // and needs no scope.
        let missing: Vec<String> = tool_names()
            .into_iter()
            .filter(|t| t != "authenticate" && !listed.contains(&t.as_str()))
            .collect();
        assert!(
            missing.is_empty(),
            "add these tools to data/scopes.json: {missing:?}"
        );
    }

    #[test]
    fn published_tool_counts_match_the_code() {
        let count = tool_names().len();
        let readme = include_str!("../../README.md");
        assert!(
            readme.contains(&format!("**{count} tools**")),
            "README must say **{count} tools**"
        );
        let server: serde_json::Value = serde_json::from_str(include_str!("../../server.json"))
            .expect("server.json must be valid JSON");
        let description = server["description"]
            .as_str()
            .expect("server.json must carry a description");
        assert!(
            description.chars().count() <= 100,
            "server.json description must be at most 100 characters (MCP registry limit)"
        );
        let meta = server
            .pointer("/_meta")
            .and_then(|m| m.as_object())
            .and_then(|m| m.values().find(|v| v.get("toolCount").is_some()))
            .expect("server.json must carry toolCount");
        assert_eq!(meta["toolCount"], count, "server.json toolCount");
        let by_category: u64 = meta["toolCategories"]
            .as_object()
            .expect("toolCategories")
            .values()
            .filter_map(|v| v.as_u64())
            .sum();
        assert_eq!(
            by_category, count as u64,
            "server.json toolCategories must add up to toolCount"
        );
    }
}

#[cfg(test)]
mod structured_content_tests {
    use super::*;

    /// The schema `tools/list` publishes for `tool`.
    fn published_schema(tool: &str) -> serde_json::Value {
        let data = output_schema_map()
            .get(tool)
            .unwrap_or_else(|| panic!("{tool} publishes an output schema"));
        serde_json::Value::Object(support::output_contract::advertised(
            data,
            !is_read_only_tool(tool),
        ))
    }

    fn assert_conforms(tool: &str, structured: &serde_json::Value) {
        let schema = published_schema(tool);
        assert_eq!(
            support::output_contract::validate(structured, &schema, &schema, ""),
            Ok(()),
            "{tool}: structured content must match the published schema: {structured}"
        );
    }

    #[test]
    fn a_jq_call_without_access_gets_the_error_branch() {
        // quote(["700.HK"], _jq=...) without HK quote access: `jq::call`
        // returns the envelope unfiltered, and so must structuredContent.
        let err = McpError::internal_error(
            "WsResponseErrorDetail { code: 301604, msg: \"no quote access\" }".to_string(),
            Some(serde_json::json!({ "openapi_error_code": 301604 })),
        );
        let result = complete_envelope(tool_error("quote", &err));
        let sc = super::attach_structured("quote", true, result)
            .structured_content
            .expect("a terminal envelope carries structuredContent");
        assert!(
            sc.get("jq_result").is_none(),
            "the envelope must not be hidden under jq_result: {sc}"
        );
        assert_eq!(sc["error_reason"], "no_quote_access", "{sc}");
        assert_eq!(sc["retryable"], false, "{sc}");
        assert_conforms("quote", &sc);
    }

    #[test]
    fn a_trimmed_jq_output_keeps_its_marker_in_structured_content() {
        use support::response_limit::{RestHint, TRUNCATED, limit_with};
        // What the `_jq` worker hands back for a large filter output: a note,
        // the trimmed array, and the marker in `_meta`.
        let bars: Vec<serde_json::Value> = (0..3_000)
            .map(|i| serde_json::json!({ "timestamp": i, "close": "123.456789" }))
            .collect();
        let (trimmed, cut) = limit_with(
            CallToolResult::success(vec![ContentBlock::text(
                serde_json::Value::Array(bars).to_string(),
            )]),
            RestHint::AppendToFilter,
        );
        assert!(cut, "the output is over the limit");
        let result = finish_result("candlesticks", trimmed);
        assert!(
            support::response_limit::is_trimmed(&result),
            "finish_result keeps an already trimmed result as it is"
        );
        let sc = super::attach_structured("candlesticks", true, result)
            .structured_content
            .expect("structuredContent");
        assert!(sc["jq_result"].is_array(), "{sc}");
        assert_eq!(
            sc[TRUNCATED]["arrays"][0]["total"], 3_000,
            "the marker is machine-readable next to jq_result"
        );
        assert_conforms("candlesticks", &sc);
    }

    #[test]
    fn clipped_text_is_unvalidated_but_not_a_violation() {
        let result = finish_result(
            "quote",
            CallToolResult::success(vec![ContentBlock::text("x".repeat(50_000))]),
        );
        assert!(
            support::response_limit::is_trimmed(&result),
            "text over the limit is clipped"
        );
        let sc = super::attach_structured("quote", false, result)
            .structured_content
            .expect("structuredContent");
        assert_eq!(
            sc["schema_violation"],
            "the response was cut to fit the size limit and is no longer valid JSON",
            "the clip, not a schema mismatch, is named: {}",
            sc["schema_violation"]
        );
        assert_conforms("quote", &sc);
    }
}

#[cfg(test)]
mod output_contract_fixture_tests {
    use super::*;

    /// The expected outputs kept as fixtures, by the tool that returns them.
    /// `orders` is the shape of both order lists. The `market` fixtures are
    /// responses of the most-called public market-data tools, recorded from
    /// production (long lists shortened, news text replaced).
    const FIXTURES: &[(&str, &str)] = &[
        (
            "account_balance",
            include_str!("fixtures/ap/account_balance.expected.json"),
        ),
        (
            "cash_flow",
            include_str!("fixtures/ap/cash_flow.expected.json"),
        ),
        (
            "order_detail",
            include_str!("fixtures/ap/order_detail.expected.json"),
        ),
        (
            "today_orders",
            include_str!("fixtures/ap/orders.expected.json"),
        ),
        (
            "history_orders",
            include_str!("fixtures/ap/orders.expected.json"),
        ),
        (
            "risk_assessment",
            include_str!("fixtures/ap/risk_assessment.expected.json"),
        ),
        (
            "stock_positions",
            include_str!("fixtures/ap/stock_positions.expected.json"),
        ),
        (
            "account_balance",
            include_str!("support/fixtures/us_align/account_balance.expected.json"),
        ),
        (
            "cash_flow",
            include_str!("support/fixtures/us_align/cash_flow.expected.json"),
        ),
        (
            "exchange_rate",
            include_str!("support/fixtures/us_align/exchange_rate.expected.json"),
        ),
        (
            "order_detail",
            include_str!("support/fixtures/us_align/order_detail.expected.json"),
        ),
        (
            "today_orders",
            include_str!("support/fixtures/us_align/orders.expected.json"),
        ),
        (
            "stock_positions",
            include_str!("support/fixtures/us_align/stock_positions.expected.json"),
        ),
        (
            "coupon_orders",
            include_str!("fixtures/account/coupon_orders.expected.json"),
        ),
        (
            "coupons",
            include_str!("fixtures/account/coupons.expected.json"),
        ),
        (
            "deposits",
            include_str!("fixtures/account/deposits.expected.json"),
        ),
        (
            "edda_authorizations",
            include_str!("fixtures/account/edda_authorizations.expected.json"),
        ),
        (
            "edda_status",
            include_str!("fixtures/account/edda_status.expected.json"),
        ),
        (
            "reward_records",
            include_str!("fixtures/account/reward_records.expected.json"),
        ),
        (
            "reward_records",
            include_str!("fixtures/account/reward_records_dated.expected.json"),
        ),
        (
            "stock_transfers_out",
            include_str!("fixtures/account/stock_transfers_out.expected.json"),
        ),
        (
            "withdrawals",
            include_str!("fixtures/account/withdrawals.expected.json"),
        ),
        ("quote", include_str!("fixtures/market/quote.expected.json")),
        (
            "candlesticks",
            include_str!("fixtures/market/candlesticks.expected.json"),
        ),
        ("news", include_str!("fixtures/market/news.expected.json")),
        (
            "finance_calendar",
            include_str!("fixtures/market/finance_calendar.expected.json"),
        ),
        (
            "calc_indexes",
            include_str!("fixtures/market/calc_indexes.expected.json"),
        ),
        (
            "static_info",
            include_str!("fixtures/market/static_info.expected.json"),
        ),
        (
            "valuation",
            include_str!("fixtures/market/valuation.expected.json"),
        ),
        (
            "financial_report_latest",
            include_str!("fixtures/market/financial_report_latest.expected.json"),
        ),
        (
            "business_segments",
            include_str!("fixtures/market/business_segments.expected.json"),
        ),
        (
            "business_segments_history",
            include_str!("fixtures/market/business_segments_history.expected.json"),
        ),
        (
            "industry_valuation",
            include_str!("fixtures/market/industry_valuation.expected.json"),
        ),
        (
            "financial_statement",
            include_str!("fixtures/market/financial_statement.expected.json"),
        ),
        (
            "market_status",
            include_str!("fixtures/market/market_status.expected.json"),
        ),
        (
            "trades",
            include_str!("fixtures/market/trades.expected.json"),
        ),
        (
            "intraday",
            include_str!("fixtures/market/intraday.expected.json"),
        ),
        ("depth", include_str!("fixtures/market/depth.expected.json")),
        (
            "trading_session",
            include_str!("fixtures/market/trading_session.expected.json"),
        ),
        (
            "history_candlesticks_by_date",
            include_str!("fixtures/market/candlesticks.expected.json"),
        ),
        (
            "history_candlesticks_by_offset",
            include_str!("fixtures/market/candlesticks.expected.json"),
        ),
        (
            "constituent",
            include_str!("fixtures/market/constituent_capped.expected.json"),
        ),
    ];

    /// `constituent` publishes the markers it sets on a capped or slimmed
    /// list, with their types, so the schema cannot drift from the tool.
    #[test]
    fn constituent_schema_declares_its_cap_markers() {
        let schema = output_schema_map()
            .get("constituent")
            .expect("constituent publishes an output schema");
        let properties = schema
            .get("properties")
            .and_then(|p| p.as_object())
            .expect("constituent schema lists properties");
        let types = |key: &str| {
            let property = properties
                .get(key)
                .unwrap_or_else(|| panic!("constituent schema must describe `{key}`"));
            serde_json::to_string(&property["type"]).expect("serializes")
        };
        assert!(
            types("upstream_capped").contains("boolean"),
            "upstream_capped is a bool"
        );
        assert!(
            types("size_capped").contains("boolean"),
            "size_capped is a bool"
        );
        assert!(types("returned").contains("integer"), "returned is a count");
        assert!(
            types("row_fields").contains("array"),
            "row_fields lists fields"
        );
        assert!(
            !properties.contains_key("truncated"),
            "the old marker name is gone (it read as the generic `_truncated`)"
        );
    }

    /// Every kept expected output validates against its tool's published
    /// schema, so a schema change that would push real responses into the
    /// `unvalidated` fallback fails here first.
    #[test]
    fn fixtures_match_their_tools_output_schema() {
        let schemas = output_schema_map();
        let mut problems = Vec::new();
        for (tool, fixture) in FIXTURES {
            let schema = schemas
                .get(*tool)
                .unwrap_or_else(|| panic!("{tool} publishes no output schema"));
            let value: serde_json::Value =
                serde_json::from_str(fixture).expect("fixture is valid JSON");
            let (_, violation) = support::output_contract::structured(schema, value, false);
            if let Some(violation) = violation {
                problems.push(format!("{tool}: {violation}"));
            }
        }
        assert!(
            problems.is_empty(),
            "fixtures fail their schema:\n{}",
            problems.join("\n")
        );
    }
}

#[cfg(test)]
mod write_result_contract_tests {
    use serde_json::json;

    use super::*;

    /// A representative executed result of each write tool (and `now`), as
    /// the tool builds it, by tool name.
    fn executed_results() -> Vec<(&'static str, serde_json::Value)> {
        vec![
            (
                "cancel_order",
                json!({"dry_run": false, "order_id": "1269569447752900608", "status": "cancelled", "is_attached": false}),
            ),
            (
                "replace_order",
                json!({"dry_run": false, "order_id": "1269569447752900608", "status": "replaced"}),
            ),
            (
                "grid_cancel",
                json!({"dry_run": false, "order_id": "1029", "status": "cancelled"}),
            ),
            (
                "grid_replace",
                json!({"dry_run": false, "order_id": "1029", "status": "replaced"}),
            ),
            (
                "grid_suspend",
                json!({"dry_run": false, "order_id": "1029", "status": "suspended"}),
            ),
            (
                "grid_restart",
                json!({"dry_run": false, "order_id": "1029", "status": "restarted"}),
            ),
            (
                "dca_pause",
                json!({"dry_run": false, "plan_id": "2051", "status": "Suspended"}),
            ),
            (
                "dca_resume",
                json!({"dry_run": false, "plan_id": "2051", "status": "Active"}),
            ),
            (
                "dca_stop",
                json!({"dry_run": false, "plan_id": "2051", "status": "Finished"}),
            ),
            (
                "alert_add",
                json!({"dry_run": false, "symbol": "700.HK", "condition": "price_rise", "price": "500", "frequency": "once", "status": "added"}),
            ),
            (
                "alert_add",
                json!({"dry_run": false, "alert_id": "88123", "symbol": "700.HK", "condition": "price_rise", "price": "500", "frequency": "once", "status": "added"}),
            ),
            (
                "alert_delete",
                json!({"dry_run": false, "alert_id": "88123", "status": "deleted"}),
            ),
            (
                "sharelist_add",
                json!({"id": "4711", "symbols": ["AAPL.US", "700.HK"], "status": "added"}),
            ),
            (
                "sharelist_remove",
                json!({"id": "4711", "symbols": ["AAPL.US"], "status": "removed"}),
            ),
            (
                "sharelist_sort",
                json!({"id": "4711", "symbols": ["700.HK", "AAPL.US"], "status": "sorted"}),
            ),
            (
                "sharelist_delete",
                json!({"id": "4711", "status": "deleted"}),
            ),
            ("now", json!({"now": "2025-01-15T08:30:00Z"})),
        ]
    }

    #[test]
    fn executed_write_results_match_their_output_schema() {
        let schemas = output_schema_map();
        for (tool, value) in executed_results() {
            let schema = schemas
                .get(tool)
                .unwrap_or_else(|| panic!("{tool} publishes no output schema"));
            let (_, violation) = support::output_contract::structured(schema, value, false);
            assert!(violation.is_none(), "{tool}: {violation:?}");
        }
    }

    fn arguments(value: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
        value
            .as_object()
            .expect("test arguments are an object")
            .clone()
    }

    #[test]
    fn older_parameter_names_go_through_the_same_checks() {
        let mut args = arguments(json!({"size": 5000, "market": "us"}));
        let clamps = prepare_arguments("screener_search", &mut args).expect("a size is clamped");
        assert_eq!(
            serde_json::Value::Object(args),
            json!({"page_size": 100, "market": "US"}),
            "size becomes page_size, is clamped to its maximum, and the market is normalized"
        );
        assert_eq!(
            clamps
                .iter()
                .map(support::arg_bounds::Clamp::to_json)
                .collect::<Vec<_>>(),
            vec![
                json!({"param": "page_size", "requested": 5000, "used": 100, "passed_as": "size"})
            ],
            "the clamp is reported under the current name, with the name the caller used"
        );
        let mut args = arguments(json!({"size": 5000, "page_size": 10}));
        prepare_arguments("screener_search", &mut args).expect("within bounds");
        assert_eq!(
            serde_json::Value::Object(args),
            json!({"page_size": 10}),
            "the current name wins over an older duplicate"
        );
    }

    #[test]
    fn clamps_are_reported_in_the_result_meta() {
        let clamp = support::arg_bounds::Clamp {
            param: "count".into(),
            requested: json!(0),
            used: json!(1),
            passed_as: None,
        };
        let result = report_clamps(
            CallToolResult::success(vec![ContentBlock::text("[]")]),
            &[clamp],
        );
        assert_eq!(
            result
                .meta
                .as_ref()
                .and_then(|meta| meta.get(CLAMPED))
                .cloned(),
            Some(json!([{"param": "count", "requested": 0, "used": 1}])),
            "_meta.clamped lists each clamp"
        );
        let untouched = report_clamps(CallToolResult::success(vec![]), &[]);
        assert!(untouched.meta.is_none(), "no clamp, no _meta");
    }

    fn texts(result: &CallToolResult) -> Vec<String> {
        result
            .content
            .iter()
            .filter_map(|content| content.as_text())
            .map(|text| text.text.clone())
            .collect()
    }

    #[test]
    fn meta_about_left_out_rows_is_repeated_after_the_data() {
        let clamp = support::arg_bounds::Clamp {
            param: "page_size".into(),
            requested: json!("5000"),
            used: json!(100),
            passed_as: Some("size".into()),
        };
        let result = note_meta(report_clamps(
            CallToolResult::success(vec![ContentBlock::text("[1]")]),
            &[clamp],
        ));
        let blocks = texts(&result);
        assert_eq!(blocks.len(), 2, "the data, then a note: {blocks:?}");
        assert_eq!(blocks[0], "[1]", "the first block is still the data");
        assert!(
            blocks[1].contains("page_size (passed as size) was 5000 and ran as 100"),
            "the note names the old name and has no quotes: {}",
            blocks[1]
        );

        let mut paged = CallToolResult::success(vec![ContentBlock::text("[1]")]);
        paged
            .meta
            .get_or_insert_with(rmcp::model::MetaObject::default)
            .insert(
                "page".into(),
                json!({"page": 1, "page_size": 50, "total": 120, "has_more": true}),
            );
        let note = texts(&note_meta(paged))[1].clone();
        assert!(
            note.contains("page 1") && note.contains("of 120") && note.contains("page=2"),
            "{note}"
        );

        let plain = note_meta(CallToolResult::success(vec![ContentBlock::text("[1]")]));
        assert_eq!(plain.content.len(), 1, "nothing left out, no note");
    }

    #[test]
    fn a_clamp_on_a_trimmed_result_joins_the_truncation_note() {
        let big = format!(
            "[{}]",
            vec!["\"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\""; 2_000].join(",")
        );
        let (trimmed, cut) =
            support::response_limit::limit(CallToolResult::success(vec![ContentBlock::text(big)]));
        assert!(cut, "the result is over the limit");
        let clamp = support::arg_bounds::Clamp {
            param: "count".into(),
            requested: json!(5000),
            used: json!(1000),
            passed_as: None,
        };
        let result = note_meta(report_clamps(trimmed, &[clamp]));
        let blocks = texts(&result);
        assert_eq!(
            blocks.len(),
            2,
            "still a note block and a data block: {blocks:?}"
        );
        assert!(
            blocks[0].starts_with("[TRUNCATED") && blocks[0].contains("count was 5000"),
            "the truncation note stays first and carries the clamp: {}",
            blocks[0]
        );
        assert!(
            serde_json::from_str::<serde_json::Value>(&blocks[1]).is_ok(),
            "the data block stays plain JSON"
        );
        assert!(
            support::response_limit::is_trimmed(&result),
            "it still reads as a trimmed result"
        );
    }

    #[test]
    fn error_envelopes_get_no_note() {
        let mut envelope = CallToolResult::success(vec![ContentBlock::text(
            r#"{"error_code":301604,"recoverable":"none"}"#,
        )]);
        envelope.structured_content = Some(json!({"_outcome": "error"}));
        let clamp = support::arg_bounds::Clamp {
            param: "count".into(),
            requested: json!(5000),
            used: json!(1000),
            passed_as: None,
        };
        let result = note_meta(report_clamps(envelope, &[clamp]));
        assert_eq!(
            result.content.len(),
            1,
            "nothing ran, so nothing was left out"
        );
    }

    /// A client sends a value under a name the schema no longer lists as a
    /// string (it cannot know the type). Found against production with Claude
    /// Code: `deposits {"size": 5}` failed with `invalid type: string "5",
    /// expected u32` once `size` became `page_size`.
    #[test]
    fn an_older_name_sent_as_a_string_still_deserializes() {
        for (size, expected) in [("5", 5), ("50", 20)] {
            let mut args = arguments(json!({ "size": size }));
            prepare_arguments("deposits", &mut args).expect("the call is prepared");
            assert_eq!(args["page_size"], json!(expected), "{args:?}");
            let param: atm::DepositParam = serde_json::from_value(serde_json::Value::Object(args))
                .expect("the prepared arguments deserialize");
            assert_eq!(param.page_size, Some(expected));
        }
    }

    #[test]
    fn a_clamp_reports_the_name_the_caller_used() {
        let mut args = arguments(json!({"size": 5000}));
        let clamps = prepare_arguments("screener_search", &mut args).expect("a size is clamped");
        assert_eq!(
            clamps.first().and_then(|clamp| clamp.passed_as.as_deref()),
            Some("size"),
            "the caller passed the size as size"
        );
        let mut args = arguments(json!({"page_size": 5000}));
        let clamps = prepare_arguments("screener_search", &mut args).expect("a size is clamped");
        assert_eq!(
            clamps.first().and_then(|clamp| clamp.passed_as.clone()),
            None
        );
    }

    #[test]
    fn refusals_before_routing_carry_retryable_and_error_reason() {
        let envelope = |result: CallToolResult| -> serde_json::Value {
            let text = result
                .content
                .first()
                .and_then(|content| content.as_text())
                .map(|text| text.text.clone())
                .expect("a refusal carries a text envelope");
            serde_json::from_str(&text).expect("the envelope is JSON")
        };
        let rejected = envelope(rejected_call(
            "submit_order",
            "unknown",
            "not here".to_string(),
            json!({"error_code": "tool_not_on_endpoint"}),
        ));
        let mut args = arguments(json!({"symbols": vec!["A.US"; 1000]}));
        let bound = prepare_arguments("quote", &mut args).expect_err("too many symbols");
        let bound = envelope(complete_envelope(tool_error("quote", &bound)));
        for (label, envelope) in [("rejected_call", rejected), ("bounds", bound)] {
            assert_eq!(
                envelope["retryable"],
                json!(false),
                "{label}: retryable is set: {envelope}"
            );
            assert!(
                envelope["error_reason"].is_string(),
                "{label}: error_reason is set: {envelope}"
            );
        }
    }

    #[tokio::test]
    async fn now_text_is_the_bare_timestamp_and_structured_content_wraps_it() {
        let result = Longbridge.now().await.expect("now never fails");
        let text = result
            .content
            .first()
            .and_then(|content| content.as_text())
            .map(|text| text.text.clone())
            .expect("now answers with text");
        assert!(
            time::OffsetDateTime::parse(&text, &time::format_description::well_known::Rfc3339)
                .is_ok(),
            "the text is a bare RFC3339 timestamp: {text}"
        );
        let result = attach_structured("now", false, result);
        assert_eq!(
            result.structured_content,
            Some(json!({ "_outcome": "data", "now": text })),
            "structuredContent carries the timestamp as {{now}}"
        );
    }

    #[test]
    fn grid_and_order_results_need_an_order_id() {
        let schemas = output_schema_map();
        for tool in ["cancel_order", "grid_cancel"] {
            let schema = schemas.get(tool).expect("schema");
            let (_, violation) = support::output_contract::structured(
                schema,
                json!({"dry_run": false, "status": "cancelled"}),
                false,
            );
            assert!(violation.is_some(), "{tool}: order_id is required");
        }
    }
}
