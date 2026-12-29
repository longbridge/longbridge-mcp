use longbridge::FundamentalContext;
use longbridge::fundamental::types::AssetAllocationResponse;
use reqwest::Method;
use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use rmcp::schemars::JsonSchema;
use rmcp::serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::serialize::{convert_unix_paths, drop_keys, strip_trailing_zeros, transform_json};
use crate::tools::support::exchange_time::{localize_result, localize_tool_output};
use crate::tools::support::http_client::{
    http_get_tool, http_get_tool_trimming_zeros, http_get_tool_unix, http_get_tool_unix_dropping,
    http_get_value, value_result,
};
use crate::tools::support::parse::{MARKET_VALUES, hk_or_us_symbol};
use crate::tools::support::response_limit::MAX_RESPONSE_BYTES;
use crate::tools::support::tolerant::{tolerant_option_csv, tolerant_option_usize};
use crate::tools::tool_json;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SymbolParam {
    /// Security symbol, e.g. "700.HK".
    pub symbol: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BrokerHoldingDetailParam {
    /// Security symbol, e.g. "700.HK".
    pub symbol: String,
    /// Number of brokers to return, largest holding first. Defaults to 50
    /// (~230 bytes each); a stock can have 400+.
    #[serde(default, deserialize_with = "tolerant_option_usize")]
    #[schemars(extend("default" = 50))]
    #[schemars(range(min = 1, max = 2000))]
    pub count: Option<usize>,
}

/// Brokers `broker_holding_detail` returns when `count` is omitted.
const DEFAULT_BROKER_COUNT: usize = 50;

/// Sort `broker_holding_detail` rows by shares held, largest first, and keep
/// `count`. The upstream order is unrelated to size (its first hundred-odd
/// rows hold ~0%), so cutting it as-is dropped the major holders.
fn top_broker_holdings(value: &mut serde_json::Value, count: usize) {
    let Some(rows) = value
        .get_mut("list")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    let shares = |row: &serde_json::Value| {
        row.pointer("/shares/value")
            .and_then(serde_json::Value::as_str)
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0)
    };
    rows.sort_by(|a, b| shares(b).total_cmp(&shares(a)));
    rows.truncate(count);
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AnomalyParam {
    /// Market code.
    #[schemars(extend("enum" = MARKET_VALUES))]
    pub market: String,
    /// Filter to a specific symbol, e.g. "700.HK" or "AAPL.US"
    pub symbol: Option<String>,
    /// Number of results to return (default: 50, max: 100)
    #[schemars(range(min = 1, max = 100))]
    pub count: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BrokerHoldingDailyParam {
    /// Security symbol, e.g. "700.HK".
    pub symbol: String,
    /// Broker participant number
    pub broker_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BrokerHoldingParam {
    /// Security symbol, e.g. "700.HK".
    pub symbol: String,
    /// Window: `rct_N` is the last N days.
    #[schemars(extend("enum" = BROKER_HOLDING_PERIOD_VALUES, "default" = "rct_1"))]
    pub period: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AhPremiumParam {
    /// Security symbol, e.g. "700.HK".
    pub symbol: String,
    /// K-line period. `60m` is one hour.
    #[schemars(extend("enum" = AH_PREMIUM_PERIOD_VALUES, "default" = "day"))]
    pub period: Option<String>,
    /// Number of K-lines to return (default: 100)
    #[schemars(range(min = 1, max = 1000))]
    pub count: Option<u32>,
}

/// The `period` values `broker_holding` forwards upstream as its `type`.
pub const BROKER_HOLDING_PERIOD_VALUES: &[&str] = &["rct_1", "rct_5", "rct_20", "rct_60"];

/// The `period` values [`ah_premium_line_type`] maps, most used first.
pub const AH_PREMIUM_PERIOD_VALUES: &[&str] = &[
    "day", "week", "month", "1m", "5m", "15m", "30m", "60m", "year",
];

/// The upstream `line_type` of an `ah_premium` period. Any other period is
/// refused with the accepted values, rather than quietly read as a day.
fn ah_premium_line_type(period: &str) -> Result<&'static str, McpError> {
    Ok(match period {
        "1m" => "1",
        "5m" => "5",
        "15m" => "15",
        "30m" => "30",
        "60m" => "60",
        "day" => "1000",
        "week" => "2000",
        "month" => "3000",
        "year" => "4000",
        other => {
            return Err(McpError::invalid_params(
                format!(
                    "invalid period: '{other}', expected one of: {}",
                    AH_PREMIUM_PERIOD_VALUES.join(", ")
                ),
                None,
            ));
        }
    })
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct IndexSymbolParam {
    /// Index symbol, e.g. "HSI.HK"
    pub symbol: String,
}

fn trade_status_label(code: i64) -> &'static str {
    i32::try_from(code)
        .map(longbridge::market::TradeStatus::from)
        .unwrap_or_default()
        .name()
}

pub async fn market_status(mctx: &crate::tools::McpContext) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let raw: String = client
        .request(Method::GET, "/v1/quote/market-status")
        .response::<String>()
        .send()
        .await
        .map_err(|e| Error::longbridge(e.into()))?;

    let mut data: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| Error::Other(e.to_string()))?;

    if let Some(list) = data.get_mut("market_time").and_then(|v| v.as_array_mut()) {
        for item in list.iter_mut() {
            let code = item["trade_status"].as_i64().unwrap_or(0);
            item["trade_status"] = serde_json::json!(trade_status_label(code));
            let delay_code = item["delay_trade_status"].as_i64().unwrap_or(0);
            item["delay_trade_status"] = serde_json::json!(trade_status_label(delay_code));
        }
    }

    convert_unix_paths(
        &mut data,
        &["market_time.*.timestamp", "market_time.*.delay_timestamp"],
    );
    localize_tool_output("market_status", &mut data, None);

    tool_json(&data)
}

pub async fn broker_holding(
    mctx: &crate::tools::McpContext,
    p: BrokerHoldingParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let period = p.period.as_deref().unwrap_or("rct_1");
    // Each entry's `chg` is an integer share delta padded with a fake ".0000"
    // fractional part; strip the trailing zeros (lossless).
    http_get_tool_trimming_zeros(
        &client,
        "/v1/quote/broker-holding",
        &[("symbol", p.symbol.as_str()), ("type", period)],
    )
    .await
}

pub async fn broker_holding_detail(
    mctx: &crate::tools::McpContext,
    p: BrokerHoldingDetailParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    // The share-count delta fields (shares.chg_*) are integers padded with a
    // fake ".0000" fractional part across all rows; strip the trailing zeros
    // (lossless) — they are ~half the bytes of this ~100 KB payload.
    let raw = http_get_tool_trimming_zeros(
        &client,
        "/v1/quote/broker-holding/detail",
        &[("symbol", p.symbol.as_str())],
    )
    .await?;
    let Some(mut value) = raw
        .content
        .first()
        .and_then(|c| c.as_text())
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t.text).ok())
    else {
        return Ok(raw);
    };
    top_broker_holdings(&mut value, p.count.unwrap_or(DEFAULT_BROKER_COUNT).max(1));
    tool_json(&value)
}

pub async fn broker_holding_daily(
    mctx: &crate::tools::McpContext,
    p: BrokerHoldingDailyParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    // `chg` is an integer share delta padded with a fake ".0000"; strip it.
    http_get_tool_trimming_zeros(
        &client,
        "/v1/quote/broker-holding/daily",
        &[
            ("symbol", p.symbol.as_str()),
            ("parti_number", p.broker_id.as_str()),
        ],
    )
    .await
}

pub async fn ah_premium(
    mctx: &crate::tools::McpContext,
    p: AhPremiumParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let line_type = ah_premium_line_type(p.period.as_deref().unwrap_or("day"))?;
    let count_str = p.count.unwrap_or(100).to_string();
    let result = http_get_tool_unix_dropping(
        &client,
        "/v1/quote/ahpremium/klines",
        &[
            ("symbol", p.symbol.as_str()),
            ("line_type", line_type),
            ("line_num", count_str.as_str()),
        ],
        &["klines.*.timestamp"],
        &["price_spread"],
    )
    .await?;
    Ok(localize_result("ah_premium", result, Some(&p.symbol)))
}

/// Hoist the per-bar prior-close fields (`apreclose`, `hpreclose`) out of the
/// `klines` array to the top level.
///
/// These are the A-share and H-share *previous* closing prices: fixed for the
/// whole session by definition, so upstream repeats the identical value on every
/// one of the ~240 minute bars. Lifting them to a single top-level copy is
/// lossless and keeps a stable shape (always hoisted). The FX `currency_rate` is
/// deliberately left per-bar — unlike a prior close it can move intraday.
fn hoist_intraday_prev_closes(value: &mut serde_json::Value) {
    let first = value
        .get("klines")
        .and_then(serde_json::Value::as_array)
        .and_then(|k| k.first());
    let Some(first) = first else {
        return;
    };
    let apreclose = first.get("apreclose").cloned();
    let hpreclose = first.get("hpreclose").cloned();
    if apreclose.is_none() && hpreclose.is_none() {
        return;
    }
    if let Some(bars) = value
        .get_mut("klines")
        .and_then(serde_json::Value::as_array_mut)
    {
        for bar in bars.iter_mut() {
            if let Some(obj) = bar.as_object_mut() {
                obj.remove("apreclose");
                obj.remove("hpreclose");
            }
        }
    }
    if let Some(obj) = value.as_object_mut() {
        if let Some(v) = apreclose {
            obj.insert("apreclose".to_owned(), v);
        }
        if let Some(v) = hpreclose {
            obj.insert("hpreclose".to_owned(), v);
        }
    }
}

pub async fn ah_premium_intraday(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let resp: String = client
        .request(Method::GET, "/v1/quote/ahpremium/timeshares")
        .query_params(vec![("symbol", p.symbol.as_str()), ("days", "1")])
        .response::<String>()
        .send()
        .await
        .map_err(|e| Error::longbridge(e.into()))?;
    let transformed = transform_json(resp.as_bytes()).map_err(Error::Serialize)?;
    let mut value: serde_json::Value =
        serde_json::from_str(&transformed).map_err(Error::Serialize)?;
    convert_unix_paths(&mut value, &["klines.*.timestamp"]);
    localize_tool_output("ah_premium_intraday", &mut value, Some(&p.symbol));
    // `price_spread` is empty on every intraday minute bar.
    crate::serialize::drop_keys(&mut value, &["price_spread"]);
    hoist_intraday_prev_closes(&mut value);
    let json = serde_json::to_string(&value).map_err(Error::Serialize)?;
    Ok(crate::tools::tool_result(json))
}

pub async fn trade_stats(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let raw = http_get_tool_unix(
        &client,
        "/v1/quote/trades-statistics",
        &[("symbol", p.symbol.as_str())],
        &["statistics.timestamp", "statistics.trade_date.*"],
    )
    .await?;
    let json = raw
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.clone())
        .unwrap_or_default();
    let mut value: serde_json::Value = serde_json::from_str(&json).map_err(Error::Serialize)?;
    localize_tool_output("trade_stats", &mut value, Some(&p.symbol));
    // Each price-level `price` (and statistics avgprice/preclose) is padded to a
    // fixed decimal width ("435.400"); strip the trailing zeros (lossless). The
    // RFC3339 trade_date strings are not plain decimals and are left untouched.
    crate::serialize::strip_trailing_zeros(&mut value);
    tool_json(&value)
}

pub async fn anomaly(
    mctx: &crate::tools::McpContext,
    p: AnomalyParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let market_upper = p.market.to_uppercase();
    let count = p.count.unwrap_or(50).min(100).to_string();
    let mut params: Vec<(&str, &str)> = vec![
        ("category", "0"),
        ("size", count.as_str()),
        ("market", market_upper.as_str()),
    ];
    if let Some(ref sym) = p.symbol {
        params.push(("symbol", sym.as_str()));
    }
    // `alert_time` arrives as a raw unix-seconds string (e.g. "1789105515"),
    // which a model cannot interpret; convert it to RFC3339 like every other
    // timestamp field.
    let result = http_get_tool_unix(
        &client,
        "/v1/quote/changes",
        &params,
        &["changes.*.alert_time"],
    )
    .await?;
    Ok(localize_result("anomaly", result, None))
}

pub async fn constituent(
    mctx: &crate::tools::McpContext,
    p: IndexSymbolParam,
) -> Result<CallToolResult, McpError> {
    // ETFs answer with their asset allocation, indexes with their constituents.
    // Only ETFs carry allocation groups -- an index or a plain stock comes back
    // empty -- so ask that source first and let the empty answer route everything
    // else to index-constituents. The order matters: some ETFs (e.g. `SPY.US`)
    // also resolve on index-constituents, so asking that first would shadow the
    // allocation.
    if let Some(result) = etf_asset_allocation(mctx, &p.symbol).await? {
        return tool_json(&result);
    }

    let client = mctx.create_http_client();
    let mut value = http_get_value(
        &client,
        "/v1/quote/index-constituents",
        &constituent_query(&p.symbol),
    )
    .await?;
    // Per-constituent noise: `intro` (long blurb), `market` (derivable from
    // symbol), constant `delay`/`trade_status`.
    drop_keys(&mut value, &["intro", "market", "delay", "trade_status"]);
    fit_constituents(&mut value);
    value_result(&value)
}

/// Most constituents `constituent` asks upstream for. Upstream pages
/// `/v1/quote/index-constituents` with `offset`/`limit` and returns only 20
/// without them (`.NDX.US`: 20 of 101). Probed in production: the limit is
/// honoured with no cap seen (`.IXIC.US` returns all 3377 at 5000). 520 covers
/// the S&P 500 (~503), and that many rows fit in the slimmest row form even
/// with English names longer than the S&P average (~63 bytes a row); a
/// broader index keeps its largest 520.
const CONSTITUENT_LIMIT: &str = "520";

/// The `/v1/quote/index-constituents` query, as the Longbridge CLI sends it
/// (`longbridge-terminal`, `cli/quote.rs` `cmd_constituent`): `offset`,
/// `limit`, `indicator` (the sort key, `ConstituentSort::as_indicator` in
/// `cli/mod.rs`: 1 change, 2 price, 3 turnover, 4 inflow, 5 turnover rate,
/// 6 market cap) and `order` (`ConstituentOrder::as_indicator`: 0 descending,
/// 1 ascending). Largest market cap first, so a capped or trimmed list keeps
/// the members that weigh most. The SDK (`MarketContext::constituent`)
/// sends only `symbol`, which returns upstream's default first page of 20.
fn constituent_query(symbol: &str) -> Vec<(&str, &str)> {
    vec![
        ("symbol", symbol),
        ("offset", "0"),
        ("limit", CONSTITUENT_LIMIT),
        ("indicator", "6"),
        ("order", "0"),
    ]
}

/// A count upstream sends as a JSON number or a numeric string.
fn count_of(value: Option<&serde_json::Value>) -> Option<u64> {
    match value? {
        serde_json::Value::Number(n) => n.as_u64(),
        serde_json::Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Bytes a constituent list may take. The size limit
/// (`response_limit::limit_with`) measures only the result text;
/// `structuredContent` is rebuilt from that text afterwards and `_meta` is
/// not counted. That text is this value re-serialized after the tool returns
/// (`iso_dates`, redundant counter-id removal), so the 2,000 bytes of headroom
/// keep a list sized here clear of the generic trimmer even if the
/// re-serialization comes out slightly longer.
const CONSTITUENT_BYTE_BUDGET: usize = MAX_RESPONSE_BYTES - 2_000;

/// Row fields kept, in order of preference, when the full rows (~234 bytes
/// each in production) do not fit: about 80 and 57 bytes per row with English
/// names. Measured on production `.SPX.US` (499 rows): full 157 KB, the first
/// set 39 KB, the second 28 KB.
const CONSTITUENT_SLIM_FIELDS: &[&[&str]] = &[
    &["symbol", "name", "last_done", "chg"],
    &["symbol", "name", "chg"],
];

/// Serialized size of `value`, in bytes.
fn json_len(value: &serde_json::Value) -> usize {
    serde_json::to_string(value).map_or(usize::MAX, |s| s.len())
}

/// Keeps an index's constituent list under the result limit, so it is never
/// cut by the generic trimmer, and marks what is missing.
///
/// - Rows that fit are left whole. Otherwise every row keeps the first field
///   set of [`CONSTITUENT_SLIM_FIELDS`] that fits, named in `row_fields`.
/// - If even the slimmest rows do not fit (long, e.g. CJK, names), the
///   largest-market-cap prefix that fits is kept and `size_capped: true` set.
/// - `upstream_capped: true` when upstream sent fewer rows than `total` (an
///   index over [`CONSTITUENT_LIMIT`] members).
/// - `returned`, set last, is the number of rows actually in `stocks`, present
///   whenever it is below `total`.
fn fit_constituents(value: &mut serde_json::Value) {
    let Some(received) = value
        .get("stocks")
        .and_then(serde_json::Value::as_array)
        .map(Vec::len)
    else {
        return;
    };
    let total = count_of(value.get("total"));
    let below_total = |n: usize| total.is_some_and(|t| (n as u64) < t);
    let upstream_capped = below_total(received);
    if upstream_capped && let Some(map) = value.as_object_mut() {
        map.insert("upstream_capped".to_owned(), true.into());
    }

    if json_len(value) > CONSTITUENT_BYTE_BUDGET {
        let full = value["stocks"].as_array().cloned().unwrap_or_default();
        for fields in CONSTITUENT_SLIM_FIELDS {
            let rows: Vec<serde_json::Value> = full
                .iter()
                .map(|row| {
                    let kept = fields
                        .iter()
                        .filter_map(|f| row.get(*f).map(|v| ((*f).to_owned(), v.clone())))
                        .collect::<serde_json::Map<_, _>>();
                    serde_json::Value::Object(kept)
                })
                .collect();
            value["stocks"] = serde_json::Value::Array(rows);
            strip_trailing_zeros(&mut value["stocks"]);
            value["row_fields"] = serde_json::json!(fields);
            if json_len(value) <= CONSTITUENT_BYTE_BUDGET {
                break;
            }
        }
    }

    // Bytes `"returned":N` adds when `n` rows are below `total`.
    let returned_len = |n: usize| {
        if below_total(n) {
            r#","returned":"#.len() + n.to_string().len()
        } else {
            0
        }
    };
    let kept = value["stocks"].as_array().map_or(0, Vec::len);
    // Only once every slim tier was tried and the rows, with their markers,
    // still do not fit: keep the largest prefix that does, reserving room for
    // the markers added below.
    if json_len(value) + returned_len(kept) > CONSTITUENT_BYTE_BUDGET
        && let Some(rows) = value["stocks"].as_array()
    {
        let markers = r#","returned":99999,"size_capped":true"#.len();
        let mut used = json_len(value) - json_len(&value["stocks"]) + 2 + markers;
        let keep = rows
            .iter()
            .take_while(|row| {
                used += json_len(row) + 1;
                used <= CONSTITUENT_BYTE_BUDGET
            })
            .count();
        if let Some(rows) = value["stocks"].as_array_mut() {
            rows.truncate(keep);
        }
        value["size_capped"] = true.into();
    }

    let returned = value["stocks"].as_array().map_or(0, Vec::len);
    if below_total(returned) || value.get("size_capped").is_some() {
        value["returned"] = returned.into();
    }
}

/// Fetch an ETF's asset allocation via the SDK `FundamentalContext`.
///
/// Returns `Ok(None)` when the upstream reports no allocation groups, so the
/// caller can fall back to another data source.
async fn etf_asset_allocation(
    mctx: &crate::tools::McpContext,
    symbol: &str,
) -> Result<Option<AssetAllocationResponse>, McpError> {
    let ctx = FundamentalContext::new(mctx.create_config());
    let result = ctx
        .etf_asset_allocation(symbol)
        .await
        .map_err(Error::longbridge)?;
    if result.info.is_empty() {
        Ok(None)
    } else {
        Ok(Some(result))
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct IndustryRankParam {
    /// Market code.
    #[schemars(extend("enum" = MARKET_VALUES))]
    pub market: String,
    /// What to rank industries by: `leading` is the top gainers, `trend` today's
    /// move, `popularity` investor attention.
    #[schemars(extend("enum" = INDUSTRY_RANK_INDICATOR_VALUES, "default" = "leading"))]
    pub indicator: Option<String>,
    /// Number of results to return (default: returns all)
    #[serde(default, deserialize_with = "tolerant_option_usize")]
    #[schemars(range(min = 1, max = 1000))]
    pub limit: Option<usize>,
    /// `single_level` ranks one level of industries; `multi_level` ranks the
    /// industry hierarchy.
    #[schemars(extend("enum" = INDUSTRY_RANK_SORT_TYPE_VALUES, "default" = "single_level"))]
    pub sort_type: Option<String>,
}

/// The `indicator` names `industry_rank` advertises, in the order of their
/// upstream codes `0`–`7`.
pub const INDUSTRY_RANK_INDICATOR_VALUES: &[&str] = &[
    "leading",
    "trend",
    "popularity",
    "market_cap",
    "revenue",
    "revenue_growth",
    "net_income",
    "net_income_growth",
];

/// The `sort_type` names `industry_rank` advertises, in the order of their
/// upstream codes `0`–`1`.
pub const INDUSTRY_RANK_SORT_TYPE_VALUES: &[&str] = &["single_level", "multi_level"];

/// The upstream code of a readable name: its position in `names`
/// (case-insensitive). Anything else, such as the numeric code itself, is
/// forwarded as given.
fn upstream_code(names: &[&str], value: &str) -> String {
    let wanted = value.trim().to_ascii_lowercase();
    names
        .iter()
        .position(|name| *name == wanted)
        .map_or_else(|| value.trim().to_string(), |code| code.to_string())
}

pub async fn industry_rank(
    mctx: &crate::tools::McpContext,
    p: IndustryRankParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let indicator = upstream_code(
        INDUSTRY_RANK_INDICATOR_VALUES,
        p.indicator.as_deref().unwrap_or("0"),
    );
    let sort_type = upstream_code(
        INDUSTRY_RANK_SORT_TYPE_VALUES,
        p.sort_type.as_deref().unwrap_or("0"),
    );
    let mut params: Vec<(&str, &str)> = vec![
        ("market", p.market.as_str()),
        ("indicator", indicator.as_str()),
        ("sort_type", sort_type.as_str()),
    ];
    let limit = p.limit.map(|limit| limit.to_string());
    if let Some(limit) = limit.as_deref() {
        params.push(("limit", limit));
    }
    // Use the raw HTTP response so the industry `symbol` (`IN00258.US`) and the
    // leading stock's fields reach the caller untouched by `transform_json`'s
    // snake_case pass.
    use reqwest::Method;
    let raw: String = client
        .request(Method::GET, "/v1/quote/industry/rank")
        .query_params(params)
        .response::<String>()
        .send()
        .await
        .map_err(|e| Error::longbridge(e.into()))?;
    let mut data: serde_json::Value =
        serde_json::from_str(&raw).map_err(crate::error::Error::Serialize)?;
    // Each row carries the industry `counter_id` (`BK/HK/IN20351`) alongside the
    // equivalent `symbol` (`IN20351.HK`), and the leading stock's
    // `leading_counter_id` (`ST/HK/2672`) alongside `leading_ticker`. Drop the
    // counter_id forms so the response is symbol-based; pass the industry
    // `symbol` to `industry_peers`.
    crate::serialize::drop_keys(&mut data, &["counter_id", "leading_counter_id"]);
    // The response also wraps the real rows in a group element whose own
    // counter_id/symbol/name/chg are blank, and each row carries value_name/
    // value_data/prev_close that are empty unless a value-column indicator (e.g.
    // 市值) was requested. Drop the empty-string fields; they are re-added
    // automatically when an indicator actually populates them.
    crate::serialize::strip_empty_strings(&mut data);
    flatten_blank_industry_groups(&mut data);
    let out = serde_json::to_string(&data).map_err(crate::error::Error::Serialize)?;
    Ok(rmcp::model::CallToolResult::success(vec![
        rmcp::model::ContentBlock::text(out),
    ]))
}

/// Replace each blank group in `items` (no `symbol`, after empty strings are
/// stripped) by the rows under its `lists`. A single-level ranking comes back
/// as one such group holding every industry, so without this `items` has one
/// row with no symbol to pass on. Real groups (multi-level sectors) stay.
fn flatten_blank_industry_groups(data: &mut serde_json::Value) {
    let Some(items) = data
        .get_mut("items")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    let mut flat = Vec::with_capacity(items.len());
    for mut item in items.drain(..) {
        let blank = item.get("symbol").is_none_or(serde_json::Value::is_null);
        match item.get_mut("lists").map(serde_json::Value::take) {
            Some(serde_json::Value::Array(rows)) if blank => flat.extend(rows),
            Some(rows) => {
                item["lists"] = rows;
                flat.push(item);
            }
            None => flat.push(item),
        }
    }
    *items = flat;
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ShortTradesParam {
    /// Security symbol, e.g. "AAPL.US" (US) or "700.HK" (HK). Market is inferred from suffix.
    pub symbol: String,
    /// Query cutoff timestamp in seconds (pass current timestamp for latest data)
    pub last_timestamp: String,
    /// Page size: 1–100 (default: 20)
    #[serde(default, deserialize_with = "tolerant_option_usize")]
    #[schemars(range(min = 1, max = 100))]
    pub page_size: Option<usize>,
}

pub async fn short_trades(
    mctx: &crate::tools::McpContext,
    p: ShortTradesParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let page_size = p.page_size.unwrap_or(20).to_string();
    let is_hk = hk_or_us_symbol(&p.symbol)?;
    let path = if is_hk {
        "/v1/quote/short-trades/hk"
    } else {
        "/v1/quote/short-trades/us"
    };
    let result = http_get_tool_unix(
        &client,
        path,
        &[
            ("symbol", p.symbol.as_str()),
            ("last_timestamp", p.last_timestamp.as_str()),
            ("page_size", page_size.as_str()),
        ],
        &["data.*.timestamp"],
    )
    .await?;
    Ok(localize_result(
        "short_trades",
        normalize_short_trades(result, is_hk),
        Some(&p.symbol),
    ))
}

/// Normalize short_trades response to a unified schema regardless of market.
///
/// Unified data[] item fields:
///   timestamp     RFC3339
///   short_vol     daily short-sale volume (US: total_amount across all venues; HK: amount)
///   rate          decimal ratio (e.g. 0.36 = 36% of total volume was short)
///   close         close price
///   nasdaq_vol    US only — NASDAQ short volume (nus_amount)
///   nyse_vol      US only — NYSE short volume (ny_amount)
///   balance       HK only — outstanding short balance (HKD)
///   market_vol    HK only — total market trading volume for the day (total_amount)
fn normalize_short_trades(
    result: rmcp::model::CallToolResult,
    is_hk: bool,
) -> rmcp::model::CallToolResult {
    let Some(text) = result
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.as_str())
    else {
        return result;
    };
    let Ok(mut d) = serde_json::from_str::<serde_json::Value>(text) else {
        return result;
    };

    if let Some(items) = d.get_mut("data").and_then(|v| v.as_array_mut()) {
        for item in items.iter_mut() {
            let Some(obj) = item.as_object_mut() else {
                continue;
            };
            if is_hk {
                // amount → short_vol
                if let Some(v) = obj.remove("amount") {
                    obj.insert("short_vol".to_string(), v);
                }
                // total_amount → market_vol (HK: this is total market volume, not short volume)
                if let Some(v) = obj.remove("total_amount") {
                    obj.insert("market_vol".to_string(), v);
                }
            } else {
                // total_amount → short_vol (US: total short volume across all venues)
                if let Some(v) = obj.remove("total_amount") {
                    obj.insert("short_vol".to_string(), v);
                }
                // nus_amount → nasdaq_vol
                if let Some(v) = obj.remove("nus_amount") {
                    obj.insert("nasdaq_vol".to_string(), v);
                }
                // ny_amount → nyse_vol
                if let Some(v) = obj.remove("ny_amount") {
                    obj.insert("nyse_vol".to_string(), v);
                }
            }
        }
    }

    // HK `balance` is an integer HKD amount padded to two decimals (e.g.
    // "1532490080.00"); strip the trailing zeros (lossless).
    crate::serialize::strip_trailing_zeros(&mut d);
    let Ok(json) = serde_json::to_string(&d) else {
        return result;
    };
    crate::tools::tool_result(json)
}

/// Pagination cursor returned by `top_movers`; pass it back verbatim to fetch the next page.
#[derive(Debug, Deserialize, Serialize)]
pub struct TopMoversNextParams {
    /// Event IDs already seen in previous pages.
    pub visited: Vec<String>,
}

/// Inlined JSON Schema for `next_params`.
///
/// Emitted by hand (not derived from [`TopMoversNextParams`]) so the manifest
/// stays OpenAI-function-calling compatible: a concrete object with enumerated
/// fields — no `$ref`/`$defs`, and no `anyOf`/nullable union that OpenAI's
/// strict mode collapses.
fn next_params_schema(_: &mut rmcp::schemars::SchemaGenerator) -> rmcp::schemars::Schema {
    rmcp::schemars::json_schema!({
        "type": "object",
        "description": "Pagination cursor from the previous response. Pass its next_params back verbatim to fetch the next page; omit for the first page.",
        "properties": {
            "visited": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Event IDs already seen in previous pages. Pass back verbatim from the previous response — do not fabricate."
            }
        },
        "required": ["visited"]
    })
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StockEventsParam {
    /// Markets to include. Omit to return all markets.
    #[serde(default, deserialize_with = "tolerant_option_csv")]
    #[schemars(extend(
        "type" = "array",
        "items" = {"type": "string", "enum": MARKET_VALUES},
        "maxItems" = 4,
        "uniqueItems" = true
    ))]
    pub markets: Option<String>,
    /// Sort order: `popularity` is most viewed first, `change` the largest price
    /// move first, `time` the most recent first.
    #[schemars(extend("enum" = TOP_MOVERS_SORT_VALUES, "default" = "popularity"))]
    pub sort: Option<String>,
    /// Date to query in "YYYY-MM-DD" format. Omit for today's movers.
    pub date: Option<String>,
    /// Number of events to return per page (default: 10, max: 100)
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<u32>,
    /// Pagination cursor from previous response next_params field.
    /// Pass the entire next_params object returned by the previous call to get the next page.
    /// Omit for the first page.
    #[serde(default)]
    #[schemars(schema_with = "next_params_schema")]
    pub next_params: Option<TopMoversNextParams>,
}

/// The `sort` names `top_movers` advertises.
pub const TOP_MOVERS_SORT_VALUES: &[&str] = &["popularity", "change", "time"];

/// The upstream sort code of a `top_movers` `sort`: a readable name or the
/// numeric code itself (`0`–`2`). Anything else is refused with the accepted
/// values, rather than quietly sorted by popularity.
fn top_movers_sort(sort: Option<&str>) -> Result<u32, McpError> {
    let Some(sort) = sort.map(str::trim) else {
        return Ok(2);
    };
    match sort.to_ascii_lowercase().as_str() {
        "popularity" | "2" => Ok(2),
        "change" | "1" => Ok(1),
        "time" | "0" => Ok(0),
        _ => Err(McpError::invalid_params(
            format!(
                "invalid sort: '{sort}', expected one of: {}",
                TOP_MOVERS_SORT_VALUES.join(", ")
            ),
            None,
        )),
    }
}

pub async fn top_movers(
    mctx: &crate::tools::McpContext,
    p: StockEventsParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    // ~2.6KB per event: 20 was ~51KB, past one tool result.
    let limit = p.limit.unwrap_or(10);
    let sort = top_movers_sort(p.sort.as_deref())?;
    let markets: Vec<serde_json::Value> = p
        .markets
        .as_deref()
        .unwrap_or("")
        .split(',')
        .filter(|s| !s.is_empty())
        .map(|s| serde_json::Value::String(s.trim().to_uppercase()))
        .collect();
    let mut body = serde_json::json!({
        "limit": limit,
        "sort": sort,
        "markets": markets,
        "next_params": p.next_params.map_or_else(|| serde_json::json!({}), |v| serde_json::to_value(v).unwrap_or_default()),
    });
    if let Some(ref d) = p.date {
        body["date"] = serde_json::Value::String(d.clone());
    }
    // Per-event stock display noise: `profile` (~150-word paragraph), `logo`
    // (URL), `full_name` (== name), and constant `latency`/`duplicate` flags.
    let result = crate::tools::support::http_client::http_post_tool_unix_dropping(
        &client,
        "/v1/quote/market/stock-events",
        body,
        &["events.*.timestamp"],
        &["profile", "logo", "full_name", "latency", "duplicate"],
    )
    .await?;
    Ok(localize_result("top_movers", result, None))
}

/// Get available rank tab category configurations.
pub async fn rank_categories(mctx: &crate::tools::McpContext) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let result = http_get_tool(&client, "/v1/quote/market/rank/categories", &[]).await?;
    Ok(strip_ib_prefix_from_rank_keys(result))
}

/// Strip the "ib_" prefix from all `key` fields inside rank category tags.
/// rank_list auto-prepends "ib_" before sending to the API, so the prefix
/// is an implementation detail that should not be exposed to callers.
fn strip_ib_prefix_from_rank_keys(
    result: rmcp::model::CallToolResult,
) -> rmcp::model::CallToolResult {
    let Some(text) = result
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.as_str())
    else {
        return result;
    };
    let Ok(mut d) = serde_json::from_str::<serde_json::Value>(text) else {
        return result;
    };
    fn strip_key(v: &mut serde_json::Value) {
        if let Some(k) = v.get("key").and_then(|k| k.as_str()) {
            let stripped = k.strip_prefix("ib_").unwrap_or(k).to_string();
            if let Some(obj) = v.as_object_mut() {
                obj.insert("key".to_string(), serde_json::Value::String(stripped));
            }
        }
        for field in ["second_tags"] {
            if let Some(arr) = v.get_mut(field).and_then(|v| v.as_array_mut()) {
                for item in arr.iter_mut() {
                    strip_key(item);
                }
            }
        }
    }
    if let Some(tags) = d.get_mut("first_tags").and_then(|v| v.as_array_mut()) {
        for tag in tags.iter_mut() {
            strip_key(tag);
        }
    }
    let Ok(json) = serde_json::to_string(&d) else {
        return result;
    };
    crate::tools::tool_result(json)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RankListParam {
    /// Tab key from rank_categories second_tags[].key, e.g. "hot_all-us" (US total heat),
    /// "hot_up-hk" (HK rising heat), "trade_heat-us" (US hot trades).
    /// The "ib_" prefix is stripped from rank_categories keys and added back automatically.
    /// A key without a market suffix (e.g. "hot_all") gets one from `market`.
    pub key: String,
    /// Market override. The key's market suffix wins (e.g. "hot_all-hk" → HK).
    #[schemars(extend("enum" = MARKET_VALUES, "default" = "US"))]
    pub market: Option<String>,
    /// Number of results to return (default: 20; capped by the board's own length, typically 50)
    // Published as `size` before the parameter dictionary.
    #[serde(alias = "size")]
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<u32>,
    /// Whether to include related news articles (default: false)
    pub need_article: Option<bool>,
}

pub async fn rank_list(
    mctx: &crate::tools::McpContext,
    p: RankListParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let need_article = p.need_article.unwrap_or(false).to_string();
    let (key, key_market) = rank_key_and_market(&p.key, p.market.as_deref());
    // The endpoint takes no page-size parameter and always returns its full
    // board (e.g. 50 rows), so `limit` is applied here after the fetch.
    let size = p.limit.unwrap_or(20) as usize;
    let raw: String = client
        .request(Method::GET, "/v1/quote/market/rank/list")
        .query_params(vec![
            ("key", key.as_str()),
            ("delay_bmp", "false"),
            ("need_article", need_article.as_str()),
            ("market", key_market.as_str()),
        ])
        .response::<String>()
        .send()
        .await
        .map_err(|e| Error::longbridge(e.into()))?;
    let json = transform_json(raw.as_bytes()).map_err(Error::Serialize)?;
    let mut value: serde_json::Value = serde_json::from_str(&json).map_err(Error::Serialize)?;
    truncate_rank_list_rows(&mut value, size);
    trim_rank_list_rows(&mut value);
    tool_json(&value)
}

/// Resolve the upstream board key and market for `rank_list`.
///
/// The key gets its "ib_" prefix back. The market comes from the key's suffix
/// (e.g. "hot_all-hk" → HK), then the `market` argument, then US. A key
/// without a market suffix (e.g. the `hot_all` group name from
/// rank_categories) names no board upstream, so the resolved market is
/// appended to it.
fn rank_key_and_market(key: &str, market: Option<&str>) -> (String, String) {
    let key = key.trim();
    let key = key.strip_prefix("ib_").unwrap_or(key);
    let suffix = key
        .rsplit_once('-')
        .map(|(_, m)| m.to_uppercase())
        .filter(|m| matches!(m.as_str(), "US" | "HK" | "CN" | "SG"));
    match suffix {
        Some(m) => (format!("ib_{key}"), m),
        None => {
            let m = market
                .map(|m| m.trim().to_uppercase())
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| "US".to_string());
            (format!("ib_{key}-{}", m.to_lowercase()), m)
        }
    }
}

/// Keep only the first `size` rows of a `rank_list` response.
fn truncate_rank_list_rows(value: &mut serde_json::Value, size: usize) {
    if let Some(rows) = value
        .get_mut("lists")
        .and_then(serde_json::Value::as_array_mut)
    {
        rows.truncate(size);
    }
}

/// Trim each `rank_list` row: gate the extended-session price/change on their
/// flags, then drop the fields with no analytic value.
///
/// `pre_post_price`/`pre_post_chg` are the pre/post-market quote & move, valid
/// only while `is_pre_post` is set (== 1 during an extended session); likewise
/// `extend_price`/`extend_chg` with `extend_state`. Outside those sessions the
/// fields hold a stale/placeholder value, so they are dropped per-row rather
/// than surfacing a misleading number (in particular a bare `"0"`). `code`
/// (== symbol without suffix), `market` (single-market query), `delay`, the
/// flags themselves, the editorial `intro`, and the `article` object carry
/// nothing analytic and are always dropped.
fn trim_rank_list_rows(value: &mut serde_json::Value) {
    fn active(obj: &serde_json::Map<String, serde_json::Value>, flag: &str) -> bool {
        obj.get(flag)
            .is_some_and(|v| v.as_i64().is_some_and(|n| n != 0) || v.as_bool() == Some(true))
    }
    let Some(rows) = value
        .get_mut("lists")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    for row in rows.iter_mut() {
        let Some(obj) = row.as_object_mut() else {
            continue;
        };
        if !active(obj, "is_pre_post") {
            obj.remove("pre_post_price");
            obj.remove("pre_post_chg");
        }
        if !active(obj, "extend_state") {
            obj.remove("extend_price");
            obj.remove("extend_chg");
        }
        for k in [
            "code",
            "market",
            "delay",
            "is_pre_post",
            "extend_state",
            "article",
            "intro",
        ] {
            obj.remove(k);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn constituent_asks_upstream_for_every_member_up_to_the_limit() {
        let query = constituent_query(".NDX.US");
        let get = |key: &str| {
            query
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| *v)
                .unwrap_or_else(|| panic!("query must carry {key}"))
        };
        assert_eq!(get("symbol"), ".NDX.US", "symbol is forwarded");
        assert_eq!(get("offset"), "0", "starts at the first member");
        assert_eq!(
            get("limit"),
            CONSTITUENT_LIMIT,
            "without a limit upstream returns only 20"
        );
        assert_eq!(get("indicator"), "6", "largest market cap first");
    }

    #[test]
    fn constituent_marks_an_upstream_cap() {
        for total in [serde_json::json!(3377), serde_json::json!("3377")] {
            let mut value = serde_json::json!({"total": total, "stocks": [{"symbol": "AAPL.US"}]});
            fit_constituents(&mut value);
            assert_eq!(value["returned"], 1, "returned counts stocks");
            assert_eq!(value["upstream_capped"], true, "fewer stocks than total");
            assert!(
                value.get("truncated").is_none(),
                "not the generic marker's name"
            );
            assert!(value.get("size_capped").is_none(), "nothing cut to fit");
        }
    }

    #[test]
    fn constituent_leaves_a_complete_list_unmarked() {
        let complete = serde_json::json!({"total": "1", "stocks": [{"symbol": "AAPL.US"}]});
        let mut value = complete.clone();
        fit_constituents(&mut value);
        assert_eq!(value, complete, "a complete list is unchanged");
        let etf = serde_json::json!({"info": []});
        let mut value = etf.clone();
        fit_constituents(&mut value);
        assert_eq!(value, etf, "an ETF allocation is unchanged");
    }

    /// An index response of `n` rows shaped like production's (~234 bytes per
    /// row) with the given symbol and name per row.
    fn constituent_rows(n: usize, row: impl Fn(usize) -> (String, String)) -> serde_json::Value {
        let stocks: Vec<serde_json::Value> = (0..n)
            .map(|i| {
                let (symbol, name) = row(i);
                serde_json::json!({
                    "symbol": symbol,
                    "name": name,
                    "last_done": "1234.560",
                    "prev_close": "1220.120",
                    "chg": "-0.0123",
                    "inflow": "-21258315",
                    "balance": "4460035088",
                    "amount": "12929927",
                    "total_shares": "14532182000",
                    "circulating_shares": "14507516901",
                    "tags": ["Top Mkt Cap"],
                })
            })
            .collect();
        serde_json::json!({
            "total": n, "rise_num": 250, "fall_num": 240, "flat_num": 13, "stocks": stocks
        })
    }

    /// Names longer than the S&P 500's average (11.7 bytes).
    fn english_row(i: usize) -> (String, String) {
        (format!("Z{i:03}.US"), format!("Example Corp {i:03}"))
    }

    #[test]
    fn an_s_and_p_sized_constituent_list_fits_whole() {
        let mut value = constituent_rows(503, english_row);
        let full = json_len(&value);
        assert!(full > MAX_RESPONSE_BYTES, "full rows overflow: {full}");
        fit_constituents(&mut value);
        assert!(
            json_len(&value) <= CONSTITUENT_BYTE_BUDGET,
            "503 slimmed rows fit: {}",
            json_len(&value)
        );
        let stocks = value["stocks"].as_array().expect("stocks");
        assert_eq!(stocks.len(), 503, "every member is kept");
        assert!(
            stocks.iter().all(|row| row.get("symbol").is_some()
                && row.get("name").is_some()
                && row.get("chg").is_some()
                && row.get("total_shares").is_none()),
            "rows keep the essentials only"
        );
        assert!(value["row_fields"].is_array(), "the kept fields are named");
        assert!(value.get("returned").is_none(), "nothing is missing");
        assert_eq!(value["total"], 503, "totals are untouched");
    }

    #[test]
    fn a_full_request_of_english_rows_fits_whole() {
        let limit: usize = CONSTITUENT_LIMIT.parse().expect("a number");
        let mut value = constituent_rows(limit, english_row);
        fit_constituents(&mut value);
        assert_eq!(
            value["stocks"].as_array().map(Vec::len),
            Some(limit),
            "CONSTITUENT_LIMIT rows fit in the slimmest form"
        );
        assert!(value.get("size_capped").is_none(), "no row cut to fit");
    }

    #[test]
    fn long_cjk_names_are_cut_to_fit_and_counted() {
        let mut value = constituent_rows(520, |i| {
            (
                format!("{:06}.SH", 600_000 + i),
                format!("中华人民共和国测试股份有限公司{i}"),
            )
        });
        fit_constituents(&mut value);
        let text = serde_json::to_string(&value).expect("serializes");
        assert!(
            text.len() <= CONSTITUENT_BYTE_BUDGET,
            "the result fits the budget: {}",
            text.len()
        );
        let kept = value["stocks"].as_array().map_or(0, Vec::len);
        assert!(kept > 0 && kept < 520, "some rows are cut: {kept}");
        assert_eq!(
            value["returned"], kept,
            "returned is the rows actually kept"
        );
        assert_eq!(value["size_capped"], true, "cut to fit is marked");
        assert!(value.get("upstream_capped").is_none(), "upstream sent all");
        assert_eq!(
            value["stocks"][0]["symbol"], "600000.SH",
            "the largest (first) members are kept"
        );
    }

    #[test]
    fn a_list_just_under_the_budget_is_not_cut() {
        // Full rows that fit with less room to spare than the markers take.
        let mut value = constituent_rows(120, english_row);
        value.as_object_mut().expect("object").remove("total");
        let gap = CONSTITUENT_BYTE_BUDGET - json_len(&value);
        let padded = "x".repeat(gap - 10);
        value["stocks"][0]["name"] = format!("Example Corp 000{padded}").into();
        assert!(
            json_len(&value) > CONSTITUENT_BYTE_BUDGET - 36
                && json_len(&value) <= CONSTITUENT_BYTE_BUDGET,
            "within the marker window: {}",
            json_len(&value)
        );
        let before = value.clone();
        fit_constituents(&mut value);
        assert_eq!(value, before, "a list that fits is neither slimmed nor cut");
    }

    #[test]
    fn a_size_capped_list_without_total_still_counts_its_rows() {
        let mut value = constituent_rows(520, |i| {
            (
                format!("{:06}.SH", 600_000 + i),
                format!("中华人民共和国测试股份有限公司{i}"),
            )
        });
        value.as_object_mut().expect("object").remove("total");
        fit_constituents(&mut value);
        assert_eq!(value["size_capped"], true, "rows were cut to fit");
        let kept = value["stocks"].as_array().map_or(0, Vec::len);
        assert_eq!(
            value["returned"], kept,
            "returned is written without a total"
        );
        assert!(json_len(&value) <= CONSTITUENT_BYTE_BUDGET, "still fits");
    }

    #[test]
    fn a_constituent_list_that_fits_keeps_its_full_rows() {
        let mut value = constituent_rows(101, english_row);
        let before = value.clone();
        fit_constituents(&mut value);
        assert_eq!(value, before, "an NDX-sized list is returned whole");
    }

    #[test]
    fn rank_list_accepts_size_for_limit() {
        let p: super::RankListParam =
            serde_json::from_value(serde_json::json!({"key": "hot_all-us", "size": 5}))
                .expect("size must still deserialize");
        assert_eq!(p.limit, Some(5), "size fills limit");
    }

    use super::{
        AH_PREMIUM_PERIOD_VALUES, CONSTITUENT_BYTE_BUDGET, CONSTITUENT_LIMIT,
        INDUSTRY_RANK_INDICATOR_VALUES, INDUSTRY_RANK_SORT_TYPE_VALUES, MAX_RESPONSE_BYTES,
        TOP_MOVERS_SORT_VALUES, ah_premium_line_type, constituent_query, fit_constituents,
        flatten_blank_industry_groups, hoist_intraday_prev_closes, json_len, rank_key_and_market,
        top_broker_holdings, top_movers_sort, trade_status_label, upstream_code,
    };

    #[test]
    fn every_advertised_ah_premium_period_maps_to_its_line_type() {
        let expected = ["1000", "2000", "3000", "1", "5", "15", "30", "60", "4000"];
        assert_eq!(
            AH_PREMIUM_PERIOD_VALUES.len(),
            expected.len(),
            "one line type per advertised period"
        );
        for (period, line_type) in AH_PREMIUM_PERIOD_VALUES.iter().zip(expected) {
            assert_eq!(
                ah_premium_line_type(period).expect("an advertised period maps"),
                line_type,
                "period {period} must map to line_type {line_type}"
            );
        }
        for period in ["1h", "1M", "daily"] {
            let error = ah_premium_line_type(period).expect_err("an unknown period is refused");
            assert!(
                error.message.contains("expected one of: day, week"),
                "{period}: {}",
                error.message
            );
        }
    }

    #[test]
    fn industry_rank_flattens_the_blank_group_of_a_single_level_ranking() {
        let mut data = serde_json::json!({"items": [
            {"lists": [{"symbol": "IN1.US", "name": "A"}, {"symbol": "IN2.US", "name": "B"}]}
        ]});
        flatten_blank_industry_groups(&mut data);
        assert_eq!(
            data["items"],
            serde_json::json!([{"symbol": "IN1.US", "name": "A"}, {"symbol": "IN2.US", "name": "B"}]),
            "the industries become the items"
        );

        let mut sectors = serde_json::json!({"items": [
            {"symbol": "S1.HK", "name": "Tech", "lists": [{"symbol": "IN3.HK"}]}
        ]});
        let before = sectors.clone();
        flatten_blank_industry_groups(&mut sectors);
        assert_eq!(sectors, before, "a real sector group keeps its rows");
    }

    #[test]
    fn industry_rank_maps_readable_names_and_keeps_codes() {
        let indicators: Vec<String> = INDUSTRY_RANK_INDICATOR_VALUES
            .iter()
            .map(|name| upstream_code(INDUSTRY_RANK_INDICATOR_VALUES, name))
            .collect();
        assert_eq!(
            indicators,
            ["0", "1", "2", "3", "4", "5", "6", "7"],
            "indicator names must map to codes 0-7 in order"
        );
        assert_eq!(
            upstream_code(INDUSTRY_RANK_INDICATOR_VALUES, "Market_Cap"),
            "3",
            "names are case-insensitive"
        );
        for code in ["0", "3", "7"] {
            assert_eq!(
                upstream_code(INDUSTRY_RANK_INDICATOR_VALUES, code),
                code,
                "a numeric indicator code is forwarded as given"
            );
        }
        assert_eq!(
            upstream_code(INDUSTRY_RANK_SORT_TYPE_VALUES, "single_level"),
            "0",
            "single_level is sort_type 0"
        );
        assert_eq!(
            upstream_code(INDUSTRY_RANK_SORT_TYPE_VALUES, "multi_level"),
            "1",
            "multi_level is sort_type 1"
        );
        assert_eq!(
            upstream_code(INDUSTRY_RANK_SORT_TYPE_VALUES, "1"),
            "1",
            "a numeric sort_type code is forwarded as given"
        );
    }

    #[test]
    fn size_params_take_integers_or_numeric_strings() {
        for limit in [serde_json::json!(5), serde_json::json!("5")] {
            let p: super::IndustryRankParam =
                serde_json::from_value(serde_json::json!({"market": "US", "limit": limit}))
                    .expect("industry_rank limit deserializes");
            assert_eq!(p.limit, Some(5), "limit {limit} is the integer 5");
        }
        for page_size in [serde_json::json!(30), serde_json::json!("30")] {
            let p: super::ShortTradesParam = serde_json::from_value(serde_json::json!({
                "symbol": "AAPL.US", "last_timestamp": "0", "page_size": page_size
            }))
            .expect("short_trades page_size deserializes");
            assert_eq!(
                p.page_size,
                Some(30),
                "page_size {page_size} is the integer 30"
            );
        }
        for (tool, param, max) in [
            ("industry_rank", "limit", 1000),
            ("short_trades", "page_size", 100),
        ] {
            let schema = tool_schema(tool);
            let property = &schema["properties"][param];
            assert_eq!(
                property["type"], "integer",
                "{tool}.{param} is published as an integer: {property}"
            );
            assert_eq!(
                property["maximum"], max,
                "{tool}.{param} publishes its maximum"
            );
        }
    }

    #[test]
    fn top_movers_markets_schema_is_an_array_without_a_null_default() {
        let schema = tool_schema("top_movers");
        let markets = &schema["properties"]["markets"];
        assert_eq!(markets["type"], "array", "markets is an array: {markets}");
        assert!(
            markets.get("default").is_none(),
            "a null default contradicts type array: {markets}"
        );
        let p: super::StockEventsParam =
            serde_json::from_value(serde_json::json!({"markets": ["hk", "US"]}))
                .expect("an array of markets deserializes");
        assert_eq!(
            p.markets.as_deref(),
            Some("hk,US"),
            "an array is read as a list"
        );
        let p: super::StockEventsParam =
            serde_json::from_value(serde_json::json!({})).expect("markets may be omitted");
        assert_eq!(p.markets, None, "no markets means all markets");
    }

    fn tool_schema(name: &str) -> serde_json::Value {
        let tool = crate::tools::all_tools_full_cached()
            .iter()
            .find(|tool| tool.name == name)
            .expect("the tool is registered");
        serde_json::Value::Object((*tool.input_schema).clone())
    }

    #[test]
    fn top_movers_sort_maps_readable_names_and_keeps_codes() {
        let codes: Vec<u32> = TOP_MOVERS_SORT_VALUES
            .iter()
            .map(|name| top_movers_sort(Some(name)).expect("an advertised sort maps"))
            .collect();
        assert_eq!(codes, [2, 1, 0], "sort names must map to their codes");
        assert_eq!(
            top_movers_sort(None).expect("no sort is the default"),
            2,
            "default is popularity"
        );
        assert_eq!(
            top_movers_sort(Some("Time")).expect("case does not matter"),
            0,
            "names are case-insensitive"
        );
        for (code, expected) in [("0", 0), ("1", 1), ("2", 2)] {
            assert_eq!(
                top_movers_sort(Some(code)).expect("a numeric code maps"),
                expected,
                "numeric sort code {code} is still accepted"
            );
        }
        for unknown in ["hot", "3"] {
            let error = top_movers_sort(Some(unknown)).expect_err("an unknown sort is refused");
            assert!(
                error
                    .message
                    .contains("expected one of: popularity, change, time"),
                "{unknown}: {}",
                error.message
            );
        }
    }

    #[test]
    fn top_broker_holdings_keeps_the_largest_holders() {
        let mut v = serde_json::json!({"list": [
            {"name": "small", "shares": {"value": "26000"}},
            {"name": "big", "shares": {"value": "4200000000"}},
            {"name": "mid", "shares": {"value": "1500000"}}
        ]});
        top_broker_holdings(&mut v, 2);
        let names: Vec<_> = v["list"]
            .as_array()
            .expect("list stays an array")
            .iter()
            .map(|r| r["name"].clone())
            .collect();
        assert_eq!(
            names,
            ["big", "mid"],
            "the largest holders must come first and survive the cut"
        );
    }

    #[test]
    fn rank_key_keeps_its_own_market_suffix() {
        assert_eq!(
            rank_key_and_market("hot_all-hk", Some("US")),
            ("ib_hot_all-hk".to_string(), "HK".to_string()),
            "the key's suffix must win over the market argument"
        );
        assert_eq!(
            rank_key_and_market("ib_trade_heat-us", None),
            ("ib_trade_heat-us".to_string(), "US".to_string()),
            "an already prefixed key must not be prefixed twice"
        );
    }

    #[test]
    fn rank_key_without_suffix_gets_the_market_appended() {
        assert_eq!(
            rank_key_and_market("hot_all", Some("hk")),
            ("ib_hot_all-hk".to_string(), "HK".to_string()),
            "a group key must be completed from the market argument"
        );
        assert_eq!(
            rank_key_and_market("hot_all", None),
            ("ib_hot_all-us".to_string(), "US".to_string()),
            "a group key with no market must default to US"
        );
    }

    #[test]
    fn truncate_rank_list_keeps_first_rows() {
        let rows: Vec<_> = (0..50)
            .map(|i| serde_json::json!({"symbol": format!("S{i}.US")}))
            .collect();
        let mut v = serde_json::json!({"lists": rows});
        super::truncate_rank_list_rows(&mut v, 2);
        assert_eq!(
            v["lists"],
            serde_json::json!([{"symbol": "S0.US"}, {"symbol": "S1.US"}])
        );
    }

    #[test]
    fn trim_rank_list_gates_extended_prices_on_their_flags() {
        let mut v = serde_json::json!({"lists": [
            // Extended session active (flags == 1): the after-hours quote is kept.
            {"symbol": "NVDA.US", "last_done": "210.960", "is_pre_post": 1,
             "pre_post_price": "212.417", "pre_post_chg": "0.0069",
             "extend_state": 1, "extend_price": "212.417", "extend_chg": "0.0069",
             "code": "NVDA", "market": "US", "delay": false, "intro": "chip", "article": null},
            // Regular hours (flags == 0): the stale extended fields are dropped,
            // so a bare "0" can never be surfaced as an after-hours price.
            {"symbol": "AAPL.US", "last_done": "333.080", "is_pre_post": 0,
             "pre_post_price": "0", "pre_post_chg": "0",
             "extend_state": 0, "extend_price": "0", "extend_chg": "0"}
        ]});
        super::trim_rank_list_rows(&mut v);

        let a = &v["lists"][0];
        assert_eq!(
            a["pre_post_price"], "212.417",
            "active session keeps pre_post_price"
        );
        assert_eq!(
            a["extend_price"], "212.417",
            "active session keeps extend_price"
        );
        assert_eq!(a["last_done"], "210.960", "core fields kept");
        for k in [
            "code",
            "market",
            "delay",
            "is_pre_post",
            "extend_state",
            "article",
            "intro",
        ] {
            assert!(a.get(k).is_none(), "{k} must be dropped");
        }

        let b = &v["lists"][1];
        assert!(
            b.get("pre_post_price").is_none(),
            "inactive session drops pre_post_price (no misleading 0)"
        );
        assert!(
            b.get("extend_price").is_none(),
            "inactive session drops extend_price"
        );
        assert_eq!(b["last_done"], "333.080", "core fields kept");
    }

    #[test]
    fn hoist_intraday_prev_closes_lifts_prior_closes_and_keeps_live_fields() {
        let mut v = serde_json::json!({
            "klines": [
                {"aprice": "55.160", "apreclose": "52.890", "hprice": "53.750",
                 "hpreclose": "56.250", "currency_rate": "0.855300",
                 "ahpremium_rate": "-0.166563", "timestamp": "2026-09-11T01:30:00Z"},
                {"aprice": "54.810", "apreclose": "52.890", "hprice": "53.550",
                 "hpreclose": "56.250", "currency_rate": "0.855300",
                 "ahpremium_rate": "-0.164362", "timestamp": "2026-09-11T01:31:00Z"}
            ]
        });
        hoist_intraday_prev_closes(&mut v);

        // Prior closes are lifted once to the top level.
        assert_eq!(v["apreclose"], "52.890", "A-share prior close is hoisted");
        assert_eq!(v["hpreclose"], "56.250", "H-share prior close is hoisted");
        // …and removed from every bar.
        for bar in v["klines"].as_array().expect("klines is an array") {
            assert!(
                bar.get("apreclose").is_none(),
                "per-bar apreclose is dropped"
            );
            assert!(
                bar.get("hpreclose").is_none(),
                "per-bar hpreclose is dropped"
            );
            // Live per-bar fields stay put — including currency_rate.
            assert!(bar.get("aprice").is_some(), "live aprice is kept");
            assert!(bar.get("hprice").is_some(), "live hprice is kept");
            assert!(
                bar.get("currency_rate").is_some(),
                "currency_rate stays per-bar (it can move intraday)"
            );
            assert!(bar.get("ahpremium_rate").is_some(), "premium rate is kept");
        }
    }

    #[test]
    fn hoist_intraday_prev_closes_tolerates_empty_klines() {
        let mut v = serde_json::json!({ "klines": [] });
        hoist_intraday_prev_closes(&mut v);
        assert_eq!(
            v,
            serde_json::json!({ "klines": [] }),
            "empty input is unchanged"
        );
    }

    /// The labels `market_status` can return are the ones its schema lists.
    #[test]
    fn trade_status_labels_are_the_published_enum() {
        use crate::tools::output::market::MARKET_TRADE_STATUS_VALUES;
        let mut labels: Vec<&str> = (-10..=10_000).map(trade_status_label).collect();
        labels.sort_unstable();
        labels.dedup();
        let mut published = MARKET_TRADE_STATUS_VALUES.to_vec();
        published.sort_unstable();
        assert_eq!(
            labels, published,
            "the schema's enum must be exactly the labels the SDK produces"
        );
    }

    #[test]
    fn trade_status_label_matches_openapi_status() {
        let cases = [
            (101, "Closed"),
            (103, "Morning Break"),
            (106, "Mid-Day Break"),
            (123, "Temporary Break"),
            (202, "Trading"),
            (204, "Closed"),
            (206, "Pre-Market"),
            (210, "Trading"),
            (456, "Unknown"),
        ];

        for (code, expected) in cases {
            assert_eq!(trade_status_label(code), expected, "code {code}");
        }
    }
}
