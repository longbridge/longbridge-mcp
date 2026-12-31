//! Typed output schemas for tools whose post-transform JSON shape is known
//! statically. Mirrors the shape produced by [`tool_json`] after the standard
//! snake_case + RFC3339 transforms run against the upstream SDK
//! response.
//!
//! Each struct here is referenced from `#[tool(output_schema = ...)]` on the
//! corresponding tool method in [`super`]. We only declare a struct when:
//! - the upstream response shape is small and stable
//! - the tool's response is a JSON object (MCP spec requires root `type:
//!   "object"` for outputSchema)

pub mod account;
pub mod discovery;
pub mod fact;
pub mod fund;
pub mod fundamental;
pub mod grid;
pub mod macrodata;
pub mod market;
pub mod market_data;
pub mod quote;
pub mod signal;
pub mod social;
pub mod us_market;

use std::collections::BTreeMap;

use rmcp::schemars::JsonSchema;
use rmcp::serde::Serialize;

/// Returned by `submit_order` / `submit_multileg_order`, which are dry runs
/// unless `execute` carries the confirmation code (or the user confirmed it
/// in the client).
///
/// One struct covers both outcomes because the MCP spec requires every response
/// from a tool declaring an `outputSchema` to validate against it, and the dry
/// run has no order ID to report.
#[derive(Debug, Serialize, JsonSchema)]
pub struct SubmitOrderResult {
    /// True when nothing was sent to the exchange. The caller must show
    /// `preview` to the user and only re-call with `execute` set to its `confirmation_code` once the user
    /// has explicitly confirmed that order.
    pub dry_run: bool,
    /// The newly-created order ID. Pass this to `cancel_order` /
    /// `replace_order` / `order_detail`. Absent on a dry run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    /// The order that would have been placed. Present only on a dry run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<serde_json::Value>,
    /// What the caller must do next. Present only on a dry run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
}

/// Returned by `cancel_order` / `replace_order` once executed. Their dry run
/// returns `{dry_run: true, confirmation_code, preview}` instead.
#[derive(Debug, Serialize, JsonSchema)]
pub struct OrderActionResult {
    /// `false`: the request was sent and accepted.
    pub dry_run: bool,
    /// The order acted on, as passed in.
    pub order_id: String,
    /// What was done: `cancelled` (cancel_order) or `replaced`
    /// (replace_order). Accepted is not final: check `order_detail` for the
    /// order's resulting state.
    pub status: String,
    /// `true` when an attached take-profit / stop-loss leg was cancelled
    /// rather than a parent order. Present only on `cancel_order`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_attached: Option<bool>,
}

/// Returned by `now`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct NowResponse {
    /// Current time, RFC 3339 in UTC, e.g. "2025-01-15T08:30:00Z".
    pub now: String,
}

/// Returned by `statement_export`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct StatementUrlResponse {
    /// Pre-signed HTTPS URL for downloading the statement JSON. Short-lived
    /// — fetch it promptly.
    pub url: String,
}

/// Returned by `estimate_max_purchase_quantity`.
///
/// Both quantities are `Decimal` upstream and become strings after the
/// `to_tool_json` serializer pipeline (snake_case + decimal stringification).
#[derive(Debug, Serialize, JsonSchema)]
pub struct EstimateMaxQtyResponse {
    /// Maximum buy/sell quantity using cash buying power.
    pub cash_max_qty: String,
    /// Maximum buy/sell quantity using margin buying power.
    pub margin_max_qty: String,
}

/// Returned by `estimate_multileg_available_quantity`.
///
/// Every value is a `Decimal` upstream and becomes a string after the
/// `to_tool_json` serializer pipeline.
#[derive(Debug, Serialize, JsonSchema)]
pub struct EstimateMultiLegQtyResponse {
    /// Most combinations the account can open.
    pub max_open_qty: String,
    /// Funds per combination: net debit at market for debit combinations,
    /// margin requirement for credit or short combinations.
    pub unit_margin: String,
    /// Initial-margin change for `submitted_quantity` combinations (0 for
    /// debit combinations, which consume cash instead).
    pub initial_margin_change: String,
    /// Maintenance-margin change for `submitted_quantity` combinations.
    pub maintenance_margin_change: String,
}

/// Returned by `margin_ratio`.
///
/// Decimals are stringified by `to_tool_json`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct MarginRatioResponse {
    /// Initial-margin ratio (`im_factor`).
    pub im_factor: String,
    /// Maintenance-margin ratio (`mm_factor`).
    pub mm_factor: String,
    /// Forced close-out margin ratio (`fm_factor`).
    pub fm_factor: String,
}

/// Returned by `risk_assessment`: the member's risk assessment (suitability)
/// profile, passed through verbatim from the SDK.
#[derive(Debug, Serialize, JsonSchema)]
pub struct RiskAssessmentResponse {
    /// Risk level of the latest risk questionnaire, e.g. "A5".
    pub risk: String,
    /// Professional investor (PI) status code.
    pub pi: i32,
    /// Approval states keyed by item, e.g. `car`/`cka`/`risk_audit` -> "pass",
    /// `is_corporate_client` -> "false".
    pub approvals: BTreeMap<String, String>,
    /// Re-authentication flag as returned by the server; empty when not set.
    pub re_authentication: String,
    /// Professional investor status end time, as returned by the server (not
    /// converted); `0` when not set.
    pub pi_end_at: i64,
    /// Deadlines keyed by item, as returned by the server.
    pub deadlines: BTreeMap<String, i64>,
    /// Date of the latest risk assessment (`yyyy-mm-dd`), e.g. "2026-10-14".
    pub risk_assessment_at: String,
    /// Score of the latest risk questionnaire.
    pub score: i32,
    /// Strategy risk levels of the member. The server does not document what
    /// these levels permit, so do not read them as a trading entitlement.
    pub strategy_risk_levels: Vec<String>,
}

/// Returned by `stock_positions`: a `list` array (one entry per linked
/// broker channel), each carrying its own positions. US accounts get the same
/// shape (a single channel) plus the rest of the US asset overview under `us`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct StockPositionsResponse {
    /// Position channels, one entry per broker channel.
    pub list: Vec<StockPositionChannel>,
    /// US accounts only: cash, option and crypto holdings and buying power
    /// from the US asset overview.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub us: Option<us_market::UsAssetOverview>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct StockPositionChannel {
    /// Broker channel identifier. Always emitted as `null` for privacy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_channel: Option<String>,
    /// Stock positions held in this channel.
    pub stock_info: Vec<StockPosition>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct StockPosition {
    /// Security symbol, e.g. "700.HK".
    pub symbol: String,
    /// Display name of the security.
    pub symbol_name: String,
    /// Total holding quantity.
    pub quantity: String,
    /// Quantity available to sell (excludes locked / pending). Absent for US
    /// accounts, whose overview has no such figure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_quantity: Option<String>,
    /// Settlement currency, e.g. "USD" / "HKD".
    pub currency: String,
    /// Cost price per share, following the account's cost setting (average or
    /// diluted cost). Diluted cost is (amount bought - amount sold) / shares
    /// held, so realized gains lower it and after profitable partial sells it
    /// can be zero or negative (e.g. "-231.33"): not a data error. There is no separate
    /// average-cost field; for realized/unrealized P&L use
    /// `profit_analysis_detail`.
    pub cost_price: String,
    /// Market code, e.g. "US" / "HK".
    pub market: String,
    /// Holding quantity at market open (pre-market baseline).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub init_quantity: Option<String>,
    /// US accounts only: latest price.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_done: Option<String>,
    /// US accounts only: market price used for valuation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_price: Option<String>,
    /// US accounts only: previous close.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prev_close: Option<String>,
    /// US accounts only: today's profit/loss.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub today_pl: Option<String>,
    /// US accounts only: `LONG` / `SHORT`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_side: Option<String>,
}

/// Returned by `fund_positions`. Same channel-list shape as
/// `StockPositionsResponse`, but with fund-specific position fields.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundPositionsResponse {
    pub list: Vec<FundPositionChannel>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct FundPositionChannel {
    /// Broker channel identifier. Always emitted as `null` for privacy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_channel: Option<String>,
    /// Fund positions held in this channel.
    pub fund_info: Vec<FundPosition>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct FundPosition {
    /// Fund counter id (e.g. `UT/FD/HK0000384492`); the last `/`-segment is the ISIN.
    pub counter_id: String,
    /// Display name of the fund.
    pub symbol_name: String,
    /// Settlement currency.
    pub currency: String,
    /// Number of fund units held.
    pub holding_units: String,
    /// Net asset value at last settlement.
    pub current_net_asset_value: String,
    /// Settlement timestamp (RFC3339).
    pub net_asset_value_day: String,
    /// Cost net asset value.
    pub cost_net_asset_value: String,
}

/// Returned by `trading_days`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TradingDaysResponse {
    /// Full trading days in the requested range (yyyy-mm-dd).
    pub trade_days: Vec<String>,
    /// Half-day trading sessions in the requested range (yyyy-mm-dd).
    pub half_trade_days: Vec<String>,
}

/// Returned by `market_temperature`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct MarketTemperatureResponse {
    /// Temperature value (0-100).
    pub temperature: i32,
    /// Human-readable temperature description (locale-aware).
    pub description: String,
    /// Market valuation indicator (0-100).
    pub valuation: i32,
    /// Market sentiment indicator (0-100).
    pub sentiment: i32,
    /// Snapshot timestamp (RFC3339).
    pub timestamp: String,
}

/// Returned by `history_market_temperature`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct HistoryMarketTemperatureResponse {
    /// Granularity, e.g. "day".
    #[serde(rename = "type")]
    pub granularity: String,
    /// Per-period samples in chronological order.
    #[serde(rename = "list")]
    pub records: Vec<MarketTemperatureRecord>,
}

/// One `history_market_temperature` sample. Unlike `market_temperature` it
/// carries no `description`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct MarketTemperatureRecord {
    /// Temperature value (0-100).
    pub temperature: i32,
    /// Market valuation indicator (0-100).
    pub valuation: i32,
    /// Market sentiment indicator (0-100).
    pub sentiment: i32,
    /// Sample timestamp (RFC3339).
    pub timestamp: String,
}

/// Returned by `capital_distribution`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CapitalDistributionResponse {
    /// Snapshot timestamp (RFC3339).
    pub timestamp: String,
    /// Inflow capital broken down by order size.
    pub capital_in: CapitalDistribution,
    /// Outflow capital broken down by order size.
    pub capital_out: CapitalDistribution,
    /// False when upstream has no capital-flow data for this symbol (e.g.
    /// indices) — it still responds with a zero-filled record and a Unix
    /// epoch timestamp rather than an error, so this flag is the only way
    /// to distinguish "no data" from a real all-zero trading day.
    pub data_available: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct CapitalDistribution {
    /// Capital from large orders.
    pub large: String,
    /// Capital from medium orders.
    pub medium: String,
    /// Capital from small orders.
    pub small: String,
}

/// Returned by `depth`. Snapshot of the bid/ask order book.
#[derive(Debug, Serialize, JsonSchema)]
pub struct DepthResponse {
    /// Bid levels, best price first.
    pub bids: Vec<DepthLevel>,
    /// Ask levels, best price first.
    pub asks: Vec<DepthLevel>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct DepthLevel {
    /// Position number (1-based, depth ordering).
    pub position: i32,
    /// Price at this level. May be null when the level is empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<String>,
    /// Total quantity at this price level (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    /// Number of orders sitting at this price level (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_num: Option<String>,
}

/// Returned by `brokers`. Bid/ask broker queues for a security.
#[derive(Debug, Serialize, JsonSchema)]
pub struct BrokersResponse {
    /// Bid brokers, best price first.
    pub bid_brokers: Vec<BrokerLevel>,
    /// Ask brokers, best price first.
    pub ask_brokers: Vec<BrokerLevel>,
}

/// One price level in `brokers`' `bid_brokers[]` / `ask_brokers[]`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct BrokerLevel {
    /// Position number (1-based, depth ordering).
    pub position: i32,
    /// Broker IDs queueing at this level. Map them to names via `participants`.
    pub broker_ids: Vec<i32>,
}

/// One take-profit or stop-loss leg attached to an order, as returned inside
/// `OrderDetailResponse.attached_orders`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct AttachedOrderDetailResponse {
    /// The leg's own order ID. Pass it to `order_detail` / `cancel_order` with
    /// `is_attached=true` to act on the leg alone.
    pub order_id: String,
    /// Leg type: `PROFIT_TAKER`, `STOP_LOSS` or `BRACKET`.
    pub attached_type_display: String,
    /// Security symbol, e.g. "700.HK". The SDK's leg carries `counter_id`
    /// instead, so this is usually absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Counter ID of the security, e.g. "ST/HK/700".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counter_id: Option<String>,
    /// Depth level of a depth-pegged limit leg (null when unset).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_depth_level: Option<i64>,
    /// Order status.
    pub status: String,
    /// Trigger price (null when unset).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_price: Option<String>,
    /// Limit price submitted once triggered (null for market-style legs).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submit_price: Option<String>,
    /// Submitted quantity.
    pub quantity: String,
    /// Quantity already executed.
    pub executed_qty: String,
    /// Volume-weighted average executed price (null when unfilled).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executed_price: Option<String>,
    /// Total executed amount.
    pub executed_amount: String,
    /// Order type the leg is submitted as once triggered, e.g. `LO`, `MO`.
    pub activate_order_type: String,
    /// Time-in-force: `Day` / `GTC` / `GTD`.
    pub time_in_force: String,
    /// GTD expiry date (yyyy-mm-dd, null when not GTD).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gtd: Option<String>,
    /// Trigger status, e.g. `Deactive` / `Active` / `Released`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_status: Option<String>,
    /// Leg submission time (RFC3339).
    pub submitted_at: String,
    /// Last update time (RFC3339).
    pub updated_at: String,
    /// Whether the leg has been withdrawn.
    pub withdrawn: bool,
    /// Whether the leg has been reviewed.
    pub reviewed: bool,
    /// Outside-RTH setting of the triggered leg.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activate_rth: Option<String>,
    /// Outside-RTH enforcement on the leg itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub force_only_rth: Option<String>,
    /// Order tag (e.g. `Normal`, `LongTerm`).
    pub tag: String,
}

/// Returned by `order_detail`. Single order with full lifecycle metadata.
#[derive(Debug, Serialize, JsonSchema)]
pub struct OrderDetailResponse {
    /// Order ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    /// Status enum (e.g. `Filled`, `WaitToNew`, `Canceled`).
    /// `DelayedNotReported` / `VarietiesNotReported`: a time-condition order held until `delayed_until`, not sent to the exchange yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Security symbol, e.g. "700.HK".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Display name of the security.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stock_name: Option<String>,
    /// Submitted quantity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity: Option<String>,
    /// Quantity already executed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executed_quantity: Option<String>,
    /// Submitted limit price (null for market orders).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<String>,
    /// Volume-weighted average executed price (null when unfilled).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executed_price: Option<String>,
    /// Order submission time (RFC3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submitted_at: Option<String>,
    /// Buy or Sell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub side: Option<String>,
    /// Order type enum, e.g. `LO`, `MO`, `LIT`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_type: Option<String>,
    /// Latest price snapshot at order time (null if missing).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_done: Option<String>,
    /// Trigger price for LIT/MIT/trailing orders.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_price: Option<String>,
    /// Reject message or remark.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg: Option<String>,
    /// Order tag (e.g. `Normal`, `LongTerm`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// Time-in-force: `Day` / `GTC` / `GTD`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_in_force: Option<String>,
    /// GTD expiry date (yyyy-mm-dd).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expire_date: Option<String>,
    /// Last update time (RFC3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// Conditional-order trigger time (RFC3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_at: Option<String>,
    /// Trailing-stop trail amount (TSLPAMT).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trailing_amount: Option<String>,
    /// Trailing-stop trail percent (TSLPPCT, decimal).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trailing_percent: Option<String>,
    /// Trailing-stop limit offset (TSLPAMT/TSLPPCT).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_offset: Option<String>,
    /// Trigger status, e.g. `Deactive` / `Active` / `Released`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_status: Option<String>,
    /// Settlement currency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Outside-RTH setting: `RTH_ONLY` / `ANY_TIME` / `OVERNIGHT`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outside_rth: Option<String>,
    /// Attached take-profit / stop-loss legs of this order. Absent when it has
    /// none (so not required, for AP and US alike); US accounts list theirs,
    /// in the US shape, under `us_attached_orders`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attached_orders: Vec<AttachedOrderDetailResponse>,
    /// US accounts only: the raw time-in-force code (its meaning differs
    /// from `time_in_force`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub us_time_in_force: Option<i64>,
    /// US accounts only: the raw order tag code (1 stock, 2 crypto; not
    /// `tag`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub us_tag: Option<i64>,
    /// US accounts only: completion time (RFC3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub done_at: Option<String>,
    /// US accounts only: security type, e.g. `CS` (stock) or `VA` (crypto).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub security_type: Option<String>,
    /// Order remark.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remark: Option<String>,
    /// Depth level of a depth-pegged limit order (null when unset).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_depth_level: Option<i64>,
    /// Number of times a conditional order may trigger (null when unset).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_count: Option<i64>,
    /// Monitoring price of a trailing order (decimal string; null when unset).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monitor_price: Option<String>,
    /// AP only: time a delayed order is held until (RFC3339, UTC; null when
    /// unset). A US account's order does not carry it, even when it is a
    /// time-condition order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delayed_until: Option<String>,
    /// AP only: commission-free status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free_status: Option<String>,
    /// AP only: commission waived (decimal string; null when none).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free_amount: Option<String>,
    /// AP only: currency of `free_amount`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free_currency: Option<String>,
    /// AP only: deduction status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deductions_status: Option<String>,
    /// AP only: amount deducted (decimal string; null when none).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deductions_amount: Option<String>,
    /// AP only: currency of `deductions_amount`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deductions_currency: Option<String>,
    /// AP only: platform-fee deduction status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform_deducted_status: Option<String>,
    /// AP only: platform fee deducted (decimal string; null when none).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform_deducted_amount: Option<String>,
    /// AP only: currency of `platform_deducted_amount`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform_deducted_currency: Option<String>,
    /// AP only: fee breakdown (null for an attached leg).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub charge_detail: Option<account::OrderChargeDetail>,
    /// AP only: multi-leg (option strategy) information (null when none).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multi_leg: Option<account::MultiLegInfo>,
    /// Status history of the order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history: Option<Vec<account::OrderHistoryEntry>>,
    /// US accounts only: counter ID, when the order has no `symbol`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counter_id: Option<String>,
    /// US accounts only: underlying symbol of an option order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub underlying_symbol: Option<String>,
    /// US accounts only: raw trigger-status code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub us_trigger_status: Option<i64>,
    /// US accounts only: GTD expiry date.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gtd: Option<String>,
    /// US accounts only: operate direction as returned by the US endpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operate_direction: Option<String>,
    /// US accounts only: executed amount (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executed_amount: Option<String>,
    /// US accounts only: estimated fee (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_fee: Option<String>,
    /// US accounts only: attached legs, as the US endpoint returns them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub us_attached_orders: Option<Vec<serde_json::Value>>,
    /// US accounts only: fee breakdown, as the US endpoint returns it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub us_charge_detail: Option<serde_json::Value>,
    /// US accounts only: the active attached leg, in this same order shape.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub us_current_attached_order: Option<serde_json::Value>,
}
