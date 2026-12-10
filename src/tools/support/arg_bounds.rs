//! Refuses arguments outside the bounds a tool publishes (`minimum`,
//! `maximum`, `maxItems`, `minItems`) before the call runs.
//!
//! Without this, an out-of-range size was clamped somewhere along the way
//! (here or upstream) and the model got fewer rows than it asked for with no
//! sign of it, or a bare upstream error. An explicit error names the bound,
//! so the next call is right.

use rmcp::ErrorData as McpError;
use serde_json::{Map, Value};

/// Checks every top-level argument against its property schema in
/// `input_schema`. Strings holding numbers are checked as numbers, since the
/// tolerant parameter parsers accept them.
pub fn check(
    input_schema: &Map<String, Value>,
    arguments: &Map<String, Value>,
) -> Result<(), McpError> {
    let Some(properties) = input_schema.get("properties").and_then(Value::as_object) else {
        return Ok(());
    };
    for (name, value) in arguments {
        let Some(schema) = properties.get(name) else {
            continue;
        };
        if let Some(problem) = out_of_bounds(schema, value) {
            return Err(McpError::invalid_params(format!("{name} {problem}"), None));
        }
    }
    Ok(())
}

/// Why `value` breaks the bounds of `schema`, if it does.
fn out_of_bounds(schema: &Value, value: &Value) -> Option<String> {
    let bound = |key: &str| schema.get(key).and_then(Value::as_f64);
    if let Some(items) = value.as_array() {
        if let Some(max) = bound("maxItems")
            && items.len() as f64 > max
        {
            return Some(format!(
                "takes at most {max} items, got {}: split it across several calls",
                items.len()
            ));
        }
        if let Some(min) = bound("minItems")
            && (items.len() as f64) < min
        {
            return Some(format!("needs at least {min} items, got {}", items.len()));
        }
        return None;
    }
    let number = match value {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if let Some(max) = bound("maximum")
        && number > max
    {
        return Some(format!(
            "must be at most {max}, got {number}: ask for less, or page through the rest"
        ));
    }
    if let Some(min) = bound("minimum")
        && number < min
    {
        return Some(format!("must be at least {min}, got {number}"));
    }
    None
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn schema() -> Map<String, Value> {
        json!({"properties": {
            "count": {"type": "integer", "minimum": 1, "maximum": 1000},
            "symbols": {"type": "array", "maxItems": 2},
            "name": {"type": "string"}
        }})
        .as_object()
        .expect("schema is an object")
        .clone()
    }

    fn args(value: Value) -> Map<String, Value> {
        value.as_object().expect("arguments are an object").clone()
    }

    #[test]
    fn values_within_bounds_pass() {
        assert!(
            check(
                &schema(),
                &args(json!({"count": 1000, "symbols": ["A", "B"], "name": "x"}))
            )
            .is_ok(),
            "values at the bounds pass"
        );
        assert!(
            check(&schema(), &args(json!({"count": "20"}))).is_ok(),
            "a numeric string within bounds passes"
        );
    }

    #[test]
    fn values_out_of_bounds_name_the_bound() {
        let error = check(&schema(), &args(json!({"count": 5000}))).expect_err("over maximum");
        assert!(error.message.contains("at most 1000"), "{}", error.message);
        let error = check(&schema(), &args(json!({"count": "0"}))).expect_err("under minimum");
        assert!(error.message.contains("at least 1"), "{}", error.message);
        let error =
            check(&schema(), &args(json!({"symbols": ["A", "B", "C"]}))).expect_err("too many");
        assert!(
            error.message.contains("at most 2 items"),
            "{}",
            error.message
        );
    }
}
