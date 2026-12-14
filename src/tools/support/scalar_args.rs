//! Turns a string argument into the number or boolean its parameter takes,
//! before a tool call is deserialized.
//!
//! Clients send a value under a name the schema no longer lists (an older
//! parameter name, see `support::legacy_params`) as a string: they cannot
//! know its type. Models also write `"20"` or `"true"` for typed parameters
//! now and then. Most parameter structs read such strings, but not all, and a
//! failed call only makes the model probe again: `deposits {"size": 5}` was
//! refused with `invalid type: string "5", expected u32` once `size` became
//! `page_size`. A parameter whose schema also allows a string is left alone.

use serde_json::{Map, Number, Value};

/// Rewrites every top-level string argument (or string item of an array
/// argument) whose property in `input_schema` takes an integer, a number or a
/// boolean, and whose text parses as one.
pub fn coerce(input_schema: &Map<String, Value>, arguments: &mut Map<String, Value>) {
    let Some(properties) = input_schema.get("properties").and_then(Value::as_object) else {
        return;
    };
    for (name, value) in arguments.iter_mut() {
        let Some(property) = properties.get(name) else {
            continue;
        };
        match value {
            Value::String(_) => coerce_value(&types_of(property), value),
            Value::Array(items) => {
                let Some(item_types) = property.get("items").map(types_of) else {
                    continue;
                };
                for item in items {
                    coerce_value(&item_types, item);
                }
            }
            _ => {}
        }
    }
}

/// The JSON types a property schema allows, from `type` and its `anyOf` /
/// `oneOf` members.
fn types_of(schema: &Value) -> Vec<String> {
    let mut types = Vec::new();
    match schema.get("type") {
        Some(Value::String(t)) => types.push(t.clone()),
        Some(Value::Array(ts)) => {
            types.extend(ts.iter().filter_map(Value::as_str).map(String::from))
        }
        _ => {}
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(members) = schema.get(key).and_then(Value::as_array) {
            types.extend(members.iter().flat_map(types_of));
        }
    }
    types
}

fn coerce_value(types: &[String], value: &mut Value) {
    let Value::String(text) = value else {
        return;
    };
    let allows = |t: &str| types.iter().any(|ty| ty == t);
    if allows("string") {
        return;
    }
    let text = text.trim();
    if allows("integer")
        && let Ok(n) = text.parse::<i64>()
    {
        *value = Value::Number(n.into());
    } else if allows("number")
        && let Some(n) = text.parse::<f64>().ok().and_then(Number::from_f64)
    {
        *value = Value::Number(n);
    } else if allows("boolean") {
        match text.to_ascii_lowercase().as_str() {
            "true" => *value = Value::Bool(true),
            "false" => *value = Value::Bool(false),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn schema() -> Map<String, Value> {
        json!({"properties": {
            "page_size": {"type": "integer", "maximum": 20},
            "ratio": {"type": ["number", "null"]},
            "flag": {"type": "boolean"},
            "ids": {"type": "array", "items": {"type": "integer"}},
            "symbol": {"type": "string"},
            "either": {"anyOf": [{"type": "integer"}, {"type": "string"}]}
        }})
        .as_object()
        .expect("schema is an object")
        .clone()
    }

    fn coerced(arguments: Value) -> Value {
        let mut arguments = arguments
            .as_object()
            .expect("arguments are an object")
            .clone();
        coerce(&schema(), &mut arguments);
        Value::Object(arguments)
    }

    #[test]
    fn strings_become_the_type_the_parameter_takes() {
        assert_eq!(
            coerced(json!({"page_size": " 5 ", "ratio": "0.5", "flag": "TRUE", "ids": ["1", 2]})),
            json!({"page_size": 5, "ratio": 0.5, "flag": true, "ids": [1, 2]})
        );
    }

    #[test]
    fn strings_a_parameter_accepts_or_that_do_not_parse_are_left_alone() {
        let arguments = json!({"symbol": "700", "either": "5", "page_size": "five", "flag": "yes"});
        assert_eq!(coerced(arguments.clone()), arguments);
    }
}
