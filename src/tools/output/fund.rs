//! Typed output schemas for the read-only fund (mutual fund) catalog tools.
//!
//! Each tool serializes a `longbridge::fund` SDK model through
//! [`crate::tools::tool_json`]. Those models decode with `#[serde(default)]`
//! and have no optional fields, so every field below is always present (an
//! upstream gap arrives as `""`, `0` or `false`, not as a missing key).
//! Numbers the upstream sends as strings stay strings; unix-second
//! timestamps the SDK keeps as `i64` are serialized as numeric strings.
//! Fields the SDK models as free-form JSON are typed from production
//! responses and kept optional.

use rmcp::schemars::JsonSchema;
use rmcp::serde::Serialize;

/// One fund in `fund_hot`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundHotItem {
    /// Fund counter_id, e.g. `UT/FD/HK0000384492`; pass it to the other
    /// `fund_*` tools.
    pub counter_id: String,
    /// Fund name.
    pub name: String,
    /// Fund currency, e.g. "HKD" / "USD".
    pub currency: String,
    /// Asset class code (server-defined).
    pub asset_class: i64,
    /// Asset class name, e.g. equity / bond / money market.
    pub asset_class_name: String,
    /// Risk level code (server-defined).
    pub risk_level: i64,
    /// Risk level name.
    pub risk_level_name: String,
    /// Return over `time_interval` (decimal string).
    pub earning_rate: String,
    /// Window `earning_rate` covers, e.g. "1y".
    pub time_interval: String,
    /// Minimum purchase amount in the fund currency (decimal string).
    pub purchase_amount: String,
    /// Promotional recommendation text.
    pub recommendation_text: String,
    /// Recent performance points for a sparkline.
    pub fund_performances: Vec<FundPerformancePoint>,
}

/// One point of `fund_hot`'s recent-performance series.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundPerformancePoint {
    /// Point date as sent upstream.
    pub date: String,
    /// Value at that date (decimal string).
    pub last_done: String,
}

/// One fund in `fund_list`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundListItem {
    /// Fund counter_id, e.g. `UT/FD/HK0000384492`; pass it to the other
    /// `fund_*` tools.
    pub counter_id: String,
    /// Fund code.
    pub code: String,
    /// ISIN.
    pub isin: String,
    /// Fund name.
    pub name: String,
    /// Fund description.
    pub description: String,
    /// Fund currency, e.g. "HKD" / "USD".
    pub currency: String,
    /// Product type (server-defined).
    pub product: String,
    /// Asset class code (server-defined).
    pub asset_class: i64,
    /// Asset class name.
    pub asset_class_name: String,
    /// Risk level code (server-defined).
    pub risk_level: i64,
    /// Risk level name.
    pub risk_level_name: String,
    /// Return over `time_interval` (decimal string; empty for an interval the
    /// upstream does not fill).
    pub earning_rate: String,
    /// Window `earning_rate` covers, e.g. "1y".
    pub time_interval: String,
    /// Latest unit value (NAV) in the fund currency (decimal string).
    pub unit_value: String,
    /// Whether the user holds this fund.
    pub holding: bool,
    /// Minimum purchase amount in the fund currency (decimal string).
    pub purchase_amount: String,
    /// Promotional recommendation text.
    pub recommendation_text: String,
}

/// One option of a `fund_filters` list.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundFilterOption {
    /// Option key to send in `fund_list`'s `filter`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Display label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

/// Returned by `fund_filters`: the options `fund_list` accepts, per filter.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundFiltersResponse {
    /// Asset class options.
    pub asset_class: Vec<FundFilterOption>,
    /// Fund company options.
    pub company: Vec<FundFilterOption>,
    /// Currency options.
    pub currency: Vec<FundFilterOption>,
    /// Industry category options.
    pub industry_category_name: Vec<FundFilterOption>,
    /// Risk level options.
    pub risk_level: Vec<FundFilterOption>,
}

/// One holding in a fund's asset allocation.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundAssetAllocationItem {
    /// Security code.
    pub code: String,
    /// Security counter id.
    pub counter_id: String,
    /// Security name.
    pub name: String,
    /// Weight in the fund (decimal string).
    pub position_ratio: String,
}

/// A fund's asset allocation.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundAssetAllocation {
    /// Allocation type code (server-defined).
    pub asset_type: i64,
    /// Report date of the allocation, as sent upstream.
    pub report_date: String,
    /// Top holdings.
    pub lists: Vec<FundAssetAllocationItem>,
}

/// Returned by `fund_detail`: a fund's profile, dealing terms and fees.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundDetailResponse {
    /// Fund name.
    pub name: String,
    /// Fund code.
    pub code: String,
    /// ISIN.
    pub isin: String,
    /// Fund currency, e.g. "HKD" / "USD".
    pub currency: String,
    /// Fund manager.
    pub manager: String,
    /// Product type (server-defined).
    pub product: String,
    /// Sales channel (server-defined).
    pub channel: String,
    /// Asset class code (server-defined).
    pub asset_class: i64,
    /// Asset class name.
    pub asset_class_name: String,
    /// Risk level code (server-defined).
    pub risk_level: i64,
    /// Risk level name.
    pub risk_level_name: String,
    /// Rating (server-defined scale).
    pub rating: i64,
    /// Fund profile text.
    pub profile: String,
    /// Introduction text.
    pub introduce: String,
    /// Localized product information.
    pub product_information_locals: String,
    /// Whether the fund can be bought now (1 = yes).
    pub purchasable: i64,
    /// Whether the fund can be redeemed now (1 = yes).
    pub redeemable: i64,
    /// Verification status code (server-defined).
    pub verify_status: i64,
    /// Minimum first purchase amount (decimal string).
    pub purchase_amount: String,
    /// Minimum additional purchase amount (decimal string).
    pub additional_purchase_amount: String,
    /// Minimum redemption amount (decimal string).
    pub redemption_amount: String,
    /// Minimum holding in cash (decimal string).
    pub min_hold_cash: String,
    /// Minimum holding in units (decimal string).
    pub min_hold_share: String,
    /// Minimum units per redemption (decimal string).
    pub min_sell_share: String,
    /// Subscription fee rate (decimal string).
    pub purchase_rate: String,
    /// Bill purchase fee rate (decimal string).
    pub bill_purchase_rate: String,
    /// Management fee rate (decimal string).
    pub manage_rate: String,
    /// Performance (excess return) fee (decimal string).
    pub excess_return_fee: String,
    /// GST rate (decimal string).
    pub gst_rate: String,
    /// Whether the fund charges no sales load.
    pub no_load: bool,
    /// Year-to-date yield (decimal string).
    pub year_to_date_yield: String,
    /// How `year_to_date_yield` is computed (server-defined code).
    pub ytd_yield_type: i64,
    /// Order cut-off time, as sent upstream.
    pub cut_off_time: String,
    /// NAV deadline, as sent upstream.
    pub nav_deadline: String,
    /// Days until a subscription is confirmed.
    pub affirm_day: i64,
    /// Days until a subscription amount is confirmed, as sent upstream.
    pub amount_affirm_day: String,
    /// Days until a purchase is confirmed, as sent upstream.
    pub purchase_affirm_day: String,
    /// Days until a trade settles.
    pub done_day: i64,
    /// Days until a redemption settles, as sent upstream.
    pub redemption_done_day: String,
    /// Redemption notice period in days, as sent upstream.
    pub redemption_advance_day: String,
    /// Redemption opening days (display text).
    pub redemption_open_day_shows: String,
    /// Redemption closed periods (display text).
    pub redemption_close_period_shows: String,
    /// Monthly fundraising day, as sent upstream.
    pub month_raise_day: String,
    /// Open date, as sent upstream.
    pub open_date: String,
    /// Open period, as sent upstream.
    pub open_period: String,
    /// Closed period, as sent upstream.
    pub close_period: String,
    /// Whether the fund is a derivative product.
    pub derivatives: bool,
    /// Whether the fund is a complex product.
    pub is_complex: bool,
    /// Whether the fund is a cash-plus fund.
    pub is_cash_plus: bool,
    /// Whether the fund is a new cash-plus fund.
    pub is_new_cash_plus: bool,
    /// Whether the fund is a Yinghebao fund.
    pub is_yinghebao: bool,
    /// Whether the fund is a virtual-currency fund.
    pub virtual_currency: bool,
    /// Asset allocation and top holdings; absent when the upstream has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_allocation: Option<FundAssetAllocation>,
}

/// One scored dimension of `fund_analysis` / `fund_analysis_detail`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundAnalysisDimension {
    /// Whether this dimension is shown for the fund.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visible: Option<bool>,
    /// Score as a percentile among peers (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score_pct: Option<String>,
    /// Level code (server-defined).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<i64>,
    /// Per-metric breakdown (`fund_analysis_detail` only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items: Option<Vec<FundAnalysisMetric>>,
}

/// One metric behind a [`FundAnalysisDimension`].
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundAnalysisMetric {
    /// Metric code (server-defined).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metric_code: Option<String>,
    /// The fund's value for the metric (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fund_value: Option<String>,
    /// Category average for the metric (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category_avg: Option<String>,
    /// The fund's rank in its category.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rank: Option<i64>,
    /// Number of funds ranked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<i64>,
}

/// Returned by `fund_analysis` (and, with `available_periods` and per-metric
/// `items`, by `fund_analysis_detail`).
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundAnalysisResponse {
    /// Whether the analysis is shown for this fund.
    pub visible: bool,
    /// Period selector the analysis was computed for (server-defined).
    pub actual_period: i64,
    /// Period selectors that can be passed as `period`
    /// (`fund_analysis_detail` only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_periods: Option<Vec<i64>>,
    /// Last update time, as sent upstream (RFC3339 when the upstream sends
    /// unix seconds).
    pub updated_at: String,
    /// Return ability; null when not available.
    pub return_ability: Option<FundAnalysisDimension>,
    /// Risk control ability; null when not available.
    pub risk_ability: Option<FundAnalysisDimension>,
    /// Cost level; null when not available.
    pub cost_level: Option<FundAnalysisDimension>,
    /// Value for money; null when not available.
    pub value_for_money: Option<FundAnalysisDimension>,
}

/// One fund-performance point of `fund_trend`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundTrendPoint {
    /// NAV date, as sent upstream.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nav_date: Option<String>,
    /// NAV at that date (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nav: Option<String>,
    /// Cumulative change since the start of the period (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_percent: Option<String>,
}

/// A benchmark series in `fund_trend`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundTrendContrast {
    /// Benchmark name.
    pub benchmark_name: String,
    /// Benchmark points (server-defined structure).
    pub performances: Vec<serde_json::Value>,
}

/// Returned by `fund_trend`: the fund's NAV trend chart.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundTrendResponse {
    /// Period selector the chart covers (server-defined).
    pub actual_period: i64,
    /// Period selectors that can be passed as `period`.
    pub available_periods: Vec<i64>,
    /// The fund's points.
    pub fund_performances: Vec<FundTrendPoint>,
    /// Category-average points (server-defined structure).
    pub category_average_performances: Vec<serde_json::Value>,
    /// Benchmark series, or null when the fund has none.
    pub contrast_performances: Option<FundTrendContrast>,
}

/// One calendar-year return in `fund_annual_returns`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundAnnualReturn {
    /// Calendar year.
    pub year: i64,
    /// Return over that year (decimal string).
    pub change_percent: String,
}

/// One calendar-quarter return in `fund_quarterly_returns`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundQuarterlyReturn {
    /// Calendar year.
    pub year: i64,
    /// Quarter of the year, 1 to 4.
    pub quarter: i64,
    /// Return over that quarter (decimal string).
    pub change_percent: String,
}

/// One row of `fund_performance`: trailing returns, peer ranks and peer
/// counts per window. Returns are decimal strings; an empty string means the
/// fund has no figure for that window.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundPerformanceRow {
    /// Fund counter_id.
    pub counter_id: String,
    /// Fund name.
    pub fund_name: String,
    /// Last update time (unix seconds as a string).
    pub update_time: String,
    /// Seven-day annualized yield, for money-market funds (decimal string).
    pub seven_days_annualized: String,
    /// Income per ten thousand units, for money-market funds (decimal string).
    pub ten_thousand_price: String,
    /// Return over 1 day.
    pub performance_return_one_day: String,
    /// Return over 1 week.
    pub performance_return_one_week: String,
    /// Return over 1 month.
    pub performance_return_one_month: String,
    /// Return over 3 months.
    pub performance_return_three_months: String,
    /// Return over 6 months.
    pub performance_return_six_months: String,
    /// Return year to date.
    pub performance_return_ytd: String,
    /// Return over 1 year.
    pub performance_return_one_year: String,
    /// Return over 2 years.
    pub performance_return_two_years: String,
    /// Return over 3 years.
    pub performance_return_three_years: String,
    /// Return over 5 years.
    pub performance_return_five_years: String,
    /// Return over 10 years.
    pub performance_return_ten_years: String,
    /// Peer rank over 1 day.
    pub performance_rank_one_day: i64,
    /// Peer rank over 1 week.
    pub performance_rank_one_week: i64,
    /// Peer rank over 1 month.
    pub performance_rank_one_month: i64,
    /// Peer rank over 3 months.
    pub performance_rank_three_months: i64,
    /// Peer rank over 6 months.
    pub performance_rank_six_months: i64,
    /// Peer rank year to date.
    pub performance_rank_ytd: i64,
    /// Peer rank over 1 year.
    pub performance_rank_one_year: i64,
    /// Peer rank over 2 years.
    pub performance_rank_two_years: i64,
    /// Peer rank over 3 years.
    pub performance_rank_three_years: i64,
    /// Peer rank over 5 years.
    pub performance_rank_five_years: i64,
    /// Peer rank over 10 years.
    pub performance_rank_ten_years: i64,
    /// Peers ranked over 1 day.
    pub performance_total_one_day: i64,
    /// Peers ranked over 1 week.
    pub performance_total_one_week: i64,
    /// Peers ranked over 1 month.
    pub performance_total_one_month: i64,
    /// Peers ranked over 3 months.
    pub performance_total_three_months: i64,
    /// Peers ranked over 6 months.
    pub performance_total_six_months: i64,
    /// Peers ranked year to date.
    pub performance_total_ytd: i64,
    /// Peers ranked over 1 year.
    pub performance_total_one_year: i64,
    /// Peers ranked over 2 years.
    pub performance_total_two_years: i64,
    /// Peers ranked over 3 years.
    pub performance_total_three_years: i64,
    /// Peers ranked over 5 years.
    pub performance_total_five_years: i64,
    /// Peers ranked over 10 years.
    pub performance_total_ten_years: i64,
    /// Annualized return over 1 year.
    pub annualized_return_one: String,
    /// Annualized return over 2 years.
    pub annualized_return_two: String,
    /// Annualized return over 3 years.
    pub annualized_return_three: String,
    /// Annualized return over 5 years.
    pub annualized_return_five: String,
    /// Annualized return over 10 years.
    pub annualized_return_ten: String,
}

/// One point of a `fund_performance_comparison` series.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundComparisonPoint {
    /// Point date, as sent upstream.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// Point date, `yyyy-mm-dd` when upstream sends a date.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date_format: Option<String>,
    /// Value at that date (decimal string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_done: Option<String>,
    /// `last_done` formatted for display.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_done_format: Option<String>,
    /// Change formatted for display.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_percent_format: Option<String>,
}

/// A named contrast series in `fund_performance_comparison`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundComparisonSeries {
    /// Series name (benchmark or peer average).
    pub name: String,
    /// Series points.
    pub performances: Vec<FundComparisonPoint>,
}

/// Returned by `fund_performance_comparison`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundPerformanceComparisonResponse {
    /// The fund's own series.
    pub fund_performances: Vec<FundComparisonPoint>,
    /// Benchmark / peer series to compare against.
    pub contrast_performances: Vec<FundComparisonSeries>,
}

/// One NAV point in `fund_nav`, `fund_nav_history` and `fund_nav_range`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundNavRow {
    /// Fund counter_id.
    pub counter_id: String,
    /// Fund name.
    pub counter_name: String,
    /// ISIN.
    pub isin: String,
    /// Fund currency.
    pub currency: String,
    /// NAV in the fund currency (decimal string).
    pub value: String,
    /// `value` formatted for display.
    pub value_format: String,
    /// Change from the previous NAV (decimal string).
    pub change: String,
    /// Percent change from the previous NAV (decimal string).
    pub change_percent: String,
    /// `change_percent` formatted for display.
    pub change_percent_format: String,
    /// NAV date, `yyyy-mm-dd` when upstream sends a date.
    pub date_format: String,
    /// Last update time (unix seconds as a string).
    pub last_update_time: String,
}

/// One holding in `fund_holdings`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundHolding {
    /// Holding name.
    pub name: String,
    /// Holding type (server-defined, e.g. stock / bond).
    pub holding_type: String,
    /// Weight in the fund (decimal string).
    pub weighting: String,
    /// Shares held (decimal string).
    pub shares: String,
    /// Market value of the holding (decimal string).
    pub market_value: String,
    /// Change in shares since the previous report (decimal string).
    pub share_change: String,
    /// Percent change in shares since the previous report (decimal string).
    pub share_change_percent: String,
    /// Industry name.
    pub industry_name: String,
    /// Country name.
    pub country_name: String,
    /// Bond type code, for bonds.
    pub bond_type: String,
    /// Bond type name, for bonds.
    pub bond_type_name: String,
    /// Maturity date, for bonds, as sent upstream.
    pub maturity_date: String,
}

/// Returned by `fund_holdings`: a fund's top-10 holdings.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundHoldingsResponse {
    /// Report date of the holdings, as sent upstream.
    pub report_date: String,
    /// Combined weight of the listed holdings (decimal string).
    pub weighting: String,
    /// The holdings.
    pub holdings: Vec<FundHolding>,
}

/// One stock in `fund_stock_holdings`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FundStockHolding {
    /// Stock counter id.
    pub counter_id: String,
    /// Stock code.
    pub code: String,
    /// Stock name.
    pub name: String,
    /// Currency.
    pub currency: String,
    /// Weight in the fund (decimal string).
    pub position_ratio: String,
    /// Report date of the holding, as sent upstream.
    pub report_date: String,
}
