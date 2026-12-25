//! Response post-processing that labels or corrects fundamentals figures whose
//! upstream shape misleads models.
//!
//! Each function is a pure transform over the tool's JSON (after the standard
//! snake_case transform), so it can be tested on fixtures modelled on live
//! production responses:
//!
//! - [`label_latest_report`]: `financial_report_latest` figures are fiscal
//!   year-to-date (a "2027.3Q" report covers nine months), and its net profit
//!   margin is trailing twelve months.
//! - [`segment_yoy_to_fraction`] / [`segment_history_yoy`]: segment growth
//!   arrives in percent, and the quarterly history's `yoy` is really
//!   quarter-over-quarter.
//! - [`drop_inconsistent_rpt_date`]: `business_segments` often reports a
//!   release date a year before the period it describes.
//! - [`rename_dividend_per_share`]: `static_info`'s `dividend_yield` holds the
//!   dividend per share.
//! - [`pe_ttm_by_symbol`] / [`attach_pe_ttm`]: add the TTM PE from
//!   `calc_indexes` next to the industry dataset's `pe`.

use std::collections::HashMap;
use std::str::FromStr;

use rust_decimal::Decimal;
use serde_json::{Map, Value};
use time::{Date, Month};

/// `period_scope` of every `financial_report_latest` response: the figures
/// accumulate from the start of the fiscal year to the report's period end.
pub const CUMULATIVE_SCOPE: &str = "cumulative";

/// Suffix added to the indicator name of a trailing-twelve-month ratio.
const TTM_SUFFIX: &str = " (TTM)";

/// `financial_report_latest` indicators whose value is a trailing-twelve-month
/// ratio rather than a year-to-date figure. Verified on NVDA.US, MU.US and
/// 700.HK: `net_profit_margin` equals the sum of the last four quarters' net
/// profit over the sum of their revenue, not the report's own ratio.
const TTM_INDICATORS: &[&str] = &["net_profit_margin"];

/// Months a `financial_report_latest` period code covers, from the start of
/// the fiscal year. The code is `<fiscal year>[.<period>]`: no period is the
/// full year ("2026"), "Q1" the first quarter, "H1" the first half and "3Q"
/// the first three quarters. A period not seen in production returns `None`
/// rather than a guess.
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
        "Q1" | "1Q" => Some(3),
        "H1" | "1H" => Some(6),
        "3Q" | "Q3" | "9M" => Some(9),
        "FY" | "Q4" | "4Q" | "H2" | "2H" => Some(12),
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

/// Drop `business_segments`' `rpt_date` when it is earlier than `fp_end`: a
/// report cannot be released before its period ends, and upstream often sends
/// the prior year's release date (MU.US 2027.Q1: fp_end 2026-11-30, rpt_date
/// 2025-12-17). Both are `yyyy-mm-dd`, so they compare as strings.
pub fn drop_inconsistent_rpt_date(value: &mut Value) {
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

/// Largest gap, in days, between a period's date one year back and the date
/// of the period matched as its year-earlier one. Fiscal quarters that end on
/// a weekday drift by a few days between years (52/53-week years).
const YEAR_MATCH_TOLERANCE_DAYS: i64 = 20;

/// The `historical[]` index whose `date` is one year before `date`, within
/// [`YEAR_MATCH_TOLERANCE_DAYS`].
fn year_earlier(dates: &[Option<Date>], date: Date) -> Option<usize> {
    let target = date.replace_year(date.year() - 1).ok().or_else(|| {
        // 29 February: the year before has no such day.
        date.previous_day()?.replace_year(date.year() - 1).ok()
    })?;
    dates
        .iter()
        .enumerate()
        .filter_map(|(index, candidate)| {
            let gap = (*candidate.as_ref()? - target).whole_days().abs();
            (gap <= YEAR_MATCH_TOLERANCE_DAYS).then_some((gap, index))
        })
        .min()
        .map(|(_, index)| index)
}

/// Growth of `current` over `base` as a fraction; `None` when either is not
/// a number or the base is not positive.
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

/// Rewrite the growth figures of a `business_segments_history` response.
///
/// Upstream's `yoy` (on each period's total and each segment) is the change
/// over the previous entry of the series, in percent. For annual (`af`) and
/// semi-annual (`saf`) series, whose entries are a year apart, that is
/// year-over-year; for quarterly ones (`qf`) it is quarter-over-quarter
/// (AMZN.US North America 2017-06: 22370 / 20992 − 1 = 6.564%).
///
/// So every `yoy` is recomputed here as a fraction from the series itself: the
/// same segment (matched by `id`, else `name`) in the period dated one year
/// earlier, by date rather than position; `null` when that period or segment
/// is absent from the series or its value is not positive. Quarterly series
/// also keep upstream's figure, as a fraction, under `qoq`. The report type is
/// read from each period's `report`, falling back to `default_report`.
pub fn segment_history_yoy(value: &mut Value, default_report: Option<&str>) {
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
        .map(|period| {
            [
                segment_values(period, "business"),
                segment_values(period, "regionals"),
            ]
        })
        .collect();

    for (index, period) in periods.iter_mut().enumerate() {
        let base = dates[index].and_then(|date| year_earlier(&dates, date));
        let Some(obj) = period.as_object_mut() else {
            continue;
        };
        let quarterly = obj
            .get("report")
            .and_then(Value::as_str)
            .or(default_report)
            .is_some_and(|report| report.eq_ignore_ascii_case("qf"));
        let total_yoy = growth(totals[index], base.and_then(|base| totals[base]));
        set_growth(obj, total_yoy, quarterly);
        for (slot, list) in ["business", "regionals"].into_iter().enumerate() {
            let rows = obj.get_mut(list).and_then(Value::as_array_mut);
            for row in rows.into_iter().flatten() {
                let Some(row) = row.as_object_mut() else {
                    continue;
                };
                let base_value = base
                    .zip(segment_key(row))
                    .and_then(|(base, key)| segments[base][slot].get(&key).copied());
                let current = row.get("value").and_then(decimal);
                set_growth(row, growth(current, base_value), quarterly);
            }
        }
    }
}

/// Write the computed year-over-year growth under `yoy` (`null` when absent);
/// for a quarterly series, first move upstream's quarter-over-quarter percent
/// to `qoq` as a fraction.
fn set_growth(obj: &mut Map<String, Value>, yoy: Option<Decimal>, quarterly: bool) {
    let upstream = obj.remove("yoy");
    if quarterly && let Some(upstream) = upstream.filter(|v| decimal(v).is_some()) {
        obj.insert("qoq".to_owned(), percent_to_fraction(&upstream));
    }
    obj.insert(
        "yoy".to_owned(),
        yoy.map(decimal_string).unwrap_or(Value::Null),
    );
}

/// Rename `static_info`'s `dividend_yield` to `dividend_per_share`, keeping
/// the value: upstream fills it with the dividend per share in the trading
/// currency (179.HK: 0.61 = HKD 0.61 a share, a ~4.2% yield at HKD 14.39).
/// Applies to each row of the top-level array.
pub fn rename_dividend_per_share(value: &mut Value) {
    let Some(rows) = value.as_array_mut() else {
        return;
    };
    for row in rows {
        let Some(obj) = row.as_object_mut() else {
            continue;
        };
        if let Some(dps) = obj.remove("dividend_yield") {
            obj.insert("dividend_per_share".to_owned(), dps);
        }
    }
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
    }

    #[test]
    fn latest_report_is_labelled_cumulative_with_ttm_margin() {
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
        // the change over 2017-03 and becomes qoq.
        let north_america = &periods[1]["business"][0];
        assert_eq!(north_america["yoy"], Value::Null, "no year-earlier quarter");
        assert_eq!(north_america["qoq"], json!("0.065644"), "22370 / 20992 − 1");

        // 2026-09 against 2025-09, matched by date (not the previous entry)
        // and by segment id (rows are in a different order).
        let latest = &periods[4];
        assert_eq!(latest["yoy"], json!("0.120859"), "201944 / 180169 − 1");
        assert_eq!(latest["qoq"], json!("0.00667"), "upstream total change");
        assert_eq!(
            latest["business"][0]["yoy"],
            json!("0.061967"),
            "112852 / 106267 − 1"
        );
        assert_eq!(
            latest["business"][0]["qoq"],
            json!("-0.02862"),
            "-2.862% as a fraction"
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

        // The first period has neither figure upstream: yoy is null, no qoq.
        assert_eq!(periods[0]["yoy"], Value::Null, "first period yoy");
        assert!(periods[0].get("qoq").is_none(), "first period has no qoq");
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
    fn static_info_dividend_yield_becomes_dividend_per_share() {
        let mut value = json!([
            {"symbol": "179.HK", "currency": "HKD", "dividend_yield": "0.61"},
            {"symbol": "BTCUSD.BKKT", "name": "Bitcoin"}
        ]);
        rename_dividend_per_share(&mut value);
        assert_eq!(value[0]["dividend_per_share"], json!("0.61"), "value kept");
        assert!(
            value[0].get("dividend_yield").is_none(),
            "misleading key removed"
        );
        assert!(
            value[1].get("dividend_per_share").is_none(),
            "rows without it untouched"
        );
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
}
