use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use rmcp::schemars::JsonSchema;
use rmcp::serde::Deserialize;

use crate::error::Error;
use crate::tools::support::confirm::{Confirmer, Decision};
use crate::tools::support::dry_run::Scope;
use crate::tools::support::http_client::{
    http_delete_value, http_get_tool, http_post_tool, http_post_value,
};
use crate::tools::tool_json;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AlertAddParam {
    /// Security symbol, e.g. "700.HK". Use the canonical form — a padded code like "00700.HK" returns an empty record, not an error.
    pub symbol: String,
    /// Alert condition: `price_*` compares the last price with `price`;
    /// `percent_*` compares the day's change (in %) with it.
    #[schemars(extend("enum" = CONDITION_VALUES))]
    pub condition: String,
    /// Threshold price or percentage value
    pub price: String,
    /// How often the alert fires: `once` fires once then disables the alert,
    /// `daily` at most once per day, `every` each time the condition is met.
    #[schemars(extend("enum" = FREQUENCY_VALUES, "default" = "once"))]
    pub frequency: Option<String>,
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
pub struct AlertIdParam {
    /// Alert indicator id
    pub alert_id: String,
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

/// The `condition` values `indicator_id` maps, most used first.
pub const CONDITION_VALUES: &[&str] = &["price_rise", "price_fall", "percent_rise", "percent_fall"];

/// The `frequency` values `frequency_code` maps.
pub const FREQUENCY_VALUES: &[&str] = &["once", "daily", "every"];

/// The upstream indicator id of an alert `condition`. An unknown condition is
/// rejected: guessing one would create an alert the user did not ask for.
fn indicator_id(condition: &str) -> Result<i32, McpError> {
    match condition.trim().to_ascii_lowercase().as_str() {
        "price_rise" => Ok(1),
        "price_fall" => Ok(2),
        "percent_rise" => Ok(3),
        "percent_fall" => Ok(4),
        _ => Err(McpError::invalid_params(
            format!(
                "invalid condition: {condition:?}, expected one of: {}",
                CONDITION_VALUES.join(", ")
            ),
            None,
        )),
    }
}

/// The upstream frequency code of an alert `frequency`. Omitted is `once`; an
/// unknown frequency is rejected.
fn frequency_code(frequency: Option<&str>) -> Result<i32, McpError> {
    let Some(frequency) = frequency else {
        return Ok(3);
    };
    match frequency.trim().to_ascii_lowercase().as_str() {
        "once" => Ok(3),
        "daily" => Ok(1),
        "every" => Ok(2),
        _ => Err(McpError::invalid_params(
            format!(
                "invalid frequency: {frequency:?}, expected one of: {}",
                FREQUENCY_VALUES.join(", ")
            ),
            None,
        )),
    }
}

pub async fn alert_list(mctx: &crate::tools::McpContext) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    http_get_tool(&client, "/v1/notify/reminders", &[]).await
}

pub async fn alert_add(
    mctx: &crate::tools::McpContext,
    confirm: &Confirmer,
    p: AlertAddParam,
) -> Result<CallToolResult, McpError> {
    let indicator_id = indicator_id(&p.condition)?;
    let freq = frequency_code(p.frequency.as_deref())?;
    let setting_key = if indicator_id == 3 || indicator_id == 4 {
        "chg"
    } else {
        "price"
    };
    let body = serde_json::json!({
        "symbol": p.symbol,
        "indicator_id": indicator_id.to_string(),
        "value_map": { setting_key: p.price },
        "frequency": freq,
        "enabled": true,
        "scope": 0,
        "state": [1],
    });
    let scope = Scope::request("alert add")
        .and("symbol", &p.symbol)
        .and("condition", &p.condition)
        .and("value", &p.price)
        .and("frequency", p.frequency.as_deref().unwrap_or("once"));
    let preview = serde_json::json!({
        "action": "alert_add",
        "symbol": p.symbol,
        "condition": p.condition,
        "value": p.price,
        "frequency": p.frequency.as_deref().unwrap_or("once"),
    });
    if let Decision::Respond(r) = confirm
        .confirm(&scope, p.execute.as_deref(), preview)
        .await?
    {
        return Ok(r);
    }
    let client = mctx.create_http_client();
    let resp = http_post_value(&client, "/v1/notify/reminders", body, None, &[], &[], &[]).await?;
    // Built here rather than passed through, so it always validates against
    // `output::social::AlertAddResult`; only the new id is taken from the
    // response, when it carries one.
    let mut result = serde_json::json!({
        "dry_run": false,
        "symbol": p.symbol,
        "condition": p.condition,
        "price": p.price,
        "frequency": p.frequency.as_deref().unwrap_or("once"),
        "status": "added",
    });
    match created_id(&resp) {
        Some(id) => result["alert_id"] = id.into(),
        // The alert was created; only its id is missing from the answer.
        // Say so in the logs, so a changed response shape gets noticed.
        None => tracing::warn!(
            response_keys = ?resp.as_object().map(|o| o.keys().collect::<Vec<_>>()),
            "alert_add response names no alert id"
        ),
    }
    tool_json(&result)
}

/// Where the add response may put the new alert: the response itself, or an
/// object it wraps (a one-item array counts as its item).
const CREATED_ALERT_PATHS: &[&[&str]] = &[
    &[],
    &["data"],
    &["data", "indicator"],
    &["data", "indicators"],
    &["data", "reminder"],
    &["indicator"],
    &["indicators"],
    &["reminder"],
];

/// Keys that name the alert's own id. Not `indicator_id`: that is the
/// condition code (1–4), not the alert.
const CREATED_ALERT_ID_KEYS: &[&str] = &["id", "alert_id", "reminder_id"];

/// The id of a created alert in the add response, if it names one, at the
/// top level or nested under one of [`CREATED_ALERT_PATHS`].
fn created_id(resp: &serde_json::Value) -> Option<String> {
    fn single(value: &serde_json::Value) -> &serde_json::Value {
        match value.as_array().map(Vec::as_slice) {
            Some([only]) => only,
            _ => value,
        }
    }
    CREATED_ALERT_PATHS.iter().find_map(|path| {
        let node = path
            .iter()
            .try_fold(single(resp), |node, key| node.get(*key).map(single))?;
        CREATED_ALERT_ID_KEYS
            .iter()
            .find_map(|key| match node.get(*key)? {
                serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
                serde_json::Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
    })
}

pub async fn alert_delete(
    mctx: &crate::tools::McpContext,
    confirm: &Confirmer,
    p: AlertIdParam,
) -> Result<CallToolResult, McpError> {
    let id_num: i64 = p
        .alert_id
        .parse()
        .map_err(|_| McpError::invalid_params("invalid alert_id", None))?;
    let scope = Scope::on("alert delete", "alert", &p.alert_id);
    let preview = serde_json::json!({ "action": "alert_delete", "alert_id": p.alert_id });
    if let Decision::Respond(r) = confirm
        .confirm(&scope, p.execute.as_deref(), preview)
        .await?
    {
        return Ok(r);
    }
    let client = mctx.create_http_client();
    let body = serde_json::json!({ "ids": [id_num] });
    http_delete_value(&client, "/v1/notify/reminders", body).await?;
    // Validates against `output::social::AlertDeleteResult`.
    tool_json(&serde_json::json!({
        "dry_run": false,
        "alert_id": p.alert_id,
        "status": "deleted",
    }))
}

pub async fn alert_enable(
    mctx: &crate::tools::McpContext,
    confirm: &Confirmer,
    p: AlertIdParam,
) -> Result<CallToolResult, McpError> {
    let scope = Scope::on("alert enable", "alert", &p.alert_id);
    let preview = serde_json::json!({ "action": "alert_enable", "alert_id": p.alert_id });
    if let Decision::Respond(r) = confirm
        .confirm(&scope, p.execute.as_deref(), preview)
        .await?
    {
        return Ok(r);
    }
    alert_set_enabled(mctx, &p.alert_id, true).await
}

pub async fn alert_disable(
    mctx: &crate::tools::McpContext,
    confirm: &Confirmer,
    p: AlertIdParam,
) -> Result<CallToolResult, McpError> {
    let scope = Scope::on("alert disable", "alert", &p.alert_id);
    let preview = serde_json::json!({ "action": "alert_disable", "alert_id": p.alert_id });
    if let Decision::Respond(r) = confirm
        .confirm(&scope, p.execute.as_deref(), preview)
        .await?
    {
        return Ok(r);
    }
    alert_set_enabled(mctx, &p.alert_id, false).await
}

async fn alert_set_enabled(
    mctx: &crate::tools::McpContext,
    alert_id: &str,
    enabled: bool,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let id_num: i64 = alert_id
        .parse()
        .map_err(|_| McpError::invalid_params("invalid alert_id", None))?;

    let list_data = {
        use longbridge::httpclient::{Json, Method};
        let params: Vec<(&str, &str)> = vec![];
        let resp = client
            .request(Method::GET, "/v1/notify/reminders")
            .query_params(params)
            .response::<Json<serde_json::Value>>()
            .send()
            .await
            .map_err(|e| Error::longbridge(e.into()))?;
        resp.0
    };

    let stocks = list_data["lists"]
        .as_array()
        .or_else(|| list_data["list"].as_array())
        .cloned()
        .unwrap_or_default();

    for stock in &stocks {
        if let Some(indicators) = stock["indicators"].as_array() {
            for ind in indicators {
                let ind_id = ind["id"]
                    .as_str()
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(0);
                if ind_id == id_num {
                    let body = serde_json::json!({
                        "id": ind_id,
                        "indicator_id": ind["indicator_id"].as_str().unwrap_or("1"),
                        "value_map": ind["value_map"],
                        "frequency": ind["frequency"],
                        "enabled": enabled,
                        "scope": ind["scope"],
                        "state": ind["state"],
                    });
                    http_post_tool(&client, "/v1/notify/reminders", body).await?;
                    return tool_json(&serde_json::json!({
                        "dry_run": false,
                        "alert_id": alert_id,
                        "enabled": enabled,
                    }));
                }
            }
        }
    }

    Err(McpError::invalid_params(
        format!("alert id {alert_id} not found"),
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_advertised_condition_and_frequency_maps_to_its_own_code() {
        let ids: Vec<i32> = CONDITION_VALUES
            .iter()
            .map(|c| indicator_id(c).expect("advertised condition maps"))
            .collect();
        assert_eq!(ids, [1, 2, 3, 4], "each condition must map to its own id");
        let codes: Vec<i32> = FREQUENCY_VALUES
            .iter()
            .map(|f| frequency_code(Some(f)).expect("advertised frequency maps"))
            .collect();
        assert_eq!(codes, [3, 1, 2], "each frequency must map to its own code");
        assert_eq!(
            frequency_code(None).expect("omitted frequency maps"),
            3,
            "an omitted frequency must be `once`, the advertised default"
        );
    }

    #[test]
    fn created_alert_id_is_found_where_the_response_nests_it() {
        use serde_json::json;
        for (response, expected) in [
            (json!({"id": 42}), Some("42")),
            (json!({"id": "42"}), Some("42")),
            (json!({"data": {"id": 42}}), Some("42")),
            (
                json!({"data": {"indicator": {"id": "42", "indicator_id": 1}}}),
                Some("42"),
            ),
            (json!({"data": [{"id": 42}]}), Some("42")),
            (json!({"data": {"reminder_id": 42}}), Some("42")),
            (json!({"data": {"indicator_id": 1}}), None),
            (json!({"id": ""}), None),
            (json!({}), None),
        ] {
            assert_eq!(
                created_id(&response).as_deref(),
                expected,
                "alert id in {response}"
            );
        }
    }

    #[test]
    fn unknown_condition_or_frequency_is_rejected_not_guessed() {
        assert!(
            indicator_id("rsi_cross").is_err(),
            "an unknown condition must not become a price alert"
        );
        assert!(
            frequency_code(Some("hourly")).is_err(),
            "an unknown frequency must not become `once`"
        );
        assert_eq!(
            indicator_id(" Price_Fall ").expect("case and spaces are tolerated"),
            2,
            "condition matching stays lenient about case"
        );
    }
}
