use longbridge::quote::{
    CalcIndex, RequestCreateWatchlistGroup, RequestUpdateWatchlistGroup, SecuritiesUpdateMode,
};
use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use rmcp::schemars::JsonSchema;
use rmcp::serde::Deserialize;

use crate::error::Error;
use crate::tools::McpContext;
use crate::tools::support::exchange_time::{localize_result, localize_tool_output};
use crate::tools::support::http_client::{
    http_get_tool, http_get_tool_unix, http_get_tool_unix_dropping, http_post_raw,
    http_post_tool_reshape, http_post_value,
};
use crate::tools::support::parse;
use crate::tools::support::parse::{
    CALC_INDEX_VALUES, MARKET_VALUES, PERIOD_VALUES, SECURITY_LIST_CATEGORY_VALUES,
    SORT_ORDER_VALUES, TRADE_SESSIONS_VALUES, WARRANT_EXPIRY_DATE_VALUES,
    WARRANT_PRICE_TYPE_VALUES, WARRANT_SORT_BY_VALUES, WARRANT_STATUS_VALUES, WARRANT_TYPE_VALUES,
};
use crate::tools::support::tolerant::{
    tolerant_bool, tolerant_i64, tolerant_option_string, tolerant_option_usize,
    tolerant_option_vec_i32, tolerant_option_vec_string, tolerant_usize, tolerant_vec_string,
};
use crate::tools::tool_json;
use serde_json::Value;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SymbolsParam {
    /// Security symbols, e.g. ["700.HK", "AAPL.US"].
    #[serde(deserialize_with = "tolerant_vec_string")]
    #[schemars(extend("maxItems" = 500))]
    pub symbols: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct OptionSymbolsParam {
    /// Option contract symbols, e.g. ["AAPL230317P160000.US"]. These are NOT
    /// plain stock symbols — get valid ones from the `symbol` field of each
    /// `option_chain_info_by_date` contract (after listing expiry dates with
    /// `option_chain_expiry_date_list`).
    #[serde(deserialize_with = "tolerant_vec_string")]
    #[schemars(extend("maxItems" = 500))]
    pub symbols: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SymbolParam {
    /// Security symbol, e.g. "700.HK".
    pub symbol: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct IntradayParam {
    /// Security symbol, e.g. "700.HK".
    pub symbol: String,
    /// Trade sessions: `intraday` is regular hours only; `all` adds pre-market and post-market.
    #[schemars(extend("enum" = TRADE_SESSIONS_VALUES, "default" = "intraday"))]
    pub trade_sessions: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SymbolCountParam {
    /// Security symbol, e.g. "700.HK".
    pub symbol: String,
    /// Maximum number of results (max 1000)
    #[serde(deserialize_with = "tolerant_usize")]
    #[schemars(range(min = 1, max = 1000))]
    pub count: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CandlesticksParam {
    /// Security symbol, e.g. "700.HK".
    pub symbol: String,
    /// Candle period. Minute periods are `1m`–`60m` (`60m` is one hour); `120m`–`240m` are 2–4 hours.
    #[serde(default = "default_candlestick_period")]
    #[schemars(extend("enum" = PERIOD_VALUES, "default" = "day"))]
    pub period: String,
    /// Number of candlesticks (optional, max 1000; default 100)
    #[serde(
        default = "default_candlestick_count",
        deserialize_with = "tolerant_usize"
    )]
    #[schemars(range(min = 1, max = 1000))]
    pub count: usize,
    /// Whether to forward-adjust for splits/dividends (default: false / no adjust)
    #[serde(default, deserialize_with = "tolerant_bool")]
    pub forward_adjust: bool,
    /// Trade sessions: `intraday` is regular hours only; `all` adds pre-market and post-market.
    #[serde(default = "default_trade_sessions")]
    #[schemars(extend("enum" = TRADE_SESSIONS_VALUES, "default" = "all"))]
    pub trade_sessions: String,
}

fn default_candlestick_period() -> String {
    "day".to_string()
}

fn default_candlestick_count() -> usize {
    100
}

fn default_trade_sessions() -> String {
    "all".to_string()
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct HistoryCandlesticksByOffsetParam {
    /// Security symbol, e.g. "700.HK".
    pub symbol: String,
    /// Candle period. Minute periods are `1m`–`60m` (`60m` is one hour); `120m`–`240m` are 2–4 hours.
    #[serde(default = "default_candlestick_period")]
    #[schemars(extend("enum" = PERIOD_VALUES, "default" = "day"))]
    pub period: String,
    /// Whether to forward-adjust for splits/dividends (default: false / no adjust)
    #[serde(default, deserialize_with = "tolerant_bool")]
    pub forward_adjust: bool,
    /// Whether to query forward in time (true) or backward (false; default)
    #[serde(default, deserialize_with = "tolerant_bool")]
    pub forward: bool,
    /// Reference time in the exchange's local time: yyyy-mm-ddTHH:MM:SS (seconds ignored) or yyyy-mm-dd (00:00). A bar `timestamp` these tools return is accepted as is (not for crypto, whose exchange clock is unknown); any other UTC offset, such as a trailing Z, is rejected. At a bar's open time that bar is included in both directions; inside a bar, backward includes it and forward starts at the next bar. A bare date means 00:00 of that day; for one day's bars use history_candlesticks_by_date with start_date = end_date. Omit to start from the newest bar.
    pub time: Option<String>,
    /// Number of candlesticks (optional, max 1000; default 100)
    #[serde(
        default = "default_candlestick_count",
        deserialize_with = "tolerant_usize"
    )]
    #[schemars(range(min = 1, max = 1000))]
    pub count: usize,
    /// Trade sessions: `intraday` is regular hours only; `all` adds pre-market and post-market.
    #[serde(default = "default_trade_sessions")]
    #[schemars(extend("enum" = TRADE_SESSIONS_VALUES, "default" = "all"))]
    pub trade_sessions: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct HistoryCandlesticksByDateParam {
    /// Security symbol, e.g. "700.HK".
    pub symbol: String,
    /// Candle period. Minute periods are `1m`–`60m` (`60m` is one hour); `120m`–`240m` are 2–4 hours.
    #[serde(default = "default_candlestick_period")]
    #[schemars(extend("enum" = PERIOD_VALUES, "default" = "day"))]
    pub period: String,
    /// Whether to forward-adjust for splits/dividends (default: false / no adjust)
    #[serde(default, deserialize_with = "tolerant_bool")]
    pub forward_adjust: bool,
    /// Start date (yyyy-mm-dd), the exchange's trading date; for a datetime such as a bar `timestamp`, the date as written is used. Optional
    // Published as `start` before the parameter dictionary.
    #[serde(alias = "start")]
    pub start_date: Option<String>,
    /// End date (yyyy-mm-dd), the exchange's trading date; for a datetime such as a bar `timestamp`, the date as written is used. Optional
    // Published as `end` before the parameter dictionary.
    #[serde(alias = "end")]
    pub end_date: Option<String>,
    /// Trade sessions: `intraday` is regular hours only; `all` adds pre-market and post-market.
    #[serde(default = "default_trade_sessions")]
    #[schemars(extend("enum" = TRADE_SESSIONS_VALUES, "default" = "all"))]
    pub trade_sessions: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MarketParam {
    /// Market code.
    #[schemars(extend("enum" = MARKET_VALUES))]
    pub market: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MarketDateRangeParam {
    /// Market code.
    #[schemars(extend("enum" = MARKET_VALUES))]
    pub market: String,
    /// Start date (yyyy-mm-dd)
    // Published as `start` before the parameter dictionary.
    #[serde(alias = "start")]
    pub start_date: String,
    /// End date (yyyy-mm-dd)
    // Published as `end` before the parameter dictionary.
    #[serde(alias = "end")]
    pub end_date: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct OptionChainByDateParam {
    /// Underlying security symbol, e.g. "AAPL.US".
    pub symbol: String,
    /// Expiry date (yyyy-mm-dd). Required — list the tradable ones with
    /// `option_chain_expiry_date_list`.
    pub date: String,
    /// Return standard contracts only. Omitted or false returns everything,
    /// including the legacy contracts left over from a corporate action
    /// (`standard_attr: "Old"`), which are rarely what a caller wants.
    pub standard_only: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WarrantListParam {
    /// Underlying symbol, e.g. "700.HK"
    pub symbol: String,
    /// Field to sort by.
    #[schemars(extend("enum" = WARRANT_SORT_BY_VALUES, "default" = "Volume"))]
    pub sort_by: Option<String>,
    /// Sort order.
    #[schemars(extend("enum" = SORT_ORDER_VALUES, "default" = "Descending"))]
    pub sort_order: Option<String>,
    /// Filter by warrant type (optional).
    #[schemars(extend(
        "items" = {"type": "string", "enum": WARRANT_TYPE_VALUES},
        "maxItems" = WARRANT_TYPE_VALUES.len()
    ))]
    #[serde(default, deserialize_with = "tolerant_option_vec_string")]
    pub warrant_type: Option<Vec<String>>,
    /// Filter by issuer ID (optional), use issuer_id from warrant_issuers tool
    #[serde(default, deserialize_with = "tolerant_option_vec_i32")]
    #[schemars(extend("maxItems" = 100))]
    pub issuer: Option<Vec<i32>>,
    /// Filter by time to expiry (optional): `LT_3` is under 3 months,
    /// `Between_3_6` 3–6 months, `Between_6_12` 6–12 months, `GT_12` over 12 months.
    #[schemars(extend(
        "items" = {"type": "string", "enum": WARRANT_EXPIRY_DATE_VALUES},
        "maxItems" = WARRANT_EXPIRY_DATE_VALUES.len()
    ))]
    #[serde(default, deserialize_with = "tolerant_option_vec_string")]
    pub expiry_date: Option<Vec<String>>,
    /// Filter by whether the price is inside or outside the bounds (optional). Only for Inline warrants.
    #[schemars(extend(
        "items" = {"type": "string", "enum": WARRANT_PRICE_TYPE_VALUES},
        "maxItems" = WARRANT_PRICE_TYPE_VALUES.len()
    ))]
    #[serde(default, deserialize_with = "tolerant_option_vec_string")]
    pub price_type: Option<Vec<String>>,
    /// Filter by trading status (optional): `PrepareList` is pending listing.
    #[schemars(extend(
        "items" = {"type": "string", "enum": WARRANT_STATUS_VALUES},
        "maxItems" = WARRANT_STATUS_VALUES.len()
    ))]
    #[serde(default, deserialize_with = "tolerant_option_vec_string")]
    pub status: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CalcIndexesParam {
    /// Security symbols, e.g. ["700.HK", "AAPL.US"].
    #[serde(deserialize_with = "tolerant_vec_string")]
    #[schemars(extend("maxItems" = 500))]
    pub symbols: Vec<String>,
    /// Calc indexes to return (optional; omitted or empty returns the default set).
    #[serde(default, deserialize_with = "tolerant_vec_string")]
    #[schemars(extend(
        "items" = {"type": "string", "enum": CALC_INDEX_VALUES},
        "maxItems" = CALC_INDEX_VALUES.len(),
        "default" = DEFAULT_CALC_INDEXES
    ))]
    pub indexes: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CreateWatchlistGroupParam {
    /// Group name
    pub name: String,
    /// Securities to add, e.g. ["700.HK", "AAPL.US"]
    #[serde(default, deserialize_with = "tolerant_option_vec_string")]
    #[schemars(extend("maxItems" = 500))]
    pub securities: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeleteWatchlistGroupParam {
    /// Watchlist group id
    #[serde(deserialize_with = "tolerant_i64")]
    pub id: i64,
    /// Whether to also remove the securities from other groups
    #[serde(deserialize_with = "tolerant_bool")]
    pub purge: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UpdateWatchlistGroupParam {
    /// Watchlist group id
    #[serde(deserialize_with = "tolerant_i64")]
    pub id: i64,
    /// New group name (optional)
    pub name: Option<String>,
    /// Securities list (optional)
    #[serde(default, deserialize_with = "tolerant_option_vec_string")]
    #[schemars(extend("maxItems" = 500))]
    pub securities: Option<Vec<String>>,
    /// How `securities` changes the group: `add` and `remove` change only the listed
    /// securities; `replace` makes the group hold exactly them.
    #[schemars(extend("enum" = WATCHLIST_UPDATE_MODE_VALUES, "default" = "replace"))]
    pub mode: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SecurityListParam {
    /// Market code.
    #[schemars(extend("enum" = MARKET_VALUES))]
    pub market: String,
    /// Omit for every security of the market, warrants and other derivatives
    /// included; `Overnight` for those tradable overnight.
    #[schemars(extend("enum" = SECURITY_LIST_CATEGORY_VALUES))]
    pub category: Option<String>,
    /// Page number, 1-based (default: 1)
    #[serde(default, deserialize_with = "tolerant_option_usize")]
    pub page: Option<usize>,
    /// Records per page (default: 50)
    #[serde(default, deserialize_with = "tolerant_option_usize")]
    #[schemars(range(min = 1, max = 1000))]
    pub count: Option<usize>,
}

pub async fn static_info(
    mctx: &crate::tools::McpContext,
    p: SymbolsParam,
) -> Result<CallToolResult, McpError> {
    use crate::tools::support::us_market::is_us_crypto_symbol;

    let (crypto_symbols, other_symbols): (Vec<String>, Vec<String>) =
        if mctx.dc_region().await == longbridge::DcRegion::Us {
            p.symbols.into_iter().partition(|s| is_us_crypto_symbol(s))
        } else {
            (Vec::new(), p.symbols)
        };

    let mut results: Vec<serde_json::Value> = Vec::new();
    // US-crypto overview is already an HTTP-backed SDK call; keep using it (only
    // spin up a WS context when there are crypto symbols to serve).
    if !crypto_symbols.is_empty() {
        let ctx = mctx.get_quote_context().await;
        for symbol in crypto_symbols {
            let overview = ctx.us_crypto_overview(symbol).await.map_err(|e| {
                mctx.evict_quote_context();
                Error::longbridge(e)
            })?;
            let mut value = serde_json::to_value(&overview).map_err(Error::Serialize)?;
            crate::tools::support::us_normalize::normalize_crypto_profile(&mut value);
            results.push(value);
        }
    }
    if !other_symbols.is_empty() {
        // WS→HTTP (id 503, POST /quote/static-info). Unwrap `secu_static_info`,
        // drop the extra `listing_date`, and fold the `stock_derivatives` int
        // array into the SDK `DerivativeType` bitflags name (`[2]` → `"WARRANT"`).
        let client = mctx.create_http_client();
        let mut arr = http_post_value(
            &client,
            "/quote/static-info",
            serde_json::json!({ "symbol": other_symbols }),
            Some("secu_static_info"),
            &[],
            &["listing_date"],
            &[],
        )
        .await?;
        if let Some(items) = arr.as_array_mut() {
            for it in items.iter_mut() {
                if let Some(obj) = it.as_object_mut()
                    && let Some(sd) = obj.get("stock_derivatives")
                {
                    let bits: u8 = sd
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(serde_json::Value::as_i64)
                                .fold(0u8, |acc, n| acc | (n as u8))
                        })
                        .unwrap_or(0);
                    let dt = longbridge::quote::DerivativeType::from_bits_truncate(bits);
                    if let Ok(v) = serde_json::to_value(dt) {
                        obj.insert("stock_derivatives".to_string(), v);
                    }
                }
            }
        }
        // Upstream's `dividend_yield` holds the dividend per share.
        rename_dividend_per_share(&mut arr);
        if let serde_json::Value::Array(items) = arr {
            results.extend(items);
        }
    }
    // eps/eps_ttm/bps/dividend_per_share arrive with ~16 fractional digits of bogus
    // precision (e.g. eps "27.3458639853059994"); cap at 6 dp. Integer share
    // counts and non-numeric fields are left untouched.
    let mut results = serde_json::Value::Array(results);
    crate::serialize::round_decimals(&mut results, 6);
    tool_json(&results)
}

/// Rename `static_info`'s `dividend_yield` to `dividend_per_share`, keeping
/// the value: upstream fills it with the dividend per share in the trading
/// currency (179.HK: 0.61 = HKD 0.61 a share, a ~4.2% yield at HKD 14.39).
/// Applies to each row of the top-level array.
fn rename_dividend_per_share(value: &mut Value) {
    let Some(rows) = value.as_array_mut() else {
        return;
    };
    for row in rows {
        let Some(obj) = row.as_object_mut() else {
            continue;
        };
        if let Some(dps) = obj.remove("dividend_yield") {
            obj.insert("dividend_per_share".to_owned(), dps);
        }
    }
}

/// True when an extended-hours session has actually traded. The upstream fills
/// untraded sessions with `last_done == 0`, which must not be reported as a
/// real (and wildly negative) price move.
fn session_has_data(session: &serde_json::Map<String, serde_json::Value>) -> bool {
    match session.get("last_done") {
        Some(serde_json::Value::String(s)) => s.parse::<f64>().is_ok_and(|v| v > 0.0),
        Some(serde_json::Value::Number(n)) => n.as_f64().is_some_and(|v| v > 0.0),
        _ => false,
    }
}

/// Rewrites the extended-hours keys on `quote` output: the `_quote` suffix is
/// dropped (`post_market` / `overnight` / `pre_market`, in that order), and
/// sessions that never traded are emitted as `null` instead of a zero-filled
/// object, so callers don't read a bogus -100% move after the close.
fn normalize_extended_sessions(value: &mut serde_json::Value) {
    let Some(items) = value.as_array_mut() else {
        return;
    };
    for item in items {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        // Remove all three before inserting: `serde_json::Map::remove` is a
        // swap-remove, so interleaving remove/insert would scramble key order.
        let post = clean_session(obj.remove("post_market_quote"));
        let overnight = clean_session(obj.remove("overnight_quote"));
        let pre = clean_session(obj.remove("pre_market_quote"));
        obj.insert("post_market".to_string(), post);
        obj.insert("overnight".to_string(), overnight);
        obj.insert("pre_market".to_string(), pre);
    }
}

/// Maps a removed extended-session value to its normalized form: a traded
/// session is kept as-is, anything else (missing, null, or a zero `last_done`)
/// becomes `null`.
fn clean_session(removed: Option<serde_json::Value>) -> serde_json::Value {
    match removed {
        Some(serde_json::Value::Object(map)) if session_has_data(&map) => {
            serde_json::Value::Object(map)
        }
        _ => serde_json::Value::Null,
    }
}

/// Replace an integer at `segments` (supporting `*` for object/array wildcards)
/// with the SDK enum `E`'s serialized name, so an HTTP proto-JSON int (e.g.
/// `trade_status: 0`) renders exactly as the WS/SDK path did (`"Normal"`).
/// Reuses the SDK enum's own `TryFrom<i32>` + `Serialize`, so there is no
/// hand-maintained int→name table to drift.
fn map_enum_path<E>(value: &mut serde_json::Value, segments: &[&str])
where
    E: TryFrom<i32> + serde::Serialize,
{
    map_enum_path_via::<E, E>(value, segments)
}

/// Two-step variant for SDK enums built from a proto enum via `From` (e.g. the
/// SDK `TradeSession` is `From<longbridge_proto::quote::TradeSession>`): decode
/// the wire int with `P: TryFrom<i32>`, convert to the SDK enum `S`, serialize.
/// On a failed decode the int is left unchanged.
fn map_enum_path_via<P, S>(value: &mut serde_json::Value, segments: &[&str])
where
    P: TryFrom<i32>,
    S: From<P> + serde::Serialize,
{
    let Some((seg, rest)) = segments.split_first() else {
        if let Some(n) = value.as_i64()
            && let Ok(p) = P::try_from(n as i32)
            && let Ok(v) = serde_json::to_value(S::from(p))
        {
            *value = v;
        }
        return;
    };
    match value {
        serde_json::Value::Array(arr) if *seg == "*" => {
            for v in arr.iter_mut() {
                map_enum_path_via::<P, S>(v, rest);
            }
        }
        serde_json::Value::Object(map) if *seg == "*" => {
            for v in map.values_mut() {
                map_enum_path_via::<P, S>(v, rest);
            }
        }
        serde_json::Value::Object(map) => {
            if let Some(v) = map.get_mut(*seg) {
                map_enum_path_via::<P, S>(v, rest);
            }
        }
        _ => {}
    }
}

/// Replace a string code at `segments` (supporting `*`) with the SDK enum `E`'s
/// serialized name via its `FromStr` (strum) parse — e.g. option `direction`
/// `"C"` → `"Call"`, `option_type` `"W"` → `"Weekly"`, `standard_attr` `""` →
/// `"Normal"`. Leaves the value unchanged if it does not parse.
fn map_str_enum<E>(value: &mut serde_json::Value, segments: &[&str])
where
    E: std::str::FromStr + serde::Serialize,
{
    let Some((seg, rest)) = segments.split_first() else {
        if let Some(s) = value.as_str()
            && let Ok(e) = s.parse::<E>()
            && let Ok(v) = serde_json::to_value(e)
        {
            *value = v;
        }
        return;
    };
    match value {
        serde_json::Value::Array(arr) if *seg == "*" => {
            for v in arr.iter_mut() {
                map_str_enum::<E>(v, rest);
            }
        }
        serde_json::Value::Object(map) if *seg == "*" => {
            for v in map.values_mut() {
                map_str_enum::<E>(v, rest);
            }
        }
        serde_json::Value::Object(map) => {
            if let Some(v) = map.get_mut(*seg) {
                map_str_enum::<E>(v, rest);
            }
        }
        _ => {}
    }
}

/// Unix-second fields of a `/quote/quotes` entry (after `over_night_quote` is
/// renamed): the quote's own timestamp and those of its extended sessions.
const QUOTE_UNIX_PATHS: &[&str] = &[
    "*.timestamp",
    "*.pre_market_quote.timestamp",
    "*.post_market_quote.timestamp",
    "*.overnight_quote.timestamp",
];

pub async fn quote(
    mctx: &crate::tools::McpContext,
    p: SymbolsParam,
) -> Result<CallToolResult, McpError> {
    // WS→HTTP (id 504, POST /quote/quotes). Unwrap `secu_quote`, rename
    // `over_night_quote` → `overnight_quote`, drop the redundant `volume_str`,
    // convert unix `timestamp`, and map `trade_status` int → the SDK enum name.
    // The downstream shape then matches the SDK `SecurityQuote`, so the existing
    // extended-session/null/zero transforms apply unchanged.
    let client = mctx.create_http_client();
    let mut value = http_post_value(
        &client,
        "/quote/quotes",
        serde_json::json!({ "symbol": p.symbols }),
        Some("secu_quote"),
        &[("over_night_quote", "overnight_quote")],
        &["volume_str"],
        QUOTE_UNIX_PATHS,
    )
    .await?;
    map_enum_path::<longbridge::quote::TradeStatus>(&mut value, &["*", "trade_status"]);
    normalize_extended_sessions(&mut value);
    // One call can mix markets, so each entry follows its own exchange.
    localize_tool_output("quote", &mut value, None);
    // Non-US symbols carry `pre_market_quote`/`post_market_quote`/
    // `overnight_quote` as `null`; drop those (and any other absent optional).
    crate::serialize::strip_nulls(&mut value);
    // Prices and turnover come padded to a fixed decimal width ("432.000",
    // "…550.800"), on the main quote and every extended-session block; strip
    // the non-significant trailing zeros (lossless).
    crate::serialize::strip_trailing_zeros(&mut value);
    tool_json(&value)
}

pub async fn option_quote(
    mctx: &crate::tools::McpContext,
    p: OptionSymbolsParam,
) -> Result<CallToolResult, McpError> {
    // WS→HTTP (id 505, POST /quote/options/quotes). Unwrap `secu_quote`, drop
    // `volume_str`, convert `timestamp`, map `trade_status`. Then merge option
    // Greeks (which this endpoint doesn't carry) from calc-indexes, keyed by
    // symbol — best-effort, a Greek lookup failure leaves quotes unchanged.
    // NOTE: not runtime-verified — the canary test account lacks US option quote
    // access (301604), so both WS and REST return no data there.
    let client = mctx.create_http_client();
    let mut value = match http_post_value(
        &client,
        "/quote/options/quotes",
        serde_json::json!({ "symbol": p.symbols.clone() }),
        Some("secu_quote"),
        &[],
        &["volume_str"],
        &["*.timestamp"],
    )
    .await
    {
        Ok(v) => v,
        Err(err) => {
            if let Some(ok) = crate::tools::terminal_none_ok("option_quote", &err) {
                return Ok(ok);
            }
            return Err(err);
        }
    };
    // The REST payload nests the option-specific fields (strike_price, direction,
    // implied_volatility, underlying_symbol, …) under `option_extend`; the SDK
    // `OptionQuote` carries them flat, so lift them to each row's top level.
    if let Some(arr) = value.as_array_mut() {
        for item in arr.iter_mut() {
            if let Some(obj) = item.as_object_mut()
                && let Some(serde_json::Value::Object(ext)) = obj.remove("option_extend")
            {
                for (k, v) in ext {
                    obj.insert(k, v);
                }
            }
        }
    }
    map_enum_path::<longbridge::quote::TradeStatus>(&mut value, &["*", "trade_status"]);

    let greek_ints: Vec<i32> = [
        CalcIndex::Delta,
        CalcIndex::Gamma,
        CalcIndex::Theta,
        CalcIndex::Vega,
        CalcIndex::Rho,
    ]
    .iter()
    .map(|i| longbridge_proto::quote::CalcIndex::from(*i) as i32)
    .collect();
    if let Ok(mut greeks) = http_post_value(
        &client,
        "/quote/calc-indexes",
        serde_json::json!({ "symbols": p.symbols, "calc_index": greek_ints }),
        Some("security_calc_index"),
        &[],
        &[],
        &[],
    )
    .await
    {
        let mut by_symbol: std::collections::HashMap<String, serde_json::Value> =
            std::collections::HashMap::new();
        if let Some(arr) = greeks.as_array_mut() {
            for g in arr.iter_mut() {
                if let Some(obj) = g.as_object_mut() {
                    for k in ["vega", "rho"] {
                        if let Some(s) = obj
                            .get(k)
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            && let Ok(d) = s.parse::<rust_decimal::Decimal>()
                        {
                            obj.insert(
                                k.to_string(),
                                serde_json::Value::String(
                                    (d / rust_decimal::Decimal::ONE_HUNDRED).to_string(),
                                ),
                            );
                        }
                    }
                    if let Some(sym) = obj.get("symbol").and_then(|s| s.as_str()).map(String::from)
                    {
                        let pick = |k: &str| obj.get(k).cloned().unwrap_or(serde_json::Value::Null);
                        by_symbol.insert(
                            sym,
                            serde_json::json!({
                                "delta": pick("delta"),
                                "gamma": pick("gamma"),
                                "theta": pick("theta"),
                                "vega": pick("vega"),
                                "rho": pick("rho"),
                            }),
                        );
                    }
                }
            }
        }
        if let Some(arr) = value.as_array_mut() {
            for item in arr {
                let sym = item
                    .get("symbol")
                    .and_then(|s| s.as_str())
                    .map(String::from);
                if let (Some(sym), Some(obj)) = (sym, item.as_object_mut())
                    && let Some(g) = by_symbol.get(&sym).and_then(|v| v.as_object())
                {
                    for (k, v) in g {
                        obj.insert(k.clone(), v.clone());
                    }
                }
            }
        }
    }

    localize_tool_output("option_quote", &mut value, None);
    tool_json(&value)
}

pub async fn warrant_quote(
    mctx: &crate::tools::McpContext,
    p: SymbolsParam,
) -> Result<CallToolResult, McpError> {
    // WS→HTTP (id 506, POST /quote/warrants/quotes). Unwrap `secu_quote`, drop the
    // redundant `volume_str`, convert unix `timestamp`, map `trade_status` int →
    // SDK name. Cap warrant analytics precision at 6 dp (same as warrant_list).
    let client = mctx.create_http_client();
    let mut value = http_post_value(
        &client,
        "/quote/warrants/quotes",
        serde_json::json!({ "symbol": p.symbols }),
        Some("secu_quote"),
        &[],
        &["volume_str"],
        &["*.timestamp"],
    )
    .await?;
    // REST nests warrant-specific fields under `warrant_extend`; the SDK
    // `WarrantQuote` carries them flat — lift them to each row's top level.
    if let Some(arr) = value.as_array_mut() {
        for item in arr.iter_mut() {
            if let Some(obj) = item.as_object_mut()
                && let Some(serde_json::Value::Object(ext)) = obj.remove("warrant_extend")
            {
                for (k, v) in ext {
                    obj.insert(k, v);
                }
            }
        }
    }
    map_enum_path::<longbridge::quote::TradeStatus>(&mut value, &["*", "trade_status"]);
    localize_tool_output("warrant_quote", &mut value, None);
    crate::serialize::round_decimals(&mut value, 6);
    Ok(crate::tools::tool_result(
        serde_json::to_string(&value).map_err(Error::Serialize)?,
    ))
}

pub async fn depth(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    // WS→HTTP (id 507, POST /quote/depth). Reshape the gateway proto-JSON back to
    // the SDK `SecurityDepth` shape: `ask`/`bid` → `asks`/`bids`, drop the echoed
    // `symbol` and the redundant `volume_str`. Order-book prices come padded to a
    // fixed decimal width ("432.200"); strip the non-significant trailing zeros.
    let client = mctx.create_http_client();
    http_post_tool_reshape(
        &client,
        "/quote/depth",
        serde_json::json!({ "symbol": p.symbol }),
        None,
        &[("ask", "asks"), ("bid", "bids")],
        &["symbol", "volume_str"],
        &[],
        true,
    )
    .await
}

pub async fn brokers(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    // WS→HTTP (id 508, POST /quote/brokers). SDK `SecurityBrokers` uses the same
    // `ask_brokers`/`bid_brokers` field names as the proto-JSON, so only the echoed
    // `symbol` needs dropping; broker rows carry no enum/timestamp fields.
    let client = mctx.create_http_client();
    http_post_tool_reshape(
        &client,
        "/quote/brokers",
        serde_json::json!({ "symbol": p.symbol }),
        None,
        &[],
        &["symbol"],
        &[],
        false,
    )
    .await
}

pub async fn participants(mctx: &crate::tools::McpContext) -> Result<CallToolResult, McpError> {
    // WS→HTTP (id 509, POST /quote/participants). Unwrap the `participant_broker_numbers`
    // container; the proto rows use `participant_name_*` — rename to the SDK's `name_*`,
    // then drop `name_hk` (the Traditional-script twin of `name_cn` on every row).
    let client = mctx.create_http_client();
    http_post_tool_reshape(
        &client,
        "/quote/participants",
        serde_json::json!({}),
        Some("participant_broker_numbers"),
        &[
            ("participant_name_cn", "name_cn"),
            ("participant_name_en", "name_en"),
        ],
        &["participant_name_hk"],
        &[],
        false,
    )
    .await
}

pub async fn trades(
    mctx: &crate::tools::McpContext,
    p: SymbolCountParam,
) -> Result<CallToolResult, McpError> {
    // WS→HTTP (id 510, POST /quote/trades). Unwrap `trades`, drop the echoed
    // `symbol`, convert unix `timestamp`; map `direction` (int → SDK
    // `TradeDirection` name) and `trade_session` (wire int → proto → SDK
    // `TradeSession` name). Prices come padded to a fixed decimal width
    // ("431.000"); strip the non-significant trailing zeros. Up to 1000 trades.
    let client = mctx.create_http_client();
    let mut value = http_post_value(
        &client,
        "/quote/trades",
        serde_json::json!({ "symbol": p.symbol, "count": p.count }),
        Some("trades"),
        &[],
        &["symbol"],
        &["*.timestamp"],
    )
    .await?;
    map_enum_path::<longbridge::quote::TradeDirection>(&mut value, &["*", "direction"]);
    map_enum_path_via::<longbridge_proto::quote::TradeSession, longbridge::quote::TradeSession>(
        &mut value,
        &["*", "trade_session"],
    );
    crate::serialize::strip_trailing_zeros(&mut value);
    localize_tool_output("trades", &mut value, Some(&p.symbol));
    Ok(crate::tools::tool_result(
        serde_json::to_string(&value).map_err(Error::Serialize)?,
    ))
}

pub async fn intraday(
    mctx: &crate::tools::McpContext,
    p: IntradayParam,
) -> Result<CallToolResult, McpError> {
    let sessions = match p.trade_sessions.as_deref() {
        Some(s) => parse::parse_trade_sessions(s)?,
        None => longbridge::quote::TradeSessions::Intraday,
    };
    // WS→HTTP (id 511, POST /quote/intraday). Unwrap `lines`, drop the redundant
    // `volume_str`, convert unix `timestamp` to RFC3339, strip padded price zeros.
    let client = mctx.create_http_client();
    let result = http_post_tool_reshape(
        &client,
        "/quote/intraday",
        serde_json::json!({ "symbol": p.symbol, "trade_session": sessions as i32 }),
        Some("lines"),
        &[],
        &["volume_str"],
        &["*.timestamp"],
        true,
    )
    .await?;
    // Pre/post/overnight minutes cross UTC midnight for US symbols, so render
    // them in the exchange's own time.
    Ok(localize_result("intraday", result, Some(&p.symbol)))
}

/// Upstream's own "symbol count out of limit" business code — seen firing
/// even when the requested count exactly equals the reported limit (e.g.
/// `requested:100/limit:100`), which means the true ceiling for some account
/// tiers is exclusive. [`with_candlestick_count_boundary_retry`] retries once
/// just under that boundary rather than surfacing the raw upstream error.
const CANDLESTICK_COUNT_OUT_OF_LIMIT: i64 = 301607;

fn validate_candlestick_count(count: usize) -> Result<(), McpError> {
    if count == 0 {
        return Err(McpError::invalid_params("count must be at least 1", None));
    }
    Ok(())
}

/// Retry once with `count - 1` when upstream rejects the exact requested
/// count at an account's own quota boundary.
async fn with_candlestick_count_boundary_retry<T, Fut>(
    count: usize,
    mut call: impl FnMut(usize) -> Fut,
) -> Result<T, Box<longbridge::Error>>
where
    Fut: std::future::Future<Output = Result<T, longbridge::Error>>,
{
    match call(count).await {
        // Retry the count-boundary case (limit>0), but NOT the zero-quota case
        // (`limit:0`): retrying with count-1 can't conjure a quota the account
        // doesn't have, so it would just burn a second upstream call before the
        // terminal degrade. `is_terminal_none` handles limit:0 downstream.
        Err(e)
            if count > 1
                && e.openapi_error_code() == Some(CANDLESTICK_COUNT_OUT_OF_LIMIT)
                && !e.to_string().to_lowercase().contains("limit:0") =>
        {
            call(count - 1).await.map_err(Box::new)
        }
        result => result.map_err(Box::new),
    }
}

/// Reshape a `/quote/candlesticks` or `/quote/history-candlesticks` raw response
/// (candlestick list) to the SDK `Candlestick` shape: unwrap `candlesticks`, drop
/// the redundant `volume_str`, convert unix `timestamp`, map `trade_session` int
/// → SDK name, strip padded price/turnover trailing zeros. `timestamp` is
/// rendered in `symbol`'s exchange-local time so its date prefix is the trading
/// date (see [`exchange_time`](crate::tools::support::exchange_time)).
/// NOTE: the REST payload omits the SDK's `open_updated` flag — pending a
/// gateway/backend addition (see verification report); not synthesized here.
/// The `adjust` marker each bar carries: whether its prices are
/// forward-adjusted for splits and dividends (`forward`) or raw (`none`).
/// Upstream's reply does not say, so it is taken from the request.
fn adjust_label(adjust: longbridge::quote::AdjustType) -> &'static str {
    match adjust {
        longbridge::quote::AdjustType::ForwardAdjust => "forward",
        _ => "none",
    }
}

fn reshape_candlesticks(
    resp: &str,
    symbol: &str,
    adjust: longbridge::quote::AdjustType,
) -> Result<CallToolResult, McpError> {
    let transformed =
        crate::serialize::transform_json(resp.as_bytes()).map_err(Error::Serialize)?;
    let mut value: serde_json::Value =
        serde_json::from_str(&transformed).map_err(Error::Serialize)?;
    if let Some(inner) = value.get_mut("candlesticks").map(serde_json::Value::take) {
        value = inner;
    }
    if let Some(bars) = value.as_array_mut() {
        let label = serde_json::Value::from(adjust_label(adjust));
        bars.iter_mut()
            .filter_map(serde_json::Value::as_object_mut)
            .for_each(|bar| {
                bar.insert("adjust".into(), label.clone());
            });
    }
    crate::serialize::drop_keys(&mut value, &["volume_str"]);
    crate::serialize::convert_unix_paths(&mut value, &["*.timestamp"]);
    localize_tool_output("candlesticks", &mut value, Some(symbol));
    map_enum_path_via::<longbridge_proto::quote::TradeSession, longbridge::quote::TradeSession>(
        &mut value,
        &["*", "trade_session"],
    );
    crate::serialize::strip_trailing_zeros(&mut value);
    Ok(crate::tools::tool_result(
        serde_json::to_string(&value).map_err(Error::Serialize)?,
    ))
}

pub async fn candlesticks(
    mctx: &crate::tools::McpContext,
    p: CandlesticksParam,
) -> Result<CallToolResult, McpError> {
    // WS→HTTP (id 512, POST /quote/candlesticks). Preserve the 301607
    // count-boundary retry around the HTTP call; reshape via `reshape_candlesticks`.
    validate_candlestick_count(p.count)?;
    let period = parse::parse_period(&p.period)?;
    let sessions = parse::parse_trade_sessions(&p.trade_sessions)?;
    let adjust = if p.forward_adjust {
        longbridge::quote::AdjustType::ForwardAdjust
    } else {
        longbridge::quote::AdjustType::NoAdjust
    };
    let client = mctx.create_http_client();
    let resp = with_candlestick_count_boundary_retry(p.count, |count| {
        http_post_raw(
            &client,
            "/quote/candlesticks",
            serde_json::json!({
                "symbol": p.symbol.clone(),
                "period": period as i32,
                "count": count,
                "adjust_type": adjust as i32,
                "trade_session": sessions as i32,
            }),
        )
    })
    .await
    .map_err(|e| Error::longbridge(*e))?;
    reshape_candlesticks(&resp, &p.symbol, adjust)
}

pub async fn history_candlesticks_by_offset(
    mctx: &crate::tools::McpContext,
    p: HistoryCandlesticksByOffsetParam,
) -> Result<CallToolResult, McpError> {
    // WS→HTTP (id 521, POST /quote/history-candlesticks, query_type=QueryByOffset).
    // Nested `offset_request` body; output reshaped via `reshape_candlesticks`.
    // Preserves the 301607 count-boundary retry and the terminal-none degrade.
    // NOTE: the nested request-body shape is per proto but not yet runtime-verified
    // on a data-bearing symbol.
    validate_candlestick_count(p.count)?;
    let period = parse::parse_period(&p.period)?;
    let adjust = parse::parse_adjust_type(p.forward_adjust);
    let sessions = parse::parse_trade_sessions(&p.trade_sessions)?;
    let time = match p.time {
        Some(ref s) => Some(parse::parse_exchange_local_datetime(s, &p.symbol)?),
        None => None,
    };
    let (date_s, minute_s) = match time {
        Some(t) => (
            format!("{:04}{:02}{:02}", t.year(), t.month() as u8, t.day()),
            format!("{:02}{:02}", t.hour(), t.minute()),
        ),
        None => (String::new(), String::new()),
    };
    let client = mctx.create_http_client();
    let outcome = with_candlestick_count_boundary_retry(p.count, |count| {
        http_post_raw(
            &client,
            "/quote/history-candlesticks",
            serde_json::json!({
                "symbol": p.symbol.clone(),
                "period": period as i32,
                "adjust_type": adjust as i32,
                "query_type": 1,
                "offset_request": {
                    "direction": if p.forward { 1 } else { 0 },
                    "date": date_s.clone(),
                    "minute": minute_s.clone(),
                    "count": count,
                },
                "trade_session": sessions as i32,
            }),
        )
    })
    .await;
    let resp = match outcome {
        Ok(v) => v,
        Err(e) => {
            let err: McpError = Error::longbridge(*e).into();
            if let Some(ok) = crate::tools::terminal_none_ok("history_candlesticks_by_offset", &err)
            {
                return Ok(ok);
            }
            return Err(err);
        }
    };
    reshape_candlesticks(&resp, &p.symbol, adjust)
}

pub async fn history_candlesticks_by_date(
    mctx: &crate::tools::McpContext,
    p: HistoryCandlesticksByDateParam,
) -> Result<CallToolResult, McpError> {
    // WS→HTTP (id 521, POST /quote/history-candlesticks, query_type=QueryByDate).
    // Nested `date_request` body; output reshaped via `reshape_candlesticks`.
    // NOTE: nested request-body shape is per proto, not yet runtime-verified.
    let period = parse::parse_period(&p.period)?;
    let adjust = parse::parse_adjust_type(p.forward_adjust);
    let sessions = parse::parse_trade_sessions(&p.trade_sessions)?;
    let ymd = |d: time::Date| format!("{:04}{:02}{:02}", d.year(), d.month() as u8, d.day());
    let unbounded = p.start_date.is_none() && p.end_date.is_none();
    let start_s = match p.start_date {
        Some(ref s) => ymd(parse::parse_exchange_local_date(s)?),
        None => String::new(),
    };
    let end_s = match p.end_date {
        Some(ref s) => ymd(parse::parse_exchange_local_date(s)?),
        None => String::new(),
    };
    let client = mctx.create_http_client();
    let resp = match http_post_raw(
        &client,
        "/quote/history-candlesticks",
        serde_json::json!({
            "symbol": p.symbol,
            "period": period as i32,
            "adjust_type": adjust as i32,
            "query_type": 2,
            "date_request": { "start_date": start_s, "end_date": end_s },
            "trade_session": sessions as i32,
        }),
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            let err: McpError = Error::longbridge(e).into();
            if let Some(ok) = crate::tools::terminal_none_ok("history_candlesticks_by_date", &err) {
                return Ok(ok);
            }
            return Err(err);
        }
    };
    let result = reshape_candlesticks(&resp, &p.symbol, adjust)?;
    // With no range, upstream returns ~1000 bars (~170k chars), past what MCP
    // clients accept for one tool result. Keep the newest, like `candlesticks`.
    Ok(if unbounded {
        keep_latest_bars(result, DEFAULT_UNBOUNDED_BARS)
    } else {
        result
    })
}

/// Bars `history_candlesticks_by_date` returns when called without a range.
const DEFAULT_UNBOUNDED_BARS: usize = 100;

/// Keep the last `count` entries of an ascending candlestick array result.
fn keep_latest_bars(result: CallToolResult, count: usize) -> CallToolResult {
    let Some(serde_json::Value::Array(mut bars)) = result
        .content
        .first()
        .and_then(|c| c.as_text())
        .and_then(|t| serde_json::from_str(&t.text).ok())
    else {
        return result;
    };
    if bars.len() <= count {
        return result;
    }
    bars.drain(..bars.len() - count);
    crate::tools::tool_result(serde_json::Value::Array(bars).to_string())
}

/// Longest span (`end - start`) the trading-days endpoint accepts in one
/// request; longer ranges fail with "too many query days".
const TRADING_DAYS_WINDOW: i64 = 40;

/// Longest span `trading_days` covers in one tool call, fetched as
/// consecutive windows of [`TRADING_DAYS_WINDOW`] days.
const TRADING_DAYS_MAX_SPAN: i64 = 400;

/// Split `start..=end` into consecutive windows whose `end - start` is at most
/// [`TRADING_DAYS_WINDOW`] days.
fn trading_day_windows(start: time::Date, end: time::Date) -> Vec<(time::Date, time::Date)> {
    let mut windows = Vec::new();
    let mut from = start;
    loop {
        let to = (from + time::Duration::days(TRADING_DAYS_WINDOW)).min(end);
        windows.push((from, to));
        if to >= end {
            return windows;
        }
        from = to + time::Duration::days(1);
    }
}

pub async fn trading_days(
    mctx: &crate::tools::McpContext,
    p: MarketDateRangeParam,
) -> Result<CallToolResult, McpError> {
    // WS→HTTP (id 517, POST /quote/markets/trading-days). Body: market as its
    // canonical string ("HK"), begin/end as YYYYMMDD. Response fields are proto
    // `trade_day`/`half_trade_day` (singular, YYYYMMDD) → rename to the SDK's
    // `trade_days`/`half_trade_days` and reformat each date to YYYY-MM-DD.
    let market = parse::parse_market(&p.market)?;
    let start = parse::parse_date(&p.start_date)?;
    let end = parse::parse_date(&p.end_date)?;
    if end < start {
        return Err(McpError::invalid_params(
            format!("end_date ({end}) is before start_date ({start})"),
            None,
        ));
    }
    let span = (end - start).whole_days();
    if span > TRADING_DAYS_MAX_SPAN {
        return Err(McpError::invalid_params(
            format!(
                "date range spans {span} days; trading_days covers at most \
                 {TRADING_DAYS_MAX_SPAN} days per call, so split it into consecutive ranges"
            ),
            None,
        ));
    }
    let market_str = serde_json::to_value(market)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| p.market.to_uppercase());
    let ymd = |d: time::Date| format!("{:04}{:02}{:02}", d.year(), d.month() as u8, d.day());
    let client = mctx.create_http_client();
    let mut merged = serde_json::Map::new();
    for (from, to) in trading_day_windows(start, end) {
        let value = http_post_value(
            &client,
            "/quote/markets/trading-days",
            serde_json::json!({ "market": market_str, "beg_day": ymd(from), "end_day": ymd(to) }),
            None,
            &[
                ("trade_day", "trade_days"),
                ("half_trade_day", "half_trade_days"),
            ],
            &[],
            &[],
        )
        .await?;
        for key in ["trade_days", "half_trade_days"] {
            let days = value
                .get(key)
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default();
            let slot = merged
                .entry(key)
                .or_insert_with(|| serde_json::Value::Array(Vec::new()));
            if let Some(arr) = slot.as_array_mut() {
                arr.extend(days);
            }
        }
    }
    let mut value = serde_json::Value::Object(merged);
    for key in ["trade_days", "half_trade_days"] {
        if let Some(arr) = value.get_mut(key).and_then(|a| a.as_array_mut()) {
            for v in arr.iter_mut() {
                if let Some(s) = v.as_str()
                    && s.len() == 8
                    && s.chars().all(|c| c.is_ascii_digit())
                {
                    *v = serde_json::Value::String(format!(
                        "{}-{}-{}",
                        &s[0..4],
                        &s[4..6],
                        &s[6..8]
                    ));
                }
            }
        }
    }
    tool_json(&value)
}

pub async fn option_chain_expiry_date_list(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    // WS→HTTP (id 513, POST /quote/options/expiry-dates). Unwrap `expiry_date`
    // and reformat each `YYYYMMDD` string to the SDK's `YYYY-MM-DD`.
    let client = mctx.create_http_client();
    let mut value = http_post_value(
        &client,
        "/quote/options/expiry-dates",
        serde_json::json!({ "symbol": p.symbol }),
        Some("expiry_date"),
        &[],
        &[],
        &[],
    )
    .await?;
    if let Some(arr) = value.as_array_mut() {
        for v in arr.iter_mut() {
            if let Some(s) = v.as_str()
                && s.len() == 8
                && s.chars().all(|c| c.is_ascii_digit())
            {
                *v = serde_json::Value::String(format!("{}-{}-{}", &s[0..4], &s[4..6], &s[6..8]));
            }
        }
        // Upstream still lists recently expired dates; a model picking the
        // first one would query an expired chain. Keep the exchange's today
        // onward.
        let today = exchange_today(&p.symbol, time::OffsetDateTime::now_utc());
        drop_expired(arr, &today);
    }
    Ok(crate::tools::tool_result(
        serde_json::to_string(&value).map_err(Error::Serialize)?,
    ))
}

/// Today's date (`YYYY-MM-DD`) at the symbol's exchange, from its suffix:
/// UTC+8 for HK / mainland / SG, UTC-5 for US (EST; during US daylight time
/// this only keeps an expired date an hour longer, never drops today's),
/// UTC otherwise.
fn exchange_today(symbol: &str, now: time::OffsetDateTime) -> String {
    let hours = match symbol.rsplit_once('.').map(|(_, m)| m.to_ascii_uppercase()) {
        Some(m) if matches!(m.as_str(), "HK" | "SH" | "SZ" | "SG") => 8,
        Some(m) if m == "US" => -5,
        _ => 0,
    };
    (now + time::Duration::hours(hours)).date().to_string()
}

/// Remove `YYYY-MM-DD` dates earlier than `today` (same format).
fn drop_expired(dates: &mut Vec<serde_json::Value>, today: &str) {
    dates.retain(|d| d.as_str().is_none_or(|d| d >= today));
}

pub async fn option_chain_info_by_date(
    mctx: &crate::tools::McpContext,
    p: OptionChainByDateParam,
) -> Result<CallToolResult, McpError> {
    // WS→HTTP (id 496, POST /quote/options/strikes). Unwrap `list`; map the
    // string-code enums to the SDK names (`direction` C/P→Call/Put, `option_type`
    // ""/W/Q→Monthly/Weekly/Quarterly, `standard_attr` ""/old→Normal/Old); reformat
    // each `expiry_date` YYYYMMDD → YYYY-MM-DD. Backend is lb-gemini-app.
    let date = parse::parse_date(&p.date)?;
    let ymd = date
        .format(time::macros::format_description!("[year][month][day]"))
        .map_err(|e| Error::Other(e.to_string()))?;
    let client = mctx.create_http_client();
    let mut value = http_post_value(
        &client,
        "/quote/options/strikes",
        serde_json::json!({
            "symbol": p.symbol,
            "expiry_date": ymd,
            "standard_only": p.standard_only.unwrap_or(false),
        }),
        Some("list"),
        &[],
        &[],
        &[],
    )
    .await?;
    map_str_enum::<longbridge::quote::OptionDirection>(&mut value, &["*", "direction"]);
    map_str_enum::<longbridge::quote::OptionExpiryCycleType>(&mut value, &["*", "option_type"]);
    map_str_enum::<longbridge::quote::OptionStandardAttr>(&mut value, &["*", "standard_attr"]);
    if let Some(arr) = value.as_array_mut() {
        for it in arr.iter_mut() {
            if let Some(ed) = it.get_mut("expiry_date")
                && let Some(s) = ed.as_str()
                && s.len() == 8
                && s.chars().all(|c| c.is_ascii_digit())
            {
                *ed = serde_json::Value::String(format!("{}-{}-{}", &s[0..4], &s[4..6], &s[6..8]));
            }
        }
    }
    Ok(crate::tools::tool_result(
        serde_json::to_string(&value).map_err(Error::Serialize)?,
    ))
}

pub async fn capital_flow(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    // WS→HTTP (id 518, POST /quote/capital-flow). Unwrap `capital_flow_lines`,
    // drop the echoed `symbol`, convert unix `timestamp` to RFC3339.
    // NOTE: `inflow` currently comes back ~1e4 smaller than the WS value — the
    // backend has confirmed this and will fix it (align REST to WS). Not scaled
    // here on purpose, so nothing double-scales once the backend fix lands.
    let client = mctx.create_http_client();
    let result = http_post_tool_reshape(
        &client,
        "/quote/capital-flow",
        serde_json::json!({ "symbol": p.symbol }),
        Some("capital_flow_lines"),
        &[],
        &["symbol"],
        &["*.timestamp"],
        false,
    )
    .await?;
    Ok(localize_result("capital_flow", result, Some(&p.symbol)))
}

pub async fn capital_distribution(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    // WS→HTTP (id 519, POST /quote/capital-distribution). Not container-wrapped;
    // drop the echoed `symbol`. Preserve the existing "no data" semantics:
    // symbols with no capital-flow data (indices, some ETFs) come back zero-filled
    // and stamped at the Unix epoch, which is never a real trading instant.
    // NOTE: large/medium/small currently arrive ~1e4 smaller than the WS value —
    // the backend has confirmed this and will fix it (align REST to WS); not
    // scaled here on purpose, so nothing double-scales once the fix lands.
    let client = mctx.create_http_client();
    let mut value = http_post_value(
        &client,
        "/quote/capital-distribution",
        serde_json::json!({ "symbol": p.symbol }),
        None,
        &[],
        &["symbol"],
        &[],
    )
    .await?;
    let raw_ts = value.get("timestamp").and_then(|t| {
        t.as_i64()
            .or_else(|| t.as_str().and_then(|s| s.parse::<i64>().ok()))
    });
    let data_available = raw_ts.map(|n| n != 0).unwrap_or(false);
    crate::serialize::convert_unix_paths(&mut value, &["timestamp"]);
    localize_tool_output("capital_distribution", &mut value, Some(&p.symbol));
    // The backend sends `""` for a zero bucket; the SDK rendered that as `"0"`.
    for group in ["capital_in", "capital_out"] {
        if let Some(obj) = value.get_mut(group).and_then(|g| g.as_object_mut()) {
            for k in ["large", "medium", "small"] {
                if let Some(v) = obj.get_mut(k)
                    && v.as_str() == Some("")
                {
                    *v = serde_json::Value::String("0".to_string());
                }
            }
        }
    }
    if let Some(obj) = value.as_object_mut() {
        obj.insert(
            "data_available".to_string(),
            serde_json::Value::Bool(data_available),
        );
    }
    tool_json(&value)
}

/// Format an `HHMM` integer (e.g. `930`) as the SDK's `"HH:MM:00.0"` time string
/// (`"09:30:00.0"`). Leaves the value untouched if it is not an integer.
fn hhmm_to_time(v: &serde_json::Value) -> serde_json::Value {
    match v.as_i64() {
        Some(n) => serde_json::Value::String(format!("{:02}:{:02}:00.0", n / 100, n % 100)),
        None => v.clone(),
    }
}

pub async fn trading_session(mctx: &crate::tools::McpContext) -> Result<CallToolResult, McpError> {
    // WS→HTTP (id 516, POST /quote/markets/trading-sessions). Unwrap
    // `market_trade_session`; rename each market's inner `trade_session` array to
    // `trade_sessions`; within each session rename `beg_time`→`begin_time`,
    // convert the `HHMM` int times to `"HH:MM:00.0"`, and map the `trade_session`
    // int (wire → proto → SDK `TradeSession` name).
    let client = mctx.create_http_client();
    let mut value = http_post_value(
        &client,
        "/quote/markets/trading-sessions",
        serde_json::json!({}),
        Some("market_trade_session"),
        &[("trade_session", "trade_sessions")],
        &[],
        &[],
    )
    .await?;
    if let Some(markets) = value.as_array_mut() {
        for market in markets.iter_mut() {
            let Some(sessions) = market
                .get_mut("trade_sessions")
                .and_then(|s| s.as_array_mut())
            else {
                continue;
            };
            for session in sessions.iter_mut() {
                if let Some(obj) = session.as_object_mut() {
                    if let Some(bt) = obj.remove("beg_time") {
                        obj.insert("begin_time".to_string(), hhmm_to_time(&bt));
                    }
                    if let Some(et) = obj.get_mut("end_time") {
                        *et = hhmm_to_time(et);
                    }
                }
                map_enum_path_via::<
                    longbridge_proto::quote::TradeSession,
                    longbridge::quote::TradeSession,
                >(session, &["trade_session"]);
            }
        }
    }
    Ok(crate::tools::tool_result(
        serde_json::to_string(&value).map_err(Error::Serialize)?,
    ))
}

pub async fn market_temperature(
    mctx: &crate::tools::McpContext,
    p: MarketParam,
) -> Result<CallToolResult, McpError> {
    let market = parse::parse_market(&p.market)?;
    let ctx = mctx.get_quote_context().await;
    let result = ctx.market_temperature(market).await.map_err(|e| {
        mctx.evict_quote_context();
        Error::longbridge(e)
    })?;
    let mut value = serde_json::to_value(&result).map_err(Error::Serialize)?;
    localize_tool_output("market_temperature", &mut value, Some(&p.market));
    tool_json(&value)
}

pub async fn history_market_temperature(
    mctx: &crate::tools::McpContext,
    p: MarketDateRangeParam,
) -> Result<CallToolResult, McpError> {
    let market = parse::parse_market(&p.market)?;
    let start = parse::parse_date(&p.start_date)?;
    let end = parse::parse_date(&p.end_date)?;
    let ctx = mctx.get_quote_context().await;
    let result = ctx
        .history_market_temperature(market, start, end)
        .await
        .map_err(|e| {
            mctx.evict_quote_context();
            Error::longbridge(e)
        })?;
    // The history series is numeric only: `description` (the point-in-time label
    // populated by `market_temperature`) is empty on every row here — verified
    // across markets and years. Drop it.
    let mut value = serde_json::to_value(&result).map_err(Error::Serialize)?;
    crate::serialize::drop_keys(&mut value, &["description"]);
    localize_tool_output("history_market_temperature", &mut value, Some(&p.market));
    tool_json(&value)
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct WatchlistParam {
    /// Only securities in this group: its id or name (case-insensitive), from `groups`.
    /// `"all"` is the group holding every security; use the id when two groups share a name.
    #[serde(default, deserialize_with = "tolerant_option_string")]
    pub group: Option<String>,
    /// Only securities of this market. `CN` is the .SH and .SZ symbols.
    #[schemars(extend("enum" = MARKET_VALUES))]
    pub market: Option<String>,
    /// `symbol` returns only symbol, name and group_ids per security.
    #[schemars(extend("enum" = WATCHLIST_FIELDS_VALUES, "default" = "full"))]
    pub fields: Option<String>,
    /// Securities to skip (default 0). Use `next_offset` from the previous call.
    #[serde(default, deserialize_with = "tolerant_option_usize")]
    pub offset: Option<usize>,
    /// Securities per call (default and max 150).
    #[serde(default, deserialize_with = "tolerant_option_usize")]
    #[schemars(range(max = 150))]
    pub limit: Option<usize>,
}

/// The `fields` values `watchlist` accepts.
pub const WATCHLIST_FIELDS_VALUES: &[&str] = &["full", "symbol"];

/// Most securities one `watchlist` call returns. About 150 bytes each, so a
/// full page stays well under the ~36 KB some clients cut tool results at.
const WATCHLIST_MAX_LIMIT: usize = 150;

/// The symbols of one watchlist group.
fn group_symbols(group: &Value) -> Vec<&str> {
    group
        .get("securities")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|s| s.get("symbol").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default()
}

/// The id of the system "all" group: named "all" AND holding every security
/// of every group. The name alone is not enough — a user can name their own
/// group "All" — and the id differs per user, so it cannot be hard-coded.
fn all_group_id(groups: &[Value]) -> Option<String> {
    let union: std::collections::HashSet<&str> = groups.iter().flat_map(group_symbols).collect();
    groups
        .iter()
        .find(|g| {
            g.get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.eq_ignore_ascii_case("all"))
                && {
                    let own: std::collections::HashSet<&str> =
                        group_symbols(g).into_iter().collect();
                    union.iter().all(|s| own.contains(s))
                }
        })
        .map(group_id)
}

/// A group id as a string (upstream sends strings; tolerate numbers).
fn group_id(group: &Value) -> String {
    match group.get("id") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// Groups listed as `id (name), ...` for error messages.
fn id_and_names<'a, I>(groups: I) -> String
where
    I: Iterator<Item = &'a Value>,
{
    groups
        .map(|g| {
            format!(
                "{} ({})",
                g["id"].as_str().unwrap_or_default(),
                g["name"].as_str().unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The market of a watchlist symbol, from its suffix.
fn symbol_market(symbol: &str) -> Option<&'static str> {
    match symbol.rsplit_once('.')?.1.to_ascii_uppercase().as_str() {
        "US" => Some("US"),
        "HK" => Some("HK"),
        "SH" | "SZ" => Some("CN"),
        "SG" => Some("SG"),
        _ => None,
    }
}

/// Turn the watchlist groups (`[{id, name, securities[]}]`) into
/// `{groups[]{id, name, all?}, securities[]{..., group_ids[]}}`: each security once, in
/// the order first seen (the "all" group comes first), with the ids of the
/// groups it is in besides the all group (marked `all: true`); then filter and page it.
fn shape_watchlist(groups: Vec<Value>, p: &WatchlistParam) -> Result<Value, McpError> {
    let symbol_only = match p
        .fields
        .as_deref()
        .map(str::trim)
        .map(str::to_ascii_lowercase)
    {
        None => false,
        Some(f) if f.is_empty() || f == "full" => false,
        Some(f) if f == "symbol" => true,
        Some(f) => {
            return Err(McpError::invalid_params(
                format!("invalid fields '{f}': expected full or symbol"),
                None,
            ));
        }
    };
    let market = match p.market.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(m) => match m.to_ascii_uppercase().as_str() {
            "US" | "HK" | "CN" | "SG" => Some(m.to_ascii_uppercase()),
            "SH" | "SZ" | "A" => Some("CN".to_owned()),
            _ => {
                return Err(McpError::invalid_params(
                    format!("invalid market '{m}': expected US, HK, CN or SG"),
                    None,
                ));
            }
        },
    };

    let all_id = all_group_id(&groups);
    let mut group_list = Vec::with_capacity(groups.len());
    let mut order: Vec<String> = Vec::new();
    let mut securities: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
    let mut members: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    for mut group in groups {
        let id = group_id(&group);
        let all = all_id.as_deref() == Some(id.as_str());
        let list = match group.get_mut("securities").map(Value::take) {
            Some(Value::Array(list)) => list,
            _ => Vec::new(),
        };
        for sec in list {
            let Some(symbol) = sec.get("symbol").and_then(Value::as_str).map(str::to_owned) else {
                continue;
            };
            let ids = members.entry(symbol.clone()).or_default();
            if !all && !ids.contains(&id) {
                ids.push(id.clone());
            }
            if let std::collections::hash_map::Entry::Vacant(slot) = securities.entry(symbol) {
                order.push(slot.key().clone());
                slot.insert(sec);
            }
        }
        let mut entry = serde_json::json!({
            "id": id,
            "name": group.get("name").cloned().unwrap_or(Value::Null),
        });
        if all {
            entry["all"] = true.into();
        }
        group_list.push(entry);
    }

    let wanted_group = match p.group.as_deref().map(str::trim).filter(|g| !g.is_empty()) {
        None => None,
        Some(want) => {
            // An id match wins; then "all" is the system all group (a user's own
            // "All" group is reached by its id); a name may be shared by
            // several groups.
            let mut by_id: Vec<&Value> = group_list
                .iter()
                .filter(|g| g["id"].as_str() == Some(want))
                .collect();
            if by_id.is_empty() && want.eq_ignore_ascii_case("all") {
                by_id = group_list
                    .iter()
                    .filter(|g| g["all"].as_bool() == Some(true))
                    .collect();
            }
            let found: Vec<&Value> = if by_id.is_empty() {
                group_list
                    .iter()
                    .filter(|g| {
                        g["name"]
                            .as_str()
                            .is_some_and(|n| n.eq_ignore_ascii_case(want))
                    })
                    .collect()
            } else {
                by_id
            };
            match found.as_slice() {
                [g] => {
                    let id = g["id"].as_str().unwrap_or_default().to_owned();
                    let all = all_id.as_deref() == Some(id.as_str());
                    Some((id, all))
                }
                [_, _, ..] => {
                    return Err(McpError::invalid_params(
                        format!(
                            "{} watchlist groups are named '{want}': {}; pass group as one of these ids",
                            found.len(),
                            id_and_names(found.iter().copied())
                        ),
                        None,
                    ));
                }
                [] => {
                    return Err(McpError::invalid_params(
                        format!(
                            "no watchlist group '{want}'; groups (id (name)): {}",
                            id_and_names(group_list.iter())
                        ),
                        None,
                    ));
                }
            }
        }
    };

    let filtered: Vec<String> = order
        .into_iter()
        .filter(|symbol| {
            market
                .as_ref()
                .is_none_or(|m| symbol_market(symbol) == Some(m.as_str()))
                && wanted_group.as_ref().is_none_or(|(id, all)| {
                    *all || members.get(symbol).is_some_and(|ids| ids.contains(id))
                })
        })
        .collect();
    let total = filtered.len();
    let requested_offset = p.offset.unwrap_or(0);
    let offset = requested_offset.min(total);
    let limit = p
        .limit
        .filter(|l| *l > 0)
        .unwrap_or(WATCHLIST_MAX_LIMIT)
        .min(WATCHLIST_MAX_LIMIT);
    let end = offset.saturating_add(limit).min(total);
    let page: Vec<Value> = filtered[offset..end]
        .iter()
        .filter_map(|symbol| {
            let mut sec = securities.remove(symbol)?;
            if let Value::Object(map) = &mut sec {
                if symbol_only {
                    map.retain(|k, _| k == "symbol" || k == "name");
                }
                let ids = members.remove(symbol).unwrap_or_default();
                map.insert("group_ids".into(), ids.into());
            }
            Some(sec)
        })
        .collect();
    let mut result = serde_json::json!({
        "groups": group_list,
        "securities": page,
        "total": total,
        "offset": requested_offset,
        "returned": end - offset,
        "has_more": end < total,
    });
    if end < total {
        result["next_offset"] = end.into();
    }
    Ok(result)
}

pub async fn watchlist(
    mctx: &crate::tools::McpContext,
    p: WatchlistParam,
) -> Result<CallToolResult, McpError> {
    let ctx = mctx.get_quote_context().await;
    let result = ctx.watchlist().await.map_err(|e| {
        mctx.evict_quote_context();
        Error::longbridge(e)
    })?;
    // `market` on every security is derivable from the symbol suffix (and is
    // "Unknown" for crypto).
    let mut value = serde_json::to_value(&result).map_err(Error::Serialize)?;
    crate::serialize::drop_keys(&mut value, &["market"]);
    let groups = match value {
        Value::Array(groups) => groups,
        other => vec![other],
    };
    tool_json(&shape_watchlist(groups, &p)?)
}

pub async fn filings(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    let ctx = mctx.get_quote_context().await;
    let result = ctx.filings(p.symbol).await.map_err(|e| {
        mctx.evict_quote_context();
        Error::longbridge(e)
    })?;
    tool_json(&result)
}

pub async fn warrant_issuers(mctx: &crate::tools::McpContext) -> Result<CallToolResult, McpError> {
    // WS→HTTP (id 514, POST /quote/warrants/issuers). Unwrap `issuer_info`, rename
    // the proto `id` to the SDK's `issuer_id`, drop `name_hk` (Traditional-script
    // twin of `name_cn` on every issuer row).
    let client = mctx.create_http_client();
    http_post_tool_reshape(
        &client,
        "/quote/warrants/issuers",
        serde_json::json!({}),
        Some("issuer_info"),
        &[("id", "issuer_id")],
        &["name_hk"],
        &[],
        false,
    )
    .await
}

pub async fn warrant_list(
    mctx: &crate::tools::McpContext,
    p: WarrantListParam,
) -> Result<CallToolResult, McpError> {
    // Default to the most-traded warrants first, the usual "list the
    // warrants on X" intent.
    let sort_by = parse::parse_warrant_sort_by(p.sort_by.as_deref().unwrap_or("Volume"))?;
    let sort_order = parse::parse_sort_order_type(p.sort_order.as_deref().unwrap_or("Descending"))?;

    let warrant_types: Option<Vec<_>> = p
        .warrant_type
        .as_deref()
        .map(|v| {
            v.iter()
                .map(|s| parse::parse_warrant_type(s))
                .collect::<Result<_, _>>()
        })
        .transpose()?;
    let expiry_dates: Option<Vec<_>> = p
        .expiry_date
        .as_deref()
        .map(|v| {
            v.iter()
                .map(|s| parse::parse_warrant_expiry_date(s))
                .collect::<Result<_, _>>()
        })
        .transpose()?;
    let price_types: Option<Vec<_>> = p
        .price_type
        .as_deref()
        .map(|v| {
            v.iter()
                .map(|s| parse::parse_warrant_price_type(s))
                .collect::<Result<_, _>>()
        })
        .transpose()?;
    let statuses: Option<Vec<_>> = p
        .status
        .as_deref()
        .map(|v| {
            v.iter()
                .map(|s| parse::parse_warrant_status(s))
                .collect::<Result<_, _>>()
        })
        .transpose()?;

    // WS→HTTP (id 515, POST /quote/warrants). Nested `filter_config` (sort_by/
    // sort_order/sort_offset/sort_count + optional type/issuer/expiry_date/
    // price_type/status int arrays). Unwrap `warrant_list` (drops `total_count`),
    // rename `change_val`→`change_value` & `type`→`warrant_type`, map the
    // `warrant_type`/`status` ints to SDK enum names, `""`→null, round to 6 dp.
    // NOTE: `name` differs by language (WS returns the code/EN name, REST the
    // localized name) — request `language` mapping to be confirmed; and the
    // filter-enum int encodings are per proto but only the no-filter path is
    // runtime-verified so far.
    let mut fc = serde_json::json!({
        "sort_by": sort_by as i32,
        "sort_order": sort_order as i32,
        "sort_offset": 0,
        "sort_count": 20,
    });
    if let Some(v) = &warrant_types {
        fc["type"] = v.iter().map(|x| *x as i32).collect();
    }
    if let Some(v) = &p.issuer {
        fc["issuer"] = v.clone().into();
    }
    if let Some(v) = &expiry_dates {
        fc["expiry_date"] = v.iter().map(|x| *x as i32).collect();
    }
    if let Some(v) = &price_types {
        fc["price_type"] = v.iter().map(|x| *x as i32).collect();
    }
    if let Some(v) = &statuses {
        fc["status"] = v.iter().map(|x| *x as i32).collect();
    }
    let client = mctx.create_http_client();
    let mut value = http_post_value(
        &client,
        "/quote/warrants",
        serde_json::json!({ "symbol": p.symbol, "filter_config": fc, "language": 1 }),
        Some("warrant_list"),
        &[("change_val", "change_value"), ("type", "warrant_type")],
        &[],
        &[],
    )
    .await?;
    map_enum_path::<longbridge::quote::WarrantType>(&mut value, &["*", "warrant_type"]);
    map_enum_path::<longbridge::quote::WarrantStatus>(&mut value, &["*", "status"]);
    crate::serialize::empty_str_to_null(&mut value);
    crate::serialize::round_decimals(&mut value, 6);
    tool_json(&value)
}

/// Default calc indexes when the caller omits `indexes`: common quote fields
/// (last_done, change_value, change_rate, volume) plus the `longbridge
/// calc-index` CLI valuation default (pe, pb, dps_rate, turnover_rate, mktcap).
const DEFAULT_CALC_INDEXES: [&str; 9] = [
    "LastDone",
    "ChangeValue",
    "ChangeRate",
    "Volume",
    "PeTtmRatio",
    "PbRatio",
    "DividendRatioTtm",
    "TurnoverRate",
    "TotalMarketValue",
];

pub async fn calc_indexes(
    mctx: &crate::tools::McpContext,
    p: CalcIndexesParam,
) -> Result<CallToolResult, McpError> {
    let index_strs: Vec<&str> = if p.indexes.is_empty() {
        DEFAULT_CALC_INDEXES.to_vec()
    } else {
        p.indexes.iter().map(String::as_str).collect()
    };
    let indexes: Vec<CalcIndex> = index_strs
        .iter()
        .map(|s| parse::parse_calc_index(s))
        .collect::<Result<_, _>>()?;
    let value = calc_index_rows(mctx, p.symbols, &indexes).await?;
    tool_json(&value)
}

/// Fetch `indexes` for `symbols` in one upstream call and return the
/// `calc_indexes` rows: a top-level array, one object per symbol holding
/// `symbol` and the requested index fields (`null` when the security has no
/// value). Shared by `calc_indexes` and the tools that enrich their rows with
/// a calc index (`industry_valuation`, `valuation_comparison`).
pub async fn calc_index_rows(
    mctx: &McpContext,
    symbols: Vec<String>,
    indexes: &[CalcIndex],
) -> Result<Value, McpError> {
    // WS→HTTP (id 520, POST /quote/calc-indexes). Body uses `symbols` (plural) +
    // `calc_index` proto ints. Unwrap `security_calc_index`, rename `change_val`
    // → `change_value`, drop `volume_str`. The backend fills unrequested fields
    // with `""`; convert to null and strip so only requested indexes remain
    // (matching the SDK's null-then-strip). vega/rho are ÷100 (normalize_greeks).
    let index_ints: Vec<i32> = indexes
        .iter()
        .map(|i| longbridge_proto::quote::CalcIndex::from(*i) as i32)
        .collect();
    let client = mctx.create_http_client();
    let mut value = http_post_value(
        &client,
        "/quote/calc-indexes",
        serde_json::json!({ "symbols": symbols, "calc_index": index_ints }),
        Some("security_calc_index"),
        &[("change_val", "change_value")],
        &["volume_str"],
        &[],
    )
    .await?;
    if let Some(arr) = value.as_array_mut() {
        for row in arr.iter_mut() {
            if let Some(obj) = row.as_object_mut() {
                for k in ["vega", "rho"] {
                    if let Some(s) = obj
                        .get(k)
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        && let Ok(d) = s.parse::<rust_decimal::Decimal>()
                    {
                        obj.insert(
                            k.to_string(),
                            serde_json::Value::String(
                                (d / rust_decimal::Decimal::ONE_HUNDRED).to_string(),
                            ),
                        );
                    }
                }
            }
        }
    }
    crate::serialize::empty_str_to_null(&mut value);
    crate::serialize::strip_nulls(&mut value);
    let fields: Vec<String> = indexes
        .iter()
        .filter_map(|i| parse::calc_index_field(*i))
        .collect();
    keep_requested_calc_fields(&mut value, &fields);
    Ok(value)
}

/// Keep only the requested index fields on each calc-index row, with `null`
/// for the requested ones the backend left out.
///
/// The backend fills unrequested integer fields (`volume`, `outstanding_qty`,
/// `open_interest`) with `"0"` rather than `""`, so they survive the
/// empty-string strip and read as real zeros. It also returns nothing for
/// indexes a security doesn't have — PE/PB/dividend yield for a market index
/// such as 000300.SH or HSI.HK — and a missing key alone doesn't tell the
/// model the value is unavailable rather than lost; an explicit `null` does.
fn keep_requested_calc_fields(value: &mut serde_json::Value, fields: &[String]) {
    let Some(rows) = value.as_array_mut() else {
        return;
    };
    for row in rows.iter_mut() {
        let Some(obj) = row.as_object_mut() else {
            continue;
        };
        obj.retain(|key, _| key == "symbol" || fields.iter().any(|f| f == key));
        for field in fields {
            obj.entry(field.clone()).or_insert(serde_json::Value::Null);
        }
    }
}

/// Normalize the option Greeks on a calc-index row to the values the Longbridge
/// app displays.
///
/// - `theta`: the API already returns a per-day value (the raw annualized value
///   has been divided by 365 on the server), so it is used as-is.
/// - `vega`:  the API returns the value scaled by 100 (per 1% IV change);
///   divide by 100 for the per-unit value.
/// - `rho`:   the API returns the value scaled by 100 (per 1% rate change);
///   divide by 100 for the per-unit value.
pub async fn create_watchlist_group(
    mctx: &crate::tools::McpContext,
    p: CreateWatchlistGroupParam,
) -> Result<CallToolResult, McpError> {
    let mut req = RequestCreateWatchlistGroup::new(p.name);
    if let Some(securities) = p.securities {
        req = req.securities(securities);
    }
    let ctx = mctx.get_quote_context().await;
    let id = ctx.create_watchlist_group(req).await.map_err(|e| {
        mctx.evict_quote_context();
        Error::longbridge(e)
    })?;
    tool_json(&serde_json::json!({ "id": id }))
}

pub async fn delete_watchlist_group(
    mctx: &crate::tools::McpContext,
    p: DeleteWatchlistGroupParam,
) -> Result<CallToolResult, McpError> {
    let ctx = mctx.get_quote_context().await;
    let id = p.id;
    ctx.delete_watchlist_group(id, p.purge).await.map_err(|e| {
        mctx.evict_quote_context();
        Error::longbridge(e)
    })?;
    tool_json(&serde_json::json!({ "id": id, "deleted": true }))
}

/// The `mode` values [`parse_watchlist_update_mode`] accepts.
pub const WATCHLIST_UPDATE_MODE_VALUES: &[&str] = &["add", "remove", "replace"];

/// Parse `update_watchlist_group`'s `mode`, case-insensitively. Omitted or
/// empty means replace.
fn parse_watchlist_update_mode(mode: Option<&str>) -> Result<SecuritiesUpdateMode, McpError> {
    // An unrecognized mode must not fall back to replace: "Add" used to
    // wipe the group down to the securities meant to be added.
    match mode.map(|m| m.trim().to_lowercase()).as_deref() {
        Some("add") => Ok(SecuritiesUpdateMode::Add),
        Some("remove") => Ok(SecuritiesUpdateMode::Remove),
        // An empty string is how strict-schema clients fill an unused field.
        None | Some("" | "replace") => Ok(SecuritiesUpdateMode::Replace),
        Some(_) => Err(McpError::invalid_params(
            format!(
                "invalid mode: '{}', expected one of: add, remove, replace",
                mode.unwrap_or_default()
            ),
            None,
        )),
    }
}

pub async fn update_watchlist_group(
    mctx: &crate::tools::McpContext,
    p: UpdateWatchlistGroupParam,
) -> Result<CallToolResult, McpError> {
    let id = p.id;
    let mut req = RequestUpdateWatchlistGroup::new(id);
    if let Some(name) = p.name {
        req = req.name(name);
    }
    if let Some(securities) = p.securities {
        req = req.securities(securities);
        req = req.mode(parse_watchlist_update_mode(p.mode.as_deref())?);
    }
    let ctx = mctx.get_quote_context().await;
    ctx.update_watchlist_group(req).await.map_err(|e| {
        mctx.evict_quote_context();
        Error::longbridge(e)
    })?;
    tool_json(&serde_json::json!({ "id": id, "updated": true }))
}

pub async fn security_list(
    mctx: &crate::tools::McpContext,
    p: SecurityListParam,
) -> Result<CallToolResult, McpError> {
    let market = parse::parse_market(&p.market)?;
    let category = match p.category {
        Some(ref s) => Some(parse::parse_security_list_category(s)?),
        None => None,
    };
    let ctx = mctx.get_quote_context().await;
    let all = ctx.security_list(market, category).await.map_err(|e| {
        mctx.evict_quote_context();
        Error::longbridge(e)
    })?;

    let page = p.page.unwrap_or(1).max(1);
    let count = p.count.unwrap_or(50).max(1);
    let total = all.len();
    let start = (page - 1) * count;
    let items: Vec<_> = all.into_iter().skip(start).take(count).collect();
    tool_json(&serde_json::json!({
        "total": total,
        "page": page,
        "count": count,
        "items": items,
    }))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ShortPositionsParam {
    /// Security symbol, e.g. "AAPL.US" (US) or "700.HK" (HK). Market is inferred from suffix.
    pub symbol: String,
    /// Number of records to return (1-100, default 20)
    #[serde(default, deserialize_with = "tolerant_option_usize")]
    #[schemars(range(min = 1, max = 100))]
    pub count: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct OptionVolumeParam {
    /// Underlying symbol (US market only), e.g. "AAPL.US"
    pub symbol: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct OptionVolumeDailyParam {
    /// Underlying symbol (US market only), e.g. "AAPL.US"
    pub symbol: String,
    /// Number of trading days to return (default 20)
    #[serde(default, deserialize_with = "tolerant_option_usize")]
    #[schemars(range(min = 1, max = 1000))]
    pub count: Option<usize>,
}

pub async fn short_positions(
    mctx: &crate::tools::McpContext,
    p: ShortPositionsParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let count = p.count.unwrap_or(20).clamp(1, 100);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .to_string();
    let page_size = count.to_string();
    let params = [
        ("symbol", p.symbol.as_str()),
        ("last_timestamp", now.as_str()),
        ("page_size", page_size.as_str()),
    ];
    // Route to HK or US endpoint based on symbol suffix
    let is_hk = parse::hk_or_us_symbol(&p.symbol)?;
    let path = if is_hk {
        "/v1/quote/short-positions/hk"
    } else {
        "/v1/quote/short-positions/us"
    };
    let unix_paths: &[&str] = if is_hk {
        &["data.*.timestamp", "update_timestamp"]
    } else {
        &["data.*.timestamp"]
    };
    let result = http_get_tool_unix(&client, path, &params, unix_paths).await?;
    Ok(normalize_short_positions(result, is_hk, &p.symbol))
}

/// Normalize short_positions response to a unified schema regardless of market.
///
/// Unified data[] item fields:
///   timestamp   RFC3339
///   short_shares  number of open short shares (US: current_shares_short; HK: amount)
///   rate          decimal ratio (e.g. 0.0092 = 0.92%)
///   close         previous close price (US: close; HK: cost → renamed)
///   days_to_cover US only
///   avg_daily_vol US only (from avg_daily_share_volume)
///   balance       HK only — outstanding short position value (HKD)
fn normalize_short_positions(result: CallToolResult, is_hk: bool, symbol: &str) -> CallToolResult {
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

    // Remove top-level update_timestamp (redundant with data[].timestamp)
    if let Some(obj) = d.as_object_mut() {
        obj.remove("update_timestamp");
    }

    if let Some(items) = d.get_mut("data").and_then(|v| v.as_array_mut()) {
        for item in items.iter_mut() {
            let Some(obj) = item.as_object_mut() else {
                continue;
            };
            if is_hk {
                // amount → short_shares
                if let Some(v) = obj.remove("amount") {
                    obj.insert("short_shares".to_string(), v);
                }
                // cost → close
                if let Some(v) = obj.remove("cost") {
                    obj.insert("close".to_string(), v);
                }
            } else {
                // current_shares_short → short_shares
                if let Some(v) = obj.remove("current_shares_short") {
                    obj.insert("short_shares".to_string(), v);
                }
                // avg_daily_share_volume → avg_daily_vol
                if let Some(v) = obj.remove("avg_daily_share_volume") {
                    obj.insert("avg_daily_vol".to_string(), v);
                }
            }
        }
    }

    // HKEX dates are stamped at Hong Kong midnight, the previous day in UTC.
    localize_tool_output("short_positions", &mut d, Some(symbol));

    let Ok(json) = serde_json::to_string(&d) else {
        return result;
    };
    CallToolResult::success(vec![rmcp::model::ContentBlock::text(json)])
}

pub async fn option_volume(
    mctx: &crate::tools::McpContext,
    p: OptionVolumeParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let params = [("symbol", p.symbol.as_str())];
    http_get_tool(&client, "/v1/quote/option-volume-stats", &params).await
}

pub async fn option_volume_daily(
    mctx: &crate::tools::McpContext,
    p: OptionVolumeDailyParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .to_string();
    let line_num = p.count.unwrap_or(20).to_string();
    let params = [
        ("symbol", p.symbol.as_str()),
        ("timestamp", now.as_str()),
        ("line_num", line_num.as_str()),
        ("direction", "1"),
    ];
    // `underlying_symbol` on every row == the queried `symbol`.
    let result = http_get_tool_unix_dropping(
        &client,
        "/v1/quote/option-volume-stats/daily",
        &params,
        &["stats.*.timestamp"],
        &["underlying_symbol"],
    )
    .await?;
    Ok(localize_result(
        "option_volume_daily",
        result,
        Some(&p.symbol),
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn static_info_dividend_yield_becomes_dividend_per_share() {
        let mut value = serde_json::json!([
            {"symbol": "179.HK", "currency": "HKD", "dividend_yield": "0.61"},
            {"symbol": "BTCUSD.BKKT", "name": "Bitcoin"}
        ]);
        super::rename_dividend_per_share(&mut value);
        assert_eq!(
            value[0]["dividend_per_share"],
            serde_json::json!("0.61"),
            "value kept"
        );
        assert!(
            value[0].get("dividend_yield").is_none(),
            "misleading key removed"
        );
        assert!(
            value[1].get("dividend_per_share").is_none(),
            "rows without it untouched"
        );
    }

    #[test]
    fn calc_rows_keep_requested_fields_and_null_the_missing_ones() {
        let mut v = serde_json::json!([
            {"symbol": "000300.SH", "last_done": "3909.12", "volume": "0",
             "outstanding_qty": "0", "open_interest": "0"},
            {"symbol": "600519.SH", "last_done": "1427.56", "pe_ttm_ratio": "21.72",
             "volume": "0", "open_interest": "0"},
        ]);
        let fields = vec!["last_done".to_string(), "pe_ttm_ratio".to_string()];
        super::keep_requested_calc_fields(&mut v, &fields);
        assert_eq!(
            v,
            serde_json::json!([
                {"symbol": "000300.SH", "last_done": "3909.12", "pe_ttm_ratio": null},
                {"symbol": "600519.SH", "last_done": "1427.56", "pe_ttm_ratio": "21.72"},
            ]),
            "unrequested zero fields are dropped and missing requested ones are null"
        );
    }

    #[test]
    fn calc_index_fields_are_snake_case_names() {
        use crate::tools::support::parse::{calc_index_field, parse_calc_index};
        let field = |s: &str| {
            calc_index_field(parse_calc_index(s).expect("a known calc index"))
                .expect("every known index has a field")
        };
        assert_eq!(field("PeTtmRatio"), "pe_ttm_ratio", "PE field name");
        assert_eq!(
            field("change_value"),
            "change_value",
            "renamed change field"
        );
        assert_eq!(
            field("FiveMinutesChangeRate"),
            "five_minutes_change_rate",
            "multi-word name"
        );
        assert_eq!(field("Vega"), "vega", "single-word name");
    }

    fn bar_timestamps(result: rmcp::model::CallToolResult) -> Vec<String> {
        let text = result
            .content
            .first()
            .and_then(|c| c.as_text())
            .map(|t| t.text.clone())
            .expect("reshaped candlesticks should be a text result");
        let bars: serde_json::Value = serde_json::from_str(&text).expect("valid JSON result");
        bars.as_array()
            .expect("candlesticks reshape to a top-level array")
            .iter()
            .map(|bar| {
                bar["timestamp"]
                    .as_str()
                    .expect("timestamp string")
                    .to_string()
            })
            .collect()
    }

    /// The REST payload stamps a daily bar at exchange-local midnight as unix
    /// seconds. For Hong Kong that is the previous UTC day, so the date prefix
    /// of a `Z` timestamp named the wrong trading day (the T13 report).
    #[test]
    fn candlestick_timestamps_carry_the_exchange_offset() {
        // 1793635200 = 2026-11-02T16:00:00Z, the HK/A-share bar for 2026-11-03.
        let hk = r#"{"candlesticks":[{"timestamp":"1793635200","close":"23784.000"}]}"#;
        assert_eq!(
            bar_timestamps(
                super::reshape_candlesticks(hk, "HSI.HK", longbridge::quote::AdjustType::NoAdjust)
                    .unwrap()
            ),
            ["2026-11-03T00:00:00+08:00"]
        );
        assert_eq!(
            bar_timestamps(
                super::reshape_candlesticks(
                    hk,
                    "600519.SH",
                    longbridge::quote::AdjustType::NoAdjust
                )
                .unwrap()
            ),
            ["2026-11-03T00:00:00+08:00"]
        );
        // 1793332800 = 2026-10-30T04:00:00Z, the US bar for 2026-10-30 (EDT).
        let us = r#"{"candlesticks":[{"timestamp":"1793332800","close":"344.630"}]}"#;
        assert_eq!(
            bar_timestamps(
                super::reshape_candlesticks(us, "AAPL.US", longbridge::quote::AdjustType::NoAdjust)
                    .unwrap()
            ),
            ["2026-10-30T00:00:00-04:00"]
        );
    }

    #[test]
    fn short_position_timestamps_carry_the_exchange_offset() {
        // HKEX short-position dates are stamped at Hong Kong midnight:
        // 2026-10-08T16:00:00Z is the 2026-10-09 record.
        let raw = r#"{"data":[{"timestamp":"2026-10-08T16:00:00Z","amount":"1"}]}"#;
        let result =
            rmcp::model::CallToolResult::success(vec![rmcp::model::ContentBlock::text(raw)]);
        let text = super::normalize_short_positions(result, true, "700.HK")
            .content
            .first()
            .and_then(|c| c.as_text())
            .map(|t| t.text.clone())
            .expect("text result");
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["data"][0]["timestamp"], "2026-10-09T00:00:00+08:00");
    }

    #[test]
    fn quote_extended_session_timestamps_are_converted_from_unix() {
        // Live `quote` returned these as raw unix strings (e.g. "1793753993").
        let mut value = serde_json::json!([{
            "symbol": "AAPL.US",
            "timestamp": "1793739601",
            "pre_market_quote": { "timestamp": "1793716201" },
            "post_market_quote": { "timestamp": "1793753993" },
            "overnight_quote": { "timestamp": "1793773746" },
        }, {
            "symbol": "700.HK",
            "timestamp": "1793773769",
            "pre_market_quote": null,
        }]);
        crate::serialize::convert_unix_paths(&mut value, super::QUOTE_UNIX_PATHS);
        assert_eq!(value[0]["timestamp"], "2026-11-03T21:00:01Z");
        assert_eq!(
            value[0]["pre_market_quote"]["timestamp"],
            "2026-11-03T14:30:01Z"
        );
        assert_eq!(
            value[0]["post_market_quote"]["timestamp"],
            "2026-11-04T00:59:53Z"
        );
        assert_eq!(
            value[0]["overnight_quote"]["timestamp"],
            "2026-11-04T06:29:06Z"
        );
        assert!(value[1]["pre_market_quote"].is_null());
    }

    #[test]
    fn candlestick_timestamps_stay_utc_for_unknown_markets() {
        let raw = r#"{"candlesticks":[{"timestamp":"1793635200","close":"1.000"}]}"#;
        assert_eq!(
            bar_timestamps(
                super::reshape_candlesticks(raw, "XYZ", longbridge::quote::AdjustType::NoAdjust)
                    .unwrap()
            ),
            ["2026-11-02T16:00:00Z"]
        );
    }

    /// Each bar says whether its prices are forward-adjusted, taken from the
    /// request: upstream's reply does not carry it.
    #[test]
    fn candlesticks_carry_their_adjust_type() {
        use longbridge::quote::AdjustType;

        let raw = r#"{"candlesticks":[{"timestamp":"1793635200","close":"1.000"},
            {"timestamp":"1793721600","close":"2.000"}]}"#;
        let adjust_of = |adjust: AdjustType| -> Vec<serde_json::Value> {
            let result =
                super::reshape_candlesticks(raw, "700.HK", adjust).expect("reshape succeeds");
            let text = &result.content[0].as_text().expect("text result").text;
            let bars: serde_json::Value = serde_json::from_str(text).expect("valid JSON");
            bars.as_array()
                .expect("top-level array")
                .iter()
                .map(|bar| bar["adjust"].clone())
                .collect()
        };
        assert_eq!(
            adjust_of(AdjustType::NoAdjust),
            ["none", "none"],
            "unadjusted bars say so"
        );
        assert_eq!(
            adjust_of(AdjustType::ForwardAdjust),
            ["forward", "forward"],
            "forward-adjusted bars say so"
        );
    }

    #[test]
    fn exchange_today_follows_the_exchange_clock() {
        // 2026-10-15 20:00 UTC is already 10-16 in Hong Kong, still 10-15 in New York.
        let now = time::macros::datetime!(2026-10-15 20:00 UTC);
        assert_eq!(super::exchange_today("700.HK", now), "2026-10-16");
        assert_eq!(super::exchange_today("NVDA.US", now), "2026-10-15");
        assert_eq!(super::exchange_today("XYZ", now), "2026-10-15");
    }

    #[test]
    fn expired_option_dates_are_dropped() {
        let mut dates = vec![
            serde_json::json!("2026-10-12"),
            serde_json::json!("2026-10-16"),
            serde_json::json!("2026-10-23"),
        ];
        super::drop_expired(&mut dates, "2026-10-16");
        assert_eq!(
            dates,
            vec![
                serde_json::json!("2026-10-16"),
                serde_json::json!("2026-10-23")
            ]
        );
    }
    use serde_json::json;

    use super::normalize_extended_sessions;
    use super::{TRADING_DAYS_WINDOW, trading_day_windows};

    #[test]
    fn trading_day_windows_cover_the_range_without_gaps_or_overlap() {
        let start = time::macros::date!(2026 - 10 - 01);
        let end = time::macros::date!(2027 - 12 - 31);
        let windows = trading_day_windows(start, end);
        assert_eq!(
            windows.first().map(|w| w.0),
            Some(start),
            "must start at start"
        );
        assert_eq!(windows.last().map(|w| w.1), Some(end), "must end at end");
        for w in &windows {
            assert!(
                (w.1 - w.0).whole_days() <= TRADING_DAYS_WINDOW,
                "each window must fit the endpoint's span limit"
            );
        }
        for pair in windows.windows(2) {
            assert_eq!(
                pair[1].0,
                pair[0].1 + time::Duration::days(1),
                "windows must be consecutive"
            );
        }
        assert_eq!(
            trading_day_windows(start, start),
            vec![(start, start)],
            "a one-day range is a single window"
        );
    }

    #[test]
    fn normalizes_sessions_string_last_done() {
        // Mirrors `serde_json::to_value(&Vec<SecurityQuote>)` when Decimal
        // serializes to strings: untraded sessions carry `last_done == "0"`.
        let mut value = json!([{
            "symbol": "MRVL.US",
            "last_done": "290.79",
            "pre_market_quote": { "last_done": "0", "volume": 0 },
            "post_market_quote": { "last_done": "318.765", "volume": 8071540 },
            "overnight_quote": serde_json::Value::Null,
        }]);
        normalize_extended_sessions(&mut value);
        let obj = value[0].as_object().unwrap();

        // `_quote` suffix dropped.
        assert!(!obj.contains_key("pre_market_quote"));
        assert!(!obj.contains_key("post_market_quote"));
        assert!(!obj.contains_key("overnight_quote"));
        // Traded session kept, untraded/zero and null sessions become null.
        assert!(obj["post_market"].is_object());
        assert!(obj["overnight"].is_null());
        assert!(obj["pre_market"].is_null());
        // Order is post / overnight / pre.
        let keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        let pos = |k| keys.iter().position(|x| *x == k).unwrap();
        assert!(pos("post_market") < pos("overnight"));
        assert!(pos("overnight") < pos("pre_market"));
    }

    #[test]
    fn normalizes_sessions_numeric_last_done() {
        // When Decimal serializes to numbers instead of strings.
        let mut value = json!([{
            "symbol": "X",
            "post_market_quote": { "last_done": 100.5 },
            "overnight_quote": { "last_done": 0 },
            "pre_market_quote": serde_json::Value::Null,
        }]);
        normalize_extended_sessions(&mut value);
        let obj = value[0].as_object().unwrap();
        assert!(obj["post_market"].is_object());
        assert!(obj["overnight"].is_null());
        assert!(obj["pre_market"].is_null());
    }

    #[test]
    fn history_candlesticks_by_date_fills_defaults_from_symbol_alone() {
        let p: super::HistoryCandlesticksByDateParam =
            serde_json::from_value(json!({"symbol": "700.HK"}))
                .expect("symbol alone should be a valid call");
        assert_eq!(p.period, "day");
        assert_eq!(p.trade_sessions, "all");
        assert!(!p.forward_adjust);
        assert!(p.start_date.is_none() && p.end_date.is_none());
    }

    #[test]
    fn history_candlesticks_by_offset_fills_defaults_from_symbol_alone() {
        let p: super::HistoryCandlesticksByOffsetParam =
            serde_json::from_value(json!({"symbol": "AAPL.US"}))
                .expect("symbol alone should be a valid call");
        assert_eq!(p.period, "day");
        assert_eq!(p.trade_sessions, "all");
        assert_eq!(p.count, 100);
        assert!(!p.forward_adjust);
        assert!(!p.forward);
        assert!(p.time.is_none());
    }

    #[test]
    fn history_candlesticks_params_still_honour_explicit_values() {
        let p: super::HistoryCandlesticksByDateParam = serde_json::from_value(json!({
            "symbol": "700.HK",
            "period": "week",
            "forward_adjust": "true",
            "trade_sessions": "intraday",
            "start_date": "2026-01-01",
        }))
        .expect("explicit values should deserialize");
        assert_eq!(p.period, "week");
        assert_eq!(p.trade_sessions, "intraday");
        assert!(p.forward_adjust);
        assert_eq!(p.start_date.as_deref(), Some("2026-01-01"));
    }

    #[test]
    fn date_range_params_accept_their_previous_names() {
        let p: super::HistoryCandlesticksByDateParam = serde_json::from_value(json!({
            "symbol": "700.HK",
            "start": "2026-01-01",
            "end": "2026-02-01",
        }))
        .expect("start/end must still deserialize");
        assert_eq!(p.start_date.as_deref(), Some("2026-01-01"));
        assert_eq!(p.end_date.as_deref(), Some("2026-02-01"));
        let p: super::MarketDateRangeParam = serde_json::from_value(json!({
            "market": "HK",
            "start": "2026-01-01",
            "end": "2026-02-01",
        }))
        .expect("start/end must still deserialize");
        assert_eq!(p.start_date, "2026-01-01");
        assert_eq!(p.end_date, "2026-02-01");
    }

    fn count_out_of_limit_error() -> longbridge::Error {
        longbridge::Error::WsClient(longbridge::wsclient::WsClientError::ResponseError {
            status: 7,
            detail: Some(longbridge::wsclient::WsResponseErrorDetail {
                code: 301607,
                msg: "history candlestick symbol count out of limit, requested:100/limit:100"
                    .to_string(),
            }),
        })
    }

    #[test]
    fn validate_candlestick_count_rejects_zero() {
        assert!(
            super::validate_candlestick_count(0).is_err(),
            "count=0 must be rejected"
        );
        assert!(
            super::validate_candlestick_count(1).is_ok(),
            "count=1 is the minimum valid value"
        );
    }

    #[tokio::test]
    async fn boundary_retry_retries_once_at_the_reported_limit() {
        let mut attempts = Vec::new();
        let result = super::with_candlestick_count_boundary_retry(100, |count| {
            attempts.push(count);
            async move {
                if count == 100 {
                    Err(count_out_of_limit_error())
                } else {
                    Ok(count)
                }
            }
        })
        .await;
        assert_eq!(attempts, vec![100, 99]);
        assert_eq!(result.unwrap(), 99);
    }

    #[tokio::test]
    async fn boundary_retry_does_not_retry_below_count_one() {
        let mut attempts = Vec::new();
        let result = super::with_candlestick_count_boundary_retry(1, |count| {
            attempts.push(count);
            async move { Err::<usize, _>(count_out_of_limit_error()) }
        })
        .await;
        assert_eq!(attempts, vec![1]);
        assert!(
            result.is_err(),
            "count=1 must not retry at count-1=0, so the error should propagate"
        );
    }

    #[tokio::test]
    async fn boundary_retry_does_not_retry_unrelated_errors() {
        let mut attempts = Vec::new();
        let result = super::with_candlestick_count_boundary_retry(100, |count| {
            attempts.push(count);
            async move {
                Err::<usize, _>(longbridge::Error::WsClient(
                    longbridge::wsclient::WsClientError::ResponseError {
                        status: 7,
                        detail: Some(longbridge::wsclient::WsResponseErrorDetail {
                            code: 301600,
                            msg: "invalid symbol".to_string(),
                        }),
                    },
                ))
            }
        })
        .await;
        assert_eq!(attempts, vec![100]);
        assert!(
            result.is_err(),
            "an unrelated error code (301600, not 301607) must not trigger a retry"
        );
    }
}

#[cfg(test)]
mod watchlist_tests {
    use serde_json::{Value, json};

    use super::{
        MARKET_VALUES, WATCHLIST_FIELDS_VALUES, WATCHLIST_MAX_LIMIT, WATCHLIST_UPDATE_MODE_VALUES,
        WatchlistParam, parse_watchlist_update_mode, shape_watchlist,
    };

    #[test]
    fn every_advertised_watchlist_value_is_accepted() {
        for market in MARKET_VALUES {
            let p = WatchlistParam {
                market: Some((*market).to_owned()),
                ..WatchlistParam::default()
            };
            assert!(
                shape_watchlist(groups(), &p).is_ok(),
                "advertised market {market} must be accepted"
            );
        }
        for fields in WATCHLIST_FIELDS_VALUES {
            let p = WatchlistParam {
                fields: Some((*fields).to_owned()),
                ..WatchlistParam::default()
            };
            assert!(
                shape_watchlist(groups(), &p).is_ok(),
                "advertised fields {fields} must be accepted"
            );
        }
        for mode in WATCHLIST_UPDATE_MODE_VALUES {
            assert!(
                parse_watchlist_update_mode(Some(mode)).is_ok(),
                "advertised mode {mode} must parse"
            );
        }
        assert!(
            parse_watchlist_update_mode(Some("Add")).is_ok(),
            "mode stays case-insensitive"
        );
        assert!(
            parse_watchlist_update_mode(Some("append")).is_err(),
            "an unknown mode must not fall back to replace"
        );
    }

    fn sec(symbol: &str) -> Value {
        json!({"symbol": symbol, "name": format!("Name of {symbol}"), "watched_price": "1.23",
               "watched_at": "2026-06-17T09:02:09Z", "is_pinned": false})
    }

    fn groups() -> Vec<Value> {
        vec![
            json!({"id": "1", "name": "all", "securities": [sec("AAPL.US"), sec("700.HK"), sec("600519.SH"), sec("D05.SG")]}),
            json!({"id": "2", "name": "us", "securities": [sec("AAPL.US")]}),
            json!({"id": "-6", "name": "holdings", "securities": []}),
            json!({"id": "3", "name": "Tech", "securities": [sec("AAPL.US"), sec("700.HK")]}),
        ]
    }

    fn symbols(v: &Value) -> Vec<&str> {
        v["securities"]
            .as_array()
            .expect("securities array")
            .iter()
            .map(|s| s["symbol"].as_str().expect("symbol"))
            .collect()
    }

    #[test]
    fn each_security_once_with_its_group_ids() {
        let v = shape_watchlist(groups(), &WatchlistParam::default()).expect("shaped");
        assert_eq!(
            symbols(&v),
            ["AAPL.US", "700.HK", "600519.SH", "D05.SG"],
            "deduplicated, all-group order"
        );
        assert_eq!(
            v["securities"][0]["group_ids"],
            json!(["2", "3"]),
            "ids besides all"
        );
        assert_eq!(v["securities"][3]["group_ids"], json!([]), "only in all");
        assert_eq!(
            v["groups"].as_array().expect("groups").len(),
            4,
            "every group listed"
        );
        assert_eq!(
            v["groups"][2],
            json!({"id": "-6", "name": "holdings"}),
            "id and name only"
        );
        assert_eq!(v["total"], 4, "unique securities");
        assert_eq!(v["has_more"], false, "fits in one page");
        assert!(v.get("next_offset").is_none(), "no continuation");
    }

    #[test]
    fn group_by_name_or_id() {
        let p = WatchlistParam {
            group: Some("tech".into()),
            ..Default::default()
        };
        let v = shape_watchlist(groups(), &p).expect("shaped");
        assert_eq!(symbols(&v), ["AAPL.US", "700.HK"], "members of Tech");
        let p = WatchlistParam {
            group: Some("2".into()),
            ..Default::default()
        };
        assert_eq!(
            symbols(&shape_watchlist(groups(), &p).expect("shaped")),
            ["AAPL.US"],
            "by id"
        );
        let p = WatchlistParam {
            group: Some("ALL".into()),
            ..Default::default()
        };
        assert_eq!(
            shape_watchlist(groups(), &p).expect("shaped")["total"],
            4,
            "all keeps everything"
        );
        let p = WatchlistParam {
            group: Some("nope".into()),
            ..Default::default()
        };
        let err = shape_watchlist(groups(), &p).expect_err("unknown group");
        assert!(
            err.message
                .contains("1 (all), 2 (us), -6 (holdings), 3 (Tech)"),
            "lists the groups as id (name): {}",
            err.message
        );
    }

    #[test]
    fn market_filter_and_symbol_fields() {
        let p = WatchlistParam {
            market: Some("cn".into()),
            fields: Some("symbol".into()),
            ..Default::default()
        };
        let v = shape_watchlist(groups(), &p).expect("shaped");
        assert_eq!(symbols(&v), ["600519.SH"], "only .SH / .SZ for CN");
        let mut keys: Vec<&String> = v["securities"][0]
            .as_object()
            .expect("object")
            .keys()
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            ["group_ids", "name", "symbol"],
            "symbol, name and groups only"
        );
        let p = WatchlistParam {
            market: Some("JP".into()),
            ..Default::default()
        };
        assert!(
            shape_watchlist(groups(), &p).is_err(),
            "unknown market rejected"
        );
        let p = WatchlistParam {
            fields: Some("all".into()),
            ..Default::default()
        };
        assert!(
            shape_watchlist(groups(), &p).is_err(),
            "unknown fields rejected"
        );
    }

    #[test]
    fn limit_and_offset_page_unique_securities() {
        let p = WatchlistParam {
            limit: Some(3),
            ..Default::default()
        };
        let v = shape_watchlist(groups(), &p).expect("shaped");
        assert_eq!(
            symbols(&v),
            ["AAPL.US", "700.HK", "600519.SH"],
            "first page"
        );
        assert_eq!(v["next_offset"], 3, "continue at the 4th");
        let p = WatchlistParam {
            limit: Some(3),
            offset: Some(3),
            ..Default::default()
        };
        let v = shape_watchlist(groups(), &p).expect("shaped");
        assert_eq!(symbols(&v), ["D05.SG"], "last page");
        assert_eq!(v["has_more"], false, "done");
    }

    #[test]
    fn at_most_150_per_call() {
        let many: Vec<Value> = (0..450).map(|i| sec(&format!("S{i}.US"))).collect();
        let big = vec![json!({"id": "1", "name": "all", "securities": many})];
        let v = shape_watchlist(big.clone(), &WatchlistParam::default()).expect("shaped");
        assert_eq!(
            v["returned"], WATCHLIST_MAX_LIMIT,
            "default page is the max"
        );
        assert_eq!(
            v["next_offset"], WATCHLIST_MAX_LIMIT,
            "continue after the first page"
        );
        let p = WatchlistParam {
            limit: Some(1000),
            offset: Some(400),
            ..Default::default()
        };
        let v = shape_watchlist(big, &p).expect("shaped");
        assert_eq!(v["returned"], 50, "the rest");
        assert_eq!(v["total"], 450, "total unique");
        let p = WatchlistParam {
            offset: Some(10_000),
            ..Default::default()
        };
        let v = shape_watchlist(
            vec![json!({"id": "1", "name": "all", "securities": [sec("A.US")]})],
            &p,
        )
        .expect("past the end");
        assert_eq!(v["offset"], 10_000, "offset echoed as requested");
        assert_eq!(v["returned"], 0, "nothing past the end");
        assert_eq!(v["has_more"], false, "done");
    }

    #[test]
    fn duplicate_group_names_ask_for_an_id() {
        let mut gs = groups();
        gs.push(json!({"id": "4", "name": "tech", "securities": [sec("D05.SG")]}));
        let p = WatchlistParam {
            group: Some("Tech".into()),
            ..Default::default()
        };
        let err = shape_watchlist(gs.clone(), &p).expect_err("ambiguous name");
        assert!(
            err.message.contains("3 (Tech)") && err.message.contains("4 (tech)"),
            "lists both ids: {}",
            err.message
        );
        let p = WatchlistParam {
            group: Some("4".into()),
            ..Default::default()
        };
        let v = shape_watchlist(gs, &p).expect("by id");
        assert_eq!(symbols(&v), ["D05.SG"], "the id picks one group");
    }

    #[test]
    fn a_custom_group_named_all_is_not_the_all_group() {
        let gs = vec![
            json!({"id": "1", "name": "all", "securities": [sec("AAPL.US"), sec("700.HK")]}),
            json!({"id": "9", "name": "All", "securities": [sec("AAPL.US")]}),
        ];
        let v = shape_watchlist(gs, &WatchlistParam::default()).expect("shaped");
        assert_eq!(
            v["securities"][0]["group_ids"],
            json!(["9"]),
            "membership of the custom All kept"
        );
        assert_eq!(
            v["securities"][1]["group_ids"],
            json!([]),
            "only in the system all"
        );
        let gs = vec![
            json!({"id": "9", "name": "All", "securities": [sec("AAPL.US")]}),
            json!({"id": "3", "name": "Tech", "securities": [sec("700.HK")]}),
        ];
        let v = shape_watchlist(gs, &WatchlistParam::default()).expect("shaped");
        assert_eq!(
            v["securities"][0]["group_ids"],
            json!(["9"]),
            "an All that misses securities is an ordinary group"
        );
    }

    #[test]
    fn the_all_group_is_marked_and_group_all_picks_it() {
        let gs = vec![
            json!({"id": "1", "name": "all", "securities": [sec("AAPL.US"), sec("700.HK")]}),
            json!({"id": "9", "name": "All", "securities": [sec("AAPL.US")]}),
        ];
        let v = shape_watchlist(gs.clone(), &WatchlistParam::default()).expect("shaped");
        assert_eq!(v["groups"][0]["all"], true, "system all marked");
        assert!(v["groups"][1].get("all").is_none(), "custom All not marked");
        let p = WatchlistParam {
            group: Some("ALL".into()),
            ..Default::default()
        };
        let v = shape_watchlist(gs.clone(), &p).expect("all is not ambiguous");
        assert_eq!(symbols(&v), ["AAPL.US", "700.HK"], "the system all group");
        let p = WatchlistParam {
            group: Some("9".into()),
            ..Default::default()
        };
        let v = shape_watchlist(gs, &p).expect("custom All by id");
        assert_eq!(symbols(&v), ["AAPL.US"], "the custom All by its id");
    }

    #[test]
    fn group_accepts_a_numeric_id() {
        let p: WatchlistParam = serde_json::from_value(json!({"group": 3})).expect("number");
        assert_eq!(p.group.as_deref(), Some("3"), "number as id");
        let p: WatchlistParam = serde_json::from_value(json!({"group": -6})).expect("negative");
        assert_eq!(
            p.group.as_deref(),
            Some("-6"),
            "system groups have negative ids"
        );
        let v = shape_watchlist(groups(), &p).expect("holdings by id");
        assert_eq!(v["total"], 0, "holdings is empty");
    }

    #[test]
    fn sh_sz_and_a_mean_cn() {
        for m in ["SH", "sz", "A"] {
            let p = WatchlistParam {
                market: Some(m.into()),
                ..Default::default()
            };
            let v = shape_watchlist(groups(), &p).expect("alias");
            assert_eq!(symbols(&v), ["600519.SH"], "{m} is CN");
        }
    }

    /// The declared output schema lists every key the result carries, and the
    /// result carries every key the schema requires, in both field modes.
    #[test]
    fn result_matches_the_output_schema() {
        let schema = serde_json::to_value(rmcp::schemars::schema_for!(
            crate::tools::output::quote::WatchlistResponse
        ))
        .expect("schema");
        let def = |name: &str| -> Value {
            if name == "WatchlistResponse" {
                schema.clone()
            } else {
                schema["$defs"][name].clone()
            }
        };
        fn check(obj: &Value, def: &Value, what: &str) {
            let props = def["properties"].as_object().expect("properties");
            for key in obj.as_object().expect("object").keys() {
                assert!(props.contains_key(key), "{what}: {key} not in schema");
            }
            for key in def["required"].as_array().into_iter().flatten() {
                let key = key.as_str().expect("key");
                assert!(obj.get(key).is_some(), "{what}: required {key} missing");
            }
        }
        for fields in [None, Some("symbol")] {
            let p = WatchlistParam {
                fields: fields.map(Into::into),
                limit: Some(2),
                ..Default::default()
            };
            let v = shape_watchlist(groups(), &p).expect("shaped");
            check(&v, &def("WatchlistResponse"), "result");
            for g in v["groups"].as_array().expect("groups") {
                check(g, &def("WatchlistGroupEntry"), "group");
            }
            for s in v["securities"].as_array().expect("securities") {
                check(s, &def("WatchlistSecurityEntry"), "security");
            }
            assert!(v.get("next_offset").is_some(), "paged: next_offset present");
        }
    }
}
