//! Rewrites a near-miss spelling of an `enum` argument to its canonical value
//! before a tool call is deserialized.
//!
//! A model that writes `"hk"`, `"monthly"` or `"close-at-last"` where the
//! schema advertises `"HK"`, `"Monthly"` or `"close_at_last"` means the
//! advertised value; failing that call only makes it probe again. When a
//! string matches exactly one advertised value once surrounding spaces,
//! `_` / `-` / space separators and case are ignored, it is replaced by that
//! value. Case is kept only for a number followed by `m` or `M`, where it
//! carries meaning: `1M` (a month) must not become `1m` (a minute). Other
//! values with digits (`lt_3`, `1Y`, `RCT_5`) still fold case.
//! Anything else is left untouched for the tool's own parser, so aliases and
//! legacy codes that the enum does not list (`1h`, `"0"`) keep working.

use serde_json::{Map, Value};

/// Rewrites every string argument, or string item of an array argument, whose
/// property in `input_schema` declares an `enum` and which loosely matches
/// exactly one of its values.
pub fn normalize_arguments(input_schema: &Map<String, Value>, arguments: &mut Map<String, Value>) {
    let Some(properties) = input_schema.get("properties").and_then(Value::as_object) else {
        return;
    };
    for (key, value) in arguments.iter_mut() {
        let Some(property) = properties.get(key) else {
            continue;
        };
        match value {
            Value::String(_) => {
                if let Some(allowed) = enum_of(property, input_schema) {
                    canonicalize(value, allowed);
                }
            }
            Value::Array(items) => {
                let Some(allowed) = property
                    .get("items")
                    .and_then(|items| enum_of(items, input_schema))
                else {
                    continue;
                };
                for item in items {
                    canonicalize(item, allowed);
                }
            }
            _ => {}
        }
    }
}

/// The `enum` a property schema declares, directly, through a local `$ref`,
/// or on one member of an `anyOf` / `oneOf`.
fn enum_of<'a>(schema: &'a Value, root: &'a Map<String, Value>) -> Option<&'a Vec<Value>> {
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        return Some(values);
    }
    if let Some(target) = schema
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|reference| resolve_ref(reference, root))
    {
        return enum_of(target, root);
    }
    ["anyOf", "oneOf"]
        .iter()
        .filter_map(|key| schema.get(*key).and_then(Value::as_array))
        .flatten()
        .find_map(|member| enum_of(member, root))
}

/// The schema a local `#/$defs/<name>` or `#/definitions/<name>` reference
/// points at.
fn resolve_ref<'a>(reference: &str, root: &'a Map<String, Value>) -> Option<&'a Value> {
    let path = reference.strip_prefix("#/")?;
    let (section, name) = path.split_once('/')?;
    root.get(section)?.get(name)
}

/// Replaces `value` with the one advertised value it loosely matches. Leaves
/// it alone when it already matches exactly, matches none, or matches several.
fn canonicalize(value: &mut Value, allowed: &[Value]) {
    let Value::String(given) = value else {
        return;
    };
    if allowed
        .iter()
        .any(|candidate| candidate.as_str() == Some(given))
    {
        return;
    }
    let key = loose_key(given);
    if key.is_empty() {
        return;
    }
    let mut matches = allowed
        .iter()
        .filter_map(Value::as_str)
        .filter(|candidate| loose_key(candidate) == key);
    if let (Some(only), None) = (matches.next(), matches.next()) {
        *given = only.to_string();
    }
}

/// The key two spellings of one choice share: `s` with spaces, `_` and `-`
/// removed, and lowercased unless it is a number followed by `m` or `M`. In
/// `1m` / `1M` case is the difference between a minute and a month, so it
/// must match exactly; nowhere else does case change the meaning.
pub fn loose_key(s: &str) -> String {
    let kept: String = s
        .chars()
        .filter(|c| !matches!(c, ' ' | '_' | '-'))
        .collect();
    if is_minute_or_month(&kept) {
        kept
    } else {
        kept.to_lowercase()
    }
}

/// Whether `s` is digits followed by a single `m` or `M`, such as `5m`.
fn is_minute_or_month(s: &str) -> bool {
    s.strip_suffix(['m', 'M'])
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn schema() -> Map<String, Value> {
        json!({
            "properties": {
                "market": { "type": "string", "enum": ["US", "HK"] },
                "event": { "type": "string", "enum": ["ignore", "close_at_last"] },
                "kinds": { "type": "array", "items": { "type": "string", "enum": ["Call", "Put"] } },
                "side": { "$ref": "#/$defs/Side" },
                "mode": { "anyOf": [{ "type": "string", "enum": ["add", "remove"] }, { "type": "null" }] },
                "free": { "type": "string" }
            },
            "$defs": { "Side": { "type": "string", "enum": ["Buy", "Sell"] } }
        })
        .as_object()
        .expect("test schema is an object")
        .clone()
    }

    fn normalized(arguments: Value) -> Value {
        let mut arguments = arguments
            .as_object()
            .expect("test arguments are an object")
            .clone();
        normalize_arguments(&schema(), &mut arguments);
        Value::Object(arguments)
    }

    #[test]
    fn near_miss_spellings_become_the_advertised_value() {
        assert_eq!(
            normalized(json!({
                "market": " hk ",
                "event": "Close-At-Last",
                "kinds": ["call", "PUT"],
                "side": "sell",
                "mode": "ADD"
            })),
            json!({
                "market": "HK",
                "event": "close_at_last",
                "kinds": ["Call", "Put"],
                "side": "Sell",
                "mode": "add"
            }),
            "case, spaces and separators must not fail an enum argument"
        );
    }

    #[test]
    fn unknown_values_and_free_text_are_left_for_the_parser() {
        let arguments = json!({ "market": "1h", "free": "hk", "kinds": ["0"] });
        assert_eq!(
            normalized(arguments.clone()),
            arguments,
            "aliases, legacy codes and params without an enum must pass through unchanged"
        );
    }

    #[test]
    fn case_is_kept_for_values_with_a_digit() {
        let periods = [json!("1m"), json!("5m"), json!("day")];
        let mut month = json!("1M");
        canonicalize(&mut month, &periods);
        assert_eq!(
            month,
            json!("1M"),
            "1M (a month) must not become 1m (a minute)"
        );
        let mut minute = json!(" 1-m ");
        canonicalize(&mut minute, &periods);
        assert_eq!(minute, json!("1m"), "separators are still ignored");
        let mut day = json!("DAY");
        canonicalize(&mut day, &periods);
        assert_eq!(day, json!("day"), "letters-only values still fold case");
    }

    #[test]
    fn other_values_with_a_digit_still_fold_case() {
        let mut lower = json!("lt_3");
        canonicalize(&mut lower, &[json!("LT_3"), json!("Between_3_6")]);
        assert_eq!(lower, json!("LT_3"), "a warrant expiry range folds case");
        let mut year = json!("1Y");
        canonicalize(&mut year, &[json!("1y"), json!("3y")]);
        assert_eq!(year, json!("1y"), "a year has one meaning in either case");
        let mut recent = json!("RCT_5");
        canonicalize(&mut recent, &[json!("rct_1"), json!("rct_5")]);
        assert_eq!(recent, json!("rct_5"), "a broker-holding period folds case");
    }

    #[test]
    fn quant_run_and_ah_premium_keep_a_month_period_as_given() {
        for name in ["quant_run", "ah_premium"] {
            let tool = crate::tools::all_tools_full_cached()
                .iter()
                .find(|tool| tool.name == name)
                .expect("the tool is registered");
            let mut arguments = json!({"period": "1M"})
                .as_object()
                .expect("arguments are an object")
                .clone();
            normalize_arguments(&tool.input_schema, &mut arguments);
            assert_eq!(
                arguments["period"],
                json!("1M"),
                "{name}: 1M must reach the tool as given, not as 1m"
            );
        }
    }

    #[test]
    fn an_ambiguous_match_is_not_guessed() {
        let mut allowed = json!("in");
        canonicalize(&mut allowed, &[json!("IN"), json!("In")]);
        assert_eq!(
            allowed,
            json!("in"),
            "a value matching two advertised values must stay as given"
        );
    }

    #[test]
    fn no_published_enum_has_two_values_that_differ_only_in_spelling() {
        for tool in crate::tools::all_tools_full_cached() {
            let schema = &tool.input_schema;
            let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
                continue;
            };
            for (name, property) in properties {
                let allowed = enum_of(property, schema).or_else(|| {
                    property
                        .get("items")
                        .and_then(|items| enum_of(items, schema))
                });
                let Some(allowed) = allowed else {
                    continue;
                };
                let mut keys: Vec<String> = allowed
                    .iter()
                    .filter_map(Value::as_str)
                    .map(loose_key)
                    .collect();
                let total = keys.len();
                keys.sort();
                keys.dedup();
                assert_eq!(
                    keys.len(),
                    total,
                    "{}.{name}: two enum values differ only in case or separators, so a near miss cannot be normalized",
                    tool.name
                );
            }
        }
    }
}
