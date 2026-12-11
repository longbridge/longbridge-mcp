//! Typed output schemas for the social / content, search, DCA, alert, and quant
//! tools. Mirrors the post-transform JSON shape produced by either `tool_json`
//! (SDK-typed responses) or the `http_*_tool` helpers (raw upstream JSON run
//! through `transform_json`) after the standard transform pipeline:
//!
//! - keys camelCase -> snake_case
//! - fields ending `_at` / `OffsetDateTime` -> RFC3339 `String`
//!   `<CODE>.<MARKET>`); prefixed variants renamed in place
//! - `aaid` / `account_channel` -> `null`
//! - `Decimal` -> `String`
//! - `http_*_unix` `unix_paths` fields -> RFC3339 `String`
//!
//! Each struct is intended to back `#[tool(output_schema = ...)]` on the
//! corresponding tool method in [`super::super`]. We only declare a struct when
//! the response root is a JSON object (the MCP spec requires `outputSchema` to
//! have root `type: "object"`); array- or scalar-rooted tools are intentionally
//! omitted.
//!
//! For HTTP-passthrough tools the upstream payload is forwarded mostly intact;
//! only fields whose presence and meaning are documented on the tool are
//! declared here. Every such field is `Option` and the structs are an
//! intentional subset of the wire payload — additional upstream fields pass
//! through untouched and are not described here.

use rmcp::schemars::JsonSchema;
use rmcp::serde::Serialize;

/// Returned by `topic_detail`. Full details of a single community topic.
///
/// Typed by the SDK topic-detail model and serialized via `tool_json`.
/// `created_at` / `updated_at` are emitted as RFC3339 strings.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TopicDetailResponse {
    /// Topic ID.
    pub id: String,
    /// Title.
    pub title: String,
    /// Plain-text excerpt / description.
    pub description: String,
    /// Markdown body.
    pub body: String,
    /// Topic author.
    pub author: TopicAuthor,
    /// Related stock tickers, format `<CODE>.<MARKET>` (e.g. "TSLA.US").
    pub tickers: Vec<String>,
    /// Hashtag names.
    pub hashtags: Vec<String>,
    /// Attached images.
    pub images: Vec<TopicImage>,
    /// Likes count.
    pub likes_count: i32,
    /// Comments count.
    pub comments_count: i32,
    /// Views count.
    pub views_count: i32,
    /// Shares count.
    pub shares_count: i32,
    /// Content type: "article" or "post".
    pub topic_type: String,
    /// URL to the full topic page.
    pub detail_url: String,
    /// Created time (RFC3339).
    pub created_at: String,
    /// Last updated time (RFC3339).
    pub updated_at: String,
}

/// Author of a topic or reply.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TopicAuthor {
    /// Member ID.
    pub member_id: String,
    /// Display name.
    pub name: String,
    /// Avatar URL.
    pub avatar: String,
}

/// An image attached to a topic or reply.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TopicImage {
    /// Original image URL.
    pub url: String,
    /// Small thumbnail URL.
    pub sm: String,
    /// Large image URL.
    pub lg: String,
}

/// Returned by `news_detail`. One news article's full detail.
///
/// HTTP passthrough of `GET /v1/content/news/{id}`'s `item`. proto3 JSON
/// encodes `int64` as a string, so `id` / `author.id` arrive as strings;
/// `published_at` (unix seconds) is converted to RFC3339 by the transform
/// pipeline. Every field is optional: the upstream omits unpopulated proto3
/// fields (an article without images has no `images` key), and the tool drops
/// `author.avatar`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct NewsDetailResponse {
    /// News article ID (numeric string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Plain-text excerpt, no HTML tags.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Markdown content.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// URL to the full article page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Article author.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<NewsAuthor>,
    /// Attached images.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<NewsImage>>,
    /// Comments count.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comments_count: Option<i32>,
    /// Likes count.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub likes_count: Option<i32>,
    /// Shares count.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shares_count: Option<i32>,
    /// Published time (RFC3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    /// Related stock tickers, format `<CODE>.<MARKET>` (e.g. "AAPL.US").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tickers: Option<Vec<String>>,
    /// 0 for original or licensed content; non-zero for a
    /// third-party repost, whose original is at `source_url`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_via: Option<i32>,
    /// Source outlet name, e.g. "MSN".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// URL of the original article, for third-party content.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    /// Source outlet logo URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_logo: Option<String>,
}

/// Author of a news article.
#[derive(Debug, Serialize, JsonSchema)]
pub struct NewsAuthor {
    /// Author member ID (numeric string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member_id: Option<String>,
    /// Display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// An image attached to a news article.
#[derive(Debug, Serialize, JsonSchema)]
pub struct NewsImage {
    /// Image URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Width in pixels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<i32>,
    /// Height in pixels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<i32>,
}

/// Returned by `topic_create`. The handler wraps the new topic ID in a single
/// `{ "id": ... }` object.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TopicCreateResponse {
    /// ID of the newly-created topic. Pass to `topic_detail` / `topic_replies`.
    pub id: String,
}

/// Returned by `topic_create_reply`. The created reply.
///
/// Typed by the SDK reply model and serialized via `tool_json`.
/// `created_at` is emitted as an RFC3339 string.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TopicCreateReplyResponse {
    /// Reply ID.
    pub id: String,
    /// Topic ID this reply belongs to.
    pub topic_id: String,
    /// Reply body (plain text).
    pub body: String,
    /// Parent reply ID (`"0"` means top-level).
    pub reply_to_id: String,
    /// Reply author.
    pub author: TopicAuthor,
    /// Attached images.
    pub images: Vec<TopicImage>,
    /// Likes count.
    pub likes_count: i32,
    /// Nested replies count.
    pub comments_count: i32,
    /// Created time (RFC3339).
    pub created_at: String,
}

/// Returned by `alert_add` once executed. Its dry run returns
/// `{dry_run: true, confirmation_code, preview}` instead.
#[derive(Debug, Serialize, JsonSchema)]
pub struct AlertAddResult {
    /// `false`: the alert was created.
    pub dry_run: bool,
    /// ID of the new alert, when the service returns one. Otherwise find it
    /// in `alert_list`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alert_id: Option<String>,
    /// Security symbol, as passed in.
    pub symbol: String,
    /// Condition, as passed in: price_rise / price_fall / percent_rise /
    /// percent_fall.
    pub condition: String,
    /// Threshold, as passed in: a price, or a percentage for `percent_*`
    /// (decimal string).
    pub price: String,
    /// How often it fires: once / daily / every.
    pub frequency: String,
    /// Always `added`.
    pub status: String,
}

/// Returned by `alert_delete` once executed. Its dry run returns
/// `{dry_run: true, confirmation_code, preview}` instead.
#[derive(Debug, Serialize, JsonSchema)]
pub struct AlertDeleteResult {
    /// `false`: the alert was deleted.
    pub dry_run: bool,
    /// The deleted alert's ID, as passed in.
    pub alert_id: String,
    /// Always `deleted`.
    pub status: String,
}

/// Returned by `alert_list`: the upstream price-alert payload after the
/// standard transform. Field meanings follow the SDK's `AlertList` model of
/// the same endpoint; every field is optional.
#[derive(Debug, Serialize, JsonSchema)]
pub struct AlertListResponse {
    /// Alerts grouped by security.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lists: Option<Vec<AlertSymbolGroup>>,
}

/// The alerts configured for one security, with its latest quote.
#[derive(Debug, Serialize, JsonSchema)]
pub struct AlertSymbolGroup {
    /// Security symbol, e.g. `"AAPL.US"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Ticker code without the market, e.g. `"AAPL"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Market, e.g. `"US"` / `"HK"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market: Option<String>,
    /// Security name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Product type; often empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    /// Latest price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<String>,
    /// Day change in price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chg: Option<String>,
    /// Day change in percent (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p_chg: Option<String>,
    /// The alerts on this security.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub indicators: Option<Vec<AlertIndicator>>,
}

/// One configured price alert.
#[derive(Debug, Serialize, JsonSchema)]
pub struct AlertIndicator {
    /// Alert ID (numeric string); pass it as `alert_id` to alert_delete /
    /// alert_enable / alert_disable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Condition code: "1" price rises to, "2" price falls to, "3" percent
    /// rise, "4" percent fall.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub indicator_id: Option<String>,
    /// The condition as display text, e.g. "价格涨到 250".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Threshold: `price` for price alerts, `chg` (percent) for percent alerts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value_map: Option<AlertValueMap>,
    /// Frequency code: 1 daily, 2 every time, 3 once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frequency: Option<i64>,
    /// Whether the alert is enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Scope code (server-defined).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<i64>,
    /// Trigger state flags (server-defined codes).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<Vec<i64>>,
}

/// Threshold of a price alert; one of the two fields is set.
#[derive(Debug, Serialize, JsonSchema)]
pub struct AlertValueMap {
    /// Price threshold, for price alerts (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<String>,
    /// Percent-change threshold, for percent alerts (decimal string; 5 means
    /// 5%).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chg: Option<String>,
}

/// Returned by `alert_enable` / `alert_disable`. The handler builds this exact
/// object on success.
#[derive(Debug, Serialize, JsonSchema)]
pub struct AlertToggleResponse {
    /// True when nothing was changed: show `preview` to the user and only
    /// re-call with `execute` once they have explicitly confirmed it.
    pub dry_run: bool,
    /// The alert (indicator) ID that was toggled. Absent on a dry run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alert_id: Option<String>,
    /// New enabled state: `true` for enable, `false` for disable. Absent on a
    /// dry run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// The change that would be made. Present only on a dry run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<serde_json::Value>,
    /// What the caller must do next. Present only on a dry run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
}

/// Returned by `dca_list`. Upstream DCA plan-query payload forwarded after the
/// standard transform; the `next_trd_date` unix field is converted to RFC3339.
/// Plan fields follow the SDK `DcaPlan` model of the same endpoint (the
/// production sample had no plans); all optional.
#[derive(Debug, Serialize, JsonSchema)]
pub struct DcaListResponse {
    /// Recurring-investment (DCA) plans.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plans: Option<Vec<DcaPlan>>,
}

/// A single DCA recurring-investment plan.
#[derive(Debug, Serialize, JsonSchema)]
pub struct DcaPlan {
    /// Plan ID. Use with dca_update / dca_pause / dca_resume / dca_stop.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
    /// Plan status (Active / Suspended / Finished).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Security symbol (e.g. "AAPL.US").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Security name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stock_name: Option<String>,
    /// Market code, e.g. "US" / "HK".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market: Option<String>,
    /// Amount invested per cycle (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub per_invest_amount: Option<String>,
    /// Investment frequency (Daily / Weekly / Fortnightly / Monthly).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invest_frequency: Option<String>,
    /// Day of week for weekly plans, e.g. "Mon".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invest_day_of_week: Option<String>,
    /// Day of month for monthly plans.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invest_day_of_month: Option<String>,
    /// Whether margin financing may be used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_margin_finance: Option<bool>,
    /// Reminder lead time before execution, in hours.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alter_hours: Option<String>,
    /// Next scheduled execution date (RFC3339).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_trd_date: Option<String>,
    /// Cumulative invested amount (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cum_amount: Option<String>,
    /// Number of completed investment cycles.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_number: Option<i64>,
    /// Average cost (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub average_cost: Option<String>,
    /// Cumulative profit/loss (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cum_profit: Option<String>,
    /// Creation time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Last update time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

/// Returned by `dca_history`. Execution records of one DCA plan, forwarded
/// after the standard transform; all optional.
#[derive(Debug, Serialize, JsonSchema)]
pub struct DcaHistoryResponse {
    /// Execution records, newest first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub records: Option<Vec<DcaExecution>>,
    /// Whether more records exist.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_more: Option<bool>,
}

/// A single DCA plan execution record.
#[derive(Debug, Serialize, JsonSchema)]
pub struct DcaExecution {
    /// Execution time (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Security symbol.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Resulting order ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    /// Execution status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Action type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// Order type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_type: Option<String>,
    /// Executed quantity (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executed_qty: Option<String>,
    /// Executed price (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executed_price: Option<String>,
    /// Executed amount (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executed_amount: Option<String>,
    /// Rejection reason, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rejected_reason: Option<String>,
}

/// Returned by `dca_stats`. Aggregate DCA statistics forwarded after the
/// standard transform; all optional.
#[derive(Debug, Serialize, JsonSchema)]
pub struct DcaStatsResponse {
    /// Total amount invested across plans (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_amount: Option<String>,
    /// Total profit/loss across plans (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_profit: Option<String>,
    /// Number of active plans (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_count: Option<String>,
    /// Number of suspended plans (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suspended_count: Option<String>,
    /// Number of finished plans (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_count: Option<String>,
    /// Days until the next scheduled investment (integer string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rest_days: Option<String>,
    /// Plans with the nearest upcoming execution (same shape as `dca_list`'s
    /// `plans[]`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nearest_plans: Option<Vec<DcaPlan>>,
    /// Market codes the account has DCA investments in, e.g. ["US"].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invested_markets: Option<Vec<String>>,
}

/// Returned by `dca_check`. DCA-eligibility result per queried symbol,
/// forwarded after the standard transform. Verified against live responses.
#[derive(Debug, Serialize, JsonSchema)]
pub struct DcaCheckResponse {
    /// Per-symbol support results, in request order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub infos: Option<Vec<DcaCheckItem>>,
}

/// DCA-eligibility result for one symbol.
#[derive(Debug, Serialize, JsonSchema)]
pub struct DcaCheckItem {
    /// Security symbol.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Whether the symbol supports DCA recurring investment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub support_regular_saving: Option<bool>,
    /// Upstream DCA plan-type code for the symbol's market (opaque integer).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub regular_saving_plan_type: Option<i64>,
}

/// One article in `news` (an array of these, newest first). Passthrough of
/// the upstream news feed: `published_at` (unix seconds upstream) is converted
/// to RFC3339 UTC and ticker markup in `description` is rewritten; every field
/// is optional.
#[derive(Debug, Serialize, JsonSchema)]
pub struct NewsListItem {
    /// News article ID (numeric string); pass it to `news_detail`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Summary text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// URL of the article page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Published time (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    /// Comments count.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comments_count: Option<i64>,
    /// Likes count.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub likes_count: Option<i64>,
    /// Shares count.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shares_count: Option<i64>,
    /// 0 for original or licensed content; non-zero for a third-party
    /// repost, whose original is at `source_url`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_via: Option<i64>,
    /// Source outlet name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// URL of the original article, for third-party content.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    /// Source outlet logo URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_logo: Option<String>,
}

/// One result of `news_search` (an array of these, most relevant first).
/// Built field by field by the tool; a field is absent when the upstream
/// has no value for it.
#[derive(Debug, Serialize, JsonSchema)]
pub struct NewsSearchItem {
    /// News article ID (numeric string); pass it to `news_detail`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Title, HTML tags removed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Summary, HTML tags removed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Markdown URL of the article page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Published time (RFC3339, UTC); absent when the upstream has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    /// Source outlet name, localized by the request language.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// 0 for original or licensed content; non-zero for a third-party
    /// repost, whose original is at `source_url`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_via: Option<i64>,
    /// URL of the original article, for third-party content.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    /// Source outlet logo URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_logo: Option<String>,
}

/// One discussion topic in `topic` (an array of these). Typed by the SDK
/// topic model, so every field is present.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TopicListItem {
    /// Topic ID; pass it to `topic_detail` / `topic_replies`.
    pub id: String,
    /// Title; may be empty for a short post.
    pub title: String,
    /// Excerpt, ticker markup rewritten to the readable ticker.
    pub description: String,
    /// URL of the topic page.
    pub url: String,
    /// Published time (RFC3339, UTC).
    pub published_at: String,
    /// Comments count.
    pub comments_count: i32,
    /// Likes count.
    pub likes_count: i32,
    /// Shares count.
    pub shares_count: i32,
}

/// Author of a reply in `topic_replies` (the avatar URL is dropped).
#[derive(Debug, Serialize, JsonSchema)]
pub struct TopicReplyAuthor {
    /// Member ID.
    pub member_id: String,
    /// Display name.
    pub name: String,
}

/// One reply in `topic_replies` (an array of these). Typed by the SDK reply
/// model, with the author avatar removed.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TopicReplyItem {
    /// Reply ID; pass it as `reply_to_id` to answer this reply.
    pub id: String,
    /// Topic ID this reply belongs to.
    pub topic_id: String,
    /// Reply body (plain text), ticker markup rewritten.
    pub body: String,
    /// Parent reply ID (`"0"` means a top-level reply).
    pub reply_to_id: String,
    /// Reply author.
    pub author: TopicReplyAuthor,
    /// Attached images.
    pub images: Vec<TopicImage>,
    /// Likes count.
    pub likes_count: i32,
    /// Nested replies count.
    pub comments_count: i32,
    /// Created time (RFC3339, UTC).
    pub created_at: String,
}

/// One result of `topic_search` (an array of these). Built field by field by
/// the tool; a field is absent when the upstream has no value for it.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TopicSearchItem {
    /// Topic ID; pass it to `topic_detail` / `topic_replies`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Title, HTML tags removed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// First 80 characters of the body, HTML tags removed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excerpt: Option<String>,
    /// Author display name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub creator_name: Option<String>,
    /// Created time (RFC3339, UTC).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
    /// Comments count.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comments_count: Option<i64>,
    /// Likes count.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub likes_count: Option<i64>,
    /// Markdown URL of the topic page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Returned by `quant_run`: the `POST /v2/quant/run_script` result after the
/// standard transform. Each part is upstream-defined and may arrive as a JSON
/// document encoded in a string or as an object; every field is optional.
#[derive(Debug, Serialize, JsonSchema)]
pub struct QuantRunResponse {
    /// Chart output: the series the script plotted, with per-bar values.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chart_json: Option<serde_json::Value>,
    /// Events the script emitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub events_json: Option<serde_json::Value>,
    /// Run report.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report_json: Option<serde_json::Value>,
}
