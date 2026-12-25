use longbridge::Market;
use longbridge::quote::{
    AdjustType, CalcIndex, FilterWarrantExpiryDate, FilterWarrantInOutBoundsType, Period,
    SecurityListCategory, SortOrderType, TradeSessions, WarrantSortBy, WarrantStatus, WarrantType,
};
use rmcp::model::ErrorData as McpError;
use time::Date;

use crate::tools::support::enum_args::loose_key;
use crate::tools::support::exchange_time::{has_known_zone, to_exchange_time};
use crate::tools::support::us_market::new_york_instant;

const DATE_FORMAT: &[time::format_description::BorrowedFormatItem<'_>] =
    time::macros::format_description!("[year]-[month]-[day]");

const PRIMITIVE_DATETIME_FORMAT: &[time::format_description::BorrowedFormatItem<'_>] =
    time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]");

/// Check that `value` (the `name` argument) can be interpolated into a request
/// path as a single segment. The HTTP client normalizes `..` segments, so a
/// value containing `/`, `..`, `?`, `#` or `%` could otherwise send the request,
/// with the caller's token, to a different endpoint.
pub fn path_segment<'a>(name: &str, value: &'a str) -> Result<&'a str, McpError> {
    if value.trim().is_empty() {
        return Err(McpError::invalid_params(
            format!("{name} is required but was empty"),
            None,
        ));
    }
    let safe = !value.is_empty()
        && !value.contains("..")
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    if safe {
        Ok(value)
    } else {
        Err(McpError::invalid_params(
            format!("invalid {name} {value:?}: only letters, digits, '.', '-' and '_' are allowed"),
            None,
        ))
    }
}

/// Rewrites minute spellings such as `min_5`, `min5`, `5min`, `5mins` or
/// `5minute` to the canonical `5m`; anything else is returned unchanged.
fn canonical_minutes(lower: &str) -> Option<String> {
    let digits = lower
        .strip_prefix("min_")
        .or_else(|| lower.strip_prefix("min"))
        .or_else(|| {
            ["minutes", "minute", "mins", "min"]
                .iter()
                .find_map(|suffix| lower.strip_suffix(suffix))
                .map(|rest| rest.trim_end_matches('_'))
        })?;
    (!digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())).then(|| format!("{digits}m"))
}

pub fn parse_period(s: &str) -> Result<Period, McpError> {
    let trimmed = s.trim();
    // `1M`–`3M` mean minutes here but months in other APIs (`1M` on
    // Binance/TradingView, `3M` a quarter); refuse rather than guess. Larger
    // counts such as `5M` or `60M` can only be minutes.
    if matches!(trimmed, "1M" | "2M" | "3M") {
        let n = &trimmed[..1];
        return Err(McpError::invalid_params(
            format!(
                "ambiguous period: '{s}'; use '{n}m' for {n}-minute bars, or 'month' / \
                 'quarter' / 'year' for monthly or longer bars"
            ),
            None,
        ));
    }
    let mut lower = trimmed.to_lowercase();
    if let Some(minutes) = canonical_minutes(&lower) {
        lower = minutes;
    }
    // Common spellings from other APIs. "1m" stays one minute, so a month is
    // only "1mo"/"monthly".
    let canonical = match lower.as_str() {
        "1d" | "d" | "daily" | "1day" => "day",
        "1w" | "w" | "weekly" | "1week" => "week",
        "1mo" | "mo" | "monthly" | "1month" => "month",
        "1q" | "q" | "quarterly" => "quarter",
        "1y" | "y" | "yearly" | "annual" => "year",
        "1h" | "h" | "hourly" => "60m",
        "2h" => "120m",
        "3h" => "180m",
        "4h" => "240m",
        other => other,
    };
    match canonical {
        "1m" => Ok(Period::OneMinute),
        "2m" => Ok(Period::TwoMinute),
        "3m" => Ok(Period::ThreeMinute),
        "5m" => Ok(Period::FiveMinute),
        "10m" => Ok(Period::TenMinute),
        "15m" => Ok(Period::FifteenMinute),
        "20m" => Ok(Period::TwentyMinute),
        "30m" => Ok(Period::ThirtyMinute),
        "45m" => Ok(Period::FortyFiveMinute),
        "60m" => Ok(Period::SixtyMinute),
        "120m" => Ok(Period::TwoHour),
        "180m" => Ok(Period::ThreeHour),
        "240m" => Ok(Period::FourHour),
        "day" => Ok(Period::Day),
        "week" => Ok(Period::Week),
        "month" => Ok(Period::Month),
        "quarter" => Ok(Period::Quarter),
        "year" => Ok(Period::Year),
        _ => Err(McpError::invalid_params(
            format!(
                "invalid period: '{s}', expected one of: 1m, 2m, 3m, 5m, 10m, 15m, 20m, 30m, \
                 45m, 60m, 120m, 180m, 240m, day, week, month, quarter, year"
            ),
            None,
        )),
    }
}

/// The canonical `period` values [`parse_period`] accepts, most used first:
/// the published `enum` (a client shows only the first few). Aliases such as
/// `1d` or `daily` are still accepted but not advertised.
pub const PERIOD_VALUES: &[&str] = &[
    "day", "week", "month", "1m", "5m", "15m", "30m", "60m", "year", "quarter", "2m", "3m", "10m",
    "20m", "45m", "120m", "180m", "240m",
];

/// The `trade_sessions` values [`parse_trade_sessions`] accepts.
pub const TRADE_SESSIONS_VALUES: &[&str] = &["all", "intraday"];

pub fn parse_trade_sessions(s: &str) -> Result<TradeSessions, McpError> {
    match s.trim().to_lowercase().as_str() {
        "intraday" => Ok(TradeSessions::Intraday),
        "all" => Ok(TradeSessions::All),
        _ => Err(McpError::invalid_params(
            format!(
                "invalid trade_sessions: '{s}', expected 'intraday' (regular hours) or 'all' \
                 (adds pre-market, post-market and overnight). There is no single extended \
                 session: for one, pass 'all' and keep the bars whose timestamp falls in it \
                 (session hours from trading_session)."
            ),
            None,
        )),
    }
}

/// The market codes [`parse_market`] accepts. A tool that supports only some
/// markets, or more, publishes its own list instead.
pub const MARKET_VALUES: &[&str] = &["US", "HK", "CN", "SG"];

pub fn parse_market(s: &str) -> Result<Market, McpError> {
    s.trim().to_uppercase().parse::<Market>().map_err(|_| {
        McpError::invalid_params(
            format!("invalid market: '{s}', expected one of: US, HK, CN, SG"),
            None,
        )
    })
}

pub fn parse_date(s: &str) -> Result<Date, McpError> {
    Date::parse(s, DATE_FORMAT).map_err(|e| {
        McpError::invalid_params(
            format!("invalid date '{s}': {e}; expected yyyy-mm-dd, e.g. 2026-12-18"),
            None,
        )
    })
}

/// Parse the start of a time range: an RFC3339 datetime, or a bare
/// `yyyy-mm-dd` date read as the start of that day in UTC.
pub fn parse_rfc3339(s: &str) -> Result<time::OffsetDateTime, McpError> {
    parse_datetime_or_date(s, time::Time::MIDNIGHT, utc_instant)
}

/// Parse the end of a time range: an RFC3339 datetime, or a bare
/// `yyyy-mm-dd` date read as the end of that day in UTC, so the day is
/// included.
pub fn parse_rfc3339_end(s: &str) -> Result<time::OffsetDateTime, McpError> {
    parse_datetime_or_date(s, time::macros::time!(23:59:59), utc_instant)
}

/// Like [`parse_rfc3339`], but a bare date is the start of that day in New
/// York (America/New_York, EST/EDT) — the US-market day.
pub fn parse_rfc3339_new_york(s: &str) -> Result<time::OffsetDateTime, McpError> {
    parse_datetime_or_date(s, time::Time::MIDNIGHT, new_york_instant)
}

/// Like [`parse_rfc3339_end`], but a bare date is the end of that day in New
/// York (America/New_York, EST/EDT) — the US-market day.
pub fn parse_rfc3339_end_new_york(s: &str) -> Result<time::OffsetDateTime, McpError> {
    parse_datetime_or_date(s, time::macros::time!(23:59:59), new_york_instant)
}

/// Like [`parse_rfc3339`], but a bare date is the start of that day in Hong
/// Kong time (UTC+8, no daylight saving) — the day an AP-account user means.
pub fn parse_rfc3339_hong_kong(s: &str) -> Result<time::OffsetDateTime, McpError> {
    parse_datetime_or_date(s, time::Time::MIDNIGHT, hong_kong_instant)
}

/// Like [`parse_rfc3339_end`], but a bare date is the end of that day in Hong
/// Kong time (UTC+8).
pub fn parse_rfc3339_end_hong_kong(s: &str) -> Result<time::OffsetDateTime, McpError> {
    parse_datetime_or_date(s, time::macros::time!(23:59:59), hong_kong_instant)
}

fn hong_kong_instant(date: Date, time_of_day: time::Time) -> time::OffsetDateTime {
    date.with_time(time_of_day)
        .assume_offset(time::macros::offset!(+8))
}

fn utc_instant(date: Date, time_of_day: time::Time) -> time::OffsetDateTime {
    date.with_time(time_of_day).assume_utc()
}

/// Parses `s` as RFC3339, or as a bare date placed at `time_of_day` by
/// `instant` (which fixes the time zone the date is read in).
fn parse_datetime_or_date<F>(
    s: &str,
    time_of_day: time::Time,
    instant: F,
) -> Result<time::OffsetDateTime, McpError>
where
    F: Fn(Date, time::Time) -> time::OffsetDateTime,
{
    let s = s.trim();
    time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
        .or_else(|e| {
            Date::parse(s, DATE_FORMAT)
                .map(|d| instant(d, time_of_day))
                .map_err(|_| e)
        })
        .map_err(|e| {
            McpError::invalid_params(
                format!(
                    "invalid datetime '{s}': {e}; expected RFC3339 such as \
                     2026-09-01T00:00:00Z, or a date such as 2026-09-01"
                ),
                None,
            )
        })
}

/// `yyyy-mm-ddTHH:MM`, the seconds-less form models often send.
const PRIMITIVE_DATETIME_NO_SECONDS_FORMAT: &[time::format_description::BorrowedFormatItem<'_>] =
    time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]");

/// `yyyy-mm-ddTHH:MM:SS.fff`, fractional seconds without an offset.
const PRIMITIVE_DATETIME_SUBSECOND_FORMAT: &[time::format_description::BorrowedFormatItem<'_>] =
    time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond]");

/// `+08:00` / `-05:00`, how offsets are written back to the model.
const OFFSET_FORMAT: &[time::format_description::BorrowedFormatItem<'_>] =
    time::macros::format_description!("[offset_hour sign:mandatory]:[offset_minute]");

/// `dt` as `yyyy-mm-ddTHH:MM:SS`, a form the parsers below accept back.
fn format_local(dt: time::PrimitiveDateTime) -> String {
    dt.format(PRIMITIVE_DATETIME_FORMAT)
        .unwrap_or_else(|_| dt.to_string())
}

fn format_offset(offset: time::UtcOffset) -> String {
    offset
        .format(OFFSET_FORMAT)
        .unwrap_or_else(|_| offset.to_string())
}

/// Trim `s`; when it starts with a `yyyy-mm-dd` date, join the date and a
/// time separated by whitespace with `T`, upper-case a lowercase `t`
/// separator and trailing `z`, and write a colon-less trailing offset
/// (`+0800`) as `+08:00`. Anything else is only trimmed.
fn normalize_datetime(s: &str) -> String {
    let trimmed = s.trim();
    let starts_with_date = trimmed
        .get(..10)
        .is_some_and(|prefix| Date::parse(prefix, DATE_FORMAT).is_ok());
    if !starts_with_date {
        return trimmed.to_owned();
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    let mut out = match parts.as_slice() {
        [date, time] => format!("{date}T{time}"),
        _ => trimmed.to_owned(),
    };
    if out.as_bytes().get(10) == Some(&b't') {
        out.replace_range(10..11, "T");
    }
    if out.len() > 10 && out.ends_with('z') {
        out.pop();
        out.push('Z');
    }
    let bytes = out.as_bytes();
    let n = bytes.len();
    if n > 15
        && bytes[10] == b'T'
        && matches!(bytes[n - 5], b'+' | b'-')
        && bytes[n - 4..].iter().all(u8::is_ascii_digit)
    {
        out.insert(n - 2, ':');
    }
    out
}

/// An RFC3339 input whose offset this module will not read as exchange time.
enum OffsetProblem {
    /// The market's clock is unknown, so the offset cannot be checked.
    UnknownZone,
    /// The offset differs from the exchange's at that instant.
    Mismatch {
        given: time::UtcOffset,
        exchange: time::UtcOffset,
        /// The instant on the exchange's clock.
        local: time::PrimitiveDateTime,
        /// The wall-clock time as written, offset dropped.
        wall: time::PrimitiveDateTime,
    },
}

/// `Ok(None)` when `s` is not RFC3339; `Ok(Some(local))` when it carries the
/// exchange's own offset (such as a returned bar `timestamp`); otherwise the
/// reason the offset is refused. Offsets are never converted: models append
/// one (often `Z`) to a wall-clock time they mean in exchange time, and a
/// silent conversion would answer for a different hour.
fn exchange_local_from_rfc3339(
    s: &str,
    symbol: &str,
) -> Result<Option<time::PrimitiveDateTime>, OffsetProblem> {
    let Ok(instant) =
        time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
    else {
        return Ok(None);
    };
    if !has_known_zone(symbol) {
        return Err(OffsetProblem::UnknownZone);
    }
    let local = to_exchange_time(instant, symbol);
    let wall = time::PrimitiveDateTime::new(instant.date(), instant.time());
    if local.offset() == instant.offset() {
        return Ok(Some(wall));
    }
    Err(OffsetProblem::Mismatch {
        given: instant.offset(),
        exchange: local.offset(),
        local: time::PrimitiveDateTime::new(local.date(), local.time()),
        wall,
    })
}

/// Parse a reference time in the local time of the exchange `symbol` trades
/// on: `yyyy-mm-ddTHH:MM:SS`, optionally without seconds or with fractional
/// seconds (whitespace instead of `T` is accepted), a bare `yyyy-mm-dd`
/// (midnight), or an RFC3339 time carrying the exchange's own UTC offset,
/// such as the `timestamp` the candlestick tools return
/// (`2026-12-18T00:00:00-05:00`). Any other offset, or any offset for a
/// market whose clock is unknown, is rejected (see
/// [`exchange_local_from_rfc3339`]); the error names both readings.
pub fn parse_exchange_local_datetime(
    raw: &str,
    symbol: &str,
) -> Result<time::PrimitiveDateTime, McpError> {
    let s = normalize_datetime(raw);
    let raw = raw.trim();
    match exchange_local_from_rfc3339(&s, symbol) {
        Ok(Some(local)) => return Ok(local),
        Ok(None) => {}
        Err(OffsetProblem::UnknownZone) => {
            return Err(McpError::invalid_params(
                format!(
                    "time '{raw}' carries a UTC offset, but the exchange clock of {symbol} is \
                     unknown, so it cannot be checked. Pass the exchange local time without \
                     an offset, as yyyy-mm-ddTHH:MM:SS"
                ),
                None,
            ));
        }
        Err(OffsetProblem::Mismatch {
            given,
            exchange,
            local,
            wall,
        }) => {
            return Err(McpError::invalid_params(
                format!(
                    "time '{raw}' has UTC offset {}, but {symbol} trades at UTC offset {}; \
                     offsets are not converted. Pass exchange local time without an offset: \
                     {} if you meant that wall-clock time at the exchange, or {} for that \
                     instant",
                    format_offset(given),
                    format_offset(exchange),
                    format_local(wall),
                    format_local(local),
                ),
                None,
            ));
        }
    }
    time::PrimitiveDateTime::parse(&s, PRIMITIVE_DATETIME_FORMAT)
        .or_else(|_| time::PrimitiveDateTime::parse(&s, PRIMITIVE_DATETIME_NO_SECONDS_FORMAT))
        .or_else(|_| time::PrimitiveDateTime::parse(&s, PRIMITIVE_DATETIME_SUBSECOND_FORMAT))
        .or_else(|e| {
            Date::parse(&s, DATE_FORMAT)
                .map(|d| d.with_time(time::Time::MIDNIGHT))
                .map_err(|_| e)
        })
        .map_err(|e| {
            McpError::invalid_params(
                format!(
                    "invalid datetime '{raw}': {e}; expected exchange local time such as \
                     2026-12-18T09:30:00, a date such as 2026-12-18, or a bar timestamp \
                     such as 2026-12-18T00:00:00-05:00"
                ),
                None,
            )
        })
}

/// Parse a trading date: `yyyy-mm-dd`, or a datetime starting with one
/// (such as a bar `timestamp`, or a midnight `...T00:00:00Z` a client
/// produced), whose date is taken as written. A date parameter names a day,
/// so the offset is ignored rather than converted: a model that sends a
/// timestamp means the date it wrote.
pub fn parse_exchange_local_date(raw: &str) -> Result<Date, McpError> {
    let s = normalize_datetime(raw);
    let well_formed = s.len() == 10
        || time::OffsetDateTime::parse(&s, &time::format_description::well_known::Rfc3339).is_ok()
        || [
            PRIMITIVE_DATETIME_FORMAT,
            PRIMITIVE_DATETIME_NO_SECONDS_FORMAT,
            PRIMITIVE_DATETIME_SUBSECOND_FORMAT,
        ]
        .iter()
        .any(|format| time::PrimitiveDateTime::parse(&s, format).is_ok());
    let date = s
        .get(..10)
        .filter(|_| well_formed)
        .and_then(|prefix| Date::parse(prefix, DATE_FORMAT).ok());
    date.ok_or_else(|| {
        McpError::invalid_params(
            format!(
                "invalid date '{}'; expected the exchange trading date as yyyy-mm-dd, e.g. \
                 2026-12-18 (a bar timestamp is also accepted)",
                raw.trim()
            ),
            None,
        )
    })
}

pub fn parse_adjust_type(forward_adjust: bool) -> AdjustType {
    if forward_adjust {
        AdjustType::ForwardAdjust
    } else {
        AdjustType::NoAdjust
    }
}

/// The `sort_by` values [`parse_warrant_sort_by`] accepts, most used first.
pub const WARRANT_SORT_BY_VALUES: &[&str] = &[
    "Volume",
    "Turnover",
    "ChangeRate",
    "LastDone",
    "ExpiryDate",
    "Premium",
    "ImpliedVolatility",
    "Delta",
    "StrikePrice",
    "ChangeValue",
    "OutstandingRatio",
    "OutstandingQuantity",
    "ItmOtm",
    "UpperStrikePrice",
    "LowerStrikePrice",
];

pub fn parse_warrant_sort_by(s: &str) -> Result<WarrantSortBy, McpError> {
    match s {
        "LastDone" => Ok(WarrantSortBy::LastDone),
        "ChangeRate" => Ok(WarrantSortBy::ChangeRate),
        "ChangeValue" => Ok(WarrantSortBy::ChangeValue),
        "Volume" => Ok(WarrantSortBy::Volume),
        "Turnover" => Ok(WarrantSortBy::Turnover),
        "ExpiryDate" => Ok(WarrantSortBy::ExpiryDate),
        "StrikePrice" => Ok(WarrantSortBy::StrikePrice),
        "UpperStrikePrice" => Ok(WarrantSortBy::UpperStrikePrice),
        "LowerStrikePrice" => Ok(WarrantSortBy::LowerStrikePrice),
        "OutstandingQuantity" => Ok(WarrantSortBy::OutstandingQuantity),
        "OutstandingRatio" => Ok(WarrantSortBy::OutstandingRatio),
        "Premium" => Ok(WarrantSortBy::Premium),
        "ItmOtm" => Ok(WarrantSortBy::ItmOtm),
        "ImpliedVolatility" => Ok(WarrantSortBy::ImpliedVolatility),
        "Delta" => Ok(WarrantSortBy::Delta),
        _ => Err(McpError::invalid_params(
            format!("invalid sort_by: {s}"),
            None,
        )),
    }
}

/// The `sort_order` values [`parse_sort_order_type`] accepts.
pub const SORT_ORDER_VALUES: &[&str] = &["Descending", "Ascending"];

pub fn parse_sort_order_type(s: &str) -> Result<SortOrderType, McpError> {
    match s {
        "Ascending" => Ok(SortOrderType::Ascending),
        "Descending" => Ok(SortOrderType::Descending),
        _ => Err(McpError::invalid_params(
            format!("invalid sort_order: {s}, expected 'Ascending' or 'Descending'"),
            None,
        )),
    }
}

/// Every calc index `calc_indexes` accepts, by its canonical name.
const CALC_INDEXES: &[(&str, CalcIndex)] = &[
    ("LastDone", CalcIndex::LastDone),
    ("ChangeValue", CalcIndex::ChangeValue),
    ("ChangeRate", CalcIndex::ChangeRate),
    ("Volume", CalcIndex::Volume),
    ("PeTtmRatio", CalcIndex::PeTtmRatio),
    ("PbRatio", CalcIndex::PbRatio),
    ("DividendRatioTtm", CalcIndex::DividendRatioTtm),
    ("TurnoverRate", CalcIndex::TurnoverRate),
    ("TotalMarketValue", CalcIndex::TotalMarketValue),
    ("Turnover", CalcIndex::Turnover),
    ("YtdChangeRate", CalcIndex::YtdChangeRate),
    ("CapitalFlow", CalcIndex::CapitalFlow),
    ("Amplitude", CalcIndex::Amplitude),
    ("VolumeRatio", CalcIndex::VolumeRatio),
    ("FiveDayChangeRate", CalcIndex::FiveDayChangeRate),
    ("TenDayChangeRate", CalcIndex::TenDayChangeRate),
    ("HalfYearChangeRate", CalcIndex::HalfYearChangeRate),
    ("FiveMinutesChangeRate", CalcIndex::FiveMinutesChangeRate),
    ("ExpiryDate", CalcIndex::ExpiryDate),
    ("StrikePrice", CalcIndex::StrikePrice),
    ("UpperStrikePrice", CalcIndex::UpperStrikePrice),
    ("LowerStrikePrice", CalcIndex::LowerStrikePrice),
    ("OutstandingQty", CalcIndex::OutstandingQty),
    ("OutstandingRatio", CalcIndex::OutstandingRatio),
    ("Premium", CalcIndex::Premium),
    ("ItmOtm", CalcIndex::ItmOtm),
    ("ImpliedVolatility", CalcIndex::ImpliedVolatility),
    ("WarrantDelta", CalcIndex::WarrantDelta),
    ("CallPrice", CalcIndex::CallPrice),
    ("ToCallPrice", CalcIndex::ToCallPrice),
    ("EffectiveLeverage", CalcIndex::EffectiveLeverage),
    ("LeverageRatio", CalcIndex::LeverageRatio),
    ("ConversionRatio", CalcIndex::ConversionRatio),
    ("BalancePoint", CalcIndex::BalancePoint),
    ("OpenInterest", CalcIndex::OpenInterest),
    ("Delta", CalcIndex::Delta),
    ("Gamma", CalcIndex::Gamma),
    ("Theta", CalcIndex::Theta),
    ("Vega", CalcIndex::Vega),
    ("Rho", CalcIndex::Rho),
];

/// The canonical calc index names [`parse_calc_index`] accepts, in the order
/// of [`CALC_INDEXES`]: the default set first, then the rest.
pub const CALC_INDEX_VALUES: &[&str] = &{
    let mut names = [""; CALC_INDEXES.len()];
    let mut i = 0;
    while i < names.len() {
        names[i] = CALC_INDEXES[i].0;
        i += 1;
    }
    names
};

/// The response field a calc index comes back under: its canonical name in
/// snake_case (`PeTtmRatio` → `pe_ttm_ratio`).
pub fn calc_index_field(index: CalcIndex) -> Option<String> {
    let (name, _) = CALC_INDEXES.iter().find(|(_, i)| *i == index)?;
    let mut field = String::with_capacity(name.len() + 4);
    for (pos, c) in name.chars().enumerate() {
        if c.is_ascii_uppercase() && pos > 0 {
            field.push('_');
        }
        field.push(c.to_ascii_lowercase());
    }
    Some(field)
}

/// Parse a calc index name. Case, `_`, `-` and spaces are ignored, so
/// "pe_ttm_ratio" and "peTtmRatio" both mean `PeTtmRatio`.
pub fn parse_calc_index(s: &str) -> Result<CalcIndex, McpError> {
    let wanted = loose_key(s);
    CALC_INDEXES
        .iter()
        .find(|(name, _)| loose_key(name) == wanted)
        .map(|(_, index)| *index)
        .ok_or_else(|| {
            let names: Vec<&str> = CALC_INDEXES.iter().map(|(name, _)| *name).collect();
            McpError::invalid_params(
                format!(
                    "invalid calc_index: '{s}', expected one of: {}",
                    names.join(", ")
                ),
                None,
            )
        })
}

/// The `category` values [`parse_security_list_category`] accepts.
pub const SECURITY_LIST_CATEGORY_VALUES: &[&str] = &["Overnight"];

pub fn parse_security_list_category(s: &str) -> Result<SecurityListCategory, McpError> {
    match s {
        "Overnight" => Ok(SecurityListCategory::Overnight),
        _ => Err(McpError::invalid_params(
            format!("invalid category: {s}, expected 'Overnight'"),
            None,
        )),
    }
}

/// The `warrant_type` values [`parse_warrant_type`] accepts.
pub const WARRANT_TYPE_VALUES: &[&str] = &["Call", "Put", "Bull", "Bear", "Inline"];

pub fn parse_warrant_type(s: &str) -> Result<WarrantType, McpError> {
    match s {
        "Call" => Ok(WarrantType::Call),
        "Put" => Ok(WarrantType::Put),
        "Bull" => Ok(WarrantType::Bull),
        "Bear" => Ok(WarrantType::Bear),
        "Inline" => Ok(WarrantType::Inline),
        _ => Err(McpError::invalid_params(
            format!("invalid warrant_type: {s}, expected Call/Put/Bull/Bear/Inline"),
            None,
        )),
    }
}

/// The `expiry_date` values [`parse_warrant_expiry_date`] accepts: under 3
/// months, 3–6 months, 6–12 months, over 12 months.
pub const WARRANT_EXPIRY_DATE_VALUES: &[&str] = &["LT_3", "Between_3_6", "Between_6_12", "GT_12"];

pub fn parse_warrant_expiry_date(s: &str) -> Result<FilterWarrantExpiryDate, McpError> {
    match s {
        "LT_3" => Ok(FilterWarrantExpiryDate::LT_3),
        "Between_3_6" => Ok(FilterWarrantExpiryDate::Between_3_6),
        "Between_6_12" => Ok(FilterWarrantExpiryDate::Between_6_12),
        "GT_12" => Ok(FilterWarrantExpiryDate::GT_12),
        _ => Err(McpError::invalid_params(
            format!("invalid expiry_date: {s}, expected LT_3/Between_3_6/Between_6_12/GT_12"),
            None,
        )),
    }
}

/// The `price_type` values [`parse_warrant_price_type`] accepts.
pub const WARRANT_PRICE_TYPE_VALUES: &[&str] = &["In", "Out"];

pub fn parse_warrant_price_type(s: &str) -> Result<FilterWarrantInOutBoundsType, McpError> {
    match s {
        "In" => Ok(FilterWarrantInOutBoundsType::In),
        "Out" => Ok(FilterWarrantInOutBoundsType::Out),
        _ => Err(McpError::invalid_params(
            format!("invalid price_type: {s}, expected In/Out"),
            None,
        )),
    }
}

/// The `status` values [`parse_warrant_status`] accepts.
pub const WARRANT_STATUS_VALUES: &[&str] = &["Normal", "Suspend", "PrepareList"];

pub fn parse_warrant_status(s: &str) -> Result<WarrantStatus, McpError> {
    match s {
        "Suspend" => Ok(WarrantStatus::Suspend),
        "PrepareList" => Ok(WarrantStatus::PrepareList),
        "Normal" => Ok(WarrantStatus::Normal),
        _ => Err(McpError::invalid_params(
            format!("invalid status: {s}, expected Suspend/PrepareList/Normal"),
            None,
        )),
    }
}

/// Whether `symbol` is a Hong Kong (`true`) or US (`false`) symbol, for the
/// short-selling tools, which only have HK and US data. Any other market is
/// refused instead of being looked up as a US symbol.
pub fn hk_or_us_symbol(symbol: &str) -> Result<bool, McpError> {
    let upper = symbol.trim().to_ascii_uppercase();
    if upper.ends_with(".HK") {
        Ok(true)
    } else if upper.ends_with(".US") {
        Ok(false)
    } else {
        Err(McpError::invalid_params(
            format!(
                "invalid symbol: {symbol:?}, short-selling data covers HK and US stocks only (e.g. 700.HK, AAPL.US)"
            ),
            None,
        ))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn path_segment_accepts_symbols_and_ids() {
        for ok in [
            "700.HK",
            "AAPL.US",
            ".VIX.US",
            "600519.SH",
            "BTCUSD.HAS",
            "AAPL230317P160000.US",
            "BRK-B.US",
            "D05.SG",
            "1234567890123456789",
            "strategy_42",
        ] {
            assert_eq!(super::path_segment("id", ok).ok(), Some(ok), "{ok}");
        }
    }

    #[test]
    fn short_selling_symbols_are_hk_or_us() {
        assert!(super::hk_or_us_symbol("700.hk").expect("hk"), "HK is HK");
        assert!(!super::hk_or_us_symbol("AAPL.US").expect("us"), "US is US");
        assert!(
            super::hk_or_us_symbol("600519.SH").is_err(),
            "A-shares have no short-selling data"
        );
    }

    /// SDK methods that interpolate their first argument into the request path.
    const SDK_PATH_METHODS: &[&str] = &[
        ".topics(",
        ".topic_detail(",
        ".list_topic_replies(",
        ".create_topic_reply(",
        ".signal(",
        ".macroeconomic(",
    ];

    /// Every tool source file, read at test time so a new file is covered too.
    fn tool_sources() -> Vec<(String, String)> {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/tools");
        let mut files: Vec<_> = std::fs::read_dir(&dir)
            .expect("src/tools is readable")
            .map(|entry| entry.expect("directory entry").path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "rs"))
            .collect();
        files.sort();
        files
            .into_iter()
            .map(|path| {
                let source = std::fs::read_to_string(&path).expect("tool source is readable");
                // Test fixtures after the module are not tool code.
                let code = source
                    .split("#[cfg(test)]")
                    .next()
                    .unwrap_or("")
                    .to_string();
                let name = path
                    .file_name()
                    .expect("file name")
                    .to_string_lossy()
                    .into_owned();
                (name, code)
            })
            .collect()
    }

    /// Tool code must not interpolate a raw parameter (`p.xxx`) into a request
    /// path, nor hand one to an SDK method that does, without running it
    /// through [`super::path_segment`] first.
    ///
    /// This is a text check, so it has blind spots: a parameter first copied
    /// into a local (`let id = p.id; format!("/v1/x/{id}")`) is not traced,
    /// and an SDK method that builds its path from an argument is covered only
    /// once it is listed in [`SDK_PATH_METHODS`]. Validate at the call site
    /// regardless; this test only catches the common direct form.
    #[test]
    fn tool_paths_do_not_interpolate_raw_params() {
        let sources = tool_sources();
        assert!(
            sources.len() > 20,
            "expected every tool module, got {}",
            sources.len()
        );
        let mut offenders = Vec::new();
        for (file, code) in &sources {
            for (at, _) in code.match_indices("format!(\"/v") {
                let call: String = code[at..].chars().take_while(|c| *c != ';').collect();
                if call.contains(", p.") || call.contains("{p.") {
                    offenders.push(format!("{file}: {}", call.lines().next().unwrap_or("")));
                }
            }
            for function in code.split("pub async fn ").skip(1) {
                let name = function.split('(').next().unwrap_or("").trim();
                let calls_sdk_path = SDK_PATH_METHODS.iter().any(|method| {
                    function
                        .match_indices(method)
                        .any(|(at, _)| function[at + method.len()..].trim_start().starts_with("p."))
                });
                if calls_sdk_path && !function.contains("path_segment(") {
                    offenders.push(format!("{file}: {name} passes a raw param to an SDK path"));
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "raw params interpolated into request paths: {offenders:#?}"
        );
    }

    /// Each of these would reach another endpoint once `..` is normalized, e.g.
    /// `/v1/sharelists/../trade/order?order_id=1` becomes `/v1/trade/order`.
    #[test]
    fn path_segment_rejects_traversal_and_url_syntax() {
        for bad in [
            "",
            "..",
            "...",
            "a..b",
            "../trade/order?order_id=1",
            "AAPL.US/../../v1/x",
            "AAPL.US?x=1",
            "AAPL.US#x",
            "AAPL%2FUS",
            "AAPL US",
        ] {
            assert!(super::path_segment("id", bad).is_err(), "{bad:?}");
        }
    }

    use super::*;

    #[test]
    fn an_empty_path_segment_says_it_is_required() {
        for empty in ["", "  "] {
            let err = path_segment("symbol", empty).expect_err("an empty symbol is refused");
            assert_eq!(
                err.message, "symbol is required but was empty",
                "names the missing argument instead of its allowed characters"
            );
        }
    }

    #[test]
    fn an_extended_trade_session_points_to_all() {
        for session in ["post", "pre", "overnight"] {
            let err = parse_trade_sessions(session).expect_err("only intraday or all");
            assert!(
                err.message.contains("pass 'all'") && err.message.contains("trading_session"),
                "{session}: {}",
                err.message
            );
        }
        assert!(
            matches!(parse_trade_sessions(" ALL "), Ok(TradeSessions::All)),
            "all is still accepted"
        );
    }

    #[test]
    fn markets_and_periods_accept_common_spellings() {
        assert!(
            matches!(parse_market("us"), Ok(Market::US)),
            "market case must not matter"
        );
        assert!(
            parse_market("mars").is_err_and(|e| e.message.contains("US, HK, CN, SG")),
            "an unknown market lists the valid ones"
        );
        assert!(matches!(parse_period("1d"), Ok(Period::Day)), "1d is a day");
        assert!(
            matches!(parse_period("1h"), Ok(Period::SixtyMinute)),
            "1h is 60 minutes"
        );
        assert!(
            matches!(parse_period("1m"), Ok(Period::OneMinute)),
            "1m stays one minute"
        );
        assert!(
            matches!(parse_period("monthly"), Ok(Period::Month)),
            "monthly is a month"
        );
    }

    #[test]
    fn calc_index_names_ignore_case_and_separators() {
        for name in ["PeTtmRatio", "pe_ttm_ratio", "pettmratio", "Pe-Ttm-Ratio"] {
            assert!(
                matches!(parse_calc_index(name), Ok(CalcIndex::PeTtmRatio)),
                "{name} must parse as PeTtmRatio"
            );
        }
        let err = parse_calc_index("Beta").expect_err("Beta is not a calc index");
        assert!(
            err.message.contains("expected one of: LastDone"),
            "the error must list the valid names: {}",
            err.message
        );
    }

    #[test]
    fn range_bounds_accept_a_bare_date() {
        let start = parse_rfc3339("2026-09-01").expect("a date must parse as a start");
        let end = parse_rfc3339_end("2026-09-01").expect("a date must parse as an end");
        assert_eq!(
            start.unix_timestamp(),
            1_788_220_800,
            "start is 00:00:00 UTC"
        );
        assert_eq!(
            end.unix_timestamp() - start.unix_timestamp(),
            86_399,
            "end is the last second of the same day"
        );
        let full =
            parse_rfc3339_end("2026-09-01T08:00:00+08:00").expect("RFC3339 must still parse");
        assert_eq!(
            full.unix_timestamp(),
            start.unix_timestamp(),
            "an explicit offset is honored"
        );
        assert!(
            parse_rfc3339("yesterday").is_err(),
            "free text must still be rejected"
        );
    }

    #[test]
    fn new_york_range_bounds_read_a_bare_date_as_the_new_york_day() {
        use time::macros::datetime;

        assert_eq!(
            parse_rfc3339_new_york("2026-10-23").expect("a date must parse as a start"),
            datetime!(2026-10-23 04:00 UTC),
            "EDT: the New York day starts at 04:00 UTC"
        );
        assert_eq!(
            parse_rfc3339_end_new_york("2026-10-23").expect("a date must parse as an end"),
            datetime!(2026-10-24 03:59:59 UTC),
            "EDT: the New York day ends at 03:59:59 UTC the next day"
        );
        assert_eq!(
            parse_rfc3339_new_york("2026-12-01").expect("a date must parse as a start"),
            datetime!(2026-12-01 05:00 UTC),
            "EST: the New York day starts at 05:00 UTC"
        );
        assert_eq!(
            parse_rfc3339_end_new_york("2026-03-08").expect("a date must parse as an end"),
            datetime!(2026-03-09 03:59:59 UTC),
            "spring-forward day ends in EDT"
        );
        assert_eq!(
            parse_rfc3339_new_york("2026-10-23T00:00:00Z").expect("RFC3339 must still parse"),
            datetime!(2026-10-23 00:00 UTC),
            "an explicit offset is honored, not re-read in New York"
        );
    }

    #[test]
    fn period_is_case_insensitive_and_trims() {
        assert!(matches!(parse_period("Day").unwrap(), Period::Day));
        assert!(matches!(
            parse_period(" 15M ").unwrap(),
            Period::FifteenMinute
        ));
        assert!(matches!(parse_period("5M").unwrap(), Period::FiveMinute));
        assert!(matches!(parse_period("60M").unwrap(), Period::SixtyMinute));
        assert!(matches!(parse_period("YEAR").unwrap(), Period::Year));
    }

    #[test]
    fn period_error_lists_the_accepted_values() {
        let err = parse_period("fortnight").unwrap_err();
        assert!(
            err.message.contains("day") && err.message.contains("week"),
            "error should list accepted periods, got: {}",
            err.message
        );
    }

    #[test]
    fn trade_sessions_is_case_insensitive_and_trims() {
        assert!(matches!(
            parse_trade_sessions("All").unwrap(),
            TradeSessions::All
        ));
        assert!(matches!(
            parse_trade_sessions(" INTRADAY ").unwrap(),
            TradeSessions::Intraday
        ));
    }

    #[test]
    fn every_advertised_period_and_session_parses() {
        for value in PERIOD_VALUES {
            assert!(
                parse_period(value).is_ok(),
                "advertised period {value} must parse"
            );
        }
        for value in MARKET_VALUES {
            assert!(
                parse_market(value).is_ok(),
                "advertised market {value} must parse"
            );
        }
        for value in TRADE_SESSIONS_VALUES {
            assert!(
                parse_trade_sessions(value).is_ok(),
                "advertised trade_sessions {value} must parse"
            );
        }
    }

    #[test]
    fn every_advertised_calc_index_parses() {
        for value in CALC_INDEX_VALUES {
            assert!(
                parse_calc_index(value).is_ok(),
                "advertised calc index {value} must parse"
            );
        }
        assert_eq!(
            CALC_INDEX_VALUES.len(),
            CALC_INDEXES.len(),
            "every calc index must be advertised exactly once"
        );
        for (name, _) in CALC_INDEXES {
            assert!(
                CALC_INDEX_VALUES.contains(name),
                "calc index {name} must be advertised"
            );
        }
    }

    #[test]
    fn every_advertised_warrant_filter_parses() {
        for value in WARRANT_SORT_BY_VALUES {
            assert!(
                parse_warrant_sort_by(value).is_ok(),
                "advertised sort_by {value} must parse"
            );
        }
        for value in SORT_ORDER_VALUES {
            assert!(
                parse_sort_order_type(value).is_ok(),
                "advertised sort_order {value} must parse"
            );
        }
        for value in WARRANT_TYPE_VALUES {
            assert!(
                parse_warrant_type(value).is_ok(),
                "advertised warrant_type {value} must parse"
            );
        }
        for value in WARRANT_EXPIRY_DATE_VALUES {
            assert!(
                parse_warrant_expiry_date(value).is_ok(),
                "advertised expiry_date {value} must parse"
            );
        }
        for value in WARRANT_PRICE_TYPE_VALUES {
            assert!(
                parse_warrant_price_type(value).is_ok(),
                "advertised price_type {value} must parse"
            );
        }
        for value in WARRANT_STATUS_VALUES {
            assert!(
                parse_warrant_status(value).is_ok(),
                "advertised status {value} must parse"
            );
        }
        for value in SECURITY_LIST_CATEGORY_VALUES {
            assert!(
                parse_security_list_category(value).is_ok(),
                "advertised category {value} must parse"
            );
        }
    }

    #[test]
    fn trade_sessions_rejects_anything_else() {
        assert!(parse_trade_sessions("premarket").is_err());
    }

    #[test]
    fn period_accepts_minute_spellings() {
        for (alias, want) in [
            ("min_5", Period::FiveMinute),
            ("Min_5", Period::FiveMinute),
            ("min_1", Period::OneMinute),
            ("MIN_15", Period::FifteenMinute),
            ("min30", Period::ThirtyMinute),
            // The spellings the match arms this function replaced used to
            // accept; they must keep working.
            ("1min", Period::OneMinute),
            ("5min", Period::FiveMinute),
            ("15min", Period::FifteenMinute),
            ("30min", Period::ThirtyMinute),
            ("60min", Period::SixtyMinute),
            ("5mins", Period::FiveMinute),
            ("15_min", Period::FifteenMinute),
            ("1minute", Period::OneMinute),
            ("60minutes", Period::SixtyMinute),
        ] {
            assert_eq!(parse_period(alias).ok(), Some(want), "alias {alias}");
        }
        for ambiguous in ["1M", " 2M ", "3M"] {
            let err = parse_period(ambiguous).expect_err("uppercase M is ambiguous");
            assert!(err.message.contains("ambiguous"), "{}", err.message);
        }
        for bad in ["min_7", "min_", "minute", "5"] {
            assert!(parse_period(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn exchange_local_datetime_accepts_bar_timestamps_and_dates() {
        use time::macros::datetime;
        let cases = [
            (
                "2026-04-24T00:00:00-04:00",
                "AAPL.US",
                datetime!(2026-04-24 00:00:00),
            ),
            (
                "2026-12-17T19:45:00-05:00",
                "NVDA.US",
                datetime!(2026-12-17 19:45:00),
            ),
            (
                "2026-05-21T00:00:00+08:00",
                "700.HK",
                datetime!(2026-05-21 00:00:00),
            ),
            // Daylight saving: the US offset is -04:00 in summer, -05:00 in winter.
            (
                "2026-03-09T09:30:00-04:00",
                "AAPL.US",
                datetime!(2026-03-09 09:30:00),
            ),
            ("2026-12-22T09:30", "700.HK", datetime!(2026-12-22 09:30:00)),
            ("2026-12-22", "700.HK", datetime!(2026-12-22 00:00:00)),
            (
                "2026-12-22T10:15:00",
                "700.HK",
                datetime!(2026-12-22 10:15:00),
            ),
            (
                "2026-12-22 10:15:00",
                "700.HK",
                datetime!(2026-12-22 10:15:00),
            ),
        ];
        for (input, symbol, want) in cases {
            assert_eq!(
                parse_exchange_local_datetime(input, symbol).ok(),
                Some(want),
                "{input} on {symbol}"
            );
        }
        assert!(parse_exchange_local_datetime("yesterday", "700.HK").is_err());
    }

    #[test]
    fn exchange_local_datetime_rejects_a_foreign_offset() {
        for (input, symbol, wall, local, offsets) in [
            (
                "2026-12-18T09:30:00Z",
                "700.HK",
                "2026-12-18T09:30:00",
                "2026-12-18T17:30:00",
                "offset +00:00, but 700.HK trades at UTC offset +08:00",
            ),
            (
                "2026-05-21T00:00:00+08:00",
                "AAPL.US",
                "2026-05-21T00:00:00",
                "2026-05-20T12:00:00",
                "offset +08:00, but AAPL.US trades at UTC offset -04:00",
            ),
            // -05:00 is winter time; 2026-07-01 is in daylight saving (-04:00).
            (
                "2026-07-01T09:30:00-05:00",
                "AAPL.US",
                "2026-07-01T09:30:00",
                "2026-07-01T10:30:00",
                "offset -05:00, but AAPL.US trades at UTC offset -04:00",
            ),
        ] {
            let err = parse_exchange_local_datetime(input, symbol)
                .expect_err("an offset other than the exchange's must be rejected");
            for needle in [wall, local, offsets] {
                assert!(
                    err.message.contains(needle),
                    "{input} on {symbol} should mention {needle}: {}",
                    err.message
                );
            }
            // Every suggestion must parse back.
            for suggestion in [wall, local] {
                assert!(
                    parse_exchange_local_datetime(suggestion, symbol).is_ok(),
                    "suggested {suggestion} must be accepted"
                );
            }
        }
    }

    #[test]
    fn exchange_local_datetime_handles_case_echo_and_dst_overlap() {
        use time::macros::datetime;
        assert_eq!(
            parse_exchange_local_datetime("2026-12-18t09:30:00", "700.HK").ok(),
            Some(datetime!(2026-12-18 09:30:00))
        );
        assert!(parse_exchange_local_datetime("2026-12-18t09:30:00z", "700.HK").is_err());
        let err = parse_exchange_local_datetime("last friday", "700.HK").expect_err("not a time");
        assert!(err.message.contains("'last friday'"), "{}", err.message);
        // 2026-11-01 01:30 happens twice in New York (EDT, then EST).
        for input in ["2026-11-01T01:30:00-04:00", "2026-11-01T01:30:00-05:00"] {
            assert_eq!(
                parse_exchange_local_datetime(input, "AAPL.US").ok(),
                Some(datetime!(2026-11-01 01:30:00)),
                "{input}"
            );
        }
    }

    #[test]
    fn exchange_local_datetime_rejects_offsets_for_an_unknown_clock() {
        for input in ["2026-12-18T09:30:00Z", "2026-12-18T09:30:00+08:00"] {
            let err = parse_exchange_local_datetime(input, "BTCUSD.HAS")
                .expect_err("an offset cannot be checked without the market's clock");
            assert!(err.message.contains("unknown"), "{}", err.message);
        }
        assert!(parse_exchange_local_datetime("2026-12-18T09:30:00", "BTCUSD.HAS").is_ok());
    }

    #[test]
    fn exchange_local_datetime_tolerates_spacing_subseconds_and_compact_offsets() {
        use time::macros::datetime;
        for (input, symbol, want) in [
            (
                "2026-12-18  10:15:00",
                "700.HK",
                datetime!(2026-12-18 10:15:00),
            ),
            (
                "2026-12-18T09:30:00.000",
                "700.HK",
                datetime!(2026-12-18 09:30:00),
            ),
            (
                "2026-12-18T09:30:00+0800",
                "700.HK",
                datetime!(2026-12-18 09:30:00),
            ),
            (
                "2026-12-18T09:30:00-0500",
                "NVDA.US",
                datetime!(2026-12-18 09:30:00),
            ),
        ] {
            assert_eq!(
                parse_exchange_local_datetime(input, symbol)
                    .ok()
                    .map(|dt| dt
                        .replace_nanosecond(0)
                        .expect("zero is a valid nanosecond")),
                Some(want),
                "{input} on {symbol}"
            );
        }
    }

    #[test]
    fn exchange_local_date_takes_the_date_as_written() {
        use time::macros::date;
        for input in [
            "2026-12-18",
            "2026-12-18T00:00:00-05:00",
            "2026-12-18T16:00:00",
            // A client's midnight UTC: the date written, not the HK/NY instant.
            "2026-12-18T00:00:00Z",
            "2026-12-18T00:00:00.000Z",
            "2026-12-18 09:30",
        ] {
            assert_eq!(
                parse_exchange_local_date(input).ok(),
                Some(date!(2026 - 12 - 18)),
                "{input}"
            );
        }
        for bad in [
            "last friday",
            "2026/12/18",
            "2026-12-18X",
            "2026-12-18Tgarbage",
            "2026-12-18T25:00:00",
            "",
        ] {
            let err = parse_exchange_local_date(bad).expect_err("not a date");
            assert!(
                err.message.contains("yyyy-mm-dd") && err.message.contains(&format!("'{bad}'")),
                "the error should echo the input as given: {}",
                err.message
            );
        }
        let err = parse_date("2026/12/18").expect_err("slashes are not a date");
        assert!(err.message.contains("yyyy-mm-dd"), "{}", err.message);
    }
}
