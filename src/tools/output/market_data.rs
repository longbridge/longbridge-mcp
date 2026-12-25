//! Output schemas for the quote-family market-data tools (quotes, K-lines,
//! trades, option and warrant data) and the general reference tools (A/H
//! premium, index constituents, exchange and FX rates).
//!
//! Most of these responses come from the quote gateway's proto-JSON, so 64-bit
//! integers (volumes, counts) arrive as strings and a field the gateway leaves
//! unset is simply absent. Every field is therefore optional unless the tool
//! code always writes it, and numeric strings stay strings. Timestamps are
//! RFC3339; the tools listed in `support::exchange_time` render them in the
//! exchange's local time (an explicit UTC offset, e.g. `+08:00` for Hong Kong).
//!
//! Array-rooted tools declare the row type as `Vec<Row>`; the output contract
//! publishes it under `items`.

use std::collections::BTreeMap;

use rmcp::schemars::JsonSchema;
use rmcp::serde::Serialize;
use serde_json::Value;

/// Every `trade_status` of a quote row: the names of the SDK's quote
/// `TradeStatus` the tools map the wire code to.
pub const TRADE_STATUS_VALUES: &[&str] = &[
    "Normal",
    "Halted",
    "Delisted",
    "Fuse",
    "PrepareList",
    "CodeMoved",
    "ToBeOpened",
    "SplitStockHalts",
    "Expired",
    "WarrantPrepareList",
    "SuspendTrade",
];

/// Every `trade_session`: the names of the SDK's `TradeSession`.
pub const TRADE_SESSION_VALUES: &[&str] = &["Intraday", "Pre", "Post", "Overnight"];

/// Every `direction` of a trade tick: the names of the SDK's
/// `TradeDirection`.
pub const TRADE_DIRECTION_VALUES: &[&str] = &["Neutral", "Down", "Up"];

/// Every `warrant_type`: the names of the SDK's `WarrantType`.
pub const WARRANT_TYPE_VALUES: &[&str] = &["Unknown", "Call", "Put", "Bull", "Bear", "Inline"];

/// Every warrant listing `status`: the names of the SDK's `WarrantStatus`.
pub const WARRANT_STATUS_VALUES: &[&str] = &["Unknown", "Suspend", "PrepareList", "Normal"];

/// Every candlestick `adjust` label, set by the tool from the request.
pub const ADJUST_VALUES: &[&str] = &["none", "forward"];

/// The `enum` of an optional field: `values`, plus `null`, which the field's
/// type already admits. It narrows the strings the field can hold, not
/// whether it may be empty.
pub fn nullable_enum(values: &[&str]) -> Vec<Value> {
    values
        .iter()
        .map(|value| Value::from(*value))
        .chain([Value::Null])
        .collect()
}

/// Returned by `ah_premium`: A/H premium K-lines for a dual-listed stock.
#[derive(Debug, Serialize, JsonSchema)]
pub struct AhPremiumResponse {
    /// Bars, oldest first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub klines: Option<Vec<AhPremiumBar>>,
}

/// One `ah_premium` bar.
#[derive(Debug, Serialize, JsonSchema)]
pub struct AhPremiumBar {
    /// Bar time, RFC3339 in the exchange's local time (+08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// A-share price (CNY, decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aprice: Option<String>,
    /// A-share previous close (CNY, decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apreclose: Option<String>,
    /// H-share price (HKD, decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hprice: Option<String>,
    /// H-share previous close (HKD, decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hpreclose: Option<String>,
    /// Exchange rate used to compare the two prices (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency_rate: Option<String>,
    /// A/H premium as a ratio (decimal string; -0.27 means H trades 27% below
    /// A).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ahpremium_rate: Option<String>,
}

/// Returned by `ah_premium_intraday`: today's minute-by-minute A/H premium.
#[derive(Debug, Serialize, JsonSchema)]
pub struct AhPremiumIntradayResponse {
    /// Minute bars, oldest first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub klines: Option<Vec<AhPremiumIntradayBar>>,
    /// A-share previous close (CNY, decimal string), the same for every bar.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apreclose: Option<String>,
    /// H-share previous close (HKD, decimal string), the same for every bar.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hpreclose: Option<String>,
}

/// One `ah_premium_intraday` minute bar.
#[derive(Debug, Serialize, JsonSchema)]
pub struct AhPremiumIntradayBar {
    /// Minute, RFC3339 in the exchange's local time (+08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// A-share price (CNY, decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aprice: Option<String>,
    /// H-share price (HKD, decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hprice: Option<String>,
    /// Exchange rate used to compare the two prices at this minute (decimal
    /// string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency_rate: Option<String>,
    /// A/H premium as a ratio (decimal string; -0.27 means H trades 27% below
    /// A).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ahpremium_rate: Option<String>,
}

/// One `calc_indexes` row. Only the requested indexes are present; a
/// requested index the security has no value for is `null`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CalcIndexRow {
    /// Security symbol, e.g. "700.HK".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Latest price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_done: Option<String>,
    /// Price change versus the previous close (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_value: Option<String>,
    /// Price change rate versus the previous close (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_rate: Option<String>,
    /// Volume in shares (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    /// Turnover in the trading currency (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turnover: Option<String>,
    /// Year-to-date change rate (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ytd_change_rate: Option<String>,
    /// Turnover rate (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turnover_rate: Option<String>,
    /// Total market value in the trading currency (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_market_value: Option<String>,
    /// Net capital flow (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capital_flow: Option<String>,
    /// Intraday amplitude (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amplitude: Option<String>,
    /// Volume ratio (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume_ratio: Option<String>,
    /// Price-to-earnings ratio, TTM (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pe_ttm_ratio: Option<String>,
    /// Price-to-book ratio (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pb_ratio: Option<String>,
    /// Dividend yield, TTM (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dividend_ratio_ttm: Option<String>,
    /// 5-day change rate (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub five_day_change_rate: Option<String>,
    /// 10-day change rate (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ten_day_change_rate: Option<String>,
    /// Half-year change rate (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub half_year_change_rate: Option<String>,
    /// 5-minute change rate (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub five_minutes_change_rate: Option<String>,
    /// Expiry date of a warrant or option, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expiry_date: Option<String>,
    /// Strike price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strike_price: Option<String>,
    /// Upper strike price of an inline warrant (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upper_strike_price: Option<String>,
    /// Lower strike price of an inline warrant (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lower_strike_price: Option<String>,
    /// Outstanding quantity of a warrant (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outstanding_qty: Option<String>,
    /// Outstanding ratio of a warrant (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outstanding_ratio: Option<String>,
    /// Premium (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub premium: Option<String>,
    /// In/out of the money (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub itm_otm: Option<String>,
    /// Implied volatility (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub implied_volatility: Option<String>,
    /// Warrant delta (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warrant_delta: Option<String>,
    /// Call price of a bull/bear contract (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_price: Option<String>,
    /// Distance to the call price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_call_price: Option<String>,
    /// Effective leverage (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_leverage: Option<String>,
    /// Leverage ratio (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leverage_ratio: Option<String>,
    /// Conversion ratio (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversion_ratio: Option<String>,
    /// Break-even point (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance_point: Option<String>,
    /// Open interest of an option, in contracts (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_interest: Option<String>,
    /// Option delta (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta: Option<String>,
    /// Option gamma (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gamma: Option<String>,
    /// Option theta, per day (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theta: Option<String>,
    /// Option vega, price change per 1% change in implied volatility (decimal
    /// string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vega: Option<String>,
    /// Option rho, price change per 1% change in the risk-free rate (decimal
    /// string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rho: Option<String>,
}

/// One candlestick, as returned by `candlesticks`,
/// `history_candlesticks_by_offset` and `history_candlesticks_by_date`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Candlestick {
    /// Bar open time, RFC3339 in the exchange's local time; for day and longer
    /// bars the date part is the trading date.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// Open price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open: Option<String>,
    /// High price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub high: Option<String>,
    /// Low price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub low: Option<String>,
    /// Close price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close: Option<String>,
    /// Volume in shares (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    /// Turnover in the trading currency (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turnover: Option<String>,
    /// Trading session of the bar: Intraday, Pre, Post or Overnight.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(extend("enum" = nullable_enum(TRADE_SESSION_VALUES)))]
    pub trade_session: Option<String>,
    /// Price adjustment: "none" (raw prices) or "forward" (forward-adjusted
    /// for splits and dividends).
    #[schemars(extend("enum" = ADJUST_VALUES))]
    pub adjust: String,
}

/// One `capital_flow` point (today's intraday series).
#[derive(Debug, Serialize, JsonSchema)]
pub struct CapitalFlowPoint {
    /// Minute, RFC3339 in the exchange's local time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// Net capital inflow (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inflow: Option<String>,
}

/// Returned by `constituent`. An index answers with its constituents
/// (`total`, the rise/fall counts and `stocks`); an ETF answers with its asset
/// allocation (`info`).
#[derive(Debug, Serialize, JsonSchema)]
pub struct ConstituentResponse {
    /// Index only: number of constituents.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<i64>,
    /// Index only, present when `stocks` holds fewer constituents than
    /// `total`: the number it holds (the largest by market cap).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub returned: Option<i64>,
    /// Index only, present (`true`) when upstream sent fewer constituents
    /// than `total`: the index has more members than are requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_capped: Option<bool>,
    /// Index only, present (`true`) when rows were dropped so the list fits
    /// the result size limit (long names).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_capped: Option<bool>,
    /// Index only, present when the list was too long to return whole rows:
    /// the fields each `stocks` row keeps, e.g. `["symbol", "name", "chg"]`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_fields: Option<Vec<String>>,
    /// Index only: constituents up today.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rise_num: Option<i64>,
    /// Index only: constituents down today.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fall_num: Option<i64>,
    /// Index only: constituents unchanged today.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flat_num: Option<i64>,
    /// Index only: the constituents.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stocks: Option<Vec<ConstituentStock>>,
    /// ETF only: allocation groups, one per `asset_type`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub info: Option<Vec<AssetAllocationGroup>>,
}

/// One index constituent in `constituent`'s `stocks[]`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ConstituentStock {
    /// Security symbol, e.g. "700.HK".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Security name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Latest price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_done: Option<String>,
    /// Previous close (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prev_close: Option<String>,
    /// Price change today (decimal string; basis not documented).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chg: Option<String>,
    /// Net capital inflow today (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inflow: Option<String>,
    /// Upstream `balance` value (decimal string; basis not documented).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance: Option<String>,
    /// Upstream `amount` value (decimal string; basis not documented).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<String>,
    /// Total shares (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_shares: Option<String>,
    /// Circulating shares (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub circulating_shares: Option<String>,
    /// Display tags.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
}

/// One ETF asset allocation group in `constituent`'s `info[]`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct AssetAllocationGroup {
    /// Report date, `yyyy-mm-dd` (e.g. "2026-06-01").
    pub report_date: String,
    /// Group kind: 1 holdings, 2 regions, 3 asset classes, 4 industries.
    pub asset_type: i64,
    /// Elements of the group.
    pub lists: Vec<AssetAllocationItem>,
}

/// One element of an ETF asset allocation group.
#[derive(Debug, Serialize, JsonSchema)]
pub struct AssetAllocationItem {
    /// Element name (a holding, region, asset class or industry).
    pub name: String,
    /// Security code; holdings only, empty otherwise.
    pub code: String,
    /// Weight in the ETF as a fraction (decimal string, e.g. "0.0861114").
    pub position_ratio: String,
    /// Security symbol, e.g. "NVDA.US"; holdings only, empty otherwise.
    pub symbol: String,
    /// Localized names keyed by locale, e.g. "zh-CN".
    pub name_locales_map: BTreeMap<String, String>,
    /// Holding detail; holdings only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holding_detail: Option<HoldingDetail>,
}

/// Detail of an ETF holding.
#[derive(Debug, Serialize, JsonSchema)]
pub struct HoldingDetail {
    /// Industry ID.
    pub industry_id: String,
    /// Industry name.
    pub industry_name: String,
    /// Index counter ID, e.g. "BK/US/CP99000".
    pub index: String,
    /// Index name.
    pub index_name: String,
    /// Holding type code, e.g. "E" for a stock.
    pub holding_type: String,
    /// Holding type name.
    pub holding_type_name: String,
}

/// Returned by `exchange_rate`. AP and US accounts share this shape; the US
/// variant adds `spec_key` and, only when they differ from the average,
/// `bid_rate` / `offer_rate`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ExchangeRateResponse {
    /// One row per currency pair.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exchanges: Option<Vec<ExchangeRateRow>>,
    /// Paper-trading accounts only: `true`. The rates are then the simulated
    /// account's fixed conversion rates, not market exchange rates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paper_trading: Option<bool>,
    /// Paper-trading accounts only: says the rates are fixed simulated
    /// conversion rates and points to `fx_rate` for market rates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// A rate sent as a JSON number, or as a string when the US feed's value is
/// not a plain number.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
#[expect(
    dead_code,
    reason = "describes the output schema only; the tools build their JSON directly"
)]
pub enum RateValue {
    /// The rate as a number.
    Number(f64),
    /// The rate as upstream sent it.
    Text(String),
}

/// One `exchange_rate` row.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ExchangeRateRow {
    /// Account currency the rate is expressed in, e.g. "USD".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_currency: Option<String>,
    /// The other currency, e.g. "HKD".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub other_currency: Option<String>,
    /// Value of 1 `other_currency` in `base_currency` (e.g. 0.12743 = 1 HKD
    /// is 0.12743 USD).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub average_rate: Option<RateValue>,
    /// US only: bid rate, present when it differs from `average_rate`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bid_rate: Option<RateValue>,
    /// US only: offer rate, present when it differs from `average_rate`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offer_rate: Option<RateValue>,
    /// US only: the rate type kept for this pair, e.g. "reference" or "am".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spec_key: Option<String>,
}

/// Returned by `fx_rate`: ECB reference rates (via Frankfurter).
#[derive(Debug, Serialize, JsonSchema)]
pub struct FxRateResponse {
    /// Base currency (ISO 4217); each rate is the quote currency per 1 base.
    pub base: String,
    /// Latest or single-date query: publication date, yyyy-mm-dd (may be the
    /// last business day before the requested date).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// Series query: first date covered, yyyy-mm-dd.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_date: Option<String>,
    /// Series query: last date covered, yyyy-mm-dd.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_date: Option<String>,
    /// Latest or single-date query: `{CODE: rate}`. Series query:
    /// `{yyyy-mm-dd: {CODE: rate}}`, one entry per business day.
    pub rates: BTreeMap<String, FxRateEntry>,
    /// Name of the data source.
    pub source: String,
}

/// A value in `fx_rate`'s `rates`.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
#[expect(
    dead_code,
    reason = "describes the output schema only; the tools build their JSON directly"
)]
pub enum FxRateEntry {
    /// Quote currency per 1 base (single-date query).
    Rate(f64),
    /// Rates of one business day keyed by currency code (series query).
    Day(BTreeMap<String, f64>),
}

/// One `intraday` minute.
#[derive(Debug, Serialize, JsonSchema)]
pub struct IntradayPoint {
    /// Minute, RFC3339 in the exchange's local time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// Price at this minute (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<String>,
    /// Volume-weighted average price so far (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avg_price: Option<String>,
    /// Volume in this minute, in shares (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    /// Turnover in this minute, in the trading currency (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turnover: Option<String>,
}

/// One contract in `option_chain_info_by_date` (calls and puts are separate
/// rows).
#[derive(Debug, Serialize, JsonSchema)]
pub struct OptionChainContract {
    /// Option contract symbol, e.g. "AAPL261216C350000.US"; pass it to
    /// `option_quote`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Expiry date, yyyy-mm-dd.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expiry_date: Option<String>,
    /// Strike price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strike_price: Option<String>,
    /// Call or Put.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
    /// Expiry cycle: Monthly, Weekly or Quarterly.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub option_type: Option<String>,
    /// Normal, or Old for a legacy contract left by a corporate action.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub standard_attr: Option<String>,
    /// Calendar days until expiry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub days_to_expiry: Option<i64>,
}

/// One `option_quote` row.
#[derive(Debug, Serialize, JsonSchema)]
pub struct OptionQuoteRow {
    /// Option contract symbol.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Latest price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_done: Option<String>,
    /// Previous close (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prev_close: Option<String>,
    /// Open price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open: Option<String>,
    /// High price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub high: Option<String>,
    /// Low price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub low: Option<String>,
    /// Volume in contracts (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    /// Turnover (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turnover: Option<String>,
    /// Time of the latest price, RFC3339 in the exchange's local time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// Trading status name, e.g. "Normal".
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(extend("enum" = nullable_enum(TRADE_STATUS_VALUES)))]
    pub trade_status: Option<String>,
    /// Implied volatility (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub implied_volatility: Option<String>,
    /// Historical volatility (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub historical_volatility: Option<String>,
    /// Open interest in contracts (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_interest: Option<String>,
    /// Expiry date, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expiry_date: Option<String>,
    /// Strike price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strike_price: Option<String>,
    /// Contract multiplier (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract_multiplier: Option<String>,
    /// Contract type, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract_type: Option<String>,
    /// Contract size (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract_size: Option<String>,
    /// Call or put code, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
    /// Underlying symbol, e.g. "AAPL.US".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub underlying_symbol: Option<String>,
    /// Delta (decimal string); `null` when the Greeks lookup has no value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta: Option<String>,
    /// Gamma (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gamma: Option<String>,
    /// Theta, per day (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theta: Option<String>,
    /// Vega, price change per 1% change in implied volatility (decimal
    /// string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vega: Option<String>,
    /// Rho, price change per 1% change in the risk-free rate (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rho: Option<String>,
}

/// Returned by `option_volume`: today's option volume of a US underlying.
#[derive(Debug, Serialize, JsonSchema)]
pub struct OptionVolumeResponse {
    /// Call contracts traded today (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub c: Option<String>,
    /// Put contracts traded today (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p: Option<String>,
}

/// Returned by `option_volume_daily`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct OptionVolumeDailyResponse {
    /// One row per trading day.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stats: Option<Vec<OptionVolumeDay>>,
}

/// One `option_volume_daily` row.
#[derive(Debug, Serialize, JsonSchema)]
pub struct OptionVolumeDay {
    /// Underlying symbol.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Trading day, RFC3339 in New York time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// Total contracts traded (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_volume: Option<String>,
    /// Call contracts traded (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_call_volume: Option<String>,
    /// Put contracts traded (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_put_volume: Option<String>,
    /// Put/call volume ratio (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub put_call_volume_ratio: Option<String>,
    /// Total open interest in contracts (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_open_interest: Option<String>,
    /// Call open interest in contracts (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_call_open_interest: Option<String>,
    /// Put open interest in contracts (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_put_open_interest: Option<String>,
    /// Put/call open-interest ratio (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub put_call_open_interest_ratio: Option<String>,
    /// Upstream counter ID of the underlying, e.g. "ST/US/AAPL".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub underlying_counter_id: Option<String>,
}

/// One `participants` row: an HK market participant and its broker IDs.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Participant {
    /// Broker IDs of this participant, as used in `brokers`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broker_ids: Option<Vec<i64>>,
    /// English name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name_en: Option<String>,
    /// Simplified Chinese name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name_cn: Option<String>,
}

/// One `quote` row.
#[derive(Debug, Serialize, JsonSchema)]
pub struct QuoteRow {
    /// Security symbol, e.g. "700.HK". Every row carries it.
    pub symbol: String,
    /// Latest price of the regular session (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_done: Option<String>,
    /// Previous close (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prev_close: Option<String>,
    /// Open price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open: Option<String>,
    /// High price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub high: Option<String>,
    /// Low price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub low: Option<String>,
    /// Volume in shares (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    /// Turnover in the trading currency (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turnover: Option<String>,
    /// Time of the latest price, RFC3339 in the exchange's local time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// Trading status name, e.g. "Normal".
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(extend("enum" = nullable_enum(TRADE_STATUS_VALUES)))]
    pub trade_status: Option<String>,
    /// US pre-market session; absent when it has not traded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre_market: Option<ExtendedSessionQuote>,
    /// US post-market session; absent when it has not traded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_market: Option<ExtendedSessionQuote>,
    /// US overnight session; absent when it has not traded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overnight: Option<ExtendedSessionQuote>,
}

/// An extended-hours session in a `quote` row.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ExtendedSessionQuote {
    /// Latest price in the session (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_done: Option<String>,
    /// Reference close the session's change is measured from (decimal
    /// string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prev_close: Option<String>,
    /// High price in the session (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub high: Option<String>,
    /// Low price in the session (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub low: Option<String>,
    /// Volume in the session, in shares (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    /// Turnover in the session (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turnover: Option<String>,
    /// Time of the latest session price, RFC3339 in New York time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
}

/// Returned by `short_positions`: open short interest history.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ShortPositionsResponse {
    /// Records, newest first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Vec<ShortPositionItem>>,
    /// Queried symbol.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Upstream data-source code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sources: Option<i64>,
}

/// One `short_positions` record. US data is FINRA bi-weekly, HK data HKEX
/// daily.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ShortPositionItem {
    /// Record date, RFC3339 in the exchange's local time (the date part is the
    /// record date).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// Open short position in shares (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_shares: Option<String>,
    /// Short position as a ratio (decimal string; 0.009 = 0.9%).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate: Option<String>,
    /// Close price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close: Option<String>,
    /// US only: average daily volume in shares (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avg_daily_vol: Option<String>,
    /// US only: days to cover (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub days_to_cover: Option<String>,
    /// HK only: outstanding short position value in HKD (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance: Option<String>,
}

/// One `static_info` row. A US account's crypto symbols (e.g. "BTCUSD.BKKT")
/// come back as a crypto overview instead, which shares `symbol` and
/// `currency` and adds the crypto-only fields below.
#[derive(Debug, Serialize, JsonSchema)]
pub struct StaticInfoRow {
    /// Security symbol.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Simplified Chinese name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name_cn: Option<String>,
    /// English name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name_en: Option<String>,
    /// Traditional Chinese name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name_hk: Option<String>,
    /// Listing exchange code, e.g. "NASD".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exchange: Option<String>,
    /// Trading currency, e.g. "HKD".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Board lot size in shares.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lot_size: Option<i64>,
    /// Total shares (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_shares: Option<String>,
    /// Circulating shares (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub circulating_shares: Option<String>,
    /// HK shares (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hk_shares: Option<String>,
    /// Earnings per share (decimal string, at most 6 decimals).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eps: Option<String>,
    /// Earnings per share, TTM (decimal string, at most 6 decimals).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eps_ttm: Option<String>,
    /// Book value per share (decimal string, at most 6 decimals).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bps: Option<String>,
    /// Despite the name, the dividend per share in `currency` (decimal
    /// string, at most 6 decimals), not a yield: e.g. 5.315994 for 700.HK.
    /// For the yield use `calc_indexes` `DividendRatioTtm`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dividend_yield: Option<String>,
    /// Derivatives listed on the security, e.g. "OPTION" or "WARRANT"
    /// (several joined with " | ").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stock_derivatives: Option<String>,
    /// Board code, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub board: Option<String>,
    /// Crypto only: full name, e.g. "Bitcoin".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Crypto only: ticker, e.g. "BTC".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ticker: Option<String>,
    /// Crypto only: base asset code, e.g. "BTC".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_asset: Option<String>,
    /// Crypto only: all-time high price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub all_time_high: Option<String>,
    /// Crypto only: all-time low price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub all_time_low: Option<String>,
    /// Crypto only: circulating supply (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shares: Option<String>,
    /// Crypto only: description keyed by language (e.g. "en", "zh_cn").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<serde_json::Value>,
}

/// Returned by `trade_stats`: today's price-volume profile.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TradeStatsResponse {
    /// Volume traded at each price.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trades: Option<Vec<TradeStatsLevel>>,
    /// Totals over the profile.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub statistics: Option<TradeStatistics>,
}

/// One price level in `trade_stats`' `trades[]`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TradeStatsLevel {
    /// Price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<String>,
    /// Volume of buyer-initiated trades at this price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buy_amount: Option<String>,
    /// Volume of seller-initiated trades at this price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sell_amount: Option<String>,
    /// Volume of neutral trades at this price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub neutral_amount: Option<String>,
}

/// `trade_stats` totals.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TradeStatistics {
    /// Average traded price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avgprice: Option<String>,
    /// Number of trades (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trades_count: Option<String>,
    /// Total volume (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_amount: Option<String>,
    /// Buyer-initiated volume (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buy: Option<String>,
    /// Seller-initiated volume (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sell: Option<String>,
    /// Neutral volume (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub neutral: Option<String>,
    /// Previous close (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preclose: Option<String>,
    /// Snapshot time, RFC3339 in the exchange's local time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// Trading days covered, RFC3339 in the exchange's local time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trade_date: Option<Vec<String>>,
}

/// One `trades` tick.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TradeTick {
    /// Trade price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<String>,
    /// Trade volume in shares (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    /// Trade volume as upstream formats it for display.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume_str: Option<String>,
    /// Trade time, RFC3339 in the exchange's local time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// Exchange trade-type code, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trade_type: Option<String>,
    /// Neutral, Down or Up.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(extend("enum" = nullable_enum(TRADE_DIRECTION_VALUES)))]
    pub direction: Option<String>,
    /// Intraday, Pre, Post or Overnight.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(extend("enum" = nullable_enum(TRADE_SESSION_VALUES)))]
    pub trade_session: Option<String>,
}

/// One market in `trading_session`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct MarketTradingSessions {
    /// Market code, e.g. "HK".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market: Option<String>,
    /// The market's sessions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trade_sessions: Option<Vec<TradingSessionWindow>>,
}

/// One session window in `trading_session`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TradingSessionWindow {
    /// Start, "HH:MM:00.0" in the market's local time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub begin_time: Option<String>,
    /// End, "HH:MM:00.0" in the market's local time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_time: Option<String>,
    /// Intraday, Pre, Post or Overnight.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(extend("enum" = nullable_enum(TRADE_SESSION_VALUES)))]
    pub trade_session: Option<String>,
}

/// One `warrant_issuers` row.
#[derive(Debug, Serialize, JsonSchema)]
pub struct WarrantIssuer {
    /// Issuer ID; pass it in `warrant_list`'s `issuer` filter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issuer_id: Option<i64>,
    /// English name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name_en: Option<String>,
    /// Simplified Chinese name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name_cn: Option<String>,
}

/// One `warrant_list` row. Decimal strings carry at most 6 decimals; an
/// empty upstream value is `null`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct WarrantListRow {
    /// Warrant symbol, e.g. "18589.HK".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Warrant name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Call, Put, Bull, Bear or Inline.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(extend("enum" = nullable_enum(WARRANT_TYPE_VALUES)))]
    pub warrant_type: Option<String>,
    /// Listing status name, e.g. "Normal".
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(extend("enum" = nullable_enum(WARRANT_STATUS_VALUES)))]
    pub status: Option<String>,
    /// Latest price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_done: Option<String>,
    /// Change rate versus the previous close (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_rate: Option<String>,
    /// Change versus the previous close (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_value: Option<String>,
    /// Volume (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    /// Turnover in HKD (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turnover: Option<String>,
    /// Expiry date, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expiry_date: Option<String>,
    /// Strike price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strike_price: Option<String>,
    /// Upper strike price of an inline warrant (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upper_strike_price: Option<String>,
    /// Lower strike price of an inline warrant (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lower_strike_price: Option<String>,
    /// Outstanding quantity (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outstanding_qty: Option<String>,
    /// Outstanding ratio (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outstanding_ratio: Option<String>,
    /// Premium (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub premium: Option<String>,
    /// In/out of the money (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub itm_otm: Option<String>,
    /// Implied volatility (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub implied_volatility: Option<String>,
    /// Delta (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta: Option<String>,
    /// Call price of a bull/bear contract (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_price: Option<String>,
    /// Distance to the call price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_call_price: Option<String>,
    /// Effective leverage (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_leverage: Option<String>,
    /// Leverage ratio (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leverage_ratio: Option<String>,
    /// Conversion ratio (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversion_ratio: Option<String>,
    /// Break-even point (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance_point: Option<String>,
}

/// One `warrant_quote` row. Decimal strings carry at most 6 decimals.
#[derive(Debug, Serialize, JsonSchema)]
pub struct WarrantQuoteRow {
    /// Warrant symbol.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Latest price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_done: Option<String>,
    /// Previous close (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prev_close: Option<String>,
    /// Open price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open: Option<String>,
    /// High price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub high: Option<String>,
    /// Low price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub low: Option<String>,
    /// Volume (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    /// Turnover in HKD (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turnover: Option<String>,
    /// Time of the latest price, RFC3339 in the exchange's local time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// Trading status name, e.g. "Normal".
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(extend("enum" = nullable_enum(TRADE_STATUS_VALUES)))]
    pub trade_status: Option<String>,
    /// Implied volatility (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub implied_volatility: Option<String>,
    /// Expiry date, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expiry_date: Option<String>,
    /// Last trading date, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_trade_date: Option<String>,
    /// Outstanding ratio (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outstanding_ratio: Option<String>,
    /// Outstanding quantity (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outstanding_qty: Option<String>,
    /// Conversion ratio (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversion_ratio: Option<String>,
    /// Warrant category, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Strike price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strike_price: Option<String>,
    /// Upper strike price of an inline warrant (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upper_strike_price: Option<String>,
    /// Lower strike price of an inline warrant (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lower_strike_price: Option<String>,
    /// Call price of a bull/bear contract (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_price: Option<String>,
    /// Underlying symbol, e.g. "700.HK".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub underlying_symbol: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::support::output_contract::validate;

    fn check<T>(value: serde_json::Value)
    where
        T: JsonSchema,
    {
        let schema = serde_json::to_value(rmcp::schemars::schema_for!(T))
            .expect("a schema serializes to JSON");
        let result = validate(&value, &schema, &schema, "");
        assert!(result.is_ok(), "{value} must match the schema: {result:?}");
    }

    /// The names `serde` gives every variant `P::try_from` decodes from a
    /// wire code in `codes`, converted to the SDK type `S`.
    fn names<P, S>(codes: std::ops::RangeInclusive<i32>) -> Vec<String>
    where
        P: TryFrom<i32>,
        S: From<P> + Serialize,
    {
        let mut names: Vec<String> = Vec::new();
        for code in codes {
            if let Ok(decoded) = P::try_from(code) {
                let name = serde_json::to_value(S::from(decoded))
                    .expect("an SDK enum serializes")
                    .as_str()
                    .expect("an SDK enum serializes to its name")
                    .to_string();
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        names.sort();
        names
    }

    fn sorted(values: &[&str]) -> Vec<String> {
        let mut values: Vec<String> = values.iter().map(|v| v.to_string()).collect();
        values.sort();
        values
    }

    /// The published enums are exactly what the tools' code-to-name mapping
    /// (`map_enum_path`) can produce with this SDK; an SDK upgrade that adds
    /// a variant fails here instead of pushing responses to `unvalidated`.
    #[test]
    fn returned_enums_match_the_sdk() {
        use longbridge::quote::{
            TradeDirection, TradeSession, TradeStatus, WarrantStatus, WarrantType,
        };
        let codes = -10..=1_000;
        assert_eq!(
            names::<TradeStatus, TradeStatus>(codes.clone()),
            sorted(TRADE_STATUS_VALUES),
            "trade_status"
        );
        assert_eq!(
            names::<longbridge_proto::quote::TradeSession, TradeSession>(codes.clone()),
            sorted(TRADE_SESSION_VALUES),
            "trade_session"
        );
        assert_eq!(
            names::<TradeDirection, TradeDirection>(codes.clone()),
            sorted(TRADE_DIRECTION_VALUES),
            "direction"
        );
        assert_eq!(
            names::<WarrantType, WarrantType>(codes.clone()),
            sorted(WARRANT_TYPE_VALUES),
            "warrant_type"
        );
        assert_eq!(
            names::<WarrantStatus, WarrantStatus>(codes),
            sorted(WARRANT_STATUS_VALUES),
            "warrant status"
        );
    }

    #[test]
    fn state_fields_publish_their_values() {
        let quote = serde_json::to_value(rmcp::schemars::schema_for!(Vec<QuoteRow>))
            .expect("a schema serializes to JSON");
        let row = &quote["$defs"]["QuoteRow"];
        assert_eq!(
            row["required"],
            serde_json::json!(["symbol"]),
            "every quote row names its symbol"
        );
        assert_eq!(
            row["properties"]["trade_status"]["enum"],
            serde_json::json!(nullable_enum(TRADE_STATUS_VALUES)),
            "trade_status lists its values"
        );
        check::<Vec<QuoteRow>>(
            serde_json::json!([{ "symbol": "700.HK", "trade_status": "Halted" }]),
        );
        let wrong = serde_json::json!([{ "symbol": "700.HK", "trade_status": "Paused" }]);
        assert!(
            validate(&wrong, &quote, &quote, "").is_err(),
            "a status outside the SDK's names is a schema violation"
        );
        check::<Vec<Candlestick>>(serde_json::json!([
            { "close": "1", "trade_session": "Overnight", "adjust": "forward" }
        ]));
        let candles = serde_json::to_value(rmcp::schemars::schema_for!(Vec<Candlestick>))
            .expect("a schema serializes to JSON");
        let wrong = serde_json::json!([{ "close": "1", "adjust": "backward" }]);
        assert!(
            validate(&wrong, &candles, &candles, "").is_err(),
            "adjust is none or forward"
        );
    }

    #[test]
    fn fx_rate_accepts_single_date_and_series_rates() {
        check::<FxRateResponse>(serde_json::json!({
            "base": "USD", "date": "2026-12-09", "rates": {"HKD": 7.78}, "source": "ECB"
        }));
        check::<FxRateResponse>(serde_json::json!({
            "base": "USD", "start_date": "2026-12-01", "end_date": "2026-12-02",
            "rates": {"2026-12-01": {"HKD": 7.78}}, "source": "ECB"
        }));
    }

    #[test]
    fn exchange_rate_accepts_the_us_golden() {
        let golden: serde_json::Value = serde_json::from_str(include_str!(
            "../support/fixtures/us_align/exchange_rate.expected.json"
        ))
        .expect("the golden is JSON");
        check::<ExchangeRateResponse>(golden);
    }

    #[test]
    fn calc_index_rows_accept_null_for_missing_indexes() {
        check::<Vec<CalcIndexRow>>(serde_json::json!([
            {"symbol": "HSI.HK", "last_done": "25000", "pe_ttm_ratio": null}
        ]));
    }
}
