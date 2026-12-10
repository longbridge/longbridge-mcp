//! Static checks on the published tool list (`tools/list`), run as a test.
//!
//! Every tool definition a model reads is checked against the rules below.
//! The rules come from the tool-governance review of the 2026-12 catalogue:
//! each one targets a defect seen in production (wrong argument values, guessed
//! response shapes, unmarked writes, silent truncation).
//!
//! The catalogue does not pass every rule yet. The violations it had when a
//! rule was introduced are recorded in `governance_baseline.json`, and the test
//! is a ratchet: a violation that is not in the baseline fails (a new tool or
//! a regression), and a baselined violation that no longer occurs also fails
//! until it is removed from the baseline, so the baseline only shrinks.
//!
//! Regenerate the baseline after fixing violations:
//!
//! ```sh
//! UPDATE_GOVERNANCE_BASELINE=1 cargo test governance
//! ```

use std::collections::BTreeSet;
use std::sync::LazyLock;

use rmcp::model::Tool;
use serde_json::{Map, Value};

/// Path of the baseline, relative to the crate root.
const BASELINE_PATH: &str = "src/tools/governance_baseline.json";

/// Description length range, in characters. Shorter descriptions cannot say
/// when to pick the tool over its neighbours; longer ones usually carry
/// allowed values or response structure that belongs in the schemas.
const DESCRIPTION_CHARS: std::ops::RangeInclusive<usize> = 150..=600;

/// `_meta` keys every tool must carry, so all clients read the same business
/// and compliance labels instead of each keeping its own table.
const REQUIRED_META_KEYS: &[&str] = &[
    "domain",
    "risk_tier",
    "scope",
    "regions",
    "requires_account",
    "confirmation",
];

/// Parameter names replaced by the parameter dictionary. Each concept has one
/// spelling across the catalogue; these are the variants in use today.
const NON_DICTIONARY_PARAMS: &[&str] = &[
    // Date / time ranges: `start_date` / `end_date` (yyyy-mm-dd) or
    // `start_time` / `end_time` (RFC 3339).
    "start",
    "end",
    "start_at",
    "end_at",
    "begin_time",
    // Paging: `page` / `page_size`, or `limit` when the list is not paged.
    "size",
    // Region-specific paging belongs to the server, not to the model.
    "us_page",
    "us_limit",
    "us_action",
    // Report period: `report_period`.
    "report",
    "report_type",
];

/// Integer parameters that bound a result's size and so need a `maximum`.
const SIZE_PARAMS: &[&str] = &["limit", "page_size", "count", "size"];

/// Tools that change state but cannot have a server-side preview: the
/// self-service OAuth exchange is the confirmation itself.
const WRITES_WITHOUT_PREVIEW: &[&str] = &["authenticate"];

/// Parameters whose values come from a dynamic set, which must not be an
/// `enum` (it would go stale): their descriptions list examples or name the
/// tool the values come from, which the prose-choice pattern mistakes for a
/// fixed list.
const DYNAMIC_VALUE_PARAMS: &[(&str, &str)] = &[
    // Indicator keys come from `screener_indicators`.
    ("screener_search", "conditions"),
    ("screener_search", "extra_returns"),
    ("screener_search", "sort_by_key"),
    // Free-text search.
    ("macrodata_indicators", "keyword"),
    // Currency codes are whatever currencies the account holds.
    ("account_balance", "currency"),
    // Card types are an open set; values come from `coupons` rows.
    ("coupons", "card_type"),
    // Industry codes from `industry_rank`.
    ("industry_peers", "symbol"),
    // Order ids from `grid_list`.
    ("grid_list_by_ids", "order_ids"),
    // Prices, not choices: the description names the order types they apply to.
    ("submit_order", "submitted_price"),
    ("submit_order", "trigger_price"),
];

/// A list of allowed values spelled out in prose: `"a", "b"`, `"a" | "b"`,
/// `(a / b`, `one of ...`, or `: a, b, c`. Quoted values containing a dot are
/// examples of symbols (`"700.HK"`), not choices.
static PROSE_CHOICES: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r#"(?i)("[\w-]+"\s*[|,/]\s*"[\w-]+")|\bone of\b|:\s*[\w-]+,\s*[\w-]+,\s*[\w-]+|\(\s*"?\w+"?\s*/\s*"?\w+"#,
    )
    .expect("prose choice pattern must compile")
});

/// Wording about past versions of a tool. Descriptions are read by a model
/// that has never seen an older version, so they say how to call the tool
/// now and nothing about what used to be accepted.
static HISTORY_WORDING: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)\bstill (accepted|works?|valid|supported)\b|\bdeprecated\b|\bno longer\b|\bpreviously\b|\bearlier versions?\b|\bold (names?|codes?|values?|spellings?)\b|\bnumeric (state )?codes? (are|is) still\b|仍可用|旧的|舊的|已废弃|已廢棄|従来|非推奨",
    )
    .expect("history wording pattern must compile")
});

/// One rule's violation, as recorded in the baseline: `rule:tool` or
/// `rule:tool.param`.
fn key(rule: &str, tool: &str, param: Option<&str>) -> String {
    match param {
        Some(param) => format!("{rule}:{tool}.{param}"),
        None => format!("{rule}:{tool}"),
    }
}

/// All violations of all rules in `tools`.
fn violations(tools: &[Tool]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for tool in tools {
        let name = tool.name.as_ref();
        check_description(tool, &mut out);
        check_history_wording(tool, &mut out);
        check_output_schema(tool, &mut out);
        check_meta(tool, &mut out);
        check_annotations(tool, &mut out);
        let schema = tool.input_schema.as_ref();
        let defs = schema.get("$defs").and_then(Value::as_object);
        for (param, prop) in properties(schema) {
            if param == "_jq" {
                continue;
            }
            let prop = resolve(prop, defs);
            check_enum(name, param, prop, defs, &mut out);
            check_param_name(name, param, &mut out);
            check_size_limits(name, param, prop, &mut out);
        }
    }
    out
}

/// The top-level properties of a JSON Schema object.
fn properties(schema: &Map<String, Value>) -> impl Iterator<Item = (&str, &Value)> {
    schema
        .get("properties")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.as_str(), v))
}

/// Follow a local `$ref` into `$defs`; anything else is returned as-is.
fn resolve<'a>(prop: &'a Value, defs: Option<&'a Map<String, Value>>) -> &'a Value {
    prop.get("$ref")
        .and_then(Value::as_str)
        .and_then(|r| r.strip_prefix("#/$defs/"))
        .and_then(|name| defs?.get(name))
        .unwrap_or(prop)
}

/// True when `prop` (or an array's items, or an `anyOf` branch) declares an
/// `enum`.
fn has_enum(prop: &Value, defs: Option<&Map<String, Value>>) -> bool {
    let prop = resolve(prop, defs);
    prop.get("enum").is_some()
        || prop.get("items").is_some_and(|items| has_enum(items, defs))
        || ["anyOf", "oneOf"].iter().any(|k| {
            prop.get(*k)
                .and_then(Value::as_array)
                .is_some_and(|branches| branches.iter().any(|b| has_enum(b, defs)))
        })
}

fn check_description(tool: &Tool, out: &mut BTreeSet<String>) {
    let description = tool.description.as_deref().unwrap_or_default();
    let chars = description.chars().count();
    let has_cjk = description
        .chars()
        .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c));
    if !DESCRIPTION_CHARS.contains(&chars) || has_cjk {
        out.insert(key("description", &tool.name, None));
    }
}

/// Flags history wording in the tool description or any parameter
/// description.
fn check_history_wording(tool: &Tool, out: &mut BTreeSet<String>) {
    if HISTORY_WORDING.is_match(tool.description.as_deref().unwrap_or_default()) {
        out.insert(key("history", &tool.name, None));
    }
    for (param, prop) in properties(tool.input_schema.as_ref()) {
        let text = prop
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if HISTORY_WORDING.is_match(text) {
            out.insert(key("history", &tool.name, Some(param)));
        }
    }
}

fn check_output_schema(tool: &Tool, out: &mut BTreeSet<String>) {
    let valid = tool.output_schema.as_deref().is_some_and(|schema| {
        schema.get("type").and_then(Value::as_str) == Some("object")
            && arrays_have_items(&Value::Object(schema.clone()))
    });
    if !valid {
        out.insert(key("output_schema", &tool.name, None));
    }
}

/// True when every `"type": "array"` node in `schema` describes its items.
fn arrays_have_items(schema: &Value) -> bool {
    match schema {
        Value::Object(map) => {
            let is_array = match map.get("type") {
                Some(Value::String(t)) => t == "array",
                Some(Value::Array(ts)) => ts.iter().any(|t| t == "array"),
                _ => false,
            };
            (!is_array || map.contains_key("items")) && map.values().all(arrays_have_items)
        }
        Value::Array(values) => values.iter().all(arrays_have_items),
        _ => true,
    }
}

fn check_meta(tool: &Tool, out: &mut BTreeSet<String>) {
    let complete = tool
        .meta
        .as_ref()
        .is_some_and(|meta| REQUIRED_META_KEYS.iter().all(|k| meta.get(*k).is_some()));
    if !complete {
        out.insert(key("meta", &tool.name, None));
    }
}

/// Every hint is set, and a tool that writes has a server-side preview (an
/// `execute` confirmation parameter).
fn check_annotations(tool: &Tool, out: &mut BTreeSet<String>) {
    let name = tool.name.as_ref();
    let Some(a) = tool.annotations.as_ref() else {
        out.insert(key("annotations", name, None));
        return;
    };
    if a.read_only_hint.is_none()
        || a.destructive_hint.is_none()
        || a.idempotent_hint.is_none()
        || a.open_world_hint.is_none()
    {
        out.insert(key("annotations", name, None));
    }
    let writes = a.read_only_hint == Some(false);
    let has_preview = properties(tool.input_schema.as_ref()).any(|(p, _)| p == "execute");
    if writes && !has_preview && !WRITES_WITHOUT_PREVIEW.contains(&name) {
        out.insert(key("write_confirmation", name, None));
    }
}

fn check_enum(
    tool: &str,
    param: &str,
    prop: &Value,
    defs: Option<&Map<String, Value>>,
    out: &mut BTreeSet<String>,
) {
    let description = prop
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let dynamic = DYNAMIC_VALUE_PARAMS.contains(&(tool, param));
    if !dynamic && !has_enum(prop, defs) && PROSE_CHOICES.is_match(description) {
        out.insert(key("enum", tool, Some(param)));
    }
}

fn check_param_name(tool: &str, param: &str, out: &mut BTreeSet<String>) {
    if NON_DICTIONARY_PARAMS.contains(&param) {
        out.insert(key("param_name", tool, Some(param)));
    }
}

/// Array parameters declare `maxItems`; integer size parameters declare
/// `maximum`. A limit the server enforces but does not declare is only found
/// by failing.
fn check_size_limits(tool: &str, param: &str, prop: &Value, out: &mut BTreeSet<String>) {
    let type_is = |t: &str| match prop.get("type") {
        Some(Value::String(s)) => s == t,
        Some(Value::Array(ts)) => ts.iter().any(|v| v == t),
        _ => false,
    };
    let unbounded_array = type_is("array") && prop.get("maxItems").is_none();
    let unbounded_size =
        type_is("integer") && SIZE_PARAMS.contains(&param) && prop.get("maximum").is_none();
    if unbounded_array || unbounded_size {
        out.insert(key("limits", tool, Some(param)));
    }
}

/// Per-rule counts, for the failure message and the baseline update.
fn summary(violations: &BTreeSet<String>) -> String {
    let mut counts = std::collections::BTreeMap::<&str, usize>::new();
    for v in violations {
        let rule = v.split_once(':').map_or(v.as_str(), |(rule, _)| rule);
        *counts.entry(rule).or_default() += 1;
    }
    counts
        .iter()
        .map(|(rule, n)| format!("{rule}: {n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn baseline() -> BTreeSet<String> {
        let text = include_str!("governance_baseline.json");
        serde_json::from_str(text).expect("governance baseline must be a JSON array of strings")
    }

    #[test]
    fn tool_list_does_not_regress_from_the_governance_baseline() {
        let current = violations(&super::super::list_tools());
        if std::env::var_os("UPDATE_GOVERNANCE_BASELINE").is_some() {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(BASELINE_PATH);
            let json = serde_json::to_string_pretty(&current).expect("baseline serializes");
            std::fs::write(&path, json + "\n").expect("baseline must be writable");
            eprintln!("governance baseline updated: {}", summary(&current));
            return;
        }
        let baseline = baseline();
        let new: Vec<_> = current.difference(&baseline).collect();
        let fixed: Vec<_> = baseline.difference(&current).collect();
        assert!(
            new.is_empty() && fixed.is_empty(),
            "tool governance check failed.\n\
             New violations (fix the tool definition): {new:#?}\n\
             Fixed violations (remove them from {BASELINE_PATH}, or run \
             UPDATE_GOVERNANCE_BASELINE=1 cargo test governance): {fixed:#?}\n\
             Current totals: {}",
            summary(&current)
        );
    }

    #[test]
    fn translated_descriptions_have_no_history_wording() {
        fn walk(value: &Value, path: &str, out: &mut Vec<String>) {
            match value {
                Value::String(text) if HISTORY_WORDING.is_match(text) => out.push(path.to_string()),
                Value::Object(map) => {
                    for (key, value) in map {
                        walk(value, &format!("{path}.{key}"), out);
                    }
                }
                _ => {}
            }
        }
        let mut offenders = Vec::new();
        for (language, source) in [
            ("zh-CN", include_str!("../../locales/zh-CN/tools.json")),
            ("zh-HK", include_str!("../../locales/zh-HK/tools.json")),
            ("ja", include_str!("../../locales/ja/tools.json")),
        ] {
            let locale: Value = serde_json::from_str(source).expect("locale file is JSON");
            walk(&locale, language, &mut offenders);
        }
        assert!(
            offenders.is_empty(),
            "translations must describe the tools as they are now, not their history:\n{}",
            offenders.join("\n")
        );
    }

    #[test]
    fn history_wording_is_detected() {
        for text in [
            "The numeric state codes are still accepted.",
            "Preferred over the deprecated strategy_name.",
            "旧的状态代码 0–5 仍可用",
        ] {
            assert!(HISTORY_WORDING.is_match(text), "should flag: {text}");
        }
        for text in [
            "Drops the legacy post-corporate-action contracts.",
            "Omit for all states.",
        ] {
            assert!(!HISTORY_WORDING.is_match(text), "should not flag: {text}");
        }
    }

    #[test]
    fn prose_choices_are_detected() {
        for text in [
            r#"Period: "day", "week""#,
            r#"Sort order: "asc" | "desc""#,
            "Market: HK, US, CN, SG",
            r#"Mode, one of add or remove"#,
        ] {
            assert!(PROSE_CHOICES.is_match(text), "should match: {text}");
        }
        for text in [
            "Security symbol, e.g. 700.HK",
            r#"Security symbols, e.g. ["700.HK", "AAPL.US"]"#,
        ] {
            assert!(
                !PROSE_CHOICES.is_match(text),
                "symbol examples are not a list of choices: {text}"
            );
        }
    }

    #[test]
    fn enum_is_found_through_refs_arrays_and_any_of() {
        let defs: Map<String, Value> =
            serde_json::from_value(serde_json::json!({"M": {"enum": ["HK", "US"]}}))
                .expect("defs literal");
        for prop in [
            serde_json::json!({"$ref": "#/$defs/M"}),
            serde_json::json!({"type": "array", "items": {"$ref": "#/$defs/M"}}),
            serde_json::json!({"anyOf": [{"$ref": "#/$defs/M"}, {"type": "null"}]}),
        ] {
            assert!(has_enum(&prop, Some(&defs)), "enum not found in {prop}");
        }
    }

    #[test]
    fn arrays_without_items_are_rejected() {
        assert!(
            !arrays_have_items(&serde_json::json!({
                "type": "object",
                "properties": {"rows": {"type": "array"}}
            })),
            "an array with no items schema must fail"
        );
        assert!(
            arrays_have_items(&serde_json::json!({
                "type": "object",
                "properties": {"rows": {"type": ["array", "null"], "items": {"type": "string"}}}
            })),
            "a nullable array with items must pass"
        );
    }
}
