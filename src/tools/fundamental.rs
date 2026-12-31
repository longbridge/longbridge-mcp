use longbridge::fundamental::types::{
    FinancialStatementKind, ValuationComparisonItem, ValuationComparisonResponse,
};
use longbridge::quote::CalcIndex;
use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use rmcp::schemars::JsonSchema;
use rmcp::serde::Deserialize;
use serde_json::Value;

use crate::error::LogSafe;
use crate::metrics::record_enrichment_failure;
use crate::serialize::{convert_unix_paths, round_decimals};
use crate::tools::McpContext;
use crate::tools::quote::calc_index_rows;
use crate::tools::support::exchange_time::{localize_result, localize_tool_output};
use crate::tools::support::fundamental_labels;
use crate::tools::support::http_client::{
    http_get_tool, http_get_tool_dropping, http_get_tool_unix, http_get_tool_unix_dropping,
    http_get_tool_unix_rounding, http_get_value, value_result,
};
use crate::tools::support::tolerant::{tolerant_i64, tolerant_option_bool, tolerant_option_usize};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SymbolParam {
    /// Security symbol, e.g. "700.HK".
    pub symbol: String,
}

/// Report periods the financial statement endpoints take, most used first:
/// `af` annual, `qf` every quarter, `saf` semi-annual, `q1`/`q2`/`q3` that
/// quarter of each year. The upstream matches them exactly (lowercase).
pub const REPORT_VALUES: &[&str] = &["af", "qf", "saf", "q1", "q2", "q3"];

/// The [`REPORT_VALUES`] of endpoints without the single-quarter filters
/// (`financial_report_snapshot`, `business_segments_history`).
pub const REPORT_WITHOUT_QUARTER_VALUES: &[&str] = REPORT_VALUES.split_at(3).0;

/// A `report` period checked against [`REPORT_VALUES`], lowercased. Upstream
/// answers any other value (`annual`, `quarterly`, …) with an empty list that
/// reads as "no data", so it is refused here with the accepted values.
fn report_period(name: &str, raw: Option<&str>, default: &str) -> Result<String, McpError> {
    let value = raw
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(default)
        .to_ascii_lowercase();
    if REPORT_VALUES.contains(&value.as_str()) {
        Ok(value)
    } else {
        Err(McpError::invalid_params(
            format!(
                "invalid {name}: {value:?}, expected one of: {} (af annual, saf semi-annual, qf every quarter, q1/q2/q3 that quarter)",
                REPORT_VALUES.join(", ")
            ),
            None,
        ))
    }
}

/// Statement kinds [`normalize_report_kind`] accepts: income statement,
/// balance sheet, cash flow, or all three.
pub const STATEMENT_KIND_VALUES: &[&str] = &["IS", "BS", "CF", "ALL"];

/// The [`STATEMENT_KIND_VALUES`] [`parse_statement_kind`] accepts: one
/// statement per call, no `ALL`.
pub const SINGLE_STATEMENT_KIND_VALUES: &[&str] = STATEMENT_KIND_VALUES.split_at(3).0;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FinancialReportParam {
    /// Security symbol, e.g. "AAPL.US"
    pub symbol: String,
    /// Statement kind, case-insensitive: `IS` income statement, `BS` balance sheet, `CF` cash flow, `ALL` all three.
    #[schemars(extend("enum" = STATEMENT_KIND_VALUES, "default" = "ALL"))]
    pub kind: Option<String>,
    /// Report period: `af` annual, `qf` every quarter, `saf` semi-annual, `q1`/`q2`/`q3` that quarter of each year. Quarterly values are single-quarter, not year-to-date.
    // Published as `report_type` before the parameter dictionary.
    #[serde(alias = "report_type")]
    #[schemars(extend("enum" = REPORT_VALUES))]
    pub report_period: Option<String>,
    /// Number of periods per line item, newest first. Defaults to 8; the
    /// upstream returns up to ~46, too many to fit one tool result.
    #[serde(default, deserialize_with = "tolerant_option_usize")]
    #[schemars(extend("default" = 8))]
    pub periods: Option<usize>,
}

/// Periods per line item `financial_report` returns when `periods` is omitted.
const DEFAULT_REPORT_PERIODS: usize = 8;

/// Keep the newest `periods` entries of every line item's `values` series in
/// a `financial_report` response (the series are newest first).
fn limit_report_periods(value: &mut serde_json::Value, periods: usize) {
    let Some(list) = value
        .get_mut("list")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };
    for statement in list.values_mut() {
        let indicators = statement
            .get_mut("indicators")
            .and_then(serde_json::Value::as_array_mut);
        for indicator in indicators.into_iter().flatten() {
            let accounts = indicator
                .get_mut("accounts")
                .and_then(serde_json::Value::as_array_mut);
            for account in accounts.into_iter().flatten() {
                if let Some(values) = account
                    .get_mut("values")
                    .and_then(serde_json::Value::as_array_mut)
                {
                    values.truncate(periods);
                }
            }
        }
    }
}

pub async fn financial_report(
    mctx: &crate::tools::McpContext,
    p: FinancialReportParam,
) -> Result<CallToolResult, McpError> {
    if p.kind.is_none()
        && crate::tools::support::us_market::is_us_fundamental(mctx, &p.symbol).await
    {
        let ctx = longbridge::fundamental::FundamentalContext::new(mctx.create_config());
        // Same report-vocabulary bug as financial_statement and
        // financial_report_key_metrics: raw verification data shows
        // report="annual" returns a handful of periods that mix FY/Q1/H1
        // labels rather than annual-only, and "quarterly" returns an empty
        // list — both symptoms match the other two US fundamental endpoints
        // silently ignoring an invalid report value. Defaulting to "af" for
        // consistency; not independently re-confirmed against this specific
        // endpoint in this pass (the raw dump only tried annual/quarterly).
        let report = report_period("report_period", p.report_period.as_deref(), "af")?;
        let result = ctx
            .us_financial_overview(p.symbol, report)
            .await
            .map_err(crate::error::Error::longbridge)?;
        return crate::tools::tool_json(&result);
    }
    let client = mctx.create_http_client();
    // The upstream only knows IS/BS/CF/ALL and answers any other value
    // (including lowercase "cf") with an empty list the model reads as "no
    // data". Normalise the case and reject the rest, as financial_statement does.
    let kind = normalize_report_kind(p.kind.as_deref())?;
    let mut params: Vec<(&str, &str)> =
        vec![("symbol", p.symbol.as_str()), ("kind", kind.as_str())];
    let report = p
        .report_period
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(|value| report_period("report_period", Some(value), "af"))
        .transpose()?;
    if let Some(report) = report.as_deref() {
        params.push(("report", report));
    }
    let raw = http_get_tool(&client, "/v1/quote/financial-reports", &params).await?;
    let json = raw
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.clone())
        .unwrap_or_default();
    let mut value: serde_json::Value =
        serde_json::from_str(&json).map_err(crate::error::Error::Serialize)?;
    // Per-indicator app scaffolding: `entry` (tips/entries with light_icon/
    // dark_icon/router nav URLs) and the constant `periods` nav array.
    crate::serialize::drop_keys(&mut value, &["entry", "periods"]);
    // `yoy` growth figures carry ~14 fractional digits (e.g.
    // "19.04333000476588"); cap at 6 dp.
    crate::serialize::round_decimals(&mut value, 6);
    // Ratio-only metrics have an empty `yoy`, and each account carries empty
    // short_title/tip/industry_ranking/ranking_code/ratio display fields.
    crate::serialize::strip_empty_strings(&mut value);
    limit_report_periods(
        &mut value,
        p.periods.unwrap_or(DEFAULT_REPORT_PERIODS).max(1),
    );
    crate::tools::tool_json(&value)
}

/// Pull one half of `institution_rating`'s response out of a sub-request,
/// turning a failure into a JSON `null` plus a warning that names the cause.
fn rating_part(label: &str, result: Result<CallToolResult, McpError>) -> (String, Option<String>) {
    match result {
        Ok(part) => {
            let text = part
                .content
                .first()
                .and_then(|c| c.as_text())
                .map(|t| t.text.clone())
                .unwrap_or_else(|| "null".to_string());
            (text, None)
        }
        Err(e) => (
            "null".to_string(),
            Some(format!("{label} is unavailable: {}", e.message)),
        ),
    }
}

/// The two institution-rating endpoints share a `counter_id` and, fired
/// concurrently, can both trip the upstream per-second rate limit ("1S 区间调用
/// 上限"). On a backoff-class error, wait once and retry so a transient limit
/// doesn't fail the whole call. Any other error is returned unchanged.
async fn get_with_backoff(
    client: &longbridge::httpclient::HttpClient,
    path: &str,
    params: &[(&str, &str)],
) -> Result<CallToolResult, McpError> {
    match http_get_tool(client, path, params).await {
        Err(e) if crate::tools::is_backoff(&e) => {
            tokio::time::sleep(std::time::Duration::from_millis(700)).await;
            http_get_tool(client, path, params).await
        }
        other => other,
    }
}

/// `instratings.evaluate` re-encodes `analyst.evaluate`'s rating counts with
/// renamed keys (strong_buy=buy, buy=over) and strictly less detail (no
/// `total`/`no_opinion`/dates), so it is a lossy duplicate — drop it. Keep the
/// rest of `instratings` (recommend/target/change are unique). `ccy_symbol` is
/// a display glyph.
fn trim_institution_rating(value: &mut serde_json::Value) {
    if let Some(inst) = value.get_mut("instratings").and_then(|v| v.as_object_mut()) {
        inst.remove("evaluate");
        inst.remove("ccy_symbol");
    }
    // `instratings.target`/`change` arrive with ~20 fractional digits
    // ("662.22667109829671694968"); prices here never need more than 3.
    crate::serialize::round_decimals(value, 3);
    // An open-ended window comes back as end_date "0" (not a unix time);
    // make it null so it is not read as 1970-01-01.
    for block in ["evaluate", "target"] {
        if let Some(end) = value
            .get_mut("analyst")
            .and_then(|a| a.get_mut(block))
            .and_then(|b| b.get_mut("end_date"))
            && end.as_str() == Some("0")
        {
            *end = serde_json::Value::Null;
        }
    }
}

pub async fn institution_rating(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let params = [("symbol", p.symbol.as_str())];

    // Two independent upstream calls. Run them concurrently, and let one
    // failure degrade the response instead of discarding the half that worked.
    // Each retries once on a rate-limit (they share a counter_id and can both
    // trip the per-second limit when fired together).
    let (analyst, instratings) = tokio::join!(
        get_with_backoff(&client, "/v1/quote/institution-rating-latest", &params),
        get_with_backoff(&client, "/v1/quote/institution-ratings", &params),
    );

    // Nothing to report if neither half came back — surface the first cause.
    if let (Err(e), Err(_)) = (&analyst, &instratings) {
        return Err(e.clone());
    }

    let (analyst_text, analyst_warning) = rating_part("analyst", analyst);
    let (instratings_text, instratings_warning) = rating_part("instratings", instratings);
    let warnings: Vec<String> = [analyst_warning, instratings_warning]
        .into_iter()
        .flatten()
        .collect();

    let combined = if warnings.is_empty() {
        format!(r#"{{"analyst":{analyst_text},"instratings":{instratings_text}}}"#)
    } else {
        let warnings_json =
            serde_json::to_string(&warnings).map_err(crate::error::Error::Serialize)?;
        format!(
            r#"{{"analyst":{analyst_text},"instratings":{instratings_text},"warnings":{warnings_json}}}"#
        )
    };

    let mut value: serde_json::Value =
        serde_json::from_str(&combined).map_err(crate::error::Error::Serialize)?;
    convert_unix_paths(
        &mut value,
        &[
            "analyst.evaluate.start_date",
            "analyst.evaluate.end_date",
            "analyst.target.start_date",
            "analyst.target.end_date",
        ],
    );
    trim_institution_rating(&mut value);
    let out = serde_json::to_string(&value).map_err(crate::error::Error::Serialize)?;
    Ok(crate::tools::tool_result(out))
}

/// Trim an institution_rating_detail response.
///
/// - `target.list[].date` is kept: it is the *local* rating date, while the
///   row's `timestamp` is UTC — they differ by a calendar day for HK/CN/JP rows
///   (e.g. `timestamp` 2026-09-04T16:00:00Z is the 2026-09-05 local date), so
///   the date is NOT reliably derivable from the timestamp without the exchange
///   timezone.
/// - The `avg_target`/`min_target`/`max_target` prices arrive with up to ~21
///   fractional digits, and `target.prediction_accuracy` with ~18; capping the
///   whole document at 6 dp removes that bogus precision (clean prices like the
///   3 dp `price` and the 4 dp `data_percent` are left untouched).
fn trim_institution_rating_detail(value: &mut serde_json::Value) {
    crate::serialize::round_decimals(value, 6);
}

pub async fn institution_rating_detail(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let raw = http_get_tool_unix(
        &client,
        "/v1/quote/institution-ratings/detail",
        &[("symbol", p.symbol.as_str())],
        &["target.list.*.timestamp"],
    )
    .await?;
    let json = raw
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.clone())
        .unwrap_or_default();
    let mut value: serde_json::Value =
        serde_json::from_str(&json).map_err(crate::error::Error::Serialize)?;
    trim_institution_rating_detail(&mut value);
    crate::tools::tool_json(&value)
}

pub async fn dividend(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    if crate::tools::support::us_market::is_us_fundamental(mctx, &p.symbol).await {
        let ctx = longbridge::fundamental::FundamentalContext::new(mctx.create_config());
        const PCT_KEYS: &[&str] = &["dividend_yield", "dividend_yield_ttm"];
        // `company-dividends` covers ETFs as well as operating companies, and
        // returns a superset of what the ETF-only `etf-dividend-info` endpoint
        // reports (same TTM figures and fiscal-year rows, plus payout ratios and
        // the individual payout events), so there is no ETF branch here.
        let result = ctx
            .us_company_dividends(p.symbol)
            .await
            .map_err(crate::error::Error::longbridge)?;
        let mut value = serde_json::to_value(&result).map_err(crate::error::Error::Serialize)?;
        crate::tools::support::us_normalize::normalize_pct_fields(&mut value, PCT_KEYS);
        return crate::tools::tool_json(&value);
    }
    let client = mctx.create_http_client();
    // Each row's `symbol` echoes the queried security, and `dividend_summary` is
    // an always-empty `{title:"", desc:""}` object (verified across HK and US
    // histories back to the 1980s).
    http_get_tool_dropping(
        &client,
        "/v1/quote/dividends",
        &[("symbol", p.symbol.as_str())],
        &["symbol", "dividend_summary"],
    )
    .await
}

pub async fn dividend_detail(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    // Each row's `symbol` is empty (the query already fixes the security).
    http_get_tool_dropping(
        &client,
        "/v1/quote/dividends/details",
        &[("symbol", p.symbol.as_str())],
        &["symbol"],
    )
    .await
}

pub async fn forecast_eps(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    http_get_tool_unix(
        &client,
        "/v1/quote/forecast-eps",
        &[("symbol", p.symbol.as_str())],
        &["items.*.forecast_start_date", "items.*.forecast_end_date"],
    )
    .await
}

/// Hoist the per-metric `name`/`description` (identical across every period) out
/// of `list[].details[]` into a single top-level `legend` keyed by `key`, and
/// drop empty-string fields (unreleased periods carry empty
/// actual/comp_value/comp_desc/comp). Restructures the non-US consensus shape
/// `{list:[{..., details:[{key,name,description,actual,estimate,...}]}]}`.
fn hoist_consensus_legend(value: &mut serde_json::Value) {
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    let Some(list) = obj.get_mut("list").and_then(|v| v.as_array_mut()) else {
        return;
    };
    let mut legend = serde_json::Map::new();
    for period in list.iter_mut() {
        let Some(details) = period.get_mut("details").and_then(|v| v.as_array_mut()) else {
            continue;
        };
        for detail in details.iter_mut() {
            let Some(dobj) = detail.as_object_mut() else {
                continue;
            };
            if let Some(key) = dobj.get("key").and_then(|v| v.as_str()).map(str::to_owned) {
                let is_empty =
                    |v: &serde_json::Value| v.is_null() || v.as_str().is_some_and(str::is_empty);
                // Fill from the first NON-empty occurrence across periods; an
                // empty label must not be stored (it would shadow a later real
                // one and leave the metric name-less).
                let name = dobj.get("name").cloned().filter(|v| !is_empty(v));
                let desc = dobj.get("description").cloned().filter(|v| !is_empty(v));
                if name.is_some() || desc.is_some() {
                    let entry = legend
                        .entry(key)
                        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
                    if let Some(entry) = entry.as_object_mut() {
                        if let Some(name) = name {
                            entry.entry("name").or_insert(name);
                        }
                        if let Some(desc) = desc {
                            entry.entry("description").or_insert(desc);
                        }
                    }
                }
            }
            dobj.remove("name");
            dobj.remove("description");
            dobj.retain(|_, v| !matches!(v, serde_json::Value::String(s) if s.is_empty()));
        }
    }
    obj.insert("legend".to_string(), serde_json::Value::Object(legend));
}

pub async fn consensus(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    if crate::tools::support::us_market::is_us_fundamental(mctx, &p.symbol).await {
        let ctx = longbridge::fundamental::FundamentalContext::new(mctx.create_config());
        // Same report-vocabulary bug as the other US fundamental endpoints:
        // report="annual" silently returns an empty result (confirmed live —
        // ai_summary populated but currency/report/list/opt_reports all
        // empty). The raw verification dump's real call used report="af"
        // and got a full 5-period list, whose own opt_reports field
        // ["qf","af"] confirms af/qf are the only valid values.
        let result = ctx
            .us_analyst_consensus(p.symbol, "af")
            .await
            .map_err(crate::error::Error::longbridge)?;
        let mut value = serde_json::to_value(&result).map_err(crate::error::Error::Serialize)?;
        crate::tools::support::us_normalize::fix_valuation_value(&mut value);
        return crate::tools::tool_json(&value);
    }
    let client = mctx.create_http_client();
    let raw = http_get_tool(
        &client,
        "/v1/quote/financial-consensus-detail",
        &[("symbol", p.symbol.as_str())],
    )
    .await?;
    let json = raw
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.clone())
        .unwrap_or_default();
    let mut value: serde_json::Value =
        serde_json::from_str(&json).map_err(crate::error::Error::Serialize)?;
    hoist_consensus_legend(&mut value);
    crate::tools::tool_json(&value)
}

pub async fn valuation(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    if crate::tools::support::us_market::is_us_fundamental(mctx, &p.symbol).await {
        let ctx = longbridge::fundamental::FundamentalContext::new(mctx.create_config());
        let result = ctx
            .us_valuation_overview(p.symbol.clone())
            .await
            .map_err(crate::error::Error::longbridge)?;
        let mut value = serde_json::to_value(&result).map_err(crate::error::Error::Serialize)?;
        crate::tools::support::us_normalize::fix_valuation_value(&mut value);
        localize_tool_output("valuation", &mut value, Some(&p.symbol));
        return crate::tools::tool_json(&value);
    }
    let client = mctx.create_http_client();
    let raw = http_get_tool_unix(
        &client,
        "/v1/quote/valuation",
        &[
            ("symbol", p.symbol.as_str()),
            ("indicator", "pe"),
            ("range", "1"),
        ],
        &["metrics.pe.list.*.timestamp"],
    )
    .await?;
    let json = raw
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.clone())
        .unwrap_or_default();
    let mut value: serde_json::Value =
        serde_json::from_str(&json).map_err(crate::error::Error::Serialize)?;
    // The `desc` summary wraps emphasised numbers in `<strong>` markup.
    crate::serialize::strip_html_tags_in_field(&mut value, "desc");
    localize_tool_output("valuation", &mut value, Some(&p.symbol));
    crate::tools::tool_json(&value)
}

pub async fn valuation_history(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    // ~90% of this response is chart scaffolding: `symbols` (a re-keyed dup of
    // `stocks`), `layouts` (distribution-histogram buckets), `aichat_data`
    // (chatbot routing), per-metric `circle`/`part` (plot coords), and
    // `ai_summary` (a dup of `overview.metrics.*.desc`).
    let raw = http_get_tool_unix_dropping(
        &client,
        "/v1/quote/valuation/detail",
        &[("symbol", p.symbol.as_str())],
        &["history.metrics.pe.list.*.timestamp"],
        &[
            "symbols",
            "layouts",
            "aichat_data",
            "circle",
            "part",
            "ai_summary",
        ],
    )
    .await?;
    let json = raw
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.clone())
        .unwrap_or_default();
    let mut value: serde_json::Value =
        serde_json::from_str(&json).map_err(crate::error::Error::Serialize)?;
    // The `stocks` map's market_cap figures are padded to four decimals (e.g.
    // "135261759885.5400"); strip the trailing zeros (lossless). The `peers`
    // rows carry empty `ticker`/`growth` strings; drop them. The `desc`
    // summaries wrap emphasised numbers in `<strong>` markup; strip it.
    crate::serialize::strip_trailing_zeros(&mut value);
    crate::serialize::strip_empty_strings(&mut value);
    crate::serialize::strip_html_tags_in_field(&mut value, "desc");
    localize_tool_output("valuation_history", &mut value, Some(&p.symbol));
    crate::tools::tool_json(&value)
}

pub async fn industry_valuation(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let mut value = http_get_value(
        &client,
        "/v1/quote/industry-valuation-comparison",
        &[("symbol", p.symbol.as_str())],
    )
    .await?;
    convert_unix_paths(&mut value, &["list.*.history.*.date"]);
    // Valuation ratios and per-share figures arrive with up to ~22 fractional
    // digits of bogus precision (e.g. bps "145.6260066297869181464524"), on both
    // the top-level metrics and every `history` row; cap at 6 dp.
    round_decimals(&mut value, 6);
    enrich_pe_ttm(mctx, "industry_valuation", &mut value).await;
    localize_tool_output("industry_valuation", &mut value, None);
    value_result(&value)
}

/// Add each listed stock's `pe_ttm` (`calc_indexes` `PeTtmRatio`) next to the
/// industry dataset's `pe`, whose earnings basis is unspecified (NVDA.US: `pe`
/// 28.47 while price / EPS is 15.2). One batched upstream call for the whole
/// list; when it fails the list is returned without `pe_ttm`, never an error.
async fn enrich_pe_ttm(mctx: &McpContext, tool: &str, value: &mut Value) {
    let symbols = fundamental_labels::list_symbols(value);
    if symbols.is_empty() {
        return;
    }
    match calc_index_rows(mctx, symbols, &[CalcIndex::PeTtmRatio]).await {
        Ok(rows) => {
            let pe_ttm = fundamental_labels::pe_ttm_by_symbol(&rows);
            fundamental_labels::attach_pe_ttm(value, &pe_ttm);
        }
        Err(err) => {
            tracing::warn!(tool, error = %err.log_safe(), "pe_ttm enrichment via calc_indexes failed");
            record_enrichment_failure(tool, "pe_ttm");
        }
    }
}

pub async fn company(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    if crate::tools::support::us_market::is_us_fundamental(mctx, &p.symbol).await {
        let ctx = longbridge::fundamental::FundamentalContext::new(mctx.create_config());
        let result = ctx
            .us_company_overview(p.symbol)
            .await
            .map_err(crate::error::Error::longbridge)?;
        return crate::tools::tool_json(&result);
    }
    let client = mctx.create_http_client();
    http_get_tool(
        &client,
        "/v1/quote/comp-overview",
        &[("symbol", p.symbol.as_str())],
    )
    .await
}

pub async fn executive(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    // `name_zhcn` and `name_en` are unpopulated duplicates of the localized
    // `name` (upstream echoes the same value into all three — the `_zhcn` field
    // carries the romanized name, not 中文), and `photo` is a display image URL.
    http_get_tool_dropping(
        &client,
        "/v1/quote/company-professionals",
        &[("symbols", p.symbol.as_str())],
        &["name_zhcn", "name_en", "photo"],
    )
    .await
}

pub async fn shareholder(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    // `shareholder_id` is a constant "0" (no drill-down; use shareholder_top),
    // and `institution_type` is empty on every row.
    http_get_tool_dropping(
        &client,
        "/v1/quote/shareholders",
        &[("symbol", p.symbol.as_str()), ("position", "detail")],
        &["shareholder_id", "institution_type"],
    )
    .await
}

pub async fn fund_holder(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    // `code` is just `symbol` without its market suffix (e.g. "159983.SZ" →
    // "159983"), derivable and redundant.
    http_get_tool_dropping(
        &client,
        "/v1/quote/fund-holders",
        &[("symbol", p.symbol.as_str())],
        &["code"],
    )
    .await
}

pub async fn corp_action(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    // `date_str` is `date` reformatted ("20260812" → "08.12"), `date_zone` is a
    // constant display label ("北京时间"), `security` is null on every row, and
    // `icon` (inside `live`) is a constant replay-badge image URL.
    http_get_tool_dropping(
        &client,
        "/v1/quote/company-act",
        &[
            ("symbol", p.symbol.as_str()),
            ("req_type", "1"),
            ("version", "3"),
        ],
        &["date_str", "date_zone", "security", "icon"],
    )
    .await
}

pub async fn invest_relation(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    // `company_name_zhcn` and `company_name_en` are unpopulated duplicates of
    // the localized `company_name` (upstream echoes the same display name into
    // all three — the `_en` field carries Chinese too), and `company_id` is a
    // constant "0" placeholder.
    http_get_tool_dropping(
        &client,
        "/v1/quote/invest-relations",
        &[("symbol", p.symbol.as_str()), ("count", "0")],
        &["company_id", "company_name_zhcn", "company_name_en"],
    )
    .await
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct OperatingParam {
    /// Security symbol, e.g. "700.HK".
    pub symbol: String,
    /// Number of reports to return, newest first. Defaults to 8 (~1.6KB
    /// each); the upstream returns up to 50.
    #[serde(default, deserialize_with = "tolerant_option_usize")]
    #[schemars(extend("default" = 8))]
    #[schemars(range(min = 1, max = 50))]
    pub count: Option<usize>,
}

/// Reports `operating` returns when `count` is omitted.
const DEFAULT_OPERATING_COUNT: usize = 8;

pub async fn operating(
    mctx: &crate::tools::McpContext,
    p: OperatingParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    // `keywords` is always empty and `web_url` is a derivable community link.
    let raw = http_get_tool_dropping(
        &client,
        "/v1/quote/operatings",
        &[("symbol", p.symbol.as_str())],
        &["keywords", "web_url"],
    )
    .await?;
    let json = raw
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.clone())
        .unwrap_or_default();
    let mut value: serde_json::Value =
        serde_json::from_str(&json).map_err(crate::error::Error::Serialize)?;
    // Each report's nested `financial` block carries empty symbol/name/region/
    // code/report/report_txt label fields; drop them.
    crate::serialize::strip_empty_strings(&mut value);
    if let Some(list) = value
        .get_mut("list")
        .and_then(serde_json::Value::as_array_mut)
    {
        list.truncate(p.count.unwrap_or(DEFAULT_OPERATING_COUNT).max(1));
    }
    crate::tools::tool_json(&value)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FinancialStatementParam {
    /// Security symbol, e.g. "AAPL.US"
    pub symbol: String,
    /// Statement kind, one per call: `IS` income statement, `BS` balance sheet, `CF` cash flow.
    #[schemars(extend("enum" = SINGLE_STATEMENT_KIND_VALUES))]
    pub kind: String,
    /// Report period: `af` annual, `qf` every quarter, `saf` semi-annual, `q1`/`q2`/`q3` that quarter of each year. Quarterly values are single-quarter, not year-to-date.
    // Published as `report` before the parameter dictionary.
    #[serde(alias = "report")]
    #[schemars(extend("enum" = REPORT_VALUES, "default" = "af"))]
    pub report_period: Option<String>,
    /// Number of reporting periods to return, newest first. Defaults to 8;
    /// the upstream returns up to ~32, too many to fit one tool result.
    #[serde(default, deserialize_with = "tolerant_option_usize")]
    #[schemars(extend("default" = 8))]
    pub periods: Option<usize>,
}

/// Periods `financial_statement` returns when `periods` is omitted.
const DEFAULT_STATEMENT_PERIODS: usize = 8;

/// Sort key for one statement period: its fiscal period end (`fp_end`,
/// `YYYY-MM-DD`), falling back to `ff_year`/`ff_period`.
fn statement_period_key(period: &serde_json::Value) -> String {
    if let Some(end) = period.get("fp_end").and_then(serde_json::Value::as_str) {
        return end.to_string();
    }
    let year = period
        .get("ff_year")
        .map(|y| y.to_string().trim_matches('"').to_string())
        .unwrap_or_default();
    let part = period
        .get("ff_period")
        .map(|p| p.to_string().trim_matches('"').to_string())
        .unwrap_or_default();
    format!("{year:0>4}-{part}")
}

/// Fit a generic-path `financial_statement` response into one tool result.
///
/// `StatementDetailV3` returns every period since ~2018, oldest first
/// (87–198 KB per statement), and the gateway does not forward `count`. Order
/// the periods newest first and keep `periods` of them, then drop each line's
/// `id` (a backend display id; `field` is the stable key) and round `value`
/// to 2 dp (amounts arrive with ~6 sub-unit decimals).
fn limit_statement_periods(value: &mut serde_json::Value, periods: usize) {
    let Some(list) = value
        .get_mut("list")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    list.sort_by_key(|period| std::cmp::Reverse(statement_period_key(period)));
    list.truncate(periods.max(1));
    for period in list.iter_mut() {
        let rows = period
            .get_mut("fields")
            .and_then(serde_json::Value::as_array_mut);
        for row in rows.into_iter().flatten() {
            let Some(row) = row.as_object_mut() else {
                continue;
            };
            row.remove("id");
            if let Some(amount) = row.get_mut("value") {
                crate::serialize::round_decimals(amount, 2);
            }
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ValuationRankParam {
    /// Security symbol, e.g. "AAPL.US"
    pub symbol: String,
    /// Start date, yyyy-mm-dd (yyyymmdd also accepted; default: 30 days before end_date)
    // Published as `start` before the parameter dictionary.
    #[serde(alias = "start")]
    pub start_date: Option<String>,
    /// End date, yyyy-mm-dd (yyyymmdd also accepted; default: today)
    // Published as `end` before the parameter dictionary.
    #[serde(alias = "end")]
    pub end_date: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct InstitutionRatingIndustryRankParam {
    /// Security symbol, e.g. "AAPL.US"
    pub symbol: String,
    /// Page number (default: 1)
    pub page: Option<u32>,
    /// Page size (default: 20)
    // Published as `size` before the parameter dictionary.
    #[serde(alias = "size")]
    #[schemars(range(min = 1, max = 1000))]
    pub page_size: Option<u32>,
}

/// Uppercases and validates the `kind` of the financial-reports endpoint
/// (IS / BS / CF / ALL); absent means ALL.
fn normalize_report_kind(kind: Option<&str>) -> Result<String, McpError> {
    let kind = kind.map(|k| k.trim().to_uppercase()).unwrap_or_default();
    match kind.as_str() {
        "" => Ok("ALL".to_string()),
        "IS" | "BS" | "CF" | "ALL" => Ok(kind),
        other => Err(McpError::invalid_params(
            format!("invalid kind `{other}`: expected IS, BS, CF or ALL"),
            None,
        )),
    }
}

/// Parse `financial_statement`'s `kind`, case-insensitively, into the
/// uppercase code the generic endpoint takes and the SDK kind.
///
/// Neither statement endpoint has a combined mode: `kind=ALL` (or any value
/// other than IS/BS/CF) comes back as an empty list or a 500, so it is rejected
/// instead of returning an empty result the model reads as "no data".
fn parse_statement_kind(kind: &str) -> Result<(String, FinancialStatementKind), McpError> {
    let kind = kind.trim().to_uppercase();
    let kind_enum = match kind.as_str() {
        "IS" => FinancialStatementKind::IncomeStatement,
        "BS" => FinancialStatementKind::BalanceSheet,
        "CF" => FinancialStatementKind::CashFlow,
        other => {
            return Err(McpError::invalid_params(
                format!(
                    "invalid kind `{other}`: expected IS, BS or CF (one statement per call; \
                     call again for each statement you need)"
                ),
                None,
            ));
        }
    };
    Ok((kind, kind_enum))
}

/// Get financial statements (income statement, balance sheet, or cash flow).
pub async fn financial_statement(
    mctx: &crate::tools::McpContext,
    p: FinancialStatementParam,
) -> Result<CallToolResult, McpError> {
    let (kind, kind_enum) = parse_statement_kind(&p.kind)?;
    if crate::tools::support::us_market::is_us_fundamental(mctx, &p.symbol).await {
        let ctx = longbridge::fundamental::FundamentalContext::new(mctx.create_config());
        // Despite the SDK's own doc comment claiming "annual"/"quarterly",
        // live staging testing confirmed the US endpoint actually uses the
        // same af/saf/qf/q1-q3 vocabulary as the generic path — "annual"
        // silently returns an empty list.
        let report = report_period("report_period", p.report_period.as_deref(), "af")?;
        let result = ctx
            .us_financial_statement(p.symbol, kind_enum, report)
            .await
            .map_err(crate::error::Error::longbridge)?;
        return crate::tools::tool_json(&result);
    }
    let client = mctx.create_http_client();
    let report = report_period("report_period", p.report_period.as_deref(), "af")?;
    let raw = http_get_tool(
        &client,
        "/v1/quote/financials/statements",
        &[
            ("symbol", p.symbol.as_str()),
            ("kind", kind.as_str()),
            ("report", report.as_str()),
        ],
    )
    .await?;
    let json = raw
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.clone())
        .unwrap_or_default();
    let mut value: serde_json::Value =
        serde_json::from_str(&json).map_err(crate::error::Error::Serialize)?;
    // Per statement-line render metadata with no analytic value: `value_type`
    // (constant "bignumber") and `display_order` (the array is already ordered).
    crate::serialize::drop_keys(&mut value, &["value_type", "display_order"]);
    // Line values carry ~8 sub-unit decimals and `yoy` ~16 (e.g. value
    // "821650052055.36005741", yoy "0.1496252509936191"); cap at 6 dp.
    crate::serialize::round_decimals(&mut value, 6);
    // Section-header rows (收入/成本/费用 …) and lines with no prior-year base
    // carry empty value/yoy/field strings; drop them.
    crate::serialize::strip_empty_strings(&mut value);
    limit_statement_periods(&mut value, p.periods.unwrap_or(DEFAULT_STATEMENT_PERIODS));
    crate::tools::tool_json(&value)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SymbolReportParam {
    /// Security symbol, e.g. "AAPL.US"
    pub symbol: String,
    /// Report period: `af` annual, `qf` every quarter, `saf` semi-annual,
    /// `q1`/`q2`/`q3` that quarter of each year.
    // Published as `report` before the parameter dictionary.
    #[serde(alias = "report")]
    #[schemars(extend("enum" = REPORT_VALUES, "default" = "af"))]
    pub report_period: Option<String>,
}

/// Get key financial metrics for a US symbol. US accounts only — no HK
/// equivalent exists for this interface.
pub async fn financial_report_key_metrics(
    mctx: &crate::tools::McpContext,
    p: SymbolReportParam,
) -> Result<CallToolResult, McpError> {
    let ctx = longbridge::fundamental::FundamentalContext::new(mctx.create_config());
    // Same sibling-endpoint doc-comment bug as financial_statement: raw
    // verification data confirms report="af" returns a clean 11-period
    // annual-only list, while "annual" (this endpoint's own former default,
    // matching its incorrect doc comment) returns 140+ unfiltered periods
    // mixing FY/Q1/Q2/Q3/H0/H1 — i.e. the report filter is silently ignored.
    // Lowercased for consistency with financial_statement's handling of the
    // same report vocabulary — the backend appears to match report values
    // exactly rather than case-insensitively (see the "annual" note above).
    let report = p
        .report_period
        .unwrap_or_else(|| "af".to_string())
        .to_lowercase();
    let result = ctx
        .us_key_financial_metrics(p.symbol, report)
        .await
        .map_err(crate::error::Error::longbridge)?;
    crate::tools::tool_json(&result)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EtfDocsParam {
    /// ETF symbol, e.g. "SPY.US"
    pub symbol: String,
    /// Maximum number of documents to return. Omit for all.
    #[schemars(range(min = 1, max = 1000))]
    pub limit: Option<u32>,
}

/// Get regulatory/prospectus documents for a US ETF. US accounts only — no
/// HK equivalent exists for this interface.
pub async fn etf_docs(
    mctx: &crate::tools::McpContext,
    p: EtfDocsParam,
) -> Result<CallToolResult, McpError> {
    let ctx = longbridge::fundamental::FundamentalContext::new(mctx.create_config());
    let result = ctx
        .us_etf_files(p.symbol, p.limit)
        .await
        .map_err(crate::error::Error::longbridge)?;
    crate::tools::tool_json(&result)
}

/// Get latest financial report summary for a security.
pub async fn financial_report_latest(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let mut value = http_get_value(
        &client,
        "/v1/quote/financials/latest-report",
        &[("symbol", p.symbol.as_str())],
    )
    .await?;
    fundamental_labels::label_latest_report(&mut value);
    value_result(&value)
}

/// Days `valuation_rank` covers when `start_date` is omitted.
const DEFAULT_VALUATION_RANK_DAYS: i64 = 30;

/// Resolve `valuation_rank`'s range (`yyyy-mm-dd` or `yyyymmdd` in) as the
/// `yyyymmdd` strings upstream takes. The upstream
/// ignores a lone `start_date` or `end_date` and returns its own one-year
/// default, so both are always sent: `end` defaults to today (UTC) and
/// `start` to 30 days before `end`.
fn valuation_rank_range(
    start: Option<&str>,
    end: Option<&str>,
) -> Result<(String, String), McpError> {
    let parse = |s: &str| {
        let compact: String = s.trim().chars().filter(|c| *c != '-').collect();
        time::Date::parse(&compact, YYYYMMDD).map_err(|e| {
            McpError::invalid_params(
                format!("invalid date '{s}': {e}; expected yyyy-mm-dd, e.g. 2026-09-15"),
                None,
            )
        })
    };
    let end = match end {
        Some(e) => parse(e)?,
        None => time::OffsetDateTime::now_utc().date(),
    };
    let start = match start {
        Some(s) => parse(s)?,
        None => end - time::Duration::days(DEFAULT_VALUATION_RANK_DAYS),
    };
    let fmt = |d: time::Date| format!("{:04}{:02}{:02}", d.year(), d.month() as u8, d.day());
    Ok((fmt(start), fmt(end)))
}

const YYYYMMDD: &[time::format_description::BorrowedFormatItem<'_>] =
    time::macros::format_description!("[year][month][day]");

/// Get daily valuation rank (PE/PB/PS/dividend yield percentile) for a security.
pub async fn valuation_rank(
    mctx: &crate::tools::McpContext,
    p: ValuationRankParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let (start, end) = valuation_rank_range(p.start_date.as_deref(), p.end_date.as_deref())?;
    let params: Vec<(&str, &str)> = vec![
        ("symbol", p.symbol.as_str()),
        ("start_date", start.as_str()),
        ("end_date", end.as_str()),
    ];
    // Every pe/pb/ps/dvd row carries `total` == the top-level `max_num`.
    let result = http_get_tool_unix_dropping(
        &client,
        "/v1/quote/valuation/rank",
        &params,
        &[
            "pe.*.timestamp",
            "pb.*.timestamp",
            "ps.*.timestamp",
            "dvd.*.timestamp",
        ],
        &["total"],
    )
    .await?;
    Ok(localize_result("valuation_rank", result, Some(&p.symbol)))
}

/// Get institution rating history (target price + evaluate history) for a security.
/// The rating-distribution signature of one `evaluate_history` row (everything
/// except the date range), used to collapse consecutive unchanged rows.
fn eval_signature(o: &serde_json::Map<String, serde_json::Value>) -> Vec<serde_json::Value> {
    ["buy", "over", "hold", "under", "sell", "no_opinion"]
        .iter()
        .map(|k| o.get(*k).cloned().unwrap_or(serde_json::Value::Null))
        .collect()
}

/// Collapse runs of consecutive `evaluate_history` rows with an identical rating
/// distribution into one row spanning `start_date`..`end_date`, drop the
/// derivable `total`, and round `target_history` prices to 6 dp. The raw history
/// carries one row per change *event date* even when the distribution is
/// unchanged (hundreds of near-duplicate daily rows).
fn dedup_rating_history(value: &mut serde_json::Value) {
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    if let Some(hist) = obj
        .get_mut("evaluate_history")
        .and_then(|v| v.as_array_mut())
    {
        let mut merged: Vec<serde_json::Value> = Vec::with_capacity(hist.len());
        for row in hist.drain(..) {
            let same_as_prev = merged
                .last()
                .and_then(|l| l.as_object())
                .zip(row.as_object())
                .is_some_and(|(l, r)| eval_signature(l) == eval_signature(r));
            if same_as_prev {
                if let (Some(end), Some(last)) = (
                    row.get("end_date").cloned(),
                    merged.last_mut().and_then(|l| l.as_object_mut()),
                ) {
                    last.insert("end_date".to_string(), end);
                }
            } else {
                merged.push(row);
            }
        }
        for row in merged.iter_mut() {
            if let Some(o) = row.as_object_mut() {
                o.remove("total");
            }
        }
        *hist = merged;
    }
    if let Some(tgt) = obj.get_mut("target_history") {
        crate::serialize::round_decimals(tgt, 6);
    }
}

pub async fn institution_rating_history(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let raw = http_get_tool(
        &client,
        "/v1/quote/ratings/history",
        &[("symbol", p.symbol.as_str())],
    )
    .await?;
    let json = raw
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.clone())
        .unwrap_or_default();
    let mut value: serde_json::Value =
        serde_json::from_str(&json).map_err(crate::error::Error::Serialize)?;
    dedup_rating_history(&mut value);
    crate::tools::tool_json(&value)
}

/// Get institution rating industry rank for a security (peers ranked by analyst ratings).
pub async fn institution_rating_industry_rank(
    mctx: &crate::tools::McpContext,
    p: InstitutionRatingIndustryRankParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let page_str = p.page.unwrap_or(1).to_string();
    let size_str = p.page_size.unwrap_or(20).to_string();
    http_get_tool(
        &client,
        "/v1/quote/institution-ratings/industry-rank",
        &[
            ("symbol", p.symbol.as_str()),
            ("page", page_str.as_str()),
            ("size", size_str.as_str()),
        ],
    )
    .await
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BusinessSegmentsParam {
    /// Security symbol, e.g. "AAPL.US"
    pub symbol: String,
}

pub async fn business_segments(
    mctx: &crate::tools::McpContext,
    p: BusinessSegmentsParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    // `bus_ids`/`reg_ids` re-list the per-row segment ids; `report` (e.g. "qf")
    // duplicates the human-readable `report_txt`.
    let raw = http_get_tool_dropping(
        &client,
        "/v1/quote/fundamentals/business-segments",
        &[("symbol", p.symbol.as_str())],
        &["bus_ids", "reg_ids", "report"],
    )
    .await?;
    let json = raw
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.clone())
        .unwrap_or_default();
    let mut value: serde_json::Value =
        serde_json::from_str(&json).map_err(crate::error::Error::Serialize)?;
    // Per-segment `yoy` carries ~14 fractional digits (e.g. "1.52573570177189");
    // cap at 6 dp. The current period may have no prior-year base, leaving an
    // empty top-level `yoy` — drop it.
    fundamental_labels::normalize_segments(&mut value);
    crate::tools::tool_json(&value)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BusinessSegmentsHistoryParam {
    /// Security symbol, e.g. "AAPL.US"
    pub symbol: String,
    /// Report period: `af` annual, `qf` every quarter, `saf` semi-annual.
    // Published as `report` before the parameter dictionary.
    #[serde(alias = "report")]
    #[schemars(extend("enum" = REPORT_WITHOUT_QUARTER_VALUES))]
    pub report_period: Option<String>,
    /// Segment category filter
    pub cate: Option<String>,
}

pub async fn business_segments_history(
    mctx: &crate::tools::McpContext,
    p: BusinessSegmentsHistoryParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let mut params: Vec<(&str, &str)> = vec![("symbol", p.symbol.as_str())];
    let report = p.report_period.unwrap_or_default();
    let cate = p.cate.unwrap_or_default();
    if !report.is_empty() {
        params.push(("report", report.as_str()));
    }
    if !cate.is_empty() {
        params.push(("cate", cate.as_str()));
    }
    let raw = http_get_tool(
        &client,
        "/v1/quote/fundamentals/business-segments/history",
        &params,
    )
    .await?;
    let json = raw
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.clone())
        .unwrap_or_default();
    let mut value: serde_json::Value =
        serde_json::from_str(&json).map_err(crate::error::Error::Serialize)?;
    // Every `yoy` growth figure carries ~14 fractional digits (e.g.
    // "-32.48841750583911"); cap at 6 dp. The first period has no prior year, so
    // its `yoy` is an empty string — drop those. Then replace upstream's
    // previous-entry change with year-over-year and quarter-over-quarter
    // fractions computed by date.
    crate::serialize::round_decimals(&mut value, 6);
    crate::serialize::strip_empty_strings(&mut value);
    fundamental_labels::segment_history_yoy(
        &mut value,
        Some(report.as_str()).filter(|r| !r.is_empty()),
    );
    crate::tools::tool_json(&value)
}

pub async fn institutional_views(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    // The `tlist` price series arrives with ~19 fractional digits of bogus
    // precision (e.g. "803.3032108278430037073"); cap it at 6 dp. Both series
    // carry unix-second dates.
    let result = http_get_tool_unix_rounding(
        &client,
        "/v1/quote/ratings/institutional",
        &[("symbol", p.symbol.as_str())],
        &["elist.*.date", "tlist.*.date"],
        6,
    )
    .await?;
    Ok(localize_result(
        "institutional_views",
        result,
        Some(&p.symbol),
    ))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct IndustryPeersParam {
    /// Industry symbol from `industry_rank`, e.g. "IN00258.US". The BK
    /// counter_id form ("BK/US/IN00258") is also accepted.
    pub symbol: String,
}

pub async fn industry_peers(
    mctx: &crate::tools::McpContext,
    p: IndustryPeersParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let mkt = if p.symbol.contains('/') {
        // BK counter_id: BK/US/IN00258 → market = "US"
        p.symbol.split('/').nth(1).unwrap_or("US").to_uppercase()
    } else {
        p.symbol
            .rsplit_once('.')
            .map(|(_, m)| m.to_uppercase())
            .unwrap_or_else(|| "US".to_string())
    };
    // `industry_rank` returns the industry `symbol` (`IN00258.US`), which this
    // upstream endpoint now accepts directly, so the symbol is passed straight
    // through. The legacy BK counter_id form (`BK/US/IN00258`) is still accepted
    // and forwarded untouched for older callers.
    // Per-node `market` (constant), `parent_code` (== parent node's code in the
    // tree), and `level` (== nesting depth) are all derivable from structure.
    let result = http_get_tool_dropping(
        &client,
        "/v1/quote/industries/peers",
        &[
            ("type", "1"),
            ("market", mkt.as_str()),
            ("industry_id", ""),
            ("symbol", p.symbol.as_str()),
        ],
        &["market", "parent_code", "level"],
    )
    .await?;
    // Drop any `counter_id`/`leading_counter_id` the response echoes (the
    // `symbol` form is kept), so the tool is symbol-based end to end.
    let json = result
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.clone())
        .unwrap_or_default();
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&json) else {
        return Ok(result);
    };
    crate::serialize::drop_keys(&mut value, &["counter_id", "leading_counter_id"]);
    let out = serde_json::to_string(&value).map_err(crate::error::Error::Serialize)?;
    let structured = serde_json::from_str::<serde_json::Value>(&out)
        .ok()
        .filter(serde_json::Value::is_object);
    let mut res = rmcp::model::CallToolResult::success(vec![rmcp::model::ContentBlock::text(out)]);
    res.structured_content = structured;
    Ok(res)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FinancialReportSnapshotParam {
    /// Security symbol, e.g. "AAPL.US"
    pub symbol: String,
    /// Report period: `af` annual, `qf` quarterly, `saf` semi-annual.
    // Published as `report` before the parameter dictionary.
    #[serde(alias = "report")]
    #[schemars(extend("enum" = REPORT_WITHOUT_QUARTER_VALUES))]
    pub report_period: Option<String>,
    /// Fiscal year, e.g. 2024
    pub fiscal_year: Option<u32>,
    /// Fiscal period, e.g. "1" "2" "3" "4"
    pub fiscal_period: Option<String>,
}

pub async fn financial_report_snapshot(
    mctx: &crate::tools::McpContext,
    p: FinancialReportSnapshotParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let fiscal_year = p.fiscal_year.map(|y| y.to_string());
    let mut params: Vec<(&str, &str)> = vec![("symbol", p.symbol.as_str())];
    let report = p.report_period.unwrap_or_default();
    let period = p.fiscal_period.unwrap_or_default();
    if !report.is_empty() {
        params.push(("report", report.as_str()));
    }
    if let Some(ref y) = fiscal_year {
        params.push(("fiscal_year", y.as_str()));
    }
    if !period.is_empty() {
        params.push(("fiscal_period", period.as_str()));
    }
    let raw = http_get_tool(&client, "/v1/quote/financials/earnings-snapshot", &params).await?;
    let json = raw
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.clone())
        .unwrap_or_default();
    let mut value: serde_json::Value =
        serde_json::from_str(&json).map_err(crate::error::Error::Serialize)?;
    // The `fr_*` financial-ratio objects always carry blank est_value/est_yoy/
    // cmp/cmp_desc columns (those only apply to the `fo_*` forecast rows); drop
    // the empty strings. Every figure is also padded to four fractional digits
    // (e.g. "416161000000.0000"); strip the non-significant zeros (lossless).
    crate::serialize::strip_empty_strings(&mut value);
    crate::serialize::strip_trailing_zeros(&mut value);
    crate::tools::tool_json(&value)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ShareholderTopParam {
    /// Security symbol, e.g. "AAPL.US"
    pub symbol: String,
    /// Number of reporting periods to return, newest first: the "最新"
    /// (latest) snapshot, then quarters. Defaults to 4 (~4KB each); up to 15.
    #[serde(default, deserialize_with = "tolerant_option_usize")]
    #[schemars(extend("default" = 4))]
    pub periods: Option<usize>,
}

/// Periods `shareholder_top` returns when `periods` is omitted: all 15 run
/// ~63KB, past what a client accepts in one tool result.
const DEFAULT_SHAREHOLDER_PERIODS: usize = 4;

/// Keep the newest `periods` segments of a `shareholder_top` response, in both
/// `info[]` and the parallel `periods[]` label list.
fn limit_shareholder_periods(value: &mut serde_json::Value, periods: usize) {
    for key in ["info", "periods"] {
        if let Some(arr) = value.get_mut(key).and_then(serde_json::Value::as_array_mut) {
            arr.truncate(periods.max(1));
        }
    }
}

/// Drop the per-holder `period` (== the enclosing `info[].period` on every row)
/// and the always-empty `title`, without touching the segment-level `period`
/// label. NB: the leading "最新" segment is kept — it shares the newest quarter's
/// share counts but recomputes `percent_shares_*` against current shares
/// outstanding, so it is not a duplicate.
fn trim_shareholder_top(value: &mut serde_json::Value) {
    let Some(info) = value.get_mut("info").and_then(|v| v.as_array_mut()) else {
        return;
    };
    for seg in info.iter_mut() {
        let Some(holders) = seg.get_mut("share_holders").and_then(|v| v.as_array_mut()) else {
            continue;
        };
        for holder in holders.iter_mut() {
            if let Some(o) = holder.as_object_mut() {
                o.remove("period");
                o.remove("title");
            }
        }
    }
}

pub async fn shareholder_top(
    mctx: &crate::tools::McpContext,
    p: ShareholderTopParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let raw = http_get_tool(
        &client,
        "/v1/quote/shareholders/top",
        &[("symbol", p.symbol.as_str())],
    )
    .await?;
    let json = raw
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.clone())
        .unwrap_or_default();
    let mut value: serde_json::Value =
        serde_json::from_str(&json).map_err(crate::error::Error::Serialize)?;
    trim_shareholder_top(&mut value);
    limit_shareholder_periods(&mut value, p.periods.unwrap_or(DEFAULT_SHAREHOLDER_PERIODS));
    crate::tools::tool_json(&value)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ShareholderDetailParam {
    /// Security symbol, e.g. "AAPL.US"
    pub symbol: String,
    /// Shareholder object_id from shareholder_top tool. `shareholder_top`
    /// returns it as a string; either a number or a numeric string is accepted.
    #[serde(deserialize_with = "tolerant_i64")]
    pub object_id: i64,
}

pub async fn shareholder_detail(
    mctx: &crate::tools::McpContext,
    p: ShareholderDetailParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let oid = p.object_id.to_string();
    http_get_tool(
        &client,
        "/v1/quote/shareholders/holding",
        &[("symbol", p.symbol.as_str()), ("object_id", oid.as_str())],
    )
    .await
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ValuationComparisonParam {
    /// Security symbol to compare, e.g. "AAPL.US"
    pub symbol: String,
    /// Currency the market values and prices are converted to.
    #[schemars(extend("enum" = VALUATION_CURRENCY_VALUES))]
    pub currency: String,
    /// Peers to compare with, comma-separated, up to 15, e.g. "MSFT.US,GOOGL.US".
    /// Omit to let the server pick industry peers.
    pub comparison_symbols: Option<String>,
    /// Include each stock's PE/PB/PS history (about 5 KB per stock). Defaults
    /// to true for up to 5 peers and false for more, so the result fits; with
    /// more than 5 peers, true keeps each stock's latest 20 points.
    #[serde(default, deserialize_with = "tolerant_option_bool")]
    pub history: Option<bool>,
}

/// Currencies `valuation_comparison` converts to. Sent upper-cased: the
/// upstream answers a lower-case code with an empty comparison.
pub const VALUATION_CURRENCY_VALUES: &[&str] = &["USD", "HKD", "CNY"];

/// Peers one upstream request accepts alongside the primary symbol: the
/// upstream caps the request at 6 counter ids in total (verified live: 5 peers
/// are accepted, 6 fail with "allCounterIDs quantity is greater than 6").
const MAX_COMPARISON_SYMBOLS: usize = 5;

/// Peers one `valuation_comparison` call accepts; they are sent upstream in
/// batches of [`MAX_COMPARISON_SYMBOLS`], one request after another.
const MAX_TOTAL_COMPARISON_SYMBOLS: usize = 15;

/// Pause between upstream requests. The gateway limits how many calls fit in
/// one second (429002) and how close two calls may be (429003); five a second
/// stays under both in production.
const BATCH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(200);

/// Upstream's rate-limit codes: too many calls in one second (429002) and
/// called too soon after the previous call (429003).
const RATE_LIMITED: [i64; 2] = [429_002, 429_003];

/// Retries of a rate-limited request, each after a longer pause.
const RATE_LIMIT_RETRIES: u32 = 2;

/// History points kept per stock when history is asked for with more than
/// [`MAX_COMPARISON_SYMBOLS`] peers (about 85 bytes each), so 16 stocks fit.
const TRIMMED_HISTORY_POINTS: usize = 20;

/// A symbol in the form upstream returns it: trimmed, upper-case, and for
/// Hong Kong without leading zeros ("00700.hk" -> "700.HK"), so a padded code
/// neither repeats a peer nor reads as missing from the result.
fn canonical_symbol(symbol: &str) -> String {
    let symbol = symbol.trim().to_ascii_uppercase();
    match symbol.strip_suffix(".HK") {
        Some(code) if code.len() > 1 && code.bytes().all(|b| b.is_ascii_digit()) => {
            let code = code.trim_start_matches('0');
            format!("{}.HK", if code.is_empty() { "0" } else { code })
        }
        _ => symbol,
    }
}

/// The requested peers in upstream-sized batches: trimmed, without blanks,
/// repeats or the primary symbol itself (case-insensitive). `None` when no
/// peer is left, so the server picks industry peers.
fn comparison_batches(
    primary: &str,
    symbols: Option<&str>,
) -> Result<Option<Vec<Vec<String>>>, McpError> {
    let mut seen = std::collections::HashSet::from([canonical_symbol(primary)]);
    let peers: Vec<String> = symbols
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(canonical_symbol)
        .filter(|s| seen.insert(s.clone()))
        .collect();
    if peers.len() > MAX_TOTAL_COMPARISON_SYMBOLS {
        return Err(McpError::invalid_params(
            format!(
                "comparison_symbols has {} symbols; at most {MAX_TOTAL_COMPARISON_SYMBOLS} are allowed",
                peers.len()
            ),
            Some(serde_json::json!({ "error_code": "too_many_symbols" })),
        ));
    }
    if peers.is_empty() {
        return Ok(None);
    }
    // Even sizes: a batch of one peer is ignored upstream, so 6 peers go as
    // 3 + 3, not 5 + 1.
    let count = peers.len().div_ceil(MAX_COMPARISON_SYMBOLS);
    let (base, extra) = (peers.len() / count, peers.len() % count);
    let mut rest = peers.into_iter();
    Ok(Some(
        (0..count)
            .map(|i| rest.by_ref().take(base + usize::from(i < extra)).collect())
            .collect(),
    ))
}

/// Append a batch's items to `list`, skipping symbols already in it (every
/// batch repeats the primary symbol).
fn merge_comparison(list: &mut Vec<ValuationComparisonItem>, batch: Vec<ValuationComparisonItem>) {
    for item in batch {
        if !list
            .iter()
            .any(|seen| canonical_symbol(&seen.symbol) == canonical_symbol(&item.symbol))
        {
            list.push(item);
        }
    }
}

/// One upstream comparison request, retried when the gateway rate-limited it.
// Returns the un-boxed `longbridge::Error` so the caller can keep the first
// failure and report it when every request failed.
#[allow(clippy::result_large_err)]
async fn compare_once(
    ctx: &longbridge::fundamental::FundamentalContext,
    symbol: String,
    currency: String,
    peers: Option<Vec<String>>,
) -> Result<ValuationComparisonResponse, longbridge::Error> {
    let mut attempt = 0;
    loop {
        match ctx
            .valuation_comparison(symbol.clone(), currency.clone(), peers.clone())
            .await
        {
            Err(e)
                if attempt < RATE_LIMIT_RETRIES
                    && e.openapi_error_code()
                        .is_some_and(|c| RATE_LIMITED.contains(&c)) =>
            {
                attempt += 1;
                tokio::time::sleep(BATCH_INTERVAL * (2 * attempt)).await;
            }
            other => return other,
        }
    }
}

/// Keep the `n` most recent points of a history series, in its own order.
/// Points carry an RFC 3339 `date`; whichever end holds the later date is
/// kept.
fn keep_latest(history: &mut Vec<Value>, n: usize) {
    if history.len() <= n {
        return;
    }
    let date = |v: &Value| {
        v.get("date")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let newest_first = date(&history[0]) > date(&history[history.len() - 1]);
    if newest_first {
        history.truncate(n);
    } else {
        history.drain(..history.len() - n);
    }
}

/// Requested peers that came back in no result and did not fail outright:
/// upstream has no comparison data for them.
fn missing_symbols(
    requested: &[String],
    failed: &[String],
    list: &[ValuationComparisonItem],
) -> Vec<String> {
    requested
        .iter()
        .filter(|s| {
            !failed.contains(s) && !list.iter().any(|item| item.symbol.eq_ignore_ascii_case(s))
        })
        .cloned()
        .collect()
}

/// What a batched comparison collected: the merged rows and the peers whose
/// request failed.
#[derive(Debug, Default)]
struct Compared {
    list: Vec<ValuationComparisonItem>,
    failed: Vec<String>,
}

/// Run the comparison batch by batch through `fetch(symbol, peers)`, one
/// upstream request per call, pausing `pause` between requests.
///
/// Upstream behaviour this works around (checked on production):
/// - a request with a single peer ignores it and returns the primary alone,
///   so a one-peer batch also lists the primary as a peer;
/// - one unknown symbol among two or more peers fails the whole request
///   with a bare 500, so a failed batch is retried symbol by symbol;
/// - a symbol compared with itself returns its own row, or nothing when the
///   symbol is unknown, which is how each symbol is retried.
///
/// Before retrying a failed batch's peers, the primary is checked the same
/// way if it has not come back yet: when it does not resolve, the error is
/// returned instead of a request per peer. A batch that failed because it was
/// rate-limited (`is_rate_limited`, after `compare_once`'s retries) is not
/// split, which would only send more requests: its peers are listed as
/// failed. When nothing came back at all, the first error is returned.
async fn compare_in_batches<F, Fut, E, R>(
    primary: &str,
    batches: Option<Vec<Vec<String>>>,
    mut fetch: F,
    is_rate_limited: R,
    pause: std::time::Duration,
) -> Result<Compared, E>
where
    F: FnMut(String, Option<Vec<String>>) -> Fut,
    R: Fn(&E) -> bool,
    Fut: std::future::Future<Output = Result<Vec<ValuationComparisonItem>, E>>,
    E: LogSafe,
{
    let Some(batches) = batches else {
        let list = fetch(primary.to_owned(), None).await?;
        return Ok(Compared {
            list,
            failed: Vec::new(),
        });
    };
    let mut out = Compared::default();
    let mut first_error: Option<E> = None;
    let mut calls = 0usize;
    let wait = |calls: &mut usize| {
        let first = *calls == 0;
        *calls += 1;
        async move {
            if !first {
                tokio::time::sleep(pause).await;
            }
        }
    };
    let has = |list: &[ValuationComparisonItem], symbol: &str| {
        list.iter()
            .any(|item| canonical_symbol(&item.symbol) == symbol)
    };
    for batch in &batches {
        wait(&mut calls).await;
        let mut peers = batch.clone();
        if peers.len() == 1 {
            peers.push(primary.to_owned());
        }
        let err = match fetch(primary.to_owned(), Some(peers)).await {
            Ok(rows) => {
                merge_comparison(&mut out.list, rows);
                continue;
            }
            Err(err) => err,
        };
        if is_rate_limited(&err) {
            tracing::warn!(error = %err.log_safe(), "valuation_comparison batch rate-limited");
            out.failed.extend(batch.iter().cloned());
            first_error.get_or_insert(err);
            continue;
        }
        if !has(&out.list, primary) {
            wait(&mut calls).await;
            match fetch(primary.to_owned(), Some(vec![primary.to_owned()])).await {
                Ok(rows) if !rows.is_empty() => merge_comparison(&mut out.list, rows),
                _ => return Err(first_error.unwrap_or(err)),
            }
        }
        first_error.get_or_insert(err);
        for peer in batch {
            wait(&mut calls).await;
            match fetch(peer.clone(), Some(vec![peer.clone()])).await {
                Ok(rows) => merge_comparison(&mut out.list, rows),
                Err(e) => {
                    tracing::warn!(peer = %peer, error = %e.log_safe(), "valuation_comparison peer request failed");
                    out.failed.push(peer.clone());
                }
            }
        }
    }
    match first_error {
        Some(err) if out.list.is_empty() => Err(err),
        _ => Ok(out),
    }
}

/// The error returned when no request succeeded, telling the caller to check
/// the symbols (upstream answers an unknown symbol with a bare 500), unless it
/// was rate-limited.
fn nothing_compared(err: longbridge::Error) -> McpError {
    const CHECK: &str = " (no comparison request succeeded: check symbol and comparison_symbols)";
    // A rate limit already says to wait; the symbols are not the problem.
    if err
        .openapi_error_code()
        .is_some_and(|c| RATE_LIMITED.contains(&c))
    {
        return crate::error::Error::longbridge(err).into();
    }
    let mut err: McpError = crate::error::Error::longbridge(err).into();
    err.message = format!("{}{CHECK}", err.message).into();
    if let Some(Value::String(upstream)) = err
        .data
        .as_mut()
        .and_then(|d| d.get_mut("upstream_message"))
    {
        upstream.push_str(CHECK);
    }
    err
}

/// The note added to a result when something in it needs explaining.
fn comparison_note(history_left_out: bool, failed: bool, missing: bool) -> Option<String> {
    let mut parts = Vec::new();
    if history_left_out {
        parts.push("history is left out for more than 5 peers; pass history=true to include it");
    }
    if failed {
        parts.push("failed_symbols: the request for these failed (a temporary error; try them again later)");
    }
    if missing {
        parts.push("missing_symbols: no comparison data for these, or the symbol is unknown");
    }
    (!parts.is_empty()).then(|| parts.join(". "))
}

pub async fn valuation_comparison(
    mctx: &crate::tools::McpContext,
    p: ValuationComparisonParam,
) -> Result<CallToolResult, McpError> {
    // Delegate to the SDK, which converts the peers to the upstream's
    // `comparison_counter_ids` (and history dates to RFC 3339).
    let ctx = longbridge::fundamental::FundamentalContext::new(mctx.create_config());
    // A lower-case code ("usd") silently returns an empty comparison.
    let currency = p.currency.trim().to_uppercase();
    let symbol = canonical_symbol(&p.symbol);
    let batches = comparison_batches(&symbol, p.comparison_symbols.as_deref())?;
    let requested: Vec<String> = batches.iter().flatten().flatten().cloned().collect();
    let with_history = p
        .history
        .unwrap_or(requested.len() <= MAX_COMPARISON_SYMBOLS);
    let fetch = |symbol: String, peers: Option<Vec<String>>| {
        let (ctx, currency) = (&ctx, currency.clone());
        async move {
            compare_once(ctx, symbol, currency, peers)
                .await
                .map(|r| r.list)
        }
    };
    let rate_limited = |e: &longbridge::Error| {
        e.openapi_error_code()
            .is_some_and(|c| RATE_LIMITED.contains(&c))
    };
    let Compared { list, failed } =
        compare_in_batches(&symbol, batches, fetch, rate_limited, BATCH_INTERVAL)
            .await
            .map_err(nothing_compared)?;
    let missing = missing_symbols(&requested, &failed, &list);
    let result = ValuationComparisonResponse { list };
    // Valuation ratios arrive with ~16-19 fractional digits of bogus precision
    // (e.g. pe "41.0867665494152307"), on both the top-level metrics and every
    // `history` row; cap at 6 dp.
    let mut value = serde_json::to_value(&result).map_err(crate::error::Error::Serialize)?;
    if let Some(items) = value["list"].as_array_mut() {
        for item in items {
            if !with_history {
                if let Some(item) = item.as_object_mut() {
                    item.remove("history");
                }
            } else if requested.len() > MAX_COMPARISON_SYMBOLS
                && let Some(history) = item.get_mut("history").and_then(Value::as_array_mut)
            {
                keep_latest(history, TRIMMED_HISTORY_POINTS);
            }
        }
    }
    if !failed.is_empty() {
        tracing::warn!(
            symbol = %p.symbol,
            failed = ?failed,
            "valuation_comparison peers failed"
        );
        value["failed_symbols"] = failed.into();
    }
    if !missing.is_empty() {
        value["missing_symbols"] = missing.into();
    }
    if let Some(note) = comparison_note(
        !with_history && p.history.is_none(),
        value.get("failed_symbols").is_some(),
        value.get("missing_symbols").is_some(),
    ) {
        value["note"] = note.into();
    }
    crate::serialize::round_decimals(&mut value, 6);
    enrich_pe_ttm(mctx, "valuation_comparison", &mut value).await;
    localize_tool_output("valuation_comparison", &mut value, None);
    crate::tools::tool_json(&value)
}

#[cfg(test)]
mod comparison_batch_tests {
    use longbridge::fundamental::types::ValuationComparisonItem;

    use std::cell::RefCell;
    use std::time::Duration;

    use super::{
        Compared, canonical_symbol, compare_in_batches, comparison_batches, comparison_note,
        keep_latest, merge_comparison, missing_symbols,
    };

    /// An upstream stand-in that behaves like production: one peer is
    /// ignored; an unknown symbol among two or more peers fails the request;
    /// a symbol compared with itself returns its row, or nothing when it is
    /// unknown. `down` fails every request. Every request is recorded.
    struct FakeUpstream {
        unknown: Vec<&'static str>,
        down: bool,
        rate_limited: bool,
        requests: RefCell<Vec<(String, Option<Vec<String>>)>>,
    }

    impl FakeUpstream {
        fn new(unknown: &[&'static str]) -> Self {
            Self {
                unknown: unknown.to_vec(),
                down: false,
                rate_limited: false,
                requests: RefCell::new(Vec::new()),
            }
        }

        fn respond(&self, symbol: &str, peers: Option<&[String]>) -> Result<Vec<String>, String> {
            let known = |s: &str| !self.unknown.contains(&s);
            if self.down {
                return Err("500 internal server error".to_owned());
            }
            if self.rate_limited {
                return Err("429002 rate limit of 1-second interval".to_owned());
            }
            match peers {
                Some([only]) if only == symbol => Ok(if known(symbol) {
                    vec![symbol.to_owned()]
                } else {
                    Vec::new()
                }),
                _ if !known(symbol) => Err("500 internal server error".to_owned()),
                None | Some([_]) => Ok(vec![symbol.to_owned()]),
                Some(peers) if peers.iter().all(|p| known(p)) => Ok(std::iter::once(symbol)
                    .chain(peers.iter().map(String::as_str).filter(|p| *p != symbol))
                    .map(str::to_owned)
                    .collect()),
                Some(_) => Err("500 internal server error".to_owned()),
            }
        }

        async fn run(&self, primary: &str, peers: &[String]) -> Result<Compared, String> {
            let joined = peers.join(",");
            let batches =
                comparison_batches(primary, Some(joined.as_str()).filter(|s| !s.is_empty()))
                    .expect("valid peers");
            compare_in_batches(
                primary,
                batches,
                |symbol: String, peers: Option<Vec<String>>| {
                    self.requests
                        .borrow_mut()
                        .push((symbol.clone(), peers.clone()));
                    let rows = self.respond(&symbol, peers.as_deref());
                    async move { rows.map(|r| r.iter().map(|s| item(s)).collect()) }
                },
                |e: &String| e.starts_with("429"),
                Duration::ZERO,
            )
            .await
        }

        fn request_count(&self) -> usize {
            self.requests.borrow().len()
        }
    }

    fn symbols(c: &Compared) -> Vec<&str> {
        c.list.iter().map(|i| i.symbol.as_str()).collect()
    }

    fn peers(n: usize) -> Vec<String> {
        (1..=n).map(|i| format!("S{i}.US")).collect()
    }

    #[tokio::test]
    async fn all_batches_succeed_in_one_request_each() {
        let up = FakeUpstream::new(&[]);
        let c = up.run("AAPL.US", &peers(7)).await.expect("ok");
        assert_eq!(symbols(&c).len(), 8, "primary once plus 7 peers");
        assert!(c.failed.is_empty(), "nothing failed");
        assert_eq!(up.request_count(), 2, "batches of 4 and 3");
    }

    #[tokio::test]
    async fn a_single_peer_is_sent_with_the_primary() {
        let up = FakeUpstream::new(&[]);
        let c = up.run("AAPL.US", &peers(1)).await.expect("ok");
        assert_eq!(
            symbols(&c),
            ["AAPL.US", "S1.US"],
            "the one peer is compared"
        );
        assert_eq!(
            up.requests.borrow()[0].1,
            Some(vec!["S1.US".to_owned(), "AAPL.US".to_owned()]),
            "primary added as a second peer"
        );
    }

    #[tokio::test]
    async fn an_unknown_peer_is_isolated_and_left_missing() {
        let up = FakeUpstream::new(&["S3.US"]);
        let c = up.run("AAPL.US", &peers(7)).await.expect("ok");
        assert!(
            c.failed.is_empty(),
            "an unknown symbol is not a failed request"
        );
        assert_eq!(symbols(&c).len(), 7, "every other peer and the primary");
        assert!(
            !symbols(&c).contains(&"S3.US"),
            "the unknown peer has no row"
        );
        assert_eq!(
            up.request_count(),
            1 + 1 + 4 + 1,
            "failed batch, primary check, each of its peers, next batch"
        );
    }

    #[tokio::test]
    async fn an_unknown_primary_stops_after_one_check() {
        let up = FakeUpstream::new(&["BAD.US"]);
        let err = up
            .run("BAD.US", &peers(15))
            .await
            .expect_err("nothing compared");
        assert!(err.contains("500"), "upstream error kept: {err}");
        assert_eq!(up.request_count(), 2, "first batch, then the primary check");
    }

    #[tokio::test]
    async fn a_service_failure_is_reported_once_checked() {
        let mut up = FakeUpstream::new(&[]);
        up.down = true;
        up.run("AAPL.US", &peers(10)).await.expect_err("down");
        assert_eq!(up.request_count(), 2, "first batch, then the primary check");
    }

    #[tokio::test]
    async fn a_rate_limited_batch_is_not_split() {
        let mut up = FakeUpstream::new(&[]);
        up.rate_limited = true;
        let err = up
            .run("AAPL.US", &peers(10))
            .await
            .expect_err("nothing compared");
        assert!(
            err.starts_with("429"),
            "the rate-limit error is returned: {err}"
        );
        assert_eq!(
            up.request_count(),
            2,
            "one request per batch, no per-peer retries"
        );
    }

    #[tokio::test]
    async fn a_first_batch_of_unknown_peers_does_not_stop_the_rest() {
        let up = FakeUpstream::new(&["S1.US", "S2.US", "S3.US", "S4.US"]);
        let c = up.run("AAPL.US", &peers(8)).await.expect("ok");
        assert_eq!(
            symbols(&c),
            ["AAPL.US", "S5.US", "S6.US", "S7.US", "S8.US"],
            "the second batch still compared"
        );
    }

    #[tokio::test]
    async fn no_peers_is_one_request() {
        let up = FakeUpstream::new(&[]);
        let c = up.run("AAPL.US", &[]).await.expect("ok");
        assert_eq!(symbols(&c), ["AAPL.US"], "server-picked comparison");
        assert_eq!(up.request_count(), 1, "one request");
        assert_eq!(up.requests.borrow()[0].1, None, "no peers sent");
    }

    #[test]
    fn padded_hong_kong_codes_are_one_symbol() {
        assert_eq!(canonical_symbol(" 00700.hk "), "700.HK", "zeros and case");
        assert_eq!(canonical_symbol("0.HK"), "0.HK", "a lone zero stays");
        assert_eq!(
            canonical_symbol("brk.b.us"),
            "BRK.B.US",
            "other markets upper-cased"
        );
        let batches = comparison_batches("700.HK", Some("00700.HK,9988.HK,09988.HK"))
            .expect("ok")
            .expect("peers");
        assert_eq!(
            batches,
            [vec!["9988.HK".to_owned()]],
            "padded repeats dropped"
        );
    }

    #[test]
    fn the_note_explains_only_what_applies() {
        assert!(
            comparison_note(false, false, false).is_none(),
            "nothing to explain"
        );
        let note = comparison_note(true, true, false).expect("note");
        assert!(
            note.contains("history=true")
                && note.contains("failed_symbols")
                && !note.contains("missing_symbols"),
            "{note}"
        );
    }

    #[tokio::test]
    async fn comparison_failures_are_logged_without_the_upstream_body() {
        use crate::test_support::{UPSTREAM_BODY_MARKER, capture_logs, upstream_error_with_body};

        let leak = || longbridge::Error::HttpClient(upstream_error_with_body());
        let batches = comparison_batches("AAPL.US", Some("MSFT.US,GOOG.US")).expect("valid peers");
        let (rate_limited, logged_rate_limited) = capture_logs(|| {
            compare_in_batches(
                "AAPL.US",
                batches.clone(),
                |_: String, _: Option<Vec<String>>| async move { Err(leak()) },
                |_: &longbridge::Error| true,
                Duration::ZERO,
            )
        })
        .await;
        assert!(rate_limited.is_err());
        let (peers_failed, logged_peers) = capture_logs(|| {
            compare_in_batches(
                "AAPL.US",
                batches.clone(),
                |symbol: String, peers: Option<Vec<String>>| async move {
                    match peers.as_deref() {
                        Some([only]) if *only == symbol && symbol == "AAPL.US" => {
                            Ok(vec![item(&symbol)])
                        }
                        _ => Err(leak()),
                    }
                },
                |_: &longbridge::Error| false,
                Duration::ZERO,
            )
        })
        .await;
        assert!(peers_failed.is_ok());
        assert!(
            logged_rate_limited.contains("valuation_comparison batch rate-limited"),
            "{logged_rate_limited}"
        );
        assert!(
            logged_peers.contains("valuation_comparison peer request failed"),
            "{logged_peers}"
        );
        for logged in [&logged_rate_limited, &logged_peers] {
            assert!(!logged.contains(UPSTREAM_BODY_MARKER), "{logged}");
        }
    }

    fn item(symbol: &str) -> ValuationComparisonItem {
        serde_json::from_value(serde_json::json!({
            "symbol": symbol, "name": "", "currency": "", "market_value": "", "price_close": "",
            "pe": "", "pb": "", "ps": "", "roe": "", "eps": "", "bps": "", "dps": "",
            "div_yld": "", "assets": "", "history": []
        }))
        .expect("item")
    }

    #[test]
    fn peers_are_sent_five_at_a_time() {
        let syms = (1..=12)
            .map(|i| format!("S{i}.US"))
            .collect::<Vec<_>>()
            .join(",");
        let batches = comparison_batches("AAPL.US", Some(&syms))
            .expect("ok")
            .expect("peers");
        assert_eq!(
            batches.iter().map(Vec::len).collect::<Vec<_>>(),
            [4, 4, 4],
            "even batches of at most 5"
        );
    }

    #[test]
    fn blanks_repeats_and_the_primary_are_dropped() {
        let batches = comparison_batches("AAPL.US", Some(" msft.us, ,MSFT.US,aapl.us,GOOGL.US"))
            .expect("ok")
            .expect("peers");
        assert_eq!(
            batches,
            [vec!["MSFT.US".to_owned(), "GOOGL.US".to_owned()]],
            "cleaned"
        );
        assert!(
            comparison_batches("AAPL.US", Some("AAPL.US, "))
                .expect("ok")
                .is_none(),
            "nothing left: server picks peers"
        );
        assert!(
            comparison_batches("AAPL.US", None).expect("ok").is_none(),
            "no peers given"
        );
    }

    #[test]
    fn more_than_fifteen_peers_is_an_argument_error() {
        let syms = (1..=16)
            .map(|i| format!("S{i}.US"))
            .collect::<Vec<_>>()
            .join(",");
        let err = comparison_batches("AAPL.US", Some(&syms)).expect_err("too many");
        assert_eq!(
            err.code,
            rmcp::model::ErrorCode::INVALID_PARAMS,
            "fix_params"
        );
        assert!(
            err.message.contains("15"),
            "names the limit: {}",
            err.message
        );
    }

    #[test]
    fn trimmed_history_keeps_the_latest_points_in_order() {
        let points = |dates: &[&str]| -> Vec<serde_json::Value> {
            dates
                .iter()
                .map(|d| serde_json::json!({ "date": d }))
                .collect()
        };
        let mut oldest_first = points(&["2026-01-01", "2026-02-01", "2026-03-01"]);
        keep_latest(&mut oldest_first, 2);
        assert_eq!(
            oldest_first,
            points(&["2026-02-01", "2026-03-01"]),
            "tail kept"
        );
        let mut newest_first = points(&["2026-03-01", "2026-02-01", "2026-01-01"]);
        keep_latest(&mut newest_first, 2);
        assert_eq!(
            newest_first,
            points(&["2026-03-01", "2026-02-01"]),
            "head kept"
        );
        let mut short = points(&["2026-01-01"]);
        keep_latest(&mut short, 2);
        assert_eq!(short.len(), 1, "shorter series untouched");
    }

    #[test]
    fn peers_that_came_back_or_failed_are_not_missing() {
        let requested = ["MSFT.US", "NOPE.US", "GOOGL.US", "BAD.US"].map(String::from);
        let failed = vec!["BAD.US".to_owned()];
        let list = vec![item("AAPL.US"), item("msft.us"), item("GOOGL.US")];
        assert_eq!(
            missing_symbols(&requested, &failed, &list),
            ["NOPE.US"],
            "only the peer with no data and no failure"
        );
    }

    #[test]
    fn batches_merge_without_repeating_the_primary() {
        let mut list = Vec::new();
        merge_comparison(&mut list, vec![item("AAPL.US"), item("MSFT.US")]);
        merge_comparison(&mut list, vec![item("AAPL.US"), item("GOOGL.US")]);
        let symbols: Vec<&str> = list.iter().map(|i| i.symbol.as_str()).collect();
        assert_eq!(
            symbols,
            ["AAPL.US", "MSFT.US", "GOOGL.US"],
            "primary once, in order"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{
        REPORT_VALUES, REPORT_WITHOUT_QUARTER_VALUES, SINGLE_STATEMENT_KIND_VALUES,
        STATEMENT_KIND_VALUES, ShareholderDetailParam, VALUATION_CURRENCY_VALUES,
        limit_report_periods, limit_shareholder_periods, limit_statement_periods,
        normalize_report_kind, parse_statement_kind, rating_part, valuation_rank_range,
    };

    #[test]
    fn every_advertised_statement_kind_is_accepted() {
        for kind in STATEMENT_KIND_VALUES {
            assert_eq!(
                normalize_report_kind(Some(kind)).expect("advertised kind must be accepted"),
                *kind,
                "financial_report kind {kind} must pass through unchanged"
            );
        }
        for kind in SINGLE_STATEMENT_KIND_VALUES {
            let (code, _) =
                parse_statement_kind(kind).expect("advertised statement kind must parse");
            assert_eq!(code, *kind, "financial_statement kind {kind} must parse");
        }
        assert!(
            !SINGLE_STATEMENT_KIND_VALUES.contains(&"ALL") && parse_statement_kind("ALL").is_err(),
            "financial_statement must neither advertise nor accept ALL"
        );
    }

    #[test]
    fn renamed_params_accept_their_previous_names() {
        use serde_json::json;
        let p: super::FinancialReportParam =
            serde_json::from_value(json!({"symbol": "AAPL.US", "report_type": "qf"}))
                .expect("report_type must still deserialize");
        assert_eq!(p.report_period.as_deref(), Some("qf"), "financial_report");
        let p: super::FinancialStatementParam =
            serde_json::from_value(json!({"symbol": "AAPL.US", "kind": "IS", "report": "qf"}))
                .expect("report must still deserialize");
        assert_eq!(
            p.report_period.as_deref(),
            Some("qf"),
            "financial_statement"
        );
        let p: super::SymbolReportParam =
            serde_json::from_value(json!({"symbol": "AAPL.US", "report": "qf"}))
                .expect("report must still deserialize");
        assert_eq!(p.report_period.as_deref(), Some("qf"), "key metrics");
        let p: super::BusinessSegmentsHistoryParam =
            serde_json::from_value(json!({"symbol": "AAPL.US", "report": "qf"}))
                .expect("report must still deserialize");
        assert_eq!(p.report_period.as_deref(), Some("qf"), "segments history");
        let p: super::FinancialReportSnapshotParam =
            serde_json::from_value(json!({"symbol": "AAPL.US", "report": "qf"}))
                .expect("report must still deserialize");
        assert_eq!(p.report_period.as_deref(), Some("qf"), "snapshot");
        let p: super::ValuationRankParam = serde_json::from_value(
            json!({"symbol": "AAPL.US", "start": "20260101", "end": "20260201"}),
        )
        .expect("start/end must still deserialize");
        assert_eq!(p.start_date.as_deref(), Some("20260101"), "valuation_rank");
        assert_eq!(p.end_date.as_deref(), Some("20260201"), "valuation_rank");
        let p: super::InstitutionRatingIndustryRankParam =
            serde_json::from_value(json!({"symbol": "AAPL.US", "size": 5}))
                .expect("size must still deserialize");
        assert_eq!(p.page_size, Some(5), "institution_rating_industry_rank");
    }

    #[test]
    fn report_periods_outside_the_vocabulary_are_refused() {
        assert!(
            super::report_period("report_period", Some("annual"), "af")
                .is_err_and(|e| e.message.contains("report_period")),
            "the error names the parameter the caller sent"
        );
        assert_eq!(
            super::report_period("report", Some("QF"), "af").expect("qf is valid"),
            "qf",
            "case is normalised"
        );
        assert_eq!(
            super::report_period("report", None, "af").expect("default"),
            "af",
            "a missing period takes the default"
        );
        assert!(
            super::report_period("report", Some("annual"), "af").is_err(),
            "annual would return an empty list upstream"
        );
    }

    #[test]
    fn advertised_report_periods_are_the_upstream_spelling() {
        // The report value is forwarded to an upstream that matches it
        // exactly, so each advertised value must already be in that form.
        for report in REPORT_VALUES {
            assert_eq!(
                report.to_lowercase(),
                *report,
                "report {report} must be the lowercase upstream code"
            );
        }
        assert_eq!(
            REPORT_WITHOUT_QUARTER_VALUES,
            ["af", "qf", "saf"],
            "the shorter report list must drop exactly the single-quarter filters"
        );
    }

    #[test]
    fn advertised_valuation_currencies_are_sent_unchanged() {
        for currency in VALUATION_CURRENCY_VALUES {
            assert_eq!(
                currency.trim().to_uppercase(),
                *currency,
                "currency {currency} must survive the upper-casing sent upstream"
            );
        }
    }

    #[test]
    fn valuation_rank_range_always_sends_both_bounds() {
        let (start, end) =
            valuation_rank_range(None, Some("2026-10-15")).expect("a dashed end must parse");
        assert_eq!(end, "20261015", "the end is normalized to yyyymmdd");
        assert_eq!(
            start, "20260915",
            "the start defaults to 30 days before end"
        );
        let (start, _) =
            valuation_rank_range(Some("20260101"), None).expect("a lone start must parse");
        assert_eq!(start, "20260101", "an explicit start is kept");
        assert!(
            valuation_rank_range(Some("last week"), None).is_err(),
            "free text is rejected"
        );
    }

    #[test]
    fn limit_statement_periods_keeps_the_newest_periods_first() {
        let row = |value: &str| {
            serde_json::json!({"name": "营收", "id": "7", "level": 2, "field": "total_rev",
                               "value": value, "yoy": "0.117219"})
        };
        let mut v = serde_json::json!({"report": "qf", "list": [
            {"ff_year": 2025, "ff_period": "4", "fp_end": "2025-12-31", "fields": [row("1.123456")]},
            {"ff_year": 2026, "ff_period": "1", "fp_end": "2026-03-31", "fields": [row("2.5")]},
            {"ff_year": 2026, "ff_period": "2", "fp_end": "2026-06-30", "fields": [row("3")]},
        ]});
        limit_statement_periods(&mut v, 2);
        let list = v["list"].as_array().expect("list stays an array");
        assert_eq!(
            list.len(),
            2,
            "only the requested number of periods is kept"
        );
        assert_eq!(
            list[0]["fp_end"], "2026-06-30",
            "the newest period comes first"
        );
        assert_eq!(
            list[1]["fp_end"], "2026-03-31",
            "the oldest period is the one dropped"
        );
        let first = &list[0]["fields"][0];
        assert!(first.get("id").is_none(), "the backend row id is dropped");
        assert_eq!(first["field"], "total_rev", "the stable field key is kept");
        assert_eq!(first["yoy"], "0.117219", "yoy keeps its precision");

        let mut v = serde_json::json!({"list": [
            {"ff_year": 2025, "ff_period": "4", "fields": [row("1.123456")]},
            {"ff_year": 2026, "ff_period": "1", "fields": [row("1")]},
        ]});
        limit_statement_periods(&mut v, 1);
        assert_eq!(
            v["list"][0]["ff_year"], 2026,
            "ff_year/ff_period order periods without fp_end"
        );

        let mut v = serde_json::json!({"list": [{"fields": [row("1234.567891")]}]});
        limit_statement_periods(&mut v, 8);
        assert_eq!(
            v["list"][0]["fields"][0]["value"], "1234.57",
            "amounts round to 2 dp"
        );
    }

    #[test]
    fn limit_report_periods_cuts_every_series() {
        let mut v = serde_json::json!({"list": {"i_s": {"indicators": [{"accounts": [
            {"values": [{"period": "Q2"}, {"period": "Q1"}, {"period": "Q4"}]}
        ]}]}}});
        limit_report_periods(&mut v, 2);
        assert_eq!(
            v["list"]["i_s"]["indicators"][0]["accounts"][0]["values"],
            serde_json::json!([{"period": "Q2"}, {"period": "Q1"}]),
            "the newest periods must be kept"
        );
    }

    #[test]
    fn limit_shareholder_periods_keeps_the_newest_segments() {
        let mut v = serde_json::json!({
            "periods": ["最新", "Q2 2026", "Q1 2026"],
            "info": [{"period": "最新"}, {"period": "Q2 2026"}, {"period": "Q1 2026"}]
        });
        limit_shareholder_periods(&mut v, 2);
        assert_eq!(
            v["periods"],
            serde_json::json!(["最新", "Q2 2026"]),
            "the period labels must be cut in step with info"
        );
        assert_eq!(
            v["info"].as_array().map(Vec::len),
            Some(2),
            "info must keep two segments"
        );
        limit_shareholder_periods(&mut v, 0);
        assert_eq!(
            v["info"].as_array().map(Vec::len),
            Some(1),
            "zero must still keep the latest segment"
        );
    }
    use rmcp::ErrorData as McpError;
    use rmcp::model::ContentBlock;

    #[test]
    fn shareholder_detail_accepts_the_string_object_id_from_shareholder_top() {
        let p: ShareholderDetailParam =
            serde_json::from_value(serde_json::json!({"symbol": "700.HK", "object_id": "452583"}))
                .expect("a numeric string object_id must deserialize");
        assert_eq!(p.object_id, 452583, "the string must parse to the same id");
        let p: ShareholderDetailParam =
            serde_json::from_value(serde_json::json!({"symbol": "700.HK", "object_id": 452583}))
                .expect("a numeric object_id must still deserialize");
        assert_eq!(p.object_id, 452583, "a number must pass through unchanged");
    }

    #[test]
    fn trim_institution_rating_detail_keeps_target_date_and_rounds() {
        let mut v = serde_json::json!({
            "ccy_symbol": "HK$",
            "evaluate": {"list": [
                {"strong_buy": 30, "buy": 10, "hold": 2, "sell": 0, "under": 1, "date": "2026/09/04"}
            ]},
            "target": {
                "updated_at": "2026 年 9 月 11 日",
                "prediction_accuracy": "53.756097560975609756",
                "data_percent": "0.9934",
                "list": [
                    {"timestamp": "2026-09-04T16:00:00Z", "date": "2026/09/05", "price": "425.600",
                     "meet": true, "avg_target": "652.784671964390839056078",
                     "min_target": "352.1344841539118652849", "max_target": "856.6001736100176178146"}
                ]
            }
        });
        super::trim_institution_rating_detail(&mut v);

        let trow = &v["target"]["list"][0];
        // The local rating date is KEPT: it is NOT derivable from the UTC
        // timestamp — here 2026-09-04T16:00:00Z (UTC) is the 2026-09-05 local
        // (UTC+8) date, a one-calendar-day difference.
        assert_eq!(
            trow["date"], "2026/09/05",
            "local target.list date is preserved (differs from the UTC timestamp's day)"
        );
        assert_eq!(
            trow["timestamp"], "2026-09-04T16:00:00Z",
            "timestamp is kept"
        );
        // Bogus target precision is capped at 6 dp; clean price is untouched.
        assert_eq!(trow["avg_target"], "652.784672");
        assert_eq!(trow["min_target"], "352.134484");
        assert_eq!(trow["max_target"], "856.600174");
        assert_eq!(trow["price"], "425.600", "clean 3dp price untouched");
        assert_eq!(trow["meet"], true, "boolean kept");
        assert_eq!(
            v["target"]["prediction_accuracy"], "53.756098",
            "18dp accuracy rounded"
        );
        assert_eq!(v["target"]["data_percent"], "0.9934", "4dp untouched");
        // evaluate.list keeps its date — it is the only time key there.
        assert_eq!(
            v["evaluate"]["list"][0]["date"], "2026/09/04",
            "evaluate.list date is preserved"
        );
        assert_eq!(v["ccy_symbol"], "HK$", "currency symbol kept");
    }

    #[test]
    fn trim_institution_rating_rounds_targets_and_nulls_open_end_dates() {
        let mut v = serde_json::json!({
            "analyst": {
                "evaluate": {"buy": 32, "end_date": "0"},
                "target": {"highest_price": "887.628", "end_date": "0"}
            },
            "instratings": {"target": "662.22667109829671694968", "change": "58.50327216330702"}
        });
        super::trim_institution_rating(&mut v);
        assert_eq!(v["instratings"]["target"], "662.227");
        assert_eq!(v["instratings"]["change"], "58.503");
        assert!(
            v["analyst"]["evaluate"]["end_date"].is_null(),
            "an open-ended evaluate window must be null, not \"0\""
        );
        assert!(
            v["analyst"]["target"]["end_date"].is_null(),
            "an open-ended target window must be null, not \"0\""
        );
    }

    #[test]
    fn trim_institution_rating_drops_redundant_instratings_evaluate() {
        let mut v = serde_json::json!({
            "analyst": {"evaluate": {"buy": 19, "over": 6, "hold": 14, "under": 2, "sell": 3, "total": 45, "no_opinion": 1}},
            "instratings": {"recommend": "buy", "target": "324.4", "change": "2.87", "ccy_symbol": "$",
                            "evaluate": {"strong_buy": 19, "buy": 6, "hold": 14, "sell": 3, "under": 2, "date": ""}}
        });
        super::trim_institution_rating(&mut v);
        // redundant dup block + display glyph gone
        assert!(v["instratings"].get("evaluate").is_none());
        assert!(v["instratings"].get("ccy_symbol").is_none());
        // unique instratings fields kept
        assert_eq!(v["instratings"]["recommend"], "buy");
        assert_eq!(v["instratings"]["target"], "324.4");
        // the authoritative analyst.evaluate untouched
        assert_eq!(v["analyst"]["evaluate"]["buy"], 19);
        assert_eq!(v["analyst"]["evaluate"]["no_opinion"], 1);
    }

    #[test]
    fn trim_shareholder_top_drops_holder_period_and_title_keeps_segment() {
        let mut v = serde_json::json!({
            "periods": ["最新", "Q2 2026"],
            "info": [
                {"period": "最新", "share_holders": [
                    {"object_id": "1", "name": "BlackRock", "title": "", "shares_held": "100",
                     "percent_shares_held": "7.97%", "period": "最新"}
                ]},
                {"period": "Q2 2026", "share_holders": [
                    {"object_id": "1", "name": "BlackRock", "title": "", "shares_held": "100",
                     "percent_shares_held": "7.95%", "period": "Q2 2026"}
                ]}
            ]
        });
        super::trim_shareholder_top(&mut v);
        // segment-level period label kept; both "最新" and "Q2 2026" segments kept
        assert_eq!(v["info"][0]["period"], "最新");
        assert_eq!(v["info"][1]["period"], "Q2 2026");
        // per-holder redundant period + empty title dropped
        let h = &v["info"][0]["share_holders"][0];
        assert!(h.get("period").is_none() && h.get("title").is_none());
        // the differing percent (the reason we keep 最新) is preserved
        assert_eq!(
            v["info"][0]["share_holders"][0]["percent_shares_held"],
            "7.97%"
        );
        assert_eq!(
            v["info"][1]["share_holders"][0]["percent_shares_held"],
            "7.95%"
        );
        assert_eq!(h["object_id"], "1");
    }

    #[test]
    fn dedup_rating_history_collapses_unchanged_runs() {
        let mut v = serde_json::json!({
            "evaluate_history": [
                {"buy":"17","over":"6","hold":"0","under":"1","sell":"0","no_opinion":"0","total":"24","start_date":"100","end_date":"200"},
                {"buy":"17","over":"6","hold":"0","under":"1","sell":"0","no_opinion":"0","total":"24","start_date":"200","end_date":"300"},
                {"buy":"18","over":"5","hold":"0","under":"1","sell":"0","no_opinion":"0","total":"24","start_date":"300","end_date":"400"}
            ],
            "target_history": [
                {"timestamp":"1","close":"136.1","high_target_price":"217.2819933602771364252","low_target_price":"118.96"}
            ]
        });
        super::dedup_rating_history(&mut v);
        let hist = v["evaluate_history"].as_array().unwrap();
        assert_eq!(hist.len(), 2, "two identical rows collapse to one");
        assert_eq!(hist[0]["start_date"], "100");
        assert_eq!(
            hist[0]["end_date"], "300",
            "end_date extended to the run's last"
        );
        assert!(hist[0].get("total").is_none(), "derivable total dropped");
        assert_eq!(hist[1]["start_date"], "300");
        assert_eq!(
            v["target_history"][0]["high_target_price"], "217.281993",
            "price rounded to 6 dp"
        );
    }

    #[test]
    fn hoist_consensus_legend_dedups_name_desc_and_drops_empties() {
        let mut v = serde_json::json!({
            "list": [
                {"period_text": "Q2 2026", "details": [
                    {"key": "revenue", "name": "营业收入", "description": "主营业务收入。",
                     "actual": "236", "estimate": "233", "comp_desc": "超出预期", "is_released": true}
                ]},
                {"period_text": "Q1 2027", "details": [
                    {"key": "revenue", "name": "营业收入", "description": "主营业务收入。",
                     "actual": "", "estimate": "249", "comp_desc": "", "is_released": false}
                ]}
            ],
            "currency": "HKD"
        });
        super::hoist_consensus_legend(&mut v);
        // legend carries name/description once
        assert_eq!(v["legend"]["revenue"]["name"], "营业收入");
        assert_eq!(v["legend"]["revenue"]["description"], "主营业务收入。");
        // per-period rows no longer carry name/description
        let released = &v["list"][0]["details"][0];
        assert!(released.get("name").is_none() && released.get("description").is_none());
        assert_eq!(released["actual"], "236");
        assert_eq!(released["comp_desc"], "超出预期");
        // unreleased row: empty-string fields dropped, estimate kept
        let unreleased = &v["list"][1]["details"][0];
        assert!(unreleased.get("actual").is_none() && unreleased.get("comp_desc").is_none());
        assert_eq!(unreleased["estimate"], "249");
        assert_eq!(unreleased["is_released"], false);
    }

    #[test]
    fn rating_part_returns_the_payload_and_no_warning_on_success() {
        let ok = rmcp::model::CallToolResult::success(vec![ContentBlock::text(r#"{"a":1}"#)]);
        let (text, warning) = rating_part("analyst", Ok(ok));
        assert_eq!(text, r#"{"a":1}"#);
        assert!(warning.is_none());
    }

    #[test]
    fn rating_part_degrades_to_null_and_names_the_cause() {
        let err = McpError::internal_error("upstream 503", None);
        let (text, warning) = rating_part("instratings", Err(err));
        assert_eq!(text, "null");
        let warning = warning.expect("a failure must produce a warning");
        assert!(
            warning.contains("instratings") && warning.contains("upstream 503"),
            "warning should name the part and the cause, got: {warning}"
        );
    }

    #[test]
    fn rating_part_treats_an_empty_body_as_json_null() {
        let empty = rmcp::model::CallToolResult::success(vec![]);
        let (text, warning) = rating_part("analyst", Ok(empty));
        assert_eq!(text, "null");
        // An empty-but-successful response is not a failure.
        assert!(warning.is_none());
    }
}

#[cfg(test)]
mod report_kind_tests {
    use super::normalize_report_kind;

    #[test]
    fn uppercases_and_defaults() {
        assert_eq!(normalize_report_kind(Some("cf")).unwrap(), "CF");
        assert_eq!(normalize_report_kind(Some(" is ")).unwrap(), "IS");
        assert_eq!(normalize_report_kind(None).unwrap(), "ALL");
        assert_eq!(normalize_report_kind(Some("")).unwrap(), "ALL");
    }

    #[test]
    fn rejects_unknown() {
        assert!(normalize_report_kind(Some("___")).is_err());
        assert!(normalize_report_kind(Some("cash")).is_err());
    }
}
