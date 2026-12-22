//! Date-only fields in ISO `yyyy-mm-dd`, whatever shape upstream sends.
//!
//! Upstream endpoints spell a calendar date three ways — `20261201`,
//! `2026.12.01`, `2026/12/01` — and a few as a bare integer. A model then has to
//! learn each tool's format before it can compare or sort dates, and a `_jq`
//! filter written for one tool breaks on the next. Every successful tool
//! result is normalized here, before `_jq` runs, so all of them read
//! `2026-12-01`.
//!
//! Only fields whose name says they hold a date are touched (`date`, `dt`, or a
//! name ending in `_date`, `_dates` or `_dt`), and only values that are one of those shapes and a
//! real calendar date. Timestamps, periods (`2026Q3`), years and anything else
//! pass through unchanged.

use serde_json::Value;

/// Rewrite every date-only field in `value`, at any depth, to `yyyy-mm-dd`.
/// Returns whether anything changed.
pub fn normalize(value: &mut Value) -> bool {
    match value {
        Value::Object(map) => {
            let mut changed = false;
            for (key, field) in map.iter_mut() {
                changed |= if is_date_key(key) {
                    normalize_date_field(field)
                } else {
                    normalize(field)
                };
            }
            changed
        }
        Value::Array(items) => items
            .iter_mut()
            .fold(false, |changed, item| normalize(item) | changed),
        _ => false,
    }
}

/// A field name that holds a calendar date.
fn is_date_key(key: &str) -> bool {
    key == "date"
        || key == "dt"
        || key.ends_with("_date")
        || key.ends_with("_dates")
        || key.ends_with("_dt")
}

/// A date field's value: a date string or integer, or an array of them.
fn normalize_date_field(field: &mut Value) -> bool {
    let iso = match field {
        Value::String(text) => iso_date(text),
        Value::Number(number) => number.as_u64().and_then(|n| iso_date(&n.to_string())),
        Value::Array(items) => {
            return items
                .iter_mut()
                .fold(false, |changed, item| normalize_date_field(item) | changed);
        }
        other => return normalize(other),
    };
    match iso {
        Some(iso) => {
            *field = Value::String(iso);
            true
        }
        None => false,
    }
}

/// `20261201`, `2026.12.01` or `2026/12/01` as `2026-12-01`; `None` for
/// anything else, including an ISO date already and an impossible date.
pub fn iso_date(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let digits = match bytes.len() {
        8 => text.to_string(),
        10 if matches!(bytes[4], b'.' | b'/') && bytes[7] == bytes[4] => {
            format!("{}{}{}", &text[0..4], &text[5..7], &text[8..10])
        }
        _ => return None,
    };
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let iso = format!("{}-{}-{}", &digits[0..4], &digits[4..6], &digits[6..8]);
    time::Date::parse(
        &iso,
        time::macros::format_description!("[year]-[month]-[day]"),
    )
    .ok()
    .map(|_| iso)
}

#[cfg(test)]
mod tests {
    use super::{iso_date, normalize};

    #[test]
    fn every_upstream_date_shape_becomes_iso() {
        assert_eq!(iso_date("20261201").as_deref(), Some("2026-12-01"));
        assert_eq!(iso_date("2026.12.01").as_deref(), Some("2026-12-01"));
        assert_eq!(iso_date("2026/12/01").as_deref(), Some("2026-12-01"));
        for other in [
            "2026-12-01",
            "20261341",
            "2026.1.1",
            "2026.12/01",
            "1764547200",
            "",
            "N/A",
        ] {
            assert_eq!(iso_date(other), None, "{other:?} is left alone");
        }
    }

    #[test]
    fn only_date_fields_are_rewritten_at_any_depth() {
        let mut value = serde_json::json!({
            "list": [{"record_date": "2026.12.01", "ex_date": "20261201", "payment_date": ""}],
            "items": [{"date": "20261203", "date_type": "Payment Date", "id": "20261203"}],
            "statements": {"list": [{"dt": 20240115, "file_key": "k"}]},
            "ipo": {"ipo_dt": "20261210"},
            "expiry_dates": ["20261218"],
            "report_date": "2026-06-01",
            "submitted_at": "2026-12-01T09:30:00Z",
            "period": "20261231",
        });
        assert!(normalize(&mut value));
        assert_eq!(value["list"][0]["record_date"], "2026-12-01");
        assert_eq!(value["list"][0]["ex_date"], "2026-12-01");
        assert_eq!(
            value["list"][0]["payment_date"], "",
            "an empty date stays empty"
        );
        assert_eq!(value["items"][0]["date"], "2026-12-03");
        assert_eq!(value["items"][0]["date_type"], "Payment Date");
        assert_eq!(
            value["items"][0]["id"], "20261203",
            "an id that looks like a date is not one"
        );
        assert_eq!(
            value["statements"]["list"][0]["dt"], "2024-01-15",
            "an integer date too"
        );
        assert_eq!(value["ipo"]["ipo_dt"], "2026-12-10");
        assert_eq!(
            value["expiry_dates"][0], "2026-12-18",
            "a list of dates too"
        );
        assert_eq!(value["report_date"], "2026-06-01");
        assert_eq!(value["submitted_at"], "2026-12-01T09:30:00Z");
        assert_eq!(value["period"], "20261231", "only date-named fields");
    }

    #[test]
    fn an_iso_result_is_reported_unchanged() {
        let mut value = serde_json::json!([{"date": "2026-12-01"}, {"trade_days": ["2026-12-01"]}]);
        assert!(!normalize(&mut value));
    }
}
