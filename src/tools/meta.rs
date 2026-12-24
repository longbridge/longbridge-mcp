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
//! - `excluded_channels`: the account channels (the token's channel claim,
//!   e.g. `lb_hk`) the tool is withheld from; empty when every channel may
//!   use it. Taken from the same list `tools/list` and `call_tool` filter on.
//! - `excluded_papertrading_apps`: the app ids (e.g. `longbridge`) whose
//!   paper-trading accounts the tool is also withheld from; empty when none.
//!   A paper-trading token names a shared channel whatever the user's
//!   region, so the app it was issued for decides. An account matches when
//!   its channel contains `papertrading` and its app id equals one of these.
//!   Together with `excluded_channels` this is the whole rule `tools/list`
//!   and `call_tool` apply, and both labels are matched the same way:
//!   - the channel is the token's first non-empty channel claim (`ac`, then
//!     `account_channel` inside the JSON-string `sub` claim, then a top-level
//!     `account_channel`), `lb` when it names none; other channel claims are
//!     not consulted;
//!   - the app id is `app_id` inside `sub`, else a top-level `app_id`;
//!     API-key tokens name none, so they never match by app;
//!   - values are trimmed and compared case-insensitively (ASCII);
//!     `excluded_channels` compares whole channels, the paper-trading test is
//!     a substring match.
//!
//!   A call refused by either label gets `error_code`
//!   `account_channel_restricted`, with the token's `account_channel` and
//!   `app_id` as structured data.
//! - `requires_account`: whether the tool needs an opened securities account,
//!   i.e. it reads or changes the brokerage account: assets, positions,
//!   balances, cash, statements, orders and executions, fund holdings and
//!   orders, DCA and grid plans, IPO subscriptions, deposits, withdrawals and
//!   rewards. Derived from the domain (`assets`, `trade_query`,
//!   `trade_execution`); a test keeps that equal to "the tool sits in an
//!   account scope". Tools any signed-in member can use without an account
//!   (watchlist, alerts, sharelists, community posts, `get_me`, the risk
//!   questionnaire, `authenticate`) are `false`, even though some read or
//!   write the member's own data.
//! - `confirmation`: `dry_run` when the tool previews first and only acts on a
//!   second call that quotes the preview's `confirmation_code`.
//!
//! - `max_response_bytes`: the largest result text, in UTF-8 bytes, the server
//!   returns whole; a larger response comes back trimmed with a `_truncated`
//!   marker (see `support::response_limit`).
//!
//! `domain` and `risk_tier` come from `data/tool_meta.json`, `scope` from
//! `data/scopes.json`.

use std::collections::HashMap;
use std::sync::LazyLock;

use rmcp::model::{MetaObject, Tool};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::tools::support::response_limit::MAX_RESPONSE_BYTES;
use crate::tools::{AP_ONLY_TOOLS, HK_APP_IDS, HK_CHANNELS, HK_HIDDEN_TOOLS, US_ONLY_TOOLS};

/// Domains whose tools act on an opened securities account; see the module
/// docs for `requires_account`.
const ACCOUNT_DOMAINS: &[&str] = &["assets", "trade_query", "trade_execution"];

/// Domains whose tools only touch the signed-in user's own account, so they
/// set `openWorldHint=false`; every other domain sets `true`.
#[cfg(test)]
const PRIVATE_ACCOUNT_DOMAINS: &[&str] = &["assets", "trade_query", "identity", "watchlist_alerts"];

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

/// The account channels a tool is withheld from.
fn excluded_channels(name: &str) -> &'static [&'static str] {
    if HK_HIDDEN_TOOLS.contains(&name) {
        HK_CHANNELS
    } else {
        &[]
    }
}

/// The apps whose paper-trading accounts a tool is withheld from.
fn excluded_papertrading_apps(name: &str) -> &'static [&'static str] {
    if HK_HIDDEN_TOOLS.contains(&name) {
        HK_APP_IDS
    } else {
        &[]
    }
}

/// Whether a tool needs an opened securities account.
fn requires_account(label: &Label) -> bool {
    ACCOUNT_DOMAINS.contains(&label.domain.as_str())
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
        "excluded_channels": excluded_channels(name),
        "excluded_papertrading_apps": excluded_papertrading_apps(name),
        "requires_account": requires_account(label),
        "confirmation": confirmation,
        "max_response_bytes": MAX_RESPONSE_BYTES,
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

    /// Writes on the user's behalf (`R3`) that sit in the general scope, so
    /// any signed-in user's token may call them: alerts, community sharelists
    /// and posts. Moving one into a write scope changes who can call it and
    /// needs a compliance decision; adding one here is that decision too.
    const WRITES_IN_GENERAL_SCOPE: &[&str] = &[
        "alert_add",
        "alert_delete",
        "alert_disable",
        "alert_enable",
        "sharelist_add",
        "sharelist_create",
        "sharelist_delete",
        "sharelist_remove",
        "sharelist_sort",
        "topic_create",
        "topic_create_reply",
    ];

    /// Tools that change state without being a write on the user's behalf:
    /// the OAuth exchange stores the session's own credentials.
    const WRITES_BELOW_R3: &[&str] = &["authenticate"];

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
    /// trading needs `trade.write`, writes need a non-general scope and
    /// personal data a scope, unless listed above. The lists must not go
    /// stale either: every entry is a tool of that tier in the general scope.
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
                "R3" if scope.is_none() && !WRITES_IN_GENERAL_SCOPE.contains(&name) => {
                    problems.push(format!("{name}: write in the general scope"));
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
        for (list, tier) in [
            (WRITES_IN_GENERAL_SCOPE, "R3"),
            (PERSONAL_DATA_IN_GENERAL_SCOPE, "R2"),
        ] {
            for name in list {
                let general = SCOPES.get(*name).cloned().flatten().is_none();
                let label = LABELS.get(*name);
                if !general || label.is_none_or(|label| label.risk_tier != tier) {
                    problems.push(format!(
                        "{name}: listed as {tier} in the general scope, but is not"
                    ));
                }
            }
        }
        assert!(
            problems.is_empty(),
            "scope problems:\n{}",
            problems.join("\n")
        );
    }

    /// `readOnlyHint` and the risk tier say the same thing: a tool writes
    /// exactly when it is `R3` or above, apart from the listed exceptions.
    #[test]
    fn read_only_hint_matches_risk_tier() {
        let mut problems = Vec::new();
        for tool in crate::tools::list_tools() {
            let name = tool.name.as_ref();
            let writes_by_tier = LABELS[name].risk_tier.as_str() >= "R3";
            let read_only = tool
                .annotations
                .as_ref()
                .and_then(|a| a.read_only_hint)
                .unwrap_or_else(|| panic!("{name} has no readOnlyHint"));
            let excepted = WRITES_BELOW_R3.contains(&name);
            if writes_by_tier && read_only {
                problems.push(format!("{name}: R3+ but readOnlyHint=true"));
            } else if !writes_by_tier && !read_only && !excepted {
                problems.push(format!("{name}: readOnlyHint=false below R3"));
            } else if excepted && read_only {
                problems.push(format!(
                    "{name}: listed as a write below R3, but is read-only"
                ));
            }
        }
        assert!(
            problems.is_empty(),
            "readOnlyHint disagrees with the risk tier:\n{}",
            problems.join("\n")
        );
    }

    /// `openWorldHint` follows the domain. Tools that only read or change the
    /// signed-in user's own account (balances, positions, orders, identity,
    /// watchlist and alerts) work on a bounded private account and say
    /// `false`; market data, research, community posts and order execution,
    /// which reach public entities, say `true`. This is how the ChatGPT app
    /// directory defines the hint (bounded private account, even when hosted
    /// externally, is not open world).
    #[test]
    fn open_world_hint_follows_the_domain() {
        let mut problems = Vec::new();
        for tool in crate::tools::list_tools() {
            let name = tool.name.as_ref();
            let private = PRIVATE_ACCOUNT_DOMAINS.contains(&LABELS[name].domain.as_str());
            let open_world = tool
                .annotations
                .as_ref()
                .and_then(|a| a.open_world_hint)
                .unwrap_or_else(|| panic!("{name} has no openWorldHint"));
            if open_world == private {
                problems.push(format!(
                    "{name} ({}): openWorldHint={open_world}",
                    LABELS[name].domain
                ));
            }
        }
        assert!(
            problems.is_empty(),
            "openWorldHint disagrees with the domain:\n{}",
            problems.join("\n")
        );
    }

    /// Every `R4` tool (money and trading) is marked `destructiveHint=true`.
    /// Clients use the hint to decide whether to ask the user before a call;
    /// placing a grid or a recurring investment moves money just as an order
    /// does, so none of them may look like a harmless, additive write.
    #[test]
    fn money_tools_are_marked_destructive() {
        let unmarked: Vec<_> = crate::tools::list_tools()
            .into_iter()
            .filter(|tool| LABELS[tool.name.as_ref()].risk_tier == "R4")
            .filter(|tool| tool.annotations.as_ref().and_then(|a| a.destructive_hint) != Some(true))
            .map(|tool| tool.name.to_string())
            .collect();
        assert!(
            unmarked.is_empty(),
            "R4 tools without destructiveHint=true: {unmarked:?}"
        );
    }

    /// `requires_account` (derived from the domain) is true exactly for the
    /// tools in an account scope.
    #[test]
    fn requires_account_matches_account_scopes() {
        const ACCOUNT_SCOPES: &[&str] = &["account.read", "trade.read", "trade.write"];
        for tool in crate::tools::list_tools() {
            let name = tool.name.as_ref();
            let in_account_scope = SCOPES
                .get(name)
                .and_then(Option::as_deref)
                .is_some_and(|scope| ACCOUNT_SCOPES.contains(&scope));
            assert_eq!(
                requires_account(&LABELS[name]),
                in_account_scope,
                "{name}: requires_account disagrees with its scope"
            );
        }
    }

    fn meta_of(name: &str) -> MetaObject {
        crate::tools::list_tools()
            .into_iter()
            .find(|tool| tool.name == name)
            .unwrap_or_else(|| panic!("{name} is a tool"))
            .meta
            .unwrap_or_else(|| panic!("{name} has _meta"))
    }

    #[test]
    fn member_tools_do_not_require_an_account() {
        for name in [
            "watchlist",
            "update_watchlist_group",
            "alert_list",
            "alert_add",
            "sharelist_create",
            "topic_create",
            "get_me",
            "authenticate",
            "security_list",
        ] {
            assert_eq!(
                meta_of(name).get("requires_account"),
                Some(&json!(false)),
                "{name} works without a securities account"
            );
        }
        for name in [
            "stock_positions",
            "today_orders",
            "submit_order",
            "dca_list",
            "ipo_orders",
        ] {
            assert_eq!(
                meta_of(name).get("requires_account"),
                Some(&json!(true)),
                "{name} needs a securities account"
            );
        }
    }

    #[test]
    fn security_list_is_public_market_data() {
        let meta = meta_of("security_list");
        assert_eq!(
            meta.get("risk_tier"),
            Some(&json!("R0")),
            "public reference data"
        );
        assert_eq!(
            meta.get("domain"),
            Some(&json!("market_data")),
            "market data"
        );
    }

    #[test]
    fn excluded_channels_follow_the_runtime_filter() {
        for tool in crate::tools::list_tools() {
            let name = tool.name.as_ref();
            let meta = tool.meta.unwrap_or_else(|| panic!("{name} has _meta"));
            let published: Vec<String> = serde_json::from_value(
                meta.get("excluded_channels")
                    .cloned()
                    .unwrap_or_else(|| panic!("{name} has excluded_channels")),
            )
            .unwrap_or_else(|_| panic!("{name}: excluded_channels is a list of strings"));
            let apps: Vec<String> = serde_json::from_value(
                meta.get("excluded_papertrading_apps")
                    .cloned()
                    .unwrap_or_else(|| panic!("{name} has excluded_papertrading_apps")),
            )
            .unwrap_or_else(|_| panic!("{name}: excluded_papertrading_apps is a list of strings"));
            for channel in ["lb", "lb_hk", "lb_sg", "lb_us", "lb_papertrading"] {
                for app in [None, Some("longbridge"), Some("longbridge_sg")] {
                    let by_channel = published.iter().any(|c| c == channel);
                    let by_app = channel.contains("papertrading")
                        && app.is_some_and(|a| apps.iter().any(|x| x == a));
                    assert_eq!(
                        by_channel || by_app,
                        crate::tools::is_hidden_for_account(name, channel, app),
                        "{name}: _meta disagrees with the runtime filter for {channel} / {app:?}"
                    );
                }
            }
        }
        assert_eq!(
            meta_of("signals").get("excluded_channels"),
            Some(&json!(["lb", "lb_hk"])),
            "signals is withheld from Hong Kong channels"
        );
        assert_eq!(
            meta_of("signals").get("excluded_papertrading_apps"),
            Some(&json!(["longbridge"])),
            "signals is withheld from Hong Kong app paper trading"
        );
        assert_eq!(
            meta_of("quote").get("excluded_papertrading_apps"),
            Some(&json!([])),
            "quote is open to every paper-trading account"
        );
        assert_eq!(
            meta_of("quote").get("excluded_channels"),
            Some(&json!([])),
            "quote is open to every channel"
        );
    }

    #[test]
    fn every_tool_publishes_the_response_size_cap() {
        for tool in crate::tools::list_tools() {
            let name = tool.name.as_ref();
            assert_eq!(
                tool.meta
                    .as_ref()
                    .and_then(|meta| meta.get("max_response_bytes")),
                Some(&json!(MAX_RESPONSE_BYTES)),
                "{name} publishes the size above which its result is trimmed"
            );
        }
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
            "the balance needs a securities account"
        );
    }
}
