use longbridge::DcRegion;
use longbridge::trade::TradeContext;
use rmcp::ErrorData as McpError;
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::schemars::JsonSchema;
use rmcp::serde::Deserialize;

use crate::error::Error;
use crate::serialize::convert_unix_paths;
use crate::tools::support::http_client::{
    http_get_tool, http_get_tool_dropping, http_get_tool_unix,
};
use crate::tools::support::us_align;
use crate::tools::tool_json;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProfitAnalysisParam {
    /// Start date (yyyy-mm-dd). Must be paired with `end_date`; passing only one returns empty results.
    #[serde(alias = "start")]
    pub start_date: Option<String>,
    /// End date (yyyy-mm-dd). Must be paired with `start_date`; passing only one returns empty results.
    #[serde(alias = "end")]
    pub end_date: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProfitAnalysisDetailParam {
    /// Security symbol, e.g. "700.HK". Use the canonical form — a padded code like "00700.HK" returns an empty record, not an error.
    pub symbol: String,
    /// Start date (yyyy-mm-dd). Must be paired with `end_date`; passing only one returns empty results.
    #[serde(alias = "start")]
    pub start_date: Option<String>,
    /// End date (yyyy-mm-dd). Must be paired with `start_date`; passing only one returns empty results.
    #[serde(alias = "end")]
    pub end_date: Option<String>,
}

fn date_to_unix(s: &str, end_of_day: bool) -> Result<i64, McpError> {
    let date = time::Date::parse(s, time::macros::format_description!("[year]-[month]-[day]"))
        .map_err(|e| McpError::invalid_params(format!("invalid date '{s}': {e}"), None))?;
    let t = if end_of_day {
        time::Time::from_hms(23, 59, 59).expect("valid time")
    } else {
        time::Time::MIDNIGHT
    };
    Ok(time::PrimitiveDateTime::new(date, t)
        .assume_utc()
        .unix_timestamp())
}

pub async fn exchange_rate(mctx: &crate::tools::McpContext) -> Result<CallToolResult, McpError> {
    if mctx.dc_region().await == DcRegion::Us {
        // `/v1/asset/exchange_rates` is not deployed in the US data center (it
        // fails with `code 12`); US accounts read the US account's own rates.
        let (ctx, _) = TradeContext::new(mctx.create_config());
        let result = ctx.us_exchange_rates().await.map_err(Error::longbridge)?;
        return tool_json(&us_align::exchange_rates(&result.exchanges));
    }
    let client = mctx.create_http_client();
    // Longbridge's asset FX feed is a single mid-reference rate: `bid_rate` and
    // `offer_rate` always equal `average_rate` (verified across all supported
    // currencies), so they carry no spread information. Keep only `average_rate`.
    http_get_tool_dropping(
        &client,
        "/v1/asset/exchange_rates",
        &[],
        &["bid_rate", "offer_rate"],
    )
    .await
}

pub async fn profit_analysis(
    mctx: &crate::tools::McpContext,
    p: ProfitAnalysisParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();

    let start_ts = p
        .start_date
        .as_deref()
        .map(|s| date_to_unix(s, false))
        .transpose()?;
    let end_ts = p
        .end_date
        .as_deref()
        .map(|s| date_to_unix(s, true))
        .transpose()?;

    let start_str = start_ts.map(|v| v.to_string());
    let end_str = end_ts.map(|v| v.to_string());

    let mut summary_params: Vec<(&str, &str)> = Vec::new();
    let mut sublist_params: Vec<(&str, &str)> = vec![("profit_or_loss", "all")];

    if let Some(ref s) = start_str {
        summary_params.push(("start", s.as_str()));
        sublist_params.push(("start", s.as_str()));
    }
    if let Some(ref e) = end_str {
        summary_params.push(("end", e.as_str()));
        sublist_params.push(("end", e.as_str()));
    }

    let (summary_result, sublist_result) = tokio::join!(
        http_get_tool(
            &client,
            "/v1/portfolio/profit-analysis-summary",
            &summary_params
        ),
        http_get_tool(
            &client,
            "/v1/portfolio/profit-analysis-sublist",
            &sublist_params
        ),
    );

    let summary_text = summary_result?
        .content
        .into_iter()
        .next()
        .and_then(|c| c.as_text().map(|t| t.text.clone()))
        .unwrap_or_default();
    let sublist_text = sublist_result?
        .content
        .into_iter()
        .next()
        .and_then(|c| c.as_text().map(|t| t.text.clone()))
        .unwrap_or_default();

    let summary: serde_json::Value =
        serde_json::from_str(&summary_text).map_err(|e| Error::Other(e.to_string()))?;
    let sublist: serde_json::Value =
        serde_json::from_str(&sublist_text).map_err(|e| Error::Other(e.to_string()))?;

    let mut merged = match summary {
        serde_json::Value::Object(m) => m,
        other => {
            let mut map = serde_json::Map::new();
            map.insert("data".to_owned(), other);
            map
        }
    };
    merged.insert("sublist".to_owned(), sublist);

    let mut value = serde_json::Value::Object(merged);
    convert_unix_paths(&mut value, &["start_time", "end_time", "trade_update_time"]);

    Ok(CallToolResult::success(vec![ContentBlock::text(
        value.to_string(),
    )]))
}

pub async fn profit_analysis_detail(
    mctx: &crate::tools::McpContext,
    p: ProfitAnalysisDetailParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();

    let start_ts = p
        .start_date
        .as_deref()
        .map(|s| date_to_unix(s, false))
        .transpose()?;
    let end_ts = p
        .end_date
        .as_deref()
        .map(|s| date_to_unix(s, true))
        .transpose()?;

    let start_str = start_ts.map(|v| v.to_string());
    let end_str = end_ts.map(|v| v.to_string());

    let mut params: Vec<(&str, &str)> = vec![("symbol", p.symbol.as_str())];
    if let Some(ref s) = start_str {
        params.push(("start", s.as_str()));
    }
    if let Some(ref e) = end_str {
        params.push(("end", e.as_str()));
    }

    http_get_tool_unix(
        &client,
        "/v1/portfolio/profit-analysis/detail",
        &params,
        &["start", "end"],
    )
    .await
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProfitAnalysisRealizedParam {
    /// Currency to report in, e.g. "USD" (default: "USD"). US accounts only.
    pub currency: Option<String>,
    /// Filter by asset category. Omit (or `ALL`) for all.
    #[schemars(extend("enum" = CATEGORY_VALUES))]
    pub category: Option<String>,
}

/// The `category` names `map_realized_pl_category` maps to a backend code.
pub const CATEGORY_VALUES: &[&str] = &["STOCK", "OPTION", "CRYPTO", "ALL"];

/// Maps a friendly category name to the numeric-string code the backend
/// actually accepts. The SDK's own doc comment on `GetUSRealizedPLOptions`
/// claims `"STOCK"`/`"OPTION"`/`"CRYPTO"` are valid, but sending those
/// literal strings 500s in practice (confirmed against a real staging
/// account) — only the numeric codes ("1"/"2"/"3", ""/"0" = all) work.
/// Anything not recognized is passed through unchanged (covers callers who
/// already send a numeric code, and preserves forward-compatibility with
/// any new backend-defined value).
fn map_realized_pl_category(input: &str) -> String {
    match input.trim().to_ascii_uppercase().as_str() {
        "STOCK" => "1".to_string(),
        "OPTION" => "2".to_string(),
        "CRYPTO" => "3".to_string(),
        "ALL" => String::new(),
        _ => input.to_string(),
    }
}

/// Get realized profit-and-loss for a US account, broken down by category
/// (stock/option/crypto) and period. US-region accounts only — calling this
/// from a non-US account fails with a DcRegionRestricted error, since the
/// underlying SDK method is US-DC-restricted.
pub async fn profit_analysis_realized(
    mctx: &crate::tools::McpContext,
    p: ProfitAnalysisRealizedParam,
) -> Result<CallToolResult, McpError> {
    let (ctx, _) = longbridge::trade::TradeContext::new(mctx.create_config());
    let category = p
        .category
        .as_deref()
        .map(map_realized_pl_category)
        .unwrap_or_default();
    let opts = longbridge::trade::GetUSRealizedPLOptions {
        currency: p.currency.unwrap_or_else(|| "USD".to_string()),
        category,
    };
    let result = ctx.us_realized_pl(opts).await.map_err(Error::longbridge)?;
    let mut value = serde_json::to_value(&result).map_err(Error::Serialize)?;
    crate::tools::support::us_normalize::normalize_us_realized_pl(&mut value);
    tool_json(&value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_realized_pl_category_translates_friendly_names_to_backend_codes() {
        assert_eq!(map_realized_pl_category("STOCK"), "1");
        assert_eq!(map_realized_pl_category("stock"), "1");
        assert_eq!(map_realized_pl_category("OPTION"), "2");
        assert_eq!(map_realized_pl_category("CRYPTO"), "3");
        assert_eq!(map_realized_pl_category("ALL"), "");
        assert_eq!(map_realized_pl_category(""), "");
    }

    #[test]
    fn every_advertised_category_maps_to_a_backend_code() {
        let codes: Vec<String> = CATEGORY_VALUES
            .iter()
            .map(|c| map_realized_pl_category(c))
            .collect();
        assert_eq!(
            codes,
            ["1", "2", "3", ""],
            "each category must map to its code"
        );
    }

    #[test]
    fn map_realized_pl_category_passes_through_unrecognized_values() {
        // Callers who already send a numeric code, or any future
        // backend-defined value, must not be silently altered.
        assert_eq!(map_realized_pl_category("1"), "1");
        assert_eq!(map_realized_pl_category("something-else"), "something-else");
    }

    /// Deserialize `value` into `T`, naming `what` on failure.
    fn parse<T>(what: &str, value: serde_json::Value) -> T
    where
        T: serde::de::DeserializeOwned,
    {
        serde_json::from_value(value).unwrap_or_else(|e| panic!("{what} must deserialize: {e}"))
    }

    /// The range and page-size parameters renamed to the shared dictionary
    /// (`start_date`/`end_date`, `start_time`/`end_time`, `page_size`) still
    /// read the names they were published under.
    #[test]
    fn renamed_range_and_page_params_read_their_old_names() {
        use serde_json::json;

        use crate::tools::{atm, fund, ipo, reward, trade};

        let p: ProfitAnalysisParam = parse(
            "profit_analysis",
            json!({"start": "2026-01-01", "end": "2026-01-31"}),
        );
        assert_eq!(
            (p.start_date.as_deref(), p.end_date.as_deref()),
            (Some("2026-01-01"), Some("2026-01-31")),
            "profit_analysis start/end"
        );
        let p: ProfitAnalysisDetailParam = parse(
            "profit_analysis_detail",
            json!({"symbol": "700.HK", "start": "2026-01-01", "end": "2026-01-31"}),
        );
        assert_eq!(
            (p.start_date.as_deref(), p.end_date.as_deref()),
            (Some("2026-01-01"), Some("2026-01-31")),
            "profit_analysis_detail start/end"
        );

        let old_at = json!({"start_at": "2026-01-01", "end_at": "2026-01-31"});
        let p: trade::CashFlowParam = parse("cash_flow", old_at.clone());
        assert_eq!(
            (p.start_time.as_str(), p.end_time.as_str()),
            ("2026-01-01", "2026-01-31"),
            "cash_flow start_at/end_at"
        );
        let p: trade::HistoryOrdersParam = parse("history_orders", old_at.clone());
        assert_eq!(
            (p.start_time.as_str(), p.end_time.as_str()),
            ("2026-01-01", "2026-01-31"),
            "history_orders start_at/end_at"
        );
        let p: trade::HistoryExecutionsParam = parse("history_executions", old_at);
        assert_eq!(
            (p.start_time.as_str(), p.end_time.as_str()),
            ("2026-01-01", "2026-01-31"),
            "history_executions start_at/end_at"
        );

        let old_range = json!({"start": "2026-01-01", "end": "2026-01-31", "size": 7});
        let want = (Some("2026-01-01"), Some("2026-01-31"), Some(7));
        let p: atm::WithdrawalParam = parse("withdrawals", old_range.clone());
        assert_eq!(
            (p.start_time.as_deref(), p.end_time.as_deref(), p.page_size),
            want,
            "withdrawals"
        );
        let p: atm::DepositParam = parse("deposits", old_range.clone());
        assert_eq!(
            (p.start_time.as_deref(), p.end_time.as_deref(), p.page_size),
            want,
            "deposits"
        );
        let p: atm::StockTransferInParam = parse("stock_transfers_in", old_range.clone());
        assert_eq!(
            (p.start_time.as_deref(), p.end_time.as_deref(), p.page_size),
            want,
            "stock_transfers_in"
        );
        let p: atm::StockTransferOutParam = parse("stock_transfers_out", old_range.clone());
        assert_eq!(
            (p.start_time.as_deref(), p.end_time.as_deref(), p.page_size),
            want,
            "stock_transfers_out"
        );
        let p: reward::RewardRecordsParam = parse("reward_records", old_range);
        assert_eq!(
            (p.start_time.as_deref(), p.end_time.as_deref(), p.page_size),
            want,
            "reward_records"
        );

        let p: reward::CouponsParam = parse("coupons", json!({"size": 7}));
        assert_eq!(p.page_size, Some(7), "coupons size");
        let p: ipo::IpoOrdersParam = parse("ipo_orders", json!({"size": 7}));
        assert_eq!(p.page_size, Some(7), "ipo_orders size");
        let p: ipo::IpoProfitLossParam = parse("ipo_profit_loss", json!({"size": 7}));
        assert_eq!(p.page_size, Some(7), "ipo_profit_loss size");

        let p: fund::CounterIdPageParam = parse(
            "fund_annual_returns",
            json!({"counter_id": "UT/FD/X", "size": 7}),
        );
        assert_eq!(p.page_size, Some(7), "fund page size");
        let p: fund::FundPositionParam = parse(
            "fund_position",
            json!({"counter_id": "UT/FD/X", "start": "2026-01-01", "end": "2026-01-31"}),
        );
        assert_eq!(
            (p.start_date.as_deref(), p.end_date.as_deref()),
            (Some("2026-01-01"), Some("2026-01-31")),
            "fund_position start/end"
        );
        let p: fund::FundPositionProfitsParam = parse(
            "fund_position_profits",
            json!({"counter_id": "UT/FD/X", "start": "2026-01-01", "end": "2026-01-31", "size": 7}),
        );
        assert_eq!(
            (p.start_date.as_deref(), p.end_date.as_deref(), p.page_size),
            (Some("2026-01-01"), Some("2026-01-31"), Some(7)),
            "fund_position_profits start/end/size"
        );
        let unix = json!({"counter_id": "UT/FD/X", "start": 1, "end": 2, "size": 7});
        let p: fund::FundPositionDividendsParam = parse("fund_position_dividends", unix.clone());
        assert_eq!(
            (p.start_time, p.end_time, p.page_size),
            (Some(1), Some(2), Some(7)),
            "fund_position_dividends"
        );
        let p: fund::FundOrdersParam = parse("fund_orders", unix.clone());
        assert_eq!(
            (p.start_time, p.end_time, p.page_size),
            (Some(1), Some(2), Some(7)),
            "fund_orders"
        );
        let p: fund::FundTransactionsParam = parse("fund_transactions", unix);
        assert_eq!(
            (p.start_time, p.end_time, p.page_size),
            (Some(1), Some(2), Some(7)),
            "fund_transactions"
        );
    }
}
