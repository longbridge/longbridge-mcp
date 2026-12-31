use std::collections::{BTreeMap, HashMap};

use futures_util::stream::{self, StreamExt};
use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use rmcp::schemars::JsonSchema;
use rmcp::serde::Deserialize;

use crate::error::{Error, sanitize_longbridge_error};
use crate::serialize::{convert_unix_paths, transform_json};
use crate::tools::support::exchange_time::localize_tool_output;
use crate::tools::support::parse;
use crate::tools::{is_backoff, rate_limit_delay};

/// Days covered by one call; a longer window is cut here and marked partial.
const MAX_DAYS: usize = 31;

/// Days requested from the upstream at the same time.
const CONCURRENCY: usize = 4;

/// Events per upstream page. Nearly every date fits in one page (the busiest
/// seen had about 700 events); a fuller date continues on the next `offset`.
const PAGE_SIZE: usize = 1000;
const PAGE_SIZE_STR: &str = "1000";

/// Pages fetched for a single date before giving up on the rest of it.
const MAX_PAGES_PER_DAY: usize = 5;

/// Attempts per page before a rate-limited request counts as failed.
const ATTEMPTS: usize = 4;

/// The canonical `category` values [`normalize_category`] accepts, most used
/// first: the published `enum`, also listed to callers on a bad input. Aliases
/// such as `earnings` or `holidays` are still accepted but not advertised.
pub const CATEGORY_VALUES: &[&str] = &["report", "macrodata", "dividend", "ipo", "split", "closed"];

/// Markets the calendar filters by. Sent upper-cased as the upstream
/// `markets[]` filter; wider than the quote markets.
pub const CALENDAR_MARKET_VALUES: &[&str] = &["US", "HK", "CN", "SG", "JP", "UK", "DE", "AU"];

/// Window length used when the caller supplies `start_date` but omits `end_date`.
const DEFAULT_RANGE_DAYS: i64 = 7;

const DATE_FORMAT: &[time::format_description::FormatItem<'_>] =
    time::macros::format_description!("[year]-[month]-[day]");

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FinanceCalendarParam {
    /// Event category: `report` earnings reports (with financial statements),
    /// `macrodata` macro data releases (CPI, NFP, rate decisions), `dividend`
    /// dividend announcements, `ipo` upcoming IPO listings, `split` splits and
    /// reverse splits, `closed` market closure days.
    #[schemars(extend("enum" = CATEGORY_VALUES))]
    pub category: String,
    /// Start date in YYYY-MM-DD format (inclusive). Defaults to today (UTC).
    // Published as `start` before the parameter dictionary.
    #[serde(alias = "start")]
    pub start_date: Option<String>,
    /// End date in YYYY-MM-DD format (inclusive). Defaults to 7 days after `start_date`.
    /// One call covers at most 31 days.
    // Published as `end` before the parameter dictionary.
    #[serde(alias = "end")]
    pub end_date: Option<String>,
    /// Market filter. Omit to include all markets.
    #[schemars(extend("enum" = CALENDAR_MARKET_VALUES))]
    pub market: Option<String>,
}

/// The days of the inclusive window `start..=end` (both `YYYY-MM-DD`), at most
/// [`MAX_DAYS`] of them, plus the first day left out when the window is longer.
fn days_between(start: &str, end: &str) -> Result<(Vec<String>, Option<String>), Error> {
    let parse = |s: &str| {
        time::Date::parse(s, DATE_FORMAT)
            .map_err(|e| Error::Other(format!("failed to parse date {s}: {e}")))
    };
    let fmt = |d: time::Date| {
        d.format(DATE_FORMAT)
            .map_err(|e| Error::Other(format!("failed to format date: {e}")))
    };
    let (start, end) = (parse(start)?, parse(end)?);
    let mut days = Vec::new();
    let mut day = start;
    while day <= end {
        if days.len() == MAX_DAYS {
            return Ok((days, Some(fmt(day)?)));
        }
        days.push(fmt(day)?);
        match day.next_day() {
            Some(next) => day = next,
            None => break,
        }
    }
    Ok((days, None))
}

/// Number of events in the `day` bucket of a raw API page.
fn events_on(page: &serde_json::Value, day: &str) -> usize {
    page["list"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|bucket| bucket["date"].as_str() == Some(day))
        .filter_map(|bucket| bucket["infos"].as_array())
        .map(Vec::len)
        .sum()
}

/// A day whose events could not be fetched: the error to return when no day
/// succeeded, and the text naming why in a partial result.
struct DayError {
    error: Box<McpError>,
    reason: String,
}

/// The time between two calendar requests of one call. The gateway allows a
/// member about 10 a second (read off production, 2026-12-14); since #228
/// fetched the days side by side, 43% of the calendar's gateway calls from
/// ChatGPT were 429s, retried until they passed.
const REQUEST_SPACING: std::time::Duration = std::time::Duration::from_millis(110);

/// Spaces the requests of one `finance_calendar` call. It lives for that call
/// only: the server keeps no state between calls.
struct Pace {
    next: std::sync::Mutex<tokio::time::Instant>,
}

impl Pace {
    fn new() -> Self {
        Self {
            next: std::sync::Mutex::new(tokio::time::Instant::now()),
        }
    }

    /// Waits until this call may send its next request.
    async fn turn(&self) {
        let at = {
            let mut next = self.next.lock().unwrap_or_else(|e| e.into_inner());
            let at = (*next).max(tokio::time::Instant::now());
            *next = at + REQUEST_SPACING;
            at
        };
        tokio::time::sleep_until(at).await;
    }
}

/// GET one page of the calendar. A rate-limited (or otherwise retryable)
/// request waits the delay the upstream suggests and is sent again, up to
/// [`ATTEMPTS`] times: the days are fetched side by side, so a burst can
/// briefly exceed the gateway's per-second limit. Every request, retries
/// included, first waits its turn in the call's [`Pace`].
async fn fetch_page(
    mctx: &crate::tools::McpContext,
    pace: &Pace,
    params: &[(&str, &str)],
) -> Result<serde_json::Value, DayError> {
    let mut attempt = 1;
    loop {
        pace.turn().await;
        // A fresh client per request: the upstream closes the connection after
        // each response, so a reused one fails with SendRequest.
        let resp = mctx
            .create_http_client()
            .request(reqwest::Method::GET, "/v1/quote/finance_calendar")
            .query_params(params.to_vec())
            .response::<String>()
            .send()
            .await;
        match resp {
            Ok(body) => {
                return serde_json::from_str(&body).map_err(|e| DayError {
                    error: Box::new(Error::Serialize(e).into()),
                    reason: "unreadable upstream response".to_string(),
                });
            }
            Err(e) => {
                let err: longbridge::Error = e.into();
                let reason = sanitize_longbridge_error(&err);
                let error: McpError = Error::longbridge(err).into();
                if attempt < ATTEMPTS && is_backoff(&error) {
                    tokio::time::sleep(rate_limit_delay(&error)).await;
                    attempt += 1;
                    continue;
                }
                return Err(DayError {
                    error: Box::new(error),
                    reason,
                });
            }
        }
    }
}

/// Fetch every event of one day, paging by `offset` while pages come back
/// full. A day still full after [`MAX_PAGES_PER_DAY`] pages keeps what was
/// fetched; its bucket `count` tells the caller there are more.
async fn fetch_day(
    mctx: &crate::tools::McpContext,
    pace: &Pace,
    category: &str,
    market: Option<&str>,
    day: &str,
) -> Result<Vec<serde_json::Value>, DayError> {
    let mut pages = Vec::new();
    for page_no in 0..MAX_PAGES_PER_DAY {
        let offset = (page_no * PAGE_SIZE).to_string();
        let mut params: Vec<(&str, &str)> = vec![
            ("date", day),
            ("date_end", day),
            ("types[]", category),
            ("next", "later"),
            ("count", PAGE_SIZE_STR),
            ("offset", offset.as_str()),
        ];
        if let Some(m) = market {
            params.push(("markets[]", m));
        }
        let raw = fetch_page(mctx, pace, &params).await?;
        let full = events_on(&raw, day) >= PAGE_SIZE;
        pages.push(raw);
        if !full {
            break;
        }
    }
    Ok(pages)
}

/// Whether a `YYYY-MM-DD` bucket date lies inside the inclusive window.
///
/// The upstream treats `date_end` as a hint, not a bound: it returns date
/// buckets past it (an HK window of 3 days came back with buckets two months
/// later), so every bucket is checked here.
fn in_window(date: &str, start: &str, end: &str) -> bool {
    date >= start && date <= end
}

/// Merge list items from multiple raw API pages, deduplicating events by `id`
/// within each date bucket (using `datetime+market` as fallback key for
/// events without an id, e.g. market-close entries). Buckets outside
/// `start..=end` are dropped. Each bucket keeps the upstream `count` (the
/// total number of events on that date for the query), so a caller can
/// compare it with `infos.len()` to see whether the date is complete.
fn merge_pages(
    pages: impl IntoIterator<Item = serde_json::Value>,
    start: &str,
    end: &str,
) -> serde_json::Value {
    let empty = vec![];
    // BTreeMap keeps date buckets sorted.
    let mut groups: BTreeMap<String, HashMap<String, serde_json::Value>> = BTreeMap::new();
    let mut counts: HashMap<String, u64> = HashMap::new();

    for page in pages {
        for bucket in page["list"].as_array().unwrap_or(&empty) {
            let date = bucket["date"].as_str().unwrap_or("").to_string();
            if !in_window(&date, start, end) {
                continue;
            }
            if let Some(count) = bucket["count"].as_u64() {
                let slot = counts.entry(date.clone()).or_default();
                *slot = (*slot).max(count);
            }
            let slot = groups.entry(date).or_default();
            for info in bucket["infos"].as_array().unwrap_or(&empty) {
                let key = if let Some(id) = info["id"].as_str().filter(|s| !s.is_empty()) {
                    id.to_string()
                } else {
                    format!(
                        "{}_{}",
                        info["datetime"].as_str().unwrap_or(""),
                        info["market"].as_str().unwrap_or("")
                    )
                };
                slot.insert(key, info.clone());
            }
        }
    }

    let list: Vec<serde_json::Value> = groups
        .into_iter()
        .map(|(date, infos_map)| {
            // Keep a stable, chronological order (the map has none).
            let mut infos: Vec<serde_json::Value> = infos_map.into_values().collect();
            infos.sort_by(|a, b| {
                let key = |v: &serde_json::Value| {
                    (
                        match &v["datetime"] {
                            serde_json::Value::String(s) => s.clone(),
                            serde_json::Value::Null => String::new(),
                            other => other.to_string(),
                        },
                        v["id"].as_str().unwrap_or_default().to_string(),
                    )
                };
                key(a).cmp(&key(b))
            });
            let mut bucket = serde_json::json!({ "date": date, "infos": infos });
            if let Some(count) = counts.get(&date) {
                bucket["count"] = serde_json::json!(count);
            }
            bucket
        })
        .collect();

    serde_json::json!({ "list": list })
}

/// Normalize `category`, accepting any capitalization and surrounding space.
fn normalize_category(raw: &str) -> Result<String, McpError> {
    let lower = raw.trim().to_lowercase();
    // Names models reach for first; seen in production as failed calls.
    let lower = match lower.as_str() {
        "earnings" | "earning" | "financial" | "financials" | "reports" => "report".to_string(),
        "economic" | "economy" | "macro" | "macroeconomic" => "macrodata".to_string(),
        "dividends" => "dividend".to_string(),
        "splits" => "split".to_string(),
        "ipos" => "ipo".to_string(),
        "holiday" | "holidays" => "closed".to_string(),
        _ => lower,
    };
    if CATEGORY_VALUES.contains(&lower.as_str()) {
        Ok(lower)
    } else {
        Err(McpError::invalid_params(
            format!(
                "invalid category '{raw}', expected one of: {}",
                CATEGORY_VALUES.join(", ")
            ),
            None,
        ))
    }
}

/// Resolve the requested window: `start_date` defaults to today (UTC),
/// `end_date` to [`DEFAULT_RANGE_DAYS`] after `start_date`.
fn resolve_range(start: Option<&str>, end: Option<&str>) -> Result<(String, String), McpError> {
    let start_date = match start {
        Some(s) => parse::parse_date(s)?,
        None => time::OffsetDateTime::now_utc().date(),
    };
    let end_date = match end {
        Some(s) => parse::parse_date(s)?,
        None => start_date.saturating_add(time::Duration::days(DEFAULT_RANGE_DAYS)),
    };
    if end_date < start_date {
        return Err(McpError::invalid_params(
            format!("end_date {end_date} is earlier than start_date {start_date}"),
            None,
        ));
    }

    let fmt = |d: time::Date| -> Result<String, McpError> {
        d.format(DATE_FORMAT)
            .map_err(|e| Error::Other(format!("failed to format date: {e}")).into())
    };
    Ok((fmt(start_date)?, fmt(end_date)?))
}

pub async fn finance_calendar(
    mctx: &crate::tools::McpContext,
    p: FinanceCalendarParam,
) -> Result<CallToolResult, McpError> {
    let category = normalize_category(&p.category)?;
    let (start, end) = resolve_range(p.start_date.as_deref(), p.end_date.as_deref())?;
    let market_upper = p.market.as_deref().map(str::to_uppercase);

    let (days, rest) = days_between(&start, &end)?;
    // Set when the result misses part of the window, so the caller is told it
    // is short rather than silently reading it as complete.
    let mut partial_reason: Option<String> = rest.map(|first_missing| {
        format!(
            "stopped after {MAX_DAYS} days; events from {first_missing} to {end} are not included"
        )
    });

    // One request per day: the upstream answers each request with a single
    // date bucket, so walking its `next_date` cursor costs one sequential round
    // trip per date. Asking for each day directly lets them run side by side.
    let pace = Pace::new();
    let results: Vec<(String, Result<Vec<serde_json::Value>, DayError>)> = stream::iter(days)
        .map(|day| async {
            let pages = fetch_day(mctx, &pace, &category, market_upper.as_deref(), &day).await;
            (day, pages)
        })
        .buffered(CONCURRENCY)
        .collect()
        .await;

    // One bad day should not discard the days that succeeded: report what was
    // collected and name the days that are missing.
    let mut pages: Vec<serde_json::Value> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    let mut first_error: Option<DayError> = None;
    for (day, result) in results {
        match result {
            Ok(day_pages) => pages.extend(day_pages),
            Err(e) => {
                failed.push(day);
                first_error.get_or_insert(e);
            }
        }
    }
    if let Some(DayError { error, reason }) = first_error {
        if pages.is_empty() {
            return Err(*error);
        }
        partial_reason = Some(format!(
            "upstream request failed for {}: {reason}; their events are not included",
            failed.join(", ")
        ));
    }

    let merged = merge_pages(pages, &start, &end);
    let transformed = transform_json(
        serde_json::to_string(&merged)
            .map_err(Error::Serialize)?
            .as_bytes(),
    )
    .map_err(Error::Serialize)?;
    let mut value: serde_json::Value =
        serde_json::from_str(&transformed).map_err(Error::Serialize)?;
    convert_unix_paths(&mut value, &["list.*.infos.*.datetime"]);
    // Per category: dividend dates are UTC midnight and must stay as they are.
    localize_tool_output(&format!("finance_calendar:{category}"), &mut value, None);
    // Drop always-empty (chart_uid, financial_market_time), constant
    // (source_type=0), and display-only (icon URL, widget_short_display_date, the
    // empty data_kv `key`) fields from each event. These names collide with
    // neither the outer grouping `date` nor any field we keep. Verified across
    // both the dividend and report categories: `date_type` ("盘前"/"盘后") and
    // `live` (earnings-call object) carry real data in report events, so they
    // are deliberately NOT dropped.
    let mut drop: Vec<&str> = vec![
        "chart_uid",
        "financial_market_time",
        "source_type",
        "icon",
        "widget_short_display_date",
        "key",
    ];
    // `star` is a constant 0 for report/dividend, but for `macrodata` it is the
    // 1–3 event-importance rank (CPI / NFP / rate decisions) that a consumer
    // filters on — keep it there.
    if category != "macrodata" {
        drop.push("star");
    }
    crate::serialize::drop_keys(&mut value, &drop);
    if let Some(reason) = partial_reason {
        value["partial"] = serde_json::Value::Bool(true);
        value["partial_reason"] = serde_json::Value::String(reason);
    }
    let json = serde_json::to_string(&value).map_err(Error::Serialize)?;
    Ok(crate::tools::tool_result(json))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The days of one call go out one spacing apart, retries included, so a
    /// call stays under the gateway's per-second limit on its own.
    #[tokio::test]
    async fn one_calls_requests_are_spaced() {
        let pace = Pace::new();
        let start = tokio::time::Instant::now();
        for _ in 0..3 {
            pace.turn().await;
        }
        assert!(
            start.elapsed() >= 2 * REQUEST_SPACING,
            "three requests take at least two spacings: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn finance_calendar_accepts_start_and_end_for_the_date_range() {
        let p: FinanceCalendarParam = serde_json::from_value(serde_json::json!({
            "category": "report",
            "start": "2026-01-01",
            "end": "2026-01-05",
        }))
        .expect("start/end must still deserialize");
        assert_eq!(p.start_date.as_deref(), Some("2026-01-01"), "start");
        assert_eq!(p.end_date.as_deref(), Some("2026-01-05"), "end");
    }

    fn merge_pages_all(pages: impl IntoIterator<Item = serde_json::Value>) -> serde_json::Value {
        merge_pages(pages, "0000-00-00", "9999-99-99")
    }

    #[test]
    fn merge_pages_drops_buckets_outside_the_window() {
        // The upstream ignores date_end: a 12-07..12-09 window came back with
        // buckets up to 2027-02-05.
        let page = serde_json::json!({
            "list": [
                {"date": "2026-12-06", "count": 1, "infos": [{"id": "0"}]},
                {"date": "2026-12-07", "count": 1, "infos": [{"id": "1"}]},
                {"date": "2026-12-09", "count": 1, "infos": [{"id": "2"}]},
                {"date": "2026-12-11", "count": 7, "infos": [{"id": "3"}]},
                {"date": "2027-02-05", "count": 11, "infos": [{"id": "4"}]}
            ],
            "next_date": "2026-12-15"
        });
        let merged = merge_pages([page], "2026-12-07", "2026-12-09");
        let dates: Vec<&str> = merged["list"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["date"].as_str().unwrap())
            .collect();
        assert_eq!(dates, vec!["2026-12-07", "2026-12-09"]);
    }

    #[test]
    fn merge_pages_keeps_the_per_date_count() {
        // count=4 returned 4 of the 7 events on 2026-12-11; the bucket must
        // still say 7 so a caller can tell the date is incomplete.
        let page = serde_json::json!({
            "list": [{"date": "2026-12-11", "count": 7, "infos": [
                {"id": "1"}, {"id": "2"}, {"id": "3"}, {"id": "4"}
            ]}]
        });
        let merged = merge_pages_all([page]);
        assert_eq!(merged["list"][0]["count"], 7);
        assert_eq!(merged["list"][0]["infos"].as_array().unwrap().len(), 4);

        let no_count = serde_json::json!({"list": [{"date": "2026-12-11", "infos": []}]});
        assert!(
            merge_pages_all([no_count])["list"][0]
                .get("count")
                .is_none()
        );
    }

    #[test]
    fn category_accepts_the_names_models_try_first() {
        for (raw, want) in [
            ("earnings", "report"),
            ("Economic", "macrodata"),
            ("holidays", "closed"),
        ] {
            assert_eq!(
                normalize_category(raw).expect("an alias must resolve"),
                want,
                "{raw} must resolve to {want}"
            );
        }
        assert!(
            normalize_category("weather").is_err(),
            "an unknown category is rejected"
        );
    }

    #[test]
    fn merge_pages_concatenates_distinct_dates() {
        let page1 = serde_json::json!({
            "list": [{"date": "2026-05-23", "infos": [{"id": "1", "symbol": "AAPL.US", "datetime": "", "market": "US"}]}],
            "next_date": "2026-05-27"
        });
        let page2 = serde_json::json!({
            "list": [
                {"date": "2026-05-27", "infos": [{"id": "2", "symbol": "CRM.US", "datetime": "", "market": "US"}]},
                {"date": "2026-05-28", "infos": [{"id": "3", "symbol": "PDD.US", "datetime": "", "market": "US"}]}
            ]
        });
        let merged = merge_pages_all([page1, page2]);
        let list = merged["list"].as_array().unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[0]["date"], "2026-05-23");
        assert_eq!(list[1]["date"], "2026-05-27");
        assert_eq!(list[2]["date"], "2026-05-28");
    }

    #[test]
    fn merge_pages_deduplicates_by_id() {
        let dup_event =
            serde_json::json!({"id": "42", "symbol": "TSLA.US", "datetime": "", "market": "US"});
        let page1 = serde_json::json!({
            "list": [{"date": "2026-05-27", "infos": [dup_event.clone()]}]
        });
        let page2 = serde_json::json!({
            "list": [{"date": "2026-05-27", "infos": [dup_event]}]
        });
        let merged = merge_pages_all([page1, page2]);
        let infos = &merged["list"][0]["infos"];
        assert_eq!(
            infos.as_array().unwrap().len(),
            1,
            "duplicate id should collapse"
        );
    }

    #[test]
    fn merge_pages_deduplicates_no_id_by_datetime_market() {
        let event = serde_json::json!({"id": "", "symbol": "CLOSED", "datetime": "1748390400", "market": "US"});
        let page1 = serde_json::json!({"list": [{"date": "2026-05-27", "infos": [event.clone()]}]});
        let page2 = serde_json::json!({"list": [{"date": "2026-05-27", "infos": [event]}]});
        let merged = merge_pages_all([page1, page2]);
        assert_eq!(merged["list"][0]["infos"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn merge_pages_single_page() {
        let page = serde_json::json!({"list": [{"date": "2026-05-23", "infos": []}]});
        let merged = merge_pages_all([page]);
        assert_eq!(merged["list"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn merge_pages_empty() {
        let merged = merge_pages_all([serde_json::json!({"list": []})]);
        assert_eq!(merged["list"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn merge_pages_date_buckets_sorted() {
        let page1 = serde_json::json!({"list": [{"date": "2026-05-28", "infos": []}]});
        let page2 = serde_json::json!({"list": [{"date": "2026-05-23", "infos": []}]});
        let merged = merge_pages_all([page1, page2]);
        let dates: Vec<&str> = merged["list"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["date"].as_str().unwrap())
            .collect();
        assert_eq!(
            dates,
            vec!["2026-05-23", "2026-05-28"],
            "dates must be sorted"
        );
    }

    #[test]
    fn normalize_category_accepts_known_values_case_insensitively() {
        assert_eq!(normalize_category("report").unwrap(), "report");
        assert_eq!(normalize_category("  MacroData ").unwrap(), "macrodata");
    }

    #[test]
    fn every_advertised_category_and_market_is_accepted() {
        for category in CATEGORY_VALUES {
            assert_eq!(
                normalize_category(category).expect("advertised category must be accepted"),
                *category,
                "category {category} must normalize to itself"
            );
        }
        for market in CALENDAR_MARKET_VALUES {
            assert_eq!(
                market.to_uppercase(),
                *market,
                "market {market} must survive the upper-casing sent upstream"
            );
        }
    }

    #[test]
    fn normalize_category_rejects_unknown_value_and_lists_candidates() {
        let err = normalize_category("weather").unwrap_err();
        assert!(
            err.message.contains("report") && err.message.contains("macrodata"),
            "error should list the accepted categories, got: {}",
            err.message
        );
    }

    #[test]
    fn resolve_range_defaults_to_today_plus_a_week() {
        let (start, end) = resolve_range(None, None).unwrap();
        let today = time::OffsetDateTime::now_utc().date();
        assert_eq!(start, today.format(DATE_FORMAT).unwrap());
        assert_eq!(
            end,
            today
                .saturating_add(time::Duration::days(DEFAULT_RANGE_DAYS))
                .format(DATE_FORMAT)
                .unwrap()
        );
    }

    #[test]
    fn resolve_range_defaults_end_relative_to_given_start() {
        let (start, end) = resolve_range(Some("2026-01-01"), None).unwrap();
        assert_eq!(start, "2026-01-01");
        assert_eq!(end, "2026-01-08");
    }

    #[test]
    fn resolve_range_keeps_an_explicit_window() {
        let (start, end) = resolve_range(Some("2026-01-01"), Some("2026-01-05")).unwrap();
        assert_eq!((start.as_str(), end.as_str()), ("2026-01-01", "2026-01-05"));
    }

    #[test]
    fn resolve_range_rejects_an_inverted_window() {
        let err = resolve_range(Some("2026-01-10"), Some("2026-01-01")).unwrap_err();
        assert!(
            err.message.contains("earlier than"),
            "unexpected message: {}",
            err.message
        );
    }

    #[test]
    fn resolve_range_rejects_a_malformed_date() {
        assert!(resolve_range(Some("2026/01/01"), None).is_err());
    }

    #[test]
    fn days_between_lists_each_day_inclusive() {
        let (days, rest) = days_between("2026-12-30", "2027-01-02").unwrap();
        assert_eq!(
            days,
            vec!["2026-12-30", "2026-12-31", "2027-01-01", "2027-01-02"]
        );
        assert!(rest.is_none(), "a short window is complete");

        let (days, rest) = days_between("2026-12-03", "2026-12-03").unwrap();
        assert_eq!(days, vec!["2026-12-03"]);
        assert!(rest.is_none(), "a one-day window is complete");
    }

    #[test]
    fn days_between_caps_a_long_window() {
        let (days, rest) = days_between("2026-01-01", "2026-03-31").unwrap();
        assert_eq!(days.len(), MAX_DAYS);
        assert_eq!(days.last().map(String::as_str), Some("2026-01-31"));
        assert_eq!(rest.as_deref(), Some("2026-02-01"));
    }

    #[test]
    fn events_on_counts_only_the_requested_day() {
        let page = serde_json::json!({"list": [
            {"date": "2026-12-04", "infos": [{"id": "1"}, {"id": "2"}]},
            {"date": "2026-12-05", "infos": [{"id": "3"}]}
        ]});
        assert_eq!(events_on(&page, "2026-12-04"), 2);
        assert_eq!(events_on(&page, "2026-12-06"), 0);
        assert_eq!(events_on(&serde_json::json!({}), "2026-12-04"), 0);
    }
}
