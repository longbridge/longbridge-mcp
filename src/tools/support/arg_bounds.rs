//! Applies the bounds a tool publishes (`minimum`, `maximum`, `maxItems`,
//! `minItems`) to its arguments before the call runs.
//!
//! A size parameter (`limit`, `count`, `page_size`, `size`) outside its range
//! is clamped into it and the clamp is reported, so the call still succeeds
//! and the caller can see it got fewer (or more) rows than it asked for.
//! Refusing it would only cost a retry. Every other bound (list lengths,
//! ranges such as a day of the month) is refused with the bound named, so the
//! next call is right.

use rmcp::ErrorData as McpError;
use serde_json::{Map, Number, Value, json};

/// Integer parameters that only bound how many rows come back, and so are
/// clamped into range rather than refused.
pub const SIZE_PARAMS: &[&str] = &["limit", "page_size", "count", "size"];

/// One size argument moved into its published range.
#[derive(Debug, Clone, PartialEq)]
pub struct Clamp {
    /// The parameter name.
    pub param: String,
    /// The value the caller passed.
    pub requested: Value,
    /// The value the call ran with.
    pub used: Value,
    /// The older parameter name the caller passed the value under, when it
    /// was rewritten to `param` (see `support::legacy_params`).
    pub passed_as: Option<String>,
}

impl Clamp {
    /// The clamp as reported in a result's `_meta.clamped`.
    pub fn to_json(&self) -> Value {
        let mut out =
            json!({ "param": self.param, "requested": self.requested, "used": self.used });
        if let Some(old) = &self.passed_as {
            out["passed_as"] = json!(old);
        }
        out
    }
}

/// Checks every top-level argument against its property schema in
/// `input_schema`. Size parameters out of range are clamped in `arguments`
/// and returned; any other value out of bounds is refused. Strings holding
/// numbers are treated as numbers, since the tolerant parameter parsers
/// accept them.
pub fn check(
    input_schema: &Map<String, Value>,
    arguments: &mut Map<String, Value>,
) -> Result<Vec<Clamp>, McpError> {
    let Some(properties) = input_schema.get("properties").and_then(Value::as_object) else {
        return Ok(Vec::new());
    };
    let mut clamps = Vec::new();
    for (name, value) in arguments.iter_mut() {
        let Some(schema) = properties.get(name) else {
            continue;
        };
        if SIZE_PARAMS.contains(&name.as_str())
            && is_integer(schema)
            && let Some(clamp) = clamp_size(name, schema, value)
        {
            clamps.push(clamp);
            continue;
        }
        if let Some(problem) = out_of_bounds(schema, value) {
            return Err(McpError::invalid_params(format!("{name} {problem}"), None));
        }
    }
    Ok(clamps)
}

/// Whether a property schema's `type` is, or includes, `integer`.
fn is_integer(schema: &Value) -> bool {
    match schema.get("type") {
        Some(Value::String(kind)) => kind == "integer",
        Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind == "integer"),
        _ => false,
    }
}

/// The value as a number: a JSON number, or a string that parses as one.
fn as_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// Moves an integer size `value` into `[minimum, maximum]`, keeping its JSON
/// kind (a numeric string stays a string). `None` when it is already in
/// range or is not a whole number.
fn clamp_size(name: &str, schema: &Value, value: &mut Value) -> Option<Clamp> {
    let number = as_number(value)?;
    if number.fract() != 0.0 {
        return None;
    }
    let bound = |key: &str| schema.get(key).and_then(Value::as_f64);
    let mut used = number;
    if let Some(max) = bound("maximum") {
        used = used.min(max);
    }
    if let Some(min) = bound("minimum") {
        used = used.max(min);
    }
    if used == number {
        return None;
    }
    // Bounds are whole numbers far inside i64's range.
    #[allow(clippy::cast_possible_truncation)]
    let used = used as i64;
    let requested = value.clone();
    *value = match value {
        Value::String(_) => Value::String(used.to_string()),
        _ => Value::Number(Number::from(used)),
    };
    Some(Clamp {
        param: name.to_string(),
        requested,
        used: Value::Number(Number::from(used)),
        passed_as: None,
    })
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
    let number = as_number(value)?;
    if let Some(max) = bound("maximum")
        && number > max
    {
        return Some(format!("must be at most {max}, got {number}"));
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
            "page_size": {"type": ["integer", "null"], "minimum": 1, "maximum": 100},
            "day_of_month": {"type": "integer", "minimum": 1, "maximum": 28},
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
    fn values_within_bounds_pass_unchanged() {
        let mut arguments = args(json!({"count": 1000, "symbols": ["A", "B"], "name": "x"}));
        let before = arguments.clone();
        assert_eq!(
            check(&schema(), &mut arguments).expect("within bounds"),
            Vec::new(),
            "nothing is clamped at the bounds"
        );
        assert_eq!(arguments, before, "arguments within bounds are untouched");
        assert!(
            check(&schema(), &mut args(json!({"count": "20"}))).is_ok(),
            "a numeric string within bounds passes"
        );
    }

    #[test]
    fn size_params_out_of_range_are_clamped_and_reported() {
        let mut arguments = args(json!({"count": 5000, "page_size": "0"}));
        let mut clamps = check(&schema(), &mut arguments).expect("sizes are clamped");
        clamps.sort_by(|a, b| a.param.cmp(&b.param));
        assert_eq!(
            clamps,
            vec![
                Clamp {
                    param: "count".into(),
                    requested: json!(5000),
                    used: json!(1000),
                    passed_as: None
                },
                Clamp {
                    param: "page_size".into(),
                    requested: json!("0"),
                    used: json!(1),
                    passed_as: None
                },
            ],
            "each clamp names the requested and the used value"
        );
        assert_eq!(
            Value::Object(arguments),
            json!({"count": 1000, "page_size": "1"}),
            "the call runs with the clamped values, a string staying a string"
        );
    }

    #[test]
    fn other_bounds_are_refused_with_the_bound_named() {
        let error =
            check(&schema(), &mut args(json!({"day_of_month": 31}))).expect_err("over maximum");
        assert!(error.message.contains("at most 28"), "{}", error.message);
        let error =
            check(&schema(), &mut args(json!({"day_of_month": "0"}))).expect_err("under minimum");
        assert!(error.message.contains("at least 1"), "{}", error.message);
        let error =
            check(&schema(), &mut args(json!({"symbols": ["A", "B", "C"]}))).expect_err("too many");
        assert!(
            error.message.contains("at most 2 items"),
            "{}",
            error.message
        );
    }
}
