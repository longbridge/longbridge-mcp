//! Response post-processing that labels or corrects fundamentals figures whose
//! upstream shape misleads models.
//!
//! Each function is a pure transform over the tool's JSON (after the standard
//! snake_case transform), so it can be tested on fixtures modelled on live
//! production responses:
//!
//! - [`label_latest_report`]: `financial_report_latest` figures are fiscal
//!   year-to-date (a "2027.3Q" report covers nine months), and its net profit
//!   margin and ROE are trailing twelve months.
//! - [`segment_yoy_to_fraction`] / [`segment_history_yoy`]: segment growth
//!   arrives in percent, and the quarterly history's `yoy` is really
//!   quarter-over-quarter.
//! - [`drop_inconsistent_rpt_date`]: `business_segments` often reports a
//!   release date a year before the period it describes.
//! - [`pe_ttm_by_symbol`] / [`attach_pe_ttm`]: add the TTM PE from
//!   `calc_indexes` next to the industry dataset's `pe`.

use std::collections::HashMap;
use std::str::FromStr;

use rust_decimal::Decimal;
use serde_json::{Map, Value};
use time::{Date, Month};

use crate::serialize::{round_decimals, strip_empty_strings};
use crate::tools::support::iso_date::{YearLast, normalize as normalize_dates};

/// `period_scope` of every `financial_report_latest` response: the figures
/// accumulate from the start of the fiscal year to the report's period end.
pub const CUMULATIVE_SCOPE: &str = "cumulative";

/// Suffix added to the indicator name of a trailing-twelve-month ratio.
const TTM_SUFFIX: &str = " (TTM)";

/// `financial_report_latest` indicators whose value is a trailing-twelve-month
/// ratio rather than a year-to-date figure. Verified on NVDA.US, MU.US and
/// 700.HK: `net_profit_margin` equals the sum of the last four quarters' net
/// profit over the sum of their revenue, not the report's own ratio; `roe` is
/// the last four quarters' net profit over average equity (NVDA.US 2027.3Q:
/// 117.36%, while nine-month profit over period-end equity is 68.7%).
const TTM_INDICATORS: &[&str] = &["net_profit_margin", "roe"];

/// Months a `financial_report_latest` period code covers, from the start of
/// the fiscal year. The code is `<fiscal year>[.<period>]`; only the forms
/// seen in production are mapped: no period is the full year ("2026", AAPL.US),
/// "Q1" the first quarter (MU.US), "H1" the first half (179.HK) and "3Q" the
/// first three quarters (NVDA.US, 700.HK). Any other period returns `None`
/// rather than a guess, and the response then carries no period labels.
pub fn report_period_months(report: &str) -> Option<u8> {
    let report = report.trim();
    if report.is_empty() {
        return None;
    }
    let Some((year, period)) = report.split_once('.') else {
        return report.chars().all(|c| c.is_ascii_digit()).then_some(12);
    };
    if year.is_empty() || !year.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    match period.to_ascii_uppercase().as_str() {
        "Q1" => Some(3),
        "H1" => Some(6),
        "3Q" => Some(9),
        _ => None,
    }
}

/// Label a `financial_report_latest` response: `period_scope` and
/// `period_months` say how much of the fiscal year the figures cover, and the
/// trailing-twelve-month ratios get " (TTM)" appended to their
/// `indicator_name`. An empty response (no `report`) is left unchanged.
pub fn label_latest_report(value: &mut Value) {
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    let months = obj
        .get("report")
        .and_then(Value::as_str)
        .and_then(report_period_months);
    if let Some(months) = months {
        obj.insert("period_scope".to_owned(), CUMULATIVE_SCOPE.into());
        obj.insert("period_months".to_owned(), months.into());
    }
    let indicators = obj.get_mut("indicators").and_then(Value::as_array_mut);
    for indicator in indicators.into_iter().flatten() {
        let Some(indicator) = indicator.as_object_mut() else {
            continue;
        };
        let is_ttm = indicator
            .get("field_name")
            .and_then(Value::as_str)
            .is_some_and(|field| TTM_INDICATORS.contains(&field));
        if !is_ttm {
            continue;
        }
        if let Some(Value::String(name)) = indicator.get_mut("indicator_name")
            && !name.ends_with(TTM_SUFFIX)
        {
            name.push_str(TTM_SUFFIX);
        }
    }
}

/// Parse a decimal string or number.
fn decimal(value: &Value) -> Option<Decimal> {
    match value {
        Value::String(text) => Decimal::from_str(text.trim()).ok(),
        Value::Number(number) => Decimal::from_str(&number.to_string()).ok(),
        _ => None,
    }
}

/// A decimal as the string the tools emit: at most 6 fractional digits, no
/// trailing zeros.
fn decimal_string(value: Decimal) -> Value {
    Value::String(value.round_dp(6).normalize().to_string())
}

/// A percent figure (55.46) as a fraction (0.5546). Anything that is not a
/// number is returned as is.
fn percent_to_fraction(value: &Value) -> Value {
    match decimal(value) {
        Some(percent) => decimal_string(percent / Decimal::ONE_HUNDRED),
        None => value.clone(),
    }
}

/// Convert `obj[key]` from percent to a fraction in place, when present.
fn convert_key(obj: &mut Map<String, Value>, key: &str) {
    if let Some(slot) = obj.get_mut(key) {
        *slot = percent_to_fraction(slot);
    }
}

/// Convert the segment growth figures of a `business_segments` response from
/// percent to a fraction, matching `financial_report_latest`: the top-level
/// `yoy` and every `business[]` / `regionals[]` row's `yoy` (6.196656 →
/// 0.061967). The current-period figures are true year-over-year (AMZN.US
/// North America 2026.Q3: 112852 / 106267 − 1 = 6.1967%).
pub fn segment_yoy_to_fraction(value: &mut Value) {
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    convert_key(obj, "yoy");
    for list in ["business", "regionals"] {
        let rows = obj.get_mut(list).and_then(Value::as_array_mut);
        for row in rows.into_iter().flatten() {
            if let Some(row) = row.as_object_mut() {
                convert_key(row, "yoy");
            }
        }
    }
}

/// Post-process a `business_segments` response: growth figures from percent
/// to fractions ([`segment_yoy_to_fraction`]) before the figures are capped at
/// 6 decimals (converting after rounding would round twice), empty strings
/// dropped (a period without a prior-year base sends `yoy: ""`), and an
/// inconsistent `rpt_date` dropped ([`drop_inconsistent_rpt_date`]).
pub fn normalize_segments(value: &mut Value) {
    segment_yoy_to_fraction(value);
    round_decimals(value, 6);
    strip_empty_strings(value);
    drop_inconsistent_rpt_date(value);
}

/// Drop `business_segments`' `rpt_date` when it is earlier than `fp_end`: a
/// report cannot be released before its period ends, and upstream often sends
/// the prior year's release date (MU.US 2027.Q1: fp_end 2026-11-30, rpt_date
/// 2025-12-17). Upstream sends dates in several shapes (`20261130`, ...),
/// so they are normalized to `yyyy-mm-dd` first, as every result is later.
pub fn drop_inconsistent_rpt_date(value: &mut Value) {
    normalize_dates(value, YearLast::Unknown);
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    let inconsistent = match (
        obj.get("rpt_date").and_then(Value::as_str),
        obj.get("fp_end").and_then(Value::as_str),
    ) {
        (Some(rpt), Some(end)) => parse_date(rpt)
            .zip(parse_date(end))
            .is_some_and(|(rpt, end)| rpt < end),
        _ => false,
    };
    if inconsistent {
        obj.remove("rpt_date");
    }
}

/// Parse a `yyyy-mm-dd` date (a longer string keeps its first 10 characters).
fn parse_date(text: &str) -> Option<Date> {
    let text = text.get(..10)?;
    let mut parts = text.split('-');
    let year: i32 = parts.next()?.parse().ok()?;
    let month: u8 = parts.next()?.parse().ok()?;
    let day: u8 = parts.next()?.parse().ok()?;
    Date::from_calendar_date(year, Month::try_from(month).ok()?, day).ok()
}

/// Largest gap, in days, between the date a base period should have (one year
/// or one quarter back) and the date of the period matched as that base.
/// Fiscal quarters that end on a weekday drift by a few days between years
/// (52/53-week years).
const MATCH_TOLERANCE_DAYS: i64 = 20;

/// `date` moved back `months` calendar months, the day clamped to the target
/// month's length (31 March back 1 month is 28 or 29 February).
fn months_back(date: Date, months: u8) -> Option<Date> {
    let index = date.year() * 12 + i32::from(u8::from(date.month())) - 1 - i32::from(months);
    let (year, month) = (index.div_euclid(12), index.rem_euclid(12) + 1);
    let month = Month::try_from(u8::try_from(month).ok()?).ok()?;
    (1..=date.day())
        .rev()
        .find_map(|day| Date::from_calendar_date(year, month, day).ok())
}

/// The `historical[]` index whose `date` is `months` months before `date`,
/// within [`MATCH_TOLERANCE_DAYS`]; the closest one when several qualify.
fn months_earlier(dates: &[Option<Date>], date: Date, months: u8) -> Option<usize> {
    let target = months_back(date, months)?;
    dates
        .iter()
        .enumerate()
        .filter_map(|(index, candidate)| {
            let gap = (*candidate.as_ref()? - target).whole_days().abs();
            (gap <= MATCH_TOLERANCE_DAYS).then_some((gap, index))
        })
        .min()
        .map(|(_, index)| index)
}

/// Growth of `current` over `base` as a fraction; `None` when either is not
/// a number or the base is zero or negative.
fn growth(current: Option<Decimal>, base: Option<Decimal>) -> Option<Decimal> {
    let (current, base) = (current?, base?);
    (base > Decimal::ZERO).then(|| current / base - Decimal::ONE)
}

/// The key a segment row is matched by across periods: its `id`, else its
/// `name`.
fn segment_key(row: &Map<String, Value>) -> Option<String> {
    let id = row
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    let name = row
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty());
    id.map(|id| format!("id:{id}"))
        .or_else(|| name.map(|name| format!("name:{name}")))
}

/// Segment values of one period, by [`segment_key`], for one list
/// (`business` or `regionals`).
fn segment_values(period: &Value, list: &str) -> HashMap<String, Decimal> {
    period
        .get(list)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter_map(|row| Some((segment_key(row)?, decimal(row.get("value")?)?)))
        .collect()
}

/// Lists of segment rows in a `business_segments_history` period.
const SEGMENT_LISTS: [&str; 2] = ["business", "regionals"];

/// Rewrite the growth figures of a `business_segments_history` response.
///
/// Upstream's `yoy` (on each period's total and each segment) is the change
/// over the previous entry of the series, in percent, whatever the gap: for
/// annual (`af`) and semi-annual (`saf`) series, whose entries are a year
/// apart, that is year-over-year; for quarterly ones (`qf`) it is usually
/// quarter-over-quarter (AMZN.US North America 2017-06: 22370 / 20992 − 1 =
/// 6.564%), but a gapped series (1299.HK `qf` has only each year's Q2) makes
/// it something else.
///
/// So upstream's figure is discarded and the growth is recomputed here, as a
/// fraction, from the series itself by date rather than position: `yoy`
/// against the period dated one year earlier and, for quarterly series,
/// `qoq` against the period dated three months earlier (each within
/// [`MATCH_TOLERANCE_DAYS`]), comparing the same segment (matched by `id`,
/// else `name`). Either is `null` when that period or segment is absent from
/// the series, or its value is zero or negative. The report type is read
/// from each period's `report`, falling back to `default_report`.
pub fn segment_history_yoy(value: &mut Value, default_report: Option<&str>) {
    // Upstream's `date` is not always `yyyy-mm-dd` (e.g. `20260630`); match
    // periods on the normalized form every result gets anyway.
    normalize_dates(value, YearLast::Unknown);
    let Some(periods) = value.get_mut("historical").and_then(Value::as_array_mut) else {
        return;
    };
    let dates: Vec<Option<Date>> = periods
        .iter()
        .map(|period| {
            period
                .get("date")
                .and_then(Value::as_str)
                .and_then(parse_date)
        })
        .collect();
    let totals: Vec<Option<Decimal>> = periods
        .iter()
        .map(|period| period.get("total").and_then(decimal))
        .collect();
    let segments: Vec<[HashMap<String, Decimal>; 2]> = periods
        .iter()
        .map(|period| SEGMENT_LISTS.map(|list| segment_values(period, list)))
        .collect();

    for (index, period) in periods.iter_mut().enumerate() {
        let Some(obj) = period.as_object_mut() else {
            continue;
        };
        let quarterly = obj
            .get("report")
            .and_then(Value::as_str)
            .or(default_report)
            .is_some_and(|report| report.eq_ignore_ascii_case("qf"));
        let year_base = dates[index].and_then(|date| months_earlier(&dates, date, 12));
        let quarter_base = dates[index]
            .filter(|_| quarterly)
            .and_then(|date| months_earlier(&dates, date, 3));
        let total_growth =
            |base: Option<usize>| growth(totals[index], base.and_then(|b| totals[b]));
        set_growth(
            obj,
            total_growth(year_base),
            quarterly.then(|| total_growth(quarter_base)),
        );
        for (slot, list) in SEGMENT_LISTS.into_iter().enumerate() {
            let rows = obj.get_mut(list).and_then(Value::as_array_mut);
            for row in rows.into_iter().flatten() {
                let Some(row) = row.as_object_mut() else {
                    continue;
                };
                let key = segment_key(row);
                let current = row.get("value").and_then(decimal);
                let row_growth = |base: Option<usize>| {
                    let base_value = base
                        .zip(key.as_ref())
                        .and_then(|(base, key)| segments[base][slot].get(key).copied());
                    growth(current, base_value)
                };
                set_growth(
                    row,
                    row_growth(year_base),
                    quarterly.then(|| row_growth(quarter_base)),
                );
            }
        }
    }
}

/// Replace upstream's `yoy` with the computed year-over-year growth, and for
/// a quarterly series (`qoq` is `Some`) add the quarter-over-quarter one;
/// `null` when a figure could not be computed.
fn set_growth(obj: &mut Map<String, Value>, yoy: Option<Decimal>, qoq: Option<Option<Decimal>>) {
    let figure = |growth: Option<Decimal>| growth.map(decimal_string).unwrap_or(Value::Null);
    obj.remove("yoy");
    if let Some(qoq) = qoq {
        obj.insert("qoq".to_owned(), figure(qoq));
    }
    obj.insert("yoy".to_owned(), figure(yoy));
}

/// The `pe_ttm_ratio` of each row of a `calc_indexes` result, by symbol
/// (upper-cased). Rows without a value are left out.
pub fn pe_ttm_by_symbol(rows: &Value) -> HashMap<String, String> {
    rows.as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let symbol = row.get("symbol")?.as_str()?;
            let pe = match row.get("pe_ttm_ratio")? {
                Value::String(text) if !text.trim().is_empty() => text.clone(),
                Value::Number(number) => number.to_string(),
                _ => return None,
            };
            Some((symbol.to_ascii_uppercase(), pe))
        })
        .collect()
}

/// The `symbol` of each row of `value["list"]`.
pub fn list_symbols(value: &Value) -> Vec<String> {
    value
        .get("list")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| row.get("symbol")?.as_str().map(str::to_owned))
        .collect()
}

/// Add `pe_ttm` to each row of `value["list"]` whose symbol has one in
/// `pe_ttm`, right after the row's `pe`. Rows without a match are unchanged.
pub fn attach_pe_ttm(value: &mut Value, pe_ttm: &HashMap<String, String>) {
    let rows = value.get_mut("list").and_then(Value::as_array_mut);
    for row in rows.into_iter().flatten() {
        let Some(obj) = row.as_object_mut() else {
            continue;
        };
        let Some(pe) = obj
            .get("symbol")
            .and_then(Value::as_str)
            .and_then(|symbol| pe_ttm.get(&symbol.to_ascii_uppercase()))
        else {
            continue;
        };
        let pe = Value::String(pe.clone());
        let mut rebuilt = Map::with_capacity(obj.len() + 1);
        for (key, field) in std::mem::take(obj) {
            let after_pe = key == "pe";
            rebuilt.insert(key, field);
            if after_pe {
                rebuilt.insert("pe_ttm".to_owned(), pe.clone());
            }
        }
        rebuilt.entry("pe_ttm").or_insert(pe);
        *obj = rebuilt;
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// NVDA.US `financial_report_latest`, 2026-12-25 (trimmed).
    fn nvda_latest() -> Value {
        json!({
            "report": "2027.3Q",
            "report_txt": "2027 3Q",
            "indicators": [
                {"field_name": "operating_revenue", "indicator_name": "Revenue", "indicator_value": "293680000000.00", "yoy": "0.9869"},
                {"field_name": "net_profit", "indicator_name": "Net Profit", "indicator_value": "183296000000.00", "yoy": "1.3772"},
                {"field_name": "roe", "indicator_name": "ROE", "indicator_value": "117.36%", "yoy": ""},
                {"field_name": "net_profit_margin", "indicator_name": "Profit Margin", "indicator_value": "62.54%", "yoy": ""}
            ],
            "currency": "USD"
        })
    }

    #[test]
    fn period_months_follow_the_report_code() {
        assert_eq!(
            report_period_months("2027.Q1"),
            Some(3),
            "MU.US first quarter"
        );
        assert_eq!(
            report_period_months("2027.H1"),
            Some(6),
            "179.HK first half"
        );
        assert_eq!(
            report_period_months("2027.3Q"),
            Some(9),
            "NVDA.US nine months"
        );
        assert_eq!(report_period_months("2026"), Some(12), "AAPL.US annual");
        assert_eq!(report_period_months(""), None, "empty response");
        assert_eq!(report_period_months("2026.X7"), None, "unknown code");
        // Plausible codes never seen in production are not guessed either.
        assert_eq!(report_period_months("2026.Q3"), None, "unseen Q3 form");
        assert_eq!(report_period_months("2026.FY"), None, "unseen FY form");
    }

    #[test]
    fn latest_report_is_labelled_cumulative_with_ttm_ratios() {
        let mut value = nvda_latest();
        label_latest_report(&mut value);
        assert_eq!(value["period_scope"], json!("cumulative"), "scope label");
        assert_eq!(value["period_months"], json!(9), "nine months");
        assert_eq!(
            value["indicators"][3]["indicator_name"],
            json!("Profit Margin (TTM)"),
            "margin labelled TTM"
        );
        assert_eq!(
            value["indicators"][2]["indicator_name"],
            json!("ROE (TTM)"),
            "ROE labelled TTM"
        );
        assert_eq!(
            value["indicators"][0]["indicator_name"],
            json!("Revenue"),
            "revenue untouched"
        );
        assert_eq!(
            value["indicators"][0]["yoy"],
            json!("0.9869"),
            "yoy stays a fraction"
        );
        // Idempotent: a second pass does not append the suffix again.
        label_latest_report(&mut value);
        assert_eq!(
            value["indicators"][3]["indicator_name"],
            json!("Profit Margin (TTM)"),
            "suffix added once"
        );
    }

    #[test]
    fn unseen_period_code_gets_no_period_labels() {
        let mut value = nvda_latest();
        value["report"] = json!("2027.Q3");
        label_latest_report(&mut value);
        assert!(
            value.get("period_scope").is_none(),
            "no scope for an unseen code"
        );
        assert!(
            value.get("period_months").is_none(),
            "no months for an unseen code"
        );
        assert_eq!(
            value["indicators"][3]["indicator_name"],
            json!("Profit Margin (TTM)"),
            "TTM labels do not depend on the period code"
        );
    }

    #[test]
    fn empty_latest_report_gets_no_labels() {
        let mut value = json!({"report": "", "report_txt": "", "indicators": [], "currency": ""});
        label_latest_report(&mut value);
        assert!(value.get("period_scope").is_none(), "no scope for no data");
        assert!(
            value.get("period_months").is_none(),
            "no months for no data"
        );
    }

    /// MU.US `business_segments`, 2026-12-25 (trimmed).
    fn mu_segments() -> Value {
        json!({
            "total": "63613000000",
            "currency": "USD",
            "report_txt": "2027.Q1",
            "fp_start": "2026-08-30",
            "fp_end": "2026-11-30",
            "rpt_date": "2025-12-17",
            "business": [
                {"name": "Cloud Memory Business Unit (CMBU)", "percent": "32.87", "value": "20909000000", "id": "159320", "yoy": "295.704012"},
                {"name": "All Other", "percent": "0.01", "value": "4000000", "id": "116784", "yoy": "-20"}
            ],
            "regionals": []
        })
    }

    #[test]
    fn segment_yoy_becomes_a_fraction() {
        let mut value = mu_segments();
        segment_yoy_to_fraction(&mut value);
        assert_eq!(
            value["business"][0]["yoy"],
            json!("2.95704"),
            "295.70% → 2.957"
        );
        assert_eq!(value["business"][1]["yoy"], json!("-0.2"), "-20% → -0.2");
        assert_eq!(
            value["business"][0]["percent"],
            json!("32.87"),
            "share untouched"
        );
    }

    /// Upstream sends ~14 fractional digits; converting after a 6 dp round
    /// would round twice (1.2345499999% → 1.234550% → 0.012346).
    #[test]
    fn segments_convert_to_fractions_before_rounding() {
        let mut value = json!({
            "fp_end": "2026-09-30",
            "rpt_date": "2025-10-30",
            "yoy": "",
            "business": [{"name": "North America", "value": "112852000000", "id": "117403", "yoy": "1.2345499999"}],
            "regionals": []
        });
        normalize_segments(&mut value);
        assert_eq!(
            value["business"][0]["yoy"],
            json!("0.012345"),
            "rounded once"
        );
        assert!(value.get("yoy").is_none(), "empty yoy dropped");
        assert!(
            value.get("rpt_date").is_none(),
            "inconsistent rpt_date dropped"
        );
    }

    #[test]
    fn rpt_date_before_period_end_is_dropped() {
        let mut value = mu_segments();
        drop_inconsistent_rpt_date(&mut value);
        assert!(
            value.get("rpt_date").is_none(),
            "a year-early rpt_date is dropped"
        );

        let mut value = json!({"fp_end": "2026-09-30", "rpt_date": "2026-10-29"});
        drop_inconsistent_rpt_date(&mut value);
        assert_eq!(
            value["rpt_date"],
            json!("2026-10-29"),
            "a consistent rpt_date stays"
        );
    }

    /// AMZN.US `business_segments_history` report=qf, 2026-12-25: the first
    /// five quarters of the series plus 2025.Q3 / 2026.Q2 / 2026.Q3.
    fn amzn_quarterly() -> Value {
        let period = |date: &str,
                      total: &str,
                      yoy: Option<&str>,
                      rows: [(&str, &str, &str, Option<&str>); 3]| {
            let business: Vec<Value> = rows
                .iter()
                .map(|(id, name, value, yoy)| {
                    let mut row = json!({"name": name, "value": value, "id": id});
                    if let Some(yoy) = yoy {
                        row["yoy"] = json!(yoy);
                    }
                    row
                })
                .collect();
            let mut period = json!({
                "total": total, "currency": "USD", "date": date, "report": "qf",
                "business": business, "regionals": []
            });
            if let Some(yoy) = yoy {
                period["yoy"] = json!(yoy);
            }
            period
        };
        json!({
            "bus_ids": ["117403", "117024", "128729"],
            "historical": [
                period("2017-03-31", "35714000000", None, [
                    ("117403", "North America", "20992000000", None),
                    ("117024", "International", "11061000000", None),
                    ("128729", "Amazon Web Services (AWS)", "3661000000", None),
                ]),
                period("2017-06-30", "37955000000", Some("6.274850"), [
                    ("117403", "North America", "22370000000", Some("6.564405")),
                    ("117024", "International", "11485000000", Some("3.833289")),
                    ("128729", "Amazon Web Services (AWS)", "4100000000", Some("11.991259")),
                ]),
                period("2025-09-30", "180169000000", Some("7.43402"), [
                    ("117403", "North America", "106267000000", Some("6.194788")),
                    ("117024", "International", "40896000000", Some("11.248334")),
                    ("128729", "Amazon Web Services (AWS)", "33006000000", Some("6.90895")),
                ]),
                period("2026-06-30", "200606000000", Some("10.515153"), [
                    ("117403", "North America", "116177000000", Some("11.555265")),
                    ("128729", "Amazon Web Services (AWS)", "42232000000", Some("12.357996")),
                    ("117024", "International", "42197000000", Some("6.051924")),
                ]),
                period("2026-09-30", "201944000000", Some("0.666979"), [
                    ("117403", "North America", "112852000000", Some("-2.862012")),
                    ("128729", "Amazon Web Services (AWS)", "45984000000", Some("8.884258")),
                    ("117024", "International", "43108000000", Some("2.158921")),
                ]),
            ]
        })
    }

    #[test]
    fn quarterly_history_yoy_is_year_over_year_and_qoq_keeps_upstream() {
        let mut value = amzn_quarterly();
        segment_history_yoy(&mut value, Some("qf"));
        let periods = value["historical"].as_array().expect("historical array");

        // 2017-06: no 2016-06 in the series, so no yoy; upstream's 6.564% is
        // the change over 2017-03, the quarter before, and qoq agrees.
        let north_america = &periods[1]["business"][0];
        assert_eq!(north_america["yoy"], Value::Null, "no year-earlier quarter");
        assert_eq!(north_america["qoq"], json!("0.065644"), "22370 / 20992 − 1");

        // 2026-09 against 2025-09, matched by date (not the previous entry)
        // and by segment id (rows are in a different order).
        let latest = &periods[4];
        assert_eq!(latest["yoy"], json!("0.120859"), "201944 / 180169 − 1");
        assert_eq!(latest["qoq"], json!("0.00667"), "201944 / 200606 − 1");
        assert_eq!(
            latest["business"][0]["yoy"],
            json!("0.061967"),
            "112852 / 106267 − 1"
        );
        assert_eq!(
            latest["business"][0]["qoq"],
            json!("-0.02862"),
            "112852 / 116177 − 1"
        );
        assert_eq!(
            latest["business"][1]["yoy"],
            json!("0.393201"),
            "AWS 45984 / 33006 − 1"
        );
        assert_eq!(
            latest["business"][2]["yoy"],
            json!("0.054088"),
            "International 43108 / 40896 − 1"
        );

        // The first period has no earlier one: both figures are null.
        assert_eq!(periods[0]["yoy"], Value::Null, "first period yoy");
        assert_eq!(periods[0]["qoq"], Value::Null, "first period qoq");

        // 2025-09 follows 2017-06 in this fixture: upstream's 7.43% is the
        // change over that entry, but no quarter dated 2025-06 is present.
        assert_eq!(periods[2]["qoq"], Value::Null, "no quarter-earlier entry");
        assert_eq!(
            periods[2]["business"][0]["qoq"],
            Value::Null,
            "no quarter-earlier segment"
        );
    }

    /// 1299.HK `business_segments_history` report=qf, 2026-12-25: only each
    /// year's Q2 is present, so no entry is a quarter before another, and the
    /// 2022 total is negative.
    #[test]
    fn gapped_quarterly_history_has_no_qoq_and_skips_non_positive_bases() {
        let period = |date: &str, value: &str, yoy: Option<&str>| {
            let mut row = json!({"name": "Writes Life Insurance", "value": value});
            let mut period = json!({"date": date, "report": "qf", "total": value, "business": []});
            if let Some(yoy) = yoy {
                row["yoy"] = json!(yoy);
                period["yoy"] = json!(yoy);
            }
            period["business"] = json!([row]);
            period
        };
        let mut value = json!({"historical": [
            period("2021-06-30", "11817500000", None),
            period("2022-06-30", "-10164500000", Some("-186.011")),
            period("2023-06-30", "4529000000", Some("-144.557")),
            period("2024-06-30", "5146500000", Some("13.634356")),
        ]});
        segment_history_yoy(&mut value, Some("qf"));
        let periods = value["historical"].as_array().expect("historical array");
        for period in periods {
            assert_eq!(period["qoq"], Value::Null, "no quarter-earlier entry");
            assert_eq!(period["business"][0]["qoq"], Value::Null, "no segment qoq");
        }
        assert_eq!(
            periods[1]["yoy"],
            json!("-1.860123"),
            "-10164.5 / 11817.5 − 1"
        );
        assert_eq!(periods[2]["yoy"], Value::Null, "negative base: no yoy");
        assert_eq!(
            periods[2]["business"][0]["yoy"],
            Value::Null,
            "negative segment base: no yoy"
        );
        assert_eq!(periods[3]["yoy"], json!("0.136344"), "5146.5 / 4529 − 1");
    }

    #[test]
    fn months_back_clamps_to_the_month_length() {
        let date = |y, m, d| {
            Date::from_calendar_date(y, Month::try_from(m).expect("valid month"), d)
                .expect("valid date")
        };
        assert_eq!(
            months_back(date(2026, 3, 31), 1),
            Some(date(2026, 2, 28)),
            "end of February"
        );
        assert_eq!(
            months_back(date(2026, 3, 31), 3),
            Some(date(2025, 12, 31)),
            "across the year"
        );
        assert_eq!(
            months_back(date(2024, 2, 29), 12),
            Some(date(2023, 2, 28)),
            "leap day"
        );
    }

    #[test]
    fn segments_match_by_name_without_id() {
        let mut value = json!({"historical": [
            {"date": "2024-12-31", "report": "qf", "total": "100", "business": [{"name": "A", "value": "40"}, {"name": "B", "value": "60"}]},
            {"date": "2025-12-28", "report": "qf", "total": "120", "business": [{"name": "B", "value": "90"}, {"name": "C", "value": "30"}]}
        ]});
        segment_history_yoy(&mut value, None);
        let latest = &value["historical"][1];
        assert_eq!(
            latest["yoy"],
            json!("0.2"),
            "52/53-week drift still matches"
        );
        assert_eq!(latest["business"][0]["yoy"], json!("0.5"), "B 90 / 60 − 1");
        assert_eq!(
            latest["business"][1]["yoy"],
            Value::Null,
            "C has no year-earlier row"
        );
    }

    /// 700.HK `business_segments_history` report=saf: entries a year apart,
    /// so upstream's figure already is year-over-year; the computed one must
    /// agree, as a fraction, and no qoq is added.
    #[test]
    fn semi_annual_history_yoy_agrees_with_upstream() {
        let mut value = json!({"historical": [
            {"date": "2024-06-30", "report": "saf", "total": "320618000000", "yoy": "7.160571",
             "business": [{"name": "Value-Added Services (VAS)", "value": "157451000000", "id": "119683", "yoy": "2.541876"}]},
            {"date": "2025-06-30", "report": "saf", "total": "364526000000", "yoy": "13.694802",
             "business": [{"name": "Value-Added Services (VAS)", "value": "183501000000", "id": "119683", "yoy": "16.54483"}]}
        ]});
        segment_history_yoy(&mut value, Some("saf"));
        let latest = &value["historical"][1];
        assert_eq!(latest["yoy"], json!("0.136948"), "13.6948% as a fraction");
        assert_eq!(
            latest["business"][0]["yoy"],
            json!("0.165448"),
            "16.5448% as a fraction"
        );
        assert!(
            latest.get("qoq").is_none(),
            "no qoq for a semi-annual series"
        );
        assert!(latest["business"][0].get("qoq").is_none(), "no segment qoq");
    }

    #[test]
    fn pe_ttm_is_attached_after_pe_by_symbol() {
        let calc = json!([
            {"symbol": "NVDA.US", "pe_ttm_ratio": "15.11"},
            {"symbol": "AMD.US", "pe_ttm_ratio": null},
            {"symbol": "700.HK", "pe_ttm_ratio": "18.92"}
        ]);
        let pe_ttm = pe_ttm_by_symbol(&calc);
        assert_eq!(pe_ttm.len(), 2, "null PE left out");

        let mut value = json!({"list": [
            {"symbol": "NVDA.US", "price_close": "141.83", "pe": "28.468297", "pb": "12.817918"},
            {"symbol": "AMD.US", "pe": "183.818767"},
            {"symbol": "700.hk", "pe": "13.109952"}
        ]});
        assert_eq!(
            list_symbols(&value),
            ["NVDA.US", "AMD.US", "700.hk"],
            "list symbols"
        );
        attach_pe_ttm(&mut value, &pe_ttm);
        let nvda = value["list"][0].as_object().expect("row object");
        assert_eq!(nvda["pe_ttm"], json!("15.11"), "TTM PE attached");
        assert_eq!(nvda["pe"], json!("28.468297"), "industry pe kept");
        let keys: Vec<&str> = nvda.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            ["symbol", "price_close", "pe", "pe_ttm", "pb"],
            "pe_ttm follows pe"
        );
        assert!(
            value["list"][1].get("pe_ttm").is_none(),
            "no PE TTM, no field"
        );
        assert_eq!(
            value["list"][2]["pe_ttm"],
            json!("18.92"),
            "symbol match ignores case"
        );
    }

    #[test]
    fn failed_enrichment_leaves_the_list_unchanged() {
        let mut value = json!({"list": [{"symbol": "NVDA.US", "pe": "28.468297"}]});
        let before = value.clone();
        attach_pe_ttm(&mut value, &HashMap::new());
        assert_eq!(value, before, "empty map is a no-op");
    }

    #[test]
    fn compact_upstream_dates_still_match_periods() {
        let mut value = json!({"historical": [
            {"date": "20250630", "report": "qf", "total": "100", "business": [{"id": "1", "name": "A", "value": "100"}]},
            {"date": "20250930", "report": "qf", "total": "110", "business": [{"id": "1", "name": "A", "value": "110"}]},
            {"date": "20251231", "report": "qf", "total": "120", "business": [{"id": "1", "name": "A", "value": "120"}]},
            {"date": "20260331", "report": "qf", "total": "130", "business": [{"id": "1", "name": "A", "value": "130"}]},
            {"date": "20260630", "report": "qf", "total": "150", "business": [{"id": "1", "name": "A", "value": "150"}]}
        ]});
        segment_history_yoy(&mut value, Some("qf"));
        let last = &value["historical"][4];
        assert_eq!(
            last["date"],
            json!("2026-06-30"),
            "date normalized before matching"
        );
        assert_eq!(
            last["yoy"],
            json!("0.5"),
            "total yoy matched a year back: {last}"
        );
        assert_eq!(
            last["business"][0]["qoq"],
            json!("0.153846"),
            "segment qoq matched a quarter back: {last}"
        );
    }

    #[test]
    fn compact_rpt_date_before_period_end_is_dropped() {
        let mut value = json!({"fp_end": "20261130", "rpt_date": "20251217"});
        drop_inconsistent_rpt_date(&mut value);
        assert!(
            value.get("rpt_date").is_none(),
            "compact dates compared after normalizing: {value}"
        );
        let mut later = json!({"fp_end": "20261130", "rpt_date": "20261217"});
        drop_inconsistent_rpt_date(&mut later);
        assert_eq!(
            later["rpt_date"],
            json!("2026-12-17"),
            "a consistent date is kept: {later}"
        );
    }
}
