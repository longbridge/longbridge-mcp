//! Date-only fields in ISO `yyyy-mm-dd`, whatever shape upstream sends.
//!
//! Upstream endpoints spell a calendar date many ways — `20261201`,
//! `2026.12.01`, `2026/12/01`, a few as a bare integer, `Dec 1, 2026`,
//! `2026 年 12 月 1 日`, and a
//! slashed date with the year last whose order follows the response language:
//! `12/01/2026` in English, `01/12/2026` in Traditional Chinese (see
//! [`YearLast`]). A model then has to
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

use longbridge::Language;
use serde_json::Value;
use time::Date;
use time::macros::format_description;

/// How upstream orders a slashed date with the year last, which follows the
/// language it answers in (same endpoint, `institution_rating_detail`):
/// `12/24/2021` in English, `24/12/2021` in Traditional Chinese, while
/// Simplified Chinese writes `2021/12/24`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YearLast {
    /// `mm/dd/yyyy`.
    MonthFirst,
    /// `dd/mm/yyyy`.
    DayFirst,
    /// Not a shape this language uses: such a value is left alone rather
    /// than guessed.
    Unknown,
}

impl YearLast {
    /// The order upstream uses when it answers in `language`.
    pub fn for_language(language: Language) -> Self {
        match language {
            Language::EN => Self::MonthFirst,
            Language::ZH_HK => Self::DayFirst,
            Language::ZH_CN => Self::Unknown,
        }
    }
}

/// Rewrite every date-only field in `value`, at any depth, to `yyyy-mm-dd`,
/// reading a slashed date with the year last in `order`. Returns whether
/// anything changed.
pub fn normalize(value: &mut Value, order: YearLast) -> bool {
    match value {
        Value::Object(map) => {
            let mut changed = false;
            for (key, field) in map.iter_mut() {
                changed |= if is_date_key(key) {
                    // An `_at` number is epoch time or an undocumented raw
                    // value (`pi_end_at`), never a yyyymmdd date.
                    normalize_date_field(field, !key.ends_with("_at"), order)
                } else {
                    normalize(field, order)
                };
            }
            changed
        }
        Value::Array(items) => items
            .iter_mut()
            .fold(false, |changed, item| normalize(item, order) | changed),
        _ => false,
    }
}

/// Whether JSON `text` could hold a field [`normalize`] rewrites: a key
/// naming a date (`date`, `dt`), ending in `_at`, or a fiscal period bound.
/// A cheap test on the raw text, so a large result without one is not parsed.
pub fn may_hold_dates(text: &str) -> bool {
    // Keys as they appear in JSON text: `"date…"`, `…_date…`, `"dt"`,
    // `"dt_…`, `…_dt"`, `…_dt_…`, `…_at"`; `update_time` matches none.
    [
        "\"date", "_date", "\"dt\"", "\"dt_", "_dt\"", "_dt_", "_at\"", "fp_start", "fp_end",
    ]
    .iter()
    .any(|needle| text.contains(needle))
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
fn normalize_date_field(field: &mut Value, numbers: bool, order: YearLast) -> bool {
    let iso = match field {
        Value::String(text) => iso_date(text, order),
        Value::Number(number) if numbers => number
            .as_u64()
            .and_then(|n| iso_date(&n.to_string(), order)),
        Value::Number(_) => None,
        Value::Array(items) => {
            return items.iter_mut().fold(false, |changed, item| {
                normalize_date_field(item, numbers, order) | changed
            });
        }
        other => return normalize(other, order),
    };
    match iso {
        Some(iso) => {
            *field = Value::String(iso);
            true
        }
        None => false,
    }
}

/// `20261201`, `2026.12.01`, `2026/12/01`, `Dec 1, 2026` or a slashed date
/// with the year last read in `order` as `2026-12-01`; `None` for anything
/// else, including an ISO date already and an impossible date.
pub fn iso_date(text: &str, order: YearLast) -> Option<String> {
    let (year, month, day) = date_parts(text, order)?;
    let iso = format!("{year}-{month}-{day}");
    Date::parse(&iso, format_description!("[year]-[month]-[day]"))
        .ok()
        .map(|_| iso)
}

/// The year, month and day of a date in one of the upstream shapes, each
/// zero-padded and all digits, not yet checked to be a real date.
fn date_parts(text: &str, order: YearLast) -> Option<(String, String, String)> {
    // The other shapes are ASCII; slicing localized text ("12天前") by byte
    // offsets would split a character and panic.
    if !text.is_ascii() {
        return chinese_date(text);
    }
    let bytes = text.as_bytes();
    let (year, month, day) = match bytes.len() {
        8 => (&text[0..4], &text[4..6], &text[6..8]),
        10 if matches!(bytes[4], b'.' | b'/') && bytes[7] == bytes[4] => {
            (&text[0..4], &text[5..7], &text[8..10])
        }
        10 if bytes[2] == b'/' && bytes[5] == b'/' => match order {
            YearLast::MonthFirst => (&text[6..10], &text[0..2], &text[3..5]),
            YearLast::DayFirst => (&text[6..10], &text[3..5], &text[0..2]),
            YearLast::Unknown => return None,
        },
        _ => return english_date(text),
    };
    [year, month, day]
        .iter()
        .all(|part| part.bytes().all(|b| b.is_ascii_digit()))
        .then(|| (year.to_string(), month.to_string(), day.to_string()))
}

/// `2026 年 12 月 1 日` or `2026年12月1日`, as upstream writes a date in
/// Chinese. Split on the characters, never sliced by byte offset.
fn chinese_date(text: &str) -> Option<(String, String, String)> {
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let (year, rest) = compact.split_once('年')?;
    let (month, rest) = rest.split_once('月')?;
    let day = rest.strip_suffix('日')?;
    let digits = |part: &str, lens: &[usize]| {
        lens.contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit())
    };
    (digits(year, &[4]) && digits(month, &[1, 2]) && digits(day, &[1, 2])).then(|| {
        (
            year.to_string(),
            format!("{month:0>2}"),
            format!("{day:0>2}"),
        )
    })
}

/// `Dec 1, 2026`, `Sept 1, 2026` or `December 21, 2026`.
fn english_date(text: &str) -> Option<(String, String, String)> {
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    let (month, rest) = text.split_once(' ')?;
    let (day, year) = rest.split_once(", ")?;
    let month = MONTHS.iter().position(|name| {
        *name == month || name[..3] == *month || (month == "Sept" && *name == "September")
    })? + 1;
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
    use super::{YearLast, loses_precision};

    fn iso_date(text: &str) -> Option<String> {
        super::iso_date(text, YearLast::MonthFirst)
    }

    fn normalize(value: &mut serde_json::Value) -> bool {
        super::normalize(value, YearLast::MonthFirst)
    }

    #[test]
    fn every_upstream_date_shape_becomes_iso() {
        assert_eq!(iso_date("20261201").as_deref(), Some("2026-12-01"));
        assert_eq!(iso_date("2026.12.01").as_deref(), Some("2026-12-01"));
        assert_eq!(iso_date("2026/12/01").as_deref(), Some("2026-12-01"));
        assert_eq!(iso_date("05/18/2026").as_deref(), Some("2026-05-18"));
        assert_eq!(iso_date("Dec 21, 2026").as_deref(), Some("2026-12-21"));
        assert_eq!(iso_date("Dec 1, 2026").as_deref(), Some("2026-12-01"));
        assert_eq!(iso_date("Sept 5, 2026").as_deref(), Some("2026-09-05"));
        assert_eq!(iso_date("June 5, 2026").as_deref(), Some("2026-06-05"));
        assert_eq!(
            iso_date("2026 年 12 月 21 日").as_deref(),
            Some("2026-12-21")
        );
        assert_eq!(iso_date("2026年1月5日").as_deref(), Some("2026-01-05"));
        for other in [
            "Jun 5 2026",
            "Ju 5, 2026",
            "18/05/2026",
            "Dez 21, 2026",
            "Dec 21 2026",
            "2026.12.31 (EST)",
            "12天前",
            "Q1财报",
            "2 天前",
            "2026年13月1日",
            "2026年12月",
            "26年12月1日",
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

    /// The same endpoint writes `12/24/2021` in English, `24/12/2021` in
    /// Traditional Chinese and `2021/12/24` in Simplified.
    #[test]
    fn a_year_last_date_is_read_in_the_response_language() {
        use super::iso_date;
        use longbridge::Language;
        let read = |text, language| iso_date(text, YearLast::for_language(language));
        assert_eq!(
            read("12/24/2021", Language::EN).as_deref(),
            Some("2021-12-24")
        );
        assert_eq!(
            read("24/12/2021", Language::ZH_HK).as_deref(),
            Some("2021-12-24")
        );
        assert_eq!(
            read("01/12/2026", Language::ZH_HK).as_deref(),
            Some("2026-12-01")
        );
        assert_eq!(
            read("01/12/2026", Language::EN).as_deref(),
            Some("2026-01-12")
        );
        assert_eq!(
            read("01/12/2026", Language::ZH_CN),
            None,
            "not a zh-CN shape"
        );
        assert_eq!(
            read("2021/12/24", Language::ZH_CN).as_deref(),
            Some("2021-12-24")
        );
        assert_eq!(read("24/12/2021", Language::EN), None, "no month 24");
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
        assert!(normalize(&mut value), "dates were rewritten");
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
    fn date_keys_are_spotted_in_raw_text() {
        use super::may_hold_dates;
        for text in [
            r#"{"date":"x"}"#,
            r#"{"dt":1}"#,
            r#"{"ipo_dt":1}"#,
            r#"{"dt_x":1}"#,
            r#"{"updated_at":"x"}"#,
            r#"{"fp_start":"x"}"#,
            r#"{"ex_date":"x"}"#,
        ] {
            assert!(may_hold_dates(text), "{text}");
        }
        assert!(
            !may_hold_dates(r#"[{"open":"1","close":"2","timestamp":"t"}]"#),
            "no date key in candlesticks"
        );
        assert!(
            !may_hold_dates(r#"[{"last_update_time":"1797552000","candidate":1}]"#),
            "update and candidate are not date"
        );
    }

    /// With `float_roundtrip`, re-serializing a parsed result keeps every
    /// float digit, so rewriting its dates changes no other number.
    #[test]
    fn floats_survive_a_rewrite() {
        let text = r#"{"date":"20261201","ratio":0.0018519505000000002,"v":0.12345678901234568}"#;
        let mut value: serde_json::Value = serde_json::from_str(text).expect("json");
        assert!(normalize(&mut value), "the date changed");
        assert_eq!(
            value.to_string(),
            r#"{"date":"2026-12-01","ratio":0.0018519505000000002,"v":0.12345678901234568}"#,
            "only the date changed"
        );
    }

    #[test]
    fn huge_integers_are_flagged() {
        let parse = |text: &str| serde_json::from_str::<serde_json::Value>(text).expect("json");
        assert!(
            loses_precision(&parse(
                r#"{"id": 123456789012345678901234, "date": "20261201"}"#
            )),
            "beyond u64 is f64"
        );
        assert!(
            !loses_precision(&parse(r#"{"id": 18446744073709551615, "price": 1.25}"#)),
            "u64::MAX and a decimal are exact"
        );
        assert!(
            !loses_precision(&parse(r#"[{"n": -9223372036854775808}]"#)),
            "i64::MIN is exact"
        );
    }

    #[test]
    fn an_iso_result_is_reported_unchanged() {
        let mut value = serde_json::json!([{"date": "2026-12-01"}, {"trade_days": ["2026-12-01"]}]);
        assert!(!normalize(&mut value), "nothing to rewrite");
    }
}
