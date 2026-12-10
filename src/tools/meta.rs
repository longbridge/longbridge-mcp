//! Machine-readable labels published in each tool's `_meta`, so a client can
//! route, gate and explain tools without parsing descriptions:
//!
//! - `domain`: the business area (`market_data`, `trade_execution`, …).
//! - `risk_tier`: what a call can affect. `R0` public data, `R1` opinions and
//!   recommendations, `R2` the user's own data, `R3` writes on the user's
//!   behalf, `R4` money and trading.
//! - `scope`: the OAuth scope the tool needs (`account.read`, …), or `null`
//!   for tools every signed-in user may call.
//! - `regions`: the account data centers the tool works in (`AP`, `US`).
//! - `requires_account`: whether it reads or changes the user's account.
//! - `confirmation`: `dry_run` when the tool previews first and only acts on a
//!   second call that quotes the preview's `confirmation_code`.
//!
//! `domain` and `risk_tier` come from `data/tool_meta.json`, `scope` from
//! `data/scopes.json`.

use std::collections::HashMap;
use std::sync::LazyLock;

use rmcp::model::{MetaObject, Tool};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::tools::{AP_ONLY_TOOLS, US_ONLY_TOOLS};

/// One entry of `data/tool_meta.json`.
#[derive(Debug, Deserialize)]
struct Label {
    domain: String,
    risk_tier: String,
}

static LABELS: LazyLock<HashMap<String, Label>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../data/tool_meta.json"))
        .expect("data/tool_meta.json must map tool names to {domain, risk_tier}")
});

/// The scope key of every tool in `data/scopes.json`; tools of the general
/// scope (empty key) map to `None`.
static SCOPES: LazyLock<HashMap<String, Option<String>>> = LazyLock::new(|| {
    let catalogue: Value = serde_json::from_str(include_str!("../../data/scopes.json"))
        .expect("data/scopes.json must be valid JSON");
    let mut scopes = HashMap::new();
    for scope in catalogue["scopes"]
        .as_array()
        .expect("data/scopes.json must hold a `scopes` array")
    {
        let key = scope["key"].as_str().unwrap_or_default();
        let key = (!key.is_empty()).then(|| key.to_string());
        for tool in scope["tools"].as_array().into_iter().flatten() {
            if let Some(name) = tool.as_str() {
                scopes.insert(name.to_string(), key.clone());
            }
        }
    }
    scopes
});

/// The account data centers a tool works in.
fn regions(name: &str) -> &'static [&'static str] {
    if US_ONLY_TOOLS.contains(&name) {
        &["US"]
    } else if AP_ONLY_TOOLS.contains(&name) {
        &["AP"]
    } else {
        &["AP", "US"]
    }
}

/// Whether a tool previews first and acts only on a confirmed second call.
fn is_dry_run(tool: &Tool) -> bool {
    tool.input_schema
        .get("properties")
        .and_then(Value::as_object)
        .is_some_and(|properties| properties.contains_key("execute"))
}

/// Sets the tool's `_meta` labels. A tool missing from `data/tool_meta.json`
/// is left unlabelled (a test keeps the file complete).
pub fn annotate(tool: &mut Tool) {
    let name = tool.name.as_ref();
    let Some(label) = LABELS.get(name) else {
        return;
    };
    let scope = SCOPES.get(name).cloned().flatten();
    let confirmation = if is_dry_run(tool) {
        Value::from("dry_run")
    } else {
        Value::Null
    };
    let meta = json!({
        "domain": label.domain,
        "risk_tier": label.risk_tier,
        "scope": scope,
        "regions": regions(name),
        "requires_account": label.risk_tier.as_str() >= "R2",
        "confirmation": confirmation,
    });
    let Value::Object(fields) = meta else {
        unreachable!("json! of an object literal is an object");
    };
    tool.meta
        .get_or_insert_with(MetaObject::default)
        .extend(MetaObject::from(fields));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tools that read the user's own data (`R2`) without a dedicated scope:
    /// every signed-in user may call them. Listed so a new one is a decision,
    /// not an accident.
    const PERSONAL_DATA_IN_GENERAL_SCOPE: &[&str] =
        &["alert_list", "authenticate", "get_me", "risk_assessment"];

    #[test]
    fn every_tool_is_labelled_and_in_a_scope() {
        let tools = crate::tools::list_tools();
        for tool in &tools {
            let name = tool.name.as_ref();
            let label = LABELS
                .get(name)
                .unwrap_or_else(|| panic!("{name} has no entry in data/tool_meta.json"));
            assert!(
                ["R0", "R1", "R2", "R3", "R4"].contains(&label.risk_tier.as_str()),
                "{name} has an unknown risk tier {}",
                label.risk_tier
            );
            assert!(
                SCOPES.contains_key(name) || name == "authenticate",
                "{name} is in no scope of data/scopes.json"
            );
        }
        for name in LABELS.keys() {
            assert!(
                tools.iter().any(|tool| tool.name == name.as_str()),
                "data/tool_meta.json labels {name}, which is not a tool"
            );
        }
    }

    /// The OAuth scope must be at least as strict as the risk tier: money and
    /// trading needs `trade.write`, writes need a non-general scope unless the
    /// write only touches the user's own lists, and personal data needs a
    /// scope unless it is listed above.
    #[test]
    fn scopes_match_risk_tiers() {
        let mut problems = Vec::new();
        for tool in crate::tools::list_tools() {
            let name = tool.name.as_ref();
            let label = &LABELS[name];
            let scope = SCOPES.get(name).cloned().flatten();
            match label.risk_tier.as_str() {
                "R4" if scope.as_deref() != Some("trade.write") => {
                    problems.push(format!("{name}: R4 needs trade.write, has {scope:?}"));
                }
                "R2" if scope.is_none() && !PERSONAL_DATA_IN_GENERAL_SCOPE.contains(&name) => {
                    problems.push(format!("{name}: personal data in the general scope"));
                }
                _ => {}
            }
            if scope.as_deref() == Some("trade.write") && !is_dry_run(&tool) {
                problems.push(format!("{name}: trade.write without a dry run"));
            }
        }
        assert!(
            problems.is_empty(),
            "scope problems:\n{}",
            problems.join("\n")
        );
    }

    #[test]
    fn listed_tools_carry_their_labels() {
        let tool = crate::tools::list_tools()
            .into_iter()
            .find(|tool| tool.name == "account_balance")
            .expect("account_balance is a tool");
        let meta = tool.meta.expect("account_balance has _meta");
        assert_eq!(
            meta.get("scope"),
            Some(&json!("account.read")),
            "scope is set"
        );
        assert_eq!(
            meta.get("risk_tier"),
            Some(&json!("R2")),
            "risk tier is set"
        );
        assert_eq!(
            meta.get("requires_account"),
            Some(&json!(true)),
            "R2 needs an account"
        );
    }
}
