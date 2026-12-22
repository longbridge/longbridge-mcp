//! Typed output schemas for the IPO, stock-screener, and community-sharelist
//! tool families ("discovery" tools).
//!
//! Mirrors the shape produced by each tool *after* its post-transform pipeline
//! runs (snake_case + RFC3339 + `Decimal`→`String`).
//! Most tools here are HTTP passthroughs whose full upstream payload is not
//! statically known, so every struct below intentionally models only the
//! subset of fields named in the tool's `description`. All such fields are
//! `Option` because the passthrough may omit them, and callers should treat
//! these schemas as a documented subset rather than an exhaustive contract.
//!
//! MCP requires `outputSchema` roots to be JSON objects, so only object-rooted
//! responses get a struct here. Write tools that return an unspecified
//! "upstream API response" are deliberately omitted.

use std::collections::BTreeMap;

use rmcp::schemars::JsonSchema;
use rmcp::serde::Serialize;

/// One IPO in `ipo_subscriptions`. Prices and amounts are strings; empty
/// strings are dropped.
#[derive(Debug, Serialize, JsonSchema)]
pub struct IpoSubscriptionItem {
    /// Security symbol, e.g. "6157.HK".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Exchange code, e.g. "06157".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Display name of the security.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Business description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Security type, as upstream labels it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub security_type: Option<String>,
    /// Issue price, or a range such as "3.920 ~ 5.070".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_price: Option<String>,
    /// Cash needed for the minimum subscription, decimal string in
    /// `currency`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entrance_fee: Option<String>,
    /// Cash needed for the minimum subscription when financed, decimal
    /// string in `currency`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub financing_entrance_fee: Option<String>,
    /// Subscription currency, e.g. "HKD".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Minimum number of shares per subscription.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_sub_num: Option<i64>,
    /// Shares offered, as upstream formats it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub share_planned: Option<String>,
    /// Planned proceeds, as upstream formats it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proceeds_planned: Option<String>,
    /// Last subscription day, `yyyy-mm-dd` (e.g. "2026-10-20").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sub_end_date: Option<String>,
    /// Subscription cut-off, RFC3339 UTC (converted from unix seconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sub_deadline: Option<String>,
    /// Days left to subscribe.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_day: Option<i64>,
    /// Seconds left to subscribe, as an integer string.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_second: Option<String>,
    /// Cut-off notice text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cut_off_notice: Option<String>,
    /// Whether the subscription window has opened.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub begin: Option<bool>,
    /// Subscription state code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<i64>,
    /// Subscription stage code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_stage: Option<i64>,
    /// Final state code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_state: Option<i64>,
    /// Subscription methods offered, as upstream labels them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sub_method: Option<String>,
    /// Number of subscribers so far, as upstream formats it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sub_apply: Option<String>,
    /// Oversubscription multiple, as upstream formats it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sub_multiple: Option<String>,
    /// Margin-financed subscription amount, as upstream formats it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub margin_sub: Option<String>,
    /// Margin oversubscription multiple, as upstream formats it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub margin_multiple: Option<String>,
    /// Forecast allotment rate, as upstream formats it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_forcast: Option<String>,
    /// The account's subscription order id, when it has subscribed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    /// Upstream sort key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort: Option<String>,
    /// Promotional tags, e.g. financing terms.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
}

/// One market side of `ipo_subscriptions`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct IpoSubscriptionFeed {
    /// IPOs open for subscription in this market.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list: Option<Vec<IpoSubscriptionItem>>,
}

/// Returned by `ipo_subscriptions`: the HK and US feeds under `{hk, us}`.
/// A side is null when that market's list could not be fetched (named in
/// `unavailable`) or upstream sent nothing.
#[derive(Debug, Serialize, JsonSchema)]
pub struct IpoSubscriptionsResponse {
    /// Hong Kong subscription / pre-filing feed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hk: Option<IpoSubscriptionFeed>,
    /// US subscription / pre-filing feed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub us: Option<IpoSubscriptionFeed>,
    /// Present only when one market failed: market key (`hk` / `us`) to
    /// the reason its list is missing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<BTreeMap<String, String>>,
}

/// One IPO in `ipo_calendar`. Milestone dates are RFC3339.
#[derive(Debug, Serialize, JsonSchema)]
pub struct IpoCalendarItem {
    /// Security symbol, e.g. "6157.HK".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Exchange code, e.g. "06157".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Display name of the security.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Subscription start.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sub_date: Option<String>,
    /// Subscription end.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sub_end_date: Option<String>,
    /// Allotment result date.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_date: Option<String>,
    /// Grey-market (dark pool) trading date.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mart_date: Option<String>,
    /// Listing date.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipo_date: Option<String>,
    /// IPO state code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<i64>,
    /// IPO stage code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_stage: Option<i64>,
    /// Display tags.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
}

/// Returned by `ipo_calendar`: counts by stage plus the calendar entries.
#[derive(Debug, Serialize, JsonSchema)]
pub struct IpoCalendarResponse {
    /// IPOs in subscription.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sub_num: Option<i64>,
    /// IPOs awaiting allotment results.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub win_num: Option<i64>,
    /// IPOs in grey-market trading.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preipo_num: Option<i64>,
    /// IPOs listing soon.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipo_num: Option<i64>,
    /// Snapshot time (RFC3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// Calendar entries for upcoming and recent IPOs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list: Option<Vec<IpoCalendarItem>>,
}

/// One recently listed IPO in `ipo_listed`. Prices are decimal strings.
#[derive(Debug, Serialize, JsonSchema)]
pub struct IpoListedItem {
    /// Security symbol, e.g. "2636.HK".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Exchange code, e.g. "02636".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Display name of the security.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Business description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Listing date, `yyyy-mm-dd` when upstream sends a date.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipo_date: Option<String>,
    /// Issue price.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_price: Option<String>,
    /// Previous close.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prev_close: Option<String>,
    /// Latest price.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_done: Option<String>,
    /// Change since listing versus the issue price, decimal string as
    /// upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipo_change: Option<String>,
    /// Grey-market change versus the issue price, decimal string as
    /// upstream sends it. HK only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preipo_change: Option<String>,
    /// Turnover, decimal string.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<String>,
    /// Whether today is the listing day.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listed_day: Option<bool>,
    /// US only: the account's subscription order id for this IPO (may be
    /// empty).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    /// US only: the account's subscription state code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sub_state: Option<i64>,
    /// US only: shares the account was allotted, as a string.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub win_qty: Option<String>,
}

/// One market side of `ipo_listed`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct IpoListedMarketFeed {
    /// Total recently listed IPOs in this market.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<i64>,
    /// Recently listed IPOs for this page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list: Option<Vec<IpoListedItem>>,
}

/// Returned by `ipo_listed`: the HK and US feeds under `{hk, us}`.
/// A side is null when that market's list could not be fetched (named in
/// `unavailable`) or upstream sent nothing.
#[derive(Debug, Serialize, JsonSchema)]
pub struct IpoListedResponse {
    /// Hong Kong recently-listed feed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hk: Option<IpoListedMarketFeed>,
    /// US recently-listed feed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub us: Option<IpoListedMarketFeed>,
    /// Present only when one market failed: market key (`hk` / `us`) to
    /// the reason its list is missing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<BTreeMap<String, String>>,
}

/// Returned by `ipo_detail`: the IPO profile and its timeline. Empty
/// strings, nulls and empty arrays are dropped.
#[derive(Debug, Serialize, JsonSchema)]
pub struct IpoDetailResponse {
    /// The requested symbol.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Market of the IPO, upper case (`HK` / `US`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market: Option<String>,
    /// The profile of the IPO in its own market.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<IpoDetailProfile>,
    /// Subscription-to-listing timeline.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeline: Option<IpoDetailTimeline>,
}

/// `profile` of `ipo_detail`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct IpoDetailProfile {
    /// Company name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Business overview.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Industry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub industry: Option<String>,
    /// Final issue price, decimal string in `issue_currency`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_price: Option<String>,
    /// Offer price, or price range, as upstream formats it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offer_price: Option<String>,
    /// Low end of the offer price range, decimal string.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offer_price_min: Option<String>,
    /// High end of the offer price range, decimal string.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offer_price_max: Option<String>,
    /// Currency of the issue prices.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_currency: Option<String>,
    /// Board lot size in shares.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trade_unit: Option<i64>,
    /// Minimum number of shares per subscription.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_sub_num: Option<i64>,
    /// Listing date, RFC3339 with offset in the exchange's local time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipo_date: Option<String>,
    /// HK grey-market session start, RFC3339 with offset in the exchange's
    /// local time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mart_begin: Option<String>,
    /// HK grey-market session end, RFC3339 with offset in the exchange's
    /// local time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mart_end: Option<String>,
    /// Sponsors.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sponsor: Option<Vec<String>>,
    /// Underwriters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub underwriter: Option<Vec<String>>,
    /// Prospectus URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prospectus: Option<String>,
    /// Intended use of proceeds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rec_purposes: Option<String>,
    /// Link to the recommendation / research page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recommend_url: Option<String>,
}

/// `timeline` of `ipo_detail`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct IpoDetailTimeline {
    /// Milestones in order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<Vec<IpoDetailStep>>,
    /// Last day to pay for a subscription, as upstream formats it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pay_end_date: Option<String>,
    /// Display tags.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
}

/// One milestone in `ipo_detail`'s `timeline.steps`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct IpoDetailStep {
    /// Milestone name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    /// Milestone time, display string as upstream formats it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
    /// Whether the milestone has been reached.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reached: Option<bool>,
    /// Extra explanation of the milestone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
}

/// A single IPO order entry. Subset of upstream fields; amount fields are
/// stringified by the transform pipeline and `submitted_at` is RFC3339.
#[derive(Debug, Serialize, JsonSchema)]
pub struct IpoOrderItem {
    /// IPO order ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    /// Security symbol, e.g. "6871.HK".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Market code, e.g. "HK" / "US".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market: Option<String>,
    /// Subscription quantity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity: Option<String>,
    /// Total subscription amount (stringified decimal).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_amount: Option<String>,
    /// Order status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Order submission time (RFC3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submitted_at: Option<String>,
}

/// One side of the IPO orders feed (active or historical): `orders[]`, plus
/// `has_more` on the paginated history feed.
#[derive(Debug, Serialize, JsonSchema)]
pub struct IpoOrdersFeed {
    /// IPO order entries (documented subset of upstream fields).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orders: Option<Vec<IpoOrderItem>>,
    /// Whether more history pages exist (history feed only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_more: Option<bool>,
}

/// Returned by `ipo_orders`. Active orders and order history combined under an
/// `{orders, history}` wrapper object built by the tool.
#[derive(Debug, Serialize, JsonSchema)]
pub struct IpoOrdersResponse {
    /// Active IPO orders feed.
    pub orders: IpoOrdersFeed,
    /// Historical IPO orders feed.
    pub history: IpoOrdersFeed,
}

/// Returned by `ipo_order_detail`. Passthrough of a single IPO order; the
/// documented subset is typed here. Amount fields are stringified decimals and
/// `submitted_at` is RFC3339.
#[derive(Debug, Serialize, JsonSchema)]
pub struct IpoOrderDetailResponse {
    /// IPO order ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    /// Security symbol, e.g. "6871.HK".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Market code, e.g. "HK" / "US".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market: Option<String>,
    /// Subscription quantity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity: Option<String>,
    /// Allotted quantity after the IPO drawing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allotted_quantity: Option<String>,
    /// Total subscription amount (stringified decimal).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_amount: Option<String>,
    /// Order status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Order submission time (RFC3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub submitted_at: Option<String>,
}

/// One IPO in the profit/loss breakdown. Amounts are strings; rates are
/// fractions (0.2296 = 22.96%).
#[derive(Debug, Serialize, JsonSchema)]
pub struct IpoProfitLossItem {
    /// Security symbol, e.g. "9611.HK".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Display name of the security.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stock_name: Option<String>,
    /// Market code, e.g. "HK".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market: Option<String>,
    /// Subscription date, `yyyy-mm-dd`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipo_dt: Option<String>,
    /// Whether shares were allotted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_lucky: Option<bool>,
    /// Profit or loss on this IPO.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profit: Option<String>,
    /// Profit rate on this IPO (fraction).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profit_rate: Option<String>,
}

/// Totals of the IPO profit/loss feed. Amounts are strings; rates are
/// fractions.
#[derive(Debug, Serialize, JsonSchema)]
pub struct IpoProfitLossSummary {
    /// Period covered, e.g. "all".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub period: Option<String>,
    /// Net profit across all IPOs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sum_profit: Option<String>,
    /// Net profit rate (fraction).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sum_profit_rate: Option<String>,
    /// Total gain on profitable IPOs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profit_amount: Option<String>,
    /// Share of IPOs that made money (fraction).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profit_percentage: Option<String>,
    /// Total loss on losing IPOs (negative).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deficit_amount: Option<String>,
    /// Share of IPOs that lost money (fraction).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deficit_percentage: Option<String>,
    /// Value of IPO shares still held.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holding_value: Option<String>,
    /// Proceeds of IPO shares sold.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sold_value: Option<String>,
    /// Total cost of allotted IPOs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipo_cost: Option<String>,
    /// Allotment rate (fraction).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lucky_ipo_rate: Option<String>,
    /// Return on allotted IPOs (fraction).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lucky_ipo_earning_rate: Option<String>,
    /// Whether any IPO shares were traded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_traded: Option<bool>,
    /// Last update (RFC3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

/// The per-stock side of the IPO profit/loss feed.
#[derive(Debug, Serialize, JsonSchema)]
pub struct IpoProfitLossItems {
    /// Per-IPO profit/loss entries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipo_stocks: Option<Vec<IpoProfitLossItem>>,
}

/// Returned by `ipo_profit_loss`: `{summary, items}` built by the tool.
#[derive(Debug, Serialize, JsonSchema)]
pub struct IpoProfitLossResponse {
    /// Aggregate profit/loss totals.
    pub summary: IpoProfitLossSummary,
    /// Per-IPO breakdown.
    pub items: IpoProfitLossItems,
}

/// A single screener strategy entry. Passthrough of the upstream strategy
/// with the `filter_` prefix stripped from condition keys and empty strings
/// dropped; every field is optional.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ScreenerStrategyItem {
    /// Strategy ID. Pass to `screener_search` `strategy_id` to run, or to
    /// `screener_strategy` to inspect the filter conditions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Strategy display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Strategy description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Market the strategy targets, e.g. "US" / "HK" / "CN" / "SG".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market: Option<String>,
    /// Trailing three-month change of the strategy's picks (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub three_months_chg: Option<String>,
    /// Risk level code (server-defined).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub risk: Option<i64>,
    /// Last update time (RFC3339 when the upstream sends unix seconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// The strategy's filter conditions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter: Option<ScreenerStrategyFilterGroup>,
}

/// Returned by `screener_recommend_strategies` and `screener_user_strategies`.
/// The documented portion is `strategys[]`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ScreenerStrategiesResponse {
    /// Screener strategies (note the upstream `strategys` spelling).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strategys: Option<Vec<ScreenerStrategyItem>>,
}

/// A single filter condition within a screener strategy. The `filter_` prefix
/// is stripped from `key` by the tool so it matches `screener_indicators` and
/// `screener_search` condition input.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ScreenerStrategyFilter {
    /// Indicator key (without the `filter_` prefix).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Lower bound (decimal string); absent when unbounded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<String>,
    /// Upper bound (decimal string); absent when unbounded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<String>,
    /// Technical-indicator value selection for technical keys. Passthrough
    /// object whose shape depends on the indicator (see `screener_indicators`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tech_values: Option<serde_json::Value>,
}

/// The `filter` wrapper of a screener strategy, holding the condition list.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ScreenerStrategyFilterGroup {
    /// Filter conditions making up the strategy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filters: Option<Vec<ScreenerStrategyFilter>>,
    /// Tag codes attached to the strategy (server-defined).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<i64>>,
}

/// Returned by `screener_strategy`: one strategy, the same shape as a
/// `strategys[]` entry plus `admin`. Every field is optional.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ScreenerStrategyResponse {
    /// Strategy ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Strategy display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Strategy description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Trailing three-month change of the strategy's picks (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub three_months_chg: Option<String>,
    /// Risk level code (server-defined).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub risk: Option<i64>,
    /// Last update time (RFC3339 when the upstream sends unix seconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// Whether the strategy is a platform (admin) strategy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admin: Option<bool>,
    /// Market the strategy targets, e.g. "US" / "HK" / "CN" / "SG".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market: Option<String>,
    /// Filter group containing the strategy's conditions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter: Option<ScreenerStrategyFilterGroup>,
}

/// A single indicator value attached to a screener search result row. The
/// `filter_` prefix is stripped from `key` by the tool; its display name and
/// unit are in the response's `legend`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ScreenerResultIndicator {
    /// Indicator key (without the `filter_` prefix).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Indicator value (decimal string, at most 6 decimal places). Not
    /// scaled to `legend`'s unit, which is a display label: `marketcap` is the
    /// full amount in the trading currency (e.g. "2675260000" with unit "亿").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

/// A single screener search result row. Subset of upstream fields.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ScreenerResultItem {
    /// Internal counter id, e.g. "ST/US/AAPL".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counter_id: Option<String>,
    /// Security symbol, e.g. "AAPL.US".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Display name of the security.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Per-indicator values for this row (condition + extra-return columns).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub indicators: Option<Vec<ScreenerResultIndicator>>,
}

/// Returned by `screener_search`. Documented portion is `total` plus the
/// `items[]` result rows.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ScreenerSearchResponse {
    /// Total number of matching securities.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<i64>,
    /// Per-indicator display metadata, keyed by indicator key: `{ key: { name,
    /// unit } }`. The `name`/`unit` labels are identical for a given key across
    /// every result row, so they are listed once here instead of being repeated
    /// on each row's `indicators[]`. Absent when no row has a label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub legend: Option<BTreeMap<String, ScreenerLegendEntry>>,
    /// Result rows for the current page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items: Option<Vec<ScreenerResultItem>>,
}

/// Display label of one indicator in `screener_search`'s `legend`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ScreenerLegendEntry {
    /// Indicator display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Value unit, e.g. "亿" or "%"; absent when unitless.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

/// One accepted value of a technical indicator's sub-key.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ScreenerTechOption {
    /// Value to send in `screener_search` `tech_values`.
    pub value: String,
    /// Display label.
    pub label: String,
}

/// A single screener indicator's metadata. The `filter_` prefix is stripped
/// from `key` by the tool. `tech_values`, when present, is a synthesized schema
/// (`{tech_key: [{value, label}, ...]}`) built from `tech_indicators`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ScreenerIndicator {
    /// Indicator ID (negative for the built-in market/industry scope filters).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    /// Indicator key (without the `filter_` prefix).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Indicator display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Indicator description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Value unit; empty when unitless.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// Number of decimal places for display.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub places: Option<i64>,
    /// Upstream indicator category code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<i64>,
    /// For technical indicators: synthesized schema of accepted option values,
    /// keyed by technical sub-key (e.g. `period`, `category`), each mapping to
    /// a list of `{value, label}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tech_values: Option<BTreeMap<String, Vec<ScreenerTechOption>>>,
}

/// A named group of screener indicators.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ScreenerIndicatorGroup {
    /// Group type identifier, e.g. "range", "ScaleFinancials".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_type: Option<String>,
    /// Group display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_name: Option<String>,
    /// Indicators in this group.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub indicators: Option<Vec<ScreenerIndicator>>,
}

/// Returned by `screener_indicators`. Documented portion is `groups[]`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ScreenerIndicatorsResponse {
    /// Indicator metadata grouped by category.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub groups: Option<Vec<ScreenerIndicatorGroup>>,
}

/// A community sharelist (shared stock list): a summary row in `sharelist_list` /
/// `sharelist_popular`, or the list itself in `sharelist_detail`. Passthrough
/// of the upstream object; every field is optional.
#[derive(Debug, Serialize, JsonSchema)]
pub struct SharelistSummary {
    /// Sharelist ID; pass to sharelist_detail.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// List name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// List description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Short digest of the list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    /// Cover image URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover: Option<String>,
    /// Number of securities in the list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stocks_count: Option<i64>,
    /// Number of subscribers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscribers_count: Option<i64>,
    /// Whether the current user subscribes to the list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscribed: Option<bool>,
    /// Today's change of the list (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chg: Option<String>,
    /// Year-to-date change of the list (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub this_year_chg: Option<String>,
    /// Creation time (RFC3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Last edit time (RFC3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edited_at: Option<String>,
    /// List type code (server-defined).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sharelist_type: Option<i64>,
    /// Status code (server-defined).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<i64>,
    /// Industry code, for an industry list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub industry_code: Option<String>,
    /// Linked group ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    /// Linked watchlist (stock group) ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stock_group_id: Option<String>,
    /// ID of the last change-log entry the user has read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_read_log_id: Option<String>,
    /// Creator profile.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub creator: Option<SharelistCreator>,
    /// Constituents (no prices; pass the symbols to quote).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stocks: Option<Vec<SharelistStock>>,
}

/// Creator of a sharelist.
#[derive(Debug, Serialize, JsonSchema)]
pub struct SharelistCreator {
    /// Creator ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Member ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member_id: Option<String>,
    /// Profile ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    /// Display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Profile description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Avatar URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    /// Invite code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invite_code: Option<String>,
    /// Whether the creator is certified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub certification: Option<bool>,
    /// Certification details (upstream-defined).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cert_scopes: Option<serde_json::Value>,
    /// The current user's relation to the creator (upstream-defined).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scopes: Option<serde_json::Value>,
}

/// One constituent of a sharelist.
#[derive(Debug, Serialize, JsonSchema)]
pub struct SharelistStock {
    /// Security symbol, e.g. "AAPL.US".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Ticker code without the market.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Market, e.g. "US" / "HK".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market: Option<String>,
    /// Security name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Security name per locale (`en`, `zh_c_n`, `zh_h_k`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name_locales: Option<serde_json::Value>,
    /// Other names of the security.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alias: Option<Vec<String>>,
    /// Short business introduction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intro: Option<String>,
    /// Listing date, as sent upstream.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipo_date: Option<String>,
    /// Change since it was added to the list (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<String>,
    /// Category of the latest unread change-log entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unread_change_log_category: Option<String>,
}

/// Returned by `sharelist_list` and `sharelist_popular`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct SharelistListResponse {
    /// Sharelist summaries: the user's own lists for `sharelist_list`, the
    /// popular lists for `sharelist_popular`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sharelists: Option<Vec<SharelistSummary>>,
    /// Lists the user subscribes to (`sharelist_list` only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscribed_sharelists: Option<Vec<SharelistSummary>>,
    /// Paging cursor returned by the upstream (`sharelist_list` only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tail_mark: Option<String>,
}

/// The current user's relation to a sharelist.
#[derive(Debug, Serialize, JsonSchema)]
pub struct SharelistScopes {
    /// Whether the user created the list.
    #[serde(rename = "self", skip_serializing_if = "Option::is_none")]
    pub is_self: Option<bool>,
    /// Whether the user subscribes to the list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription: Option<bool>,
}

/// Returned by `sharelist_detail`: the list itself, the user's relation to
/// it, and per-constituent topics. Constituents carry no prices.
#[derive(Debug, Serialize, JsonSchema)]
pub struct SharelistDetailResponse {
    /// The list with its constituents.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sharelist: Option<SharelistSummary>,
    /// The user's relation to the list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scopes: Option<SharelistScopes>,
    /// Discussion topics per constituent; passthrough.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stock_topics: Option<serde_json::Value>,
    /// Watchlist group the list is synced to, or null.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<serde_json::Value>,
}

/// Returned by `sharelist_add` / `sharelist_remove` / `sharelist_sort`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct SharelistItemsResult {
    /// The sharelist ID, as passed in.
    pub id: String,
    /// The symbols sent, in the order given.
    pub symbols: Vec<String>,
    /// What was done: `added`, `removed` or `sorted`. Read the list back with
    /// `sharelist_detail`.
    pub status: String,
}

/// Returned by `sharelist_delete`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct SharelistDeleteResult {
    /// The deleted sharelist's ID, as passed in.
    pub id: String,
    /// Always `deleted`.
    pub status: String,
}

/// Returned by `sharelist_create`. The created sharelist object; documented
/// fields are `id`, `name`, and `description`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct SharelistCreateResponse {
    /// Newly-created sharelist ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// List name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// List description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}
