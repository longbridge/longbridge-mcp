//! Date-only fields in ISO `yyyy-mm-dd`, whatever shape upstream sends.
//!
//! Upstream endpoints spell a calendar date many ways — `20261201`,
//! `2026.12.01`, `2026/12/01`, a few as a bare integer, and in English
//! (the default language) `12/01/2026` and `Dec 1, 2026`. A model then has to
//! learn each tool's format before it can compare or sort dates, and a `_jq`
//! filter written for one tool breaks on the next. Every successful tool
//! result is normalized here, before `_jq` runs, so all of them read
//! `2026-12-01`.
//!
//! Only fields whose name says they hold a date or a time are touched (a name
//! with a `date`, `dates` or `dt` word between underscores, one ending in `_at`,
//! or `fp_start` / `fp_end`),
//! and only values that are exactly one of those date-only shapes and a real
//! calendar date. Timestamps (RFC 3339 or epoch seconds), periods (`2026Q3`),
//! years and anything else pass through unchanged.

use serde_json::Value;

/// Rewrite every date-only field in `value`, at any depth, to `yyyy-mm-dd`.
/// Returns whether anything changed.
pub fn normalize(value: &mut Value) -> bool {
    match value {
        Value::Object(map) => {
            let mut changed = false;
            for (key, field) in map.iter_mut() {
                changed |= if is_date_key(key) {
                    // An `_at` number is epoch time or an undocumented raw
                    // value (`pi_end_at`), never a yyyymmdd date.
                    normalize_date_field(field, !key.ends_with("_at"))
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

/// Whether serializing `value` again could change a number: an integer too
/// large for `u64`/`i64` (or written with an exponent) is held as `f64`, exact
/// only up to 2^53.
pub fn loses_precision(value: &Value) -> bool {
    const EXACT: f64 = 9_007_199_254_740_992.0;
    match value {
        Value::Number(number) => number
            .as_f64()
            .is_some_and(|f| number.is_f64() && f.fract() == 0.0 && f.abs() >= EXACT),
        Value::Array(items) => items.iter().any(loses_precision),
        Value::Object(map) => map.values().any(loses_precision),
        _ => false,
    }
}

/// A field name that can hold a calendar date: one with a `date`, `dates` or
/// `dt` word (`date`, `ex_date`, `date_format`, `expiry_dates`, `ipo_dt`, not
/// `update_time`), one ending in `_at` (mostly timestamps, which no date shape
/// matches; a few carry a bare date), or the fiscal period bounds.
fn is_date_key(key: &str) -> bool {
    key.split('_')
        .any(|word| matches!(word, "date" | "dates" | "dt"))
        || key.ends_with("_at")
        || key == "fp_start"
        || key == "fp_end"
}

/// A date field's value: a date string, an integer when `numbers` allows it,
/// or an array of them.
fn normalize_date_field(field: &mut Value, numbers: bool) -> bool {
    let iso = match field {
        Value::String(text) => iso_date(text),
        Value::Number(number) if numbers => number.as_u64().and_then(|n| iso_date(&n.to_string())),
        Value::Number(_) => None,
        Value::Array(items) => {
            return items.iter_mut().fold(false, |changed, item| {
                normalize_date_field(item, numbers) | changed
            });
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

/// `20261201`, `2026.12.01`, `2026/12/01`, `12/01/2026` or `Dec 1, 2026` as
/// `2026-12-01`; `None` for anything else, including an ISO date already and
/// an impossible date. A slashed date with the year last is month first, as
/// upstream writes it in English.
pub fn iso_date(text: &str) -> Option<String> {
    let (year, month, day) = date_parts(text)?;
    let iso = format!("{year}-{month}-{day}");
    time::Date::parse(
        &iso,
        time::macros::format_description!("[year]-[month]-[day]"),
    )
    .ok()
    .map(|_| iso)
}

/// The year, month and day of a date in one of the upstream shapes, each
/// zero-padded and all digits, not yet checked to be a real date.
fn date_parts(text: &str) -> Option<(String, String, String)> {
    // Every shape is ASCII; slicing localized text ("12天前") by byte
    // offsets would split a character and panic.
    if !text.is_ascii() {
        return None;
    }
    let bytes = text.as_bytes();
    let (year, month, day) = match bytes.len() {
        8 => (&text[0..4], &text[4..6], &text[6..8]),
        10 if matches!(bytes[4], b'.' | b'/') && bytes[7] == bytes[4] => {
            (&text[0..4], &text[5..7], &text[8..10])
        }
        10 if bytes[2] == b'/' && bytes[5] == b'/' => (&text[6..10], &text[0..2], &text[3..5]),
        _ => return english_date(text),
    };
    [year, month, day]
        .iter()
        .all(|part| part.bytes().all(|b| b.is_ascii_digit()))
        .then(|| (year.to_string(), month.to_string(), day.to_string()))
}

/// `Dec 1, 2026` or `Dec 21, 2026`.
fn english_date(text: &str) -> Option<(String, String, String)> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (month, rest) = text.split_once(' ')?;
    let (day, year) = rest.split_once(", ")?;
    let month = MONTHS.iter().position(|name| *name == month)? + 1;
    let valid = |part: &str, lens: &[usize]| {
        lens.contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit())
    };
    (valid(day, &[1, 2]) && valid(year, &[4])).then(|| {
        (
            year.to_string(),
            format!("{month:02}"),
            format!("{:0>2}", day),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::{iso_date, loses_precision, normalize};

    #[test]
    fn every_upstream_date_shape_becomes_iso() {
        assert_eq!(iso_date("20261201").as_deref(), Some("2026-12-01"));
        assert_eq!(iso_date("2026.12.01").as_deref(), Some("2026-12-01"));
        assert_eq!(iso_date("2026/12/01").as_deref(), Some("2026-12-01"));
        assert_eq!(iso_date("05/18/2026").as_deref(), Some("2026-05-18"));
        assert_eq!(iso_date("Dec 21, 2026").as_deref(), Some("2026-12-21"));
        assert_eq!(iso_date("Dec 1, 2026").as_deref(), Some("2026-12-01"));
        for other in [
            "18/05/2026",
            "Dez 21, 2026",
            "Dec 21 2026",
            "2026.12.31 (EST)",
            "12天前",
            "Q1财报",
            "2 天前",
            "2026年12月1日",
            "Today 2026.12.22 (EST)",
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
            "risk": {"pi_end_at": 20271231},
            "fund": {"last_update_time": "20261218", "update_count": 20261201},
            "rating": {"updated_at": "Dec 21, 2026", "created_at": "2026-12-21T09:56:04Z", "end_at": "1641484800"},
            "nav": [{"date_format": "2026.12.18", "fp_start": "2026.06.30", "filing_date": "09/30/2026"}],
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
            value["rating"]["updated_at"], "2026-12-21",
            "a bare date in an _at field"
        );
        assert_eq!(
            value["rating"]["created_at"], "2026-12-21T09:56:04Z",
            "timestamps stay"
        );
        assert_eq!(
            value["rating"]["end_at"], "1641484800",
            "epoch seconds stay"
        );
        assert_eq!(value["nav"][0]["date_format"], "2026-12-18");
        assert_eq!(value["nav"][0]["fp_start"], "2026-06-30");
        assert_eq!(value["nav"][0]["filing_date"], "2026-09-30");
        assert_eq!(
            value["expiry_dates"][0], "2026-12-18",
            "a list of dates too"
        );
        assert_eq!(value["report_date"], "2026-06-01");
        assert_eq!(value["submitted_at"], "2026-12-01T09:30:00Z");
        assert_eq!(value["period"], "20261231", "only date-named fields");
    }

    #[test]
    fn huge_integers_are_flagged() {
        let parse = |text: &str| serde_json::from_str::<serde_json::Value>(text).expect("json");
        assert!(loses_precision(&parse(
            r#"{"id": 123456789012345678901234, "date": "20261201"}"#
        )));
        assert!(!loses_precision(&parse(
            r#"{"id": 18446744073709551615, "price": 1.25}"#
        )));
        assert!(!loses_precision(&parse(r#"[{"n": -9223372036854775808}]"#)));
    }

    #[test]
    fn an_iso_result_is_reported_unchanged() {
        let mut value = serde_json::json!([{"date": "2026-12-01"}, {"trade_days": ["2026-12-01"]}]);
        assert!(!normalize(&mut value));
    }
}
