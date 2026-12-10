//! Reward-center read tools: the user's activity reward records, coupon
//! cards, and the orders a coupon was applied to.
//!
//! All three read through the SDK's typed `AssetContext`. The SDK's `Coupon`
//! does not model the server's undocumented `fund_interest` object (always
//! null in the replies seen so far), so `coupons` no longer lists it.

use longbridge::asset::{
    Coupon, CouponOrder, CouponOrderType, CouponsResponse, GetCouponsOptions,
    GetRewardRecordsOptions, RewardDetailKind, RewardRecord, RewardType,
};
use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use rmcp::schemars::JsonSchema;
use rmcp::serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::serialize::{convert_unix_paths, drop_keys, strip_empty_strings, strip_nulls};
use crate::tools::support::account::{
    self, decimal_number, decimal_text, hk_time, sdk_call, sdk_call_paced,
};
use crate::tools::support::http_client::value_result_hong_kong;

/// Reward-center `status` codes (from the app's reward page).
const REWARD_STATUS: &[(i64, &str)] = &[
    (0, "upcoming"),
    (1, "cancelled"),
    (2, "exited_activity"),
    (8, "unclaimed"),
    (10, "issuing"),
    (12, "issued"),
    (13, "failed"),
    (16, "exchanged"),
    (17, "expired"),
    (18, "refunded"),
];

/// Reward-center `deliver_status` codes: what happened after `issued`.
const DELIVER_STATUS: &[(i64, &str)] = &[
    (0, "not_activated"),
    (1, "activated_or_shipping"),
    (2, "consumed"),
    (5, "e_voucher_activating"),
    (6, "e_voucher_expired_before_activation"),
    (7, "e_voucher_invalid"),
    (8, "address_missing"),
    (9, "address_filled"),
    (10, "shipping"),
    (11, "address_filled"),
];

/// Reward-center `reward_type` codes, which the `kind` filter maps onto.
const REWARD_TYPES: &[(i64, &str)] = &[(0, "cash"), (1, "gift"), (2, "coupon"), (3, "task")];

/// Coupon `card_status` codes (from the app's coupon list).
const CARD_STATUS: &[(i64, &str)] = &[
    (0, "unused"),
    (1, "used"),
    (2, "expired"),
    // LOCKED in the app's code, shown as 兑换中 (being redeemed).
    (3, "redeeming"),
    (4, "in_use"),
    (5, "processing"),
];

/// Longest `description` kept for a coupon when its terms are not requested.
const SHORT_DESCRIPTION_CHARS: usize = 200;

/// Most upstream pages read when filtering rewards by date.
const MAX_REWARD_PAGES: u32 = 6;

/// Prize `prize_type` codes the app distinguishes: only physical goods have
/// a shipping address and the address/shipping deliver states.
const PRIZE_TYPES: &[(i64, &str)] = &[(0, "physical")];

/// Commission-card `bz_types`: the instruments the card applies to.
const TARGET_TYPES: &[(i64, &str)] = &[
    (0, "stocks"),
    (1, "options"),
    (2, "warrants"),
    (3, "ETF"),
    (4, "LOF"),
];

/// Name for an integer code, or `None` for an unknown code.
fn code_name(value: Option<&Value>, names: &[(i64, &'static str)]) -> Option<&'static str> {
    let code = value?.as_i64()?;
    names
        .iter()
        .find_map(|(c, name)| (*c == code).then_some(*name))
}

/// Coupon-card fields that only style the app's card list.
const CARD_UI_KEYS: &[&str] = &[
    "cover",
    "background",
    "short_background",
    "style",
    "new_flag",
    "invisible",
    "member_id",
];

/// Coupon-card fields that are unix seconds.
const CARD_TIME_PATHS: &[&str] = &[
    "cards.*.start_time",
    "cards.*.end_time",
    "cards.*.activate_time",
    "cards.*.quote.current_end_time",
    "cards.*.commission.commission_expired_time",
];

/// Card-level fields that duplicate the typed sub-object (`commission{…}`,
/// `quote{…}`); upstream marks them deprecated.
const CARD_DEPRECATED_KEYS: &[&str] = &[
    "receive_duration",
    "quote_duration",
    "markets",
    "rebate_rate",
    "bz_types",
    "commission_balance",
    "commission_duration",
];

/// Card fields (at any depth) upstream fills with `"0"` when unset.
const CARD_ZERO_UNSET: &[&str] = &[
    "activate_time",
    "commission_expired_time",
    "current_end_time",
    "settled_store_id",
];

/// Remove `"0"` / `0` placeholders under `keys` at any depth.
fn drop_zero_placeholders(value: &mut Value, keys: &[&str]) {
    match value {
        Value::Object(map) => {
            map.retain(|k, v| {
                !(keys.contains(&k.as_str()) && (v.as_i64() == Some(0) || v.as_str() == Some("0")))
            });
            map.values_mut()
                .for_each(|v| drop_zero_placeholders(v, keys));
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|v| drop_zero_placeholders(v, keys)),
        _ => {}
    }
}

/// Clean one coupon card: drop deprecated duplicates and `"0"` placeholders,
/// and replace a never-expiring card's far-future `end_time` (left as raw
/// unix seconds because it is past 2100) with `no_expiry: true`.
fn shape_coupon(card: &mut Value, with_terms: bool) {
    if !with_terms && let Some(obj) = card.as_object_mut() {
        obj.remove("detail");
        if let Some(Value::String(text)) = obj.get_mut("description")
            && text.chars().count() > SHORT_DESCRIPTION_CHARS
        {
            let short: String = text.chars().take(SHORT_DESCRIPTION_CHARS).collect();
            *text = format!("{short}…");
        }
    }
    let Some(obj) = card.as_object_mut() else {
        return;
    };
    for key in CARD_DEPRECATED_KEYS {
        obj.remove(*key);
    }
    // A converted end_time is an RFC3339 string. One left as raw seconds is
    // either unset (0) or past 2100 (a card that never expires).
    let raw_end = match obj.get("end_time") {
        Some(Value::String(t)) if t.chars().all(|c| c.is_ascii_digit()) => t.parse::<i64>().ok(),
        Some(Value::Number(n)) => n.as_i64(),
        _ => None,
    };
    if let Some(raw) = raw_end {
        obj.remove("end_time");
        match raw {
            // Milliseconds: convert when it lands on a real date.
            ms if ms > 1_000_000_000_000 => {
                let seconds = ms / 1000;
                if (946_684_800..4_102_444_800).contains(&seconds) {
                    let end = crate::serialize::timestamp_to_rfc3339(seconds);
                    obj.insert("end_time".into(), Value::String(end));
                }
            }
            // Seconds past 2100: a card that never expires.
            seconds if seconds > 4_102_444_800 => {
                obj.insert("no_expiry".into(), Value::Bool(true));
            }
            // 0 or an odd value: unset.
            _ => {}
        }
    }
    drop_zero_placeholders(card, CARD_ZERO_UNSET);
    if let Some(obj) = card.as_object_mut()
        && let Some(name) = code_name(obj.get("card_status"), CARD_STATUS)
    {
        obj.insert("card_status_label".into(), Value::String(name.to_string()));
    }
    // Name the instruments a commission card applies to. (IPO cards reuse
    // `bz_types` with other meanings, so only `commission` is labelled.)
    if let Some(commission) = card.get_mut("commission").and_then(Value::as_object_mut) {
        let targets: Vec<Value> = commission
            .get("bz_types")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|t| code_name(Some(t), TARGET_TYPES))
            .map(|name| Value::String(name.to_string()))
            .collect();
        if !targets.is_empty() {
            commission.insert("targets".into(), Value::Array(targets));
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RewardRecordsParam {
    /// Reward type filter. Omit for all types.
    #[schemars(extend("enum" = KIND_VALUES))]
    pub kind: Option<String>,
    /// Issued on or after this date (yyyy-mm-dd or RFC3339); with start_time/end_time the tool pages through the history itself
    #[serde(alias = "start")]
    pub start_time: Option<String>,
    /// Issued on or before this date (yyyy-mm-dd or RFC3339)
    #[serde(alias = "end")]
    pub end_time: Option<String>,
    /// Page number (default: 1; ignored when start_time or end_time is given)
    pub page: Option<u32>,
    /// Page size (default: 20, max 50)
    #[schemars(range(min = 1, max = 50))]
    #[serde(alias = "size")]
    pub page_size: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CouponsParam {
    /// Validity filter: `valid` is every card not yet expired (unused, in use
    /// or used).
    #[schemars(extend("enum" = COUPON_STATUS_VALUES, "default" = "valid"))]
    pub status: Option<String>,
    /// Card type filter, e.g. "commission", "platform_fee_deduct", "stock", "quote", "cash" (default: all)
    pub card_type: Option<String>,
    /// Include each card's full terms of use (`description`, `detail`); default false returns a short description only
    pub with_terms: Option<bool>,
    /// Page number (default: 1)
    pub page: Option<u32>,
    /// Page size (default: 20, max 50)
    #[schemars(range(min = 1, max = 50))]
    #[serde(alias = "size")]
    pub page_size: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CouponOrdersParam {
    /// Coupon card id, from `coupons` (`cards[].card_id`)
    pub card_id: String,
}

/// Flatten one reward record into `{reward_type, reward_type_label, …the
/// fields of its detail object}`. The SDK reads the first of the `cash` /
/// `card` / `prize` detail objects (upstream sends the unused ones as null)
/// and models only the allowlisted fields: prize rewards also carry
/// redemption secrets (`coupon_secret`) and the shipping contact
/// (`express_info`, `addresses`), which must never reach a model.
fn shape_reward(record: &RewardRecord) -> Option<Value> {
    let has_detail = record.detail_kind != RewardDetailKind::None;
    // A record with neither a known detail object nor a type has nothing to
    // show. One without a detail object (e.g. task coins) keeps its type, so
    // it is not silently lost.
    if !has_detail && record.reward_type_raw.is_none() {
        return None;
    }
    // Name the type after upstream's code; without a known code, after the
    // detail object, in the same words as the `kind` filter.
    let type_label =
        account::code_name(record.reward_type_raw, REWARD_TYPES).or(match record.detail_kind {
            RewardDetailKind::Cash => Some("cash"),
            RewardDetailKind::Card => Some("coupon"),
            RewardDetailKind::Prize => Some("gift"),
            RewardDetailKind::None => None,
        });
    let mut row = json!({
        "reward_type": account::code(record.reward_type_raw),
        "reward_type_label": type_label,
    });
    if has_detail && let Some(obj) = row.as_object_mut() {
        // Delivery states follow an issued (12) prize; elsewhere a 0 means
        // nothing.
        let issued_prize =
            record.detail_kind == RewardDetailKind::Prize && record.status_raw == Some(12);
        let detail = json!({
            "record_id": record.record_id,
            "activity_title": record.activity_title,
            "title": record.title,
            "description": record.description,
            "card_type": record.card_type,
            "card_status": account::code(record.card_status_raw),
            "prize_type": record.prize_type,
            "prize_type_label": account::code_name(record.prize_type, PRIZE_TYPES),
            // A JSON number upstream (a double), unlike the account amounts.
            "amount": decimal_number(record.amount),
            "currency": record.currency,
            "status": account::code(record.status_raw),
            "status_label": account::code_name(record.status_raw, REWARD_STATUS),
            "deliver_status": account::code(record.deliver_status_raw),
            "deliver_status_label": if issued_prize {
                account::code_name(record.deliver_status_raw, DELIVER_STATUS)
            } else {
                None
            },
            "exit_status": record.exit_status,
            "send_time": hk_time(record.send_time),
            "start_time": hk_time(record.start_time),
            "end_time": hk_time(record.end_time),
            "effective_time": hk_time(record.effective_time),
            "receive_deadline": hk_time(record.receive_deadline),
        });
        if let Value::Object(detail) = detail {
            obj.extend(detail);
        }
    }
    Some(row)
}

/// The `kind` values `reward_type_code` maps. `prize` and `card` are
/// accepted aliases of `gift` and `coupon`.
pub const KIND_VALUES: &[&str] = &["cash", "coupon", "gift", "task"];

/// The `status` values `expired_requested` maps.
pub const COUPON_STATUS_VALUES: &[&str] = &["valid", "expired"];

/// Map the `kind` parameter to the reward type filter.
fn reward_type_code(kind: Option<&str>) -> Result<Option<RewardType>, McpError> {
    match kind.map(|k| k.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") | Some("all") => Ok(None),
        Some("cash") => Ok(Some(RewardType::Cash)),
        Some("gift") | Some("prize") => Ok(Some(RewardType::Gift)),
        Some("coupon") | Some("card") => Ok(Some(RewardType::Coupon)),
        Some("task") => Ok(Some(RewardType::Task)),
        Some(other) => Err(McpError::invalid_params(
            format!("invalid kind '{other}': expected cash, gift, coupon or task"),
            None,
        )),
    }
}

/// Whether a reward's send time falls inside `[start, end]`. A record
/// without a send time is kept: it has not been issued yet.
fn in_range(
    sent: Option<OffsetDateTime>,
    start: Option<&OffsetDateTime>,
    end: Option<&OffsetDateTime>,
) -> bool {
    let Some(sent) = sent else {
        return true;
    };
    start.is_none_or(|s| sent >= *s) && end.is_none_or(|e| sent <= *e)
}

/// List the user's activity reward records, newest first.
pub async fn reward_records(
    mctx: &crate::tools::McpContext,
    p: RewardRecordsParam,
) -> Result<CallToolResult, McpError> {
    use crate::tools::support::parse;

    let ctx = mctx.create_asset_context();
    let reward_type = reward_type_code(p.kind.as_deref())?;
    let start = p
        .start_time
        .as_deref()
        .map(parse::parse_rfc3339_hong_kong)
        .transpose()?;
    let end = p
        .end_time
        .as_deref()
        .map(parse::parse_rfc3339_end_hong_kong)
        .transpose()?;
    let dated = start.is_some() || end.is_some();
    let (first_page, page_size) = if dated {
        (1, 50)
    } else {
        (
            p.page.unwrap_or(1).max(1),
            p.page_size.unwrap_or(20).clamp(1, 50),
        )
    };
    let page_size_i32 = i32::try_from(page_size).unwrap_or(50);

    let mut rewards = Vec::new();
    let mut total = Value::Null;
    // Dated search only: whether every record that could fall in the range was
    // read. False when the page cap or a failed page cut the search short.
    let mut searched_all = true;
    let mut page = first_page;
    loop {
        let mut options = GetRewardRecordsOptions::new()
            .page(i32::try_from(page).unwrap_or(i32::MAX))
            .page_size(page_size_i32);
        if let Some(t) = reward_type {
            options = options.reward_type(t);
        }
        let resp = match sdk_call_paced(|| ctx.reward_records(options.clone())).await {
            Ok(resp) => resp,
            // A later page failed (e.g. still rate-limited): keep what was
            // read and say the search is incomplete.
            Err(_) if dated && page > first_page => {
                searched_all = false;
                break;
            }
            Err(err) => return Err(err),
        };
        // An int64 upstream, which the gateway sends as a string.
        total = Value::String(resp.total.to_string());
        let fetched = resp.list.len();
        if !dated {
            rewards = resp.list.iter().filter_map(shape_reward).collect();
            break;
        }
        // Newest first: once a page ends before `start`, older pages cannot match.
        let past_start = resp
            .list
            .iter()
            .rev()
            .find(|record| shape_reward(record).is_some())
            .is_some_and(|last| start.is_some() && !in_range(last.send_time, start.as_ref(), None));
        rewards.extend(
            resp.list
                .iter()
                .filter(|record| in_range(record.send_time, start.as_ref(), end.as_ref()))
                .filter_map(shape_reward),
        );
        if past_start || fetched < 50 {
            break;
        }
        if page >= MAX_REWARD_PAGES {
            searched_all = false;
            break;
        }
        page += 1;
    }
    // With a date range, `total` (all records of this type) would contradict
    // the filtered list: report what matched and whether the search finished.
    let mut value = if dated {
        json!({ "rewards": rewards, "searched_all": searched_all })
    } else {
        json!({ "rewards": rewards, "total": total })
    };
    strip_empty_strings(&mut value);
    strip_nulls(&mut value);
    value_result_hong_kong(value)
}

/// Whether the `status` parameter asks for expired coupons.
fn expired_requested(status: Option<&str>) -> Result<bool, McpError> {
    match status.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") | Some("valid") => Ok(false),
        Some("expired") => Ok(true),
        Some(other) => Err(McpError::invalid_params(
            format!("invalid status '{other}': expected \"valid\" or \"expired\""),
            None,
        )),
    }
}

/// Put each typed code back to the server's number: an SDK `x` with an
/// `x_raw` companion takes the raw value (dropped when the server sent none),
/// and the companion goes. The tool's output kept the server's codes.
fn restore_raw_codes(value: &mut Value) {
    match value {
        Value::Object(map) => {
            let raw_keys: Vec<String> = map
                .keys()
                .filter(|k| k.ends_with("_raw"))
                .cloned()
                .collect();
            for raw_key in raw_keys {
                let base = raw_key.trim_end_matches("_raw").to_string();
                match map.remove(&raw_key) {
                    Some(Value::Null) | None => {
                        map.remove(&base);
                    }
                    Some(raw) => {
                        map.insert(base, raw);
                    }
                }
            }
            map.values_mut().for_each(restore_raw_codes);
        }
        Value::Array(items) => items.iter_mut().for_each(restore_raw_codes),
        _ => {}
    }
}

/// One coupon as the tool lists it, before the shared card shaping: the
/// SDK's typed coupon with the server's codes, `no_expiry` only when set, and
/// the account channel the request was made for.
fn coupon_value(coupon: &Coupon, channel: &str) -> Value {
    let mut value = serde_json::to_value(coupon).unwrap_or(Value::Null);
    restore_raw_codes(&mut value);
    // The SDK names the stock coupon's fallback `type` `fallback_type`.
    if let Some(fallback) = value
        .pointer_mut("/stock/fallback")
        .and_then(Value::as_object_mut)
        && let Some(kind) = fallback.remove("fallback_type")
    {
        fallback.insert("type".into(), kind);
    }
    if let Some(card) = value.as_object_mut() {
        if card.get("no_expiry") == Some(&Value::Bool(false)) {
            card.remove("no_expiry");
        }
        card.insert("account_channel".into(), Value::String(channel.to_string()));
    }
    value
}

/// The `coupons` output for one page of the coupon list. The app splits the
/// list into pinned top / main / bottom sections; a support answer needs them
/// as one list. The pinned sections come back on every page, so they are
/// merged on the first page only.
fn coupons_value(
    resp: &CouponsResponse,
    first_page: bool,
    with_terms: bool,
    channel: &str,
) -> Value {
    let sections: Vec<&Vec<Coupon>> = if first_page {
        vec![&resp.top_list, &resp.list, &resp.bottom_list]
    } else {
        vec![&resp.list]
    };
    let cards: Vec<Value> = sections
        .into_iter()
        .flatten()
        .map(|coupon| coupon_value(coupon, channel))
        .collect();
    let mut value = json!({
        "cards": cards,
        "total": resp.total.to_string(),
        "expired_count": resp.expired_count.to_string(),
    });
    drop_keys(&mut value, CARD_UI_KEYS);
    convert_unix_paths(&mut value, CARD_TIME_PATHS);
    if let Some(cards) = value.get_mut("cards").and_then(Value::as_array_mut) {
        cards
            .iter_mut()
            .for_each(|card| shape_coupon(card, with_terms));
    }
    strip_empty_strings(&mut value);
    strip_nulls(&mut value);
    value
}

/// List the user's coupon cards.
pub async fn coupons(
    mctx: &crate::tools::McpContext,
    p: CouponsParam,
) -> Result<CallToolResult, McpError> {
    let expired = expired_requested(p.status.as_deref())?;
    let page = p.page.unwrap_or(1).max(1);
    let mut options = GetCouponsOptions::new()
        .page(page as i32)
        .page_size(p.page_size.unwrap_or(20).clamp(1, 50) as i32)
        .expired(expired);
    if let Some(t) = p
        .card_type
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        options = options.card_type(t);
    }
    let resp = sdk_call(mctx.create_asset_context().coupons(options)).await?;
    let value = coupons_value(
        &resp,
        page <= 1,
        p.with_terms.unwrap_or(false),
        &mctx.account_channel(),
    );
    value_result_hong_kong(value)
}

/// Whether `id` has the shape of a coupon card id (32 hex characters).
fn is_coupon_id(id: &str) -> bool {
    id.len() == 32 && id.chars().all(|c| c.is_ascii_hexdigit())
}

/// List the orders a coupon card was applied to: `locked` (in progress) and
/// `settled` (rebate settled).
pub async fn coupon_orders(
    mctx: &crate::tools::McpContext,
    p: CouponOrdersParam,
) -> Result<CallToolResult, McpError> {
    let card_id = p.card_id.trim();
    if !is_coupon_id(card_id) {
        let hint = if !card_id.is_empty() && card_id.chars().all(|c| c.is_ascii_digit()) {
            " — this looks like a bank card id from bank_cards"
        } else {
            ""
        };
        return Err(McpError::invalid_params(
            format!(
                "invalid card_id '{card_id}': expected the 32-character coupon id from coupons (cards[].card_id){hint}"
            ),
            None,
        ));
    }
    let ctx = mctx.create_asset_context();
    // Sequential on purpose: the gateway rate-limits this route per member
    // tightly, and two concurrent calls draw 429s.
    let locked = sdk_call_paced(|| ctx.coupon_orders(card_id, CouponOrderType::Locked)).await?;
    let settled = sdk_call_paced(|| ctx.coupon_orders(card_id, CouponOrderType::Settled)).await?;
    let mut value = json!({
        "card_id": card_id,
        "locked": locked.iter().map(shape_coupon_order).collect::<Vec<_>>(),
        "settled": settled.iter().map(shape_coupon_order).collect::<Vec<_>>(),
    });
    strip_empty_strings(&mut value);
    strip_nulls(&mut value);
    value_result_hong_kong(value)
}

/// One order a coupon was applied to; the decimals as the text upstream
/// sends.
fn shape_coupon_order(order: &CouponOrder) -> Value {
    json!({
        "order_id": order.order_id,
        "state": order.state,
        "state_val": order.state_val,
        "executed_price": decimal_text(order.executed_price),
        "executed_quantity": decimal_text(order.executed_quantity),
        "currency": order.currency,
        "settlement_currency": order.settlement_currency,
        "rebate": decimal_text(order.rebate),
        "rebate_dt": order.rebate_dt,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shape one upstream reward item, decoded as the SDK decodes it.
    fn shape(item: Value) -> Option<Value> {
        let record: RewardRecord =
            serde_json::from_value(item).expect("fixture decodes into a RewardRecord");
        let mut row = shape_reward(&record)?;
        strip_empty_strings(&mut row);
        strip_nulls(&mut row);
        Some(row)
    }

    #[test]
    fn shape_reward_drops_secrets() {
        let item = json!({
            "reward_type": 1,
            "prize": {
                "activity_title": "Open account",
                "title": "Coffee",
                "status": 2,
                "send_time": 1_790_000_000,
                "coupon_secret": {"secret": "ABC-123"},
                "express_info": {"phone": "12345678"},
                "addresses": [{"detail": "somewhere"}]
            }
        });
        let row = shape(item).expect("a prize item must shape");
        assert!(
            row.get("kind").is_none(),
            "no output kind: it clashed with the filter"
        );
        assert_eq!(row["reward_type"], 1, "reward_type carried over");
        assert!(
            row.get("coupon_secret").is_none(),
            "secrets must be dropped"
        );
        assert!(row.get("express_info").is_none(), "contact must be dropped");
        assert!(row.get("addresses").is_none(), "addresses must be dropped");
        assert!(
            row["send_time"]
                .as_str()
                .is_some_and(|t| t.starts_with("2026-")),
            "send_time must be RFC3339"
        );
    }

    #[test]
    fn shape_reward_labels_type_like_the_filter() {
        let row = shape(json!({"card": {"title": "t"}})).expect("shapes");
        assert_eq!(
            row["reward_type_label"], "coupon",
            "card detail reads as coupon"
        );
        let row = shape(json!({"reward_type": 1, "prize": {}})).expect("shapes");
        assert_eq!(row["reward_type_label"], "gift", "code wins");
    }

    #[test]
    fn deliver_label_only_for_issued_prizes() {
        let cash = shape(json!({"cash": {"status": 12, "deliver_status": 0}})).expect("shapes");
        assert!(
            cash.get("deliver_status_label").is_none(),
            "cash has no delivery"
        );
        let pending = shape(json!({"prize": {"status": 0, "deliver_status": 0}})).expect("shapes");
        assert!(
            pending.get("deliver_status_label").is_none(),
            "not issued yet"
        );
    }

    #[test]
    fn coupon_end_time_in_milliseconds_is_a_date() {
        let mut card = json!({"end_time": 1_798_732_800_000_i64});
        shape_coupon(&mut card, false);
        assert!(
            card.get("no_expiry").is_none(),
            "milliseconds are not forever"
        );
        assert!(
            card["end_time"].is_string(),
            "milliseconds converted to a date"
        );
    }

    #[test]
    fn reward_send_time_zero_is_dropped() {
        let row = shape(json!({"reward_type": 0, "cash": {"send_time": "0"}})).expect("shapes");
        assert!(
            row.get("send_time").is_none(),
            "placeholder send_time dropped"
        );
    }

    #[test]
    fn coupon_end_time_zero_is_unset_not_forever() {
        let mut card = json!({"end_time": "0"});
        shape_coupon(&mut card, false);
        assert!(card.get("no_expiry").is_none(), "0 is unset");
        assert!(card.get("end_time").is_none(), "placeholder removed");
        let mut forever = json!({"end_time": 8_061_747_303_i64});
        shape_coupon(&mut forever, false);
        assert_eq!(forever["no_expiry"], true, "numeric far future is forever");
    }

    #[test]
    fn shape_reward_labels_status() {
        let item = json!({"reward_type": 0, "cash": {"status": 12, "amount": 38}});
        let row = shape(item).expect("a cash item must shape");
        assert_eq!(row["status_label"], "issued", "12 is issued");
        let item = json!({"reward_type": 1, "prize": {"status": 12, "deliver_status": 8, "prize_type": 0}});
        let row = shape(item).expect("a prize item must shape");
        assert_eq!(
            row["deliver_status_label"], "address_missing",
            "deliver label"
        );
        assert_eq!(row["prize_type_label"], "physical", "physical prize");
        let unknown = shape(json!({"cash": {"status": 99}})).expect("shapes");
        assert!(
            unknown.get("status_label").is_none(),
            "unknown code has no label"
        );
    }

    #[test]
    fn shape_reward_skips_null_detail_objects() {
        // Shape of a real coupon reward: the unused details come back as null.
        let item = json!({
            "reward_type": 2,
            "cash": null,
            "prize": null,
            "card": {"activity_title": "Open account", "title": "HKD 100 fee card",
                "card_type": "platform_fee_deduct", "amount": 100, "status": 12},
        });
        let row = shape(item).expect("a coupon item must shape");
        assert_eq!(row["activity_title"], "Open account", "card fields read");
        assert_eq!(row["card_type"], "platform_fee_deduct", "card fields read");
        assert_eq!(row["reward_type_label"], "coupon", "type labelled");
    }

    #[test]
    fn shape_reward_skips_unknown_items() {
        let task = shape(json!({"reward_type": 3})).expect("typed record kept");
        assert_eq!(task["reward_type_label"], "task", "type labelled");
        assert!(shape(json!({"other": 1})).is_none(), "nothing to show");
    }

    #[test]
    fn shape_coupon_cleans_real_card() {
        // Shape of a real production lifetime commission card, 2026-11-25.
        let mut value = json!({"cards": [{
            "card_id": "bd6b", "card_type": "commission", "start_time": 1_750_313_704,
            "end_time": "8061747303", "card_status": 4, "activate_time": "0",
            "commission": {"markets": ["US"], "bz_types": [0, 2, 3], "commission_expired_time": "0"},
            "markets": ["US"], "rebate_rate": "1", "quote_duration": "0",
            "available_trade_session": "夜盘、盘中+盘前盘后",
        }]});
        convert_unix_paths(&mut value, CARD_TIME_PATHS);
        shape_coupon(&mut value["cards"][0], false);
        let card = &value["cards"][0];
        assert_eq!(
            card["no_expiry"], true,
            "far-future end_time becomes no_expiry"
        );
        assert!(card.get("end_time").is_none(), "raw end_time removed");
        assert!(
            card.get("markets").is_none(),
            "deprecated duplicate removed"
        );
        assert!(
            card.get("activate_time").is_none(),
            "zero placeholder removed"
        );
        assert!(
            card["commission"].get("commission_expired_time").is_none(),
            "nested zero placeholder removed"
        );
        assert_eq!(
            card["commission"]["markets"],
            json!(["US"]),
            "typed markets kept"
        );
        assert!(card["start_time"].is_string(), "start_time converted");
        assert_eq!(
            card["available_trade_session"], "夜盘、盘中+盘前盘后",
            "session kept"
        );
    }

    #[test]
    fn shape_coupon_labels_and_trims_terms() {
        let long = "x".repeat(300);
        let mut card = json!({"card_status": 3, "description": long, "detail": "terms"});
        shape_coupon(&mut card, false);
        assert_eq!(
            card["card_status_label"], "redeeming",
            "3 reads as redeeming"
        );
        assert!(card.get("detail").is_none(), "detail dropped by default");
        assert_eq!(
            card["description"].as_str().map(|d| d.chars().count()),
            Some(SHORT_DESCRIPTION_CHARS + 1),
            "description shortened"
        );
        let mut full = json!({"description": "x".repeat(300), "detail": "terms"});
        shape_coupon(&mut full, true);
        assert_eq!(full["detail"], "terms", "with_terms keeps detail");
    }

    #[test]
    fn reward_type_code_maps_kinds() {
        assert_eq!(
            reward_type_code(Some("coupon")).ok(),
            Some(Some(RewardType::Coupon)),
            "coupon"
        );
        assert_eq!(reward_type_code(None).ok(), Some(None), "all");
        assert!(reward_type_code(Some("stock")).is_err(), "unknown kind");
    }

    #[test]
    fn in_range_uses_send_time() {
        use crate::tools::support::parse::{parse_rfc3339, parse_rfc3339_end};
        let start = parse_rfc3339("2026-08-01").expect("date");
        let end = parse_rfc3339_end("2026-08-31").expect("date");
        let inside = parse_rfc3339("2026-08-05T08:18:16Z").expect("time");
        let before = parse_rfc3339("2026-07-07T14:37:25Z").expect("time");
        assert!(in_range(Some(inside), Some(&start), Some(&end)), "inside");
        assert!(
            !in_range(Some(before), Some(&start), Some(&end)),
            "before start"
        );
        assert!(in_range(None, Some(&start), None), "unsent kept");
    }

    #[test]
    fn coupon_id_shape() {
        assert!(
            is_coupon_id("bd6b40914cd411f08becae6ae6fae931"),
            "real coupon id"
        );
        assert!(!is_coupon_id("493082"), "bank card id");
    }

    #[test]
    fn every_advertised_kind_and_status_maps() {
        for kind in KIND_VALUES {
            assert!(
                reward_type_code(Some(kind)).is_ok_and(|t| t.is_some()),
                "advertised kind {kind} must map to a reward type"
            );
        }
        for status in COUPON_STATUS_VALUES {
            assert!(
                expired_requested(Some(status)).is_ok(),
                "advertised status {status} must parse"
            );
        }
    }

    #[test]
    fn expired_requested_maps_and_rejects() {
        assert_eq!(
            expired_requested(None).ok(),
            Some(false),
            "default is valid"
        );
        assert_eq!(
            expired_requested(Some("Expired")).ok(),
            Some(true),
            "case-insensitive"
        );
        assert!(
            expired_requested(Some("used")).is_err(),
            "unsupported filter"
        );
    }
}

#[cfg(test)]
mod golden_tests {
    //! The output of the SDK-backed reward tools for a full upstream reply,
    //! against the output the raw gateway path produced for the same reply
    //! before the tools moved to the SDK (`*.expected.json`, generated by that
    //! code). Key order is not compared: it followed upstream's field order.

    use longbridge::asset::RewardRecordsResponse;

    use super::*;
    use crate::tools::support::http_client::localize_hong_kong;
    use crate::tools::support::parse::{parse_rfc3339_end_hong_kong, parse_rfc3339_hong_kong};

    fn fixture(name: &str) -> Value {
        let path = format!(
            "{}/src/tools/fixtures/account/{name}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let text = std::fs::read_to_string(&path).expect("fixture file exists");
        serde_json::from_str(&text).expect("fixture is JSON")
    }

    fn rendered(mut value: Value) -> Value {
        strip_empty_strings(&mut value);
        strip_nulls(&mut value);
        localize_hong_kong(&mut value);
        value
    }

    fn rewards() -> RewardRecordsResponse {
        serde_json::from_value(fixture("reward_records")).expect("rewards decode")
    }

    #[test]
    fn reward_records_match_the_raw_path() {
        let resp = rewards();
        let rows: Vec<Value> = resp.list.iter().filter_map(shape_reward).collect();
        let value = json!({ "rewards": rows, "total": resp.total.to_string() });
        assert_eq!(rendered(value), fixture("reward_records.expected"));
    }

    #[test]
    fn dated_reward_records_match_the_raw_path() {
        let start = parse_rfc3339_hong_kong("2026-11-27").expect("date");
        let end = parse_rfc3339_end_hong_kong("2026-12-31").expect("date");
        let rows: Vec<Value> = rewards()
            .list
            .iter()
            .filter(|record| in_range(record.send_time, Some(&start), Some(&end)))
            .filter_map(shape_reward)
            .collect();
        let value = json!({ "rewards": rows, "searched_all": true });
        assert_eq!(rendered(value), fixture("reward_records_dated.expected"));
    }

    /// `coupons` cannot match the raw path byte for byte: that path passed
    /// upstream's mixed wire formats through, and the SDK normalizes them.
    /// `coupons.expected.json` is the SDK path's output, checked against the
    /// raw path's for the same reply; the differences are all of these kinds:
    /// int64 strings come out as numbers (`"500"` → `500`) and decimals as
    /// text (`12.5` → `"12.5"`); enum names as the server's codes
    /// (`"HkStockWarrant"` → `2`, so commission `targets` now names every
    /// type); `"0"` placeholder times are omitted; and a term the server left
    /// out comes back as the SDK's default.
    #[test]
    fn coupons_match_the_reviewed_output() {
        let resp: CouponsResponse =
            serde_json::from_value(fixture("coupons")).expect("coupons decode");
        let mut value = coupons_value(&resp, true, false, "lb");
        localize_hong_kong(&mut value);
        assert_eq!(value, fixture("coupons.expected"));
    }

    /// Later pages repeat the pinned sections; only the first page keeps
    /// them.
    #[test]
    fn coupons_later_pages_skip_pinned_sections() {
        let resp: CouponsResponse =
            serde_json::from_value(fixture("coupons")).expect("coupons decode");
        let value = coupons_value(&resp, false, false, "lb");
        assert_eq!(
            value["cards"].as_array().map(Vec::len),
            Some(resp.list.len())
        );
    }

    #[test]
    fn coupon_orders_match_the_raw_path() {
        let orders: Vec<CouponOrder> =
            serde_json::from_value(fixture("coupon_orders")["orders"].clone()).expect("decode");
        let value = json!({
            "card_id": "bd6b40914cd411f08becae6ae6fae931",
            "locked": orders.iter().map(shape_coupon_order).collect::<Vec<_>>(),
            "settled": Vec::<Value>::new(),
        });
        assert_eq!(rendered(value), fixture("coupon_orders.expected"));
    }
}
