//! Typed output schemas for market / calendar tools whose post-transform JSON
//! shape is known statically.
//!
//! These tools are mostly HTTP pass-throughs (`http_get_tool` /
//! `http_get_tool_unix` / `http_post_tool_unix`) that stream the upstream
//! Longbridge response through the standard transform pipeline
//! (`transform_json`): keys are converted to snake_case, `aaid`/`account_channel`
//! are nulled, `*_at` fields and timestamps become RFC3339 strings, and any
//! `unix_paths` the call site declares are converted to RFC3339 strings too.
//!
//! Because the upstream contracts are only partially documented (via each
//! tool's `description`), every field below is modeled as `Option` and each
//! struct documents that it is a **subset** of the wire response: unknown
//! extra fields are dropped by `#[serde(...)]`-free structs at serialize time
//! only if we owned the type, but here the wire JSON is emitted verbatim — the
//! struct exists purely to describe the shape to MCP clients via
//! `output_schema`. We therefore only declare fields the tool's description
//! states explicitly, and never invent ones.
//!
//! Each struct here is referenced from `#[tool(output_schema = ...)]` on the
//! corresponding tool method in [`crate::tools`]. We only declare a struct when
//! the response root is a JSON object (MCP requires `outputSchema` root
//! `type: "object"`). Tools whose documented field names contradict the actual
//! wire keys, or whose root is a heterogeneous union, are intentionally left
//! without a schema.

use rmcp::schemars::JsonSchema;
use rmcp::serde::Serialize;

/// Every `market_status` trading status label: the names the SDK's market
/// `TradeStatus` gives the upstream codes (unknown codes are `Unknown`).
pub const MARKET_TRADE_STATUS_VALUES: &[&str] = &[
    "Unknown",
    "Open Bid",
    "Morning Break",
    "Trading",
    "Mid-Day Break",
    "Close Bid",
    "Closed",
    "Dark Wait",
    "Dark Trading",
    "Closing",
    "After Fix",
    "Not Open",
    "Temporary Break",
    "Pre-Market",
    "Post-Market",
    "Stop",
    "Overnight",
    "Refresh",
    "Delist",
    "Prepare",
    "Code Change",
    "Will Open",
    "Common Suspend",
    "Expire",
    "No Quote",
    "Not Listed",
    "Terminated",
    "Wait Listing",
    "Fuse",
];

/// Returned by `market_status`. Wraps a `market_time` array, one entry per
/// market. Subset of the wire response — `trade_status` is mapped from the
/// upstream numeric code to a human label, and `timestamp` is converted to
/// RFC3339.
#[derive(Debug, Serialize, JsonSchema)]
pub struct MarketStatusResponse {
    /// Per-market trading status entries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_time: Option<Vec<MarketStatusEntry>>,
}

/// One market in `market_status`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct MarketStatusEntry {
    /// Market code, e.g. "US" / "HK" / "CN" / "SG".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market: Option<String>,
    /// Trading status label, e.g. Trading / Closed / Mid-Day Break /
    /// Pre-Market / Post-Market / Overnight / Unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(extend("enum" = MARKET_TRADE_STATUS_VALUES))]
    pub trade_status: Option<String>,
    /// Status snapshot timestamp (RFC3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// Delayed-quote trading status label (same value set as `trade_status`).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(extend("enum" = MARKET_TRADE_STATUS_VALUES))]
    pub delay_trade_status: Option<String>,
    /// Delayed-quote status timestamp (RFC3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delay_timestamp: Option<String>,
    /// Upstream sub-status code refining `trade_status` (not mapped to a
    /// label).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sub_status: Option<i64>,
    /// Upstream sub-status code refining `delay_trade_status` (not mapped to
    /// a label).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delay_sub_status: Option<i64>,
}

/// Returned by `broker_holding`. Top HKEX CCASS participants by net
/// shareholding change over the requested period (rct_1/rct_5/rct_20/rct_60),
/// split into net buyers and net sellers. Empty arrays for non-HK symbols.
#[derive(Debug, Serialize, JsonSchema)]
pub struct BrokerHoldingResponse {
    /// Participants with the largest net increase in holding.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buy: Option<Vec<BrokerHoldingItem>>,
    /// Participants with the largest net decrease in holding.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sell: Option<Vec<BrokerHoldingItem>>,
    /// Disclosure date of the data, `yyyy-mm-dd` (e.g. "2026-01-02").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

/// One participant row in `broker_holding`'s `buy[]` / `sell[]`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct BrokerHoldingItem {
    /// Participant (broker) name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// CCASS participant number, e.g. "B01451". Pass as `broker_id` to
    /// `broker_holding_daily`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parti_number: Option<String>,
    /// Net change in shares held over the period (integer string; negative
    /// for sellers).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chg: Option<String>,
    /// Upstream highlight flag.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strong: Option<bool>,
}

/// Returned by `broker_holding_detail`. Full HKEX CCASS participant holding
/// list for an HK stock. Empty `list` for non-HK symbols.
#[derive(Debug, Serialize, JsonSchema)]
pub struct BrokerHoldingDetailResponse {
    /// One row per participant.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list: Option<Vec<BrokerHoldingDetailItem>>,
    /// Disclosure date of the data, `yyyy-mm-dd` (e.g. "2026-01-02").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

/// One participant row in `broker_holding_detail`'s `list[]`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct BrokerHoldingDetailItem {
    /// Participant (broker) name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// CCASS participant number. Pass as `broker_id` to `broker_holding_daily`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parti_number: Option<String>,
    /// Holding ratio (fraction of shares, e.g. "0.0108") and its changes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ratio: Option<BrokerHoldingMetric>,
    /// Shares held and their changes (integer strings).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shares: Option<BrokerHoldingMetric>,
    /// Upstream highlight flag.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strong: Option<bool>,
}

/// A holding metric with its change over trailing windows.
#[derive(Debug, Serialize, JsonSchema)]
pub struct BrokerHoldingMetric {
    /// Current value (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Change over the 1-day window (cf. `broker_holding` period rct_1).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chg_1: Option<String>,
    /// Change over the 5-day window (cf. `broker_holding` period rct_5).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chg_5: Option<String>,
    /// Change over the 20-day window (cf. `broker_holding` period rct_20).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chg_20: Option<String>,
    /// Change over the 60-day window (cf. `broker_holding` period rct_60).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chg_60: Option<String>,
}

/// Returned by `broker_holding_daily`: one broker's daily holding history in
/// an HK stock, newest first.
#[derive(Debug, Serialize, JsonSchema)]
pub struct BrokerHoldingDailyResponse {
    /// Daily holding history entries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list: Option<Vec<BrokerHoldingDailyItem>>,
}

/// One day in `broker_holding_daily`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct BrokerHoldingDailyItem {
    /// Disclosure date, `yyyy-mm-dd` (e.g. "2026-10-15").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// Shares held by this broker on that date.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holding: Option<String>,
    /// Change in shares held versus the prior day.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chg: Option<String>,
    /// Holding as a fraction of issued shares (0.3236 = 32.36%).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ratio: Option<String>,
}

/// Returned by `anomaly`: recent unusual price/volume alerts plus an
/// `all_off` flag.
#[derive(Debug, Serialize, JsonSchema)]
pub struct AnomalyResponse {
    /// Anomaly alert entries, newest first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changes: Option<Vec<AnomalyChange>>,
    /// Whether anomaly alerting is globally off for the market.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub all_off: Option<bool>,
}

/// One `anomaly` alert.
#[derive(Debug, Serialize, JsonSchema)]
pub struct AnomalyChange {
    /// Alert id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Security symbol, e.g. "700.HK".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Display name of the security.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Alert kind code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alert_type: Option<i64>,
    /// Alert kind label, e.g. "急速拉升" (rapid rise).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alert_name: Option<String>,
    /// When the alert fired (RFC3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alert_time: Option<String>,
    /// Values behind the alert as display strings, e.g. ["+2.04%"].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_values: Option<Vec<String>>,
    /// Direction: 1 bullish, 2 bearish.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emotion: Option<i64>,
}

/// Returned by `short_trades`. Wraps a unified `data` array of daily short-sale
/// volume history for HK or US stocks. Market-specific fields are populated
/// only for their respective market (US: `nasdaq_vol`/`nyse_vol`; HK:
/// `balance`/`market_vol`). Subset of the wire response.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ShortTradesResponse {
    /// Daily short-sale volume entries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Vec<ShortTradesItem>>,
    /// Queried symbol.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Upstream data-source code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sources: Option<i64>,
}

/// One day in `short_trades`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ShortTradesItem {
    /// Trade date (RFC3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// Daily short-sale volume in shares.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_vol: Option<String>,
    /// Short volume as a ratio of total volume (decimal, e.g. 0.36 = 36%).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate: Option<String>,
    /// Close price for the day.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close: Option<String>,
    /// US only — NASDAQ short volume.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nasdaq_vol: Option<String>,
    /// US only — NYSE short volume.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nyse_vol: Option<String>,
    /// HK only — outstanding short balance (HKD).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance: Option<String>,
    /// HK only — total market trading volume for the day.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_vol: Option<String>,
}

/// Returned by `top_movers`. Wraps an `events` array of stocks whose price
/// fluctuation exceeded the 20-trading-day standard deviation, with correlated
/// news reasons, plus pagination metadata. Subset of the wire response.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TopMoversResponse {
    /// Mover events.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub events: Option<Vec<TopMoverEvent>>,
    /// Last refresh time (RFC3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// Pagination cursor. Pass back verbatim as `next_params` to fetch the
    /// next page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_params: Option<TopMoversCursor>,
}

/// `top_movers` pagination cursor.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TopMoversCursor {
    /// Event IDs already returned on earlier pages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visited: Option<Vec<String>>,
}

/// One `top_movers` event.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TopMoverEvent {
    /// Event time (RFC3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// Human-readable reason for the alert.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alert_reason: Option<String>,
    /// Alert type code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alert_type: Option<i64>,
    /// The stock that moved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stock: Option<TopMoverStock>,
    /// The news post correlated with the move. Only its main fields are
    /// described; the rest pass through as upstream sends them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post: Option<TopMoverPost>,
}

/// The news post attached to a `top_movers` event.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TopMoverPost {
    /// Post ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Headline.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Publication time (RFC3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    /// Link to the post.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail_url: Option<String>,
    /// Link to the original article, for a repost.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    /// Symbols the post mentions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbols: Option<Vec<String>>,
}

/// The stock of a `top_movers` event.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TopMoverStock {
    /// Security symbol, e.g. "700.HK".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Display name of the security.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Price change (decimal ratio, e.g. 0.0445 = +4.45%).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<String>,
    /// Latest traded price.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_done: Option<String>,
    /// Tag labels associated with the stock.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub labels: Option<Vec<String>>,
    /// Short company introduction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intro: Option<String>,
    /// Ticker code without the market suffix.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Market code, e.g. "US".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market: Option<String>,
    /// Upstream trading-status code (not mapped to a label).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trade_status: Option<i64>,
}

/// Returned by `rank_categories`. Wraps a `first_tags` array of rank tab
/// category configurations for the popularity leaderboard. Subset of the wire
/// response.
#[derive(Debug, Serialize, JsonSchema)]
pub struct RankCategoriesResponse {
    /// Top-level rank category tags.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_tags: Option<Vec<RankFirstTag>>,
}

/// A top-level `rank_categories` tab.
#[derive(Debug, Serialize, JsonSchema)]
pub struct RankFirstTag {
    /// Category key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Sub-categories. Pass a `second_tags[].key` to `rank_list`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub second_tags: Option<Vec<RankSecondTag>>,
}

/// A leaderboard tab under a `rank_categories` category.
#[derive(Debug, Serialize, JsonSchema)]
pub struct RankSecondTag {
    /// Tab key to pass to `rank_list` (e.g. "hot_all-us").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Market this tab covers, e.g. "US" / "HK".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market: Option<String>,
}

/// Returned by `rank_list`. Wraps a `lists` array of ranked stocks for a
/// leaderboard tab, plus a refresh time. Subset of the wire response.
#[derive(Debug, Serialize, JsonSchema)]
pub struct RankListResponse {
    /// Ranked stock entries.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lists: Option<Vec<RankListItem>>,
    /// Last refresh time (RFC3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

/// One ranked stock in `rank_list`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct RankListItem {
    /// Security symbol, e.g. "700.HK".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Display name of the security.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Latest traded price.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_done: Option<String>,
    /// Price change (decimal ratio).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chg: Option<String>,
    /// Net capital inflow.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inflow: Option<String>,
    /// Total market capitalization.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_cap: Option<String>,
    /// Pre-/post-market price.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre_post_price: Option<String>,
    /// Pre-/post-market price change (decimal ratio).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre_post_chg: Option<String>,
    /// Intraday amplitude.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amplitude: Option<String>,
    /// Turnover rate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turnover_rate: Option<String>,
    /// Volume ratio versus average.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume_rate: Option<String>,
    /// 5-day price change (decimal ratio).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub five_day_chg: Option<String>,
    /// 10-day price change (decimal ratio).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ten_day_chg: Option<String>,
    /// 20-day price change (decimal ratio).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub twenty_day_chg: Option<String>,
    /// Year-to-date price change (decimal ratio).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub this_year_chg: Option<String>,
    /// Industry/sector name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub industry: Option<String>,
    /// Upstream counter ID, e.g. "ST/US/NVDA".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counter_id: Option<String>,
    /// Upstream `change` value (decimal string; basis not documented).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<String>,
    /// Extended-session price; present only while an extended session is
    /// active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extend_price: Option<String>,
    /// Extended-session price change (decimal ratio); present only while an
    /// extended session is active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extend_chg: Option<String>,
    /// 5-minute price change (decimal ratio).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub five_min_chg: Option<String>,
    /// Half-year price change (decimal ratio).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub half_year_chg: Option<String>,
    /// Price-to-book ratio, TTM (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pb_ttm: Option<String>,
    /// Upstream `balance` value (decimal string; basis not documented).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance: Option<String>,
    /// Upstream `total_amount` value (decimal string; basis not documented).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_amount: Option<String>,
    /// Total shares (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_share: Option<String>,
    /// Circulating shares (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub circulating_share: Option<String>,
    /// Circulating market capitalization (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub circulating_market_cap: Option<String>,
    /// Upstream `depth_rate` value (decimal string; basis not documented).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub depth_rate: Option<String>,
}

/// Returned by `finance_calendar`. Wraps a `list` array of date buckets, each
/// holding an `infos` array of events. The event field set varies by
/// `category` (report / dividend / split / ipo / macrodata / closed), so
/// every event field is optional.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FinanceCalendarResponse {
    /// Date buckets, sorted ascending by date.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list: Option<Vec<FinanceCalendarBucket>>,
    /// Present and `true` when the walk stopped before covering the whole
    /// requested window, so `list` is known to be incomplete.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partial: Option<bool>,
    /// Why the result is partial, and which part of the window is missing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partial_reason: Option<String>,
}

/// One date of `finance_calendar`'s `list`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FinanceCalendarBucket {
    /// Bucket date (yyyy-mm-dd), a UTC+8 calendar day rather than the
    /// exchange's local day: a US event at 12:30 New York time on 2026-12-09
    /// is listed under 2026-12-10. Read the event's `datetime` for its local day.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// Total events on this date for the query, as reported upstream. When it
    /// exceeds the length of `infos`, the date is incomplete.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<i64>,
    /// Events occurring on this date.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub infos: Option<Vec<FinanceCalendarEvent>>,
}

/// One event in a `finance_calendar` date bucket.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FinanceCalendarEvent {
    /// Event ID (may be empty for events without one, e.g. market closures).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Event kind, as upstream labels it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,
    /// Security symbol when the event is stock-specific, e.g. "AAPL.US".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Upstream counter id of the security.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counter_id: Option<String>,
    /// Security or event name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counter_name: Option<String>,
    /// Market code, e.g. "US" / "HK".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market: Option<String>,
    /// Event headline text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Event date as display text (e.g. "Today 2026.12.22 (EST)"); a plain
    /// date comes back as `yyyy-mm-dd`. Compare `datetime`, not this.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// Event time, RFC3339. For `report`, `macrodata` and `closed` it is in the
    /// market's local time with offset; for `dividend`, `split` and `ipo` it
    /// stays UTC, because those dates are UTC midnight.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub datetime: Option<String>,
    /// Timing label, e.g. before or after the session (report events).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date_type: Option<String>,
    /// Activity type, as upstream labels it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity_type: Option<String>,
    /// Currency of the amounts in `data_kv`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Importance rank 1-3. `macrodata` only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub star: Option<i64>,
    /// Key figures of the event (e.g. estimate, actual, previous).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_kv: Option<Vec<FinanceCalendarKv>>,
    /// Category-specific details.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ext: Option<FinanceCalendarExt>,
    /// Linked broadcast, e.g. an earnings call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live: Option<FinanceCalendarLive>,
}

/// One figure in a `finance_calendar` event's `data_kv`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FinanceCalendarKv {
    /// Figure name, as upstream labels it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,
    /// Display value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Raw value, as a string.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value_raw: Option<String>,
}

/// Category-specific details of a `finance_calendar` event. Dates are as
/// upstream formats them.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FinanceCalendarExt {
    /// Announcement date (dividend).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub announcement_date: Option<String>,
    /// Currency of the amounts (dividend).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// Time zone label of the dates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date_zone: Option<String>,
    /// Dividend amount per share, as upstream formats it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dividend_amount: Option<String>,
    /// Dividend type, as upstream labels it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dividend_type: Option<String>,
    /// Ex-dividend date.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ex_date: Option<String>,
    /// Payment date.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payment_date: Option<String>,
    /// Record date.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record_date: Option<String>,
    /// Earnings report details (report).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub financial_report: Option<FinanceCalendarReport>,
    /// Holiday date (closed).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holiday_date: Option<String>,
    /// Holiday type, as upstream labels it (closed).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holiday_type: Option<String>,
    /// Industry of the security.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub industry: Option<String>,
    /// Local date of the event.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_date: Option<String>,
    /// Numeral label, as upstream sends it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub numeral: Option<String>,
    /// Period the figure covers (macrodata).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub period: Option<String>,
    /// Split ratio, as upstream formats it (split).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub split_ratio: Option<String>,
    /// Unit of the figures (macrodata).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

/// Earnings report details in a `finance_calendar` event's `ext`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FinanceCalendarReport {
    /// Fiscal year, as a string.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fiscal_year: Option<String>,
    /// Fiscal period label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub period: Option<String>,
    /// Period type, as upstream labels it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub period_type: Option<String>,
    /// Release timing relative to the session, as upstream labels it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_time: Option<String>,
}

/// Broadcast linked to a `finance_calendar` event.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FinanceCalendarLive {
    /// Broadcast id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Broadcast name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Start time, as upstream formats it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    /// Broadcast status code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<i64>,
    /// Symbols the broadcast covers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbols: Option<Vec<String>>,
    /// Upstream counter ids the broadcast covers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counter_ids: Option<Vec<String>>,
}
