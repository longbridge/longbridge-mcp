//! Grid trading tools. Wrap the SDK `longbridge::grid::GridContext`
//! (parallel to `TradeContext`) — one `*Param` struct + one async fn per tool.

use std::str::FromStr;

use longbridge::Decimal;
use longbridge::grid::{
    GetGridOrderDetailOptions, GetGridOrdersByIdsOptions, GetGridOrdersOptions,
    GetGridTriggerHistoryOptions, GridContext, GridLimitEvent, GridTimeInForce, GridTradeRule,
    ReplaceGridOrderOptions, SubmitGridOrderOptions, TriggerPriceType,
};
use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use rmcp::schemars::JsonSchema;
use rmcp::serde::Deserialize;

use crate::error::Error;
use crate::tools::support::confirm::{Confirmer, Decision};
use crate::tools::support::dry_run;
use crate::tools::support::tolerant::tolerant_option_string;
use crate::tools::tool_json;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GridSymbolParam {
    /// Security symbol, e.g. "700.HK".
    pub symbol: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GridListParam {
    /// Filter by symbol, e.g. "700.HK". Omit for all grid orders.
    pub symbol: Option<String>,
    /// Comma-joined status filter, e.g. "Performing,Suspended". Omit for all.
    pub status: Option<String>,
    /// Page number (default 1).
    pub page: Option<i32>,
    /// Records per page (default 20).
    #[schemars(range(min = 1, max = 1000))]
    pub limit: Option<i32>,
    /// Sort field (e.g. "created_at").
    pub sort_by: Option<String>,
    /// Sort order.
    #[schemars(extend("enum" = SORT_ORDER_VALUES))]
    pub sort_order: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GridIdsParam {
    /// Grid order IDs to fetch, e.g. ["123", "456"].
    #[schemars(extend("maxItems" = 500))]
    pub order_ids: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GridDetailParam {
    /// Grid order ID.
    pub order_id: String,
    /// History cursor for paging the embedded trigger history.
    pub history_id: Option<String>,
    /// Page size for the embedded sub-order / history lists.
    #[schemars(range(min = 1, max = 1000))]
    pub limit: Option<i32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GridTriggerHistoryParam {
    /// Grid order ID whose trigger history to fetch.
    pub order_id: String,
    /// Page number (default 1).
    pub page: Option<i32>,
    /// Records per page (default 20).
    #[schemars(range(min = 1, max = 1000))]
    pub limit: Option<i32>,
}

pub async fn grid_symbol_info(
    mctx: &crate::tools::McpContext,
    p: GridSymbolParam,
) -> Result<CallToolResult, McpError> {
    let ctx = GridContext::new(mctx.create_config());
    let result = ctx.symbol_info(p.symbol).await.map_err(Error::longbridge)?;
    tool_json(&result)
}

pub async fn grid_list(
    mctx: &crate::tools::McpContext,
    p: GridListParam,
) -> Result<CallToolResult, McpError> {
    let mut opts = GetGridOrdersOptions::new();
    if let Some(symbol) = p.symbol {
        opts = opts.symbol(symbol);
    }
    if let Some(status) = p.status {
        opts = opts.status(status);
    }
    if let Some(page) = p.page {
        opts = opts.page(page);
    }
    if let Some(limit) = p.limit {
        opts = opts.limit(limit);
    }
    if let Some(sort_by) = p.sort_by {
        opts = opts.sort_by(sort_by);
    }
    if let Some(sort_order) = p.sort_order {
        opts = opts.sort_order(sort_order);
    }
    let ctx = GridContext::new(mctx.create_config());
    let result = ctx.list(opts).await.map_err(Error::longbridge)?;
    // The SDK response wrapper is Deserialize-only; rebuild from its public
    // fields (the inner GridOrder items are Serialize).
    tool_json(&serde_json::json!({
        "grid_order": result.grid_order,
        "has_more": result.has_more,
    }))
}

pub async fn grid_list_by_ids(
    mctx: &crate::tools::McpContext,
    p: GridIdsParam,
) -> Result<CallToolResult, McpError> {
    let ctx = GridContext::new(mctx.create_config());
    let result = ctx
        .list_by_ids(GetGridOrdersByIdsOptions::new(p.order_ids))
        .await
        .map_err(Error::longbridge)?;
    // SDK returns a bare Vec<GridOrder>; wrap so the tool root is an object.
    tool_json(&serde_json::json!({ "grid_orders": result }))
}

pub async fn grid_detail(
    mctx: &crate::tools::McpContext,
    p: GridDetailParam,
) -> Result<CallToolResult, McpError> {
    let mut opts = GetGridOrderDetailOptions::new(p.order_id);
    if let Some(history_id) = p.history_id {
        opts = opts.history_id(history_id);
    }
    if let Some(limit) = p.limit {
        opts = opts.limit(limit);
    }
    let ctx = GridContext::new(mctx.create_config());
    let result = ctx.detail(opts).await.map_err(Error::longbridge)?;
    tool_json(&result)
}

pub async fn grid_trigger_history(
    mctx: &crate::tools::McpContext,
    p: GridTriggerHistoryParam,
) -> Result<CallToolResult, McpError> {
    let mut opts = GetGridTriggerHistoryOptions::new(p.order_id);
    if let Some(page) = p.page {
        opts = opts.page(page);
    }
    if let Some(limit) = p.limit {
        opts = opts.limit(limit);
    }
    let ctx = GridContext::new(mctx.create_config());
    let result = ctx.trigger_history(opts).await.map_err(Error::longbridge)?;
    // Deserialize-only wrapper; rebuild from public fields.
    tool_json(&serde_json::json!({
        "trigger_orders": result.trigger_orders,
        "has_more": result.has_more,
    }))
}

/// Full grid trading rule — passed through to submit / replace verbatim.
/// Prices and quantities are decimal strings; enum-like fields take a name
/// from their `enum` (or, as before, the upstream integer code).
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GridRuleParam {
    /// Base price the grid is anchored to (decimal string).
    pub submitted_base_price: Option<String>,
    /// Upper price bound (decimal string).
    pub upper_limit_price: Option<String>,
    /// Lower price bound (decimal string).
    pub lower_limit_price: Option<String>,
    /// How a grid level triggers: by an absolute price `spread` or by a
    /// `percent`.
    #[serde(default, deserialize_with = "tolerant_option_string")]
    #[schemars(extend("enum" = TRIGGER_PRICE_TYPE_VALUES))]
    pub trigger_price_type: Option<String>,
    /// Upward trigger spread, absolute (decimal string; use with `spread`).
    pub trigger_spread_up: Option<String>,
    /// Downward trigger spread, absolute (decimal string; use with `spread`).
    pub trigger_spread_down: Option<String>,
    /// Upward trigger percent (decimal string; use with `percent`).
    pub trigger_percent_up: Option<String>,
    /// Downward trigger percent (decimal string; use with `percent`).
    pub trigger_percent_down: Option<String>,
    /// Whether one grid level may trigger multiple times.
    pub multiple_trigger: Option<bool>,
    /// Time in force: `GTD` runs until `expire_time`.
    #[serde(default, deserialize_with = "tolerant_option_string")]
    #[schemars(extend("enum" = TIME_IN_FORCE_VALUES))]
    pub time_in_force: Option<String>,
    /// Quantity handled when the upper bound is reached (decimal string).
    pub upper_limit_quantity: Option<String>,
    /// Quantity handled when the lower bound is reached (decimal string).
    pub lower_limit_quantity: Option<String>,
    /// Expiry time in unix seconds (use with GTD).
    pub expire_time: Option<i64>,
    /// Action at the upper bound: `ignore` keeps the grid running,
    /// `close_at_last` closes the position at the last price.
    #[serde(default, deserialize_with = "tolerant_option_string")]
    #[schemars(extend("enum" = LIMIT_EVENT_VALUES))]
    pub upper_limit_event: Option<String>,
    /// Action at the lower bound, as `upper_limit_event`.
    #[serde(default, deserialize_with = "tolerant_option_string")]
    #[schemars(extend("enum" = LIMIT_EVENT_VALUES))]
    pub lower_limit_event: Option<String>,
    /// Sell-side order-book depth (-5..5; 0 = use grid_order_type_up).
    pub trigger_sell_depth: Option<i32>,
    /// Buy-side order-book depth (-5..5; 0 = use grid_order_type_down).
    pub trigger_buy_depth: Option<i32>,
    /// Quantity per trigger (decimal string).
    pub trigger_quantity: Option<String>,
    /// Whether short selling is allowed.
    pub support_shortsell: Option<bool>,
    /// Regular-trading-hours flag: 0 / 1 / 2.
    pub rth: Option<i32>,
    /// Sell-side order type when depth is 0.
    #[schemars(extend("enum" = GRID_ORDER_TYPE_VALUES))]
    pub grid_order_type_up: Option<String>,
    /// Buy-side order type when depth is 0.
    #[schemars(extend("enum" = GRID_ORDER_TYPE_VALUES))]
    pub grid_order_type_down: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GridSubmitParam {
    /// Security symbol, e.g. "700.HK".
    pub symbol: String,
    /// Settlement currency, e.g. "HKD".
    pub settlement_currency: String,
    #[serde(flatten)]
    pub rule: GridRuleParam,
    /// The `confirmation_code` from this request's dry run. WITHOUT IT NOTHING
    /// IS SENT.
    ///
    /// Omitted (the default) makes this a DRY RUN: the request is validated and
    /// echoed back with a three-digit `confirmation_code`, and nothing reaches
    /// the exchange.
    ///
    /// Required protocol: call once without `execute`, show the returned
    /// preview to the user, and call again quoting the code only after the user
    /// has explicitly confirmed it. The code is derived from the request
    /// itself, so it applies only to this exact request — change any field and
    /// it stops working. It expires 10 to 20 minutes after the dry run. A grid strategy keeps placing orders on its own once
    /// live, so never quote the code back on your own initiative.
    pub execute: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GridReplaceParam {
    /// Grid order ID to replace.
    pub order_id: String,
    #[serde(flatten)]
    pub rule: GridRuleParam,
    /// The `confirmation_code` from this request's dry run. WITHOUT IT NOTHING
    /// IS SENT.
    ///
    /// Omitted (the default) makes this a DRY RUN: the request is validated and
    /// echoed back with a three-digit `confirmation_code`, and nothing reaches
    /// the exchange.
    ///
    /// Required protocol: call once without `execute`, show the returned
    /// preview to the user, and call again quoting the code only after the user
    /// has explicitly confirmed it. The code is derived from the request
    /// itself, so it applies only to this exact request — change any field and
    /// it stops working. It expires 10 to 20 minutes after the dry run. A grid strategy keeps placing orders on its own once
    /// live, so never quote the code back on your own initiative.
    pub execute: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GridOrderIdParam {
    /// Grid order ID.
    pub order_id: String,
    /// The `confirmation_code` from this request's dry run. WITHOUT IT NOTHING
    /// IS SENT.
    ///
    /// Omitted (the default) makes this a DRY RUN: the request is validated and
    /// echoed back with a three-digit `confirmation_code`, and nothing reaches
    /// the exchange.
    ///
    /// Required protocol: call once without `execute`, show the returned
    /// preview to the user, and call again quoting the code only after the user
    /// has explicitly confirmed it. The code is derived from the request
    /// itself, so it applies only to this exact request — change any field and
    /// it stops working. It expires 10 to 20 minutes after the dry run. A grid strategy keeps placing orders on its own once
    /// live, so never quote the code back on your own initiative.
    pub execute: Option<String>,
}

fn parse_decimal(field: &str, value: &Option<String>) -> Result<Option<Decimal>, McpError> {
    match value {
        Some(s) => Decimal::from_str(s)
            .map(Some)
            .map_err(|e| McpError::invalid_params(format!("invalid {field}: {e}"), None)),
        None => Ok(None),
    }
}

/// `grid_list` sort orders.
pub const SORT_ORDER_VALUES: &[&str] = &["desc", "asc"];

/// `trigger_price_type` names and their upstream codes.
const TRIGGER_PRICE_TYPES: &[(&str, i32)] = &[("spread", 1), ("percent", 2)];

/// `time_in_force` names and their upstream codes.
const TIME_IN_FORCES: &[(&str, i32)] = &[("Day", 0), ("GTC", 1), ("GTD", 6)];

/// `upper_limit_event` / `lower_limit_event` names and their upstream codes.
const LIMIT_EVENTS: &[(&str, i32)] = &[("ignore", 1), ("close_at_last", 2)];

/// The published `enum` of `trigger_price_type`.
pub const TRIGGER_PRICE_TYPE_VALUES: &[&str] = &["spread", "percent"];

/// The published `enum` of `time_in_force`.
pub const TIME_IN_FORCE_VALUES: &[&str] = &["Day", "GTC", "GTD"];

/// The published `enum` of the boundary events.
pub const LIMIT_EVENT_VALUES: &[&str] = &["ignore", "close_at_last"];

/// Order types a grid level is placed as when its depth is 0. Sent unchanged.
pub const GRID_ORDER_TYPE_VALUES: &[&str] = &["GLO", "GMO", "GTG"];

/// The upstream integer code of an enum-like grid field, from one of its
/// names (any case) or, as earlier versions took it, the code itself.
///
/// Only listed codes pass: under the SDK's `num_enum` `catch_all`, an
/// out-of-range code maps to `Unknown(i32)` and serializes verbatim to the
/// trading gateway — so reject it here rather than ship an unvalidated code.
fn grid_code(
    field: &str,
    value: Option<&str>,
    choices: &[(&str, i32)],
) -> Result<Option<i32>, McpError> {
    let Some(value) = value.map(str::trim) else {
        return Ok(None);
    };
    choices
        .iter()
        .find(|(name, code)| name.eq_ignore_ascii_case(value) || code.to_string() == value)
        .map(|(_, code)| Some(*code))
        .ok_or_else(|| {
            let names: Vec<&str> = choices.iter().map(|(name, _)| *name).collect();
            McpError::invalid_params(
                format!(
                    "invalid {field}: {value} (expected one of: {})",
                    names.join(", ")
                ),
                None,
            )
        })
}

fn build_rule(p: GridRuleParam) -> Result<GridTradeRule, McpError> {
    Ok(GridTradeRule {
        submitted_base_price: parse_decimal("submitted_base_price", &p.submitted_base_price)?,
        upper_limit_price: parse_decimal("upper_limit_price", &p.upper_limit_price)?,
        lower_limit_price: parse_decimal("lower_limit_price", &p.lower_limit_price)?,
        trigger_price_type: grid_code(
            "trigger_price_type",
            p.trigger_price_type.as_deref(),
            TRIGGER_PRICE_TYPES,
        )?
        .map(TriggerPriceType::from),
        trigger_spread_up: parse_decimal("trigger_spread_up", &p.trigger_spread_up)?,
        trigger_spread_down: parse_decimal("trigger_spread_down", &p.trigger_spread_down)?,
        trigger_percent_up: parse_decimal("trigger_percent_up", &p.trigger_percent_up)?,
        trigger_percent_down: parse_decimal("trigger_percent_down", &p.trigger_percent_down)?,
        multiple_trigger: p.multiple_trigger,
        time_in_force: grid_code("time_in_force", p.time_in_force.as_deref(), TIME_IN_FORCES)?
            .map(GridTimeInForce::from),
        upper_limit_quantity: parse_decimal("upper_limit_quantity", &p.upper_limit_quantity)?,
        lower_limit_quantity: parse_decimal("lower_limit_quantity", &p.lower_limit_quantity)?,
        expire_time: p.expire_time,
        upper_limit_event: grid_code(
            "upper_limit_event",
            p.upper_limit_event.as_deref(),
            LIMIT_EVENTS,
        )?
        .map(GridLimitEvent::from),
        lower_limit_event: grid_code(
            "lower_limit_event",
            p.lower_limit_event.as_deref(),
            LIMIT_EVENTS,
        )?
        .map(GridLimitEvent::from),
        trigger_sell_depth: p.trigger_sell_depth,
        trigger_buy_depth: p.trigger_buy_depth,
        trigger_quantity: parse_decimal("trigger_quantity", &p.trigger_quantity)?,
        support_shortsell: p.support_shortsell,
        rth: p.rth,
        grid_order_type_up: p.grid_order_type_up,
        grid_order_type_down: p.grid_order_type_down,
    })
}

pub async fn grid_submit(
    mctx: &crate::tools::McpContext,
    confirm: &Confirmer,
    p: GridSubmitParam,
) -> Result<CallToolResult, McpError> {
    let execute = p.execute.clone();
    // Read the two numbers a reader checks on a grid preview before the rule is
    // consumed to build the request.
    let scope = dry_run::Scope::grid(
        "submit",
        &p.symbol,
        p.rule.trigger_quantity.as_deref().unwrap_or(""),
        p.rule.submitted_base_price.as_deref().unwrap_or(""),
    );
    // Build (and validate) the rule next, so the dry run reports the same
    // errors a real submit would.
    let rule = build_rule(p.rule)?;
    let opts = SubmitGridOrderOptions::new(p.symbol.clone(), p.settlement_currency.clone(), rule);
    let rule_json = serde_json::to_value(&opts).unwrap_or_default();
    // The whole rule the preview shows (bounds, grid count, order types) is
    // what the user approves, not only quantity and base price.
    let scope = scope
        .and("currency", &p.settlement_currency)
        .and_json("rule", &rule_json);
    // Two-step by design: nothing happens until the user (through the
    // client) or a quoted confirmation code approves it.
    let preview = serde_json::json!({
        "action": "grid_submit",
        "symbol": p.symbol,
        "settlement_currency": p.settlement_currency,
        "rule": rule_json,
    });
    if let Decision::Respond(r) = confirm.confirm(&scope, execute.as_deref(), preview).await? {
        return Ok(r);
    }
    let ctx = GridContext::new(mctx.create_config());
    let result = ctx.submit(opts).await.map_err(Error::longbridge)?;
    // Same envelope as the dry run so both outcomes validate against
    // `output::grid::GridSubmitResponse`, and `dry_run` alone tells them apart.
    tool_json(&serde_json::json!({
        "dry_run": false,
        "order_id": result.order_id,
    }))
}

/// The executed result of an action on an existing grid order, the same
/// envelope as its dry run (`dry_run` tells them apart); validates against
/// `output::grid::GridActionResult`.
fn action_result(order_id: &str, status: &str) -> Result<CallToolResult, McpError> {
    tool_json(&serde_json::json!({
        "dry_run": false,
        "order_id": order_id,
        "status": status,
    }))
}

pub async fn grid_replace(
    mctx: &crate::tools::McpContext,
    confirm: &Confirmer,
    p: GridReplaceParam,
) -> Result<CallToolResult, McpError> {
    let execute = p.execute.clone();
    let rule = build_rule(p.rule)?;
    let opts = ReplaceGridOrderOptions::new(p.order_id.clone(), rule);
    let rule_json = serde_json::to_value(&opts).unwrap_or_default();
    // The new rule is what the user approves: a code confirmed for one rule
    // must not apply another to the same grid order.
    let scope = dry_run::Scope::on_order("grid replace", &p.order_id).and_json("rule", &rule_json);
    // Two-step by design: nothing happens until the user (through the
    // client) or a quoted confirmation code approves it.
    let preview = serde_json::json!({
        "action": "grid_replace",
        "order_id": p.order_id,
        "rule": rule_json,
    });
    if let Decision::Respond(r) = confirm.confirm(&scope, execute.as_deref(), preview).await? {
        return Ok(r);
    }
    let ctx = GridContext::new(mctx.create_config());
    ctx.replace(opts).await.map_err(Error::longbridge)?;
    action_result(&p.order_id, "replaced")
}

pub async fn grid_cancel(
    mctx: &crate::tools::McpContext,
    confirm: &Confirmer,
    p: GridOrderIdParam,
) -> Result<CallToolResult, McpError> {
    let scope = dry_run::Scope::on_order("grid cancel", &p.order_id);
    // Two-step by design: nothing happens until the user (through the
    // client) or a quoted confirmation code approves it.
    let preview = serde_json::json!({
        "action": "grid_cancel",
        "order_id": p.order_id,
    });
    if let Decision::Respond(r) = confirm
        .confirm(&scope, p.execute.as_deref(), preview)
        .await?
    {
        return Ok(r);
    }
    let ctx = GridContext::new(mctx.create_config());
    ctx.cancel(p.order_id.clone())
        .await
        .map_err(Error::longbridge)?;
    action_result(&p.order_id, "cancelled")
}

pub async fn grid_suspend(
    mctx: &crate::tools::McpContext,
    confirm: &Confirmer,
    p: GridOrderIdParam,
) -> Result<CallToolResult, McpError> {
    let scope = dry_run::Scope::on_order("grid suspend", &p.order_id);
    // Two-step by design: nothing happens until the user (through the
    // client) or a quoted confirmation code approves it.
    let preview = serde_json::json!({
        "action": "grid_suspend",
        "order_id": p.order_id,
    });
    if let Decision::Respond(r) = confirm
        .confirm(&scope, p.execute.as_deref(), preview)
        .await?
    {
        return Ok(r);
    }
    let ctx = GridContext::new(mctx.create_config());
    ctx.suspend(p.order_id.clone())
        .await
        .map_err(Error::longbridge)?;
    action_result(&p.order_id, "suspended")
}

pub async fn grid_restart(
    mctx: &crate::tools::McpContext,
    confirm: &Confirmer,
    p: GridOrderIdParam,
) -> Result<CallToolResult, McpError> {
    let scope = dry_run::Scope::on_order("grid restart", &p.order_id);
    // Two-step by design: nothing happens until the user (through the
    // client) or a quoted confirmation code approves it.
    let preview = serde_json::json!({
        "action": "grid_restart",
        "order_id": p.order_id,
    });
    if let Decision::Respond(r) = confirm
        .confirm(&scope, p.execute.as_deref(), preview)
        .await?
    {
        return Ok(r);
    }
    let ctx = GridContext::new(mctx.create_config());
    ctx.restart(p.order_id.clone())
        .await
        .map_err(Error::longbridge)?;
    action_result(&p.order_id, "restarted")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(choices: &[(&str, i32)]) -> Vec<String> {
        choices
            .iter()
            .map(|(name, _)| (*name).to_string())
            .collect()
    }

    /// The published names are exactly the mapped ones, each maps to its SDK
    /// variant, and the integer codes earlier versions took still work.
    #[test]
    fn every_advertised_grid_code_maps_and_old_codes_still_work() {
        assert_eq!(names(TRIGGER_PRICE_TYPES), TRIGGER_PRICE_TYPE_VALUES);
        assert_eq!(names(TIME_IN_FORCES), TIME_IN_FORCE_VALUES);
        assert_eq!(names(LIMIT_EVENTS), LIMIT_EVENT_VALUES);

        let code = |field: &str, value: &str, choices: &[(&str, i32)]| {
            grid_code(field, Some(value), choices)
                .unwrap_or_else(|e| panic!("{field} {value} must map: {}", e.message))
                .expect("a present value must map to a code")
        };
        assert_eq!(
            TriggerPriceType::from(code("trigger_price_type", "spread", TRIGGER_PRICE_TYPES)),
            TriggerPriceType::Spread,
            "spread must map to the SDK's Spread"
        );
        assert_eq!(
            TriggerPriceType::from(code("trigger_price_type", "percent", TRIGGER_PRICE_TYPES)),
            TriggerPriceType::Percent,
            "percent must map to the SDK's Percent"
        );
        for (name, variant) in [
            ("Day", GridTimeInForce::Day),
            ("GTC", GridTimeInForce::GoodTilCanceled),
            ("GTD", GridTimeInForce::GoodTilDate),
        ] {
            assert_eq!(
                GridTimeInForce::from(code("time_in_force", name, TIME_IN_FORCES)),
                variant,
                "time_in_force {name} must map to its SDK variant"
            );
        }
        for (name, variant) in [
            ("ignore", GridLimitEvent::Ignore),
            ("close_at_last", GridLimitEvent::CloseAtLast),
        ] {
            assert_eq!(
                GridLimitEvent::from(code("upper_limit_event", name, LIMIT_EVENTS)),
                variant,
                "limit event {name} must map to its SDK variant"
            );
        }

        // Old integer codes (as numbers or numeric strings) and other cases.
        let rule: GridRuleParam = serde_json::from_value(serde_json::json!({
            "trigger_price_type": 2,
            "time_in_force": "6",
            "upper_limit_event": 1,
            "lower_limit_event": "CLOSE_AT_LAST",
        }))
        .expect("integer codes must still deserialize");
        let rule = build_rule(rule).expect("integer codes must still be accepted");
        assert_eq!(rule.trigger_price_type, Some(TriggerPriceType::Percent));
        assert_eq!(rule.time_in_force, Some(GridTimeInForce::GoodTilDate));
        assert_eq!(rule.upper_limit_event, Some(GridLimitEvent::Ignore));
        assert_eq!(rule.lower_limit_event, Some(GridLimitEvent::CloseAtLast));

        let unknown = grid_code("time_in_force", Some("3"), TIME_IN_FORCES)
            .expect_err("an unlisted code must be rejected");
        assert!(
            unknown.message.contains("Day, GTC, GTD"),
            "the error must list the names: {}",
            unknown.message
        );
    }

    #[test]
    fn grid_context_type_is_reachable() {
        // Compile-time proof the PR-branch SDK exposes the grid module.
        fn _assert(_: fn(std::sync::Arc<longbridge::Config>) -> longbridge::grid::GridContext) {}
        _assert(longbridge::grid::GridContext::new);
    }
}
