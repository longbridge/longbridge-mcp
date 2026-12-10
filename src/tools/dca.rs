//! DCA (Dollar-Cost Averaging / recurring investment) tools.

use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use rmcp::schemars::JsonSchema;
use rmcp::serde::Deserialize;

use crate::tools::support::confirm::{Confirmer, Decision};
use crate::tools::support::dry_run::Scope;
use crate::tools::support::http_client::{
    http_get_tool, http_get_tool_unix, http_post_tool, http_post_value,
};
use crate::tools::support::tolerant::{
    tolerant_option_bool, tolerant_option_u32, tolerant_vec_string,
};
use crate::tools::tool_json;

/// The plan statuses the upstream API takes, as the SDK's `DCAStatus` spells
/// them. Sent unchanged.
pub const STATUS_VALUES: &[&str] = &["Active", "Suspended", "Finished"];

/// The investment frequencies the upstream API takes, as the SDK's
/// `DCAFrequency` spells them, most used first. Sent unchanged.
pub const FREQUENCY_VALUES: &[&str] = &["Monthly", "Weekly", "Daily", "Fortnightly"];

/// The trading days a weekly plan can invest on. Sent unchanged.
pub const DAY_OF_WEEK_VALUES: &[&str] = &["Mon", "Tue", "Wed", "Thu", "Fri"];

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DcaListParam {
    /// Filter by plan status. Omit to return all.
    #[schemars(extend("enum" = STATUS_VALUES))]
    pub status: Option<String>,
    /// Filter by symbol, e.g. "AAPL.US". Omit to return all plans.
    pub symbol: Option<String>,
    /// Page number (default 1)
    #[serde(default, deserialize_with = "tolerant_option_u32")]
    pub page: Option<u32>,
    /// Records per page (default 20)
    #[serde(default, deserialize_with = "tolerant_option_u32")]
    #[schemars(range(min = 1, max = 1000))]
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DcaCreateParam {
    /// Security symbol, e.g. "AAPL.US"
    pub symbol: String,
    /// Amount to invest per cycle, e.g. "100"
    pub amount: String,
    /// Investment frequency. `Fortnightly` is every two weeks.
    #[schemars(extend("enum" = FREQUENCY_VALUES))]
    pub frequency: String,
    /// Day of week for Weekly or Fortnightly plans.
    #[schemars(extend("enum" = DAY_OF_WEEK_VALUES))]
    pub day_of_week: Option<String>,
    /// Day of month for Monthly frequency (1-28)
    #[serde(default, deserialize_with = "tolerant_option_u32")]
    #[schemars(range(min = 1, max = 28))]
    pub day_of_month: Option<u32>,
    /// Allow margin financing (default false)
    #[serde(default, deserialize_with = "tolerant_option_bool")]
    pub allow_margin: Option<bool>,
    /// The `confirmation_code` from this request's dry run. WITHOUT IT NOTHING
    /// IS SENT.
    ///
    /// Omitted (the default) makes this a DRY RUN: the request is validated and
    /// echoed back with a three-digit `confirmation_code`, and nothing changes.
    /// Call once without `execute`, show the returned preview to the user, and
    /// call again quoting the code only after the user has explicitly confirmed
    /// that exact request. The code expires 10 to 20 minutes after the dry
    /// run. Never quote it back on your own initiative.
    pub execute: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DcaUpdateParam {
    /// Plan ID to update
    pub plan_id: String,
    /// New investment amount per cycle
    pub amount: Option<String>,
    /// New investment frequency. `Fortnightly` is every two weeks.
    #[schemars(extend("enum" = FREQUENCY_VALUES))]
    pub frequency: Option<String>,
    /// Day of week for Weekly or Fortnightly plans.
    #[schemars(extend("enum" = DAY_OF_WEEK_VALUES))]
    pub day_of_week: Option<String>,
    /// Day of month for Monthly frequency (1-28)
    #[serde(default, deserialize_with = "tolerant_option_u32")]
    #[schemars(range(min = 1, max = 28))]
    pub day_of_month: Option<u32>,
    /// Allow margin financing
    #[serde(default, deserialize_with = "tolerant_option_bool")]
    pub allow_margin: Option<bool>,
    /// The `confirmation_code` from this request's dry run. WITHOUT IT NOTHING
    /// IS SENT.
    ///
    /// Omitted (the default) makes this a DRY RUN: the request is validated and
    /// echoed back with a three-digit `confirmation_code`, and nothing changes.
    /// Call once without `execute`, show the returned preview to the user, and
    /// call again quoting the code only after the user has explicitly confirmed
    /// that exact request. The code expires 10 to 20 minutes after the dry
    /// run. Never quote it back on your own initiative.
    pub execute: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DcaPlanIdParam {
    /// Plan ID
    pub plan_id: String,
    /// The `confirmation_code` from this request's dry run. WITHOUT IT NOTHING
    /// IS SENT.
    ///
    /// Omitted (the default) makes this a DRY RUN: the request is validated and
    /// echoed back with a three-digit `confirmation_code`, and nothing changes.
    /// Call once without `execute`, show the returned preview to the user, and
    /// call again quoting the code only after the user has explicitly confirmed
    /// that exact request. The code expires 10 to 20 minutes after the dry
    /// run. Never quote it back on your own initiative.
    pub execute: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DcaHistoryParam {
    /// Plan ID
    pub plan_id: String,
    /// Page number (default 1)
    #[serde(default, deserialize_with = "tolerant_option_u32")]
    pub page: Option<u32>,
    /// Records per page (default 20)
    #[serde(default, deserialize_with = "tolerant_option_u32")]
    #[schemars(range(min = 1, max = 1000))]
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DcaStatsParam {
    /// Filter by symbol, e.g. "AAPL.US". Omit to return stats for all plans.
    pub symbol: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DcaCheckParam {
    /// Security symbols to check, e.g. ["AAPL.US", "TSLA.US"]
    #[serde(deserialize_with = "tolerant_vec_string")]
    #[schemars(extend("maxItems" = 500))]
    pub symbols: Vec<String>,
}

pub async fn dca_list(
    mctx: &crate::tools::McpContext,
    p: DcaListParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let page = p.page.unwrap_or(1).to_string();
    let limit = p.limit.unwrap_or(20).to_string();

    let mut params: Vec<(&str, &str)> = vec![("page", &page), ("limit", &limit)];
    if let Some(ref s) = p.status {
        params.push(("status", s.as_str()));
    }
    if let Some(ref sym) = p.symbol {
        params.push(("symbol", sym.as_str()));
    }
    http_get_tool_unix(
        &client,
        "/v1/dailycoins/query",
        &params,
        &["plans.*.next_trd_date"],
    )
    .await
}

/// Refuses a day field that the frequency does not use: `day_of_month` goes
/// with Monthly only, `day_of_week` with Weekly or Fortnightly. A field the
/// plan ignores would otherwise look accepted.
fn check_schedule(
    frequency: Option<&str>,
    day_of_week: Option<&str>,
    day_of_month: Option<u32>,
) -> Result<(), McpError> {
    let Some(frequency) = frequency else {
        return Ok(());
    };
    let frequency = frequency.trim().to_ascii_lowercase();
    if day_of_month.is_some() && frequency != "monthly" {
        return Err(McpError::invalid_params(
            format!(
                "day_of_month applies to Monthly plans only, not {frequency}; use day_of_week for Weekly or Fortnightly"
            ),
            None,
        ));
    }
    if day_of_week.is_some() && !matches!(frequency.as_str(), "weekly" | "fortnightly") {
        return Err(McpError::invalid_params(
            format!("day_of_week applies to Weekly or Fortnightly plans only, not {frequency}"),
            None,
        ));
    }
    Ok(())
}

pub async fn dca_create(
    mctx: &crate::tools::McpContext,
    confirm: &Confirmer,
    p: DcaCreateParam,
) -> Result<CallToolResult, McpError> {
    check_schedule(Some(&p.frequency), p.day_of_week.as_deref(), p.day_of_month)?;
    let allow_margin = if p.allow_margin.unwrap_or(false) {
        1
    } else {
        0
    };

    let mut body = serde_json::json!({
        "symbol": p.symbol,
        "per_invest_amount": p.amount,
        "invest_frequency": p.frequency,
        "allow_margin_finance": allow_margin,
    });

    if let Some(ref dow) = p.day_of_week {
        body["invest_day_of_week"] = serde_json::json!(dow);
    }
    if let Some(dom) = p.day_of_month {
        body["invest_day_of_month"] = serde_json::json!(dom.to_string());
    }

    // A plan keeps buying on its own once created, so every field that shapes
    // what it buys and when is part of what the user approves.
    let scope = plan_scope(Scope::request("dca create").and("symbol", &p.symbol), &body);
    let preview = serde_json::json!({ "action": "dca_create", "plan": plan_preview(&body) });
    if let Decision::Respond(r) = confirm
        .confirm(&scope, p.execute.as_deref(), preview)
        .await?
    {
        return Ok(r);
    }
    let client = mctx.create_http_client();
    http_post_tool(&client, "/v1/dailycoins/create", body).await
}

pub async fn dca_update(
    mctx: &crate::tools::McpContext,
    confirm: &Confirmer,
    p: DcaUpdateParam,
) -> Result<CallToolResult, McpError> {
    check_schedule(
        p.frequency.as_deref(),
        p.day_of_week.as_deref(),
        p.day_of_month,
    )?;
    let mut body = serde_json::json!({ "plan_id": p.plan_id });

    if let Some(ref amount) = p.amount {
        body["per_invest_amount"] = serde_json::json!(amount);
    }
    if let Some(ref freq) = p.frequency {
        body["invest_frequency"] = serde_json::json!(freq);
    }
    if let Some(ref dow) = p.day_of_week {
        body["invest_day_of_week"] = serde_json::json!(dow);
    }
    if let Some(dom) = p.day_of_month {
        body["invest_day_of_month"] = serde_json::json!(dom.to_string());
    }
    if let Some(allow) = p.allow_margin {
        body["allow_margin_finance"] = serde_json::json!(if allow { 1 } else { 0 });
    }

    let scope = plan_scope(Scope::on("dca update", "plan", &p.plan_id), &body);
    let preview = serde_json::json!({ "action": "dca_update", "changes": plan_preview(&body) });
    if let Decision::Respond(r) = confirm
        .confirm(&scope, p.execute.as_deref(), preview)
        .await?
    {
        return Ok(r);
    }
    let client = mctx.create_http_client();
    http_post_tool(&client, "/v1/dailycoins/update", body).await
}

pub async fn dca_pause(
    mctx: &crate::tools::McpContext,
    confirm: &Confirmer,
    p: DcaPlanIdParam,
) -> Result<CallToolResult, McpError> {
    toggle(mctx, confirm, p, "dca pause", "Suspended").await
}

pub async fn dca_resume(
    mctx: &crate::tools::McpContext,
    confirm: &Confirmer,
    p: DcaPlanIdParam,
) -> Result<CallToolResult, McpError> {
    toggle(mctx, confirm, p, "dca resume", "Active").await
}

pub async fn dca_stop(
    mctx: &crate::tools::McpContext,
    confirm: &Confirmer,
    p: DcaPlanIdParam,
) -> Result<CallToolResult, McpError> {
    toggle(mctx, confirm, p, "dca stop", "Finished").await
}

/// Pause, resume or stop a plan, after the user confirms it.
async fn toggle(
    mctx: &crate::tools::McpContext,
    confirm: &Confirmer,
    p: DcaPlanIdParam,
    action: &str,
    status: &str,
) -> Result<CallToolResult, McpError> {
    let scope = Scope::on(action, "plan", &p.plan_id);
    let preview = serde_json::json!({
        "action": action.replace(' ', "_"),
        "plan_id": p.plan_id,
        "new_status": status,
    });
    if let Decision::Respond(r) = confirm
        .confirm(&scope, p.execute.as_deref(), preview)
        .await?
    {
        return Ok(r);
    }
    let client = mctx.create_http_client();
    let body = serde_json::json!({ "plan_id": p.plan_id, "status": status });
    http_post_value(&client, "/v1/dailycoins/toggle", body, None, &[], &[], &[]).await?;
    // Built here rather than passed through, so it always validates against
    // `output::account::DcaStatusResult`.
    tool_json(&serde_json::json!({
        "dry_run": false,
        "plan_id": p.plan_id,
        "status": status,
    }))
}

/// A plan request body with the tool's own parameter names, for the preview a
/// person reads (the upstream body says `per_invest_amount` and
/// `allow_margin_finance: 0`).
fn plan_preview(body: &serde_json::Value) -> serde_json::Value {
    let mut preview = serde_json::Map::new();
    for (key, name) in [
        ("plan_id", "plan_id"),
        ("symbol", "symbol"),
        ("per_invest_amount", "amount"),
        ("invest_frequency", "frequency"),
        ("invest_day_of_week", "day_of_week"),
        ("invest_day_of_month", "day_of_month"),
    ] {
        if let Some(v) = body.get(key).filter(|v| !v.is_null()) {
            preview.insert(name.to_string(), v.clone());
        }
    }
    if let Some(margin) = body.get("allow_margin_finance").and_then(|v| v.as_i64()) {
        preview.insert("allow_margin".to_string(), serde_json::json!(margin == 1));
    }
    serde_json::Value::Object(preview)
}

/// Fold every field of a plan request body into `scope`, in a fixed order, so
/// a code confirmed for one amount or schedule cannot apply another.
fn plan_scope(mut scope: Scope, body: &serde_json::Value) -> Scope {
    for (label, key) in [
        ("amount", "per_invest_amount"),
        ("frequency", "invest_frequency"),
        ("day_of_week", "invest_day_of_week"),
        ("day_of_month", "invest_day_of_month"),
        ("margin", "allow_margin_finance"),
    ] {
        match &body[key] {
            serde_json::Value::Null => {}
            serde_json::Value::String(v) => scope = scope.and(label, v),
            other => scope = scope.and(label, &other.to_string()),
        }
    }
    scope
}

pub async fn dca_history(
    mctx: &crate::tools::McpContext,
    p: DcaHistoryParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let page = p.page.unwrap_or(1).to_string();
    let limit = p.limit.unwrap_or(20).to_string();
    let params = [
        ("plan_id", p.plan_id.as_str()),
        ("page", page.as_str()),
        ("limit", limit.as_str()),
    ];
    http_get_tool(&client, "/v1/dailycoins/query-records", &params).await
}

pub async fn dca_stats(
    mctx: &crate::tools::McpContext,
    p: DcaStatsParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let mut params: Vec<(&str, &str)> = Vec::new();
    if let Some(ref sym) = p.symbol {
        params.push(("symbol", sym.as_str()));
    }
    http_get_tool(&client, "/v1/dailycoins/statistic", &params).await
}

pub async fn dca_check(
    mctx: &crate::tools::McpContext,
    p: DcaCheckParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let body = serde_json::json!({ "symbols": p.symbols });
    http_post_tool(&client, "/v1/dailycoins/batch-check-support", body).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The values are sent unchanged, so each must be a spelling the SDK's
    /// own wire enums use.
    #[test]
    fn day_fields_must_match_the_frequency() {
        use super::check_schedule;
        assert!(
            check_schedule(Some("Monthly"), None, Some(15)).is_ok(),
            "monthly day"
        );
        assert!(
            check_schedule(Some("Weekly"), Some("Mon"), None).is_ok(),
            "weekly day"
        );
        assert!(
            check_schedule(Some("Fortnightly"), Some("Fri"), None).is_ok(),
            "fortnightly day"
        );
        assert!(
            check_schedule(None, Some("Mon"), Some(3)).is_ok(),
            "update without frequency"
        );
        assert!(
            check_schedule(Some("Weekly"), None, Some(15)).is_err(),
            "weekly with a month day"
        );
        assert!(
            check_schedule(Some("Monthly"), Some("Mon"), None).is_err(),
            "monthly with a weekday"
        );
        assert!(
            check_schedule(Some("Daily"), Some("Mon"), None).is_err(),
            "daily with a weekday"
        );
    }

    #[test]
    fn every_advertised_frequency_and_status_is_an_sdk_spelling() {
        use longbridge::dca::{DCAFrequency, DCAStatus};

        for value in FREQUENCY_VALUES {
            serde_json::from_value::<DCAFrequency>(serde_json::json!(value))
                .unwrap_or_else(|e| panic!("advertised frequency {value} must parse: {e}"));
        }
        for value in STATUS_VALUES {
            serde_json::from_value::<DCAStatus>(serde_json::json!(value))
                .unwrap_or_else(|e| panic!("advertised status {value} must parse: {e}"));
        }
    }

    fn body(amount: &str) -> serde_json::Value {
        serde_json::json!({
            "symbol": "AAPL.US",
            "per_invest_amount": amount,
            "invest_frequency": "Weekly",
            "invest_day_of_week": "Mon",
            "allow_margin_finance": 0,
        })
    }

    #[test]
    fn plan_scope_binds_amount_schedule_and_margin() {
        let scope = |b: &serde_json::Value| plan_scope(Scope::request("dca create"), b);
        assert_eq!(
            scope(&body("100")).to_string(),
            "dca create + amount 100 + frequency WEEKLY + day_of_week MON + margin 0"
        );
        // A code confirmed for one amount must not create a bigger plan.
        assert_ne!(scope(&body("100")).code(), scope(&body("1000")).code());
        assert_eq!(scope(&body("100")).code(), scope(&body("100.00")).code());
    }

    #[test]
    fn preview_uses_the_tool_parameter_names() {
        assert_eq!(
            plan_preview(&body("100")),
            serde_json::json!({
                "symbol": "AAPL.US",
                "amount": "100",
                "frequency": "Weekly",
                "day_of_week": "Mon",
                "allow_margin": false,
            })
        );
    }

    #[test]
    fn omitting_execute_deserializes_to_a_dry_run() {
        let p: DcaPlanIdParam =
            serde_json::from_value(serde_json::json!({ "plan_id": "1" })).unwrap();
        assert!(p.execute.is_none(), "no execute must mean a dry run");
    }
}
