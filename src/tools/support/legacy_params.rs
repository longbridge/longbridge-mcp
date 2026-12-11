//! Rewrites an argument passed under an older parameter name to the current
//! name, before enum normalization and bounds checking.
//!
//! The tool structs keep serde aliases for the older names, so such a call
//! deserializes either way; but the argument checks look keys up in the
//! published schema, which lists only the current names. Renaming first
//! makes an older name go through the same checks as the current one. When
//! both are given, the current name wins and the older one is dropped (serde
//! would otherwise fail on a duplicate field).

use serde_json::{Map, Value};

/// Older parameter names, each with the current names it may stand for, in
/// order of preference: the first one the tool's schema lists is used.
const RENAMES: &[(&str, &[&str])] = &[
    ("size", &["page_size", "limit"]),
    ("start", &["start_date", "start_time"]),
    ("start_at", &["start_date", "start_time"]),
    ("end", &["end_date", "end_time"]),
    ("end_at", &["end_date", "end_time"]),
    ("begin_time", &["start_time"]),
    ("report", &["report_period"]),
    ("report_type", &["report_period"]),
];

/// One older parameter name found in a call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Renamed {
    /// The older name the caller used.
    pub old: &'static str,
    /// The current name it was rewritten to.
    pub new: &'static str,
    /// Whether the call runs with the older name's value: `false` when the
    /// current name was given too and won.
    pub used: bool,
}

/// Renames every older parameter name in `arguments` that the tool's schema
/// no longer lists but whose current name it does. Returns each older name
/// found, with the name it became.
pub fn rewrite(
    input_schema: &Map<String, Value>,
    arguments: &mut Map<String, Value>,
) -> Vec<Renamed> {
    let Some(properties) = input_schema.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut rewritten = Vec::new();
    for (old, candidates) in RENAMES {
        if properties.contains_key(*old) || !arguments.contains_key(*old) {
            continue;
        }
        let Some(new) = candidates.iter().find(|new| properties.contains_key(**new)) else {
            continue;
        };
        let Some(value) = arguments.remove(*old) else {
            continue;
        };
        let used = !arguments.contains_key(*new);
        arguments.entry(new.to_string()).or_insert(value);
        rewritten.push(Renamed {
            old,
            new,
            used,
        });
    }
    rewritten
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn schema(params: &[&str]) -> Map<String, Value> {
        let properties: Map<String, Value> = params
            .iter()
            .map(|name| (name.to_string(), json!({"type": "string"})))
            .collect();
        json!({ "properties": properties })
            .as_object()
            .expect("schema is an object")
            .clone()
    }

    fn rewritten(params: &[&str], arguments: Value) -> (Value, Vec<&'static str>) {
        let mut arguments = arguments
            .as_object()
            .expect("arguments are an object")
            .clone();
        let names = rewrite(&schema(params), &mut arguments)
            .into_iter()
            .map(|renamed| renamed.old)
            .collect();
        (Value::Object(arguments), names)
    }

    #[test]
    fn older_names_become_the_name_the_schema_lists() {
        assert_eq!(
            rewritten(
                &["page_size", "start_date", "end_date", "report_period"],
                json!({"size": 5000, "start": "2026-01-01", "end_at": "2026-02-01", "report": "af"})
            ),
            (
                json!({"page_size": 5000, "start_date": "2026-01-01", "end_date": "2026-02-01", "report_period": "af"}),
                vec!["size", "start", "end_at", "report"]
            ),
            "each older name moves to its current name"
        );
        assert_eq!(
            rewritten(
                &["limit", "start_time"],
                json!({"size": 5, "begin_time": "2026-01-01T00:00:00Z"})
            ),
            (
                json!({"limit": 5, "start_time": "2026-01-01T00:00:00Z"}),
                vec!["size", "begin_time"]
            ),
            "size becomes limit on a tool without page_size"
        );
    }

    #[test]
    fn the_current_name_wins_when_both_are_given() {
        assert_eq!(
            rewritten(&["page_size"], json!({"size": 5000, "page_size": 20})),
            (json!({"page_size": 20}), vec!["size"]),
            "the older duplicate is dropped"
        );
    }

    #[test]
    fn a_rename_says_whether_its_value_was_used() {
        let mut arguments =
            json!({"size": 5000, "start": "2026-01-01", "start_date": "2026-02-01"})
                .as_object()
                .expect("arguments are an object")
                .clone();
        let renamed = rewrite(&schema(&["page_size", "start_date"]), &mut arguments);
        assert_eq!(
            renamed,
            vec![
                Renamed {
                    old: "size",
                    new: "page_size",
                    used: true
                },
                Renamed {
                    old: "start",
                    new: "start_date",
                    used: false
                },
            ],
            "start_date was given too, so the older start was dropped"
        );
    }

    #[test]
    fn a_name_the_schema_still_lists_is_left_alone() {
        let arguments = json!({"start": 1_700_000_000, "size": 3, "us_page": 2});
        assert_eq!(
            rewritten(&["start", "size", "start_date"], arguments.clone()),
            (arguments, vec![]),
            "a current parameter that shares an older name is not renamed"
        );
        let arguments = json!({"report": "af"});
        assert_eq!(
            rewritten(&["symbol"], arguments.clone()),
            (arguments, vec![]),
            "nothing to rename to: leave it for the tool"
        );
    }

    #[test]
    fn no_tool_lists_both_a_start_date_and_a_start_time() {
        for tool in crate::tools::all_tools_full_cached() {
            let schema = &tool.input_schema;
            let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
                continue;
            };
            let both_dates =
                properties.contains_key("start_date") && properties.contains_key("start_time");
            assert!(
                !both_dates,
                "{}: lists start_date and start_time, so an older `start` is ambiguous",
                tool.name
            );
        }
    }
}
