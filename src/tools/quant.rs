use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use rmcp::schemars::JsonSchema;
use rmcp::serde::Deserialize;
use time::Time;

use crate::tools::support::http_client::http_post_tool;
use crate::tools::support::parse;

/// Parameters for running an indicator script against historical K-line data:
/// target symbol, date range, K-line period, the script source itself, and
/// optional script inputs.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunScriptParam {
    /// Symbol in <CODE>.<MARKET> format, e.g. TSLA.US, 700.HK
    pub symbol: String,
    /// K-line period. `60m` is one hour.
    #[serde(default = "default_period")]
    #[schemars(extend("enum" = PERIOD_VALUES, "default" = "day"))]
    pub period: String,
    /// Start date (YYYY-MM-DD) for the K-line range
    // Published as `start` before the parameter dictionary.
    #[serde(alias = "start")]
    pub start_date: String,
    /// End date (YYYY-MM-DD) for the K-line range
    // Published as `end` before the parameter dictionary.
    #[serde(alias = "end")]
    pub end_date: String,
    /// Indicator script source, in the language named by `language`. Navi
    /// example: `indicator("RSI"); let length = input.int(14, "Length",
    /// minval: 1); plot(ta.rsi(close, length), "RSI");` (statements end with
    /// `;`, variables use `let`, named arguments use `name: value`).
    pub script: Option<String>,
    /// Script input values as a JSON array, e.g. "[14,2.0]". Must match the order of input.*() calls in the script.
    pub input: Option<String>,
    /// Script language: `navi` (Longbridge's indicator language, see
    /// navi-lang.org) or `pine` for TradingView PineScript.
    #[serde(default = "default_language")]
    #[schemars(extend("enum" = LANGUAGE_VALUES, "default" = "navi"))]
    pub language: String,
}

/// The `language` values `run_script` accepts.
pub const LANGUAGE_VALUES: &[&str] = &["navi", "pine"];

fn default_language() -> String {
    "navi".to_string()
}

/// The upstream `language` code of a script language. Unknown is rejected so a
/// PineScript sent as Navi does not come back as a bare syntax error.
fn language_code(language: &str) -> Result<i32, McpError> {
    match language.trim().to_ascii_lowercase().as_str() {
        "navi" => Ok(0),
        "pine" | "pinescript" => Ok(1),
        _ => Err(McpError::invalid_params(
            format!(
                "invalid language: {language:?}, expected one of: {}",
                LANGUAGE_VALUES.join(", ")
            ),
            None,
        )),
    }
}

fn default_period() -> String {
    "day".to_string()
}

/// The canonical `period` values [`period_to_line_type`] accepts, most used
/// first. Aliases such as `1h` or `1d` are still accepted but not advertised.
pub const PERIOD_VALUES: &[&str] = &[
    "day", "week", "month", "1m", "5m", "15m", "30m", "60m", "year",
];

/// Map CLI period string to the numeric `line_type` expected by the API.
fn period_to_line_type(period: &str) -> Result<i32, McpError> {
    match period {
        "1m" | "minute" => Ok(1),
        "5m" => Ok(5),
        "15m" => Ok(15),
        "30m" => Ok(30),
        "1h" | "60m" | "hour" => Ok(60),
        "day" | "d" | "1d" => Ok(1000),
        "week" | "w" => Ok(2000),
        "month" | "m" | "1mo" => Ok(3000),
        "year" | "y" => Ok(4000),
        _ => Err(McpError::invalid_params(
            format!("Unknown period '{period}'. Use: 1m 5m 15m 30m 60m day week month year"),
            None,
        )),
    }
}

/// Run a quant indicator script against historical K-line data on the server.
pub async fn run_script(
    mctx: &crate::tools::McpContext,
    p: RunScriptParam,
) -> Result<CallToolResult, McpError> {
    let line_type = period_to_line_type(&p.period)?;
    let language = language_code(&p.language)?;

    let start_dt = parse::parse_date(&p.start_date)?
        .with_time(Time::MIDNIGHT)
        .assume_utc();
    let end_time_of_day = Time::from_hms(23, 59, 59).expect("23:59:59 is a valid time-of-day");
    let end_dt = parse::parse_date(&p.end_date)?
        .with_time(end_time_of_day)
        .assume_utc();
    let start_time = start_dt.unix_timestamp();
    let end_time = end_dt.unix_timestamp();

    let script = p.script.unwrap_or_default();
    if script.trim().is_empty() {
        return Err(McpError::invalid_params(
            "script is required and must be non-empty",
            None,
        ));
    }

    // Validate and normalise input_json: default to empty array.
    let input_json = match p.input {
        Some(s) => {
            let v: serde_json::Value = serde_json::from_str(&s).map_err(|e| {
                McpError::invalid_params(format!("input must be a valid JSON array: {e}"), None)
            })?;
            if !v.is_array() {
                return Err(McpError::invalid_params(
                    "input must be a JSON array, e.g. \"[14,2.0]\"",
                    None,
                ));
            }
            s
        }
        None => "[]".to_string(),
    };

    let body = serde_json::json!({
        "symbol": p.symbol,
        "start_time": start_time,
        "end_time": end_time,
        "script": script,
        "inputs_json": input_json,
        "line_type": line_type,
        "language": language,
    });

    let client = mctx.create_http_client();
    http_post_tool(&client, "/v2/quant/run_script", body).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_script_accepts_start_and_end_for_the_date_range() {
        let p: RunScriptParam = serde_json::from_value(serde_json::json!({
            "symbol": "700.HK",
            "start": "2026-01-01",
            "end": "2026-02-01",
        }))
        .expect("start/end must still deserialize");
        assert_eq!(p.start_date, "2026-01-01", "start fills start_date");
        assert_eq!(p.end_date, "2026-02-01", "end fills end_date");
    }

    #[test]
    fn every_advertised_quant_period_maps_to_a_line_type() {
        for value in PERIOD_VALUES {
            assert!(
                period_to_line_type(value).is_ok(),
                "advertised period {value} must map to a line type"
            );
        }
        assert_eq!(
            period_to_line_type("1h").ok(),
            period_to_line_type("60m").ok(),
            "1h is still accepted as 60m"
        );
        assert!(
            period_to_line_type("1M").is_err(),
            "1M is refused rather than read as a minute"
        );
    }

    #[test]
    fn every_advertised_language_maps_to_its_code() {
        let codes: Vec<i32> = LANGUAGE_VALUES
            .iter()
            .map(|language| language_code(language).expect("advertised language maps"))
            .collect();
        assert_eq!(codes, [0, 1], "navi is 0 and pine is 1 upstream");
        assert!(
            language_code("python").is_err(),
            "an unknown language is rejected"
        );
    }
}
