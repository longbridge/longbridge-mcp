//! Typed output schemas for account-related tools: balances, orders, fills,
//! cash flow, fund holdings and orders, portfolio P&L, bank cards, deposits,
//! withdrawals, stock transfers, rewards, coupons and the account profile.
//!
//! Each type mirrors the JSON the tool really returns on this branch, after
//! the standard transform (snake_case keys; `*_at` unix seconds rendered as
//! RFC3339). Tools with a US-account variant (`account_balance`, orders,
//! fills, `cash_flow`) are declared so both shapes validate: shared fields are
//! optional unless both regions always send them, and US-only fields are
//! optional extras. Array-rooted tools are declared as `Vec<Row>`.
//!
//! The account tools in `atm.rs` / `reward.rs` render their times as RFC3339
//! with a `+08:00` offset (Hong Kong time) and drop empty strings and nulls,
//! so their fields are optional.
//!
//! `cancel_order`, `replace_order`, `grid_replace`, `grid_cancel`,
//! `grid_suspend`, `grid_restart` return plain text, and `dca_pause` /
//! `dca_resume` / `dca_stop` forward an upstream body the SDK reads as empty,
//! so those tools declare no schema.

use rmcp::schemars::JsonSchema;
use rmcp::serde::Serialize;
use serde_json::Value;

use crate::tools::output::AttachedOrderDetailResponse;

/// Returned by `statement_list`.
///
/// Wraps a `list` array of statement entries. The SDK's `StatementItem`
/// (`{ dt: i32, file_key: String }`) is emitted unchanged by the transform
/// pipeline: `dt` is a plain integer date (`yyyymmdd`, e.g. `20240115`) that is
/// not a `*_at` field and so is left as a number.
#[derive(Debug, Serialize, JsonSchema)]
pub struct StatementListResponse {
    /// Available statements in the requested range.
    pub list: Vec<StatementItem>,
}

/// One available account statement.
#[derive(Debug, Serialize, JsonSchema)]
pub struct StatementItem {
    /// Statement date as a `yyyymmdd` integer (e.g. `20240115`).
    pub dt: i32,
    /// Opaque file key identifying this statement. Pass to `statement_export`
    /// to obtain a pre-signed download URL.
    pub file_key: String,
}

/// One `account_balance` row (the tool returns an array, one row per
/// currency on AP accounts, a single row for the account currency on US
/// accounts). Amounts are decimal strings in the row's `currency`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct AccountBalanceRow {
    /// Currency the row's amounts are in, e.g. "HKD".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Total cash (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_cash: Option<String>,
    /// Net assets (decimal string). US accounts: the net liquidation value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net_assets: Option<String>,
    /// Buying power (decimal string). US accounts: the cash buying power.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buy_power: Option<String>,
    /// Maintenance margin requirement (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maintenance_margin: Option<String>,
    /// AP only: initial margin requirement (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub init_margin: Option<String>,
    /// AP only: maximum financing amount (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_finance_amount: Option<String>,
    /// AP only: remaining financing amount (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_finance_amount: Option<String>,
    /// AP only: margin-call amount (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub margin_call: Option<String>,
    /// AP only: risk level code, as a string.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub risk_level: Option<String>,
    /// Cash per currency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cash_infos: Option<Vec<CashInfoRow>>,
    /// AP only: transaction fees held in `frozen_cash`, per currency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frozen_transaction_fees: Option<Vec<FrozenTransactionFeeRow>>,
    /// US accounts only: buying-power and margin detail.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub us: Option<UsBalanceDetail>,
}

/// Cash held in one currency. Amounts are decimal strings.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CashInfoRow {
    /// Currency, e.g. "USD".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Cash available for trading (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_cash: Option<String>,
    /// Cash that can be withdrawn (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub withdraw_cash: Option<String>,
    /// Frozen cash (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frozen_cash: Option<String>,
    /// AP only: cash pending settlement (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settling_cash: Option<String>,
    /// US only: settled cash (decimal string; not the same as AP's
    /// `settling_cash`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settled_cash: Option<String>,
}

/// Transaction fees held in frozen cash for one currency.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FrozenTransactionFeeRow {
    /// Currency, e.g. "HKD".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Frozen fee amount (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frozen_transaction_fee: Option<String>,
}

/// US accounts' buying-power and margin blocks, as the US endpoint returns
/// them. Amounts are decimal strings.
#[derive(Debug, Serialize, JsonSchema)]
pub struct UsBalanceDetail {
    /// Buying power by kind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buy_limit_info: Option<UsBuyLimitInfo>,
    /// Margin status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub margin_status: Option<UsMarginStatus>,
    /// Per-currency extras not in `cash_infos`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cash_list: Option<Vec<UsCashExtra>>,
}

/// US buying power by kind (decimal strings).
#[derive(Debug, Serialize, JsonSchema)]
pub struct UsBuyLimitInfo {
    /// Currency of the amounts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Cash buying power (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cash_buy_power: Option<String>,
    /// Overnight-session buying power (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overnight_buy_power: Option<String>,
    /// Day-trade buying power (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub day_trade_buy_power: Option<String>,
    /// Instant buying power (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instant_buy_power: Option<String>,
    /// Intraday margin buying power (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intraday_margin_buy_power: Option<String>,
    /// Option buying power (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub option_buy_power: Option<String>,
    /// Crypto buying power (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crypto_buy_power: Option<String>,
    /// `mme` as returned by the US endpoint (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mme: Option<String>,
}

/// US margin status (decimal strings).
#[derive(Debug, Serialize, JsonSchema)]
pub struct UsMarginStatus {
    /// Currency of the amounts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Net liquidation value (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nlv: Option<String>,
    /// Margin equity (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub margin_equity: Option<String>,
    /// Maintenance margin excess (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub margin_maintenance_excess: Option<String>,
    /// Maintenance margin requirement (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mmr: Option<String>,
    /// Reg T excess (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reg_t_excess: Option<String>,
    /// Special memorandum account balance (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sma: Option<String>,
}

/// US per-currency cash extras (decimal strings).
#[derive(Debug, Serialize, JsonSchema)]
pub struct UsCashExtra {
    /// Currency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Outstanding amount (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outstanding: Option<String>,
    /// External amount (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_amount: Option<String>,
}

/// One order in `today_orders` / `history_orders` (both return an array).
/// AP orders are the SDK order with unset fields dropped; US orders are
/// mapped into the same shape with US-only extras. Prices and quantities are
/// decimal strings.
///
/// The fields every order carries in both regions are required, so a client
/// that shortens the type (a code-mode signature keeps required fields first)
/// still shows them. `symbol` is not among them: a US order without one
/// carries `counter_id`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct OrderRow {
    /// Order ID.
    pub order_id: String,
    /// `Buy`, `Sell` or `Unknown`.
    pub side: String,
    /// Order status, e.g. `Filled`, `NewStatus`, `Canceled`.
    /// `DelayedNotReported` / `VarietiesNotReported`: a time-condition order held until `delayed_until`, not sent to the exchange yet.
    pub status: String,
    /// Security symbol, e.g. "700.HK". US orders without a symbol carry
    /// `counter_id` instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Security name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stock_name: Option<String>,
    /// Submitted quantity (decimal string).
    pub quantity: String,
    /// Executed quantity (decimal string).
    pub executed_quantity: String,
    /// Submitted limit price (decimal string; absent for market orders).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<String>,
    /// Average executed price (decimal string; absent when unfilled).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executed_price: Option<String>,
    /// Submission time (RFC3339, UTC).
    pub submitted_at: String,
    /// Last update time (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// Order type, e.g. `LO`, `MO`, `LIT`.
    pub order_type: String,
    /// Last price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_done: Option<String>,
    /// Trigger price of a conditional order (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_price: Option<String>,
    /// Reject reason or other order message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg: Option<String>,
    /// AP only: order tag, e.g. `Normal`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// AP only: time in force, `Day` / `GTC` / `GTD`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_in_force: Option<String>,
    /// AP only: GTD expiry date (`yyyy-mm-dd`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expire_date: Option<String>,
    /// AP only: conditional-order trigger time (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_at: Option<String>,
    /// Trailing amount (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trailing_amount: Option<String>,
    /// Trailing percent (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trailing_percent: Option<String>,
    /// Trailing limit offset (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_offset: Option<String>,
    /// AP only: trigger status, e.g. `Deactive` / `Active` / `Released`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_status: Option<String>,
    /// Currency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// AP only: outside-RTH setting, e.g. `RTH_ONLY` / `ANY_TIME`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outside_rth: Option<String>,
    /// Depth level of a depth-pegged limit order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_depth_level: Option<i64>,
    /// Number of times a conditional order may trigger.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_count: Option<i64>,
    /// Monitoring price of a trailing order (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monitor_price: Option<String>,
    /// Order remark.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remark: Option<String>,
    /// AP only: time a delayed order is held until (RFC3339, UTC). A US
    /// account's order does not carry it, even when it is a time-condition order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delayed_until: Option<String>,
    /// AP only: attached take-profit / stop-loss legs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attached_orders: Option<Vec<AttachedOrderDetailResponse>>,
    /// AP only: multi-leg (option strategy) information.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multi_leg: Option<MultiLegInfo>,
    /// US only: counter ID, when the order has no `symbol`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counter_id: Option<String>,
    /// US only: underlying symbol of an option order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub underlying_symbol: Option<String>,
    /// US only: underlying counter ID, when there is no `underlying_symbol`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub underlying_counter_id: Option<String>,
    /// US only: raw time-in-force code (not the same as `time_in_force`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub us_time_in_force: Option<i64>,
    /// US only: raw tag code (1 stock, 2 crypto).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub us_tag: Option<i64>,
    /// US only: raw trigger-status code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub us_trigger_status: Option<i64>,
    /// US only: GTD expiry date.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gtd: Option<String>,
    /// US only: security type, e.g. `CS` (stock) or `VA` (crypto).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub security_type: Option<String>,
    /// US only: operate direction as returned by the US endpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operate_direction: Option<String>,
    /// US only: executed amount (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executed_amount: Option<String>,
    /// US only: estimated fee (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_fee: Option<String>,
    /// US only: completion time (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub done_at: Option<String>,
    /// US only: status history of the order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history: Option<Vec<OrderHistoryEntry>>,
    /// US only: attached legs, as the US endpoint returns them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub us_attached_orders: Option<Vec<Value>>,
    /// US only: fee breakdown, as the US endpoint returns it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub us_charge_detail: Option<Value>,
}

/// One status change in an order's history.
#[derive(Debug, Serialize, JsonSchema)]
pub struct OrderHistoryEntry {
    /// Price at this step (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<String>,
    /// Quantity at this step (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity: Option<String>,
    /// Order status after this step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Message for this step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg: Option<String>,
    /// Time of this step (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
}

/// Fee breakdown of an AP order.
#[derive(Debug, Serialize, JsonSchema)]
pub struct OrderChargeDetail {
    /// Total fees (decimal string) in `currency`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_amount: Option<String>,
    /// Currency of `total_amount`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Fee groups.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items: Option<Vec<OrderChargeItem>>,
}

/// One group of fees (e.g. broker fees, third-party fees).
#[derive(Debug, Serialize, JsonSchema)]
pub struct OrderChargeItem {
    /// Group code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Group name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Fees in the group.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fees: Option<Vec<OrderChargeFee>>,
}

/// One fee charged on an order.
#[derive(Debug, Serialize, JsonSchema)]
pub struct OrderChargeFee {
    /// Fee code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Fee name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Fee amount (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<String>,
    /// Fee currency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
}

/// Multi-leg (option strategy) information of an order.
#[derive(Debug, Serialize, JsonSchema)]
pub struct MultiLegInfo {
    /// Strategy code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strategy: Option<String>,
    /// Strategy display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strategy_name: Option<String>,
    /// Multi-leg order ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multileg_id: Option<String>,
    /// Strategy contract code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// The legs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub legs: Option<Vec<MultiLegLeg>>,
}

/// One leg of a multi-leg order.
#[derive(Debug, Serialize, JsonSchema)]
pub struct MultiLegLeg {
    /// Leg symbol (option or stock).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// `Buy` or `Sell`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub side: Option<String>,
    /// Open/close position of the leg.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<String>,
    /// Quantity ratio of the leg (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ratio_quantity: Option<String>,
    /// Option strike price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strike_price: Option<String>,
    /// Option expiry date (`yyyy-mm-dd`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expire_date: Option<String>,
    /// Call or put.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract_direction: Option<String>,
}

/// One fill in `today_executions` / `history_executions` (both return an
/// array). Same shape for AP and US accounts.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ExecutionRow {
    /// Order ID the fill belongs to.
    pub order_id: String,
    /// Fill ID; the stable de-duplication key.
    pub trade_id: String,
    /// Security symbol.
    pub symbol: String,
    /// Fill time (RFC3339, UTC).
    pub trade_done_at: String,
    /// Filled quantity (decimal string).
    pub quantity: String,
    /// Fill price (decimal string).
    pub price: String,
    /// `Buy` / `Sell`; `Unknown` (or empty on `today_executions`) when the
    /// side could not be resolved.
    pub side: String,
}

/// One `cash_flow` record (the tool returns an array). AP records come from
/// the cash-flow endpoint; US records are mapped from the US transaction
/// history and carry their own extras.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CashFlowRow {
    /// `In` or `Out` (US: from the sign of the amount or quantity, `Unknown`
    /// when both are zero).
    pub direction: String,
    /// Name of the flow, e.g. a deposit or trade settlement.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transaction_flow_name: Option<String>,
    /// Amount moved (decimal string; signed on US accounts).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance: Option<String>,
    /// Currency of `balance`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Time of the flow (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub business_time: Option<String>,
    /// Related security symbol (null or absent when none).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// AP only: balance type code (cash / stock / fund).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub business_type: Option<i64>,
    /// US only: business code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub biz_code: Option<String>,
    /// US only: business code name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub biz_code_name: Option<String>,
    /// US only: quantity moved (decimal string), when not zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity: Option<String>,
    /// US only: description of the quantity moved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity_description: Option<String>,
    /// US only: reference number.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ref_no: Option<String>,
    /// US only: equity type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub equity_type: Option<String>,
}

/// Returned by `short_margin`: the short-margin deposit list, forwarded from
/// the upstream endpoint.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ShortMarginResponse {
    /// Short positions with their margin deposit (`symbol`, `quantity`,
    /// `margin_amount`, `margin_rate`, `interest_rate`, ...); entries are
    /// forwarded as upstream sends them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_list: Option<Vec<Value>>,
}

/// Returned by `get_me`: the trading account the token is bound to.
#[derive(Debug, Serialize, JsonSchema)]
pub struct GetMeResponse {
    /// Stable account identifier: the aaid, or `member_id:account_channel`
    /// for tokens without an aaid.
    pub id: String,
    /// Readable account name, unique among one member's accounts.
    pub nickname: String,
    /// Always empty: Longbridge accounts have no email to show.
    pub email: String,
    /// Data-center region: `AP` or `US`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dc_region: Option<String>,
    /// Account number, e.g. `H11701971`; null when the token carries none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_no: Option<String>,
    /// Longbridge member ID owning the account; null when the token carries
    /// none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member_id: Option<String>,
}

/// Returned by `authenticate`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct AuthenticateResponse {
    /// `authenticated`, or `already_authenticated` when the session already
    /// had credentials.
    pub status: String,
    /// What happened and what the client must do next.
    pub message: String,
    /// Account channel the token is bound to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_channel: Option<String>,
    /// Granted OAuth scopes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<String>>,
    /// Access token to send as the `Bearer` credential.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    /// Refresh token (null when none was issued).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    /// Token type, normally `Bearer`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_type: Option<String>,
    /// Access-token lifetime in seconds (null when not given).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_in: Option<i64>,
}

/// Returned by `profit_analysis`: the account P&L summary for the period,
/// with the per-security breakdown under `sublist`. Amounts are decimal
/// strings in `currency`; rates are decimal strings.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ProfitAnalysisResponse {
    /// Currency of the amounts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Total profit over the period (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sum_profit: Option<String>,
    /// Profit rate over the period (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sum_profit_rate: Option<String>,
    /// Time-weighted return over the period (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_time_earning_yield: Option<String>,
    /// Simple return over the period (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_simple_earning_yield: Option<String>,
    /// Current total assets (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_total_asset: Option<String>,
    /// Asset value at the start of the period (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial_asset_value: Option<String>,
    /// Asset value at the end of the period (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ending_asset_value: Option<String>,
    /// Net amount invested over the period (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invest_amount: Option<String>,
    /// Whether the account traded in the period.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_traded: Option<bool>,
    /// Number of securities traded, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trade_stock_num: Option<Value>,
    /// Period start (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_time: Option<String>,
    /// Period end (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_time: Option<String>,
    /// Period start date, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_date: Option<String>,
    /// Period end date, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_date: Option<String>,
    /// Time trade data was last updated (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trade_update_time: Option<String>,
    /// Date trade data was last updated, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trade_update_date: Option<String>,
    /// Time the summary was last updated (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// Date the summary was last updated, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_date: Option<String>,
    /// Profit by asset class and trading summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profits: Option<ProfitBreakdown>,
    /// Per-security breakdown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sublist: Option<ProfitSublist>,
}

/// Profit by asset class. Amounts are decimal strings.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ProfitBreakdown {
    /// Stock profit (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stock: Option<String>,
    /// Fund profit (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fund: Option<String>,
    /// Money-market fund profit (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mmf: Option<String>,
    /// Crypto profit (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crypto: Option<String>,
    /// Other profit (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub other: Option<String>,
    /// Cumulative traded amount (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cumulative_transaction_amount: Option<String>,
    /// Number of orders traded, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trade_order_num: Option<Value>,
    /// Number of securities traded, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trade_stock_num: Option<Value>,
    /// Number of IPOs allotted, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipo_hit: Option<Value>,
    /// Number of IPOs subscribed, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipo_subscription: Option<Value>,
    /// Best and worst security per asset type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary_info: Option<Vec<ProfitSummaryInfo>>,
}

/// Best and worst security of one asset type.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ProfitSummaryInfo {
    /// Asset type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_type: Option<String>,
    /// Largest profit (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profit_max: Option<String>,
    /// Symbol with the largest profit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profit_max_symbol: Option<String>,
    /// Name of the security with the largest profit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profit_max_name: Option<String>,
    /// Counter ID of the security with the largest profit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profit_max_counter_id: Option<String>,
    /// Largest loss (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loss_max: Option<String>,
    /// Symbol with the largest loss.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loss_max_symbol: Option<String>,
    /// Name of the security with the largest loss.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loss_max_name: Option<String>,
    /// Counter ID of the security with the largest loss.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loss_max_counter_id: Option<String>,
}

/// Per-security P&L breakdown of `profit_analysis`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ProfitSublist {
    /// Securities.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items: Option<Vec<ProfitSublistItem>>,
    /// Period start, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<Value>,
    /// Period end, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<Value>,
    /// Period start date, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_date: Option<String>,
    /// Period end date, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_date: Option<String>,
    /// Last update time (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// Last update date, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_date: Option<String>,
}

/// P&L of one security over the period. Amounts are decimal strings in
/// `currency`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ProfitSublistItem {
    /// Security symbol.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Security name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Market code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market: Option<String>,
    /// Security code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub security_code: Option<String>,
    /// ISIN (funds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isin: Option<String>,
    /// Product kind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    /// Security type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,
    /// Currency of the amounts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Profit over the period (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profit: Option<String>,
    /// Profit rate over the period (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profit_rate: Option<String>,
    /// Profit from the security itself (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub underlying_profit: Option<String>,
    /// Profit from its derivatives (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub derivatives_profit: Option<String>,
    /// Profit from orders (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_profit: Option<String>,
    /// Current holding value (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holding_value: Option<String>,
    /// Invested cost (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invest_cost: Option<String>,
    /// Opening cost (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_cost: Option<String>,
    /// Realized cash (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub realized_cash: Option<String>,
    /// Accumulated fees (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accumulated_fee: Option<String>,
    /// Number of times the position was fully closed, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clearance_times: Option<Value>,
}

/// Returned by `profit_analysis_detail`: P&L of one security over the
/// period. Amounts are decimal strings in `currency`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ProfitAnalysisDetailResponse {
    /// Security name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Currency of the amounts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Total profit over the period (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profit: Option<String>,
    /// Default tab code, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_tag: Option<Value>,
    /// Period start (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    /// Period end (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<String>,
    /// Period start date, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_date: Option<String>,
    /// Period end date, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_date: Option<String>,
    /// Last update time (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// Last update date, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_date: Option<String>,
    /// P&L from the security itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub underlying_details: Option<PnlDetails>,
    /// P&L from its derivatives.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub derivative_pnl_details: Option<PnlDetails>,
}

/// P&L components of one leg (security or derivatives). Decimal strings.
#[derive(Debug, Serialize, JsonSchema)]
pub struct PnlDetails {
    /// Profit (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profit: Option<String>,
    /// Holding value now (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holding_value: Option<String>,
    /// Holding value at the start of the period (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holding_value_at_beginning: Option<String>,
    /// Holding value at the end of the period (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holding_value_at_ending: Option<String>,
    /// Long holding value (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub long_holding_value: Option<String>,
    /// Short holding value (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_holding_value: Option<String>,
    /// Cumulative amount credited (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cumulative_credited_amount: Option<String>,
    /// Cumulative amount debited (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cumulative_debited_amount: Option<String>,
    /// Cumulative fees (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cumulative_fee_amount: Option<String>,
}

/// Returned by `fund_position_overview`: the user's fund holdings. Amounts
/// are decimal strings.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundPositionOverviewResponse {
    /// Held funds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list: Option<Vec<FundPositionItem>>,
    /// Amount in pending buy orders (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_buy_orders: Option<String>,
    /// Amount sold and pending credit (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sold_pending_credit_orders: Option<String>,
    /// Most recent trading day (unix seconds as string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recent_trading_day: Option<String>,
}

/// One held fund.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundPositionItem {
    /// Fund counter ID, e.g. `UT/FD/HK0000384492`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counter_id: Option<String>,
    /// Fund name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Fund currency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Market value held (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<String>,
    /// Units held (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holding_units: Option<String>,
    /// Frozen units (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub freeze_units: Option<String>,
    /// Holding profit (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holding_profit: Option<String>,
    /// Profit on the most recent trading day (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recent_profit: Option<String>,
    /// Accumulated recent profit (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sum_recent_profit: Option<String>,
    /// Most recent trading day (unix seconds as string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recent_trading_day: Option<String>,
}

/// Returned by `fund_position`: one held fund in detail.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundPositionResponse {
    /// Position figures (null when the fund is not held).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail_values: Option<FundPositionDetailValues>,
    /// Cumulative profit series.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sum_profit: Option<Vec<FundDatedValue>>,
    /// Unit value series.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ut_value: Option<Vec<FundUnitValue>>,
}

/// Figures of one held fund. Amounts are decimal strings in `currency`;
/// rates are decimal strings.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundPositionDetailValues {
    /// Currency of the amounts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Amount (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<String>,
    /// Units held (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holding_units: Option<String>,
    /// Holding value (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holding_value: Option<String>,
    /// Holding cost (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holding_cost: Option<String>,
    /// Holding profit (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holding_profit: Option<String>,
    /// Holding profit rate (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holding_profit_rate: Option<String>,
    /// Pending buy value (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_buy_value: Option<String>,
    /// Pending sell value (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_sell_value: Option<String>,
    /// Accumulated profit to date (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profit_amount_accum_td: Option<String>,
    /// Accumulated profit rate to date (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profit_amount_accum_td_rate: Option<String>,
    /// Profit on the most recent trading day (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recent_profit: Option<String>,
    /// Most recent trading day (unix seconds as string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recent_tradingday: Option<String>,
    /// Most recent unit value (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recent_unit_value: Option<String>,
    /// Sold units pending confirmation (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sold_pending_confirm_units: Option<String>,
}

/// A dated value point.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundDatedValue {
    /// Date (unix seconds as string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// Value (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

/// A unit-value point of a held fund.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundUnitValue {
    /// Date (unix seconds as string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// Unit value (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit_value: Option<String>,
    /// Total value held (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_value: Option<String>,
    /// Day-over-day change rate (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub day_increase_rate: Option<String>,
}

/// One `fund_position_performance` row (the tool returns an array). Returns
/// are decimal strings.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundPositionPerformanceRow {
    /// Fund counter ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counter_id: Option<String>,
    /// Fund name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fund_name: Option<String>,
    /// 1-day return (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub performance_return_one_day: Option<String>,
    /// 1-week return (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub performance_return_one_week: Option<String>,
    /// 1-month return (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub performance_return_one_month: Option<String>,
    /// 3-month return (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub performance_return_three_months: Option<String>,
    /// 6-month return (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub performance_return_six_months: Option<String>,
    /// Year-to-date return (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub performance_return_ytd: Option<String>,
    /// 1-year return (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub performance_return_one_year: Option<String>,
    /// 2-year return (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub performance_return_two_years: Option<String>,
    /// 3-year return (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub performance_return_three_years: Option<String>,
    /// 5-year return (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub performance_return_five_years: Option<String>,
    /// 10-year return (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub performance_return_ten_years: Option<String>,
    /// 1-year annualized return (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annualized_return_one: Option<String>,
    /// 2-year annualized return (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annualized_return_two: Option<String>,
    /// 3-year annualized return (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annualized_return_three: Option<String>,
    /// 5-year annualized return (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annualized_return_five: Option<String>,
    /// 10-year annualized return (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annualized_return_ten: Option<String>,
    /// Update time (unix seconds as string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_time: Option<String>,
}

/// Returned by `fund_position_profits`: cumulative profit of a held fund.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundPositionProfitsResponse {
    /// Currency of the amounts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Total cumulative profit (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sum_profit: Option<String>,
    /// Last update time (unix seconds as string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_update_time: Option<String>,
    /// Cumulative profit series.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_value: Option<Vec<FundDatedValue>>,
}

/// One `fund_position_nav` row (the tool returns an array).
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundPositionNavRow {
    /// Fund counter ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counter_id: Option<String>,
    /// Fund name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counter_name: Option<String>,
    /// Net asset value (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Change in NAV (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<String>,
    /// Change in NAV, percent (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_percent: Option<String>,
    /// Time of this NAV (unix seconds as string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_update_time: Option<String>,
}

/// Returned by `fund_position_dividends`: cash dividends of a held fund.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundPositionDividendsResponse {
    /// Currency of the amounts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Total cash dividends (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_div_cash: Option<String>,
    /// Latest dividend date (unix seconds as string; field name as upstream
    /// spells it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lastest_date: Option<String>,
    /// Dividend records.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub div_cash_infos: Option<Vec<FundDividendRow>>,
}

/// One cash dividend of a held fund.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundDividendRow {
    /// Fund counter ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counter_id: Option<String>,
    /// Fund name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Dividend amount (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<String>,
    /// Currency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Dividend date (unix seconds as string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// Dividend method (cash payout or reinvestment).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub div_method: Option<String>,
}

/// One `fund_orders` row (the tool returns an array).
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundOrderRow {
    /// Fund order ID (integer as string). Pass to `fund_order`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Fund counter ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counter_id: Option<String>,
    /// Fund name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fund_name: Option<String>,
    /// Action, e.g. buy / sell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// Order amount (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<String>,
    /// Order units (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub units: Option<String>,
    /// Net worth (NAV) applied (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net_worth: Option<String>,
    /// Currency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Order state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Order state description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_desc: Option<String>,
    /// Product type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product_type: Option<String>,
    /// Whether it is an automatic (recurring) order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_auto: Option<bool>,
    /// Creation time (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
}

/// Returned by `fund_order`: one fund order with its stages.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundOrderResponse {
    /// The order (null when not found).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order: Option<FundOrderInfo>,
    /// Processing stages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stages: Option<Vec<FundOrderStage>>,
    /// Labelled detail lines.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keywords: Option<Vec<FundOrderKeyword>>,
}

/// A fund order in full. Times ending `_at` are RFC3339 (UTC); amounts are
/// decimal strings.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundOrderInfo {
    /// Fund order ID (integer as string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Fund counter ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counter_id: Option<String>,
    /// Fund name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fund_name: Option<String>,
    /// Action, e.g. buy / sell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// Order amount (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<String>,
    /// Order units (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub units: Option<String>,
    /// Total amount (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_amount: Option<String>,
    /// Fee (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fee: Option<String>,
    /// Net worth (NAV) applied (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net_worth: Option<String>,
    /// Currency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Order state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Order state description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_desc: Option<String>,
    /// Status code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<i64>,
    /// Extended status code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_ex: Option<i64>,
    /// Message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Channel.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    /// Dividend option.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dividend_option: Option<String>,
    /// Funding source.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fund_source: Option<String>,
    /// Order history, as upstream sends it (a string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub histories: Option<String>,
    /// Product type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product_type: Option<String>,
    /// Sale proceeds (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sale_proceeds: Option<String>,
    /// Sales charge (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sales_charge: Option<String>,
    /// Sales price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sales_price: Option<String>,
    /// Sales unit (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sales_unit: Option<String>,
    /// Settlement-time description (T+n).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub t_description: Option<String>,
    /// Time partition.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_partition: Option<String>,
    /// Whether the order can be repurchased.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repurchaseable: Option<bool>,
    /// Whether the order can still be withdrawn (cancelled).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub withdrawable: Option<bool>,
    /// Creation time (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Equity (confirmation) time (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eq_at: Option<String>,
    /// Pricing time (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_at: Option<String>,
    /// Processing time (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub processed_at: Option<String>,
    /// Transaction time (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transaction_at: Option<String>,
    /// Withdrawal time (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub withdraw_at: Option<String>,
}

/// A processing stage of a fund order.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundOrderStage {
    /// Stage name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    /// Stage key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
    /// Progress marker.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<String>,
    /// Link.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// Link text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_text: Option<String>,
}

/// A labelled detail line of a fund order.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundOrderKeyword {
    /// Label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Group.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Layout hint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_strategy: Option<String>,
}

/// One `fund_transactions` row (the tool returns an array).
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundTransactionRow {
    /// Transaction type name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_name: Option<String>,
    /// Transaction type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx_type: Option<String>,
    /// Category.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Detail type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail_type: Option<String>,
    /// Description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Amount (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<String>,
    /// Currency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Units moved (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stock_quantity: Option<String>,
    /// Description of the units moved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity_description: Option<String>,
    /// Reference number.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ref_no: Option<String>,
    /// App page link.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redirect_page: Option<String>,
    /// App page link (v2).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redirect_page_v2: Option<String>,
    /// Creation time (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Detail creation time (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail_created_at: Option<String>,
    /// Completion time (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub done_at: Option<String>,
}

/// Returned by `fund_validate_order`: the pre-trade check of a fund order.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundValidateOrderResponse {
    /// Validation message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg: Option<String>,
    /// Token to carry into the submit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_token: Option<String>,
    /// Risk-assessment page address, when the user must (re)assess.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eval_address: Option<String>,
    /// Risk level code of the fund.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fund_risk_level: Option<i64>,
    /// Risk level code of the user.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_risk_level: Option<i64>,
    /// Professional-investor status code of the user.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_pi: Option<i64>,
}

/// Returned by `fund_submit_order` once executed.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundSubmitOrderResponse {
    /// `false`: the order was sent.
    pub dry_run: bool,
    /// The submitted order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<FundSubmittedOrder>,
}

/// A submitted fund order.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundSubmittedOrder {
    /// Fund order ID (integer as string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Fund counter ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counter_id: Option<String>,
    /// Fund name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fund_name: Option<String>,
    /// Action, e.g. buy / sell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// Order amount (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<String>,
    /// Order units (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub units: Option<String>,
    /// Status code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<i64>,
    /// Message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg: Option<String>,
    /// Creation time (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
}

/// Returned by `fund_cancel_order` once executed.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundCancelOrderResponse {
    /// `false`: the cancel was sent.
    pub dry_run: bool,
    /// The cancelled fund order ID.
    pub order_id: i64,
    /// Always `cancelled`.
    pub status: String,
}

/// Returned by `dca_create` / `dca_update` once executed.
#[derive(Debug, Serialize, JsonSchema)]
pub struct DcaWriteResponse {
    /// ID of the created or updated plan.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
}

/// Returned by `dca_pause` / `dca_resume` / `dca_stop` once executed. Their
/// dry run returns `{dry_run: true, confirmation_code, preview}` instead.
#[derive(Debug, Serialize, JsonSchema)]
pub struct DcaStatusResult {
    /// `false`: the request was sent and accepted.
    pub dry_run: bool,
    /// The plan acted on, as passed in.
    pub plan_id: String,
    /// The plan's new status, as `dca_list` reports it: `Suspended`
    /// (dca_pause), `Active` (dca_resume) or `Finished` (dca_stop).
    pub status: String,
}

/// Returned by `bank_cards`. Times are RFC3339 with `+08:00` (Hong Kong).
#[derive(Debug, Serialize, JsonSchema)]
pub struct BankCardsResponse {
    /// Linked bank cards.
    pub cards: Vec<BankCardRow>,
}

/// One linked bank card. A status with a known meaning is shown as its
/// label (`verification`, `witness`, `binding`); an unknown code is kept
/// raw under the code's own name (`status`, `witness_state`, `bind_state`).
#[derive(Debug, Serialize, JsonSchema)]
pub struct BankCardRow {
    /// Card ID. Pass to `edda_status`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Bank name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bank: Option<String>,
    /// Bank name in English.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bank_en: Option<String>,
    /// Bank code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bank_code: Option<String>,
    /// Account number, masked to the last 4 digits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Account type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_type: Option<String>,
    /// Region code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// Region name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region_name: Option<String>,
    /// Country code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    /// Remark.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remark: Option<String>,
    /// Time the card was added (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Binding hint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bind_tip: Option<String>,
    /// Reason the binding failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bind_fail_reason: Option<String>,
    /// Whole days the card has been under review (only while under review).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_days: Option<i64>,
    /// Verification: `unverified` / `under_review` / `verified`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification: Option<String>,
    /// Raw verification code, when it has no known label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<i64>,
    /// Witness: `not_required` / `pending` / `witnessed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub witness: Option<String>,
    /// Raw witness code, when it has no known label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub witness_state: Option<i64>,
    /// Binding: `binding` / `bound` / `failed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binding: Option<String>,
    /// Raw binding code, when it has no known label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bind_state: Option<i64>,
    /// Authorizations (eDDA and others) on the card.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_list: Option<Vec<BankCardAuthRow>>,
}

/// One authorization on a bank card.
#[derive(Debug, Serialize, JsonSchema)]
pub struct BankCardAuthRow {
    /// Authorization flow ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flow_id: Option<String>,
    /// Authorization name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Currency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// `unauthorized` / `authorized` / `authorizing` / `failed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorization: Option<String>,
    /// Raw authorization code, when it has no known label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<i64>,
    /// Failure reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    /// Whether the flow is supported (1) or not (0).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_support: Option<i64>,
    /// Per-transaction limit (decimal string; absent when unset).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_amount: Option<String>,
    /// Whether the amount is unlimited.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_amount_unlimited: Option<bool>,
    /// Daily transaction count limit (integer as string; absent when unset).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daily_max_count: Option<String>,
    /// Whether the daily count is unlimited.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daily_max_count_unlimited: Option<bool>,
    /// Authorization expiry (RFC3339, +08:00; absent for long-term ones).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expiry_date: Option<String>,
    /// Whether the authorization is long-term.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub long_term_valid: Option<bool>,
    /// Whether documents are under review.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_reviewing: Option<bool>,
    /// Whether the no-prior-deposit review is in progress.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_prior_deposit_reviewing: Option<bool>,
}

/// Returned by `edda_authorizations`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct EddaAuthorizationsResponse {
    /// eDDA authorizations across all linked cards.
    pub authorizations: Vec<EddaAuthorizationRow>,
}

/// One eDDA authorization with the card it belongs to.
#[derive(Debug, Serialize, JsonSchema)]
pub struct EddaAuthorizationRow {
    /// Bank card ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card_id: Option<String>,
    /// Bank name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bank: Option<String>,
    /// Bank name in English.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bank_en: Option<String>,
    /// Account number, masked to the last 4 digits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Card binding: `binding` / `bound` / `failed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card_binding: Option<String>,
    /// Raw card binding code, when it has no known label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bind_state: Option<i64>,
    /// Authorization flow ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flow: Option<String>,
    /// Authorization name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Currency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// `unauthorized` / `authorized` / `authorizing` / `failed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorization: Option<String>,
    /// Raw authorization code, when it has no known label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<i64>,
    /// Failure reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    /// Per-transaction limit (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_amount: Option<String>,
    /// Whether the amount is unlimited.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_amount_unlimited: Option<bool>,
    /// Daily transaction count limit (integer as string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daily_max_count: Option<String>,
    /// Whether the daily count is unlimited.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daily_max_count_unlimited: Option<bool>,
    /// Authorization expiry (RFC3339, +08:00; absent for long-term ones).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expiry_date: Option<String>,
    /// Whether the authorization is long-term.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub long_term_valid: Option<bool>,
    /// Whether the flow is supported (1) or not (0).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_support: Option<i64>,
    /// Whether documents are under review.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_reviewing: Option<bool>,
    /// Whether the no-prior-deposit review is in progress.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_prior_deposit_reviewing: Option<bool>,
}

/// Returned by `edda_status`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct EddaStatusResponse {
    /// eDDA authorization applications of the card.
    pub applications: Vec<EddaApplicationRow>,
}

/// One eDDA authorization application.
#[derive(Debug, Serialize, JsonSchema)]
pub struct EddaApplicationRow {
    /// Application ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Authorization flow ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flow_id: Option<String>,
    /// Authorization name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Currency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// `unauthorized` / `authorized` / `authorizing` / `failed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorization: Option<String>,
    /// Raw authorization code, when it has no known label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<i64>,
    /// Failure reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    /// Creation time (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Last update time (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

/// Returned by `withdrawals`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct WithdrawalsResponse {
    /// Withdrawals on this page.
    pub list: Vec<WithdrawalRow>,
    /// Total number of withdrawals, as upstream reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<i64>,
    /// Whether another page may exist (this page was full).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_more: Option<bool>,
}

/// One withdrawal. Amounts are decimal strings in `currency`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct WithdrawalRow {
    /// Withdrawal ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Order ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    /// Request time (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Currency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Amount requested (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<String>,
    /// Fee (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fee: Option<String>,
    /// Amount paid out (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settlement_amount: Option<String>,
    /// Raw state code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<i64>,
    /// State name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_label: Option<String>,
    /// State description from upstream.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_description: Option<String>,
    /// Coarse status: `Pending` / `Finished` / `Failed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Payee bank account, masked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bank_account: Option<String>,
    /// Payee bank account as displayed (a short tail, masked when longer).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_bank_account: Option<String>,
    /// Payee bank SWIFT code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_bank_swift_code: Option<String>,
    /// Payee bank name, from the linked cards.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bank_name: Option<String>,
    /// Payee account number, masked, from the linked cards.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_number: Option<String>,
}

/// Returned by `deposits`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct DepositsResponse {
    /// Deposits on this page.
    pub items: Vec<DepositRow>,
    /// Whether another page may exist (this page was full).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_more: Option<bool>,
}

/// One deposit. Amounts are decimal strings in `currency`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct DepositRow {
    /// Deposit ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Creation time (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Last update time (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// Currency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Amount (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<String>,
    /// Amount receivable (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receivable_amount: Option<String>,
    /// State as upstream names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Raw state code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_code: Option<i64>,
    /// State name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_label: Option<String>,
    /// Raw sub-state code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sub_state_code: Option<i64>,
    /// Coarse status: `Pending` / `Finished` / `Failed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Deposit method name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bank_operation_type_name: Option<String>,
    /// Reference number.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference_no: Option<String>,
    /// Whether the deposit can still be cancelled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_cancel: Option<bool>,
    /// Number of vouchers uploaded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voucher_count: Option<i64>,
}

/// Returned by `deposit_detail`. Amounts are decimal strings in `currency`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct DepositDetailResponse {
    /// Deposit ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Order ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    /// Creation time (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Last update time (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// Time the deposit was credited (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credited_at: Option<String>,
    /// Currency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Amount notified (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<String>,
    /// Amount received (decimal string; 0 until received).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receivable_amount: Option<String>,
    /// Fee (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fee: Option<String>,
    /// State as upstream names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Raw state code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_code: Option<i64>,
    /// State name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_label: Option<String>,
    /// Raw sub-state code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sub_state_code: Option<i64>,
    /// Coarse status: `Pending` / `Finished` / `Failed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Reviewer's note (e.g. why the deposit was rejected); only when it may be shown to the customer and the deposit was not credited.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remark: Option<String>,
    /// Deposit method name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bank_operation_type_name: Option<String>,
    /// Reference number.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference_no: Option<String>,
    /// Whether the deposit can still be cancelled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_cancel: Option<bool>,
    /// Receiving (Longbridge) bank name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receiving_bank_name: Option<String>,
    /// Receiving (Longbridge) bank account, masked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receiving_bank_account: Option<String>,
    /// Receiving account holder name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receiving_account_name: Option<String>,
    /// FPS account to pay to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps_account: Option<String>,
    /// Paying bank name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paying_bank_name: Option<String>,
    /// Paying bank account, masked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paying_bank_account: Option<String>,
    /// Paying bank SWIFT code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paying_bank_swift_code: Option<String>,
    /// Number of receipts uploaded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voucher_count: Option<i64>,
    /// Fields the customer is asked to correct.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modify_fields: Option<Vec<String>>,
    /// Message of the correction request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modify_template: Option<String>,
}

/// Returned by `withdrawal_detail`. Amounts are decimal strings in `currency`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct WithdrawalDetailResponse {
    /// Withdrawal ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Order ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    /// Request time (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Last update time (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// Currency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Amount requested (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<String>,
    /// Fee (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fee: Option<String>,
    /// Money-market fund fee (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mmf_fee: Option<String>,
    /// Raw state code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<i64>,
    /// State name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_label: Option<String>,
    /// State description from upstream.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_description: Option<String>,
    /// Coarse status: `Pending` / `Finished` / `Failed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Longbridge's note on the withdrawal, shown to the customer in the app.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admin_remark: Option<String>,
    /// Note on the withdrawal's statement, shown to the customer in the app.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub statement_remark: Option<String>,
    /// Payment method, as upstream names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payment_method: Option<String>,
    /// Payee bank name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bank_name: Option<String>,
    /// Payee bank English name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bank_name_en: Option<String>,
    /// Payee bank account, masked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bank_account: Option<String>,
    /// Payee account holder name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bank_account_name: Option<String>,
    /// Payee bank SWIFT code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swift_code: Option<String>,
    /// Payee postal address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payee_address: Option<WithdrawalPayeeAddressRow>,
    /// Whether the payee card can still be changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_edit_card: Option<bool>,
    /// Whether the payee address can still be edited.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_edit_address: Option<bool>,
    /// Progress steps, in order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<Vec<WithdrawalProgressRow>>,
}

/// A withdrawal payee's postal address.
#[derive(Debug, Serialize, JsonSchema)]
pub struct WithdrawalPayeeAddressRow {
    /// Full address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// Building.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub building: Option<String>,
    /// Street.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub street: Option<String>,
    /// City.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub city: Option<String>,
    /// State or province.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Country.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    /// Postcode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub postcode: Option<String>,
}

/// One step of a withdrawal's progress.
#[derive(Debug, Serialize, JsonSchema)]
pub struct WithdrawalProgressRow {
    /// Step title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Step description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
    /// Step state code, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<i64>,
    /// Time the step happened (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
    /// Estimated time, when the step has not happened (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimate_time: Option<String>,
    /// Description of the estimate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimate_desc: Option<String>,
    /// Sub-steps.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sub_steps: Option<Vec<WithdrawalProgressSubRow>>,
}

/// One sub-step of a withdrawal progress step.
#[derive(Debug, Serialize, JsonSchema)]
pub struct WithdrawalProgressSubRow {
    /// Sub-step title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Time the sub-step happened (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
}

/// Returned by `stock_transfers_in`: transfer-in applications (another
/// broker to this account), forwarded from the gateway with contact details
/// dropped. Some fields are typed loosely because the gateway may send them
/// as numbers or strings.
#[derive(Debug, Serialize, JsonSchema)]
pub struct StockTransfersInResponse {
    /// Applications on this page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub records: Option<Vec<StockTransferInRow>>,
}

/// One stock transfer-in application. Times are RFC3339 with `+08:00`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct StockTransferInRow {
    /// Application ID (string or number, as upstream sends it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    /// Order ID (string or number, as upstream sends it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<Value>,
    /// Market, e.g. "HK".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market: Option<Value>,
    /// Other broker's name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broker: Option<Value>,
    /// Other broker's name in English.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broker_en: Option<Value>,
    /// Other broker's code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<Value>,
    /// Account number at the other broker, last 4 digits only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// State as upstream names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<Value>,
    /// Raw state code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_code: Option<Value>,
    /// State name, when the code is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_label: Option<String>,
    /// App-side state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_state: Option<Value>,
    /// Whether the application can still be modified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_modify: Option<Value>,
    /// Whether the user confirmed in the app that they notified the other
    /// broker (the user's own confirmation, not a Longbridge action).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_notified_broker: Option<bool>,
    /// Whole days the application has been (or was) in progress.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub days_in_process: Option<i64>,
    /// Securities in the application.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stocks: Option<Vec<Value>>,
    /// Creation time (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Last update time (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// Processing time (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process_at: Option<String>,
    /// Execution time (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exec_at: Option<String>,
    /// Time the other broker agreed (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agree_at: Option<String>,
    /// Time the application was refused (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refuse_at: Option<String>,
    /// Time the application was cancelled (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancel_at: Option<String>,
    /// Remark.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remark: Option<Value>,
    /// Reason (e.g. for a refusal).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<Value>,
}

/// Returned by `stock_transfers_out`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct StockTransfersOutResponse {
    /// Transfer-out applications on this page.
    pub records: Vec<StockTransferOutRow>,
}

/// One stock transfer-out application. Times are RFC3339 with `+08:00`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct StockTransferOutRow {
    /// Application ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Order ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    /// Market, e.g. "HK".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market: Option<String>,
    /// Receiving broker's name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broker: Option<String>,
    /// Receiving broker's name in English.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broker_en: Option<String>,
    /// Receiving broker's code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Account number at the receiving broker, masked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// State as upstream names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Raw state code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_code: Option<i64>,
    /// State name, when the code is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_label: Option<String>,
    /// App-side state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_state: Option<String>,
    /// Whether the user confirmed in the app that they notified the other
    /// broker (the user's own confirmation, not a Longbridge action).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_notified_broker: Option<bool>,
    /// Securities in the application.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stocks: Option<Vec<TransferStockRow>>,
    /// Creation time (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Last update time (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// Processing time (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process_at: Option<String>,
    /// Execution time (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exec_at: Option<String>,
    /// Time the other broker agreed (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agree_at: Option<String>,
    /// Time the application was refused (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refuse_at: Option<String>,
    /// Time the application was cancelled (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancel_at: Option<String>,
    /// Whole days the application has been (or was) in progress.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub days_in_process: Option<i64>,
    /// Remark.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remark: Option<String>,
    /// Reason (e.g. for a refusal).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// One security in a transfer-out application.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TransferStockRow {
    /// Security code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Counter ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counter_id: Option<String>,
    /// Security name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Security name in English.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name_en: Option<String>,
    /// Market.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market: Option<String>,
    /// Quantity (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<String>,
    /// Currency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Raw state code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<i64>,
    /// State name, when the code is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_label: Option<String>,
}

/// Returned by `reward_records`: `total` without a date range,
/// `searched_all` with one.
#[derive(Debug, Serialize, JsonSchema)]
pub struct RewardRecordsResponse {
    /// Reward records.
    pub rewards: Vec<RewardRow>,
    /// Total number of records (integer as string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<String>,
    /// With a date range: whether every upstream page was read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub searched_all: Option<bool>,
}

/// One reward record. Times are RFC3339 with `+08:00`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct RewardRow {
    /// Raw reward type code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reward_type: Option<i64>,
    /// Reward type: `cash`, `coupon` or `gift`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reward_type_label: Option<String>,
    /// Record ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record_id: Option<String>,
    /// Campaign title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity_title: Option<String>,
    /// Reward title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Coupon card type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card_type: Option<String>,
    /// Raw coupon card status code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card_status: Option<i64>,
    /// Raw prize type code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prize_type: Option<i64>,
    /// Prize type name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prize_type_label: Option<String>,
    /// Amount, in `currency`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<f64>,
    /// Currency of `amount`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Raw status code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<i64>,
    /// Status name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_label: Option<String>,
    /// Raw delivery status code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deliver_status: Option<i64>,
    /// Delivery status name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deliver_status_label: Option<String>,
    /// Raw exit status code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_status: Option<i64>,
    /// Time sent (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub send_time: Option<String>,
    /// Validity start (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_time: Option<String>,
    /// Validity end (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_time: Option<String>,
    /// Time the reward takes effect (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_time: Option<String>,
    /// Deadline to claim (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receive_deadline: Option<String>,
}

/// Returned by `coupons`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CouponsResponse {
    /// Coupon cards on this page.
    pub cards: Vec<CouponCardRow>,
    /// Total number of cards (integer as string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<String>,
    /// Number of expired cards (integer as string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expired_count: Option<String>,
}

/// One coupon card. Times are RFC3339 with `+08:00`. The type-specific
/// terms (`commission`, `quote`, `stock`, `cash`, ...) are objects whose
/// fields depend on the card type.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CouponCardRow {
    /// Card ID (32 hex characters). Pass to `coupon_orders`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card_id: Option<String>,
    /// Card type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card_type: Option<String>,
    /// Raw card status code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card_status: Option<i64>,
    /// Card status name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card_status_label: Option<String>,
    /// Title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Face amount (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<String>,
    /// Currency of `amount`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Account channel the card belongs to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_channel: Option<String>,
    /// Validity start (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_time: Option<String>,
    /// Validity end (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_time: Option<String>,
    /// Activation time (RFC3339, +08:00).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activate_time: Option<String>,
    /// Whether the card never expires.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_expiry: Option<bool>,
    /// Trading sessions the card applies to, as text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_trade_session: Option<String>,
    /// Trading sessions the card applies to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trade_sessions: Option<Vec<String>>,
    /// Commission-coupon terms.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commission: Option<Value>,
    /// Quote-card terms.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quote: Option<Value>,
    /// Stock-reward terms.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stock: Option<Value>,
    /// Cash-reward terms.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cash: Option<Value>,
}

/// Returned by `coupon_orders`: the orders a coupon card was applied to.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CouponOrdersResponse {
    /// The coupon card ID.
    pub card_id: String,
    /// Orders in progress.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locked: Option<Vec<CouponOrderRow>>,
    /// Orders whose rebate has settled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settled: Option<Vec<CouponOrderRow>>,
}

/// One order a coupon was applied to.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CouponOrderRow {
    /// Order ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    /// Order state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Order state value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_val: Option<String>,
    /// Executed price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executed_price: Option<String>,
    /// Executed quantity (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executed_quantity: Option<String>,
    /// Trading currency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Settlement currency.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settlement_currency: Option<String>,
    /// Rebate amount (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rebate: Option<String>,
    /// Rebate date, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rebate_dt: Option<String>,
}
