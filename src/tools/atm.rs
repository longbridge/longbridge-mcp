//! Money-movement read tools: bank cards and their eDDA authorizations,
//! deposits, withdrawals, and stock transfers in and out of the account.
//!
//! Most of them read through the SDK's typed `AssetContext`. Two stay on the
//! raw gateway path because their output carries fields the SDK does not
//! model yet: `bank_cards` (`bind_fail_reason`) and `stock_transfers_in`
//! (`agree_at` / `refuse_at` / `cancel_at`, which `days_in_process` also
//! reads).

use longbridge::asset::{
    BankCard, BankCardAuthorization, Deposit, DepositDetail, DepositState, DepositsResponse,
    EddaApplication, GetDepositsOptions, GetStockTransfersOutOptions, GetWithdrawalsOptions,
    StockTransferOut, StockTransferOutState, TransferStock, Withdrawal, WithdrawalDetail,
    WithdrawalProgressStep, WithdrawalsResponse,
};
use longbridge::httpclient::{HttpClientError, RECORD_NOT_FOUND_CODE};
use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use rmcp::schemars::JsonSchema;
use rmcp::serde::Deserialize;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

use crate::serialize::{convert_unix_paths, drop_keys, strip_empty_strings, strip_nulls};
use crate::tools::DETAIL_LOOKUP_FAILED;
use crate::tools::support::account::{
    self, code, code_name, decimal_text, hk_time, labelled, sdk_call,
};
use crate::tools::support::http_client::{http_get_value, value_result_hong_kong};
use crate::tools::support::parse;
use crate::tools::support::parse::MARKET_VALUES;
use crate::tools::support::tolerant::{
    tolerant_id_string, tolerant_option_csv, tolerant_option_string,
};

/// Bank-card fields passed through. This is an allowlist: the upstream card
/// also carries the holder's name and postal address (`payee_*`), the storage
/// keys of uploaded ID documents (`picture_urls`) and app styling, none of
/// which a support answer may see.
const CARD_FIELDS: &[&str] = &[
    "id",
    "bank",
    "bank_en",
    "bank_code",
    "account",
    "account_type",
    "region",
    "region_name",
    "country",
    "country_display",
    "remark",
    "status",
    "witness_state",
    "support_witness",
    "bind_state",
    "bind_tip",
    "bind_fail_reason",
    "created_at",
    "auth_list",
];

/// Fields passed through from each entry of a card's `auth_list` (allowlist).
const AUTH_FIELDS: &[&str] = &[
    "flow_id",
    "name",
    "currency",
    "status",
    "message",
    "is_support",
    "max_amount",
    "max_amount_unlimited",
    "daily_max_count",
    "daily_max_count_unlimited",
    "expiry_date",
    "long_term_valid",
    "doc_reviewing",
    "no_prior_deposit_reviewing",
];

/// Display-only card fields dropped after shaping.
const CARD_DISPLAY_FIELDS: &[&str] = &["support_witness", "country_display"];

/// Fields kept from a stock-transfer record, after shaping (allowlist).
const TRANSFER_FIELDS: &[&str] = &[
    "id",
    "order_id",
    "market",
    "broker",
    "broker_en",
    "code",
    "account",
    "state",
    "state_code",
    "state_label",
    "can_modify",
    "app_state",
    "user_notified_broker",
    "stocks",
    "created_at",
    "updated_at",
    "process_at",
    "exec_at",
    "agree_at",
    "refuse_at",
    "cancel_at",
    "days_in_process",
    "remark",
    "reason",
];

/// Fields kept for each stock in a transfer record (allowlist).
const TRANSFER_STOCK_FIELDS: &[&str] = &[
    "code",
    "name",
    "name_en",
    "market",
    "counter_id",
    "amount",
    "currency",
    "state",
    "state_label",
];

/// Auth fields upstream fills with `"0"` / `0` when unset.
const AUTH_ZERO_UNSET: &[&str] = &["max_amount", "daily_max_count", "expiry_date"];

/// Stock-transfer fields that expose the counterparty broker's contact people
/// or the user's e-mail, which a support answer never needs.
const TRANSFER_CONTACT_KEYS: &[&str] = &[
    "contact",
    "contact_phone",
    "contact_email",
    "user_email",
    "website",
    "email_direct",
    "is_has_attachment",
];

/// Stock-transfer timestamps that arrive as unix seconds without an `_at`
/// suffix the transform would recognize, or as strings.
const TRANSFER_TIME_PATHS: &[&str] = &[
    "records.*.process_at",
    "records.*.exec_at",
    "records.*.created_at",
    "records.*.updated_at",
    "records.*.cancel_at",
    "records.*.refuse_at",
    "records.*.agree_at",
];

const TRANSFER_IN_STATE: &[(i64, &str)] = &[
    (0, "submitted"),
    (1, "cancelled"),
    (3, "completed"),
    (5, "processing"),
    (7, "partially_completed"),
    (8, "failed"),
];
const TRANSFER_OUT_STATE: &[(i64, &str)] = &[
    (0, "submitted"),
    (1, "processing"),
    (2, "executing"),
    (3, "completed"),
    (4, "cancelled"),
    (5, "partially_completed"),
    // The app shows 6 as 失败 (failed); the proto comment says partial
    // failure. Follow what the customer sees.
    (6, "failed"),
    (7, "rejected"),
];
const DEPOSIT_STATE: &[(i64, &str)] = &[
    (0, "processing"),
    (1, "credited"),
    (2, "failed"),
    (3, "cancelled"),
    (4, "invalidated"),
    (5, "rejected"),
];
/// Withdrawal `state` codes, as the app's withdrawal records read them.
const WITHDRAWAL_STATE: &[(i64, &str)] = &[
    (0, "submitted"),
    (1, "processing"),
    (2, "rejected"),
    (3, "cancelled"),
    (4, "remitted"),
    (5, "failed"),
    (6, "refunded"),
    (7, "approved_awaiting_payout"),
    (8, "large_amount_review"),
    (9, "change_pending_approval"),
    (10, "deletion_pending_approval"),
    (11, "deleted"),
    (12, "rejection_pending_approval"),
    (15, "awaiting_confirmation"),
];

/// Transfer-in codes that are final: cancelled / failed (no execution date,
/// so the elapsed days stop at the last update instead of running on to
/// today), and completed / partially completed (the count stops at the
/// execution date, or at the last update when that date is unset).
const TRANSFER_IN_FINISHED: &[i64] = &[1, 8, 3, 7];

/// Transfer-out codes that are final: cancelled / failed / rejected and
/// completed / partially completed (see [`TRANSFER_IN_FINISHED`]).
const TRANSFER_OUT_FINISHED: &[i64] = &[4, 6, 7, 3, 5];

/// Stock-transfer record fields with no use in a support answer: internal
/// position bookkeeping and an empty cash list.
const TRANSFER_RECORD_NOISE: &[&str] = &["cash", "market_symbol", "broker_id"];

/// Per-stock fields of a transfer: internal bookkeeping, plus the storage
/// keys of uploaded proof documents (`usi_attachments`).
const TRANSFER_STOCK_NOISE: &[&str] = &[
    "usi_attachments",
    "is_reality",
    "street_amount",
    "nominee_amount",
    "own_amount",
    "tax_enable",
    "effect_state",
    "certificate_count",
];

/// Whether a converted timestamp is an unset placeholder: a date before
/// [`TRANSFER_MIN_YEAR`], or a raw `0` / `"0"` the date conversion left alone.
fn is_placeholder_time(value: &Value) -> bool {
    match value {
        Value::String(t) => t == "0" || t.get(..4).is_some_and(|year| year < TRANSFER_MIN_YEAR),
        Value::Number(n) => n.as_i64().is_some_and(|n| n <= 0),
        _ => false,
    }
}

/// Per-stock transfer `state`, as the app's record detail reads it.
const TRANSFER_STOCK_STATE: &[(i64, &str)] = &[(0, "processing"), (1, "succeeded"), (2, "failed")];

/// Transfer timestamps upstream fills with a placeholder when unset (0, which
/// becomes 1970, or a negative value): anything before this year is dropped.
const TRANSFER_MIN_YEAR: &str = "2000";

/// eDDA flows in a card's `auth_list`: bank-side and in-app eDDA.
const EDDA_FLOWS: &[&str] = &["hk_edda", "hk_sdda"];

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WithdrawalParam {
    /// Page number (default: 1)
    pub page: Option<u32>,
    /// Page size (default: 20)
    #[schemars(range(min = 1, max = 50))]
    #[serde(alias = "size")]
    pub page_size: Option<u32>,
    /// Applied on or after this date (yyyy-mm-dd or RFC3339)
    #[serde(alias = "start")]
    pub start_time: Option<String>,
    /// Applied on or before this date (yyyy-mm-dd or RFC3339)
    #[serde(alias = "end")]
    pub end_time: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DepositParam {
    /// Page number (default: 1)
    pub page: Option<u32>,
    /// Page size (default and max 20)
    #[schemars(range(min = 1, max = 20))]
    #[serde(alias = "size")]
    pub page_size: Option<u32>,
    /// Filter by state: a `status` value (`Failed` covers failed, cancelled,
    /// invalidated and rejected) or a single state.
    #[serde(default, deserialize_with = "tolerant_option_csv")]
    #[schemars(extend(
        "type" = "array",
        "items" = {"type": "string", "enum": DEPOSIT_STATES_VALUES},
        "maxItems" = 8,
        "uniqueItems" = true
    ))]
    pub states: Option<String>,
    /// Filter by currencies (comma-separated, e.g. "USD,HKD")
    pub currencies: Option<String>,
    /// Applied on or after this date (yyyy-mm-dd or RFC3339)
    #[serde(alias = "start")]
    pub start_time: Option<String>,
    /// Applied on or before this date (yyyy-mm-dd or RFC3339)
    #[serde(alias = "end")]
    pub end_time: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DepositDetailParam {
    /// Deposit ID, from `deposits` (`items[].id`)
    #[serde(alias = "deposit_id", deserialize_with = "tolerant_id_string")]
    pub id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WithdrawalDetailParam {
    /// Withdrawal ID, from `withdrawals` (`list[].id`)
    #[serde(alias = "withdrawal_id", deserialize_with = "tolerant_id_string")]
    pub id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EddaStatusParam {
    /// Bank card id, from `bank_cards` (`cards[].id`)
    pub card_id: String,
    /// Authorized currency, e.g. "HKD" or "USD"
    pub currency: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StockTransferInParam {
    /// Market filter. Omit for all markets.
    #[schemars(extend("enum" = MARKET_VALUES))]
    pub market: Option<String>,
    /// State filter. Omit for all states.
    #[serde(default, deserialize_with = "tolerant_option_string")]
    #[schemars(extend("enum" = TRANSFER_IN_STATE_VALUES))]
    pub state: Option<String>,
    /// Created on or after this date (yyyy-mm-dd or RFC3339)
    #[serde(alias = "start")]
    pub start_time: Option<String>,
    /// Created on or before this date (yyyy-mm-dd or RFC3339)
    #[serde(alias = "end")]
    pub end_time: Option<String>,
    /// Page number (default: 1)
    pub page: Option<u32>,
    /// Page size (default: 20, max 50)
    #[schemars(range(min = 1, max = 50))]
    #[serde(alias = "size")]
    pub page_size: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StockTransferOutParam {
    /// Market filter. Omit for all markets.
    #[schemars(extend("enum" = MARKET_VALUES))]
    pub market: Option<String>,
    /// State filter. Omit for all states.
    #[serde(default, deserialize_with = "tolerant_option_string")]
    #[schemars(extend("enum" = TRANSFER_OUT_STATE_VALUES))]
    pub state: Option<String>,
    /// Created on or after this date (yyyy-mm-dd or RFC3339)
    #[serde(alias = "start")]
    pub start_time: Option<String>,
    /// Created on or before this date (yyyy-mm-dd or RFC3339)
    #[serde(alias = "end")]
    pub end_time: Option<String>,
    /// Page number (default: 1)
    pub page: Option<u32>,
    /// Page size (default: 20, max 50)
    #[schemars(range(min = 1, max = 50))]
    #[serde(alias = "size")]
    pub page_size: Option<u32>,
}

/// The published `enum` of the deposit `states` filter: the coarse `status`
/// values, then the state labels `deposit_states` maps. Code 2 (`failed`)
/// has no name of its own here: `failed` in any case is the `Failed` status.
pub const DEPOSIT_STATES_VALUES: &[&str] = &[
    "Pending",
    "Finished",
    "Failed",
    "processing",
    "credited",
    "cancelled",
    "invalidated",
    "rejected",
];

/// The published `enum` of `stock_transfers_in.state`: the labels of
/// `TRANSFER_IN_STATE`, most used first.
pub const TRANSFER_IN_STATE_VALUES: &[&str] = &[
    "processing",
    "completed",
    "submitted",
    "partially_completed",
    "failed",
    "cancelled",
];

/// The published `enum` of `stock_transfers_out.state`: the labels of
/// `TRANSFER_OUT_STATE`, most used first.
pub const TRANSFER_OUT_STATE_VALUES: &[&str] = &[
    "processing",
    "completed",
    "submitted",
    "executing",
    "partially_completed",
    "failed",
    "rejected",
    "cancelled",
];

/// The upstream code of a transfer `state` filter: one of the labels in
/// `table` (any case) or, as earlier versions took it, the code itself.
/// Codes are passed through for the caller to check.
fn transfer_state_code(state: &str, table: &[(i64, &str)]) -> Result<i32, McpError> {
    let state = state.trim();
    if let Ok(code) = state.parse::<i32>() {
        return Ok(code);
    }
    table
        .iter()
        .find(|(_, label)| label.eq_ignore_ascii_case(state))
        .and_then(|(code, _)| i32::try_from(*code).ok())
        .ok_or_else(|| {
            let labels: Vec<&str> = table.iter().map(|(_, label)| *label).collect();
            McpError::invalid_params(
                format!(
                    "invalid state `{state}`: expected one of {}",
                    labels.join(", ")
                ),
                None,
            )
        })
}

/// Keep only the last four characters of an account number.
fn mask_account(account: &str) -> String {
    let chars: Vec<char> = account.chars().filter(|c| !c.is_whitespace()).collect();
    let tail: String = chars[chars.len().saturating_sub(4)..].iter().collect();
    format!("****{tail}")
}

/// A masked account number, `null` when there is none.
fn masked(account: &str) -> Value {
    if account.is_empty() {
        Value::Null
    } else {
        Value::String(mask_account(account))
    }
}

/// Readable name for an integer code, or `None` for an unknown code.
fn label(value: Option<&Value>, names: &[(i64, &'static str)]) -> Option<&'static str> {
    let code = value?.as_i64()?;
    names
        .iter()
        .find_map(|(c, name)| (*c == code).then_some(*name))
}

/// Insert `key: label` next to an integer code when the code is known.
fn add_label(
    obj: &mut Map<String, Value>,
    code_key: &str,
    key: &str,
    names: &[(i64, &'static str)],
) {
    if let Some(name) = label(obj.get(code_key), names) {
        obj.insert(key.to_string(), Value::String(name.to_string()));
    }
}

/// Replace the integer code at `code_key` with `key: label` when the code is
/// known; otherwise keep the raw code under `code_key`, so an undocumented
/// code is still shown (as the CLI does).
fn label_code(
    obj: &mut Map<String, Value>,
    code_key: &str,
    key: &str,
    names: &[(i64, &'static str)],
) {
    if let Some(name) = label(obj.get(code_key), names) {
        obj.remove(code_key);
        obj.insert(key.to_string(), Value::String(name.to_string()));
    }
}

const CARD_STATUS: &[(i64, &str)] = &[(0, "unverified"), (1, "under_review"), (2, "verified")];
const WITNESS_STATE: &[(i64, &str)] = &[(1, "not_required"), (2, "pending"), (3, "witnessed")];
const BIND_STATE: &[(i64, &str)] = &[(0, "binding"), (1, "bound"), (2, "failed")];
const AUTH_STATUS: &[(i64, &str)] = &[
    (0, "unauthorized"),
    (1, "authorized"),
    (2, "authorizing"),
    (3, "failed"),
];

/// Keep only `keys` of `obj`, in place.
fn retain_fields(obj: &mut Map<String, Value>, keys: &[&str]) {
    obj.retain(|k, _| keys.contains(&k.as_str()));
}

/// Whether an upstream value is the `0` / `"0"` "not set" placeholder.
fn is_zero_placeholder(value: &Value) -> bool {
    value.as_i64() == Some(0) || value.as_str() == Some("0")
}

/// Reshape one bank card from `GetWithdrawCardV3`: keep the allowlisted
/// fields, mask the account number, and name the status codes.
fn shape_card(card: &mut Value) {
    let Some(obj) = card.as_object_mut() else {
        return;
    };
    retain_fields(obj, CARD_FIELDS);
    if let Some(account) = obj
        .remove("account")
        .and_then(|a| a.as_str().map(mask_account))
    {
        obj.insert("account".into(), Value::String(account));
    }
    // Days a card has been waiting for manual review since it was added, for
    // the "still under review after about two weeks" check.
    if obj.get("status").and_then(Value::as_i64) == Some(1)
        && let Some(days) = obj
            .get("created_at")
            .and_then(Value::as_str)
            .and_then(|c| days_between(c, None))
    {
        obj.insert("review_days".into(), Value::from(days));
    }
    // Labelled codes are dropped: the raw numbers are ambiguous next to an
    // auth entry's own `status` (1 = under review here, authorized there).
    label_code(obj, "status", "verification", CARD_STATUS);
    label_code(obj, "witness_state", "witness", WITNESS_STATE);
    label_code(obj, "bind_state", "binding", BIND_STATE);
    for key in CARD_DISPLAY_FIELDS {
        obj.remove(*key);
    }
    if let Some(auths) = obj.get_mut("auth_list").and_then(Value::as_array_mut) {
        for auth in auths.iter_mut().filter_map(Value::as_object_mut) {
            retain_fields(auth, AUTH_FIELDS);
            auth.retain(|k, v| !(AUTH_ZERO_UNSET.contains(&k.as_str()) && is_zero_placeholder(v)));
            // A long-term authorization carries the 9999-12-31 sentinel as its
            // expiry; drop it, and turn a real expiry into a date.
            if auth.get("long_term_valid").and_then(Value::as_bool) == Some(true) {
                auth.remove("expiry_date");
            }
            let mut auth_value = Value::Object(std::mem::take(auth));
            convert_unix_paths(&mut auth_value, &["expiry_date"]);
            if let Value::Object(converted) = auth_value {
                *auth = converted;
            }
            label_code(auth, "status", "authorization", AUTH_STATUS);
            if let Some(message) = auth.remove("message") {
                auth.insert("failure_reason".into(), message);
            }
        }
    }
}

/// List linked bank cards with their verification, binding and authorization
/// status.
///
/// Raw gateway path (`GET /v2/account/bank-cards`): the output carries
/// `bind_fail_reason`, which the SDK's `BankCard` does not model yet.
pub async fn bank_cards(mctx: &crate::tools::McpContext) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let channel = mctx.account_channel();
    let mut value = http_get_value(
        &client,
        "/v2/account/bank-cards",
        &[
            ("from_app_page", "cards"),
            ("account_channel", channel.as_str()),
        ],
    )
    .await?;
    let mut cards = match value.get_mut("list").map(Value::take) {
        Some(Value::Array(cards)) => cards,
        _ => Vec::new(),
    };
    cards.iter_mut().for_each(shape_card);
    let mut value = json!({ "cards": cards });
    strip_empty_strings(&mut value);
    strip_nulls(&mut value);
    value_result_hong_kong(value)
}

/// One eDDA authorization row: the card it belongs to plus the auth entry,
/// as the bank-card shaping renders them (account masked, codes named, unset
/// limits and the expiry of a long-term authorization left out).
fn edda_row(card: &BankCard, auth: &BankCardAuthorization) -> Value {
    let (card_binding, bind_state) = labelled(card.bind_state_raw, BIND_STATE);
    let (authorization, status) = labelled(auth.status_raw, AUTH_STATUS);
    let expiry = if auth.long_term_valid {
        None
    } else {
        auth.expiry_date
    };
    json!({
        "card_id": card.id,
        "bank": card.bank,
        "bank_en": card.bank_en,
        "account": mask_account(&card.account),
        "card_binding": card_binding,
        "bind_state": bind_state,
        "flow": auth.flow_id,
        "name": auth.name,
        "currency": auth.currency,
        "authorization": authorization,
        "status": status,
        "failure_reason": auth.message,
        "max_amount": decimal_text(auth.max_amount),
        "max_amount_unlimited": auth.max_amount_unlimited,
        // An int64 upstream, which the gateway sends as a string.
        "daily_max_count": auth.daily_max_count.map(|n| n.to_string()),
        "daily_max_count_unlimited": auth.daily_max_count_unlimited,
        "expiry_date": hk_time(expiry),
        "long_term_valid": auth.long_term_valid,
        // An int32 flag upstream (1: supported), not a JSON bool.
        "is_support": i32::from(auth.is_support),
        "doc_reviewing": auth.doc_reviewing,
        "no_prior_deposit_reviewing": auth.no_prior_deposit_reviewing,
    })
}

/// `{authorizations[]}`: the eDDA entries of every card.
fn edda_output(cards: &[BankCard]) -> Value {
    let rows: Vec<Value> = cards
        .iter()
        .flat_map(|card| {
            card.auth_list
                .iter()
                .filter(|auth| EDDA_FLOWS.contains(&auth.flow_id.as_str()))
                .map(move |auth| edda_row(card, auth))
        })
        .collect();
    json!({ "authorizations": rows })
}

/// List the eDDA authorizations across all linked bank cards.
pub async fn edda_authorizations(
    mctx: &crate::tools::McpContext,
) -> Result<CallToolResult, McpError> {
    let cards = sdk_call(mctx.create_asset_context().bank_cards()).await?;
    finish(edda_output(&cards))
}

/// Current eDDA authorization status of one bank card in one currency.
pub async fn edda_status(
    mctx: &crate::tools::McpContext,
    p: EddaStatusParam,
) -> Result<CallToolResult, McpError> {
    if p.card_id.is_empty() || !p.card_id.chars().all(|c| c.is_ascii_digit()) {
        return Err(McpError::invalid_params(
            format!(
                "invalid card_id '{}': expected the numeric id from bank_cards",
                p.card_id
            ),
            None,
        ));
    }
    let ctx = mctx.create_asset_context();
    let applications = sdk_call(ctx.edda_applications(p.card_id.as_str(), p.currency)).await?;
    finish(shape_edda_status(&applications))
}

/// `{applications[]}`: the eDDA authorization applications of a card, with
/// their status named.
fn shape_edda_status(applications: &[EddaApplication]) -> Value {
    let applications: Vec<Value> = applications
        .iter()
        .map(|app| {
            let (authorization, status) = labelled(app.status_raw, AUTH_STATUS);
            json!({
                "id": app.id,
                "flow_id": app.flow_id,
                "name": app.name,
                "currency": app.currency,
                "authorization": authorization,
                "status": status,
                "failure_reason": app.message,
                "created_at": hk_time(app.created_at),
                "updated_at": hk_time(app.updated_at),
            })
        })
        .collect();
    json!({ "applications": applications })
}

/// The `state` that asks the transfer record lists for every state, as the
/// app's "All" filter sends. Upstream reads `state` as a plain int32, so an
/// absent `state` is 0 there — "submitted" — and would hide every other state.
const TRANSFER_STATE_ALL: i32 = -1;

/// Query parameters of the transfer-in record list.
fn transfer_params(
    p: &StockTransferInParam,
    channel: String,
) -> Result<Vec<(&'static str, String)>, McpError> {
    let mut params = vec![
        ("page", p.page.unwrap_or(1).max(1).to_string()),
        ("size", p.page_size.unwrap_or(20).clamp(1, 50).to_string()),
        ("account_channel", channel),
    ];
    if let Some(market) = &p.market {
        params.push(("market", market.trim().to_uppercase()));
    }
    let state = match p.state.as_deref() {
        Some(state) => transfer_state_code(state, TRANSFER_IN_STATE)?,
        None => TRANSFER_STATE_ALL,
    };
    params.push(("state", state.to_string()));
    if let Some(start) = &p.start_time {
        params.push((
            "start",
            parse::parse_rfc3339_hong_kong(start)?
                .unix_timestamp()
                .to_string(),
        ));
    }
    if let Some(end) = &p.end_time {
        params.push((
            "end",
            parse::parse_rfc3339_end_hong_kong(end)?
                .unix_timestamp()
                .to_string(),
        ));
    }
    Ok(params)
}

/// Bounds for an optional `start_time` / `end_time` date filter: the start from the
/// beginning and the end to the end of a Hong Kong day.
fn date_range(
    start: Option<&str>,
    end: Option<&str>,
) -> Result<(Option<OffsetDateTime>, Option<OffsetDateTime>), McpError> {
    let start = start.map(parse::parse_rfc3339_hong_kong).transpose()?;
    let end = end.map(parse::parse_rfc3339_end_hong_kong).transpose()?;
    Ok((start, end))
}

/// Whole days between two RFC3339 timestamps (`to` defaults to now).
fn days_between(from: &str, to: Option<&str>) -> Option<i64> {
    let from = parse::parse_rfc3339_hong_kong(from).ok()?;
    let to = match to {
        Some(t) => Some(parse::parse_rfc3339_hong_kong(t).ok()?),
        None => None,
    };
    Some(account::days_between(from, to))
}

/// List stock transfer-in applications (another broker → this account).
///
/// Raw gateway path (`GET /v1/account/stock-transfers/in`): the output
/// carries `agree_at` / `refuse_at` / `cancel_at`, which the SDK's
/// `StockTransferIn` does not model yet, and `days_in_process` stops at
/// `cancel_at` / `refuse_at`. Drops contact details, converts timestamps,
/// flags whether the other broker was notified, and adds the days the
/// application has been (or was) in progress.
pub async fn stock_transfers_in(
    mctx: &crate::tools::McpContext,
    p: StockTransferInParam,
) -> Result<CallToolResult, McpError> {
    let client = mctx.create_http_client();
    let params = transfer_params(&p, mctx.account_channel())?;
    let params: Vec<(&str, &str)> = params.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let mut value = http_get_value(&client, "/v1/account/stock-transfers/in", &params).await?;
    drop_keys(&mut value, TRANSFER_CONTACT_KEYS);
    convert_unix_paths(&mut value, TRANSFER_TIME_PATHS);
    if let Some(records) = value.get_mut("records").and_then(Value::as_array_mut) {
        records
            .iter_mut()
            .filter_map(Value::as_object_mut)
            .for_each(shape_transfer_in);
    }
    strip_empty_strings(&mut value);
    strip_nulls(&mut value);
    value_result_hong_kong(value)
}

/// Shape one raw stock transfer-in record: drop the proof-document storage
/// keys and the account holder's name at the other broker (record level only,
/// since `stocks[].name` is the stock name), then add `state_label`,
/// `user_notified_broker` and `days_in_process`.
fn shape_transfer_in(record: &mut Map<String, Value>) {
    record.remove("attachments");
    record.remove("name");
    for key in TRANSFER_RECORD_NOISE {
        record.remove(*key);
    }
    // The customer's account number at the other broker: last 4 digits only.
    if let Some(account) = record
        .remove("account")
        .and_then(|a| a.as_str().filter(|a| !a.is_empty()).map(mask_account))
    {
        record.insert("account".into(), Value::String(account));
    }
    // Unset dates arrive as 1970 (0) or earlier (negative): drop them, or an
    // open application would read as executed in 1970.
    record.retain(|key, value| !(key.ends_with("_at") && is_placeholder_time(value)));
    if let Some(stocks) = record.get_mut("stocks").and_then(Value::as_array_mut) {
        for stock in stocks.iter_mut().filter_map(Value::as_object_mut) {
            for key in TRANSFER_STOCK_NOISE {
                stock.remove(*key);
            }
            add_label(stock, "state", "state_label", TRANSFER_STOCK_STATE);
        }
    }
    add_label(record, "state_code", "state_label", TRANSFER_IN_STATE);
    // `noticed`: the user tapped "I have notified the broker" in the app.
    // It is the user's own confirmation, not a Longbridge action.
    if let Some(state) = record.get("app_state").and_then(Value::as_str) {
        let noticed = state == "noticed";
        record.insert("user_notified_broker".into(), Value::Bool(noticed));
    }
    let text = |key: &str| {
        record
            .get(key)
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
    };
    let code = record.get("state_code").and_then(Value::as_i64);
    let finished = code.is_some_and(|code| TRANSFER_IN_FINISHED.contains(&code));
    // Executed: until execution. Finished without an execution date: until it
    // ended. Still open: until now.
    let until = text("exec_at").or_else(|| {
        if finished {
            ["cancel_at", "refuse_at", "updated_at"]
                .iter()
                .find_map(|key| text(key))
        } else {
            None
        }
    });
    if !(finished && until.is_none())
        && let Some(days) = text("created_at").and_then(|c| days_between(&c, until.as_deref()))
    {
        record.insert("days_in_process".into(), Value::from(days));
    }
    retain_fields(record, TRANSFER_FIELDS);
    if let Some(stocks) = record.get_mut("stocks").and_then(Value::as_array_mut) {
        for stock in stocks.iter_mut().filter_map(Value::as_object_mut) {
            retain_fields(stock, TRANSFER_STOCK_FIELDS);
        }
    }
}

/// One stock of a transfer application, with its state named.
fn shape_transfer_stock(stock: &TransferStock) -> Value {
    json!({
        "code": stock.code,
        "name": stock.name,
        "name_en": stock.name_en,
        "market": stock.market,
        "counter_id": stock.counter_id,
        "amount": decimal_text(stock.amount),
        "currency": stock.currency,
        "state": code(stock.state_code_raw),
        "state_label": code_name(stock.state_code_raw, TRANSFER_STOCK_STATE),
    })
}

/// Days a transfer application has been (or was) in progress: from creation
/// until execution; for a finished one without an execution date until it
/// ended (no count when that is unknown too); for an open one until now.
fn days_in_process(
    created_at: Option<OffsetDateTime>,
    exec_at: Option<OffsetDateTime>,
    ended_at: Option<OffsetDateTime>,
    finished: bool,
) -> Option<i64> {
    let until = exec_at.or(if finished { ended_at } else { None });
    if finished && until.is_none() {
        return None;
    }
    created_at.map(|created| account::days_between(created, until))
}

/// One stock transfer-out record: the account at the other broker masked,
/// codes named, and `user_notified_broker` and `days_in_process` added.
/// `can_modify` is not shown: on transfer-out records it is 0 even for a
/// cancellable submitted one, so `state_code` 0 decides instead.
fn shape_transfer_out(record: &StockTransferOut) -> Value {
    let finished = record
        .state_code_raw
        .is_some_and(|code| TRANSFER_OUT_FINISHED.contains(&i64::from(code)));
    let ended_at = record.cancel_at.or(record.refuse_at).or(record.updated_at);
    json!({
        "id": record.id,
        "order_id": record.order_id,
        "market": record.market,
        "broker": record.broker,
        "broker_en": record.broker_en,
        "code": record.broker_code,
        // The customer's account number at the other broker.
        "account": masked(&record.account),
        "state": record.state,
        "state_code": code(record.state_code_raw),
        "state_label": code_name(record.state_code_raw, TRANSFER_OUT_STATE),
        "app_state": record.app_state,
        // `noticed`: the user tapped "I have notified the broker" in the
        // app. It is the user's own confirmation, not a Longbridge action.
        "user_notified_broker": record.user_notified_broker(),
        "stocks": record.stocks.iter().map(shape_transfer_stock).collect::<Vec<_>>(),
        "created_at": hk_time(record.created_at),
        "updated_at": hk_time(record.updated_at),
        "process_at": hk_time(record.process_at),
        "exec_at": hk_time(record.exec_at),
        "agree_at": hk_time(record.agree_at),
        "refuse_at": hk_time(record.refuse_at),
        "cancel_at": hk_time(record.cancel_at),
        "days_in_process": days_in_process(record.created_at, record.exec_at, ended_at, finished),
        "remark": record.remark,
        "reason": record.reason,
    })
}

/// `{records[]}`: the transfer-out list (it has no total).
fn shape_transfers_out(records: &[StockTransferOut]) -> Value {
    let records: Vec<Value> = records.iter().map(shape_transfer_out).collect();
    json!({ "records": records })
}

/// The transfer-out state filter. Upstream filters on any code it is sent,
/// but the SDK sends only the documented ones, so another code is rejected
/// here rather than silently dropped (which would list every state).
fn transfer_out_state(code: i32) -> Result<StockTransferOutState, McpError> {
    match StockTransferOutState::from(code) {
        StockTransferOutState::Unknown => Err(McpError::invalid_params(
            format!(
                "invalid state {code}: expected one of 0 submitted, 1 processing, 2 executing, \
                 3 completed, 4 cancelled, 5 partially completed, 6 failed, 7 rejected"
            ),
            None,
        )),
        state => Ok(state),
    }
}

/// The transfer-out request options.
fn transfer_out_options(
    p: &StockTransferOutParam,
) -> Result<GetStockTransfersOutOptions, McpError> {
    let mut options = GetStockTransfersOutOptions::new()
        .page(to_i32(p.page.unwrap_or(1).max(1)))
        .size(to_i32(p.page_size.unwrap_or(20).clamp(1, 50)));
    if let Some(market) = &p.market {
        options = options.market(market.as_str());
    }
    if let Some(state) = &p.state {
        options = options.state(transfer_out_state(transfer_state_code(
            state,
            TRANSFER_OUT_STATE,
        )?)?);
    }
    let (start, end) = date_range(p.start_time.as_deref(), p.end_time.as_deref())?;
    if let Some(start) = start {
        options = options.start(start);
    }
    if let Some(end) = end {
        options = options.end(end);
    }
    Ok(options)
}

/// A page number or size as the SDK takes it.
fn to_i32(value: u32) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

/// List stock transfer-out applications (this account → another broker).
pub async fn stock_transfers_out(
    mctx: &crate::tools::McpContext,
    p: StockTransferOutParam,
) -> Result<CallToolResult, McpError> {
    let options = transfer_out_options(&p)?;
    let records = sdk_call(mctx.create_asset_context().stock_transfers_out(options)).await?;
    finish(shape_transfers_out(&records))
}

/// A withdrawal's `display_bank_account`: usually a short tail like
/// "尾号 0578", masked when it carries a longer run of digits.
fn display_account(display: &str) -> String {
    if display.chars().filter(char::is_ascii_digit).count() > 4 {
        mask_account(display)
    } else {
        display.to_string()
    }
}

/// One withdrawal record: the bank account masked, the state named, and the
/// coarse `status` added.
fn shape_withdrawal(item: &Withdrawal) -> Value {
    json!({
        "id": item.id,
        "order_id": item.order_id,
        "created_at": hk_time(item.created_at),
        "currency": item.currency,
        "amount": decimal_text(item.amount),
        "fee": decimal_text(item.fee),
        "settlement_amount": decimal_text(item.settlement_amount),
        "state": code(item.state_code_raw),
        "state_label": code_name(item.state_code_raw, WITHDRAWAL_STATE),
        "state_description": item.state_description,
        "bank_account": masked(&item.bank_account),
        "display_bank_account": display_account(&item.display_bank_account),
        "user_bank_swift_code": item.user_bank_swift_code,
        "status": item.state_code_raw.and_then(withdrawal_status),
    })
}

/// `{list[], total, has_more}`: withdrawals with their payee bank. `has_more`
/// is the SDK's full-page signal for the page size sent.
fn shape_withdrawals(resp: &WithdrawalsResponse, cards: &[BankCard]) -> Value {
    let mut list: Vec<Value> = resp.list.iter().map(shape_withdrawal).collect();
    add_payee_bank(&mut list, cards);
    json!({ "list": list, "total": resp.total, "has_more": resp.has_more })
}

/// List withdrawal history for the current account.
pub async fn withdrawals(
    mctx: &crate::tools::McpContext,
    p: WithdrawalParam,
) -> Result<CallToolResult, McpError> {
    let mut options = GetWithdrawalsOptions::new()
        .page(to_i32(p.page.unwrap_or(1)))
        .size(to_i32(p.page_size.unwrap_or(20).clamp(1, 50)));
    let (start, end) = date_range(p.start_time.as_deref(), p.end_time.as_deref())?;
    if let Some(start) = start {
        options = options.start(start);
    }
    if let Some(end) = end {
        options = options.end(end);
    }
    let ctx = mctx.create_asset_context();
    let resp = sdk_call(ctx.withdrawals(options)).await?;
    let cards = if resp.list.iter().any(|item| !item.bank_account.is_empty()) {
        // Best effort: a failed card lookup only leaves `bank_name` out.
        sdk_call(ctx.bank_cards()).await.unwrap_or_default()
    } else {
        Vec::new()
    };
    finish(shape_withdrawals(&resp, &cards))
}

/// The coarse `status` the customer-service flows key on (PRD「AI 客服工具接入」
/// 3.1.1, deposits D1–D3): Pending / Finished / Failed. Failed covers every
/// code that ends without the money arriving.
fn deposit_status(code: i32) -> Option<&'static str> {
    match code {
        0 => Some("Pending"),
        1 => Some("Finished"),
        2..=5 => Some("Failed"),
        _ => None,
    }
}

/// The coarse withdrawal `status` (PRD 3.1.1, W1–W3): Finished once remitted,
/// Failed for every code that ends without a payout, Pending for the
/// submitted, processing and pending-approval codes.
fn withdrawal_status(code: i32) -> Option<&'static str> {
    match code {
        4 => Some("Finished"),
        2 | 3 | 5 | 6 | 11 => Some("Failed"),
        0 | 1 | 7..=10 | 12 | 15 => Some("Pending"),
        _ => None,
    }
}

/// The deposit `states` filter. Upstream takes numeric codes only
/// (`states=Finished` makes it fail), so the `status` values Pending /
/// Finished / Failed map to their codes; duplicates are dropped. The SDK
/// sends only the documented codes, so another code is rejected here rather
/// than silently dropped (which would list every state).
fn deposit_states(states: &str) -> Result<Vec<DepositState>, McpError> {
    let invalid = |token: &str| {
        McpError::invalid_params(
            format!(
                "invalid states value `{token}`: expected one of {} or a state code (0-5)",
                DEPOSIT_STATES_VALUES.join(", ")
            ),
            None,
        )
    };
    let mut parsed: Vec<DepositState> = Vec::new();
    for token in states.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        let mapped = match token.to_ascii_lowercase().as_str() {
            "pending" | "processing" => vec![DepositState::Processing],
            "finished" | "credited" => vec![DepositState::Credited],
            "cancelled" => vec![DepositState::Cancelled],
            "invalidated" => vec![DepositState::Invalidated],
            "rejected" => vec![DepositState::Rejected],
            "failed" => vec![
                DepositState::Failed,
                DepositState::Cancelled,
                DepositState::Invalidated,
                DepositState::Rejected,
            ],
            _ => match token
                .parse::<u32>()
                .ok()
                .and_then(|c| i32::try_from(c).ok())
            {
                Some(code) if DepositState::from(code) != DepositState::Unknown => {
                    vec![DepositState::from(code)]
                }
                _ => return Err(invalid(token)),
            },
        };
        for state in mapped {
            if !parsed.contains(&state) {
                parsed.push(state);
            }
        }
    }
    Ok(parsed)
}

/// Give each withdrawal the `account_number` and `bank_name` the
/// customer-service flows quote (PRD 3.1.1, W1–W2: 收款银行、尾号). Upstream
/// has only the masked account; the bank comes from the linked card with the
/// same last four digits, and is left out when no single card matches.
fn add_payee_bank(items: &mut [Value], cards: &[BankCard]) {
    for item in items.iter_mut().filter_map(Value::as_object_mut) {
        let Some(account) = item
            .get("bank_account")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            continue;
        };
        let banks: Vec<&str> = cards
            .iter()
            .filter(|card| mask_account(&card.account) == account)
            .map(|card| card.bank.as_str())
            .collect();
        if let [bank] = banks.as_slice() {
            item.insert("bank_name".into(), Value::String((*bank).to_string()));
        }
        item.insert("account_number".into(), Value::String(account));
    }
}

/// Largest deposit page size upstream honours. Above it the deposit list
/// silently falls back to 10 rows, which would read as a short last page and
/// hide the remaining records.
const DEPOSIT_MAX_PAGE_SIZE: usize = 20;

/// The deposit page size sent upstream: default 20, clamped to
/// [`DEPOSIT_MAX_PAGE_SIZE`].
fn deposit_page_size(size: Option<u32>) -> usize {
    (size.unwrap_or(20) as usize).clamp(1, DEPOSIT_MAX_PAGE_SIZE)
}

/// One deposit record: the state named, the receipts counted, and the coarse
/// `status` added.
fn shape_deposit(item: &Deposit) -> Value {
    json!({
        "id": item.id,
        "created_at": hk_time(item.created_at),
        "updated_at": hk_time(item.updated_at),
        "currency": item.currency,
        "amount": decimal_text(item.amount),
        "receivable_amount": decimal_text(item.receivable_amount),
        "state": item.state,
        "state_code": code(item.state_code_raw),
        "state_label": code_name(item.state_code_raw, DEPOSIT_STATE),
        "sub_state_code": item.sub_state_code,
        "bank_operation_type_name": item.bank_operation_type_name,
        "reference_no": item.reference_no,
        "can_cancel": item.can_cancel,
        "voucher_count": item.voucher_count,
        "status": item.state_code_raw.and_then(deposit_status),
    })
}

/// `{items[], has_more}`: upstream's `total` is capped at the page size, so
/// it would read as a wrong record count; the SDK's `has_more` (a full page
/// of the size actually sent) replaces it.
fn shape_deposits(resp: &DepositsResponse) -> Value {
    let items: Vec<Value> = resp.items.iter().map(shape_deposit).collect();
    json!({ "items": items, "has_more": resp.has_more })
}

/// The deposit request options.
fn deposit_options(p: &DepositParam) -> Result<GetDepositsOptions, McpError> {
    let size = i32::try_from(deposit_page_size(p.page_size)).unwrap_or(20);
    let mut options = GetDepositsOptions::new()
        .page(to_i32(p.page.unwrap_or(1)))
        .size(size);
    if let Some(states) = &p.states {
        options = options.states(deposit_states(states)?);
    }
    if let Some(currencies) = &p.currencies {
        options = options.currencies(currencies.split(','));
    }
    let (start, end) = date_range(p.start_time.as_deref(), p.end_time.as_deref())?;
    if let Some(start) = start {
        options = options.start(start);
    }
    if let Some(end) = end {
        options = options.end(end);
    }
    Ok(options)
}

/// List deposit history for the current account.
pub async fn deposits(
    mctx: &crate::tools::McpContext,
    p: DepositParam,
) -> Result<CallToolResult, McpError> {
    let options = deposit_options(&p)?;
    let resp = sdk_call(mctx.create_asset_context().deposits(options)).await?;
    finish(shape_deposits(&resp))
}

/// A record ID from `deposits` / `withdrawals`: digits only. Anything else
/// (a symbol, a description, a path) is a wrong argument, answered before a
/// request is made.
fn record_id(field: &str, id: &str) -> Result<String, McpError> {
    let id = id.trim();
    // At most 19 digits: upstream reads the id as an int64.
    if !id.is_empty() && id.len() <= 19 && id.bytes().all(|b| b.is_ascii_digit()) {
        Ok(id.to_string())
    } else {
        Err(McpError::invalid_params(
            format!("invalid {field}: '{id}', expected the numeric id from the list tool"),
            None,
        ))
    }
}

/// One deposit's details. `remark` (the reviewer's note, e.g. why a deposit
/// was rejected) is the SDK's, which already follows the app: present only
/// when upstream marks it customer-visible and the deposit was not credited
/// (staff-only notes never reach this server). Bank account numbers are masked to their last 4 digits.
fn shape_deposit_detail(item: &DepositDetail) -> Value {
    json!({
        "id": item.id,
        "order_id": item.order_id,
        "created_at": hk_time(item.created_at),
        "updated_at": hk_time(item.updated_at),
        "credited_at": hk_time(item.account_at),
        "currency": item.currency,
        "amount": decimal_text(item.amount),
        "receivable_amount": decimal_text(item.receivable_amount),
        "fee": decimal_text(item.fee),
        "state": item.state,
        "state_code": code(item.state_code_raw),
        "state_label": code_name(item.state_code_raw, DEPOSIT_STATE),
        "sub_state_code": item.sub_state_code,
        "status": item.state_code_raw.and_then(deposit_status),
        "remark": item.remark,
        "bank_operation_type_name": item.bank_operation_type_name,
        "reference_no": item.reference_no,
        "can_cancel": item.can_cancel,
        "receiving_bank_name": item.lb_bank_name,
        "receiving_bank_account": masked(&item.lb_bank_account),
        "receiving_account_name": item.lb_bank_user_name,
        "fps_account": item.fps_account,
        "paying_bank_name": if item.user_bank_name.is_empty() {
            item.ant_user_bank_name.as_str()
        } else {
            item.user_bank_name.as_str()
        },
        "paying_bank_account": masked(&item.user_bank_account),
        "paying_bank_swift_code": item.user_bank_swift_code,
        "voucher_count": item.voucher_count,
        "modify_fields": (!item.modify_fields.is_empty()).then_some(&item.modify_fields),
    })
}

/// One progress step: its title, description, `reached` (the withdrawal got
/// to this step: it has a time; that does not mean the step finished), the
/// time or, for a step not reached yet, its estimate, and the upstream state
/// code. Upstream's internal node keys are left out.
fn shape_progress_step(step: &WithdrawalProgressStep) -> Value {
    let sub_steps: Vec<Value> = step
        .sub_steps
        .iter()
        .map(|sub| json!({ "title": sub.title, "time": hk_time(sub.time) }))
        .collect();
    json!({
        "title": step.title,
        "desc": step.desc,
        "reached": step.time.is_some(),
        "state": step.state,
        "time": hk_time(step.time),
        "estimate_time": hk_time(step.estimate_time),
        "estimate_desc": step.estimate_desc,
        "sub_steps": (!sub_steps.is_empty()).then_some(sub_steps),
    })
}

/// One withdrawal's details. Both notes the app shows the customer
/// (`admin_remark`, `statement_remark`) are kept; the payee account is masked
/// to its last 4 digits, and the payee's name and address are not given (the
/// SDK does not model them), as with `bank_cards`.
fn shape_withdrawal_detail(item: &WithdrawalDetail) -> Value {
    let progress: Vec<Value> = item.progress.iter().map(shape_progress_step).collect();
    json!({
        "id": item.id,
        "order_id": item.order_id,
        "created_at": hk_time(item.created_at),
        "updated_at": hk_time(item.updated_at),
        "currency": item.currency,
        "amount": decimal_text(item.amount),
        "fee": decimal_text(item.fee),
        "mmf_fee": decimal_text(item.mmf_fee),
        "state": code(item.state_code_raw),
        "state_label": code_name(item.state_code_raw, WITHDRAWAL_STATE),
        "state_description": item.state_description,
        "status": item.state_code_raw.and_then(withdrawal_status),
        "admin_remark": item.admin_remark.trim(),
        "statement_remark": item.statement_remark.trim(),
        "payment_method": item.payment_method,
        "bank_name": item.bank,
        "bank_name_en": item.bank_en,
        "bank_account": masked(&item.account),
        "swift_code": item.swift_code,
        "can_edit_card": item.can_edit_card,
        "can_edit_address": item.can_edit_address,
        "progress": (!progress.is_empty()).then_some(progress),
    })
}

/// Upstream's code for a detail lookup that failed, per tool: an id the
/// account has no record of fails the deposit detail with 203501 ("internal
/// server error") and the withdrawal detail with 2031000 ("系统繁忙"). A real
/// outage can return the same codes, so neither proves the record is missing.
const DEPOSIT_LOOKUP_FAILED_CODE: i32 = 203_501;
const WITHDRAWAL_LOOKUP_FAILED_CODE: i32 = 2_031_000;

/// A detail call's result. The SDK's empty-record code means the account has
/// no such record: a wrong argument (`fix_params`, use an id from the list).
/// Upstream's lookup-failed code is ambiguous (an unknown id or an outage),
/// so it is a retryable upstream failure (`backoff`) whose message tells the
/// model not to report the record as missing. Everything else as
/// [`sdk_call`].
async fn detail_call<T>(
    list: &str,
    id: &str,
    lookup_failed: i32,
    result: longbridge::Result<T>,
) -> Result<T, McpError> {
    match result {
        Err(longbridge::Error::HttpClient(HttpClientError::OpenApi { code, .. }))
            if code == RECORD_NOT_FOUND_CODE =>
        {
            Err(McpError::invalid_params(
                format!("no record with id {id} on this account; use an id from {list}."),
                None,
            ))
        }
        Err(longbridge::Error::HttpClient(HttpClientError::OpenApi { code, .. }))
            if code == lookup_failed =>
        {
            let message = format!(
                "the lookup of id {id} failed (upstream code {code}): the id is not one from \
                 {list} for this account, or the service is temporarily unavailable. Do not \
                 tell the user the record does not exist. Check the id against {list}; if it \
                 is there, retry once later."
            );
            Err(McpError::internal_error(
                message.clone(),
                Some(json!({
                    "error_code": DETAIL_LOOKUP_FAILED,
                    "openapi_error_code": code,
                    "upstream_message": message,
                })),
            ))
        }
        other => sdk_call(std::future::ready(other)).await,
    }
}

/// One deposit record's details, with the customer-visible reviewer note.
pub async fn deposit_detail(
    mctx: &crate::tools::McpContext,
    p: DepositDetailParam,
) -> Result<CallToolResult, McpError> {
    let id = record_id("id", &p.id)?;
    let result = mctx.create_asset_context().deposit_detail(&id).await;
    let detail = detail_call("deposits", &id, DEPOSIT_LOOKUP_FAILED_CODE, result).await?;
    finish(shape_deposit_detail(&detail))
}

/// One withdrawal record's details, with its notes and progress.
pub async fn withdrawal_detail(
    mctx: &crate::tools::McpContext,
    p: WithdrawalDetailParam,
) -> Result<CallToolResult, McpError> {
    let id = record_id("id", &p.id)?;
    let result = mctx.create_asset_context().withdrawal_detail(&id).await;
    let detail = detail_call("withdrawals", &id, WITHDRAWAL_LOOKUP_FAILED_CODE, result).await?;
    finish(shape_withdrawal_detail(&detail))
}

/// Final pass shared by the SDK-backed account tools: drop unset (`null`)
/// and empty values, and return the result.
fn finish(mut value: Value) -> Result<CallToolResult, McpError> {
    strip_empty_strings(&mut value);
    strip_nulls(&mut value);
    value_result_hong_kong(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The reviewer's note on a deposit follows the app: shown only when
    /// upstream marks it customer-visible and the deposit was not credited.
    #[test]
    fn deposit_detail_shows_the_remark_only_when_the_app_would() {
        let base = json!({"id": "2275166", "state_code": 5, "remark": " 名字不符 ",
            "client_to_see_remark": true, "lb_bank_account": "123456789",
            "user_bank_account": "012345678901", "modify_fields": [],
            "modify_template": "Dear CHAN TAI MAN", "vochers": [{"key": "k"}]});
        let shaped = shape_deposit_detail(&decode(base.clone()));
        assert_eq!(
            shaped["remark"], "名字不符",
            "visible note on a rejected deposit"
        );
        assert_eq!(shaped["status"], "Failed", "rejected is Failed");
        assert_eq!(shaped["receiving_bank_account"], "****6789", "masked");
        assert_eq!(shaped["paying_bank_account"], "****8901", "masked");
        assert_eq!(shaped["voucher_count"], 1, "receipts counted");
        assert!(
            shaped["modify_fields"].is_null(),
            "empty corrections left out"
        );

        let mut hidden = base.clone();
        hidden["client_to_see_remark"] = json!(false);
        assert!(
            shape_deposit_detail(&decode(hidden))["remark"].is_null(),
            "an internal note is not shown"
        );
        let mut credited = base;
        credited["state_code"] = json!(1);
        assert!(
            shape_deposit_detail(&decode(credited))["remark"].is_null(),
            "no note once credited, as in the app"
        );
    }

    #[test]
    fn withdrawal_detail_keeps_both_notes_and_the_progress() {
        let detail: WithdrawalDetail = decode(json!({"id": "88", "state": 1,
            "admin_remark": "需补充资料", "statement_remark": "月结单备注", "account": "012345678901",
            "name": "CHAN TAI MAN", "bank_account_name": "CHAN TAI MAN",
            "payee_address": {"payee_city": "Hong Kong", "payee_street": "1 Queen's Rd"},
            "items": [{"node": "apply", "title": "提交申请", "state": 1, "time": 1785916526,
                "sub_items": [{"node": "n", "title": "t", "time": 1785916526}]},
                {"node": "remit", "title": "汇出", "state": 0, "estimate_time": 1786000000}]}));
        let shaped = shape_withdrawal_detail(&detail);
        assert_eq!(shaped["admin_remark"], "需补充资料", "admin remark");
        assert_eq!(shaped["statement_remark"], "月结单备注", "statement remark");
        assert_eq!(shaped["status"], "Pending", "processing is Pending");
        assert_eq!(shaped["bank_account"], "****8901", "masked");
        for personal in ["name", "bank_account_name", "payee_address"] {
            assert!(shaped.get(personal).is_none(), "{personal} not given");
        }
        let progress = shaped["progress"].as_array().expect("progress");
        assert_eq!(progress.len(), 2, "two steps");
        assert!(
            progress[0].get("node").is_none(),
            "internal node keys left out"
        );
        assert_eq!(progress[0]["sub_steps"][0]["title"], "t", "sub-steps");
        assert_eq!(
            progress[0]["reached"], true,
            "a step with a time was reached"
        );
        assert_eq!(progress[1]["reached"], false, "a step without one was not");
        assert!(progress[1]["estimate_time"].is_string(), "estimate kept");
    }

    /// An id the account has no record of is a wrong argument (fix_params),
    /// pointing at the list, not a server failure.
    /// A failed SDK call with OpenAPI `code`; the SDK's error type is large.
    #[allow(clippy::result_large_err)]
    fn openapi_error(code: i32, message: &str) -> longbridge::Result<()> {
        Err(longbridge::Error::HttpClient(HttpClientError::OpenApi {
            code,
            message: message.into(),
            trace_id: String::new(),
        }))
    }

    /// Only the SDK's empty-record code proves the id is wrong
    /// (`fix_params`). Upstream's lookup-failed code may be an outage, so it
    /// is `backoff` / `upstream_unavailable`, never `fix_params` or
    /// `no_data`, and its message forbids reporting the record as missing.
    #[tokio::test]
    async fn only_an_empty_record_is_a_wrong_detail_id() {
        let err = detail_call(
            "deposits",
            "42",
            DEPOSIT_LOOKUP_FAILED_CODE,
            openapi_error(RECORD_NOT_FOUND_CODE, "deposit 42 not found"),
        )
        .await
        .expect_err("not found");
        assert_eq!(
            err.code,
            rmcp::model::ErrorCode::INVALID_PARAMS,
            "fix_params"
        );
        assert!(
            err.message.contains("use an id from deposits"),
            "{}",
            err.message
        );

        for (tool, list, code, upstream) in [
            (
                "deposit_detail",
                "deposits",
                DEPOSIT_LOOKUP_FAILED_CODE,
                "internal server error",
            ),
            (
                "withdrawal_detail",
                "withdrawals",
                WITHDRAWAL_LOOKUP_FAILED_CODE,
                "系统繁忙",
            ),
        ] {
            let err = detail_call(list, "42", code, openapi_error(code, upstream))
                .await
                .expect_err("lookup failed");
            let result = crate::tools::tool_error(tool, &err);
            let text = &result.content[0].as_text().expect("text envelope").text;
            let envelope: Value = serde_json::from_str(text).expect("envelope JSON");
            assert_eq!(envelope["recoverable"], "backoff", "{tool}: {envelope}");
            assert_eq!(
                envelope["error_reason"], "upstream_unavailable",
                "{tool}: {envelope}"
            );
            assert_eq!(envelope["error_code"], code, "{tool}: upstream code kept");
            let message = envelope["message"].as_str().expect("message");
            assert!(
                message.contains("Do not tell the user the record does not exist"),
                "{tool}: {message}"
            );
        }

        let other = detail_call(
            "deposits",
            "42",
            DEPOSIT_LOOKUP_FAILED_CODE,
            openapi_error(WITHDRAWAL_LOOKUP_FAILED_CODE, "系统繁忙"),
        )
        .await
        .expect_err("still an error");
        assert_ne!(
            other.code,
            rmcp::model::ErrorCode::INVALID_PARAMS,
            "another tool's code is not this one's"
        );
    }

    /// The hand-built detail shapes match the declared output schemas, after
    /// the same null / empty stripping [`finish`] applies.
    #[test]
    fn detail_shapes_conform_to_their_output_schemas() {
        let mut deposit = shape_deposit_detail(&decode(json!({"id": "1", "order_id": "D1",
            "created_at": 1785916526, "updated_at": 1785916600, "account_at": 1785917000,
            "currency": "HKD", "amount": "1000", "receivable_amount": "0", "fee": "0",
            "state": "已驳回", "state_code": 5, "sub_state_code": 0, "remark": "r",
            "client_to_see_remark": true, "bank_operation_type_name": "FPS",
            "reference_no": "R", "can_cancel": false, "lb_bank_name": "HSBC",
            "lb_bank_account": "123456789", "lb_bank_user_name": "LB", "fps_account": "123",
            "user_bank_name": "BOC", "user_bank_account": "012345678901",
            "user_bank_swift_code": "BKCHHKHH", "modify_fields": ["name"],
            "vochers": [{"key": "k"}]})));
        strip_empty_strings(&mut deposit);
        strip_nulls(&mut deposit);
        crate::tools::tests::assert_conforms_to_output_schema(
            "deposit_detail",
            "deposit detail",
            &deposit,
        );

        let mut withdrawal = shape_withdrawal_detail(&decode(json!({"id": "88",
            "order_id": "W1", "created_at": 1785916526, "updated_at": 1785916600,
            "currency": "HKD", "amount": "5000", "fee": "0", "mmf_fee": "0", "state": 1,
            "state_description": "处理中", "admin_remark": "a", "statement_remark": "s",
            "payment_method": "FPS", "bank": "BOC", "bank_en": "Bank of China",
            "account": "012345678901", "swift_code": "BKCHHKHH", "can_edit_card": false,
            "can_edit_address": false,
            "items": [{"node": "apply", "title": "提交申请", "desc": "d", "state": 1,
                "time": 1785916526, "sub_items": [{"node": "n", "title": "t", "time": 1785916526}]},
                {"node": "remit", "title": "汇出", "state": 0, "estimate_time": 1786000000,
                "estimate_desc": "1 个工作日"}]})));
        strip_empty_strings(&mut withdrawal);
        strip_nulls(&mut withdrawal);
        crate::tools::tests::assert_conforms_to_output_schema(
            "withdrawal_detail",
            "withdrawal detail",
            &withdrawal,
        );
    }

    #[test]
    fn detail_ids_must_be_the_numeric_list_id() {
        assert_eq!(record_id("id", " 2275166 ").expect("digits"), "2275166");
        for bad in [
            "",
            "../withdrawals",
            "700.HK",
            "2275166/x",
            "最新",
            "12345678901234567890",
        ] {
            let err = record_id("id", bad).expect_err("rejected");
            assert!(
                err.message.contains("expected the numeric id"),
                "{bad}: {}",
                err.message
            );
        }
    }

    /// Decode an SDK type from JSON, as the SDK does upstream replies.
    fn decode<T>(value: Value) -> T
    where
        T: serde::de::DeserializeOwned,
    {
        serde_json::from_value(value).expect("fixture decodes into the SDK type")
    }

    /// The tool output for a shaped value (empties stripped), as JSON.
    fn output(mut value: Value) -> Value {
        strip_empty_strings(&mut value);
        strip_nulls(&mut value);
        value
    }

    #[test]
    fn mask_account_keeps_last_four() {
        assert_eq!(
            mask_account("012 345 678901"),
            "****8901",
            "spaces must be ignored"
        );
        assert_eq!(mask_account("12"), "****12", "short numbers stay whole");
    }

    #[test]
    fn shape_card_masks_labels_and_drops_personal_data() {
        // Shape of a real canary response (GetWithdrawCardV3), 2026-11-25.
        let mut card = json!({
            "id": "434810", "bank_id": "79", "account_type": "ALL",
            "account": "266382841694216", "region": "HONGKONG", "bank": "389 MOX Bank",
            "region_name": "香港地区银行", "witness_state": 1, "status": 1, "bind_state": 1,
            "bind_tip": "pending review", "country": "Hong Kong",
            "picture_urls": "[\"id/abc\"]", "payee_street": "Nathan Road",
            "payee_postcode": "000000", "name": "CHAN TAI MAN",
            "auth_list": [{
                "flow_id": "hk_edda", "name": "eDDA", "status": 3, "message": "bank rejected",
                "custom": "789", "id": "0", "created_at": "0", "need_sms": 0,
                "daily_max_count": "0", "max_amount_unlimited": false,
            }],
        });
        shape_card(&mut card);
        assert_eq!(card["account"], "****4216", "account must be masked");
        assert_eq!(card["country"], "Hong Kong", "country passes through");
        assert_eq!(card["verification"], "under_review", "status label");
        assert_eq!(card["witness"], "not_required", "witness label");
        assert_eq!(card["binding"], "bound", "bind label");
        for key in [
            "picture_urls",
            "payee_street",
            "payee_postcode",
            "name",
            "bank_id",
        ] {
            assert!(card.get(key).is_none(), "card field {key} must be dropped");
        }
        let auth = &card["auth_list"][0];
        assert_eq!(auth["authorization"], "failed", "auth status label");
        assert_eq!(auth["failure_reason"], "bank rejected", "message renamed");
        assert_eq!(auth["name"], "eDDA", "auth name is kept");
        for key in ["custom", "id", "created_at", "need_sms", "daily_max_count"] {
            assert!(auth.get(key).is_none(), "auth field {key} must be dropped");
        }
        assert_eq!(auth["max_amount_unlimited"], false, "limit flags are kept");
    }

    #[test]
    fn shape_card_keeps_unlabelled_codes() {
        let raw = json!({
            "id": "1", "account": "123456789", "status": 9, "witness_state": 2,
            "bind_state": 7, "support_witness": true,
            "auth_list": [
                {"flow_id": "hk_edda", "currency": "HKD", "status": 8},
                {"flow_id": "hk_edda", "currency": "USD", "status": 1},
            ],
        });
        let mut card = raw.clone();
        shape_card(&mut card);
        assert_eq!(card["status"], 9, "unknown card status keeps its code");
        assert!(card.get("verification").is_none(), "no label for code 9");
        assert_eq!(card["witness"], "pending", "known witness state labelled");
        assert!(
            card.get("witness_state").is_none(),
            "a labelled code is dropped"
        );
        assert_eq!(card["bind_state"], 7, "unknown bind state keeps its code");
        assert!(card.get("binding").is_none(), "no label for bind state 7");
        assert!(
            card.get("support_witness").is_none(),
            "display-only fields are dropped"
        );
        let unknown = &card["auth_list"][0];
        assert_eq!(unknown["status"], 8, "unknown auth status keeps its code");
        assert!(unknown.get("authorization").is_none(), "no label for 8");
        let known = &card["auth_list"][1];
        assert_eq!(known["authorization"], "authorized", "known auth labelled");
        assert!(known.get("status").is_none(), "a labelled code is dropped");

        let sdk_card: BankCard = decode(raw);
        let row = output(edda_row(&sdk_card, &sdk_card.auth_list[0]));
        assert_eq!(row["status"], 8, "edda row carries the unlabelled code");
        assert!(
            row.get("authorization").is_none(),
            "edda row has no label for it"
        );
        assert_eq!(row["bind_state"], 7, "edda row carries the raw bind state");
        assert!(
            row.get("card_binding").is_none(),
            "edda row has no binding label for 7"
        );
        let row = output(edda_row(&sdk_card, &sdk_card.auth_list[1]));
        assert!(
            row.get("status").is_none(),
            "edda row omits a labelled code"
        );
    }

    #[test]
    fn shape_edda_status_keeps_unlabelled_codes() {
        let apps: Vec<EddaApplication> = decode(json!([
            {"id": "1", "status": 6},
            {"id": "2", "status": 2},
        ]));
        let value = output(shape_edda_status(&apps));
        let apps = &value["applications"];
        assert_eq!(apps[0]["status"], 6, "unknown status keeps its code");
        assert!(apps[0].get("authorization").is_none(), "no label for 6");
        assert_eq!(apps[1]["authorization"], "authorizing", "known labelled");
        assert!(
            apps[1].get("status").is_none(),
            "a labelled code is dropped"
        );
    }

    #[test]
    fn edda_row_takes_card_context() {
        let card: BankCard = decode(json!({
            "id": "7", "bank": "HSBC", "account": "123456789", "bind_state": 1,
            "auth_list": [{"flow_id": "hk_edda", "currency": "HKD", "status": 1,
                "doc_reviewing": true}],
        }));
        let row = output(edda_row(&card, &card.auth_list[0]));
        assert_eq!(row["card_id"], "7", "card id carried over");
        assert_eq!(row["card_binding"], "bound", "binding label carried over");
        assert!(
            row.get("bind_state").is_none(),
            "a labelled bind state is dropped"
        );
        assert_eq!(row["account"], "****6789", "masked account carried over");
        assert_eq!(
            row["authorization"], "authorized",
            "auth label carried over"
        );
        assert_eq!(row["doc_reviewing"], true, "review flags carried over");
    }

    #[test]
    fn shape_edda_status_renames_the_message() {
        let apps: Vec<EddaApplication> = decode(json!([{"id": "1", "status": 3, "message": "x"}]));
        let listed = output(shape_edda_status(&apps));
        assert_eq!(
            listed["applications"][0]["authorization"], "failed",
            "list shape labelled"
        );
        assert_eq!(
            listed["applications"][0]["failure_reason"], "x",
            "message renamed"
        );
        assert_eq!(
            output(shape_edda_status(&[]))["applications"],
            json!([]),
            "empty stays empty"
        );
    }

    #[test]
    fn withdrawals_are_masked_and_allowlisted() {
        let item: Withdrawal = decode(json!({"id": "1", "state": 4,
            "bank_account": "012345678901", "fee": "5", "raw_state": 4,
            "payee_name": "CHAN TAI MAN"}));
        let resp = WithdrawalsResponse {
            list: vec![item],
            total: 1,
            has_more: false,
        };
        let value = output(shape_withdrawals(&resp, &[]));
        let item = &value["list"][0];
        assert_eq!(item["bank_account"], "****8901", "account masked");
        assert_eq!(item["fee"], "5", "allowlisted field kept");
        assert_eq!(item["state_label"], "remitted", "state labelled");
        assert!(item.get("payee_name").is_none(), "unknown field dropped");
        assert!(item.get("raw_state").is_none(), "raw_state dropped");
        assert_eq!(value["has_more"], false, "short page: no more");
    }

    #[test]
    fn deposits_summarize_vouchers() {
        let item: Deposit = decode(json!({"id": "1", "state_code": 1,
            "vouchers": [{"key": "k", "img_url": "https://x/y.png"}]}));
        let resp = DepositsResponse {
            items: vec![item],
            has_more: false,
        };
        let value = output(shape_deposits(&resp));
        let item = &value["items"][0];
        assert_eq!(item["voucher_count"], 1, "vouchers summarized");
        assert!(item.get("vouchers").is_none(), "voucher urls dropped");
        assert_eq!(item["state_label"], "credited", "state labelled");
    }

    #[test]
    fn shape_card_counts_review_days() {
        let mut card = json!({"id": 1, "status": 1, "created_at": "2020-01-01T00:00:00Z"});
        shape_card(&mut card);
        assert!(
            card["review_days"].as_i64().is_some_and(|d| d > 14),
            "review days computed"
        );
        let mut verified = json!({"id": 2, "status": 2, "created_at": "2020-01-01T00:00:00Z"});
        shape_card(&mut verified);
        assert!(
            verified.get("review_days").is_none(),
            "only cards under review"
        );
    }

    #[test]
    fn shape_transfer_cleans_a_real_record() {
        // Shape of a real canary transfer-in record, 2026-11-25.
        let mut record = json!({
            "id": "7053", "market_symbol": "US", "broker_id": "9", "account": "11222333444555",
            "created_at": "2026-11-25T09:59:06Z", "exec_at": "1970-01-01T00:00:00Z",
            "cancel_at": "1906-06-07T18:35:44Z", "app_state": "default", "state_code": 0,
            "cash": [], "stocks": [{"code": "AAPL", "name": "苹果", "amount": "100", "state": 0,
                "usi_attachments": ["k"], "is_reality": 0, "street_amount": "0"}],
        });
        shape_transfer_in(record.as_object_mut().expect("object"));
        assert_eq!(record["account"], "****4555", "other-broker account masked");
        assert!(record.get("exec_at").is_none(), "1970 placeholder dropped");
        assert!(
            record.get("cancel_at").is_none(),
            "pre-1970 placeholder dropped"
        );
        assert!(
            record["days_in_process"].as_i64().is_some_and(|d| d >= 0),
            "open: counted"
        );
        assert_eq!(
            record["user_notified_broker"], false,
            "default: not notified"
        );
        for key in ["cash", "market_symbol", "broker_id"] {
            assert!(record.get(key).is_none(), "{key} dropped");
        }
        let stock = &record["stocks"][0];
        assert!(stock.get("usi_attachments").is_none(), "proof keys dropped");
        assert!(stock.get("street_amount").is_none(), "bookkeeping dropped");
        assert_eq!(stock["name"], "苹果", "stock name kept");
        assert_eq!(
            stock["state_label"], "processing",
            "per-stock state labelled"
        );
    }

    #[test]
    fn shape_transfer_out_names_the_broker_like_transfer_in() {
        let record: StockTransferOut =
            decode(json!({"name_en": "Futu Securities", "state_code": 0}));
        let record = output(shape_transfer_out(&record));
        assert_eq!(record["broker_en"], "Futu Securities", "renamed");
        assert!(record.get("name_en").is_none(), "old name gone");
    }

    #[test]
    fn shape_transfer_completed_without_exec_date_stops_at_update() {
        let mut done = json!({"state_code": 3, "created_at": "2024-01-01T00:00:00Z",
            "exec_at": "0", "updated_at": "2024-01-06T00:00:00Z"});
        shape_transfer_in(done.as_object_mut().expect("object"));
        assert!(
            done.get("exec_at").is_none(),
            "raw \"0\" placeholder dropped"
        );
        assert_eq!(
            done["days_in_process"], 5,
            "completed: until the last update"
        );
    }

    #[test]
    fn display_account_masks_long_runs_only() {
        let resp = WithdrawalsResponse {
            list: decode(json!([{"display_bank_account": "012345678901"},
                {"display_bank_account": "尾号 0578"}])),
            total: 2,
            has_more: false,
        };
        let value = output(shape_withdrawals(&resp, &[]));
        assert_eq!(
            value["list"][0]["display_bank_account"], "****8901",
            "long run masked"
        );
        assert_eq!(
            value["list"][1]["display_bank_account"], "尾号 0578",
            "tail kept"
        );
    }

    #[test]
    fn shape_transfer_stops_the_clock_at_the_end() {
        let mut cancelled = json!({"state_code": 1, "created_at": "2024-01-01T00:00:00Z",
            "updated_at": "2024-01-11T00:00:00Z"});
        shape_transfer_in(cancelled.as_object_mut().expect("object"));
        assert_eq!(
            cancelled["days_in_process"], 10,
            "cancelled: until the last update"
        );
        assert_eq!(cancelled["state_label"], "cancelled", "state labelled");

        let mut done = json!({"state_code": 3, "created_at": "2024-01-01T00:00:00Z",
            "exec_at": "2024-01-04T00:00:00Z", "app_state": "noticed",
            "name": "CHAN TAI MAN", "attachments": "[\"ai/x\"]",
            "stocks": [{"code": "700", "name": "Tencent"}]});
        shape_transfer_in(done.as_object_mut().expect("object"));
        assert_eq!(done["days_in_process"], 3, "executed: until execution");
        assert_eq!(done["user_notified_broker"], true, "notified flag");
        assert!(done.get("name").is_none(), "holder name dropped");
        assert!(done.get("attachments").is_none(), "proof keys dropped");
        assert_eq!(done["stocks"][0]["name"], "Tencent", "stock name kept");

        let rejected: StockTransferOut =
            decode(json!({"state_code": 7, "created_at": "2024-01-01T00:00:00Z"}));
        let rejected = output(shape_transfer_out(&rejected));
        assert!(
            rejected.get("days_in_process").is_none(),
            "no end date: no count"
        );

        let open: StockTransferOut =
            decode(json!({"state_code": 1, "created_at": "2024-01-01T00:00:00Z"}));
        let open = output(shape_transfer_out(&open));
        assert!(
            open["days_in_process"].as_i64().is_some_and(|d| d > 300),
            "open: until now"
        );
    }

    #[test]
    fn date_range_converts_and_rejects() {
        let (s, e) = date_range(Some("2026-01-01"), Some("2026-01-01")).expect("valid dates");
        assert_eq!(
            s.map(OffsetDateTime::unix_timestamp),
            Some(1_767_196_800),
            "start of day, Hong Kong"
        );
        assert_eq!(
            e.map(OffsetDateTime::unix_timestamp),
            Some(1_767_283_199),
            "end of day, Hong Kong"
        );
        assert!(
            date_range(Some("yesterday"), None).is_err(),
            "bad date rejected"
        );
    }

    #[test]
    fn days_between_counts_whole_days() {
        assert_eq!(
            days_between("2026-11-01T00:00:00Z", Some("2026-11-04T12:00:00Z")),
            Some(3),
            "partial days are dropped"
        );
        assert_eq!(
            days_between("not a date", None),
            None,
            "bad input is skipped"
        );
    }

    #[test]
    fn deposit_page_size_caps_at_what_upstream_honours() {
        assert_eq!(deposit_page_size(None), 20, "default page size");
        assert_eq!(deposit_page_size(Some(5)), 5, "small size kept");
        assert_eq!(deposit_page_size(Some(0)), 1, "zero raised to one");
        assert_eq!(
            deposit_page_size(Some(50)),
            20,
            "above 20 upstream falls back to 10 rows, so cap at 20"
        );
    }

    /// Every published filter value is one the parsers take, and the
    /// transfer-state enums are exactly the labelled codes.
    #[test]
    fn every_advertised_filter_value_parses() {
        for value in DEPOSIT_STATES_VALUES {
            assert!(
                deposit_states(value).is_ok_and(|states| !states.is_empty()),
                "advertised deposit state {value} must parse"
            );
        }
        let labels = |table: &[(i64, &'static str)]| {
            let mut labels: Vec<&str> = table.iter().map(|(_, label)| *label).collect();
            labels.sort_unstable();
            labels
        };
        let sorted = |values: &[&'static str]| {
            let mut values = values.to_vec();
            values.sort_unstable();
            values
        };
        assert_eq!(sorted(TRANSFER_IN_STATE_VALUES), labels(TRANSFER_IN_STATE));
        assert_eq!(
            sorted(TRANSFER_OUT_STATE_VALUES),
            labels(TRANSFER_OUT_STATE)
        );
        for (code, label) in TRANSFER_OUT_STATE {
            let mapped = transfer_state_code(label, TRANSFER_OUT_STATE)
                .unwrap_or_else(|e| panic!("label {label} must map: {}", e.message));
            assert_eq!(i64::from(mapped), *code, "label {label} must map to {code}");
            assert!(
                transfer_out_state(mapped).is_ok(),
                "label {label} must be a documented transfer-out state"
            );
        }
        assert_eq!(
            transfer_state_code("6", TRANSFER_OUT_STATE).ok(),
            Some(6),
            "a numeric code is still accepted"
        );
        assert!(
            transfer_state_code("done", TRANSFER_OUT_STATE).is_err(),
            "an unknown label is rejected"
        );
    }

    #[test]
    fn transfer_out_state_rejects_undocumented_codes() {
        assert_eq!(
            transfer_out_state(6).ok(),
            Some(StockTransferOutState::Failed),
            "documented code"
        );
        assert!(transfer_out_state(9).is_err(), "undocumented code");
    }
}

#[cfg(test)]
mod cs_prd_tests {
    //! Fields the customer-service flows and skills read (PRD「AI 客服工具接入」
    //! V1.5, 3.1.1 and 3.10): `status` Pending / Finished / Failed on deposits
    //! and withdrawals, `bank_name` and `account_number` on withdrawals.

    use super::*;
    use serde_json::json;

    fn codes(states: &str) -> String {
        deposit_states(states)
            .expect("valid states")
            .into_iter()
            .map(|s| i32::from(s).to_string())
            .collect::<Vec<_>>()
            .join(",")
    }

    #[test]
    fn deposit_status_covers_every_state() {
        let statuses: Vec<_> = (0..=5).map(deposit_status).collect();
        assert_eq!(
            statuses,
            [
                Some("Pending"),
                Some("Finished"),
                Some("Failed"),
                Some("Failed"),
                Some("Failed"),
                Some("Failed")
            ]
        );
        assert_eq!(deposit_status(9), None, "an unknown code gets no status");
    }

    #[test]
    fn every_withdrawal_state_has_a_status() {
        for (code, label) in WITHDRAWAL_STATE {
            let code = i32::try_from(*code).expect("small code");
            assert!(
                withdrawal_status(code).is_some(),
                "{code} {label} needs a status"
            );
        }
        assert_eq!(withdrawal_status(4), Some("Finished"));
        assert_eq!(withdrawal_status(2), Some("Failed"), "rejected");
        assert_eq!(withdrawal_status(8), Some("Pending"), "large-amount review");
    }

    #[test]
    fn states_filter_accepts_codes_and_status_values() {
        assert_eq!(codes("1"), "1");
        assert_eq!(codes("Pending"), "0");
        assert_eq!(codes("finished, Failed"), "1,2,3,4,5");
        assert_eq!(codes("2,Failed"), "2,3,4,5", "no duplicates");
        assert_eq!(codes("credited,rejected"), "1,5", "state labels");
        assert!(deposit_states("Done").is_err());
        assert!(
            deposit_states("9").is_err(),
            "an undocumented code is rejected, not dropped"
        );
    }

    #[test]
    fn withdrawals_get_status_and_payee_bank() {
        let resp = WithdrawalsResponse {
            list: serde_json::from_value(json!([
                {"id": "1", "state": 4, "bank_account": "012345678901"},
                {"id": "2", "state": 1, "bank_account": "55550000"},
                {"id": "3", "state": 5}
            ]))
            .expect("withdrawals decode"),
            total: 3,
            has_more: false,
        };
        let cards: Vec<BankCard> = serde_json::from_value(json!([
            {"bank": "HSBC", "account": "88888901"},
            {"bank": "BOC", "account": "1111"},
        ]))
        .expect("cards decode");
        let mut value = shape_withdrawals(&resp, &cards);
        strip_nulls(&mut value);
        let list = value["list"].as_array().expect("list");
        assert_eq!(list[0]["status"], "Finished");
        assert_eq!(list[0]["bank_name"], "HSBC");
        assert_eq!(list[0]["account_number"], "****8901");
        assert_eq!(list[1]["status"], "Pending");
        assert!(
            list[1].get("bank_name").is_none(),
            "no matching card: no bank"
        );
        assert_eq!(list[1]["account_number"], "****0000");
        assert_eq!(list[2]["status"], "Failed");
        assert!(list[2].get("account_number").is_none());
    }

    #[test]
    fn deposits_get_status() {
        let resp = DepositsResponse {
            items: serde_json::from_value(json!([
                {"id": "1", "state_code": 0},
                {"id": "2", "state_code": 3}
            ]))
            .expect("deposits decode"),
            has_more: false,
        };
        let value = shape_deposits(&resp);
        assert_eq!(value["items"][0]["status"], "Pending");
        assert_eq!(
            value["items"][1]["status"], "Failed",
            "cancelled is not Finished"
        );
    }

    #[test]
    fn transfer_params_ask_for_every_state_by_default() {
        let state_of = |state: Option<&str>| {
            let p = StockTransferInParam {
                market: None,
                state: state.map(str::to_string),
                start_time: None,
                end_time: None,
                page: None,
                page_size: None,
            };
            transfer_params(&p, "lb".to_string())
                .expect("params build")
                .into_iter()
                .find(|(key, _)| *key == "state")
                .map(|(_, value)| value)
        };
        assert_eq!(
            state_of(None).as_deref(),
            Some("-1"),
            "no state filter must send -1, not leave upstream to read 0 (submitted)"
        );
        assert_eq!(
            state_of(Some("3")).as_deref(),
            Some("3"),
            "a code is sent as is"
        );
        for (code, label) in TRANSFER_IN_STATE {
            assert_eq!(
                state_of(Some(label)),
                Some(code.to_string()),
                "label {label} must be sent as its code"
            );
        }
    }
}

#[cfg(test)]
mod golden_tests {
    //! The output of each SDK-backed tool for a full upstream reply, against
    //! the output the raw gateway path produced for the same reply before the
    //! tools moved to the SDK (`*.expected.json`, generated by that code).
    //! Key order is not compared: it followed upstream's field order.

    use super::*;
    use crate::tools::support::http_client::localize_hong_kong;

    fn fixture(name: &str) -> Value {
        let path = format!(
            "{}/src/tools/fixtures/account/{name}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let text = std::fs::read_to_string(&path).expect("fixture file exists");
        serde_json::from_str(&text).expect("fixture is JSON")
    }

    /// The tool output for a shaped value, as `finish` renders it.
    fn rendered(mut value: Value) -> Value {
        strip_empty_strings(&mut value);
        strip_nulls(&mut value);
        localize_hong_kong(&mut value);
        value
    }

    fn cards() -> Vec<BankCard> {
        serde_json::from_value(fixture("bank_cards")["list"].clone()).expect("cards decode")
    }

    #[test]
    fn edda_authorizations_match_the_raw_path() {
        assert_eq!(
            rendered(edda_output(&cards())),
            fixture("edda_authorizations.expected")
        );
    }

    #[test]
    fn edda_status_matches_the_raw_path() {
        let apps: Vec<EddaApplication> =
            serde_json::from_value(fixture("edda_status")["list"].clone()).expect("decode");
        assert_eq!(
            rendered(shape_edda_status(&apps)),
            fixture("edda_status.expected")
        );
    }

    #[test]
    fn stock_transfers_out_match_the_raw_path() {
        let records: Vec<StockTransferOut> =
            serde_json::from_value(fixture("stock_transfers_out")["records"].clone())
                .expect("decode");
        assert_eq!(
            rendered(shape_transfers_out(&records)),
            fixture("stock_transfers_out.expected")
        );
    }

    #[test]
    fn withdrawals_match_the_raw_path() {
        let resp: WithdrawalsResponse =
            serde_json::from_value(fixture("withdrawals")).expect("decode");
        assert!(!resp.has_more, "3 records of a 20-record page");
        assert_eq!(
            rendered(shape_withdrawals(&resp, &cards())),
            fixture("withdrawals.expected")
        );
    }

    #[test]
    fn deposits_match_the_raw_path() {
        let resp: DepositsResponse = serde_json::from_value(fixture("deposits")).expect("decode");
        assert_eq!(
            rendered(shape_deposits(&resp)),
            fixture("deposits.expected")
        );
    }
}
