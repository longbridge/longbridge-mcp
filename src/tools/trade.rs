use std::collections::{BTreeSet, HashMap};
use std::future::Future;

use futures_util::stream::{self, StreamExt};

use longbridge::DcRegion;
use longbridge::httpclient::{HttpClientError, Json};
use longbridge::trade::{
    AccountBalance, CancelOrderOptions, Execution, GetHistoryExecutionsOptions,
    GetOrderDetailOptions, GetTodayExecutionsOptions, GetTodayOrdersOptions, GetUSHistoryOrders,
    GetUSTransactionHistoryOptions, Order, OrderDetail, OrderSide, QueryUSOrdersResponse,
    RiskAssessment, StockPositionsResponse, TradeContext,
};
use reqwest::Method;
use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use rmcp::schemars::JsonSchema;
use rmcp::serde::Deserialize;

use crate::error::{Error, LogSafe};
use crate::serialize::{strip_nulls, strip_trailing_zeros};
use crate::tools::support::confirm::{Confirmer, Decision};
use crate::tools::support::dry_run;
use crate::tools::support::enum_args::loose_key;
use crate::tools::support::http_client::http_get_tool;
use crate::tools::support::parse;
use crate::tools::support::tolerant::{
    tolerant_id_string, tolerant_option_id_string, tolerant_option_string, tolerant_string,
};
use crate::tools::support::us_align;
use crate::tools::support::us_market;
use crate::tools::{tool_json, tool_result};

pub use crate::tools::quote::SymbolParam;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct OrderDetailParam {
    /// Order ID to look up. A parent order ID, or (with is_attached=true) the
    /// ID of an attached take-profit / stop-loss leg.
    #[serde(deserialize_with = "tolerant_id_string")]
    pub order_id: String,
    /// Set to true when order_id is the ID of an attached take-profit /
    /// stop-loss leg rather than a parent order. The response is then that leg
    /// itself, with charge_detail null. Omit (or false) for parent orders. Has
    /// no effect for US accounts, which are served by the US order endpoint.
    pub is_attached: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AccountBalanceParam {
    /// Filter by currency code (e.g. "USD", "HKD"). Omit to return all currencies.
    pub currency: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TodayOrdersParam {
    /// Filter by symbol, e.g. "700.HK". Omit to return all today's orders.
    pub symbol: Option<String>,
    /// Filter by order ID: a parent order ID, or (with is_attached=true) the ID
    /// of an attached take-profit / stop-loss leg. US accounts: matches the
    /// parent order ID only.
    pub order_id: Option<String>,
    /// Only meaningful together with order_id: it says that order_id is the ID
    /// of an attached take-profit / stop-loss leg, and the response then
    /// carries that leg itself as an order entry. On its own it does nothing,
    /// and it has no effect for US accounts either.
    pub is_attached: Option<bool>,
    #[serde(flatten)]
    pub page: OrderPageParam,
}

/// Side filter and paging shared by `today_orders` and `history_orders`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct OrderPageParam {
    /// Only orders of this side. Omit for both.
    #[schemars(extend("enum" = SIDE_VALUES))]
    pub side: Option<String>,
    /// Return just this page, counted from 1 (default: every order).
    #[schemars(range(min = 1))]
    pub page: Option<i32>,
    /// Orders per page when paging (default 50).
    #[schemars(range(min = 1, max = 500))]
    pub page_size: Option<i32>,
    /// Side filter for US accounts only; ignored for AP accounts.
    #[serde(default)]
    #[schemars(skip)]
    pub us_action: Option<String>,
    /// Page for US accounts only; ignored for AP accounts.
    #[serde(default)]
    #[schemars(skip)]
    pub us_page: Option<i32>,
    /// Page size for US accounts only; ignored for AP accounts.
    #[serde(default)]
    #[schemars(skip)]
    pub us_limit: Option<i32>,
}

/// The paging an AP order list was cut to, reported in the result's
/// `_meta.page` when orders remain beyond the page.
#[derive(Debug, PartialEq)]
struct ApPage {
    page: usize,
    page_size: usize,
    total: usize,
    has_more: bool,
}

impl ApPage {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "page": self.page,
            "page_size": self.page_size,
            "total": self.total,
            "has_more": self.has_more,
        })
    }
}

impl OrderPageParam {
    /// The side filter for the US order endpoint: `side`, else the US-only
    /// `us_action`.
    fn us_side(&self) -> longbridge::trade::OrderSide {
        match self
            .side
            .as_deref()
            .or(self.us_action.as_deref())
            .map(str::trim)
        {
            Some(s) if s.eq_ignore_ascii_case("buy") => longbridge::trade::OrderSide::Buy,
            Some(s) if s.eq_ignore_ascii_case("sell") => longbridge::trade::OrderSide::Sell,
            _ => longbridge::trade::OrderSide::Unknown,
        }
    }

    /// The page for the US order endpoint: `page`, else the US-only `us_page`.
    fn us_page(&self) -> Option<i32> {
        self.page.or(self.us_page)
    }

    /// The page size for the US order endpoint: `page_size`, else the US-only
    /// `us_limit`.
    fn us_page_size(&self) -> Option<i32> {
        self.page_size.or(self.us_limit)
    }

    /// Applies the side filter and the page to an AP order list, which the
    /// upstream returns whole and unfiltered by side. The US-only names are
    /// ignored here. Paging applies only when `page` or `page_size` is given;
    /// the page is returned when it leaves orders out.
    fn apply_to_ap(&self, mut orders: serde_json::Value) -> (serde_json::Value, Option<ApPage>) {
        let Some(list) = orders.as_array_mut() else {
            return (orders, None);
        };
        if let Some(side) = self.side.as_deref().map(str::trim) {
            list.retain(|order| {
                order["side"]
                    .as_str()
                    .is_some_and(|value| value.eq_ignore_ascii_case(side))
            });
        }
        if self.page.is_none() && self.page_size.is_none() {
            return (orders, None);
        }
        let size =
            usize::try_from(self.page_size.unwrap_or(US_ORDER_PAGE_SIZE).max(1)).unwrap_or(1);
        let page = usize::try_from(self.page.unwrap_or(1).max(1)).unwrap_or(1);
        let total = list.len();
        let start = (page - 1).saturating_mul(size).min(total);
        let end = start.saturating_add(size).min(total);
        *list = list.drain(start..end).collect();
        let cut = end - start < total;
        let paging = cut.then_some(ApPage {
            page,
            page_size: size,
            total,
            has_more: end < total,
        });
        (orders, paging)
    }
}

/// An AP order list as a tool result, with `_meta.page` when paging cut it.
fn ap_orders_result(
    page: &OrderPageParam,
    orders: serde_json::Value,
) -> Result<CallToolResult, McpError> {
    let (orders, paging) = page.apply_to_ap(orders);
    let mut result = tool_json(&orders)?;
    if let Some(paging) = paging {
        result
            .meta
            .get_or_insert_with(rmcp::model::MetaObject::default)
            .insert("page".to_string(), paging.to_json());
    }
    Ok(result)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TodayExecutionsParam {
    /// Filter by symbol, e.g. "700.HK".
    pub symbol: Option<String>,
    /// Filter by a specific order_id.
    pub order_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SubmitOrderParam {
    /// Security symbol, e.g. "700.HK".
    pub symbol: String,
    /// Order type. HK supports every type; US supports LO, MO, LIT, MIT,
    /// TSLPAMT and TSLPPCT only.
    /// - LO (Limit Order): requires submitted_price
    /// - MO (Market Order): no price required
    /// - ELO (Enhanced Limit Order, HK only): requires submitted_price
    /// - AO (At-auction Order, HK only): executed at auction price, no price required
    /// - ALO (At-auction Limit Order, HK only): requires submitted_price
    /// - ODD (Odd Lots Order, HK only): requires submitted_price, for non-standard lot sizes
    /// - LIT (Limit If Touched): requires submitted_price and trigger_price; activates when market price touches trigger_price
    /// - MIT (Market If Touched): requires trigger_price only; executes at market when trigger_price is touched
    /// - TSLPAMT (Trailing Limit If Touched by Amount): requires trailing_amount and limit_offset; trailing stop by fixed amount
    /// - TSLPPCT (Trailing Limit If Touched by Percent): requires trailing_percent (0-1) and limit_offset; trailing stop by percentage
    /// - TSMAMT / TSMPCT (Trailing Market If Touched by Amount / Percent): trailing stop that executes at market
    /// - SLO (Special Limit Order, HK only): requires submitted_price; cannot be replaced after submission
    #[schemars(extend("enum" = ORDER_TYPE_VALUES))]
    pub order_type: String,
    /// Order side.
    #[schemars(extend("enum" = SIDE_VALUES))]
    pub side: String,
    /// Order quantity (number of shares)
    #[serde(deserialize_with = "tolerant_string")]
    pub submitted_quantity: String,
    /// Order validity: `Day` expires at the end of the session, `GTC` is good
    /// til canceled, `GTD` good til `expire_date`.
    #[schemars(extend("enum" = TIME_IN_FORCE_VALUES))]
    pub time_in_force: String,
    /// Limit price. Required for: LO, ELO, ALO, ODD, LIT, SLO
    #[serde(default, deserialize_with = "tolerant_option_string")]
    pub submitted_price: Option<String>,
    /// Trigger (activation) price. Required for: LIT, MIT, TSLPAMT, TSLPPCT
    #[serde(default, deserialize_with = "tolerant_option_string")]
    pub trigger_price: Option<String>,
    /// Limit offset from the trailing stop price. Required for: TSLPAMT, TSLPPCT
    #[serde(default, deserialize_with = "tolerant_option_string")]
    pub limit_offset: Option<String>,
    /// Trailing amount (absolute price distance). Required for TSLPAMT
    #[serde(default, deserialize_with = "tolerant_option_string")]
    pub trailing_amount: Option<String>,
    /// Trailing percent as decimal (e.g. 0.05 = 5%). Required for TSLPPCT
    #[serde(default, deserialize_with = "tolerant_option_string")]
    pub trailing_percent: Option<String>,
    /// Expiry date (yyyy-mm-dd). Required when time_in_force is GTD
    pub expire_date: Option<String>,
    /// Sessions the order may trade in: `RTH_ONLY` is regular hours only,
    /// `ANY_TIME` adds pre/post market, `OVERNIGHT` is the US overnight
    /// session, `OPTION_PRE_MARKET` the US option pre-market session.
    #[schemars(extend("enum" = OUTSIDE_RTH_VALUES))]
    pub outside_rth: Option<String>,
    /// Time-condition order: hold the order (status `DelayedNotReported`)
    /// and submit it automatically at this time. Unix seconds or an RFC3339
    /// datetime with an offset, e.g. "2026-12-16T09:30:00+08:00"; must be in
    /// the future and at most 90 days ahead. Works with LO, MO, LIT and MIT
    /// orders, and ELO in Hong Kong (crypto: LO and MO only). Buying power is
    /// checked now, not at that time. Omit (or 0) for a regular order.
    #[serde(default, deserialize_with = "tolerant_option_string")]
    pub delayed_until: Option<String>,
    /// Order remark (max 255 characters)
    pub remark: Option<String>,
    /// Idempotency key, unique per intended order (e.g. a UUID). When two
    /// requests carry the same value the exchange places one order and returns
    /// the original `order_id` for the second, so a retry after a timeout or a
    /// dropped connection cannot double-fill. Set it whenever you may retry;
    /// generate a NEW value for a genuinely new order.
    pub client_request_id: Option<String>,
    /// Attach a take-profit / stop-loss leg to this order: `BRACKET` attaches
    /// both. Omit for a plain order; every other attached_* field is ignored
    /// without it.
    #[schemars(extend("enum" = ATTACHED_ORDER_TYPE_VALUES))]
    pub attached_order_type: Option<String>,
    /// Take-profit trigger price. Required for PROFIT_TAKER and BRACKET.
    #[serde(default, deserialize_with = "tolerant_option_string")]
    pub attached_profit_taker_price: Option<String>,
    /// Stop-loss trigger price. Required for STOP_LOSS and BRACKET.
    #[serde(default, deserialize_with = "tolerant_option_string")]
    pub attached_stop_loss_price: Option<String>,
    /// Limit price of the take-profit leg, for an LO attached_activate_order_type.
    #[serde(default, deserialize_with = "tolerant_option_string")]
    pub attached_profit_taker_submit_price: Option<String>,
    /// Limit price of the stop-loss leg, for an LO attached_activate_order_type.
    #[serde(default, deserialize_with = "tolerant_option_string")]
    pub attached_stop_loss_submit_price: Option<String>,
    /// Time-in-force of the attached leg. Defaults to the parent order's
    /// setting when omitted.
    #[schemars(extend("enum" = TIME_IN_FORCE_VALUES))]
    pub attached_time_in_force: Option<String>,
    /// Expiry of the attached leg as a unix timestamp in seconds (e.g.
    /// "1767139200"). Required when attached_time_in_force is GTD.
    #[serde(default, deserialize_with = "tolerant_option_string")]
    pub attached_expire_time: Option<String>,
    /// Order type the attached leg is submitted as once triggered. With `LO`,
    /// set the matching attached_*_submit_price.
    #[schemars(extend("enum" = ATTACHED_ACTIVATE_ORDER_TYPE_VALUES))]
    pub attached_activate_order_type: Option<String>,
    /// Outside-RTH setting of the triggered leg, as `outside_rth`.
    #[schemars(extend("enum" = OUTSIDE_RTH_VALUES))]
    pub attached_outside_rth: Option<String>,
    /// The `confirmation_code` from this order's dry run. WITHOUT IT NOTHING IS
    /// SENT.
    ///
    /// Omitted (the default) makes this a DRY RUN: the request is validated and
    /// echoed back with a three-digit `confirmation_code`, and nothing reaches
    /// the exchange.
    ///
    /// Required protocol: call once without `execute`, show the returned
    /// preview to the user, and call again quoting the code only after the user
    /// has explicitly confirmed that exact order. The code is derived
    /// from the order itself, so it applies only to this exact order — change
    /// any field and it stops working. It expires 10 to 20 minutes after the
    /// dry run. Never quote it back on your own initiative,
    /// and never in the same turn the user first asks.
    pub execute: Option<String>,
}

/// One leg of a multi-leg combination order.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct MultiLegParam {
    /// Option symbol in `<CODE>.<MARKET>` format, e.g. "QQQ260731C764000.US"
    pub symbol: String,
    /// Leg ratio, a positive number (e.g. "1", "2"). The buy/sell direction of
    /// each leg comes from `strategy` together with the order `side`, never
    /// from the sign here — a zero or negative ratio is rejected upstream.
    pub ratio_quantity: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SubmitMultiLegOrderParam {
    /// Strategy, which fixes how many legs are required and the direction of
    /// each. CoveredCall and CoveredPut pair stock with an option; the two
    /// calendar spreads pair the same strike across two expiries.
    #[schemars(extend("enum" = MULTI_LEG_STRATEGY_VALUES))]
    pub strategy: String,
    /// The direction of the strategy as a whole.
    #[schemars(extend("enum" = SIDE_VALUES))]
    pub side: String,
    /// Order type: `LO` (limit) requires submitted_price; `MO` is market.
    #[schemars(extend("enum" = MULTI_LEG_ORDER_TYPE_VALUES))]
    pub order_type: String,
    /// Number of strategy units to trade (each unit is one set of legs in the
    /// ratios given by `legs`)
    pub submitted_quantity: String,
    /// The legs of the combination, in strategy order. Option symbols only.
    #[schemars(extend("minItems" = 1, "maxItems" = 4))]
    pub legs: Vec<MultiLegParam>,
    /// Net limit price for the whole combination. Required for LO.
    pub submitted_price: Option<String>,
    /// Time-condition order: hold the order (status `DelayedNotReported`)
    /// and submit it automatically at this time. Unix seconds or an RFC3339
    /// datetime with an offset; must be in the future and at most 90 days
    /// ahead. Omit (or 0) for a regular order.
    #[serde(default, deserialize_with = "tolerant_option_string")]
    pub delayed_until: Option<String>,
    /// Order remark (max 255 characters)
    pub remark: Option<String>,
    /// Idempotency key, unique per intended order. See the field of the same
    /// name on `submit_order`.
    pub client_request_id: Option<String>,
    /// The `confirmation_code` from this order's dry run. WITHOUT IT NOTHING IS
    /// SENT.
    ///
    /// Omitted (the default) makes this a DRY RUN: the request is validated and
    /// echoed back with a three-digit `confirmation_code`, and nothing reaches
    /// the exchange. Call once without `execute`, show the returned preview to
    /// the user, and call again quoting the code only after the user has
    /// explicitly confirmed that exact order. The code expires 10 to 20 minutes
    /// after the dry run. Never quote it back on your own initiative, and never
    /// in the same turn the user first asks.
    pub execute: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReplaceOrderParam {
    /// Order ID to replace (returned by submit_order or listed in today_orders / history_orders)
    #[serde(deserialize_with = "tolerant_id_string")]
    pub order_id: String,
    /// New order quantity (number of shares). Pass the current quantity to
    /// change only other fields.
    #[serde(deserialize_with = "tolerant_string")]
    pub quantity: String,
    /// New limit price (for limit-style orders)
    #[serde(default, deserialize_with = "tolerant_option_string")]
    pub price: Option<String>,
    /// New trigger (activation) price (for LIT / MIT / trailing-stop orders)
    #[serde(default, deserialize_with = "tolerant_option_string")]
    pub trigger_price: Option<String>,
    /// New limit offset from the trailing stop price (for TSLPAMT / TSLPPCT)
    #[serde(default, deserialize_with = "tolerant_option_string")]
    pub limit_offset: Option<String>,
    /// New trailing amount as absolute price distance (for TSLPAMT)
    #[serde(default, deserialize_with = "tolerant_option_string")]
    pub trailing_amount: Option<String>,
    /// New trailing percent as decimal e.g. 0.05 = 5% (for TSLPPCT)
    #[serde(default, deserialize_with = "tolerant_option_string")]
    pub trailing_percent: Option<String>,
    /// New submit time of a time-condition order: Unix seconds or an RFC3339
    /// datetime with an offset, in the future and at most 90 days ahead.
    /// `"clear"` (or 1) turns it into a regular order that is submitted now.
    /// Omit (or 0) to keep the current time condition. Also pass the order's
    /// price fields (`price` for a limit order, `trigger_price` for MIT, both
    /// for LIT): to change only the time, pass their current values.
    #[serde(default, deserialize_with = "tolerant_option_string")]
    pub delayed_until: Option<String>,
    /// Set to true to cancel every attached take-profit / stop-loss leg of this
    /// order, leaving the order itself in place.
    pub attached_cancel_all: Option<bool>,
    /// Attached leg to add or update; `BRACKET` is both. Required unless the
    /// only attached change is attached_cancel_all.
    #[schemars(extend("enum" = ATTACHED_ORDER_TYPE_VALUES))]
    pub attached_order_type: Option<String>,
    /// ID of the existing take-profit leg to update (from
    /// order_detail's attached_orders[]). Omit to add a new leg.
    #[serde(default, deserialize_with = "tolerant_option_id_string")]
    pub attached_profit_taker_id: Option<String>,
    /// ID of the existing stop-loss leg to update (from order_detail's
    /// attached_orders[]). Omit to add a new leg.
    #[serde(default, deserialize_with = "tolerant_option_id_string")]
    pub attached_stop_loss_id: Option<String>,
    /// New take-profit trigger price.
    #[serde(default, deserialize_with = "tolerant_option_string")]
    pub attached_profit_taker_price: Option<String>,
    /// New stop-loss trigger price.
    #[serde(default, deserialize_with = "tolerant_option_string")]
    pub attached_stop_loss_price: Option<String>,
    /// New limit price for the take-profit leg.
    #[serde(default, deserialize_with = "tolerant_option_string")]
    pub attached_profit_taker_submit_price: Option<String>,
    /// New limit price for the stop-loss leg.
    #[serde(default, deserialize_with = "tolerant_option_string")]
    pub attached_stop_loss_submit_price: Option<String>,
    /// New time-in-force for the attached leg.
    #[schemars(extend("enum" = TIME_IN_FORCE_VALUES))]
    pub attached_time_in_force: Option<String>,
    /// New expiry for the attached leg as a unix timestamp in seconds.
    /// Required when attached_time_in_force is GTD.
    #[serde(default, deserialize_with = "tolerant_option_string")]
    pub attached_expire_time: Option<String>,
    /// New order type for the triggered leg.
    #[schemars(extend("enum" = ATTACHED_ACTIVATE_ORDER_TYPE_VALUES))]
    pub attached_activate_order_type: Option<String>,
    /// New outside-RTH setting for the triggered leg, as submit_order's
    /// `outside_rth`.
    #[schemars(extend("enum" = OUTSIDE_RTH_VALUES))]
    pub attached_outside_rth: Option<String>,
    /// ID of the parent order that owns the attached leg, when the leg is
    /// modified on its own rather than through its parent.
    pub attached_main_id: Option<String>,
    /// New quantity for the attached leg.
    pub attached_quantity: Option<String>,
    /// Reference market price for the attached leg.
    pub attached_market_price: Option<String>,
    /// The `confirmation_code` from this order's dry run. WITHOUT IT NOTHING IS
    /// SENT.
    ///
    /// Omitted (the default) makes this a DRY RUN: the request is validated and
    /// echoed back with a three-digit `confirmation_code`, and nothing reaches
    /// the exchange.
    ///
    /// Required protocol: call once without `execute`, show the returned
    /// preview to the user, and call again quoting the code only after the user
    /// has explicitly confirmed that exact order. The code is derived
    /// from the order itself, so it applies only to this exact order — change
    /// any field and it stops working. It expires 10 to 20 minutes after the
    /// dry run. Never quote it back on your own initiative,
    /// and never in the same turn the user first asks.
    pub execute: Option<String>,
}

impl ReplaceOrderParam {
    /// Whether this replace touches the order's attached legs at all.
    ///
    /// Every attached field is optional and `attached_cancel_all` on its own is
    /// a complete request, so the presence of any one of them is what decides —
    /// sending attached params on a plain replace would change legs the caller
    /// never mentioned.
    fn has_attached_change(&self) -> bool {
        self.attached_cancel_all.is_some()
            || self.attached_order_type.is_some()
            || self.attached_profit_taker_id.is_some()
            || self.attached_stop_loss_id.is_some()
            || self.attached_profit_taker_price.is_some()
            || self.attached_stop_loss_price.is_some()
            || self.attached_profit_taker_submit_price.is_some()
            || self.attached_stop_loss_submit_price.is_some()
            || self.attached_time_in_force.is_some()
            || self.attached_expire_time.is_some()
            || self.attached_activate_order_type.is_some()
            || self.attached_outside_rth.is_some()
            || self.attached_main_id.is_some()
            || self.attached_quantity.is_some()
            || self.attached_market_price.is_some()
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CancelOrderParam {
    /// Order ID to cancel (from today's orders or order history)
    #[serde(deserialize_with = "tolerant_id_string")]
    pub order_id: String,
    /// Set to true to cancel an attached take-profit / stop-loss leg by its own
    /// order_id, leaving the parent order in place. Omit (or false) to cancel a
    /// parent order, which cancels its attached legs with it.
    pub is_attached: Option<bool>,
    /// The `confirmation_code` from this order's dry run. WITHOUT IT NOTHING IS
    /// SENT.
    ///
    /// Omitted (the default) makes this a DRY RUN: the request is validated and
    /// echoed back with a three-digit `confirmation_code`, and nothing reaches
    /// the exchange.
    ///
    /// Required protocol: call once without `execute`, show the returned
    /// preview to the user, and call again quoting the code only after the user
    /// has explicitly confirmed that exact order. The code is derived
    /// from the order itself, so it applies only to this exact order — change
    /// any field and it stops working. It expires 10 to 20 minutes after the
    /// dry run. Never quote it back on your own initiative,
    /// and never in the same turn the user first asks.
    pub execute: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct HistoryOrdersParam {
    /// Filter by symbol (optional)
    pub symbol: Option<String>,
    /// Start time: RFC3339 (e.g. 2026-09-01T00:00:00Z), or a date (yyyy-mm-dd) for the start of that day in UTC (US accounts: in New York time)
    #[serde(alias = "start_at")]
    pub start_time: String,
    /// End time: RFC3339 (e.g. 2026-09-30T23:59:59Z), or a date (yyyy-mm-dd) for the end of that day in UTC (US accounts: in New York time)
    #[serde(alias = "end_at")]
    pub end_time: String,
    #[serde(flatten)]
    pub page: OrderPageParam,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct HistoryExecutionsParam {
    /// Filter by symbol (optional)
    pub symbol: Option<String>,
    /// Start time: RFC3339 (e.g. 2026-09-01T00:00:00Z), or a date (yyyy-mm-dd) for the start of that day in UTC (US accounts: in New York time)
    #[serde(alias = "start_at")]
    pub start_time: String,
    /// End time: RFC3339 (e.g. 2026-09-30T23:59:59Z), or a date (yyyy-mm-dd) for the end of that day in UTC (US accounts: in New York time)
    #[serde(alias = "end_at")]
    pub end_time: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CashFlowParam {
    /// Start time: RFC3339 (e.g. 2026-09-01T00:00:00Z), or a date (yyyy-mm-dd) for the start of that day in UTC
    #[serde(alias = "start_at")]
    pub start_time: String,
    /// End time: RFC3339 (e.g. 2026-09-30T23:59:59Z), or a date (yyyy-mm-dd) for the end of that day in UTC
    #[serde(alias = "end_at")]
    pub end_time: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EstimateMaxQtyParam {
    /// Security symbol, e.g. "700.HK".
    pub symbol: String,
    /// Order side.
    #[serde(default = "default_order_side")]
    #[schemars(extend("enum" = SIDE_VALUES, "default" = "Buy"))]
    pub side: String,
    /// Order type, as submit_order's `order_type`.
    #[serde(default = "default_order_type")]
    #[schemars(extend("enum" = ORDER_TYPE_VALUES, "default" = "LO"))]
    pub order_type: String,
    /// Limit price for limit-style orders. Omit for market orders.
    pub price: Option<String>,
}

fn default_order_side() -> String {
    "Buy".to_string()
}

fn default_order_type() -> String {
    "LO".to_string()
}

/// One leg of a multi-leg combination for the pre-trade estimate.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct EstimateMultiLegParam {
    /// Option or underlying-stock symbol in `<CODE>.<MARKET>` format, e.g.
    /// "QQQ270115C760000.US" (option) or "QQQ.US" (underlying, for
    /// CoveredCall / CoveredPut / Collar)
    pub symbol: String,
}

/// Parameters for `estimate_multileg_available_quantity`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct EstimateMultiLegQtyParam {
    /// Buy or Sell — the direction of the strategy as a whole
    pub side: String,
    /// Order type: LO (Limit) or MO (Market) only; any other type is
    /// rejected. LO requires submitted_price, MO doesn't. The estimate is
    /// currently computed from market prices either way, so use MO when you
    /// have no price in mind.
    pub order_type: String,
    /// Number of strategy units (combinations) to estimate; must be > 0
    pub submitted_quantity: String,
    /// Strategy: CoveredCall / CoveredPut / VerticalCallSpread /
    /// VerticalPutSpread / Collar / Straddle / Strangle / CalendarCallSpread /
    /// CalendarPutSpread (case-insensitive; `_` / `-` are ignored)
    pub strategy: String,
    /// The legs of the combination (US options, plus the underlying stock for
    /// covered strategies). Leg order does not matter: each leg's role is
    /// derived from `strategy` + `side` (e.g. Buy VerticalCallSpread = long
    /// the lower strike, short the higher strike)
    #[schemars(extend("minItems" = 1, "maxItems" = 4))]
    pub legs: Vec<EstimateMultiLegParam>,
    /// Net limit price for the whole combination. Required for limit order
    /// types (LO); not currently used by the estimate itself.
    pub submitted_price: Option<String>,
}

/// Best-effort snapshot of the order a cancel/replace preview is about to touch,
/// so the user can confirm it is the order they meant. A lookup failure must not
/// break the dry run, so every error collapses to `null`.
///
/// `is_attached` says `order_id` names an attached take-profit / stop-loss leg,
/// which lives in its own ID space: looking it up as a parent order would
/// preview the wrong order, or none at all.
async fn preview_existing_order(
    mctx: &crate::tools::McpContext,
    ctx: &TradeContext,
    order_id: &str,
    is_attached: bool,
) -> serde_json::Value {
    if mctx.dc_region().await == longbridge::DcRegion::Us {
        return match us_order_detail_json(mctx, order_id).await {
            Ok(value) => value,
            Err(e) => order_lookup_failed(&e.to_string()),
        };
    }
    let mut opts = GetOrderDetailOptions::new(order_id);
    if is_attached {
        opts = opts.is_attached();
    }
    match ctx.order_detail(opts).await {
        Ok(result) => serde_json::to_value(&result).unwrap_or(serde_json::Value::Null),
        Err(e) => order_lookup_failed(&e.to_string()),
    }
}

/// What a cancel/replace preview shows when the order could not be looked
/// up: a bare `null` read as "nothing to worry about", so say why and what to
/// check before the user is asked to confirm.
fn order_lookup_failed(reason: &str) -> serde_json::Value {
    serde_json::json!({
        "lookup_failed": reason,
        "note": "This order could not be found. Check the order_id with today_orders or \
                 history_orders before asking the user to confirm.",
    })
}

pub async fn account_balance(
    mctx: &crate::tools::McpContext,
    p: AccountBalanceParam,
) -> Result<CallToolResult, McpError> {
    let (ctx, _) = TradeContext::new(mctx.create_config());
    // The AP balance endpoint is not deployed in the US data center (it fails
    // with `code 12`); US accounts are served by the US cash/buying-power
    // endpoint instead, which has its own shape.
    if mctx.dc_region().await == DcRegion::Us {
        let result = ctx
            .us_cash_and_buy_power(p.currency.as_deref())
            .await
            .map_err(Error::longbridge)?;
        let mut value = us_align::account_balance(&result).map_err(Error::Serialize)?;
        strip_trailing_zeros(&mut value);
        return tool_json(&value);
    }
    let result = ctx
        .account_balance(p.currency.as_deref())
        .await
        .map_err(Error::longbridge)?;
    tool_json(&ap_account_balance_json(&result).map_err(Error::Serialize)?)
}

/// The AP `account_balance` output. Cash/margin amounts are padded to two
/// decimals ("123000.00", "0.00"); strip the trailing zeros (lossless).
fn ap_account_balance_json(
    result: &[AccountBalance],
) -> Result<serde_json::Value, serde_json::Error> {
    let mut value = serde_json::to_value(result)?;
    // SDK 5.6 added `cash_infos[].redemption_cash` (reading as 0 when
    // upstream omits it). Left out so the output stays what it was; exposing
    // it is a separate decision.
    if let Some(balances) = value.as_array_mut() {
        for cash_info in balances
            .iter_mut()
            .filter_map(|balance| balance.get_mut("cash_infos"))
            .filter_map(serde_json::Value::as_array_mut)
            .flatten()
            .filter_map(serde_json::Value::as_object_mut)
        {
            cash_info.remove("redemption_cash");
        }
    }
    strip_trailing_zeros(&mut value);
    Ok(value)
}

pub async fn stock_positions(mctx: &crate::tools::McpContext) -> Result<CallToolResult, McpError> {
    let (ctx, _) = TradeContext::new(mctx.create_config());
    // The AP positions endpoint is not deployed in the US data center (it
    // fails with `code 12`), so US accounts get the US asset overview alone:
    // it already carries the stock, option, crypto and cash holdings.
    if mctx.dc_region().await == DcRegion::Us {
        let result = ctx.us_asset_overview().await.map_err(Error::longbridge)?;
        let mut value = us_align::stock_positions(&result).map_err(Error::Serialize)?;
        strip_trailing_zeros(&mut value);
        return tool_json(&value);
    }
    let result = ctx.stock_positions(None).await.map_err(Error::longbridge)?;
    tool_json(&ap_stock_positions_json(&result).map_err(Error::Serialize)?)
}

/// The AP `stock_positions` output. `cost_price` is padded to a fixed
/// decimal width ("41.430"); strip the trailing zeros (lossless).
fn ap_stock_positions_json(
    result: &StockPositionsResponse,
) -> Result<serde_json::Value, serde_json::Error> {
    let mut value = serde_json::to_value(result)?;
    strip_trailing_zeros(&mut value);
    Ok(value)
}

pub async fn fund_positions(mctx: &crate::tools::McpContext) -> Result<CallToolResult, McpError> {
    let (ctx, _) = TradeContext::new(mctx.create_config());
    let result = ctx.fund_positions(None).await.map_err(Error::longbridge)?;
    // Cost/NAV amounts are padded to a fixed decimal width; strip trailing zeros.
    let mut value = serde_json::to_value(&result).map_err(Error::Serialize)?;
    strip_trailing_zeros(&mut value);
    tool_json(&value)
}

pub async fn margin_ratio(
    mctx: &crate::tools::McpContext,
    p: SymbolParam,
) -> Result<CallToolResult, McpError> {
    let (ctx, _) = TradeContext::new(mctx.create_config());
    let result = ctx
        .margin_ratio(p.symbol)
        .await
        .map_err(Error::longbridge)?;
    tool_json(&result)
}

pub async fn risk_assessment(mctx: &crate::tools::McpContext) -> Result<CallToolResult, McpError> {
    let (ctx, _) = TradeContext::new(mctx.create_config());
    let result = ctx.risk_assessment().await.map_err(Error::longbridge)?;
    Ok(tool_result(
        risk_assessment_json(&result).map_err(Error::Serialize)?,
    ))
}

/// The `risk_assessment` output: the SDK response verbatim.
///
/// It deliberately bypasses `tool_json`'s `_at` transform. `pi_end_at` is a raw
/// server value whose unit is undocumented and whose "not set" value is `0`,
/// which the transform would render as `1970-01-01T00:00:00Z`;
/// `risk_assessment_at` is already a date string. Every other field is already
/// snake_case and carries nothing the transform would rewrite.
fn risk_assessment_json(result: &RiskAssessment) -> Result<String, serde_json::Error> {
    serde_json::to_string(result)
}

pub async fn today_orders(
    mctx: &crate::tools::McpContext,
    p: TodayOrdersParam,
) -> Result<CallToolResult, McpError> {
    let (ctx, _) = TradeContext::new(mctx.create_config());
    if mctx.dc_region().await == longbridge::DcRegion::Us {
        let side = p.page.us_side();
        let (start_at, end_at) = us_market::us_today_orders_window(time::OffsetDateTime::now_utc());
        let opts = GetUSHistoryOrders {
            symbol: p.symbol,
            side,
            // Confirmed via live testing that start_at/end_at do filter
            // correctly on the backend (unlike query_type, see below). The
            // window runs from 20:00 ET yesterday (the overnight session that
            // trades into today opens then) to the end of today in New York,
            // so an overnight order does not vanish at New York midnight —
            // agents are told to check today_orders before resending an
            // unconfirmed write, and a missing order would invite a duplicate.
            start_at: start_at.unix_timestamp(),
            end_at: end_at.unix_timestamp(),
            // query_type (0=all/1=pending/2=history) does not actually filter
            // on the backend as of this writing (confirmed via live testing —
            // "pending" returned the identical set as "all", "history"
            // returned nothing despite matching orders existing) — always
            // request 0 (all) rather than expose a filter that silently does
            // nothing or hides real data.
            query_type: 0,
            page: 1,
            limit: US_ORDER_PAGE_SIZE,
        };
        let mut orders = us_orders(&ctx, opts, p.page.us_page(), p.page.us_page_size()).await?;
        // The US endpoint has no order-ID filter; apply it here so order_id
        // narrows the result as it does for AP accounts.
        if let Some(order_id) = p.order_id.as_deref() {
            orders.retain(|o| o.get("id").and_then(|id| id.as_str()) == Some(order_id));
        }
        return tool_json(&us_orders_json(&orders));
    }
    let mut opts = GetTodayOrdersOptions::new();
    if let Some(symbol) = p.symbol {
        opts = opts.symbol(symbol);
    }
    if let Some(order_id) = p.order_id {
        opts = opts.order_id(order_id);
    }
    if p.is_attached == Some(true) {
        opts = opts.is_attached();
    }
    let result = ctx.today_orders(opts).await.map_err(Error::longbridge)?;
    ap_orders_result(&p.page, ap_orders_json(&result).map_err(Error::Serialize)?)
}

/// The AP `today_orders`/`history_orders` output. Plain market/limit orders
/// leave the ~9 conditional-order fields (trigger_*, trailing_*,
/// monitor_price, limit_*) as null — drop them. Prices/amounts come padded to
/// a fixed decimal width; strip trailing zeros.
fn ap_orders_json(result: &[Order]) -> Result<serde_json::Value, serde_json::Error> {
    let mut value = serde_json::to_value(result)?;
    strip_nulls(&mut value);
    strip_trailing_zeros(&mut value);
    Ok(value)
}

/// The AP `order_detail` output. Prices/amounts come padded to a fixed
/// decimal width; strip trailing zeros.
fn ap_order_detail_json(result: &OrderDetail) -> Result<serde_json::Value, serde_json::Error> {
    let mut value = serde_json::to_value(result)?;
    strip_trailing_zeros(&mut value);
    Ok(value)
}

/// Page size requested from the US order endpoint when walking every page.
const US_ORDER_PAGE_SIZE: i32 = 50;

/// Most US order pages `today_orders`/`history_orders` walk (so at most
/// `US_ORDER_PAGE_SIZE * US_ORDER_MAX_PAGES` orders) when no page is given.
const US_ORDER_MAX_PAGES: i32 = 10;

/// Raw US orders for `opts`: the one page the caller named with
/// `page`/`limit`, or else every page up to `US_ORDER_MAX_PAGES` — AP returns
/// the whole range in one array, so a single default page would silently
/// hide orders.
async fn us_orders(
    ctx: &TradeContext,
    opts: GetUSHistoryOrders,
    page: Option<i32>,
    limit: Option<i32>,
) -> Result<Vec<serde_json::Value>, McpError> {
    if page.is_some() || limit.is_some() {
        let opts = GetUSHistoryOrders {
            page: page.unwrap_or(1),
            limit: limit.unwrap_or(US_ORDER_PAGE_SIZE),
            ..opts
        };
        let result = ctx.us_query_orders(opts).await.map_err(Error::longbridge)?;
        return Ok(result.orders);
    }
    let pages = collect_us_pages(US_ORDER_PAGE_SIZE, US_ORDER_MAX_PAGES, |page| {
        let opts = GetUSHistoryOrders {
            page,
            limit: US_ORDER_PAGE_SIZE,
            ..opts.clone()
        };
        async move { ctx.us_query_orders(opts).await.map(|r| r.orders) }
    })
    .await
    .map_err(Error::longbridge)?;
    if pages.truncated {
        tracing::info!(
            orders = pages.items.len(),
            "US order query stopped at the page cap"
        );
    }
    Ok(pages.items)
}

/// US orders in the AP orders output shape (a top-level array).
fn us_orders_json(orders: &[serde_json::Value]) -> serde_json::Value {
    let mut value = us_align::orders(orders);
    strip_nulls(&mut value);
    strip_trailing_zeros(&mut value);
    value
}

/// One US order's detail in the AP `order_detail` shape. Read as raw JSON:
/// the typed SDK response drops `counter_id`, which the US endpoint may
/// return as its only security identifier until the gateway converts it.
async fn us_order_detail_json(
    mctx: &crate::tools::McpContext,
    order_id: &str,
) -> Result<serde_json::Value, McpError> {
    if !is_us_order_id(order_id) {
        return Err(McpError::invalid_params(
            "order_id must be the order's numeric ID",
            None,
        ));
    }
    let data = us_order_detail_data(mctx, order_id)
        .await
        .map_err(|e| Error::longbridge(e.into()))?;
    let mut value = us_align::order_detail(&data);
    strip_trailing_zeros(&mut value);
    Ok(value)
}

/// Whether `order_id` can name an order in the `/v1/us/orders/{order_id}`
/// path (non-empty and ASCII alphanumeric, so it cannot alter the path).
fn is_us_order_id(order_id: &str) -> bool {
    !order_id.is_empty() && order_id.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Raw data of `/v1/us/orders/{order_id}`. `order_id` must pass
/// `is_us_order_id`.
async fn us_order_detail_data(
    mctx: &crate::tools::McpContext,
    order_id: &str,
) -> Result<serde_json::Value, HttpClientError> {
    let path = format!("/v1/us/orders/{order_id}");
    let Json(data) = mctx
        .create_http_client()
        .request(Method::GET, path.as_str())
        .dc_restrict(DcRegion::Us)
        .response::<Json<serde_json::Value>>()
        .send()
        .await?;
    Ok(data)
}

pub async fn order_detail(
    mctx: &crate::tools::McpContext,
    p: OrderDetailParam,
) -> Result<CallToolResult, McpError> {
    let (ctx, _) = TradeContext::new(mctx.create_config());
    if mctx.dc_region().await == longbridge::DcRegion::Us {
        return tool_json(&us_order_detail_json(mctx, &p.order_id).await?);
    }
    let mut opts = GetOrderDetailOptions::new(p.order_id);
    if p.is_attached == Some(true) {
        opts = opts.is_attached();
    }
    let result = ctx.order_detail(opts).await.map_err(Error::longbridge)?;
    tool_json(&ap_order_detail_json(&result).map_err(Error::Serialize)?)
}

/// `tasks/get` for an order task: read the order with the caller's token and
/// map its status onto the task (see `support::order_task`).
pub async fn order_task(
    mctx: &crate::tools::McpContext,
    order_id: &str,
) -> Result<rmcp::model::DetailedTask, McpError> {
    if mctx.dc_region().await == longbridge::DcRegion::Us {
        return Err(McpError::invalid_params(
            "order tasks are not available for US accounts yet",
            None,
        ));
    }
    let (ctx, _) = TradeContext::new(mctx.create_config());
    let order = ctx
        .order_detail(GetOrderDetailOptions::new(order_id))
        .await
        .map_err(Error::longbridge)?;
    let detail = ap_order_detail_json(&order).map_err(Error::Serialize)?;
    Ok(crate::tools::support::order_task::detailed(&order, detail))
}

pub async fn cancel_order(
    mctx: &crate::tools::McpContext,
    confirm: &Confirmer,
    p: CancelOrderParam,
) -> Result<CallToolResult, McpError> {
    let (ctx, _) = TradeContext::new(mctx.create_config());
    let is_attached = p.is_attached == Some(true);
    // Attached leg IDs live in their own ID space, so the same digits can name
    // both a leg and an unrelated parent order: the two cancels must not share
    // a confirmation code.
    let scope = dry_run::Scope::on_order(
        if is_attached {
            "cancel attached"
        } else {
            "cancel"
        },
        &p.order_id,
    );
    // Two-step by design: nothing is cancelled until the user (through the
    // client) or a quoted confirmation code approves it.
    let preview = if confirm.needs_preview(p.execute.is_some()) {
        let existing = preview_existing_order(mctx, &ctx, &p.order_id, is_attached).await;
        serde_json::json!({
            "action": "cancel_order",
            "order_id": p.order_id,
            "is_attached": is_attached,
            "order": existing,
        })
    } else {
        serde_json::Value::Null
    };
    if let Decision::Respond(r) = confirm
        .confirm(&scope, p.execute.as_deref(), preview)
        .await?
    {
        return Ok(r);
    }
    let mut opts = CancelOrderOptions::new(p.order_id.clone());
    if is_attached {
        opts = opts.is_attached();
    }
    ctx.cancel_order(opts).await.map_err(Error::longbridge)?;
    // Same envelope as the dry run (`dry_run` tells them apart); validates
    // against `output::OrderActionResult`.
    tool_json(&serde_json::json!({
        "dry_run": false,
        "order_id": p.order_id,
        "status": "cancelled",
        "is_attached": is_attached,
    }))
}

pub async fn today_executions(
    mctx: &crate::tools::McpContext,
    p: TodayExecutionsParam,
) -> Result<CallToolResult, McpError> {
    let by_order = p.order_id.is_some();
    let mut exec_opts = GetTodayExecutionsOptions::new();
    if let Some(ref symbol) = p.symbol {
        exec_opts = exec_opts.symbol(symbol.clone());
    }
    if let Some(order_id) = p.order_id {
        exec_opts = exec_opts.order_id(order_id);
    }

    let (ctx, _) = TradeContext::new(mctx.create_config());
    if mctx.dc_region().await == DcRegion::Us {
        // v1 fills carry no side for US accounts, and the AP today-orders
        // endpoint is not the US order source: take the side from the US
        // orders in today_orders' window, or, when the fills are filtered to
        // one order, from that order's detail.
        let executions = ctx
            .today_executions(exec_opts)
            .await
            .map_err(Error::longbridge)?;
        let query =
            us_today_executions_side_query(time::OffsetDateTime::now_utc(), p.symbol, by_order);
        let sides = us_fill_sides(mctx, &executions, query).await;
        // An unresolved side is "", as AP today_executions renders a fill
        // whose order is not in today's orders.
        return tool_json(&us_executions_json(&executions, &sides, ""));
    }

    let mut order_opts = GetTodayOrdersOptions::new();
    if let Some(symbol) = p.symbol {
        order_opts = order_opts.symbol(symbol);
    }
    let (executions, orders) = tokio::try_join!(
        ctx.today_executions(exec_opts),
        ctx.today_orders(order_opts),
    )
    .map_err(Error::longbridge)?;
    // AP takes the side from today's orders only; a fill whose order is not
    // among them gets "".
    let side_map: HashMap<String, String> = orders
        .into_iter()
        .map(|o| (o.order_id, format!("{:?}", o.side)))
        .collect();
    tool_json(&executions_json(&executions, |e| {
        side_map.get(&e.order_id).cloned().unwrap_or_default()
    }))
}

pub async fn history_orders(
    mctx: &crate::tools::McpContext,
    p: HistoryOrdersParam,
) -> Result<CallToolResult, McpError> {
    let (ctx, _) = TradeContext::new(mctx.create_config());
    let region = mctx.dc_region().await;
    let (start, end) = history_range(region, &p.start_time, &p.end_time)?;
    if region == DcRegion::Us {
        // A bare date is a New York (US-market) day. today_orders' window
        // opens at 20:00 ET on the previous day, so a range ending yesterday
        // overlaps it for yesterday's 20:00–24:00 ET orders; callers combining
        // the two dedupe by order_id.
        let opts = GetUSHistoryOrders {
            symbol: p.symbol,
            side: p.page.us_side(),
            start_at: start.unix_timestamp(),
            end_at: end.unix_timestamp(),
            // See the identical note in today_orders: query_type does not
            // filter on the backend as of this writing, so 2 ("history") was
            // confirmed to always return zero results even when matching
            // orders exist in range. 0 (all) is the only value confirmed to
            // return data.
            query_type: 0,
            page: 1,
            limit: US_ORDER_PAGE_SIZE,
        };
        let orders = us_orders(&ctx, opts, p.page.us_page(), p.page.us_page_size()).await?;
        return tool_json(&us_orders_json(&orders));
    }
    let mut opts = longbridge::trade::GetHistoryOrdersOptions::new()
        .start_at(start)
        .end_at(end);
    if let Some(symbol) = p.symbol {
        opts = opts.symbol(symbol);
    }
    let result = ctx.history_orders(opts).await.map_err(Error::longbridge)?;
    ap_orders_result(&p.page, ap_orders_json(&result).map_err(Error::Serialize)?)
}

/// Parse a history tool's `start_time`/`end_time` for the account's region.
///
/// A bare `yyyy-mm-dd` is a New York (US-market) day for US accounts and a
/// UTC day otherwise; full RFC3339 timestamps are taken as given.
fn history_range(
    region: DcRegion,
    start_at: &str,
    end_at: &str,
) -> Result<(time::OffsetDateTime, time::OffsetDateTime), McpError> {
    if region == DcRegion::Us {
        Ok((
            parse::parse_rfc3339_new_york(start_at)?,
            parse::parse_rfc3339_end_new_york(end_at)?,
        ))
    } else {
        Ok((
            parse::parse_rfc3339(start_at)?,
            parse::parse_rfc3339_end(end_at)?,
        ))
    }
}

/// Upstream endpoint `history_executions` reads fills from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExecutionsSource {
    /// v1 `/trade/execution/history` (walked page by page by the SDK).
    V1History,
    /// v3 `/trade/execution/all`, filtered by execution time.
    V3All,
}

/// Pick the executions endpoint for a region: v3 `/trade/execution/all` is not
/// deployed in the US data center (it fails with `code 12`), so US accounts
/// use v1 `/trade/execution/history`.
fn executions_source(region: DcRegion) -> ExecutionsSource {
    if region == DcRegion::Us {
        ExecutionsSource::V1History
    } else {
        ExecutionsSource::V3All
    }
}

pub async fn history_executions(
    mctx: &crate::tools::McpContext,
    p: HistoryExecutionsParam,
) -> Result<CallToolResult, McpError> {
    let region = mctx.dc_region().await;
    let (start, end) = history_range(region, &p.start_time, &p.end_time)?;

    let (ctx, _) = TradeContext::new(mctx.create_config());
    let executions = match executions_source(region) {
        ExecutionsSource::V1History => {
            let mut opts = GetHistoryExecutionsOptions::new()
                .start_at(start)
                .end_at(end);
            if let Some(ref symbol) = p.symbol {
                opts = opts.symbol(symbol.clone());
            }
            let executions = ctx
                .history_executions(opts)
                .await
                .map_err(Error::longbridge)?;
            // v1 history omits `side` for US accounts; fill it from the
            // account's orders over the same range. An unresolved side is
            // "Unknown", as AP history_executions renders one.
            let query = Some(us_fill_side_query(p.symbol, start, end));
            let sides = us_fill_sides(mctx, &executions, query).await;
            return tool_json(&us_executions_json(&executions, &sides, "Unknown"));
        }
        ExecutionsSource::V3All => v3_all_executions(&ctx, start, end, p.symbol).await?,
    };
    tool_json(&executions_json(&executions, |e| format!("{:?}", e.side)))
}

/// Most order IDs `us_fill_sides` looks up one by one in the US order detail
/// endpoint after the range order query left them unmatched.
const US_SIDE_DETAIL_MAX_LOOKUPS: usize = 20;

/// Order-detail lookups `us_fill_sides` runs at once.
const US_SIDE_DETAIL_CONCURRENCY: usize = 5;

/// Most symbols the follow-up order query of `resolve_fill_sides` filters by
/// after the unfiltered range query stopped at the page cap.
const US_SIDE_QUERY_MAX_SYMBOLS: usize = 50;

/// A US order range query for fill sides: the account's orders between
/// `start_at` and `end_at` (unix seconds), limited to `symbols` unless it is
/// empty.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FillSideQuery {
    symbols: Vec<String>,
    start_at: i64,
    end_at: i64,
}

/// The US order query `us_fill_sides` runs for fills between `start` and
/// `end` (every page up to `US_ORDER_MAX_PAGES` is walked).
fn us_fill_side_query(
    symbol: Option<String>,
    start: time::OffsetDateTime,
    end: time::OffsetDateTime,
) -> FillSideQuery {
    FillSideQuery {
        symbols: symbol.into_iter().collect(),
        start_at: start.unix_timestamp(),
        end_at: end.unix_timestamp(),
    }
}

/// The order query for today's US fills: today_orders' window, which opens at
/// 20:00 ET the previous day so overnight-session fills find their order.
fn us_today_fill_side_query(now: time::OffsetDateTime, symbol: Option<String>) -> FillSideQuery {
    let (start, end) = us_market::us_today_orders_window(now);
    us_fill_side_query(symbol, start, end)
}

/// The range query `today_executions` resolves US fill sides with: none when
/// the fills are filtered to one order (`by_order`), whose side its order
/// detail gives directly, and today_orders' window otherwise.
fn us_today_executions_side_query(
    now: time::OffsetDateTime,
    symbol: Option<String>,
    by_order: bool,
) -> Option<FillSideQuery> {
    (!by_order).then(|| us_today_fill_side_query(now, symbol))
}

/// Side by order ID for the US fills in `executions` that lack one: from the
/// US orders matched by `query` (skipped when it is `None`), then from the
/// order detail endpoint for the order IDs still unmatched. Never fails: an
/// order-query error leaves every side unresolved.
async fn us_fill_sides(
    mctx: &crate::tools::McpContext,
    executions: &[Execution],
    query: Option<FillSideQuery>,
) -> HashMap<String, OrderSide> {
    resolve_fill_sides(
        executions,
        query,
        |query| {
            collect_us_pages(US_ORDER_PAGE_SIZE, US_ORDER_MAX_PAGES, move |page| {
                let query = query.clone();
                async move { us_order_page(mctx, &query, page).await }
            })
        },
        |order_id| us_order_side(mctx, order_id),
    )
    .await
}

/// One page of `POST /v1/us/orders/query` for `query`. Sent directly rather
/// than through `TradeContext::us_query_orders`, which takes a single symbol.
async fn us_order_page(
    mctx: &crate::tools::McpContext,
    query: &FillSideQuery,
    page: i32,
) -> Result<Vec<serde_json::Value>, HttpClientError> {
    let body = serde_json::json!({
        "account_channel": "",
        "action": 0,
        // Seconds as floats, as the SDK sends them.
        "start_at": query.start_at as f64,
        "end_at": query.end_at as f64,
        "symbols": query.symbols,
        "security_types": [],
        // 0 (all) is the only query_type confirmed to return data; see
        // today_orders.
        "query_type": 0,
        "page": page,
        "limit": US_ORDER_PAGE_SIZE,
        "query_version": time::OffsetDateTime::now_utc().unix_timestamp() as f64,
    });
    let Json(resp) = mctx
        .create_http_client()
        .request(Method::POST, "/v1/us/orders/query")
        .dc_restrict(DcRegion::Us)
        .body(Json(body))
        .response::<Json<QueryUSOrdersResponse>>()
        .send()
        .await?;
    Ok(resp.orders)
}

/// One US order's side from `/v1/us/orders/{order_id}`, or `None` when its
/// `action` is neither Buy nor Sell.
async fn us_order_side(
    mctx: &crate::tools::McpContext,
    order_id: String,
) -> Result<Option<OrderSide>, HttpClientError> {
    if !is_us_order_id(&order_id) {
        return Ok(None);
    }
    let data = us_order_detail_data(mctx, &order_id).await?;
    Ok(us_align::order_detail_side(&data))
}

/// Resolve the sides of fills that lack one. `query_orders` runs `query` (the
/// account's orders over the fills' range); when that unfiltered query stops
/// at the page cap it runs once more filtered by the symbols of the fills
/// still unmatched (at most `US_SIDE_QUERY_MAX_SYMBOLS`). Order IDs left
/// unmatched, or every order ID when `query` is `None`, are looked up with
/// `order_side`, at most `US_SIDE_DETAIL_MAX_LOOKUPS` of them and
/// `US_SIDE_DETAIL_CONCURRENCY` at a time. Nothing is queried when every fill
/// has a side; a failed first order query falls back to an empty map, while a
/// failed follow-up query or lookup only leaves those orders unresolved, so
/// the fills are still returned.
async fn resolve_fill_sides<Q, QFut, QErr, D, DFut, DErr>(
    executions: &[Execution],
    query: Option<FillSideQuery>,
    query_orders: Q,
    order_side: D,
) -> HashMap<String, OrderSide>
where
    Q: Fn(FillSideQuery) -> QFut,
    QFut: Future<Output = Result<UsPages<serde_json::Value>, QErr>>,
    QErr: LogSafe,
    D: Fn(String) -> DFut,
    DFut: Future<Output = Result<Option<OrderSide>, DErr>>,
    DErr: LogSafe,
{
    let mut symbol_of: HashMap<&str, &str> = HashMap::new();
    let unmatched: Vec<&str> = executions
        .iter()
        .filter(|e| e.side == OrderSide::Unknown)
        .filter(|e| {
            symbol_of
                .insert(e.order_id.as_str(), e.symbol.as_str())
                .is_none()
        })
        .map(|e| e.order_id.as_str())
        .collect();
    if unmatched.is_empty() {
        return HashMap::new();
    }

    let mut sides = HashMap::new();
    if let Some(query) = query {
        let pages = match query_orders(query.clone()).await {
            Ok(pages) => pages,
            Err(err) => {
                tracing::warn!(
                    error = %err.log_safe(),
                    "US order query for fill sides failed; leaving sides unresolved"
                );
                return HashMap::new();
            }
        };
        sides = us_align::order_sides(&pages.items);
        if pages.truncated {
            let symbols: Vec<String> = if query.symbols.is_empty() {
                unmatched
                    .iter()
                    .filter(|id| !sides.contains_key(**id))
                    .filter_map(|id| symbol_of.get(id).copied())
                    .filter(|symbol| !symbol.is_empty())
                    .collect::<BTreeSet<&str>>()
                    .into_iter()
                    .take(US_SIDE_QUERY_MAX_SYMBOLS)
                    .map(str::to_string)
                    .collect()
            } else {
                Vec::new()
            };
            tracing::warn!(
                orders = pages.items.len(),
                retry_symbols = symbols.len(),
                "US order query for fill sides stopped at the page cap"
            );
            if !symbols.is_empty() {
                match query_orders(FillSideQuery { symbols, ..query }).await {
                    Ok(pages) => {
                        if pages.truncated {
                            tracing::warn!(
                                orders = pages.items.len(),
                                truncated = true,
                                "symbol-filtered US order query for fill sides stopped at the page cap"
                            );
                        }
                        sides.extend(us_align::order_sides(&pages.items));
                    }
                    Err(err) => tracing::warn!(
                        error = %err.log_safe(),
                        "symbol-filtered US order query for fill sides failed"
                    ),
                }
            }
        }
    }

    let missing: Vec<String> = unmatched
        .into_iter()
        .filter(|id| !sides.contains_key(*id))
        .map(str::to_string)
        .collect();
    if missing.len() > US_SIDE_DETAIL_MAX_LOOKUPS {
        tracing::warn!(
            unmatched = missing.len(),
            looked_up = US_SIDE_DETAIL_MAX_LOOKUPS,
            "too many fills without a matching US order; the rest stay unresolved"
        );
    }
    let order_side = &order_side;
    let lookups: Vec<(String, Result<Option<OrderSide>, DErr>)> =
        stream::iter(missing.into_iter().take(US_SIDE_DETAIL_MAX_LOOKUPS))
            .map(|id| async move {
                let side = order_side(id.clone()).await;
                (id, side)
            })
            .buffer_unordered(US_SIDE_DETAIL_CONCURRENCY)
            .collect()
            .await;
    for (id, side) in lookups {
        match side {
            Ok(Some(side)) => {
                sides.insert(id, side);
            }
            Ok(None) => {}
            Err(err) => tracing::warn!(
                order_id = %id,
                error = %err.log_safe(),
                "US order detail lookup for a fill side failed"
            ),
        }
    }
    sides
}

/// Every fill from v3 `/trade/execution/all`, which filters by execution time
/// and caps each page at 1000 records; walk `page` until `has_more` is false.
async fn v3_all_executions(
    ctx: &TradeContext,
    start: time::OffsetDateTime,
    end: time::OffsetDateTime,
    symbol: Option<String>,
) -> Result<Vec<Execution>, McpError> {
    let mut executions: Vec<Execution> = Vec::new();
    for page in 1..=1000u64 {
        let mut exec_opts = longbridge::trade::GetAllExecutionsOptions::new()
            .start_at(start)
            .end_at(end)
            .page(page);
        if let Some(ref symbol) = symbol {
            exec_opts = exec_opts.symbol(symbol.clone());
        }
        let resp = ctx
            .all_executions(exec_opts)
            .await
            .map_err(Error::longbridge)?;
        if resp.trades.is_empty() {
            break;
        }
        executions.extend(resp.trades);
        if !resp.has_more {
            break;
        }
    }
    Ok(executions)
}

/// Render fills as the tool's top-level array, with `side` set to
/// `side(fill)`.
fn executions_json<F>(executions: &[Execution], side: F) -> serde_json::Value
where
    F: Fn(&Execution) -> String,
{
    let result: Vec<serde_json::Value> = executions
        .iter()
        .map(|e| {
            let mut v = serde_json::to_value(e).unwrap_or_default();
            if let serde_json::Value::Object(ref mut map) = v {
                map.insert("side".to_string(), serde_json::Value::String(side(e)));
            }
            v
        })
        .collect();
    // Execution prices/amounts come padded to a fixed decimal width; strip
    // trailing zeros (lossless).
    let mut value = serde_json::Value::Array(result);
    strip_trailing_zeros(&mut value);
    value
}

/// US fills as the tool's top-level array: each fill's own side, else its
/// order's side from `order_sides`, else `unresolved` (the value the AP tool
/// renders for an unknown side).
fn us_executions_json(
    executions: &[Execution],
    order_sides: &HashMap<String, OrderSide>,
    unresolved: &str,
) -> serde_json::Value {
    executions_json(executions, |e| {
        let side = match e.side {
            OrderSide::Unknown => order_sides.get(&e.order_id).copied(),
            side => Some(side),
        };
        side.map_or_else(|| unresolved.to_string(), |side| format!("{side:?}"))
    })
}

pub async fn cash_flow(
    mctx: &crate::tools::McpContext,
    p: CashFlowParam,
) -> Result<CallToolResult, McpError> {
    let start = parse::parse_rfc3339(&p.start_time)?;
    let end = parse::parse_rfc3339_end(&p.end_time)?;
    let (ctx, _) = TradeContext::new(mctx.create_config());
    if mctx.dc_region().await == DcRegion::Us {
        // The AP cash-flow endpoint is not deployed in the US data center (it
        // fails with `code 12`); US accounts are served by the paged US
        // transaction history instead.
        let pages = collect_us_pages(US_TRANSACTION_PAGE_SIZE, US_TRANSACTION_MAX_PAGES, |page| {
            let mut opts = GetUSTransactionHistoryOptions::new(start, end);
            opts.page = page;
            opts.size = US_TRANSACTION_PAGE_SIZE;
            let ctx = &ctx;
            async move { ctx.us_transaction_history(opts).await.map(|r| r.items) }
        })
        .await
        .map_err(Error::longbridge)?;
        // AP returns a bare array with no room for a truncation flag; the
        // record cap (newest first) is documented in the tool description.
        if pages.truncated {
            tracing::info!(
                records = pages.items.len(),
                "US cash_flow stopped at the page cap"
            );
        }
        // Amounts keep their upstream decimals, as AP's `balance` does.
        return tool_json(&us_align::cash_flow(&pages.items));
    }
    let opts = longbridge::trade::GetCashFlowOptions::new(start, end);
    let result = ctx.cash_flow(opts).await.map_err(Error::longbridge)?;
    tool_json(&result)
}

/// Page size requested from the US transaction history.
const US_TRANSACTION_PAGE_SIZE: i32 = 100;

/// Most US transaction-history pages `cash_flow` walks before it stops and
/// reports the result as truncated.
const US_TRANSACTION_MAX_PAGES: i32 = 20;

/// Records collected from a paged US endpoint that returns no total count.
#[derive(Debug)]
struct UsPages<T> {
    /// Every record fetched, in page order.
    items: Vec<T>,
    /// True when the page cap was reached while the last page was still full,
    /// so more records may exist.
    truncated: bool,
}

/// Walk a paged US endpoint from page 1 until a page comes back shorter than
/// `size` (the API's only end-of-data signal), or `max_pages` pages have been
/// fetched.
async fn collect_us_pages<T, E, F, Fut>(
    size: i32,
    max_pages: i32,
    mut fetch: F,
) -> Result<UsPages<T>, E>
where
    F: FnMut(i32) -> Fut,
    Fut: Future<Output = Result<Vec<T>, E>>,
{
    let full_page = usize::try_from(size).unwrap_or(0);
    let mut items = Vec::new();
    for page in 1..=max_pages {
        let batch = fetch(page).await?;
        let last = batch.len() < full_page || batch.is_empty();
        items.extend(batch);
        if last {
            return Ok(UsPages {
                items,
                truncated: false,
            });
        }
    }
    Ok(UsPages {
        items,
        truncated: true,
    })
}

/// Parse a decimal-valued attached-order field, naming the field in the error
/// instead of leaving the caller with a bare parse failure.
fn attached_decimal(field: &str, value: &str) -> Result<longbridge::Decimal, McpError> {
    use longbridge::Decimal;
    use std::str::FromStr;

    Decimal::from_str(value)
        .map_err(|e| McpError::invalid_params(format!("invalid {field}: {e}"), None))
}

/// Parse an ID- or timestamp-valued attached-order field.
fn attached_i64(field: &str, value: &str) -> Result<i64, McpError> {
    value
        .parse::<i64>()
        .map_err(|e| McpError::invalid_params(format!("invalid {field}: {e}"), None))
}

/// Parse an enum-valued attached-order field (time-in-force, order type,
/// outside-RTH).
fn attached_enum<T>(field: &str, value: &str) -> Result<T, McpError>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    value
        .parse::<T>()
        .map_err(|e| McpError::invalid_params(format!("invalid {field}: {e}"), None))
}

/// The attached take-profit / stop-loss leg of a new order.
///
/// `attached_order_type` is what turns the feature on, so it arrives
/// separately: every other field is optional.
fn attached_submit_params(
    p: &SubmitOrderParam,
    attached_order_type: &str,
) -> Result<longbridge::trade::SubmitAttachedParams, McpError> {
    use longbridge::trade::{
        AttachedOrderType, OrderType, OutsideRTH, SubmitAttachedParams, TimeInForceType,
    };

    let mut ap = SubmitAttachedParams::new(attached_enum::<AttachedOrderType>(
        "attached_order_type",
        attached_order_type,
    )?);
    if let Some(ref v) = p.attached_profit_taker_price {
        ap = ap.profit_taker_price(attached_decimal("attached_profit_taker_price", v)?);
    }
    if let Some(ref v) = p.attached_stop_loss_price {
        ap = ap.stop_loss_price(attached_decimal("attached_stop_loss_price", v)?);
    }
    if let Some(ref v) = p.attached_profit_taker_submit_price {
        ap = ap
            .profit_taker_submit_price(attached_decimal("attached_profit_taker_submit_price", v)?);
    }
    if let Some(ref v) = p.attached_stop_loss_submit_price {
        ap = ap.stop_loss_submit_price(attached_decimal("attached_stop_loss_submit_price", v)?);
    }
    if let Some(ref v) = p.attached_time_in_force {
        ap = ap.time_in_force(attached_enum::<TimeInForceType>(
            "attached_time_in_force",
            v,
        )?);
    }
    if let Some(ref v) = p.attached_expire_time {
        ap = ap.expire_time(attached_i64("attached_expire_time", v)?);
    }
    if let Some(ref v) = p.attached_activate_order_type {
        ap = ap.activate_order_type(attached_enum::<OrderType>(
            "attached_activate_order_type",
            v,
        )?);
    }
    if let Some(ref v) = p.attached_outside_rth {
        ap = ap.activate_rth(attached_enum::<OutsideRTH>("attached_outside_rth", v)?);
    }
    Ok(ap)
}

/// The attached-leg changes of a replace.
///
/// A bare `attached_cancel_all` carries no type, and the API takes the type as
/// a required field, so `Unknown` stands for "no particular leg type" there.
fn attached_replace_params(
    p: &ReplaceOrderParam,
) -> Result<longbridge::trade::ReplaceAttachedParams, McpError> {
    use longbridge::trade::{
        AttachedOrderType, OrderType, OutsideRTH, ReplaceAttachedParams, TimeInForceType,
    };

    let attached_order_type = match p.attached_order_type.as_deref() {
        Some(v) => attached_enum::<AttachedOrderType>("attached_order_type", v)?,
        None => AttachedOrderType::Unknown,
    };
    let mut ap = ReplaceAttachedParams::new(attached_order_type);
    if p.attached_cancel_all == Some(true) {
        ap = ap.cancel_all_attached();
    }
    if let Some(ref v) = p.attached_profit_taker_id {
        ap = ap.profit_taker_id(attached_i64("attached_profit_taker_id", v)?);
    }
    if let Some(ref v) = p.attached_stop_loss_id {
        ap = ap.stop_loss_id(attached_i64("attached_stop_loss_id", v)?);
    }
    if let Some(ref v) = p.attached_profit_taker_price {
        ap = ap.profit_taker_price(attached_decimal("attached_profit_taker_price", v)?);
    }
    if let Some(ref v) = p.attached_stop_loss_price {
        ap = ap.stop_loss_price(attached_decimal("attached_stop_loss_price", v)?);
    }
    if let Some(ref v) = p.attached_profit_taker_submit_price {
        ap = ap
            .profit_taker_submit_price(attached_decimal("attached_profit_taker_submit_price", v)?);
    }
    if let Some(ref v) = p.attached_stop_loss_submit_price {
        ap = ap.stop_loss_submit_price(attached_decimal("attached_stop_loss_submit_price", v)?);
    }
    if let Some(ref v) = p.attached_time_in_force {
        ap = ap.time_in_force(attached_enum::<TimeInForceType>(
            "attached_time_in_force",
            v,
        )?);
    }
    if let Some(ref v) = p.attached_expire_time {
        ap = ap.expire_time(attached_i64("attached_expire_time", v)?);
    }
    if let Some(ref v) = p.attached_activate_order_type {
        ap = ap.activate_order_type(attached_enum::<OrderType>(
            "attached_activate_order_type",
            v,
        )?);
    }
    if let Some(ref v) = p.attached_outside_rth {
        ap = ap.activate_rth(attached_enum::<OutsideRTH>("attached_outside_rth", v)?);
    }
    if let Some(ref v) = p.attached_main_id {
        ap = ap.main_id(attached_i64("attached_main_id", v)?);
    }
    if let Some(ref v) = p.attached_quantity {
        ap = ap.quantity(attached_decimal("attached_quantity", v)?);
    }
    if let Some(ref v) = p.attached_market_price {
        ap = ap.market_price(attached_decimal("attached_market_price", v)?);
    }
    Ok(ap)
}

/// The attached-order clause of a `submit_order` preview, or `null` for a plain
/// order: a preview is what the user confirms, so it has to show the protective
/// legs about to be placed alongside the order.
fn attached_submit_preview(p: &SubmitOrderParam) -> serde_json::Value {
    let Some(ref attached_order_type) = p.attached_order_type else {
        return serde_json::Value::Null;
    };
    serde_json::json!({
        "attached_order_type": attached_order_type,
        "profit_taker_price": p.attached_profit_taker_price,
        "stop_loss_price": p.attached_stop_loss_price,
        "profit_taker_submit_price": p.attached_profit_taker_submit_price,
        "stop_loss_submit_price": p.attached_stop_loss_submit_price,
        "time_in_force": p.attached_time_in_force,
        "expire_time": p.attached_expire_time,
        "activate_order_type": p.attached_activate_order_type,
        "outside_rth": p.attached_outside_rth,
    })
}

/// The attached-order clause of a `replace_order` preview, or `null` when the
/// replace leaves the attached legs alone.
fn attached_replace_preview(p: &ReplaceOrderParam) -> serde_json::Value {
    if !p.has_attached_change() {
        return serde_json::Value::Null;
    }
    serde_json::json!({
        "cancel_all": p.attached_cancel_all,
        "attached_order_type": p.attached_order_type,
        "profit_taker_id": p.attached_profit_taker_id,
        "stop_loss_id": p.attached_stop_loss_id,
        "profit_taker_price": p.attached_profit_taker_price,
        "stop_loss_price": p.attached_stop_loss_price,
        "profit_taker_submit_price": p.attached_profit_taker_submit_price,
        "stop_loss_submit_price": p.attached_stop_loss_submit_price,
        "time_in_force": p.attached_time_in_force,
        "expire_time": p.attached_expire_time,
        "activate_order_type": p.attached_activate_order_type,
        "outside_rth": p.attached_outside_rth,
        "main_id": p.attached_main_id,
        "quantity": p.attached_quantity,
        "market_price": p.attached_market_price,
    })
}

/// What a `replace_order` confirmation code covers.
fn replace_scope(p: &ReplaceOrderParam) -> dry_run::Scope {
    let mut scope =
        dry_run::Scope::replace(&p.order_id, &p.quantity, p.price.as_deref().unwrap_or(""));
    // Cancelling or repricing the protective legs changes what the user is
    // agreeing to, so a code confirmed for one set of legs must not apply to
    // another.
    // Any explicit value is sent (it marks the request as an attached-leg
    // change), so any explicit value is part of what was approved.
    if let Some(cancel_all) = p.attached_cancel_all {
        scope = scope.and("cancel_attached", if cancel_all { "true" } else { "false" });
    }
    scope = with_present(
        scope,
        &[
            ("trigger", &p.trigger_price),
            ("offset", &p.limit_offset),
            ("trail_amount", &p.trailing_amount),
            ("trail_percent", &p.trailing_percent),
            ("delayed", &p.delayed_until),
            ("attached", &p.attached_order_type),
            ("tp_id", &p.attached_profit_taker_id),
            ("sl_id", &p.attached_stop_loss_id),
            ("tp", &p.attached_profit_taker_price),
            ("sl", &p.attached_stop_loss_price),
            ("tp_limit", &p.attached_profit_taker_submit_price),
            ("sl_limit", &p.attached_stop_loss_submit_price),
            ("leg_tif", &p.attached_time_in_force),
            ("leg_expire", &p.attached_expire_time),
            ("leg_type", &p.attached_activate_order_type),
            ("leg_rth", &p.attached_outside_rth),
            ("main_id", &p.attached_main_id),
            ("leg_qty", &p.attached_quantity),
            ("leg_market_price", &p.attached_market_price),
        ],
    );
    scope
}

/// What a `submit_order` confirmation code covers.
fn submit_scope(p: &SubmitOrderParam) -> dry_run::Scope {
    let mut scope = dry_run::Scope::order(
        &p.side,
        &p.symbol,
        &p.submitted_quantity,
        p.submitted_price.as_deref().unwrap_or(""),
    );
    // Every field that changes what is traded is part of what the user
    // approves. `remark` (a note) and `client_request_id` (a caller-made
    // idempotency key, often generated only on the execute call) change
    // nothing traded and are left out, so adding them later is not a false
    // rejection: a code
    // confirmed for an LO Day order must not place an MO, a GTC, or one with
    // another trigger or trail.
    scope = scope
        .and("type", &p.order_type)
        .and("tif", &p.time_in_force);
    scope = with_present(
        scope,
        &[
            ("trigger", &p.trigger_price),
            ("offset", &p.limit_offset),
            ("trail_amount", &p.trailing_amount),
            ("trail_percent", &p.trailing_percent),
            ("expire", &p.expire_date),
            ("rth", &p.outside_rth),
            ("delayed", &p.delayed_until),
        ],
    );
    // The protective legs are part of the order the user approves: a code
    // confirmed for one take-profit/stop-loss pair must not place another.
    if let Some(ref v) = p.attached_order_type {
        scope = scope.and("attached", v);
        scope = with_present(
            scope,
            &[
                ("tp", &p.attached_profit_taker_price),
                ("sl", &p.attached_stop_loss_price),
                ("tp_limit", &p.attached_profit_taker_submit_price),
                ("sl_limit", &p.attached_stop_loss_submit_price),
                ("leg_tif", &p.attached_time_in_force),
                ("leg_expire", &p.attached_expire_time),
                ("leg_type", &p.attached_activate_order_type),
                ("leg_rth", &p.attached_outside_rth),
            ],
        );
    }
    scope
}

/// Add a clause to `scope` for each field that is set, so a confirmation code
/// covers every value the preview showed.
fn with_present(mut scope: dry_run::Scope, fields: &[(&str, &Option<String>)]) -> dry_run::Scope {
    for (label, value) in fields {
        if let Some(value) = value {
            scope = scope.and(label, value);
        }
    }
    scope
}

/// Order types `submit_order` accepts, as the SDK spells them, most used
/// first: the published `enum` of every full `order_type`.
pub const ORDER_TYPE_VALUES: &[&str] = &[
    "LO", "MO", "ELO", "AO", "ALO", "ODD", "LIT", "MIT", "TSLPAMT", "TSLPPCT", "TSMAMT", "TSMPCT",
    "SLO",
];

/// Order sides, as the SDK spells them.
pub const SIDE_VALUES: &[&str] = &["Buy", "Sell"];

/// Time-in-force values, as the SDK spells them.
pub const TIME_IN_FORCE_VALUES: &[&str] = &["Day", "GTC", "GTD"];

/// `outside_rth` values, as the SDK spells them.
pub const OUTSIDE_RTH_VALUES: &[&str] = &["RTH_ONLY", "ANY_TIME", "OVERNIGHT", "OPTION_PRE_MARKET"];

/// Attached take-profit / stop-loss leg types, as the SDK spells them.
pub const ATTACHED_ORDER_TYPE_VALUES: &[&str] = &["BRACKET", "STOP_LOSS", "PROFIT_TAKER"];

/// Order types a triggered attached leg is submitted as: a limit or a market
/// order.
pub const ATTACHED_ACTIVATE_ORDER_TYPE_VALUES: &[&str] = &["LO", "MO"];

/// Multi-leg option strategies, as the SDK spells them.
pub const MULTI_LEG_STRATEGY_VALUES: &[&str] = &[
    "VerticalCallSpread",
    "VerticalPutSpread",
    "CoveredCall",
    "CoveredPut",
    "Straddle",
    "Strangle",
    "Collar",
    "CalendarCallSpread",
    "CalendarPutSpread",
];

/// Order types a multi-leg order can be placed as.
pub const MULTI_LEG_ORDER_TYPE_VALUES: &[&str] = &["LO", "MO"];

/// Order types a time-condition (`delayed_until`) order can take on
/// `submit_order`, by the symbol's market: LO / MO / LIT / MIT for US and
/// Singapore, plus ELO in Hong Kong. Other markets (crypto) take LO / MO.
fn delayed_order_types(symbol: &str) -> &'static [&'static str] {
    match symbol_market(symbol).as_deref() {
        Some("HK") => &["LO", "ELO", "MO", "LIT", "MIT"],
        Some("US" | "SG") => &["LO", "MO", "LIT", "MIT"],
        _ => &["LO", "MO"],
    }
}

/// The market suffix of `symbol` (`700.HK` → `HK`), upper-cased.
fn symbol_market(symbol: &str) -> Option<String> {
    symbol
        .trim()
        .rsplit_once('.')
        .map(|(_, market)| market.to_ascii_uppercase())
}

/// `at` in the exchange time of `symbol`'s market (New York for US,
/// UTC+8 for Hong Kong, Singapore and mainland China), so the preview shows
/// the clock the user set the order by, beside the UTC time.
fn exchange_time(at: time::OffsetDateTime, symbol: &str) -> Option<String> {
    use time_tz::OffsetDateTimeExt;
    let local = match symbol_market(symbol).as_deref()? {
        "US" => at.to_timezone(time_tz::timezones::db::america::NEW_YORK),
        "HK" | "SG" | "SH" | "SZ" | "CN" => at.to_offset(time::macros::offset!(+8)),
        _ => return None,
    };
    local
        .format(&time::format_description::well_known::Rfc3339)
        .ok()
}

/// The price fields a replace of an order of `order_type` must carry when it
/// changes `delayed_until`, that this request leaves out. Upstream rejects
/// the replace otherwise with 602001 ("price and quantity should not be
/// empty" for LO, "quantity and trigger price should not be empty" for MIT;
/// checked on HK and US accounts). A market order needs neither.
fn delayed_replace_missing(
    order_type: &str,
    has_price: bool,
    has_trigger: bool,
) -> Vec<&'static str> {
    let (price, trigger) = match order_type.to_ascii_uppercase().as_str() {
        "LO" | "ELO" | "ALO" | "ODD" | "SLO" => (true, false),
        "MIT" => (false, true),
        "LIT" => (true, true),
        _ => (false, false),
    };
    let mut missing = Vec::new();
    if price && !has_price {
        missing.push("price");
    }
    if trigger && !has_trigger {
        missing.push("trigger_price");
    }
    missing
}

/// A `delayed_until` that means "no time condition" in the OpenAPI: `0` on
/// submit, and `0` ("keep the current one") on replace.
fn is_delayed_none(raw: &str) -> bool {
    raw.trim() == "0"
}

/// The OpenAPI's `1` on replace: clear the time condition, as `"clear"` does.
fn is_delayed_clear(raw: &str) -> bool {
    let raw = raw.trim();
    raw.eq_ignore_ascii_case(DELAYED_CLEAR) || raw == "1"
}

/// How far ahead a time-condition order can be scheduled.
const DELAYED_MAX_AHEAD: time::Duration = time::Duration::days(90);

/// The `replace_order` value that turns a time-condition order back into a
/// regular one.
const DELAYED_CLEAR: &str = "clear";

/// Parse a `delayed_until` argument: Unix seconds, or an RFC3339 datetime with
/// an offset. The time must be in the future and at most 90 days ahead, the
/// same bounds upstream enforces, so a dry run reports what execute would.
fn parse_delayed_until(raw: &str) -> Result<time::OffsetDateTime, McpError> {
    let raw = raw.trim();
    let at = if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
        let secs = raw.parse::<i64>().map_err(|e| {
            McpError::invalid_params(format!("invalid delayed_until '{raw}': {e}"), None)
        })?;
        time::OffsetDateTime::from_unix_timestamp(secs).map_err(|e| {
            McpError::invalid_params(format!("invalid delayed_until '{raw}': {e}"), None)
        })?
    } else {
        time::OffsetDateTime::parse(raw, &time::format_description::well_known::Rfc3339).map_err(
            |_| {
                McpError::invalid_params(
                    format!(
                        "invalid delayed_until '{raw}': expected Unix seconds or an RFC3339 \
                         datetime with an offset, e.g. 2026-12-16T09:30:00+08:00"
                    ),
                    None,
                )
            },
        )?
    };
    let now = time::OffsetDateTime::now_utc();
    if at <= now {
        return Err(McpError::invalid_params(
            format!("delayed_until {} is not in the future", rfc3339_utc(at)),
            None,
        ));
    }
    if at > now + DELAYED_MAX_AHEAD {
        return Err(McpError::invalid_params(
            format!(
                "delayed_until {} is more than 90 days ahead",
                rfc3339_utc(at)
            ),
            None,
        ));
    }
    Ok(at)
}

/// `at` as an RFC3339 string in UTC, the form previews and confirmation codes
/// use, so `1767225600` and `2026-01-01T08:00:00+08:00` approve the same order.
fn rfc3339_utc(at: time::OffsetDateTime) -> String {
    at.to_offset(time::UtcOffset::UTC)
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| at.unix_timestamp().to_string())
}

/// The canonical spelling of `value` among `choices`, by the same loose
/// match the argument normalizer uses (`enum_args::loose_key`); an unknown
/// value lists the choices.
fn canonical_choice(field: &str, value: &str, choices: &[&str]) -> Result<String, McpError> {
    let wanted = loose_key(value);
    choices
        .iter()
        .find(|c| loose_key(c) == wanted)
        .map(|c| (*c).to_string())
        .ok_or_else(|| {
            McpError::invalid_params(
                format!(
                    "invalid {field}: '{value}', expected one of: {}",
                    choices.join(", ")
                ),
                None,
            )
        })
}

/// Fields an order type cannot be placed without, per the `order_type` docs.
/// Checked before the dry run so a preview the user confirms is one the
/// exchange can accept, rather than failing only on execute.
fn missing_order_fields(p: &SubmitOrderParam) -> Vec<&'static str> {
    let order_type = p.order_type.trim().to_uppercase();
    let mut required: Vec<(&'static str, bool)> = Vec::new();
    if matches!(
        order_type.as_str(),
        "LO" | "ELO" | "ALO" | "ODD" | "LIT" | "SLO"
    ) {
        required.push(("submitted_price", p.submitted_price.is_some()));
    }
    if matches!(order_type.as_str(), "LIT" | "MIT") {
        required.push(("trigger_price", p.trigger_price.is_some()));
    }
    if order_type == "TSLPAMT" {
        required.push(("trailing_amount", p.trailing_amount.is_some()));
    }
    if order_type == "TSLPPCT" {
        required.push(("trailing_percent", p.trailing_percent.is_some()));
    }
    if matches!(order_type.as_str(), "TSLPAMT" | "TSLPPCT") {
        required.push(("limit_offset", p.limit_offset.is_some()));
    }
    if p.time_in_force.trim().eq_ignore_ascii_case("GTD") {
        required.push(("expire_date", p.expire_date.is_some()));
    }
    required
        .into_iter()
        .filter(|(_, present)| !present)
        .map(|(field, _)| field)
        .collect()
}

/// Validate a `submit_order` request and build what is sent upstream.
///
/// Normalizes `p` in place (enum spellings, the time condition as RFC3339
/// UTC) so the preview and the confirmation scope show what is sent, and
/// returns the SDK options with the parsed `delayed_until`.
fn submit_options(
    p: &mut SubmitOrderParam,
) -> Result<
    (
        longbridge::trade::SubmitOrderOptions,
        Option<time::OffsetDateTime>,
    ),
    McpError,
> {
    use longbridge::Decimal;
    use longbridge::trade::{
        OrderSide, OrderType, OutsideRTH, SubmitOrderOptions, TimeInForceType,
    };
    use std::str::FromStr;

    // Normalize the enum spellings up front ("buy" → "Buy", "lo" → "LO") so
    // the preview, the confirmation scope and the order all use one form.
    p.order_type = canonical_choice("order_type", &p.order_type, ORDER_TYPE_VALUES)?;
    p.side = canonical_choice("side", &p.side, SIDE_VALUES)?;
    p.time_in_force = canonical_choice("time_in_force", &p.time_in_force, TIME_IN_FORCE_VALUES)?;
    if let Some(rth) = p.outside_rth.take() {
        p.outside_rth = Some(canonical_choice("outside_rth", &rth, OUTSIDE_RTH_VALUES)?);
    }
    let order_type = p
        .order_type
        .parse::<OrderType>()
        .map_err(|e| McpError::invalid_params(format!("invalid order_type: {e}"), None))?;
    let side = p
        .side
        .parse::<OrderSide>()
        .map_err(|e| McpError::invalid_params(format!("invalid side: {e}"), None))?;
    let quantity = Decimal::from_str(&p.submitted_quantity)
        .map_err(|e| McpError::invalid_params(format!("invalid quantity: {e}"), None))?;
    let tif = p
        .time_in_force
        .parse::<TimeInForceType>()
        .map_err(|e| McpError::invalid_params(format!("invalid time_in_force: {e}"), None))?;

    let delayed_until = match p.delayed_until.take() {
        Some(raw) if !is_delayed_none(&raw) => {
            let allowed = delayed_order_types(&p.symbol);
            if !allowed.contains(&p.order_type.as_str()) {
                return Err(McpError::invalid_params(
                    format!(
                        "a {} order on {} cannot be a time-condition order; delayed_until \
                         supports {} there",
                        p.order_type,
                        p.symbol,
                        allowed.join(", ")
                    ),
                    None,
                ));
            }
            let at = parse_delayed_until(&raw)?;
            p.delayed_until = Some(rfc3339_utc(at));
            Some(at)
        }
        _ => None,
    };

    let missing = missing_order_fields(p);
    if !missing.is_empty() {
        return Err(McpError::invalid_params(
            format!(
                "{} {} order requires {}",
                p.order_type,
                p.time_in_force,
                missing.join(", ")
            ),
            None,
        ));
    }

    let mut opts = SubmitOrderOptions::new(p.symbol.clone(), order_type, side, quantity, tif);

    if let Some(ref price) = p.submitted_price {
        opts = opts.submitted_price(Decimal::from_str(price).map_err(|e| {
            McpError::invalid_params(format!("invalid submitted_price: {e}"), None)
        })?);
    }
    if let Some(ref price) = p.trigger_price {
        opts =
            opts.trigger_price(Decimal::from_str(price).map_err(|e| {
                McpError::invalid_params(format!("invalid trigger_price: {e}"), None)
            })?);
    }
    if let Some(ref v) = p.limit_offset {
        opts =
            opts.limit_offset(Decimal::from_str(v).map_err(|e| {
                McpError::invalid_params(format!("invalid limit_offset: {e}"), None)
            })?);
    }
    if let Some(ref v) = p.trailing_amount {
        opts = opts.trailing_amount(Decimal::from_str(v).map_err(|e| {
            McpError::invalid_params(format!("invalid trailing_amount: {e}"), None)
        })?);
    }
    if let Some(ref v) = p.trailing_percent {
        opts = opts.trailing_percent(Decimal::from_str(v).map_err(|e| {
            McpError::invalid_params(format!("invalid trailing_percent: {e}"), None)
        })?);
    }
    if let Some(ref date) = p.expire_date {
        opts = opts.expire_date(parse::parse_date(date)?);
    }
    if let Some(ref rth) = p.outside_rth {
        opts = opts
            .outside_rth(rth.parse::<OutsideRTH>().map_err(|e| {
                McpError::invalid_params(format!("invalid outside_rth: {e}"), None)
            })?);
    }
    if let Some(ref v) = p.remark {
        opts = opts.remark(v.clone());
    }
    if let Some(ref v) = p.client_request_id {
        opts = opts.client_request_id(v.clone());
    }
    if let Some(ref v) = p.attached_order_type {
        opts = opts.attached_params(attached_submit_params(p, v)?);
    }
    if let Some(at) = delayed_until {
        opts = opts.delayed_until(at);
    }
    Ok((opts, delayed_until))
}

pub async fn submit_order(
    mctx: &crate::tools::McpContext,
    confirm: &Confirmer,
    p: SubmitOrderParam,
) -> Result<CallToolResult, McpError> {
    let mut p = p;
    let (opts, delayed_until) = submit_options(&mut p)?;

    let scope = submit_scope(&p);
    // Two-step by design: nothing is placed until the user (through the
    // client) or a quoted confirmation code approves this exact order.
    let preview = serde_json::json!({
        "action": "submit_order",
        "symbol": p.symbol,
        "side": p.side,
        "order_type": p.order_type,
        "quantity": p.submitted_quantity,
        "time_in_force": p.time_in_force,
        "price": p.submitted_price,
        "trigger_price": p.trigger_price,
        "limit_offset": p.limit_offset,
        "trailing_amount": p.trailing_amount,
        "trailing_percent": p.trailing_percent,
        "expire_date": p.expire_date,
        "outside_rth": p.outside_rth,
        "delayed_until": p.delayed_until,
        "delayed_until_exchange_time": delayed_until.and_then(|at| exchange_time(at, &p.symbol)),
        "remark": p.remark,
        "client_request_id": p.client_request_id,
        "attached": attached_submit_preview(&p),
    });
    if let Decision::Respond(r) = confirm
        .confirm(&scope, p.execute.as_deref(), preview)
        .await?
    {
        return Ok(r);
    }

    let (ctx, _) = TradeContext::new(mctx.create_config());
    let result = ctx.submit_order(opts).await.map_err(Error::longbridge)?;
    // Same envelope as the dry run so both outcomes validate against
    // `output::SubmitOrderResult`, and `dry_run` alone tells them apart.
    tool_json(&serde_json::json!({
        "dry_run": false,
        "order_id": result.order_id,
    }))
}

/// Submit a multi-leg option combination order (vertical spreads, straddles,
/// strangles, collars, covered calls/puts). Every leg is submitted together as
/// a single strategy order and fills or rests as one.
pub async fn submit_multileg_order(
    mctx: &crate::tools::McpContext,
    confirm: &Confirmer,
    p: SubmitMultiLegOrderParam,
) -> Result<CallToolResult, McpError> {
    use longbridge::Decimal;
    use longbridge::trade::{
        MultiLegStrategy, OrderSide, OrderType, SubmitMultiLegOrderLeg, SubmitMultiLegOrderOptions,
    };
    use std::str::FromStr;

    if p.legs.is_empty() {
        return Err(McpError::invalid_params(
            "legs must not be empty: a multi-leg order needs at least one leg",
            None,
        ));
    }

    let strategy = p
        .strategy
        .parse::<MultiLegStrategy>()
        .map_err(|e| McpError::invalid_params(format!("invalid strategy: {e}"), None))?;
    let side = p
        .side
        .parse::<OrderSide>()
        .map_err(|e| McpError::invalid_params(format!("invalid side: {e}"), None))?;
    let order_type = p
        .order_type
        .parse::<OrderType>()
        .map_err(|e| McpError::invalid_params(format!("invalid order_type: {e}"), None))?;
    let quantity = Decimal::from_str(&p.submitted_quantity)
        .map_err(|e| McpError::invalid_params(format!("invalid submitted_quantity: {e}"), None))?;
    let mut p = p;
    let delayed_until = match p.delayed_until.take() {
        Some(raw) if !is_delayed_none(&raw) => {
            let at = parse_delayed_until(&raw)?;
            p.delayed_until = Some(rfc3339_utc(at));
            Some(at)
        }
        _ => None,
    };

    // The strategy, order type and every leg (symbol and ratio, in order) are
    // part of what the user approves: a code confirmed for one spread must not
    // place another. `remark` and `client_request_id` change nothing traded.
    let mut scope = dry_run::Scope::order(
        &p.side,
        &p.strategy,
        &p.submitted_quantity,
        p.submitted_price.as_deref().unwrap_or(""),
    )
    .and("type", &p.order_type);
    for leg in &p.legs {
        scope = scope.and("leg", &format!("{} x{}", leg.symbol, leg.ratio_quantity));
    }
    if let Some(ref v) = p.delayed_until {
        scope = scope.and("delayed", v);
    }
    let preview = serde_json::json!({
        "action": "submit_multileg_order",
        "strategy": p.strategy,
        "side": p.side,
        "order_type": p.order_type,
        "quantity": p.submitted_quantity,
        "price": p.submitted_price,
        "legs": p.legs.iter().map(|leg| serde_json::json!({
            "symbol": leg.symbol,
            "ratio_quantity": leg.ratio_quantity,
        })).collect::<Vec<_>>(),
        "delayed_until": p.delayed_until,
        "delayed_until_exchange_time": delayed_until
            .and_then(|at| p.legs.first().and_then(|leg| exchange_time(at, &leg.symbol))),
        "remark": p.remark,
        "client_request_id": p.client_request_id,
    });
    let execute = p.execute.clone();

    let legs = p
        .legs
        .into_iter()
        .map(|leg| {
            let ratio = Decimal::from_str(&leg.ratio_quantity).map_err(|e| {
                McpError::invalid_params(
                    format!("invalid ratio_quantity for leg `{}`: {e}", leg.symbol),
                    None,
                )
            })?;
            if ratio <= Decimal::ZERO {
                return Err(McpError::invalid_params(
                    format!(
                        "ratio_quantity for leg `{}` must be positive; leg direction comes from `strategy` and `side`",
                        leg.symbol
                    ),
                    None,
                ));
            }
            Ok(SubmitMultiLegOrderLeg::new(leg.symbol, ratio))
        })
        .collect::<Result<Vec<_>, McpError>>()?;

    let mut opts = SubmitMultiLegOrderOptions::new(side, order_type, quantity, strategy, legs);
    if let Some(ref price) = p.submitted_price {
        opts = opts.submitted_price(Decimal::from_str(price).map_err(|e| {
            McpError::invalid_params(format!("invalid submitted_price: {e}"), None)
        })?);
    }
    if let Some(ref v) = p.remark {
        opts = opts.remark(v.clone());
    }
    if let Some(ref v) = p.client_request_id {
        opts = opts.client_request_id(v.clone());
    }
    if let Some(at) = delayed_until {
        opts = opts.delayed_until(at);
    }

    // Validate everything first, so the dry run reports the same errors a real
    // submit would; nothing is sent until the user approves this exact order.
    if let Decision::Respond(r) = confirm.confirm(&scope, execute.as_deref(), preview).await? {
        return Ok(r);
    }
    let (ctx, _) = TradeContext::new(mctx.create_config());
    let result = ctx.submit_multileg(opts).await.map_err(Error::longbridge)?;
    // Same envelope as the dry run so both outcomes validate against
    // `output::SubmitOrderResult`.
    tool_json(&serde_json::json!({
        "dry_run": false,
        "order_id": result.order_id,
    }))
}

/// Validate a `replace_order` request and build what is sent upstream.
///
/// Normalizes `p.delayed_until` in place (RFC3339 UTC, or `clear`) so the
/// preview and the confirmation scope show what is sent, and returns the SDK
/// options with the new submit time, if one is set.
fn replace_options(
    p: &mut ReplaceOrderParam,
) -> Result<
    (
        longbridge::trade::ReplaceOrderOptions,
        Option<time::OffsetDateTime>,
    ),
    McpError,
> {
    use longbridge::Decimal;
    use longbridge::trade::ReplaceOrderOptions;
    use std::str::FromStr;

    let quantity = Decimal::from_str(&p.quantity)
        .map_err(|e| McpError::invalid_params(format!("invalid quantity: {e}"), None))?;
    let mut opts = ReplaceOrderOptions::new(p.order_id.clone(), quantity);
    let mut new_delayed_at = None;
    if let Some(raw) = p.delayed_until.take() {
        if is_delayed_clear(&raw) {
            opts = opts.clear_delayed_until();
            p.delayed_until = Some(DELAYED_CLEAR.to_string());
        } else if !is_delayed_none(&raw) {
            let at = parse_delayed_until(&raw)?;
            opts = opts.delayed_until(at);
            p.delayed_until = Some(rfc3339_utc(at));
            new_delayed_at = Some(at);
        }
    }
    if let Some(ref v) = p.price {
        opts = opts.price(
            Decimal::from_str(v)
                .map_err(|e| McpError::invalid_params(format!("invalid price: {e}"), None))?,
        );
    }
    if let Some(ref v) = p.trigger_price {
        opts =
            opts.trigger_price(Decimal::from_str(v).map_err(|e| {
                McpError::invalid_params(format!("invalid trigger_price: {e}"), None)
            })?);
    }
    if let Some(ref v) = p.limit_offset {
        opts =
            opts.limit_offset(Decimal::from_str(v).map_err(|e| {
                McpError::invalid_params(format!("invalid limit_offset: {e}"), None)
            })?);
    }
    if let Some(ref v) = p.trailing_amount {
        opts = opts.trailing_amount(Decimal::from_str(v).map_err(|e| {
            McpError::invalid_params(format!("invalid trailing_amount: {e}"), None)
        })?);
    }
    if let Some(ref v) = p.trailing_percent {
        opts = opts.trailing_percent(Decimal::from_str(v).map_err(|e| {
            McpError::invalid_params(format!("invalid trailing_percent: {e}"), None)
        })?);
    }
    if p.has_attached_change() {
        opts = opts.attached_params(attached_replace_params(p)?);
    }
    Ok((opts, new_delayed_at))
}

pub async fn replace_order(
    mctx: &crate::tools::McpContext,
    confirm: &Confirmer,
    p: ReplaceOrderParam,
) -> Result<CallToolResult, McpError> {
    let mut p = p;
    let (opts, new_delayed_at) = replace_options(&mut p)?;
    let (ctx, _) = TradeContext::new(mctx.create_config());
    let scope = replace_scope(&p);
    // Two-step by design: nothing changes until the user (through the
    // client) or a quoted confirmation code approves it.
    let preview = if confirm.needs_preview(p.execute.is_some()) {
        let existing = preview_existing_order(mctx, &ctx, &p.order_id, false).await;
        // A time change needs the order's own price fields; checked here, where
        // the order's type is known, so the user is not asked to confirm a
        // replace upstream would refuse.
        if p.delayed_until.is_some()
            && let Some(order_type) = existing
                .get("order_type")
                .and_then(serde_json::Value::as_str)
        {
            let missing =
                delayed_replace_missing(order_type, p.price.is_some(), p.trigger_price.is_some());
            if !missing.is_empty() {
                return Err(McpError::invalid_params(
                    format!(
                        "changing delayed_until on this {order_type} order also needs {}: pass \
                         the order's current values (from current_order / order_detail) to \
                         keep them",
                        missing.join(" and ")
                    ),
                    None,
                ));
            }
        }
        let exchange_time = new_delayed_at.and_then(|at| {
            existing
                .get("symbol")
                .and_then(serde_json::Value::as_str)
                .and_then(|symbol| exchange_time(at, symbol))
        });
        serde_json::json!({
                "action": "replace_order",
                "order_id": p.order_id,
                "current_order": existing,
                "new_quantity": p.quantity,
                "new_price": p.price,
                "new_trigger_price": p.trigger_price,
                "new_limit_offset": p.limit_offset,
                "new_trailing_amount": p.trailing_amount,
                "new_trailing_percent": p.trailing_percent,
                "new_delayed_until": p.delayed_until,
                "new_delayed_until_exchange_time": exchange_time,
                "attached": attached_replace_preview(&p),
        })
    } else {
        serde_json::Value::Null
    };
    if let Decision::Respond(r) = confirm
        .confirm(&scope, p.execute.as_deref(), preview)
        .await?
    {
        return Ok(r);
    }
    ctx.replace_order(opts).await.map_err(Error::longbridge)?;
    // Same envelope as the dry run (`dry_run` tells them apart); validates
    // against `output::OrderActionResult`.
    tool_json(&serde_json::json!({
        "dry_run": false,
        "order_id": p.order_id,
        "status": "replaced",
    }))
}

pub async fn estimate_max_purchase_quantity(
    mctx: &crate::tools::McpContext,
    p: EstimateMaxQtyParam,
) -> Result<CallToolResult, McpError> {
    use longbridge::Decimal;
    use longbridge::trade::{EstimateMaxPurchaseQuantityOptions, OrderSide, OrderType};
    use std::str::FromStr;

    // SDK FromStr is case-sensitive ("Buy"/"LO"). Normalize first so callers can
    // pass any case: side -> "Buy"/"Sell", order_type -> upper-case (all variants
    // serialize as upper-case acronyms).
    let side_norm = match p.side.trim().to_ascii_lowercase().as_str() {
        "buy" => "Buy".to_string(),
        "sell" => "Sell".to_string(),
        _ => p.side.trim().to_string(),
    };
    let side = side_norm
        .parse::<OrderSide>()
        .map_err(|e| McpError::invalid_params(format!("invalid side: {e}"), None))?;
    let order_type = p
        .order_type
        .trim()
        .to_ascii_uppercase()
        .parse::<OrderType>()
        .map_err(|e| McpError::invalid_params(format!("invalid order_type: {e}"), None))?;
    let mut opts = EstimateMaxPurchaseQuantityOptions::new(p.symbol, order_type, side);
    if let Some(ref v) = p.price {
        opts = opts.price(
            Decimal::from_str(v)
                .map_err(|e| McpError::invalid_params(format!("invalid price: {e}"), None))?,
        );
    }
    let (ctx, _) = TradeContext::new(mctx.create_config());
    let result = ctx
        .estimate_max_purchase_quantity(opts)
        .await
        .map_err(Error::longbridge)?;
    tool_json(&result)
}

/// Multi-leg strategies accepted by `estimate_multileg_available_quantity`.
const MULTILEG_STRATEGIES: &[&str] = &[
    "CoveredCall",
    "CoveredPut",
    "VerticalCallSpread",
    "VerticalPutSpread",
    "Collar",
    "Straddle",
    "Strangle",
    "CalendarCallSpread",
    "CalendarPutSpread",
];

/// Parse a multi-leg strategy name leniently: case, `_`, `-` and spaces are
/// ignored, so `vertical_call_spread` and `verticalCallSpread` both resolve to
/// `VerticalCallSpread`. The error lists every valid value so a caller can
/// self-correct.
fn parse_multileg_strategy(s: &str) -> Result<longbridge::trade::MultiLegStrategy, McpError> {
    let norm = |v: &str| {
        v.chars()
            .filter(|c| !matches!(c, '_' | '-' | ' '))
            .collect::<String>()
            .to_ascii_lowercase()
    };
    let wanted = norm(s);
    MULTILEG_STRATEGIES
        .iter()
        .find(|name| norm(name) == wanted)
        .and_then(|name| name.parse().ok())
        .ok_or_else(|| {
            McpError::invalid_params(
                format!(
                    "invalid strategy '{s}': expected one of {}",
                    MULTILEG_STRATEGIES.join(", ")
                ),
                None,
            )
        })
}

/// Parse the multi-leg estimate's `order_type`. The endpoint only takes LO and
/// MO (upstream answers anything else with 602001 "value must be in list"), so
/// other order types are rejected here with the accepted values.
fn parse_multileg_order_type(s: &str) -> Result<longbridge::trade::OrderType, McpError> {
    use longbridge::trade::OrderType;

    match s.trim().to_ascii_uppercase().as_str() {
        "LO" => Ok(OrderType::LO),
        "MO" => Ok(OrderType::MO),
        _ => Err(McpError::invalid_params(
            format!(
                "invalid order_type '{}': multi-leg estimates accept only LO (limit) or MO (market)",
                s.trim()
            ),
            None,
        )),
    }
}

/// Validate the tool arguments and build the SDK request.
fn estimate_multileg_options(
    p: EstimateMultiLegQtyParam,
) -> Result<longbridge::trade::EstimateMultiLegAvailableQuantityOptions, McpError> {
    use longbridge::Decimal;
    use longbridge::trade::{
        EstimateMultiLegAvailableQuantityOptions, EstimateMultiLegOrderLeg, OrderSide, OrderType,
    };
    use std::str::FromStr;

    if p.legs.is_empty() {
        return Err(McpError::invalid_params(
            "legs must not be empty: a multi-leg combination needs at least one leg",
            None,
        ));
    }

    let side = match p.side.trim().to_ascii_lowercase().as_str() {
        "buy" => OrderSide::Buy,
        "sell" => OrderSide::Sell,
        _ => {
            return Err(McpError::invalid_params(
                format!("invalid side '{}': expected Buy or Sell", p.side),
                None,
            ));
        }
    };
    let order_type = parse_multileg_order_type(&p.order_type)?;
    let strategy = parse_multileg_strategy(&p.strategy)?;
    if order_type == OrderType::LO && p.submitted_price.is_none() {
        return Err(McpError::invalid_params(
            format!("submitted_price is required for order_type {order_type}"),
            None,
        ));
    }
    let quantity = Decimal::from_str(&p.submitted_quantity)
        .map_err(|e| McpError::invalid_params(format!("invalid submitted_quantity: {e}"), None))?;
    if quantity <= Decimal::ZERO {
        return Err(McpError::invalid_params(
            "submitted_quantity must be greater than 0",
            None,
        ));
    }

    let legs = p
        .legs
        .into_iter()
        .map(|leg| EstimateMultiLegOrderLeg::new(leg.symbol));
    let mut opts =
        EstimateMultiLegAvailableQuantityOptions::new(side, order_type, quantity, strategy, legs);
    if let Some(ref price) = p.submitted_price {
        opts = opts.submitted_price(Decimal::from_str(price).map_err(|e| {
            McpError::invalid_params(format!("invalid submitted_price: {e}"), None)
        })?);
    }
    Ok(opts)
}

/// The gateway answers a strategy whose legs don't fit it (e.g. two calls sent
/// as VerticalPutSpread) with an `i64::MAX` quantity and a zero margin instead
/// of an error; never hand that to the caller as a real estimate.
fn ensure_usable_estimate(
    result: &longbridge::trade::EstimateMultiLegAvailableQuantityResponse,
) -> Result<(), McpError> {
    if result.max_open_qty >= longbridge::Decimal::from(i64::MAX) {
        return Err(McpError::invalid_params(
            "the legs do not form the given strategy (the server returned no usable \
             estimate); check strategy, side and each leg's call/put type, strike and \
             expiry",
            None,
        ));
    }
    Ok(())
}

pub async fn estimate_multileg_available_quantity(
    mctx: &crate::tools::McpContext,
    p: EstimateMultiLegQtyParam,
) -> Result<CallToolResult, McpError> {
    let opts = estimate_multileg_options(p)?;
    let (ctx, _) = TradeContext::new(mctx.create_config());
    let result = ctx
        .estimate_multileg_available_quantity(opts)
        .await
        .map_err(Error::longbridge)?;
    ensure_usable_estimate(&result)?;
    tool_json(&result)
}

/// Get short margin deposit details for the current account.
pub async fn short_margin(mctx: &crate::tools::McpContext) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    http_get_tool(&client, "/v1/asset/cash/short-margin", &[]).await
}

#[cfg(test)]
mod execute_gate_tests {
    //! The order-execution safety gate.
    //!
    //! `submit_order` / `cancel_order` / `replace_order` must stay dry-run by
    //! default, so a model can never move real money without a human first
    //! seeing the order. A failure here is a safety regression, not a chore.

    use super::{CancelOrderParam, ReplaceOrderParam, SubmitOrderParam};

    /// Every tool that can move real money or act on the user's behalf later.
    /// Grid and DCA writes count: a live grid or plan keeps placing orders on
    /// its own, so it is at least as consequential as a single order. Price
    /// alerts are gated too, as part of the same user-confirmed write policy.
    const GATED_TOOLS: [&str; 20] = [
        "submit_order",
        "cancel_order",
        "replace_order",
        "submit_multileg_order",
        "dca_create",
        "dca_update",
        "dca_pause",
        "dca_resume",
        "dca_stop",
        "alert_add",
        "alert_delete",
        "alert_enable",
        "alert_disable",
        "grid_submit",
        "grid_replace",
        "grid_cancel",
        "grid_suspend",
        "grid_restart",
        "fund_submit_order",
        "fund_cancel_order",
    ];

    #[test]
    fn omitting_execute_deserializes_to_a_dry_run() {
        let submit: SubmitOrderParam = serde_json::from_value(serde_json::json!({
            "symbol": "TSLA.US",
            "order_type": "LO",
            "side": "Buy",
            "submitted_quantity": "10",
            "time_in_force": "Day",
        }))
        .expect("submit_order params without execute must deserialize");
        assert!(submit.execute.is_none());

        let cancel: CancelOrderParam =
            serde_json::from_value(serde_json::json!({ "order_id": "1" }))
                .expect("cancel_order params without execute must deserialize");
        assert!(cancel.execute.is_none());

        let replace: ReplaceOrderParam =
            serde_json::from_value(serde_json::json!({ "order_id": "1", "quantity": "10" }))
                .expect("replace_order params without execute must deserialize");
        assert!(replace.execute.is_none());

        let grid: crate::tools::grid::GridOrderIdParam =
            serde_json::from_value(serde_json::json!({ "order_id": "1" }))
                .expect("grid cancel/suspend/restart params without execute must deserialize");
        assert!(grid.execute.is_none());
    }

    #[test]
    fn execute_is_a_code_string_not_a_boolean() {
        // `execute: true` was the earlier shape. Accepting it now would let a
        // caller go live without ever producing a preview.
        let boolean = serde_json::from_value::<CancelOrderParam>(
            serde_json::json!({ "order_id": "1", "execute": true }),
        );
        assert!(boolean.is_err(), "execute must not accept a boolean");

        let coded: CancelOrderParam =
            serde_json::from_value(serde_json::json!({ "order_id": "1", "execute": "473" }))
                .expect("a confirmation code must deserialize");
        assert_eq!(coded.execute.as_deref(), Some("473"));
    }

    #[test]
    fn execute_is_an_optional_schema_property_on_every_gated_tool() {
        let tools = crate::tools::list_tools();
        for name in GATED_TOOLS {
            let tool = tools
                .iter()
                .find(|t| t.name == name)
                .unwrap_or_else(|| panic!("{name} must be a live tool"));
            let schema = tool.input_schema.as_ref();
            assert!(
                schema
                    .get("properties")
                    .and_then(|v| v.as_object())
                    .is_some_and(|props| props.contains_key("execute")),
                "{name} must expose an `execute` parameter"
            );
            // Required would force the model to answer the question every call;
            // optional-and-absent is what makes the default a dry run.
            let required = schema
                .get("required")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>())
                .unwrap_or_default();
            assert!(
                !required.contains(&"execute"),
                "{name}'s `execute` must stay optional so the default is a dry run"
            );
        }
    }

    #[test]
    fn gated_output_schemas_admit_the_dry_run_shape() {
        // The original response schema remains available as a resource even
        // when jq projections have a different shape. It must admit dry runs.
        let tools = crate::tools::all_tools_full_cached();
        for name in [
            "submit_order",
            "submit_multileg_order",
            "grid_submit",
            "alert_enable",
            "alert_disable",
        ] {
            let schema = tools
                .iter()
                .find(|t| t.name == name)
                .and_then(|t| t.output_schema.clone())
                .unwrap_or_else(|| panic!("{name} must declare an output schema"));
            let required = schema
                .get("required")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>())
                .unwrap_or_default();
            assert_eq!(
                required,
                ["dry_run"],
                "{name}: only `dry_run` may be required so both outcomes validate"
            );
        }
    }

    /// Writes that move no money and act only on the user's own lists or
    /// posts. Anything else that writes must be in `GATED_TOOLS`.
    const UNGATED_WRITES: [&str; 12] = [
        "authenticate",
        "create_watchlist_group",
        "delete_watchlist_group",
        "update_watchlist_group",
        "fund_validate_order",
        "topic_create",
        "topic_create_reply",
        "sharelist_create",
        "sharelist_delete",
        "sharelist_add",
        "sharelist_remove",
        "sharelist_sort",
    ];

    #[test]
    fn every_write_tool_is_gated_or_explicitly_exempt() {
        for tool in crate::tools::all_tools_full_cached() {
            let read_only = tool
                .annotations
                .as_ref()
                .and_then(|a| a.read_only_hint)
                .unwrap_or(false);
            let name = tool.name.as_ref();
            if read_only || UNGATED_WRITES.contains(&name) {
                continue;
            }
            assert!(
                GATED_TOOLS.contains(&name),
                "{name} writes but is neither confirmation-gated nor listed as exempt; \
                 gate it with `Confirmer` or add it to UNGATED_WRITES with a reason"
            );
        }
    }

    /// The server instructions describe the gate by the `execute` parameter,
    /// not by listing tools: a list there grows with every gated tool and
    /// goes stale silently, since nothing else checks it.
    #[test]
    fn server_instructions_name_no_gated_tool() {
        use rmcp::ServerHandler;
        let english = crate::tools::Longbridge
            .get_info()
            .instructions
            .expect("the server has instructions");
        let mut texts = vec![("en".to_string(), english)];
        for (lang, raw) in [
            ("zh-CN", include_str!("../../locales/zh-CN/tools.json")),
            ("zh-HK", include_str!("../../locales/zh-HK/tools.json")),
            ("ja", include_str!("../../locales/ja/tools.json")),
        ] {
            let json: serde_json::Value =
                serde_json::from_str(raw).expect("locale file must be valid JSON");
            let text = json["server_instructions"]
                .as_str()
                .expect("locale must have server_instructions")
                .to_string();
            texts.push((lang.to_string(), text));
        }
        for (lang, text) in texts {
            assert!(
                text.contains("`execute`"),
                "{lang}: must describe the gate by `execute`"
            );
            for name in GATED_TOOLS {
                assert!(
                    !text.contains(name),
                    "{lang}: server instructions must not list `{name}`"
                );
            }
        }
    }

    #[test]
    fn every_gated_tool_description_states_the_two_step_protocol() {
        let tools = crate::tools::list_tools();
        for name in GATED_TOOLS {
            let description = tools
                .iter()
                .find(|t| t.name == name)
                .and_then(|t| t.description.clone())
                .unwrap_or_else(|| panic!("{name} must have a description"));
            for needle in ["confirmation_code", "DRY RUN", "confirm"] {
                assert!(
                    description.contains(needle),
                    "{name} description must mention `{needle}`"
                );
            }
        }
    }
}

#[cfg(test)]
mod attached_order_tests {
    //! Attached take-profit / stop-loss legs.
    //!
    //! These legs are the user's downside protection, so what the tool sends
    //! must be exactly what the preview showed: a leg silently dropped, or a
    //! trigger price that arrives changed, is a loss the caller cannot see
    //! coming.

    use super::{
        CancelOrderParam, OrderDetailParam, ReplaceOrderParam, SubmitOrderParam, TodayOrdersParam,
        attached_replace_params, attached_replace_preview, attached_submit_params,
        attached_submit_preview,
    };

    fn bracket_order() -> SubmitOrderParam {
        serde_json::from_value(serde_json::json!({
            "symbol": "700.HK",
            "order_type": "LO",
            "side": "Buy",
            "submitted_quantity": "100",
            "time_in_force": "Day",
            "submitted_price": "400",
            "attached_order_type": "BRACKET",
            "attached_profit_taker_price": "450",
            "attached_stop_loss_price": "380",
            "attached_activate_order_type": "MO",
        }))
        .expect("a bracket order must deserialize")
    }

    /// The leg type is whatever the SDK's own `FromStr` accepts — the wire
    /// spellings — and it reaches the API unchanged. Anything else is the
    /// SDK's parse error, named after the parameter it came from.
    #[test]
    fn the_leg_type_is_the_sdk_spelling() {
        let mut p = bracket_order();
        for spelling in ["PROFIT_TAKER", "STOP_LOSS", "BRACKET"] {
            p.attached_order_type = Some(spelling.to_string());
            let params = attached_submit_params(&p, spelling)
                .unwrap_or_else(|e| panic!("'{spelling}' must parse: {e}"));
            let sent = serde_json::to_value(&params).expect("attached params must serialize");
            assert_eq!(
                sent["attached_order_type"],
                serde_json::json!(spelling),
                "'{spelling}' must be sent unchanged"
            );
        }
        let err = attached_submit_params(&p, "ProfitTaker")
            .expect_err("a spelling the SDK does not know must be an error");
        assert!(
            err.message.contains("attached_order_type"),
            "the error must name the parameter: {}",
            err.message
        );
    }

    /// The prices the caller sent are the prices the request carries.
    #[test]
    fn submit_sends_the_legs_it_was_given() {
        let p = bracket_order();
        let params = attached_submit_params(&p, "BRACKET").expect("a full bracket must build");
        let sent = serde_json::to_value(&params).expect("attached params must serialize");
        assert_eq!(sent["attached_order_type"], serde_json::json!("BRACKET"));
        assert_eq!(sent["profit_taker_price"], serde_json::json!("450"));
        assert_eq!(sent["stop_loss_price"], serde_json::json!("380"));
        assert_eq!(sent["activate_order_type"], serde_json::json!("MO"));
    }

    /// The preview is what the user confirms, so the legs have to be in it —
    /// and absent for the plain order that has none.
    #[test]
    fn the_preview_shows_the_legs() {
        let preview = attached_submit_preview(&bracket_order());
        assert_eq!(preview["attached_order_type"], serde_json::json!("BRACKET"));
        assert_eq!(preview["profit_taker_price"], serde_json::json!("450"));
        assert_eq!(preview["stop_loss_price"], serde_json::json!("380"));

        let mut plain = bracket_order();
        plain.attached_order_type = None;
        assert!(
            attached_submit_preview(&plain).is_null(),
            "a plain order's preview must not grow an attached section"
        );
    }

    /// A replace that says nothing about the legs must not touch them.
    #[test]
    fn a_plain_replace_leaves_the_legs_alone() {
        let plain: ReplaceOrderParam =
            serde_json::from_value(serde_json::json!({ "order_id": "1", "quantity": "100" }))
                .expect("a plain replace must deserialize");
        assert!(!plain.has_attached_change());
        assert!(attached_replace_preview(&plain).is_null());
    }

    /// Cancelling every leg is a complete request on its own: it carries no
    /// leg type, and must still reach the API as a cancel-all.
    #[test]
    fn replace_can_cancel_every_leg_without_naming_a_type() {
        let cancel_all: ReplaceOrderParam = serde_json::from_value(serde_json::json!({
            "order_id": "1",
            "quantity": "100",
            "attached_cancel_all": true,
        }))
        .expect("a cancel-all replace must deserialize");
        assert!(cancel_all.has_attached_change());
        let params = attached_replace_params(&cancel_all).expect("a cancel-all must build");
        let sent = serde_json::to_value(&params).expect("attached params must serialize");
        assert_eq!(sent["cancel_all_attached"], serde_json::json!(true));
        assert_eq!(
            attached_replace_preview(&cancel_all)["cancel_all"],
            serde_json::json!(true)
        );
    }

    /// Repricing one existing leg targets it by its own ID.
    #[test]
    fn replace_can_reprice_one_existing_leg() {
        let reprice: ReplaceOrderParam = serde_json::from_value(serde_json::json!({
            "order_id": "1",
            "quantity": "100",
            "attached_order_type": "STOP_LOSS",
            "attached_stop_loss_id": "9876543210",
            "attached_stop_loss_price": "375.5",
        }))
        .expect("a leg reprice must deserialize");
        let params = attached_replace_params(&reprice).expect("a leg reprice must build");
        let sent = serde_json::to_value(&params).expect("attached params must serialize");
        assert_eq!(sent["attached_order_type"], serde_json::json!("STOP_LOSS"));
        assert_eq!(sent["stop_loss_id"], serde_json::json!(9_876_543_210_i64));
        assert_eq!(sent["stop_loss_price"], serde_json::json!("375.5"));
    }

    /// `is_attached` stays optional everywhere it appears, so the common case
    /// (a parent order) needs no extra argument.
    #[test]
    fn is_attached_is_optional_on_every_tool_that_takes_it() {
        let detail: OrderDetailParam =
            serde_json::from_value(serde_json::json!({ "order_id": "1" }))
                .expect("order_detail params must deserialize without is_attached");
        assert!(detail.is_attached.is_none());

        let today: TodayOrdersParam = serde_json::from_value(serde_json::json!({}))
            .expect("today_orders params must deserialize without is_attached");
        assert!(today.order_id.is_none() && today.is_attached.is_none());

        let cancel: CancelOrderParam =
            serde_json::from_value(serde_json::json!({ "order_id": "1" }))
                .expect("cancel_order params must deserialize without is_attached");
        assert!(cancel.is_attached.is_none());
    }
}

#[cfg(test)]
mod tests {
    use longbridge::DcRegion;
    use rmcp::schemars::schema_for;
    use time::macros::datetime;

    use super::{
        ExecutionsSource, HistoryExecutionsParam, ORDER_TYPE_VALUES, ReplaceOrderParam,
        SubmitOrderParam, UsPages, canonical_choice, collect_us_pages, executions_source,
        history_range, missing_order_fields, replace_scope, submit_scope,
    };

    use std::collections::HashMap;
    use std::future::Ready;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use longbridge::trade::{Execution, OrderSide};
    use serde_json::{Value, json};

    use super::{
        FillSideQuery, US_SIDE_DETAIL_CONCURRENCY, US_SIDE_DETAIL_MAX_LOOKUPS,
        US_SIDE_QUERY_MAX_SYMBOLS, executions_json, resolve_fill_sides, us_executions_json,
        us_fill_side_query, us_today_executions_side_query, us_today_fill_side_query,
    };
    use crate::tools::support::us_align;

    /// Two fills as US prod `/v1/trade/execution/history` returns them: no
    /// `side` key.
    fn v1_us_fills() -> Vec<Execution> {
        serde_json::from_value(json!([
            {
                "order_id": "701",
                "price": "187.2500",
                "quantity": "3",
                "symbol": "AAPL.US",
                "trade_done_at": "1792000000",
                "trade_id": "701-1"
            },
            {
                "order_id": "999",
                "price": "10.00",
                "quantity": "1",
                "symbol": "TSLA.US",
                "trade_done_at": "1792000100",
                "trade_id": "999-1"
            }
        ]))
        .expect("v1 US fills without side must deserialize")
    }

    /// Side-less fills, one per order ID.
    fn fills_for(order_ids: &[String]) -> Vec<Execution> {
        let pairs: Vec<(&str, &str)> = order_ids
            .iter()
            .map(|id| (id.as_str(), "AAPL.US"))
            .collect();
        fills_with(&pairs)
    }

    /// Side-less fills, one per `(order ID, symbol)`.
    fn fills_with(fills: &[(&str, &str)]) -> Vec<Execution> {
        let raw: Vec<Value> = fills
            .iter()
            .map(|(id, symbol)| {
                json!({
                    "order_id": id,
                    "price": "1",
                    "quantity": "1",
                    "symbol": symbol,
                    "trade_done_at": "1792000000",
                    "trade_id": format!("{id}-1")
                })
            })
            .collect();
        serde_json::from_value(Value::Array(raw)).expect("side-less fills must deserialize")
    }

    fn any_query() -> FillSideQuery {
        us_fill_side_query(
            None,
            datetime!(2026-10-22 04:00 UTC),
            datetime!(2026-10-23 03:59:59 UTC),
        )
    }

    fn orders_page(orders: Vec<Value>) -> Result<UsPages<Value>, String> {
        Ok(UsPages {
            items: orders,
            truncated: false,
        })
    }

    /// A page set that stopped at the page cap.
    fn capped_orders(orders: Vec<Value>) -> Result<UsPages<Value>, String> {
        Ok(UsPages {
            items: orders,
            truncated: true,
        })
    }

    #[test]
    fn v1_us_fill_without_side_deserializes_as_unknown() {
        let fills = v1_us_fills();
        assert_eq!(fills.len(), 2, "both fills must parse");
        assert!(
            fills.iter().all(|f| f.side == OrderSide::Unknown),
            "a missing side must default to Unknown"
        );
    }

    #[test]
    fn ap_today_executions_side_matches_the_prior_output() {
        // Prior AP behavior: the side comes from today's orders only (the
        // fill's own side is ignored) and an unmatched fill gets "".
        let mut fills = v1_us_fills();
        fills[1].side = OrderSide::Buy;
        let side_map = HashMap::from([("701".to_string(), "Sell".to_string())]);
        let value = executions_json(&fills, |e| {
            side_map.get(&e.order_id).cloned().unwrap_or_default()
        });
        assert_eq!(value[0]["side"], json!("Sell"), "side comes from order 701");
        assert_eq!(
            value[1]["side"],
            json!(""),
            "an unmatched AP fill gets \"\""
        );
        assert_eq!(
            value[0]["price"],
            json!("187.25"),
            "trailing zeros are stripped"
        );
    }

    #[test]
    fn ap_history_executions_side_matches_the_prior_output() {
        let mut fills = v1_us_fills();
        fills[0].side = OrderSide::Buy;
        let value = executions_json(&fills, |e| format!("{:?}", e.side));
        assert_eq!(value[0]["side"], json!("Buy"), "the fill's own side");
        assert_eq!(
            value[1]["side"],
            json!("Unknown"),
            "an unknown AP history side stays \"Unknown\""
        );
    }

    #[test]
    fn us_executions_fill_side_from_orders_and_use_the_ap_unresolved_value() {
        let orders = [
            json!({"id": "701", "action": 2}),
            json!({"id": "702", "action": 1}),
            json!({"id": "703", "action": 0}),
        ];
        let sides = us_align::order_sides(&orders);
        assert_eq!(
            sides.len(),
            2,
            "an action that is neither Buy nor Sell is skipped"
        );
        let today = us_executions_json(&v1_us_fills(), &sides, "");
        assert_eq!(today[0]["side"], json!("Sell"), "side comes from order 701");
        assert_eq!(
            today[1]["side"],
            json!(""),
            "an unresolved today fill matches AP today_executions"
        );
        let history = us_executions_json(&v1_us_fills(), &sides, "Unknown");
        assert_eq!(
            history[1]["side"],
            json!("Unknown"),
            "an unresolved history fill matches AP history_executions"
        );
        assert!(
            history
                .as_array()
                .expect("fills render as an array")
                .iter()
                .all(|f| !f["side"].is_null()),
            "no fill gets a null side"
        );
    }

    #[test]
    fn us_executions_keep_their_own_side_over_the_order_map() {
        let mut fills = v1_us_fills();
        fills[0].side = OrderSide::Buy;
        let sides = HashMap::from([("701".to_string(), OrderSide::Sell)]);
        let value = us_executions_json(&fills, &sides, "");
        assert_eq!(value[0]["side"], json!("Buy"), "the fill's own side wins");
    }

    #[test]
    fn order_detail_side_reads_the_order_action() {
        assert_eq!(
            us_align::order_detail_side(&json!({"order": {"id": "1", "action": 1}})),
            Some(OrderSide::Buy),
            "action 1 is Buy"
        );
        assert_eq!(
            us_align::order_detail_side(&json!({"order": {"id": "1", "action": 2}})),
            Some(OrderSide::Sell),
            "action 2 is Sell"
        );
        assert_eq!(
            us_align::order_detail_side(&json!({"order": {"action": 0}})),
            None,
            "another action is unresolved"
        );
    }

    #[tokio::test]
    async fn fill_side_failures_are_logged_without_the_upstream_body() {
        use longbridge::httpclient::HttpClientError;

        use crate::test_support::{UPSTREAM_BODY_MARKER, capture_logs, upstream_error_with_body};

        let fills = v1_us_fills();
        let ((), logged) = capture_logs(|| async {
            resolve_fill_sides(
                &fills,
                Some(any_query()),
                |_| async { Err::<UsPages<Value>, _>(upstream_error_with_body()) },
                |_| -> Ready<Result<Option<OrderSide>, HttpClientError>> {
                    panic!("no detail lookup runs after a failed order query")
                },
            )
            .await;
            resolve_fill_sides(
                &fills,
                None,
                |_| -> Ready<Result<UsPages<Value>, HttpClientError>> {
                    panic!("no order query runs without a query")
                },
                |_| async { Err::<Option<OrderSide>, _>(upstream_error_with_body()) },
            )
            .await;
        })
        .await;
        assert!(
            logged.contains("US order query for fill sides failed"),
            "{logged}"
        );
        assert!(
            logged.contains("US order detail lookup for a fill side failed"),
            "{logged}"
        );
        assert!(logged.contains("trace-log"), "{logged}");
        assert!(!logged.contains(UPSTREAM_BODY_MARKER), "{logged}");
    }

    #[tokio::test]
    async fn fill_sides_skip_every_query_when_all_fills_have_a_side() {
        let mut fills = v1_us_fills();
        for fill in &mut fills {
            fill.side = OrderSide::Sell;
        }
        let sides = resolve_fill_sides(
            &fills,
            Some(any_query()),
            |_| -> Ready<Result<UsPages<Value>, String>> {
                panic!("the order query must not run when every fill has a side")
            },
            |_| -> Ready<Result<Option<OrderSide>, String>> {
                panic!("no order detail lookup may run when every fill has a side")
            },
        )
        .await;
        assert!(sides.is_empty(), "nothing to resolve");
    }

    #[tokio::test]
    async fn fill_sides_fall_back_to_empty_when_the_order_query_fails() {
        let fills = v1_us_fills();
        let sides = resolve_fill_sides(
            &fills,
            Some(any_query()),
            |_| async { Err::<UsPages<Value>, _>("upstream 500".to_string()) },
            |_| -> Ready<Result<Option<OrderSide>, String>> {
                panic!("no detail lookup runs after a failed order query")
            },
        )
        .await;
        assert!(sides.is_empty(), "a failed order query resolves nothing");
        let value = us_executions_json(&fills, &sides, "Unknown");
        assert_eq!(
            value.as_array().map(Vec::len),
            Some(2),
            "the fills are still returned"
        );
        assert_eq!(
            value[0]["side"],
            json!("Unknown"),
            "an unresolved side uses the AP value"
        );
    }

    #[tokio::test]
    async fn fill_sides_look_up_unmatched_orders_by_detail() {
        let fills = fills_for(&["701".into(), "998".into(), "999".into(), "999".into()]);
        let looked_up = Mutex::new(Vec::new());
        let sides = resolve_fill_sides(
            &fills,
            Some(any_query()),
            |_| async { orders_page(vec![json!({"id": "701", "action": 2})]) },
            |id| {
                looked_up.lock().expect("lookup log lock").push(id.clone());
                async move {
                    match id.as_str() {
                        "999" => Ok(Some(OrderSide::Buy)),
                        _ => Err("detail lookup failed".to_string()),
                    }
                }
            },
        )
        .await;
        let mut looked_up = looked_up.into_inner().expect("lookup log lock");
        looked_up.sort();
        assert_eq!(
            looked_up,
            ["998", "999"],
            "only order IDs the range query left unmatched are looked up, once each"
        );
        assert_eq!(
            sides.get("701"),
            Some(&OrderSide::Sell),
            "from the range query"
        );
        assert_eq!(sides.get("999"), Some(&OrderSide::Buy), "from order detail");
        assert_eq!(sides.get("998"), None, "a failed lookup stays unresolved");
    }

    #[tokio::test]
    async fn fill_sides_cap_and_bound_detail_lookups() {
        let ids: Vec<String> = (0..US_SIDE_DETAIL_MAX_LOOKUPS + 5)
            .map(|i| format!("{}", 100 + i))
            .collect();
        let fills = fills_for(&ids);
        let calls = AtomicUsize::new(0);
        let in_flight = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let sides = resolve_fill_sides(
            &fills,
            Some(any_query()),
            |_| async { orders_page(Vec::new()) },
            |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                let (in_flight, peak) = (&in_flight, &peak);
                async move {
                    let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::task::yield_now().await;
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    Ok::<_, String>(Some(OrderSide::Sell))
                }
            },
        )
        .await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            US_SIDE_DETAIL_MAX_LOOKUPS,
            "lookups stop at the cap"
        );
        assert_eq!(
            sides.len(),
            US_SIDE_DETAIL_MAX_LOOKUPS,
            "each lookup resolves"
        );
        assert!(
            peak.load(Ordering::SeqCst) <= US_SIDE_DETAIL_CONCURRENCY,
            "lookups run at most US_SIDE_DETAIL_CONCURRENCY at a time"
        );
    }

    #[tokio::test]
    async fn today_fill_sides_query_today_orders_window() {
        // 2026-10-23 01:30 ET: an overnight fill from 21:00 ET on 10-22 must
        // find its order, so the query opens at 20:00 ET the day before.
        let now = datetime!(2026-10-23 05:30 UTC);
        let query = us_today_fill_side_query(now, Some("AAPL.US".to_string()));
        assert_eq!(
            query.start_at,
            datetime!(2026-10-23 00:00 UTC).unix_timestamp(),
            "starts at 20:00 ET the previous day"
        );
        assert_eq!(
            query.end_at,
            datetime!(2026-10-24 03:59:59 UTC).unix_timestamp(),
            "ends at the end of today in New York"
        );
        let seen = Mutex::new(None);
        let sides = resolve_fill_sides(
            &v1_us_fills(),
            Some(query),
            |opts| {
                *seen.lock().expect("query log lock") = Some((opts.start_at, opts.end_at));
                async { orders_page(vec![json!({"id": "701", "action": 1})]) }
            },
            |_| async { Ok::<_, String>(None) },
        )
        .await;
        assert_eq!(
            seen.into_inner().expect("query log lock"),
            Some((
                datetime!(2026-10-23 00:00 UTC).unix_timestamp(),
                datetime!(2026-10-24 03:59:59 UTC).unix_timestamp()
            )),
            "the range query receives today_orders' window"
        );
        assert_eq!(
            sides.get("701"),
            Some(&OrderSide::Buy),
            "resolved in the window"
        );
    }

    #[tokio::test]
    async fn capped_fill_side_query_retries_filtered_by_unmatched_symbols() {
        let fills = fills_with(&[
            ("701", "AAPL.US"),
            ("702", "TSLA.US"),
            ("703", "TSLA.US"),
            ("704", "NVDA.US"),
            ("705", "MSFT.US"),
        ]);
        let queries = Mutex::new(Vec::new());
        let looked_up = Mutex::new(Vec::new());
        let sides = resolve_fill_sides(
            &fills,
            Some(any_query()),
            |query: FillSideQuery| {
                let first = query.symbols.is_empty();
                queries.lock().expect("query log lock").push(query);
                async move {
                    if first {
                        capped_orders(vec![json!({"id": "701", "action": 1})])
                    } else {
                        orders_page(vec![
                            json!({"id": "702", "action": 2}),
                            json!({"id": "703", "action": 1}),
                        ])
                    }
                }
            },
            |id| {
                looked_up.lock().expect("lookup log lock").push(id.clone());
                async move { Ok::<_, String>(Some(OrderSide::Sell)) }
            },
        )
        .await;
        let queries = queries.into_inner().expect("query log lock");
        assert_eq!(queries.len(), 2, "one follow-up query after the page cap");
        assert_eq!(
            queries[1],
            FillSideQuery {
                symbols: vec!["MSFT.US".into(), "NVDA.US".into(), "TSLA.US".into()],
                ..any_query()
            },
            "the follow-up keeps the range and filters by the deduped symbols still unmatched"
        );
        let mut looked_up = looked_up.into_inner().expect("lookup log lock");
        looked_up.sort();
        assert_eq!(
            looked_up,
            ["704", "705"],
            "orders the follow-up still misses fall back to detail lookups"
        );
        assert_eq!(sides.get("701"), Some(&OrderSide::Buy), "first query");
        assert_eq!(sides.get("702"), Some(&OrderSide::Sell), "follow-up query");
        assert_eq!(sides.get("703"), Some(&OrderSide::Buy), "follow-up query");
        assert_eq!(sides.get("704"), Some(&OrderSide::Sell), "detail lookup");
    }

    #[tokio::test]
    async fn capped_fill_side_query_bounds_the_follow_up_symbol_list() {
        let ids: Vec<String> = (0..US_SIDE_QUERY_MAX_SYMBOLS + 5)
            .map(|i| format!("{}", 100 + i))
            .collect();
        let symbols: Vec<String> = (0..ids.len()).map(|i| format!("S{i:03}.US")).collect();
        let pairs: Vec<(&str, &str)> = ids
            .iter()
            .zip(&symbols)
            .map(|(id, symbol)| (id.as_str(), symbol.as_str()))
            .collect();
        let fills = fills_with(&pairs);
        let follow_up = Mutex::new(None);
        resolve_fill_sides(
            &fills,
            Some(any_query()),
            |query: FillSideQuery| {
                let first = query.symbols.is_empty();
                if !first {
                    *follow_up.lock().expect("query log lock") = Some(query.symbols);
                }
                async move {
                    if first {
                        capped_orders(Vec::new())
                    } else {
                        orders_page(Vec::new())
                    }
                }
            },
            |_| async { Ok::<_, String>(None) },
        )
        .await;
        let symbols = follow_up
            .into_inner()
            .expect("query log lock")
            .expect("a follow-up query must run");
        assert_eq!(
            symbols.len(),
            US_SIDE_QUERY_MAX_SYMBOLS,
            "the follow-up filters by at most US_SIDE_QUERY_MAX_SYMBOLS symbols"
        );
    }

    #[tokio::test]
    async fn capped_symbol_filtered_query_falls_back_to_detail_lookups() {
        let fills = v1_us_fills();
        let calls = AtomicUsize::new(0);
        let looked_up = Mutex::new(Vec::new());
        let sides = resolve_fill_sides(
            &fills,
            Some(us_fill_side_query(
                Some("AAPL.US".to_string()),
                datetime!(2026-10-22 04:00 UTC),
                datetime!(2026-10-23 03:59:59 UTC),
            )),
            |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                async { capped_orders(vec![json!({"id": "701", "action": 2})]) }
            },
            |id| {
                looked_up.lock().expect("lookup log lock").push(id.clone());
                async move { Ok::<_, String>(Some(OrderSide::Buy)) }
            },
        )
        .await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "an already symbol-filtered query is not retried"
        );
        assert_eq!(
            looked_up.into_inner().expect("lookup log lock"),
            ["999"],
            "the truncated query's unmatched order is looked up by detail"
        );
        assert_eq!(
            sides.get("701"),
            Some(&OrderSide::Sell),
            "orders on the capped pages still resolve"
        );
        assert_eq!(sides.get("999"), Some(&OrderSide::Buy), "from order detail");
    }

    #[tokio::test]
    async fn failed_follow_up_query_still_runs_detail_lookups() {
        let fills = v1_us_fills();
        let calls = AtomicUsize::new(0);
        let sides = resolve_fill_sides(
            &fills,
            Some(any_query()),
            |query: FillSideQuery| {
                calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    if query.symbols.is_empty() {
                        capped_orders(Vec::new())
                    } else {
                        Err("upstream 500".to_string())
                    }
                }
            },
            |id| async move {
                Ok::<_, String>(Some(if id == "701" {
                    OrderSide::Buy
                } else {
                    OrderSide::Sell
                }))
            },
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 2, "the follow-up ran");
        assert_eq!(sides.get("701"), Some(&OrderSide::Buy), "from order detail");
        assert_eq!(
            sides.get("999"),
            Some(&OrderSide::Sell),
            "from order detail"
        );
    }

    #[test]
    fn today_executions_by_order_skip_the_range_query() {
        let now = datetime!(2026-10-23 05:30 UTC);
        assert_eq!(
            us_today_executions_side_query(now, None, true),
            None,
            "fills filtered to one order resolve from its detail"
        );
        assert_eq!(
            us_today_executions_side_query(now, Some("AAPL.US".into()), false),
            Some(us_today_fill_side_query(now, Some("AAPL.US".into()))),
            "otherwise today_orders' window is queried"
        );
    }

    #[tokio::test]
    async fn fill_sides_without_a_range_query_look_up_the_order_directly() {
        let fills = fills_for(&["701".into(), "701".into()]);
        let looked_up = Mutex::new(Vec::new());
        let sides = resolve_fill_sides(
            &fills,
            None,
            |_| -> Ready<Result<UsPages<Value>, String>> {
                panic!("no range query runs for fills filtered to one order")
            },
            |id| {
                looked_up.lock().expect("lookup log lock").push(id.clone());
                async move { Ok::<_, String>(Some(OrderSide::Sell)) }
            },
        )
        .await;
        assert_eq!(
            looked_up.into_inner().expect("lookup log lock"),
            ["701"],
            "the order is looked up once"
        );
        assert_eq!(
            sides.get("701"),
            Some(&OrderSide::Sell),
            "from order detail"
        );
    }

    #[test]
    fn history_range_reads_bare_dates_in_new_york_for_us_accounts() {
        let (start, end) = history_range(DcRegion::Us, "2026-10-22", "2026-10-22")
            .expect("bare dates must parse for a US account");
        assert_eq!(start, datetime!(2026-10-22 04:00 UTC));
        assert_eq!(end, datetime!(2026-10-23 03:59:59 UTC));
    }

    #[test]
    fn history_range_reads_bare_dates_in_utc_for_ap_accounts() {
        let (start, end) = history_range(DcRegion::Ap, "2026-10-22", "2026-10-22")
            .expect("bare dates must parse for an AP account");
        assert_eq!(start, datetime!(2026-10-22 00:00 UTC));
        assert_eq!(end, datetime!(2026-10-22 23:59:59 UTC));
    }

    #[test]
    fn history_range_takes_rfc3339_bounds_as_given_in_every_region() {
        for region in [DcRegion::Us, DcRegion::Ap] {
            let (start, end) =
                history_range(region, "2026-10-22T13:30:00Z", "2026-10-22T20:00:00Z")
                    .expect("RFC3339 bounds must parse");
            assert_eq!(start, datetime!(2026-10-22 13:30 UTC), "{region:?} start");
            assert_eq!(end, datetime!(2026-10-22 20:00 UTC), "{region:?} end");
        }
    }

    #[test]
    fn history_executions_uses_v1_history_for_us_and_v3_all_elsewhere() {
        assert_eq!(executions_source(DcRegion::Us), ExecutionsSource::V1History);
        assert_eq!(executions_source(DcRegion::Ap), ExecutionsSource::V3All);
    }

    #[test]
    fn history_executions_schema_has_no_us_paging_fields() {
        let schema = serde_json::to_value(schema_for!(HistoryExecutionsParam))
            .expect("schema must serialize");
        let props = schema["properties"]
            .as_object()
            .expect("schema must have properties");
        let mut keys: Vec<&str> = props.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["end_time", "start_time", "symbol"]);
    }

    /// Drive `collect_us_pages` over a fake endpoint holding `total` records,
    /// returning what it collected and the pages it asked for.
    async fn walk(total: usize, size: i32, max_pages: i32) -> (UsPages<usize>, Vec<i32>) {
        let mut requested = Vec::new();
        let pages = collect_us_pages(size, max_pages, |page| {
            requested.push(page);
            let size = size as usize;
            let start = (page as usize - 1) * size;
            let batch: Vec<usize> = (start..total.min(start + size)).collect();
            async move { Ok::<_, std::convert::Infallible>(batch) }
        })
        .await
        .unwrap_or_else(|e| match e {});
        (pages, requested)
    }

    #[tokio::test]
    async fn collect_us_pages_stops_at_the_first_short_page() {
        let (pages, requested) = walk(250, 100, 20).await;
        assert_eq!(pages.items.len(), 250, "every record must be collected");
        assert_eq!(requested, [1, 2, 3], "a short third page ends the walk");
        assert!(!pages.truncated, "a short last page is not a truncation");
    }

    #[tokio::test]
    async fn collect_us_pages_fetches_one_more_page_after_an_exact_fit() {
        // No total count upstream: a full page could be followed by more, so
        // the walk only ends on the (empty) page after it.
        let (pages, requested) = walk(200, 100, 20).await;
        assert_eq!(pages.items.len(), 200, "every record must be collected");
        assert_eq!(requested, [1, 2, 3], "an empty page ends the walk");
        assert!(!pages.truncated, "an empty last page is not a truncation");
    }

    #[tokio::test]
    async fn collect_us_pages_reports_truncation_at_the_page_cap() {
        let (pages, requested) = walk(1000, 100, 3).await;
        assert_eq!(
            pages.items.len(),
            300,
            "only the capped pages are collected"
        );
        assert_eq!(requested, [1, 2, 3], "no page past the cap is requested");
        assert!(
            pages.truncated,
            "a full page at the cap may hide more records"
        );
    }

    #[tokio::test]
    async fn collect_us_pages_propagates_errors() {
        let result: Result<UsPages<usize>, &str> =
            collect_us_pages(100, 20, |_| async { Err("upstream down") }).await;
        assert_eq!(
            result.map(|p| p.items.len()),
            Err("upstream down"),
            "a failed page must fail the call"
        );
    }

    #[test]
    fn a_replace_code_does_not_carry_over_to_another_leg_change() {
        let replace = |extra: serde_json::Value| -> ReplaceOrderParam {
            let mut base = serde_json::json!({
                "order_id": "1", "quantity": "100", "attached_order_type": "STOP_LOSS",
                "attached_stop_loss_id": "9", "attached_quantity": "100"
            });
            if let (Some(b), Some(e)) = (base.as_object_mut(), extra.as_object()) {
                b.extend(e.clone());
            }
            serde_json::from_value(base).expect("the test replace must deserialize")
        };
        let code = replace_scope(&replace(serde_json::json!({}))).code();
        for change in [
            serde_json::json!({"attached_quantity": "1000"}),
            serde_json::json!({"attached_main_id": "2"}),
            serde_json::json!({"attached_market_price": "10"}),
            serde_json::json!({"attached_cancel_all": false}),
        ] {
            assert!(
                replace_scope(&replace(change.clone()))
                    .verify(&code)
                    .is_err(),
                "a code for the previewed leg change must not apply {change}"
            );
        }
    }

    #[test]
    fn a_confirmation_code_does_not_carry_over_to_a_changed_order() {
        let base = serde_json::json!({"order_type": "LO", "submitted_price": "400"});
        let code = submit_scope(&order(base.clone())).code();
        for change in [
            serde_json::json!({"order_type": "MO"}),
            serde_json::json!({"time_in_force": "GTC"}),
            serde_json::json!({"trigger_price": "380"}),
            serde_json::json!({"outside_rth": "ANY_TIME"}),
        ] {
            let mut changed = base.clone();
            if let (Some(c), Some(d)) = (changed.as_object_mut(), change.as_object()) {
                c.extend(d.clone());
            }
            assert!(
                submit_scope(&order(changed)).verify(&code).is_err(),
                "a code for the LO Day preview must not place {change}"
            );
        }
        assert!(
            submit_scope(&order(base.clone())).verify(&code).is_ok(),
            "the same order must still verify"
        );
        let mut keyed = base;
        if let Some(o) = keyed.as_object_mut() {
            o.insert(
                "client_request_id".into(),
                serde_json::json!("key-made-on-execute"),
            );
            o.insert("remark".into(), serde_json::json!("note"));
        }
        assert!(
            submit_scope(&order(keyed)).verify(&code).is_ok(),
            "an idempotency key or remark added on execute must not reject the approved order"
        );
    }

    /// Every value an order parameter's `enum` publishes is one the server
    /// takes: the SDK parses it, and `submit_order`'s normalization keeps it.
    #[test]
    fn every_advertised_order_value_parses() {
        use longbridge::trade::{
            AttachedOrderType, MultiLegStrategy, OrderSide, OrderType, OutsideRTH, TimeInForceType,
        };

        use super::{
            ATTACHED_ACTIVATE_ORDER_TYPE_VALUES, ATTACHED_ORDER_TYPE_VALUES,
            MULTI_LEG_ORDER_TYPE_VALUES, MULTI_LEG_STRATEGY_VALUES, OUTSIDE_RTH_VALUES,
            SIDE_VALUES, TIME_IN_FORCE_VALUES,
        };

        fn parses<T>(field: &str, values: &[&str])
        where
            T: std::str::FromStr + std::fmt::Display,
        {
            for value in values {
                let parsed = value
                    .parse::<T>()
                    .unwrap_or_else(|_| panic!("advertised {field} {value} must parse"));
                assert_eq!(
                    parsed.to_string(),
                    *value,
                    "{field} {value} must parse to its own variant"
                );
            }
        }

        for (field, values) in [
            ("order_type", ORDER_TYPE_VALUES),
            ("side", SIDE_VALUES),
            ("time_in_force", TIME_IN_FORCE_VALUES),
            ("outside_rth", OUTSIDE_RTH_VALUES),
        ] {
            for value in values {
                assert_eq!(
                    canonical_choice(field, value, values).as_deref().ok(),
                    Some(*value),
                    "advertised {field} {value} must normalize to itself"
                );
            }
        }
        parses::<OrderType>("order_type", ORDER_TYPE_VALUES);
        parses::<OrderType>("activate order type", ATTACHED_ACTIVATE_ORDER_TYPE_VALUES);
        parses::<OrderType>("multi-leg order type", MULTI_LEG_ORDER_TYPE_VALUES);
        parses::<OrderSide>("side", SIDE_VALUES);
        parses::<TimeInForceType>("time_in_force", TIME_IN_FORCE_VALUES);
        parses::<OutsideRTH>("outside_rth", OUTSIDE_RTH_VALUES);
        parses::<AttachedOrderType>("attached_order_type", ATTACHED_ORDER_TYPE_VALUES);
        parses::<MultiLegStrategy>("strategy", MULTI_LEG_STRATEGY_VALUES);
    }

    #[test]
    fn canonical_choice_ignores_case_and_lists_choices() {
        assert_eq!(
            canonical_choice("side", "buy", &["Buy", "Sell"]).expect("buy is a side"),
            "Buy",
            "case must not matter"
        );
        assert_eq!(
            canonical_choice("order_type", "lo", ORDER_TYPE_VALUES).expect("lo is an order type"),
            "LO",
            "order types are upper-cased"
        );
        assert_eq!(
            canonical_choice("outside_rth", "any time", super::OUTSIDE_RTH_VALUES)
                .expect("any time is valid"),
            "ANY_TIME",
            "separators must not matter"
        );
        let err =
            canonical_choice("side", "long", &["Buy", "Sell"]).expect_err("long is not a side");
        assert!(
            err.message.contains("expected one of: Buy, Sell"),
            "{}",
            err.message
        );
    }
    use crate::serialize::to_tool_json;

    fn order(extra: serde_json::Value) -> SubmitOrderParam {
        let mut base = serde_json::json!({
            "symbol": "700.HK", "side": "Buy", "submitted_quantity": 100, "time_in_force": "Day"
        });
        if let (Some(b), Some(e)) = (base.as_object_mut(), extra.as_object()) {
            b.extend(e.clone());
        }
        serde_json::from_value(base).expect("the test order must deserialize")
    }

    #[test]
    fn missing_order_fields_follow_the_order_type() {
        assert_eq!(
            missing_order_fields(&order(serde_json::json!({"order_type": "LO"}))),
            ["submitted_price"],
            "a limit order needs a price"
        );
        assert!(
            missing_order_fields(&order(
                serde_json::json!({"order_type": "LO", "submitted_price": 1.5})
            ))
            .is_empty(),
            "a priced limit order is complete"
        );
        assert!(
            missing_order_fields(&order(serde_json::json!({"order_type": "MO"}))).is_empty(),
            "a market order needs no price"
        );
        assert_eq!(
            missing_order_fields(&order(serde_json::json!({"order_type": "TSLPPCT"}))),
            ["trailing_percent", "limit_offset"],
            "a trailing order needs its trail and offset"
        );
        assert_eq!(
            missing_order_fields(&order(
                serde_json::json!({"order_type": "MO", "time_in_force": "GTD"})
            )),
            ["expire_date"],
            "a GTD order needs an expiry"
        );
    }

    /// Simulate the raw JSON that the Longbridge SDK's `FundPositionsResponse`
    /// would produce after serde serialization, then verify that `to_tool_json`
    /// transforms it correctly.
    #[allow(clippy::too_many_arguments)]
    fn sdk_fund_positions_json(
        account_channel: &str,
        counter_id: &str,
        symbol_name: &str,
        currency: &str,
        holding_units: &str,
        current_nav: &str,
        cost_nav: &str,
        nav_day: &str,
    ) -> serde_json::Value {
        serde_json::json!({
            "list": [{
                "account_channel": account_channel,
                "fund_info": [{
                    "counter_id": counter_id,
                    "symbol_name": symbol_name,
                    "currency": currency,
                    "holding_units": holding_units,
                    "current_net_asset_value": current_nav,
                    "cost_net_asset_value": cost_nav,
                    "net_asset_value_day": nav_day
                }]
            }]
        })
    }

    #[test]
    fn fund_positions_all_fields_present() {
        let input = sdk_fund_positions_json(
            "lb",
            "HK0000038064",
            "高腾微金美元货币基金A",
            "USD",
            "1447.29",
            "15.22",
            "14.50",
            "2026-05-29T00:00:00Z",
        );
        let output = to_tool_json(&input).unwrap();
        let v: serde_json::Value = serde_json::from_str(&output).unwrap();
        let pos = &v["list"][0]["fund_info"][0];

        assert_eq!(
            pos["counter_id"], "HK0000038064",
            "counter_id mismatch: {output}"
        );
        assert_eq!(
            pos["symbol_name"], "高腾微金美元货币基金A",
            "symbol_name mismatch: {output}"
        );
        assert_eq!(pos["currency"], "USD", "currency mismatch: {output}");
        assert_eq!(
            pos["holding_units"], "1447.29",
            "holding_units mismatch: {output}"
        );
        assert_eq!(
            pos["current_net_asset_value"], "15.22",
            "current_net_asset_value mismatch: {output}"
        );
        assert_eq!(
            pos["cost_net_asset_value"], "14.50",
            "cost_net_asset_value mismatch: {output}"
        );
        assert_eq!(
            pos["net_asset_value_day"], "2026-05-29T00:00:00Z",
            "net_asset_value_day mismatch: {output}"
        );
    }

    /// `account_channel` must be nulled by the transform regardless of the
    /// value returned by the SDK (privacy requirement).
    #[test]
    fn fund_positions_account_channel_nulled() {
        let input = sdk_fund_positions_json(
            "lb",
            "HK0000038064",
            "高腾微金美元货币基金A",
            "USD",
            "1447.29",
            "15.22",
            "14.50",
            "2026-05-29T00:00:00Z",
        );
        let output = to_tool_json(&input).unwrap();
        let v: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert!(
            v["list"][0]["account_channel"].is_null(),
            "account_channel should be null, got: {output}"
        );
    }

    /// Regression: when the backend returns empty strings for `symbol_name` /
    /// `currency` and "0" for numeric fields, the response must still be valid
    /// JSON with those exact values preserved (not dropped or replaced).
    #[test]
    fn fund_positions_empty_fields_preserved() {
        let input = sdk_fund_positions_json(
            "lb",
            "HK0000038064",
            "",
            "",
            "0",
            "15.22",
            "0",
            "2026-05-29T00:00:00Z",
        );
        let output = to_tool_json(&input).unwrap();
        let v: serde_json::Value = serde_json::from_str(&output).unwrap();
        let pos = &v["list"][0]["fund_info"][0];

        assert_eq!(
            pos["symbol_name"], "",
            "symbol_name should be empty string: {output}"
        );
        assert_eq!(
            pos["currency"], "",
            "currency should be empty string: {output}"
        );
        assert_eq!(
            pos["holding_units"], "0",
            "holding_units should be \"0\": {output}"
        );
        assert_eq!(
            pos["cost_net_asset_value"], "0",
            "cost_nav should be \"0\": {output}"
        );
    }

    /// An account with no fund positions at all should produce `{"list": []}`.
    #[test]
    fn fund_positions_empty_list() {
        let input = serde_json::json!({ "list": [] });
        let output = to_tool_json(&input).unwrap();
        let v: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(v["list"], serde_json::json!([]), "got: {output}");
    }
}

/// AP output goldens: these tools gained a US variant, and their AP output
/// must stay byte-for-byte what it was. Each fixture is a raw AP response
/// run through the same post-processing and serializer the AP path uses.
#[cfg(test)]
mod ap_output_tests {
    use longbridge::trade::{
        AccountBalance, CashFlow, Order, OrderDetail, RiskAssessment, StockPositionsResponse,
    };
    use serde::de::DeserializeOwned;
    use serde_json::Value;

    use super::{
        ApPage, HistoryOrdersParam, OrderPageParam, TodayOrdersParam, ap_account_balance_json,
        ap_order_detail_json, ap_orders_json, ap_stock_positions_json, risk_assessment_json,
    };
    use crate::serialize::to_tool_json;

    fn fixture<T>(text: &str) -> T
    where
        T: DeserializeOwned,
    {
        serde_json::from_str(text).expect("AP fixture deserializes as the SDK type")
    }

    /// What the model receives: `tool_json`'s serializer over `value`.
    fn rendered<T>(value: &T) -> Value
    where
        T: serde::Serialize,
    {
        let json = to_tool_json(value).expect("tool JSON serializes");
        serde_json::from_str(&json).expect("tool JSON parses")
    }

    fn assert_golden(name: &str, actual: Value, golden: &str) {
        let expected: Value = serde_json::from_str(golden).expect("golden is valid JSON");
        assert_eq!(
            actual,
            expected,
            "AP `{name}` output changed:\n{}",
            serde_json::to_string_pretty(&actual).unwrap_or_default()
        );
    }

    #[test]
    fn ap_account_balance_output_is_unchanged() {
        let result: Vec<AccountBalance> = fixture(include_str!("fixtures/ap/account_balance.json"));
        let value = ap_account_balance_json(&result).expect("AP balance serializes");
        assert_golden(
            "account_balance",
            rendered(&value),
            include_str!("fixtures/ap/account_balance.expected.json"),
        );
    }

    #[test]
    fn ap_stock_positions_output_is_unchanged() {
        let result: StockPositionsResponse =
            fixture(include_str!("fixtures/ap/stock_positions.json"));
        let value = ap_stock_positions_json(&result).expect("AP positions serialize");
        assert_golden(
            "stock_positions",
            rendered(&value),
            include_str!("fixtures/ap/stock_positions.expected.json"),
        );
    }

    #[test]
    fn ap_cash_flow_output_is_unchanged() {
        let result: Vec<CashFlow> = fixture(include_str!("fixtures/ap/cash_flow.json"));
        assert_golden(
            "cash_flow",
            rendered(&result),
            include_str!("fixtures/ap/cash_flow.expected.json"),
        );
    }

    #[test]
    fn ap_orders_output_is_unchanged() {
        let result: Vec<Order> = fixture(include_str!("fixtures/ap/orders.json"));
        let value = ap_orders_json(&result).expect("AP orders serialize");
        assert_golden(
            "orders",
            rendered(&value),
            include_str!("fixtures/ap/orders.expected.json"),
        );
    }

    #[test]
    fn ap_order_detail_output_is_unchanged() {
        let result: OrderDetail = fixture(include_str!("fixtures/ap/order_detail.json"));
        let value = ap_order_detail_json(&result).expect("AP order detail serializes");
        assert_golden(
            "order_detail",
            rendered(&value),
            include_str!("fixtures/ap/order_detail.expected.json"),
        );
    }

    #[test]
    fn risk_assessment_output_is_unchanged() {
        let result: RiskAssessment = fixture(include_str!("fixtures/ap/risk_assessment.json"));
        let json = risk_assessment_json(&result).expect("risk assessment serializes");
        assert_golden(
            "risk_assessment",
            serde_json::from_str(&json).expect("risk assessment JSON parses"),
            include_str!("fixtures/ap/risk_assessment.expected.json"),
        );
    }

    /// `pi_end_at` is passed through as the server sent it: neither the `0`
    /// "not set" value nor a set value is reinterpreted as a unix timestamp.
    #[test]
    fn risk_assessment_keeps_pi_end_at_raw() {
        for raw in [0_i64, 1_790_000_000] {
            let result = RiskAssessment {
                pi_end_at: raw,
                ..RiskAssessment::default()
            };
            let json = risk_assessment_json(&result).expect("risk assessment serializes");
            let value: Value = serde_json::from_str(&json).expect("risk assessment JSON parses");
            assert_eq!(
                value["pi_end_at"],
                Value::from(raw),
                "pi_end_at must stay the raw server number"
            );
        }
    }

    #[test]
    fn order_lists_filter_by_side_and_page_for_ap_accounts() {
        let orders = serde_json::json!([
            {"order_id": "1", "side": "Buy"},
            {"order_id": "2", "side": "Sell"},
            {"order_id": "3", "side": "Buy"},
            {"order_id": "4", "side": "Buy"},
        ]);
        let param: TodayOrdersParam =
            serde_json::from_value(serde_json::json!({"side": "buy", "page": 2, "page_size": 2}))
                .expect("order paging params deserialize");
        assert_eq!(
            param.page.apply_to_ap(orders.clone()),
            (
                serde_json::json!([{"order_id": "4", "side": "Buy"}]),
                Some(ApPage {
                    page: 2,
                    page_size: 2,
                    total: 3,
                    has_more: false
                })
            ),
            "side filters before paging, and a cut list reports its page"
        );
        let first: TodayOrdersParam = serde_json::from_value(serde_json::json!({"page_size": 3}))
            .expect("page_size alone deserializes");
        let (_, paging) = first.page.apply_to_ap(orders.clone());
        assert_eq!(
            paging,
            Some(ApPage {
                page: 1,
                page_size: 3,
                total: 4,
                has_more: true
            }),
            "page_size alone pages from the first page and says more remain"
        );
        let all = OrderPageParam::default();
        assert_eq!(
            all.apply_to_ap(orders.clone()),
            (orders.clone(), None),
            "no filter keeps every order"
        );
    }

    #[test]
    fn us_only_paging_names_are_ignored_for_ap_accounts() {
        let orders = serde_json::json!([
            {"order_id": "1", "side": "Buy"},
            {"order_id": "2", "side": "Sell"},
        ]);
        let older: HistoryOrdersParam = serde_json::from_value(serde_json::json!({
            "start_time": "2026-01-01", "end_time": "2026-01-02",
            "us_page": 2, "us_limit": 1, "us_action": "Sell"
        }))
        .expect("the US-only names still deserialize");
        assert_eq!(
            older.page.apply_to_ap(orders.clone()),
            (orders, None),
            "on AP every order comes back, unfiltered, as before"
        );
        assert_eq!(
            (older.page.us_page(), older.page.us_page_size()),
            (Some(2), Some(1)),
            "the US path still reads us_page and us_limit"
        );
        assert_eq!(
            older.page.us_side(),
            longbridge::trade::OrderSide::Sell,
            "the US path still filters by us_action"
        );
        let both: HistoryOrdersParam = serde_json::from_value(serde_json::json!({
            "start_time": "2026-01-01", "end_time": "2026-01-02",
            "page": 3, "us_page": 2, "side": "Buy", "us_action": "Sell"
        }))
        .expect("current and US-only names together deserialize");
        assert_eq!(both.page.us_page(), Some(3), "page wins over us_page");
        assert_eq!(
            both.page.us_side(),
            longbridge::trade::OrderSide::Buy,
            "side wins over us_action"
        );
    }
}

#[cfg(test)]
mod delayed_until_tests {
    use super::{
        ReplaceOrderParam, SubmitOrderParam, delayed_order_types, delayed_replace_missing,
        exchange_time, is_delayed_clear, is_delayed_none, parse_delayed_until, replace_options,
        rfc3339_utc, submit_options, submit_scope,
    };

    fn in_three_days() -> i64 {
        (time::OffsetDateTime::now_utc() + time::Duration::days(3)).unix_timestamp()
    }

    fn submit(delayed: Option<&str>) -> SubmitOrderParam {
        let mut v = serde_json::json!({
            "symbol": "700.HK",
            "order_type": "lo",
            "side": "buy",
            "submitted_quantity": "100",
            "time_in_force": "day",
            "submitted_price": "400",
        });
        if let Some(d) = delayed {
            v["delayed_until"] = serde_json::json!(d);
        }
        serde_json::from_value(v).expect("the order must deserialize")
    }

    fn replace(delayed: &str) -> ReplaceOrderParam {
        serde_json::from_value(serde_json::json!({
            "order_id": "1",
            "quantity": "100",
            "price": "400",
            "delayed_until": delayed,
        }))
        .expect("the replace must deserialize")
    }

    /// Upstream answers 602001 when a time change leaves out the order's
    /// price fields (checked on HK and US accounts: LO needs price, MIT needs
    /// trigger_price); a market order needs neither.
    #[test]
    fn a_time_change_names_the_price_fields_it_needs() {
        assert_eq!(delayed_replace_missing("LO", false, false), ["price"]);
        assert_eq!(
            delayed_replace_missing("MIT", true, false),
            ["trigger_price"]
        );
        assert_eq!(
            delayed_replace_missing("LIT", false, false),
            ["price", "trigger_price"]
        );
        assert!(delayed_replace_missing("LO", true, false).is_empty());
        assert!(delayed_replace_missing("MIT", false, true).is_empty());
        assert!(delayed_replace_missing("MO", false, false).is_empty());
    }

    #[test]
    fn submit_sends_the_time_it_previews() {
        let at = in_three_days();
        let mut p = submit(Some(&at.to_string()));
        let (opts, parsed) = submit_options(&mut p).expect("a delayed LO must build");
        let sent = serde_json::to_value(&opts).expect("the options must serialize");
        assert_eq!(sent["delayed_until"], serde_json::json!(at));
        assert_eq!(parsed.map(|t| t.unix_timestamp()), Some(at));
        assert_eq!(
            p.delayed_until.as_deref(),
            parsed.map(rfc3339_utc).as_deref(),
            "the preview shows the time that is sent"
        );

        for regular in [None, Some("0")] {
            let mut p = submit(regular);
            let (opts, parsed) = submit_options(&mut p).expect("a regular LO must build");
            let sent = serde_json::to_value(&opts).expect("the options must serialize");
            assert!(sent.get("delayed_until").is_none(), "{regular:?}: {sent}");
            assert!(parsed.is_none() && p.delayed_until.is_none());
        }
    }

    #[test]
    fn submit_refuses_a_type_the_market_cannot_delay() {
        let mut p = submit(Some(&in_three_days().to_string()));
        p.order_type = "TSLPAMT".to_string();
        let err = submit_options(&mut p).expect_err("a trailing order cannot be delayed");
        assert!(err.message.contains("time-condition"), "{}", err.message);
    }

    #[test]
    fn replace_sends_a_new_time_or_the_clear_marker() {
        let at = in_three_days();
        let (opts, parsed) =
            replace_options(&mut replace(&at.to_string())).expect("a new time must build");
        let sent = serde_json::to_value(&opts).expect("the options must serialize");
        assert_eq!(sent["delayed_until"], serde_json::json!(at));
        assert_eq!(parsed.map(|t| t.unix_timestamp()), Some(at));

        for clear in ["clear", "1"] {
            let mut p = replace(clear);
            let (opts, parsed) = replace_options(&mut p).expect("clear must build");
            let sent = serde_json::to_value(&opts).expect("the options must serialize");
            assert_eq!(sent["delayed_until"], serde_json::json!(1), "{clear}");
            assert!(parsed.is_none());
            assert_eq!(p.delayed_until.as_deref(), Some("clear"));
        }

        let mut p = replace("0");
        let (opts, _) = replace_options(&mut p).expect("0 must build");
        let sent = serde_json::to_value(&opts).expect("the options must serialize");
        assert!(
            sent.get("delayed_until").is_none(),
            "0 keeps the time: {sent}"
        );
    }

    #[test]
    fn the_openapi_zero_and_one_keep_their_meaning() {
        assert!(is_delayed_none("0"), "0 is a regular order / keep the time");
        assert!(is_delayed_clear("1"), "1 clears the time on replace");
        assert!(is_delayed_clear(" Clear "), "clear is case-insensitive");
        assert!(!is_delayed_none("1767225600"));
        assert!(!is_delayed_clear("1767225600"));
    }

    #[test]
    fn order_types_follow_the_market() {
        assert!(delayed_order_types("700.HK").contains(&"ELO"));
        assert!(!delayed_order_types("AAPL.US").contains(&"ELO"));
        assert!(delayed_order_types("AAPL.US").contains(&"MIT"));
        assert_eq!(delayed_order_types("BTCUSD.HAS"), &["LO", "MO"]);
    }

    #[test]
    fn the_preview_shows_the_exchange_clock() {
        let at = time::macros::datetime!(2026-12-16 01:30 UTC);
        assert_eq!(
            exchange_time(at, "700.HK").as_deref(),
            Some("2026-12-16T09:30:00+08:00")
        );
        // December is EST (UTC-5) in New York.
        assert_eq!(
            exchange_time(at, "AAPL.US").as_deref(),
            Some("2026-12-15T20:30:00-05:00")
        );
        assert_eq!(exchange_time(at, "BTCUSD.HAS"), None);
    }

    fn ahead(days: i64) -> time::OffsetDateTime {
        time::OffsetDateTime::now_utc() + time::Duration::days(days)
    }

    #[test]
    fn unix_seconds_and_rfc3339_name_the_same_time() {
        let at = ahead(3)
            .replace_nanosecond(0)
            .expect("zero nanoseconds is valid");
        let from_secs = parse_delayed_until(&at.unix_timestamp().to_string())
            .expect("Unix seconds three days ahead must parse");
        let hk = at
            .to_offset(time::macros::offset!(+8))
            .format(&time::format_description::well_known::Rfc3339)
            .expect("an RFC3339 datetime must format");
        let from_rfc = parse_delayed_until(&hk).expect("an RFC3339 datetime must parse");
        assert_eq!(from_secs, from_rfc, "both spellings must be one instant");
        assert_eq!(rfc3339_utc(from_secs), rfc3339_utc(from_rfc));
        assert!(rfc3339_utc(from_rfc).ends_with('Z'), "previews show UTC");
    }

    #[test]
    fn past_far_and_malformed_times_are_refused() {
        let past = ahead(-1).unix_timestamp().to_string();
        let err = parse_delayed_until(&past).expect_err("a past time must be refused");
        assert!(err.message.contains("not in the future"), "{}", err.message);

        let far = ahead(91).unix_timestamp().to_string();
        let err = parse_delayed_until(&far).expect_err("91 days ahead must be refused");
        assert!(err.message.contains("90 days"), "{}", err.message);

        for raw in ["tomorrow", "2026-12-16", "2026-12-16T09:30:00", ""] {
            let err =
                parse_delayed_until(raw).expect_err("a value without an instant must be refused");
            assert!(
                err.message.contains("delayed_until"),
                "{raw}: {}",
                err.message
            );
        }
    }

    #[test]
    fn the_confirmation_code_covers_the_submit_time() {
        let order = |delayed: Option<&str>| -> SubmitOrderParam {
            let mut v = serde_json::json!({
                "symbol": "700.HK",
                "order_type": "LO",
                "side": "Buy",
                "submitted_quantity": "100",
                "time_in_force": "Day",
                "submitted_price": "400",
            });
            if let Some(d) = delayed {
                v["delayed_until"] = serde_json::json!(d);
            }
            serde_json::from_value(v).expect("the order must deserialize")
        };
        let plain = submit_scope(&order(None));
        let first = submit_scope(&order(Some("2026-12-16T01:30:00Z")));
        let second = submit_scope(&order(Some("2026-12-17T01:30:00Z")));
        assert_ne!(
            plain, first,
            "a code for a regular order must not place a delayed one"
        );
        assert_ne!(first, second, "a code for one time must not place another");
    }
}

#[cfg(test)]
mod estimate_multileg_tests {
    use longbridge::trade::{MultiLegStrategy, OrderType};

    use super::{
        EstimateMultiLegParam, EstimateMultiLegQtyParam, ensure_usable_estimate,
        estimate_multileg_options, parse_multileg_order_type, parse_multileg_strategy,
    };

    fn param(
        side: &str,
        order_type: &str,
        qty: &str,
        price: Option<&str>,
    ) -> EstimateMultiLegQtyParam {
        EstimateMultiLegQtyParam {
            side: side.into(),
            order_type: order_type.into(),
            submitted_quantity: qty.into(),
            strategy: "vertical_call_spread".into(),
            legs: ["QQQ270115C760000.US", "QQQ270115C765000.US"]
                .map(|symbol| EstimateMultiLegParam {
                    symbol: symbol.into(),
                })
                .into(),
            submitted_price: price.map(Into::into),
        }
    }

    #[test]
    fn options_validate_side_quantity_and_price() {
        assert!(estimate_multileg_options(param("buy", "lo", "1", Some("1.5"))).is_ok());
        assert!(estimate_multileg_options(param("SELL", "MO", "2", None)).is_ok());
        // `Unknown` parses as an OrderSide variant but is not a real side.
        let err = estimate_multileg_options(param("Unknown", "LO", "1", Some("1"))).unwrap_err();
        assert!(err.message.contains("Buy or Sell"), "{}", err.message);
        for qty in ["0", "-1"] {
            let err = estimate_multileg_options(param("Buy", "LO", qty, Some("1"))).unwrap_err();
            assert!(err.message.contains("greater than 0"), "{}", err.message);
        }
        let err = estimate_multileg_options(param("Buy", "LO", "1", None)).unwrap_err();
        assert!(
            err.message.contains("submitted_price is required"),
            "{}",
            err.message
        );
    }

    #[test]
    fn rejects_sentinel_estimate() {
        let parse = |qty: &str| -> longbridge::trade::EstimateMultiLegAvailableQuantityResponse {
            serde_json::from_value(serde_json::json!({
                "max_open_qty": qty,
                "unit_margin": "0.00",
                "initial_margin_change": "0.00",
                "maintenance_margin_change": "0.00",
            }))
            .unwrap()
        };
        assert!(ensure_usable_estimate(&parse("9223372036854775807")).is_err());
        assert!(ensure_usable_estimate(&parse("46003")).is_ok());
    }

    #[test]
    fn strategy_parse_is_lenient() {
        for s in [
            "VerticalCallSpread",
            "verticalcallspread",
            "vertical_call_spread",
            "Vertical-Call-Spread",
            " verticalCallSpread",
        ] {
            assert_eq!(
                parse_multileg_strategy(s).unwrap(),
                MultiLegStrategy::VerticalCallSpread,
                "{s}"
            );
        }
        assert_eq!(
            parse_multileg_strategy("calendar_put_spread").unwrap(),
            MultiLegStrategy::CalendarPutSpread
        );
    }

    #[test]
    fn strategy_parse_error_lists_valid_values() {
        let err = parse_multileg_strategy("IronCondor").unwrap_err();
        assert!(err.message.contains("IronCondor"));
        assert!(err.message.contains("VerticalCallSpread"));
        assert!(err.message.contains("CalendarPutSpread"));
        // `Unknown` is a placeholder variant, not a strategy a caller may send.
        assert!(parse_multileg_strategy("Unknown").is_err());
    }

    #[test]
    fn only_lo_and_mo_are_accepted() {
        assert_eq!(parse_multileg_order_type(" lo ").unwrap(), OrderType::LO);
        assert_eq!(parse_multileg_order_type("MO").unwrap(), OrderType::MO);
        for other in ["ELO", "ALO", "AO", "ODD", "SLO", "LIT", "MIT", ""] {
            let err = parse_multileg_order_type(other).unwrap_err();
            assert!(err.message.contains("only LO"), "{other}: {}", err.message);
        }
        assert!(estimate_multileg_options(param("Buy", "ELO", "1", Some("1"))).is_err());
    }
}
