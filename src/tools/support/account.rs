//! Shared plumbing for the AP account tools that read through the SDK's
//! `AssetContext` (eDDA, stock transfers out, deposits, withdrawals, reward
//! records, coupons, coupon orders).
//!
//! These tools used to shape the gateway's raw JSON, and their output is a
//! contract: the helpers here render the SDK's typed values back the way that
//! JSON read — amounts as the decimal text upstream sends, status codes as
//! their raw numbers, times in Hong Kong time (`+08:00`).

use std::future::Future;

use rmcp::ErrorData as McpError;
use rust_decimal::Decimal;
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::error::Error;

/// Attempts [`sdk_call_paced`] makes before giving up on a rate limit.
const PACED_ATTEMPTS: usize = 3;

/// Await an SDK call, mapping its error the way the raw gateway path did.
pub async fn sdk_call<T, Fut>(call: Fut) -> Result<T, McpError>
where
    Fut: Future<Output = longbridge::Result<T>>,
{
    Ok(call.await.map_err(Error::longbridge)?)
}

/// [`sdk_call`] for a tool that sends several requests to the same route in
/// one call (paging, or one request per order type). The gateway rate-limits
/// these routes to about one call a second per member, so a rate-limited
/// request waits the delay the upstream suggests and is retried here,
/// instead of failing the whole tool call.
pub async fn sdk_call_paced<T, F, Fut>(mut call: F) -> Result<T, McpError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = longbridge::Result<T>>,
{
    let mut attempt = 1;
    loop {
        match sdk_call(call()).await {
            Err(err) if attempt < PACED_ATTEMPTS && crate::tools::is_backoff(&err) => {
                tokio::time::sleep(crate::tools::rate_limit_delay(&err)).await;
                attempt += 1;
            }
            result => return result,
        }
    }
}

/// A time as RFC3339 in Hong Kong time (`2026-11-25T17:59:06+08:00`), `null`
/// when unset.
pub fn hk_time(time: Option<OffsetDateTime>) -> Value {
    time.and_then(|t| t.to_offset(time::macros::offset!(+8)).format(&Rfc3339).ok())
        .map_or(Value::Null, Value::String)
}

/// A decimal as the text upstream sends (`"5000.00"`), `null` when unset.
pub fn decimal_text(value: Option<Decimal>) -> Value {
    value.map_or(Value::Null, |d| Value::String(d.to_string()))
}

/// A decimal as a JSON number, for the reward-center amounts upstream sends
/// as numbers; `null` when unset.
pub fn decimal_number(value: Option<Decimal>) -> Value {
    value
        .and_then(|d| serde_json::from_str::<Value>(&d.to_string()).ok())
        .filter(Value::is_number)
        .unwrap_or(Value::Null)
}

/// A raw status code, `null` when upstream sent none.
pub fn code(raw: Option<i32>) -> Value {
    raw.map_or(Value::Null, Value::from)
}

/// The name of a raw status code in `names`, or `None` for an unknown code.
pub fn code_name(raw: Option<i32>, names: &[(i64, &'static str)]) -> Option<&'static str> {
    let code = i64::from(raw?);
    names
        .iter()
        .find_map(|(c, name)| (*c == code).then_some(*name))
}

/// `(label, code)` for a status code: the label when the code has one (the
/// code is then left out), else the raw code alone, so an undocumented code
/// is still shown.
pub fn labelled(raw: Option<i32>, names: &[(i64, &'static str)]) -> (Value, Value) {
    match code_name(raw, names) {
        Some(name) => (Value::from(name), Value::Null),
        None => (Value::Null, code(raw)),
    }
}

/// Whole days between two times (`to` defaults to now), never negative.
pub fn days_between(from: OffsetDateTime, to: Option<OffsetDateTime>) -> i64 {
    (to.unwrap_or_else(OffsetDateTime::now_utc) - from)
        .whole_days()
        .max(0)
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;

    fn dec(text: &str) -> Option<Decimal> {
        Some(Decimal::from_str(text).expect("valid decimal literal"))
    }

    #[test]
    fn decimals_keep_their_text_and_numbers() {
        assert_eq!(decimal_text(dec("5000.00")), "5000.00", "scale kept");
        assert_eq!(decimal_text(None), Value::Null, "unset");
        assert_eq!(
            decimal_number(dec("38.5")),
            serde_json::json!(38.5),
            "float"
        );
        assert_eq!(
            decimal_number(dec("100")),
            serde_json::json!(100),
            "integer"
        );
    }

    #[test]
    fn hk_time_renders_hong_kong_time() {
        let t = OffsetDateTime::from_unix_timestamp(1_764_064_746).expect("valid time");
        assert_eq!(hk_time(Some(t)), "2025-11-25T17:59:06+08:00", "UTC+8");
        assert_eq!(hk_time(None), Value::Null, "unset");
    }

    #[test]
    fn labelled_keeps_unknown_codes() {
        let names = &[(1, "bound")];
        assert_eq!(
            labelled(Some(1), names),
            (Value::from("bound"), Value::Null),
            "known code labelled"
        );
        assert_eq!(
            labelled(Some(7), names),
            (Value::Null, Value::from(7)),
            "unknown code kept raw"
        );
        assert_eq!(labelled(None, names), (Value::Null, Value::Null), "no code");
    }
}
