use longbridge::DcRegion;
use longbridge::trade::TradeContext;
use rmcp::ErrorData as McpError;
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::schemars::JsonSchema;
use rmcp::serde::Deserialize;

use crate::auth::jwt::is_papertrading;
use crate::error::Error;
use crate::serialize::{convert_unix_paths, drop_keys};
use crate::tools::support::http_client::{
    http_get_tool, http_get_tool_unix, http_get_value, value_result,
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
    /// Security symbol, e.g. "700.HK".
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
    let paper = is_papertrading(&mctx.token);
    if mctx.dc_region().await == DcRegion::Us {
        // `/v1/asset/exchange_rates` is not deployed in the US data center (it
        // fails with `code 12`); US accounts read the US account's own rates.
        let (ctx, _) = TradeContext::new(mctx.create_config());
        let result = ctx.us_exchange_rates().await.map_err(Error::longbridge)?;
        let mut value = us_align::exchange_rates(&result.exchanges);
        mark_papertrading_rates(&mut value, paper);
        return tool_json(&value);
    }
    let client = mctx.create_http_client();
    let mut value = http_get_value(&client, "/v1/asset/exchange_rates", &[]).await?;
    // Longbridge's asset FX feed is a single mid-reference rate: `bid_rate` and
    // `offer_rate` always equal `average_rate` (verified across all supported
    // currencies), so they carry no spread information. Keep only `average_rate`.
    drop_keys(&mut value, &["bid_rate", "offer_rate"]);
    mark_papertrading_rates(&mut value, paper);
    value_result(&value)
}

/// What `exchange_rate` tells the model on a paper-trading account, whose rates
/// are the simulated account's fixed conversion rates (e.g. USD/HKD 7.0001).
pub const PAPERTRADING_RATES_NOTE: &str = "Paper-trading account: these are the simulated \
     account's fixed conversion rates, not market exchange rates. Do not quote them as \
     the market rate; use fx_rate for market reference rates.";

/// Marks an `exchange_rate` response from a paper-trading token with
/// `paper_trading: true` and [`PAPERTRADING_RATES_NOTE`]; a real-money
/// response is left as is.
fn mark_papertrading_rates(value: &mut serde_json::Value, paper: bool) {
    if !paper {
        return;
    }
    if let Some(map) = value.as_object_mut() {
        map.insert("paper_trading".to_owned(), serde_json::Value::Bool(true));
        map.insert(
            "note".to_owned(),
            serde_json::Value::String(PAPERTRADING_RATES_NOTE.to_owned()),
        );
    }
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
    surface_profit_as_of_dates(&mut value);

    Ok(CallToolResult::success(vec![ContentBlock::text(
        value.to_string(),
    )]))
}

/// Puts the per-security items' as-of date next to the summary's.
///
/// The summary (`updated_date`) and `sublist.items` (`sublist.updated_date`)
/// come from two upstream endpoints that refresh separately; the items are
/// often a day behind, so their profits need not add up to `sum_profit`.
/// Copies the items' date to a top-level `items_updated_date` and, when the
/// two dates differ, adds a `note` saying so. Nothing is recomputed.
fn surface_profit_as_of_dates(value: &mut serde_json::Value) {
    let date = |v: Option<&serde_json::Value>| {
        v.and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(str::to_owned)
    };
    let Some(map) = value.as_object_mut() else {
        return;
    };
    let summary = date(map.get("updated_date"));
    let Some(items) = date(map.get("sublist").and_then(|s| s.get("updated_date"))) else {
        return;
    };
    if let Some(summary) = summary.filter(|summary| *summary != items) {
        map.insert(
            "note".to_owned(),
            serde_json::Value::String(format!(
                "sublist items are as of {items}, the summary as of {summary}: the items' \
                 profits need not add up to sum_profit."
            )),
        );
    }
    map.insert(
        "items_updated_date".to_owned(),
        serde_json::Value::String(items),
    );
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

    fn rates() -> serde_json::Value {
        serde_json::json!({"exchanges": [
            {"base_currency": "HKD", "other_currency": "USD", "average_rate": 7.0001}
        ]})
    }

    #[test]
    fn profit_analysis_surfaces_the_items_as_of_date() {
        let mut value = serde_json::json!({
            "updated_date": "2026-12-25",
            "sum_profit": "9446.69",
            "sublist": {"updated_date": "2026-12-24", "items": []}
        });
        surface_profit_as_of_dates(&mut value);
        assert_eq!(
            value["items_updated_date"], "2026-12-24",
            "the items' date sits next to the summary's"
        );
        let note = value["note"].as_str().expect("differing dates get a note");
        assert!(
            note.contains("2026-12-24") && note.contains("2026-12-25"),
            "the note names both dates: {note}"
        );
        assert_eq!(value["sum_profit"], "9446.69", "no figure is recomputed");
    }

    #[test]
    fn profit_analysis_adds_no_note_when_the_dates_agree() {
        let mut value = serde_json::json!({
            "updated_date": "2026-12-24",
            "sublist": {"updated_date": "2026-12-24"}
        });
        surface_profit_as_of_dates(&mut value);
        assert_eq!(value["items_updated_date"], "2026-12-24", "date surfaced");
        assert!(value.get("note").is_none(), "same day: nothing to explain");

        let bare = serde_json::json!({"updated_date": "2026-12-24", "sublist": {"items": []}});
        let mut value = bare.clone();
        surface_profit_as_of_dates(&mut value);
        assert_eq!(value, bare, "no items date: unchanged");
    }

    #[test]
    fn exchange_rate_marks_papertrading_tokens() {
        use crate::auth::jwt::test_prefixed_token;

        let paper = test_prefixed_token(r#"{"ac":"lb_papertrading"}"#);
        let mut value = rates();
        mark_papertrading_rates(&mut value, is_papertrading(&paper));
        assert_eq!(
            value["paper_trading"],
            serde_json::Value::Bool(true),
            "a paper-trading token is flagged"
        );
        let note = value["note"].as_str().expect("a paper-trading note");
        assert!(note.contains("fx_rate"), "the note points to fx_rate");
        assert_eq!(
            value["exchanges"],
            rates()["exchanges"],
            "the rates themselves are untouched"
        );
    }

    #[test]
    fn exchange_rate_leaves_real_money_tokens_unmarked() {
        use crate::auth::jwt::test_prefixed_token;

        for token in [
            test_prefixed_token(r#"{"ac":"lb"}"#),
            "opaque-token".to_owned(),
        ] {
            let mut value = rates();
            mark_papertrading_rates(&mut value, is_papertrading(&token));
            assert_eq!(value, rates(), "a real-money response is unchanged");
        }
    }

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
