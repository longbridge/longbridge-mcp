//! The output contract every tool publishes and keeps: an `outputSchema` in
//! `tools/list` and a `structuredContent` that conforms to it.
//!
//! Code-mode clients turn `outputSchema` into the return type of a tool's
//! function signature and read `structuredContent` instead of parsing text,
//! so the two must agree on every call. MCP requires the schema root to be an
//! object, while some tools return an array, a filtered `_jq` value, or an
//! error envelope. The published schema is therefore an object with one
//! branch per outcome:
//!
//! - the tool's data: its own object schema, or `{items: [...]}` for a tool
//!   whose response is an array;
//! - `{jq_result}`: the output of the caller's `_jq` filter, any JSON value;
//! - `{error_code, error_reason, message, recoverable, retryable, ...}`: an
//!   error returned with `isError: false` (with or without `_jq`, which never
//!   filters it);
//! - `{dry_run: true, ...}`: the preview of a write that needs confirmation
//!   (with or without `_jq`, which never filters it);
//! - `{unvalidated, schema_violation}`: a response that does not match the
//!   declared schema. The data is still delivered, and the mismatch is logged
//!   and counted so the schema gets fixed, rather than failing a client that
//!   validates `structuredContent`.
//!
//! Every branch requires `_outcome`, a constant naming it (`data`, `array`,
//! `jq`, `error`, `dry_run`, `unvalidated`). It is set in `structuredContent`
//! only, never in the text, and lets a client that generates types from the
//! schema tell the branches apart: most data branches have no required field
//! of their own and would otherwise match any object. `array` is a tool whose
//! response is an array, wrapped under `items`; it is kept apart from `data`
//! because some object responses have a single `items` field of their own
//! (`corp_action`, `forecast_eps`, `industry_rank`), so a client unwrapping
//! `{items}` by shape would turn those objects into arrays.
//!
//! A response trimmed to fit the client's size limit carries `_truncated`
//! (see `support::response_limit`) next to its data or `jq_result`, declared
//! once per tool under `$defs` and referenced from both branches.
//!
//! No branch closes itself with `additionalProperties: false`: `_outcome`
//! already keeps them apart, and a client validating against a cached schema
//! (Claude Code does, until it lists the tools again) would otherwise reject
//! every result once a release adds a field such as `_notes`.
//!
//! The parts every tool repeats carry no prose: the same schema is published
//! 200 times, and the tool's own field descriptions are what a client needs.
//!
//! The text content keeps the tool's response as it is, so clients that read
//! text (and `_jq` filters) see the same shape as before.

use serde_json::{Map, Value, json};

use crate::tools::support::response_limit::{TRUNCATED, marker_schema};

/// Every `error_reason` an error envelope can carry.
pub const ERROR_REASONS: &[&str] = &[
    "rate_limited",
    "auth_expired",
    "unauthorized",
    "scope_missing",
    "region_restricted",
    "account_restricted",
    "wrong_account_mode",
    "not_available",
    "no_quote_access",
    "no_quote_data",
    "no_history_access",
    "history_quota_exhausted",
    "index_unsupported",
    "no_data",
    "invalid_params",
    "invalid_request",
    "upstream_unavailable",
    "upstream_error",
    "internal_error",
];

/// Every `recoverable` action an error envelope can carry.
pub const RECOVERABLE_ACTIONS: &[&str] =
    &["backoff", "reauth", "unauthorized", "fix_params", "none"];

/// Key of the branch that carries a `_jq` filter's output.
pub const JQ_RESULT: &str = "jq_result";

/// Key of the branch that wraps an array response.
pub const ITEMS: &str = "items";

/// Key of the branch that carries a response not matching the schema.
pub const UNVALIDATED: &str = "unvalidated";

/// Key, set in every `structuredContent`, that names the branch it matches.
pub const OUTCOME: &str = "_outcome";

/// Name of the truncation marker's schema under each tool's `$defs`.
const TRUNCATION_DEF: &str = "TruncationMarker";

/// Key of the notes about rows left out of a result (a size clamped to its
/// maximum, an order list cut to a page), next to the data, `items` or
/// `jq_result`. The text content carries them too, but clients that hand the
/// model `structuredContent` (Claude Code does) never show it the text.
pub const NOTES: &str = "_notes";

/// Name of the notes' schema under each tool's `$defs`.
const NOTES_DEF: &str = "Notes";

/// `"_outcome": {"const": outcome}`, the discriminator property of a branch.
fn outcome_property(outcome: &str) -> Value {
    json!({ "const": outcome })
}

/// Adds the `_outcome` discriminator to a branch's properties and required.
fn discriminate(branch: &mut Value, outcome: &str) {
    if let Some(properties) = branch.get_mut("properties").and_then(Value::as_object_mut) {
        properties.insert(OUTCOME.into(), outcome_property(outcome));
    }
    let required = branch
        .as_object_mut()
        .expect("a branch is an object")
        .entry("required")
        .or_insert_with(|| json!([]));
    if let Some(required) = required.as_array_mut() {
        required.insert(0, json!(OUTCOME));
    }
}

/// The `outputSchema` to publish for a tool whose response matches `data`.
/// `writes` adds the dry-run branch of a confirmation-gated write.
pub fn advertised(data: &Map<String, Value>, writes: bool) -> Map<String, Value> {
    let mut data = data.clone();
    let mut defs = match data.remove("$defs") {
        Some(Value::Object(defs)) => defs,
        _ => Map::new(),
    };
    data.remove("$schema");
    defs.insert(TRUNCATION_DEF.into(), marker_schema());
    defs.insert(
        NOTES_DEF.into(),
        json!({
            "type": "array",
            "items": { "type": "string" },
            "description": "Only when rows were left out (a size clamped, a page cut): what and how to get the rest."
        }),
    );
    let marker = json!({ "$ref": format!("#/$defs/{TRUNCATION_DEF}") });
    let notes = json!({ "$ref": format!("#/$defs/{NOTES_DEF}") });
    let data_branch = if is_array_schema(&data) {
        let mut branch = json!({
            "type": "object",
            "properties": { ITEMS: Value::Object(data), TRUNCATED: marker.clone(), NOTES: notes.clone() },
            "required": [ITEMS]
        });
        discriminate(&mut branch, "array");
        branch
    } else {
        if let Some(Value::Object(properties)) = data.get_mut("properties") {
            properties.insert(TRUNCATED.into(), marker.clone());
            properties.insert(NOTES.into(), notes.clone());
        }
        let mut branch = Value::Object(data);
        discriminate(&mut branch, "data");
        branch
    };
    let mut jq_branch = json!({
        "type": "object",
        "properties": { JQ_RESULT: {}, TRUNCATED: marker, NOTES: notes.clone() },
        "required": [JQ_RESULT]
    });
    discriminate(&mut jq_branch, "jq");
    let mut error_branch = json!({
        "type": "object",
        "properties": {
            "error_code": { "type": ["integer", "string"] },
            "error_reason": { "type": "string", "enum": ERROR_REASONS },
            "message": { "type": "string" },
            "recoverable": { "type": "string", "enum": RECOVERABLE_ACTIONS },
            "retryable": { "type": "boolean" }
        },
        "required": ["error_code", "error_reason", "message", "recoverable", "retryable"]
    });
    discriminate(&mut error_branch, "error");
    let mut unvalidated_branch = json!({
        "type": "object",
        "properties": {
            UNVALIDATED: {},
            "schema_violation": { "type": "string" },
            NOTES: notes
        },
        "required": [UNVALIDATED, "schema_violation"]
    });
    discriminate(&mut unvalidated_branch, "unvalidated");
    let mut branches = vec![data_branch, jq_branch, error_branch, unvalidated_branch];
    if writes {
        let mut dry_run_branch = json!({
            "type": "object",
            "description": "Nothing was executed: show the preview, then call again with `execute` set to `confirmation_code` once the user confirms.",
            "properties": {
                "dry_run": { "const": true },
                "confirmation_code": { "type": "string" }
            },
            "required": ["dry_run"]
        });
        discriminate(&mut dry_run_branch, "dry_run");
        branches.push(dry_run_branch);
    }
    let mut root = Map::new();
    root.insert("type".into(), json!("object"));
    root.insert("anyOf".into(), Value::Array(branches));
    root.insert("$defs".into(), Value::Object(defs));
    root
}

/// The `structuredContent` for a successful result whose text holds `value`,
/// given the tool's own (unwrapped) schema `data`. `Err` carries the schema
/// mismatch when the value had to be passed through as unvalidated.
pub fn structured(
    data: &Map<String, Value>,
    value: Value,
    with_jq: bool,
) -> (Value, Option<String>) {
    // `_jq` never filters an error envelope or a dry run (see `jq::call`),
    // so they keep their own branches even when a filter was requested.
    if is_error_envelope(&value) {
        return (labelled(value, "error"), None);
    }
    if is_dry_run(&value) {
        return (labelled(value, "dry_run"), None);
    }
    if with_jq {
        return (labelled(single(JQ_RESULT, value), "jq"), None);
    }
    let root = Value::Object(data.clone());
    match validate(&value, &root, &root, "") {
        Ok(()) if value.is_array() => (labelled(single(ITEMS, value), "array"), None),
        Ok(()) if value.is_object() => (labelled(value, "data"), None),
        Ok(()) => (
            unvalidated(value, "the response is not a JSON object or array".into()),
            Some("non-object response".into()),
        ),
        Err(problem) => (unvalidated(value, problem.clone()), Some(problem)),
    }
}

/// The `structuredContent` for a response whose text is not JSON only
/// because the size limit cut it: delivered as unvalidated, and not a schema
/// violation (the tool's response itself was valid).
pub fn clipped_text(text: String) -> Value {
    unvalidated(
        Value::String(text),
        "the response was cut to fit the size limit and is no longer valid JSON".into(),
    )
}

/// `value` (an object) with `_outcome` set first, naming its branch.
fn labelled(value: Value, outcome: &str) -> Value {
    let Value::Object(fields) = value else {
        return value;
    };
    let mut out = Map::new();
    out.insert(OUTCOME.into(), json!(outcome));
    for (key, field) in fields {
        if key != OUTCOME {
            out.insert(key, field);
        }
    }
    Value::Object(out)
}

/// An error returned with `isError: false`.
pub fn is_error_envelope(value: &Value) -> bool {
    value.get("error_code").is_some() && value.get("recoverable").is_some()
}

fn is_dry_run(value: &Value) -> bool {
    value.get("dry_run") == Some(&Value::Bool(true))
}

fn single(key: &str, value: Value) -> Value {
    let mut map = Map::new();
    map.insert(key.into(), value);
    Value::Object(map)
}

fn unvalidated(value: Value, problem: String) -> Value {
    json!({ OUTCOME: "unvalidated", UNVALIDATED: value, "schema_violation": problem })
}

fn is_array_schema(schema: &Map<String, Value>) -> bool {
    match schema.get("type") {
        Some(Value::String(t)) => t == "array",
        Some(Value::Array(types)) => types.iter().any(|t| t == "array"),
        _ => false,
    }
}

/// Checks `value` against the subset of JSON Schema that schemars emits:
/// `type`, `properties`, `required`, `items`, `additionalProperties`,
/// `enum`, `const`, `anyOf` / `oneOf` / `allOf` and local `$ref`s. Formats
/// and numeric bounds are not checked. The error names the first mismatch.
pub fn validate(value: &Value, schema: &Value, root: &Value, path: &str) -> Result<(), String> {
    let Value::Object(schema) = schema else {
        // `true` / `{}`-like schemas accept anything; `false` accepts nothing.
        return if schema == &Value::Bool(false) {
            Err(format!("{}: no value is allowed", at(path)))
        } else {
            Ok(())
        };
    };
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        let target = resolve(reference, root)
            .ok_or_else(|| format!("{}: unresolvable $ref {reference}", at(path)))?;
        validate(value, target, root, path)?;
    }
    if let Some(types) = schema.get("type")
        && !type_matches(value, types)
    {
        return Err(format!(
            "{}: expected {}, got {}",
            at(path),
            types,
            type_name(value)
        ));
    }
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array)
        && !allowed.contains(value)
    {
        return Err(format!(
            "{}: {value} is not one of {}",
            at(path),
            Value::Array(allowed.clone())
        ));
    }
    if let Some(expected) = schema.get("const")
        && expected != value
    {
        return Err(format!("{}: expected {expected}", at(path)));
    }
    if let Some(all) = schema.get("allOf").and_then(Value::as_array) {
        for branch in all {
            validate(value, branch, root, path)?;
        }
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(branches) = schema.get(key).and_then(Value::as_array) {
            let mut first_error = None;
            let matched = branches
                .iter()
                .any(|branch| match validate(value, branch, root, path) {
                    Ok(()) => true,
                    Err(error) => {
                        first_error.get_or_insert(error);
                        false
                    }
                });
            if !matched {
                return Err(first_error.unwrap_or_else(|| format!("{}: no {key} branch", at(path))));
            }
        }
    }
    match value {
        Value::Object(object) => {
            if let Some(required) = schema.get("required").and_then(Value::as_array) {
                for key in required.iter().filter_map(Value::as_str) {
                    if !object.contains_key(key) {
                        return Err(format!("{}: missing required field `{key}`", at(path)));
                    }
                }
            }
            let properties = schema.get("properties").and_then(Value::as_object);
            for (key, item) in object {
                let child = format!("{path}.{key}");
                match properties.and_then(|p| p.get(key)) {
                    Some(property) => validate(item, property, root, &child)?,
                    None => {
                        if let Some(extra) = schema.get("additionalProperties") {
                            validate(item, extra, root, &child)?;
                        }
                    }
                }
            }
        }
        Value::Array(items) => {
            if let Some(item_schema) = schema.get("items") {
                for (index, item) in items.iter().enumerate() {
                    validate(item, item_schema, root, &format!("{path}[{index}]"))?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn at(path: &str) -> &str {
    if path.is_empty() { "(root)" } else { path }
}

fn resolve<'a>(reference: &str, root: &'a Value) -> Option<&'a Value> {
    let path = reference.strip_prefix("#/")?;
    path.split('/').try_fold(root, |node, part| node.get(part))
}

fn type_matches(value: &Value, types: &Value) -> bool {
    match types {
        Value::String(name) => is_type(value, name),
        Value::Array(names) => names
            .iter()
            .filter_map(Value::as_str)
            .any(|name| is_type(value, name)),
        _ => true,
    }
}

fn is_type(value: &Value, name: &str) -> bool {
    match name {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "number" => value.is_number(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        _ => true,
    }
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object_schema() -> Map<String, Value> {
        json!({
            "type": "object",
            "properties": {
                "list": { "type": "array", "items": { "$ref": "#/$defs/Row" } }
            },
            "required": ["list"],
            "$defs": {
                "Row": {
                    "type": "object",
                    "properties": { "symbol": { "type": "string" }, "pe": { "type": ["string", "null"] } },
                    "required": ["symbol"]
                }
            }
        })
        .as_object()
        .expect("schema is an object")
        .clone()
    }

    fn array_schema() -> Map<String, Value> {
        json!({ "type": "array", "items": { "type": "object", "properties": { "symbol": { "type": "string" } } } })
            .as_object()
            .expect("schema is an object")
            .clone()
    }

    #[test]
    fn a_conforming_object_is_returned_as_it_is() {
        let value = json!({ "list": [{ "symbol": "700.HK", "pe": null }] });
        assert_eq!(
            structured(&object_schema(), value, false),
            (
                json!({ "_outcome": "data", "list": [{ "symbol": "700.HK", "pe": null }] }),
                None
            ),
            "a valid object response is its own structured content, labelled"
        );
    }

    #[test]
    fn an_array_response_is_wrapped_in_items() {
        let value = json!([{ "symbol": "700.HK" }]);
        assert_eq!(
            structured(&array_schema(), value.clone(), false).0,
            json!({ "_outcome": "array", "items": value }),
            "an array response must be wrapped so structured content is an object"
        );
    }

    #[test]
    fn an_object_with_its_own_items_field_is_data_not_array() {
        // corp_action, forecast_eps and industry_rank answer `{items: [...]}`
        // themselves: a client must be able to tell that from a wrapped array.
        let own_items = json!({
            "type": "object",
            "properties": { "items": { "type": ["array", "null"] } }
        })
        .as_object()
        .expect("schema is an object")
        .clone();
        let (value, _) = structured(&own_items, json!({ "items": [1] }), false);
        assert_eq!(value, json!({ "_outcome": "data", "items": [1] }));
        let (value, _) = structured(&array_schema(), json!([{ "symbol": "A" }]), false);
        assert_eq!(value["_outcome"], "array", "{value}");
    }

    #[test]
    fn jq_output_is_wrapped_whatever_its_shape() {
        assert_eq!(
            structured(&object_schema(), json!(3), true).0,
            json!({ "_outcome": "jq", "jq_result": 3 }),
            "a filter's output goes under jq_result"
        );
    }

    #[test]
    fn a_mismatch_is_passed_through_and_named() {
        let (value, problem) =
            structured(&object_schema(), json!({ "list": [{ "pe": "12" }] }), false);
        assert_eq!(
            problem.as_deref(),
            Some(".list[0]: missing required field `symbol`"),
            "the first mismatch is reported with its path"
        );
        assert_eq!(
            value["unvalidated"]["list"][0]["pe"], "12",
            "the data is still delivered"
        );
    }

    #[test]
    fn error_envelopes_and_dry_runs_are_their_own_branches() {
        let envelope = json!({ "error_code": "no_quote_access", "recoverable": "none" });
        assert_eq!(
            structured(&object_schema(), envelope, false).0,
            json!({ "_outcome": "error", "error_code": "no_quote_access", "recoverable": "none" }),
            "an envelope is kept, labelled"
        );
        let preview = json!({ "dry_run": true, "confirmation_code": "123" });
        assert_eq!(
            structured(&object_schema(), preview, false).0,
            json!({ "_outcome": "dry_run", "dry_run": true, "confirmation_code": "123" }),
            "a dry run is kept, labelled"
        );
    }

    fn envelope() -> Value {
        json!({
            "error_code": 301604,
            "error_reason": "no_quote_access",
            "message": "no quote access",
            "recoverable": "none",
            "retryable": false,
            "hint": null,
            "note": "no access"
        })
    }

    #[test]
    fn jq_never_hides_an_error_envelope_or_a_dry_run() {
        // `jq::call` returns both unfiltered, so a `_jq` request must not
        // put them under `jq_result`, where no client would look for them.
        let (value, _) = structured(&array_schema(), envelope(), true);
        assert_eq!(
            value["_outcome"], "error",
            "an envelope returned to a `_jq` call keeps the error branch"
        );
        assert_eq!(value["error_reason"], "no_quote_access", "{value}");
        let preview = json!({ "dry_run": true, "confirmation_code": "123", "symbol": "700.HK" });
        let (value, _) = structured(&object_schema(), preview, true);
        assert_eq!(
            value["_outcome"], "dry_run",
            "a dry run returned to a `_jq` call keeps its branch"
        );
        assert_eq!(
            value["confirmation_code"], "123",
            "the code stays reachable"
        );
    }

    #[test]
    fn the_error_branch_declares_every_field_it_requires() {
        let published = advertised(&object_schema(), false);
        let branches = published["anyOf"].as_array().expect("branches");
        let error = branches
            .iter()
            .find(|branch| branch["properties"].get("error_code").is_some())
            .expect("an error branch");
        for key in error["required"].as_array().expect("required") {
            let key = key.as_str().expect("a field name");
            assert!(
                error["properties"].get(key).is_some(),
                "required `{key}` must be declared"
            );
        }
        assert_eq!(
            error["properties"]["recoverable"]["enum"],
            json!(RECOVERABLE_ACTIONS),
            "recoverable lists its values"
        );
    }

    #[test]
    fn every_structured_value_matches_exactly_one_branch() {
        // A data branch without required fields of its own would otherwise
        // also match a `_jq` result, an error envelope or a passed-through
        // value, and a generated return type could not tell them apart.
        let loose = json!({
            "type": "object",
            "properties": { "pe": { "type": ["string", "null"] } }
        })
        .as_object()
        .expect("schema is an object")
        .clone();
        let published = Value::Object(advertised(&loose, true));
        let branches = published["anyOf"].as_array().expect("branches").clone();
        for (value, with_jq) in [
            (json!({ "pe": "12" }), false),
            (json!({ "pe": 12 }), false),
            (json!([1, 2]), true),
            (envelope(), false),
            (json!({ "dry_run": true, "confirmation_code": "1" }), false),
        ] {
            let (structured, _) = structured(&loose, value, with_jq);
            let matching = branches
                .iter()
                .filter(|branch| validate(&structured, branch, &published, "").is_ok())
                .count();
            assert_eq!(matching, 1, "exactly one branch matches {structured}");
        }
    }

    /// A client keeps validating against the schema it listed until it lists
    /// again; a field a later release adds must not fail every call.
    #[test]
    fn a_field_added_later_still_matches_an_older_schema() {
        let published = Value::Object(advertised(&array_schema(), false));
        for value in [
            json!({ "_outcome": "jq", "jq_result": 1, "_added_later": true }),
            json!({ "_outcome": "array", "items": [], "_added_later": true }),
            json!({ "_outcome": "unvalidated", "unvalidated": 1, "schema_violation": "x", "_added_later": true }),
        ] {
            assert_eq!(
                validate(&value, &published, &published, ""),
                Ok(()),
                "{value}"
            );
        }
    }

    #[test]
    fn the_truncation_marker_is_published_once_per_tool() {
        let published = Value::Object(advertised(&array_schema(), false));
        let text = published.to_string();
        assert_eq!(
            text.matches("\"full_bytes\":").count(),
            1,
            "the marker schema is defined once and referenced: {text}"
        );
    }

    #[test]
    fn every_structured_value_matches_the_advertised_schema() {
        for (data, writes) in [(object_schema(), false), (array_schema(), true)] {
            let published = Value::Object(advertised(&data, writes));
            for (value, with_jq) in [
                (json!({ "list": [{ "symbol": "700.HK" }] }), false),
                (json!([{ "symbol": "700.HK" }]), false),
                (json!({ "list": "wrong" }), false),
                (json!("text"), false),
                (json!([1, 2]), true),
                (envelope(), false),
                (envelope(), true),
                (json!({ "dry_run": true, "confirmation_code": "1" }), true),
            ] {
                if value.get("dry_run").is_some() && !writes {
                    continue;
                }
                let (structured, _) = structured(&data, value, with_jq);
                assert_eq!(
                    validate(&structured, &published, &published, ""),
                    Ok(()),
                    "structured content must always satisfy the published schema: {structured}"
                );
            }
        }
    }
}
