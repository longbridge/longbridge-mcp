use longbridge::AssetContext;
use longbridge::asset::{GetStatementListOptions, GetStatementOptions, StatementType};
use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use rmcp::schemars::JsonSchema;
use rmcp::serde::Deserialize;
use time::OffsetDateTime;

use crate::error::Error;
use crate::tools::support::tolerant::tolerant_option_i32;
use crate::tools::tool_json;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StatementListParam {
    /// Statement type.
    #[schemars(extend("enum" = STATEMENT_TYPE_VALUES, "default" = "daily"))]
    pub statement_type: Option<String>,
    /// Start date (yyyy-mm-dd). Defaults to 30 days ago for daily statements or 12 months ago for monthly ones.
    pub start_date: Option<String>,
    /// Number of records to return. Defaults to 30 for daily statements or 12 for monthly ones.
    ///
    /// The default depends on `statement_type`, so the schema declares none:
    /// `skip_serializing_if` is what stops schemars deriving `default: null`
    /// from `serde(default)`, which would contradict the integer type.
    #[serde(default, deserialize_with = "tolerant_option_i32")]
    #[schemars(skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 1000))]
    pub limit: Option<i32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StatementExportParam {
    /// File key from statement_list, e.g. "/statement_data/data/.../20975338.json"
    pub file_key: String,
}

/// The `statement_type` values; `m` is an accepted alias of `monthly`, and
/// any other value reads as `daily`.
pub const STATEMENT_TYPE_VALUES: &[&str] = &["daily", "monthly"];

/// Whether `statement_type` asks for monthly statements.
fn is_monthly(statement_type: &str) -> bool {
    matches!(statement_type.to_lowercase().as_str(), "monthly" | "m")
}

pub async fn statement_list(
    mctx: &crate::tools::McpContext,
    p: StatementListParam,
) -> Result<CallToolResult, McpError> {
    let st = p.statement_type.as_deref().unwrap_or("daily");
    let is_monthly = is_monthly(st);
    let statement_type = if is_monthly {
        StatementType::Monthly
    } else {
        StatementType::Daily
    };

    let start_date: i32 = if let Some(ref s) = p.start_date {
        let parts: Vec<&str> = s.split('-').collect();
        if parts.len() == 3 {
            let y: i32 = parts[0].parse().unwrap_or(2024);
            let m: i32 = parts[1].parse().unwrap_or(1);
            let d: i32 = parts[2].parse().unwrap_or(1);
            y * 10000 + m * 100 + d
        } else {
            1
        }
    } else {
        let now = OffsetDateTime::now_utc();
        if is_monthly {
            let total_months = now.year() * 12 + now.month() as i32 - 1 - 12;
            let year = total_months / 12;
            let month = total_months % 12 + 1;
            year * 10000 + month * 100 + 1
        } else {
            let d = now - time::Duration::days(30);
            d.year() * 10000 + i32::from(d.month() as u8) * 100 + i32::from(d.day())
        }
    };

    let limit = p.limit.unwrap_or(if is_monthly { 12 } else { 30 });
    let options = GetStatementListOptions::new(statement_type)
        .page(start_date)
        .page_size(limit);

    let ctx = AssetContext::new(mctx.create_config());
    let result = ctx.statements(options).await.map_err(Error::longbridge)?;
    let mut value = serde_json::to_value(&result).map_err(Error::from)?;
    if let Some(list) = value
        .get_mut("list")
        .and_then(serde_json::Value::as_array_mut)
    {
        for item in list {
            if let Some(dt) = item.get("dt").and_then(serde_json::Value::as_i64) {
                item["dt"] = statement_dt(dt).into();
            }
        }
    }
    tool_json(&value)
}

/// A statement date as text: a daily statement's `yyyymmdd` as
/// `yyyy-mm-dd`, a monthly statement's `yyyymm` as `yyyy-mm`; anything else
/// as its digits.
fn statement_dt(dt: i64) -> String {
    let digits = dt.to_string();
    match digits.len() {
        8 => format!("{}-{}-{}", &digits[0..4], &digits[4..6], &digits[6..8]),
        6 => format!("{}-{}", &digits[0..4], &digits[4..6]),
        _ => digits,
    }
}

pub async fn statement_export(
    mctx: &crate::tools::McpContext,
    p: StatementExportParam,
) -> Result<CallToolResult, McpError> {
    let ctx = AssetContext::new(mctx.create_config());
    let options = GetStatementOptions::new(p.file_key);
    let resp = ctx
        .statement_download_url(options)
        .await
        .map_err(Error::longbridge)?;
    tool_json(&resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statement_dates_are_iso() {
        assert_eq!(statement_dt(20261020), "2026-10-20", "daily");
        assert_eq!(statement_dt(202512), "2025-12", "monthly");
        assert_eq!(statement_dt(0), "0");
    }

    #[test]
    fn every_advertised_statement_type_maps() {
        let monthly: Vec<bool> = STATEMENT_TYPE_VALUES
            .iter()
            .map(|t| is_monthly(t))
            .collect();
        assert_eq!(monthly, [false, true], "daily and monthly must map apart");
    }
}
