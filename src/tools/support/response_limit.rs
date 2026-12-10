//! Keeps tool results under the size MCP clients accept.
//!
//! Claude clients cap a single tool result (Claude Code: 25k tokens by
//! default) and drop or truncate anything larger on their side, where the
//! server cannot see it: the call looks like a success here and a failure to
//! the user. Some tools return far more with default arguments
//! (`finance_calendar` ~300k chars, `history_candlesticks_by_date` ~170k), so
//! oversized results are trimmed here instead, keeping valid JSON and telling
//! the model what was cut and how to ask for less.

use rmcp::model::{CallToolResult, ContentBlock, MetaObject};
use serde_json::Value;

/// Largest result text, in UTF-8 bytes, returned as-is. Sized for the
/// worst case, not prose: numeric JSON (candlesticks, quotes) tokenizes at
/// only ~2 bytes per token — Claude Code rejected a 63.7K-char candlestick
/// result against its 25K-token limit — so 36K bytes keeps it near 17K
/// tokens. Bytes rather than chars on purpose: CJK text is ~3 bytes per char
/// and also costs more tokens per char, so a byte budget tracks tokens better.
pub const MAX_RESPONSE_BYTES: usize = 36_000;

/// One array that was cut to fit.
struct Cut {
    /// Where the array is in the trimmed response (pointer-like,
    /// `/list/0/infos`), kept current as enclosing arrays are cut.
    pointer: String,
    /// Where the array is in the full response, which a `rest_jq` slice is
    /// applied to. Differs from `pointer` once an enclosing array lost items
    /// from its front.
    original: String,
    kept: usize,
    total: usize,
    kept_latest: bool,
}

impl Cut {
    /// The pointer-like path the note names; the root is spelled out.
    fn display(&self) -> String {
        if self.pointer.is_empty() {
            "(top-level array)".to_string()
        } else {
            self.pointer.clone()
        }
    }

    /// Items dropped from the front of the array (a time series keeps its
    /// latest items), which shifts the index of every kept item.
    fn front_offset(&self) -> usize {
        if self.kept_latest {
            self.total - self.kept
        } else {
            0
        }
    }
}

/// `pointer` (a path in the trimmed response) as a path in the full
/// response: each index into an array that lost items from its front is
/// shifted back by that many.
fn original_pointer(pointer: &str, cuts: &[Cut]) -> String {
    let mut current = String::new();
    let mut original = String::new();
    for segment in pointer.split('/').skip(1) {
        let mapped = match segment.parse::<usize>() {
            Ok(index) => {
                let offset = cuts
                    .iter()
                    .find(|cut| cut.pointer == current)
                    .map_or(0, Cut::front_offset);
                (index + offset).to_string()
            }
            Err(_) => segment.to_string(),
        };
        current.push('/');
        current.push_str(segment);
        original.push('/');
        original.push_str(&mapped);
    }
    original
}

/// After the array at `parent` dropped `removed_front` items from its front
/// and kept `kept`, moves the cuts inside its kept items to their new index,
/// and forgets the cuts inside dropped items: those arrays are no longer in
/// the response, and their items are part of `parent`'s rest.
fn reindex_nested(cuts: &mut Vec<Cut>, parent: &str, removed_front: usize, kept: usize) {
    let prefix = format!("{parent}/");
    cuts.retain_mut(|cut| {
        let Some(rest) = cut.pointer.strip_prefix(&prefix) else {
            return true;
        };
        let (index, tail) = rest
            .split_once('/')
            .map_or((rest, None), |(i, t)| (i, Some(t)));
        let Ok(index) = index.parse::<usize>() else {
            return true;
        };
        if index < removed_front || index - removed_front >= kept {
            return false;
        }
        let mut pointer = format!("{prefix}{}", index - removed_front);
        if let Some(tail) = tail {
            pointer.push('/');
            pointer.push_str(tail);
        }
        cut.pointer = pointer;
        true
    });
}

/// How the truncation note tells the model to get the rest of a cut array.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestHint {
    /// The result is the tool's own response: suggest a `_jq` slice of it.
    Response,
    /// The result is the output of the caller's `_jq` filter: a slice path
    /// is relative to that output, so suggest appending it to the filter.
    /// Used as a standalone `_jq` on the original response, it would select
    /// unrelated data.
    AppendToFilter,
    /// The tool is not read-only and has already run: suggest nothing that
    /// means calling it again.
    None,
}

/// [`limit_with`] for a tool's own response ([`RestHint::Response`]); tests
/// use it, callers pick the hint explicitly.
#[cfg(test)]
pub fn limit(result: CallToolResult) -> (CallToolResult, bool) {
    limit_with(result, RestHint::Response)
}

/// Trim `result` to [`MAX_RESPONSE_BYTES`] when it is a successful JSON result
/// over the limit, pointing at the rest of a cut array as `hint` says.
/// Returns the result and whether it was trimmed.
pub fn limit_with(mut result: CallToolResult, hint: RestHint) -> (CallToolResult, bool) {
    if result.is_error == Some(true) || result.content.len() != 1 {
        return (result, false);
    }
    // Every result passes through here; only copy the text when it is over.
    let over = result.content[0]
        .as_text()
        .is_some_and(|t| t.text.len() > MAX_RESPONSE_BYTES);
    if !over {
        return (result, false);
    }
    let Some(text) = result.content[0].as_text().map(|t| t.text.clone()) else {
        return (result, false);
    };
    let Ok(mut value) = serde_json::from_str::<Value>(&text) else {
        let mut end = MAX_RESPONSE_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let clipped = text[..end].to_string();
        // The note goes first: some clients surface only the first block, and
        // a model must not read a partial result as complete.
        result.content = vec![
            ContentBlock::text(format!(
                "{NOTE_PREFIX} — partial result: the result was {} bytes, over the \
                 {MAX_RESPONSE_BYTES}-byte limit; narrow the request]",
                text.len()
            )),
            ContentBlock::text(clipped),
        ];
        return (result, true);
    };

    let mut cuts: Vec<Cut> = Vec::new();
    let mut size = text.len();
    while size > MAX_RESPONSE_BYTES {
        let Some(path) = largest_array(&value, String::new()) else {
            break;
        };
        let array = pointer_mut(&mut value, &path).and_then(Value::as_array_mut);
        let Some(array) = array else { break };
        let total = array.len();
        // Shrink proportionally to the overshoot, with a margin for the rest of
        // the document; always make progress.
        let ratio = MAX_RESPONSE_BYTES as f64 / size as f64 * 0.9;
        let keep = ((total as f64 * ratio) as usize).clamp(1, total - 1);
        let latest_last = keep_tail_by_time(array);
        let removed_front = if latest_last {
            array.drain(..total - keep);
            total - keep
        } else {
            array.truncate(keep);
            0
        };
        match cuts.iter_mut().find(|c| c.pointer == path) {
            Some(cut) => cut.kept = keep,
            None => {
                let original = original_pointer(&path, &cuts);
                cuts.push(Cut {
                    pointer: path.clone(),
                    original,
                    kept: keep,
                    total,
                    kept_latest: latest_last,
                });
            }
        }
        // Arrays cut earlier inside this one moved or are gone.
        reindex_nested(&mut cuts, &path, removed_front, keep);
        size = value.to_string().len();
    }

    let all: Vec<String> = cuts
        .iter()
        .map(|c| {
            let which = if c.kept_latest { "latest" } else { "first" };
            format!(
                "{} kept the {which} {} of {} items",
                c.display(),
                c.kept,
                c.total
            )
        })
        .collect();
    // Many equal series (one per indicator) would make a long notice; name a
    // few and count the rest.
    const NAMED_CUTS: usize = 3;
    let mut summary: Vec<String> = all.iter().take(NAMED_CUTS).cloned().collect();
    if all.len() > NAMED_CUTS + 2 {
        summary.push(format!(
            "and {} more arrays cut the same way",
            all.len() - NAMED_CUTS
        ));
    } else {
        summary = all;
    }
    // Most tools that overflow take no range or count argument, so name the
    // concrete _jq slice that returns the rest of the first cut array.
    let slice = cuts.first().map(|c| {
        let slice = if c.kept_latest {
            format!("[:{}]", c.total - c.kept)
        } else {
            format!("[{}:]", c.kept)
        };
        (format!("{}{slice}", jq_path(&c.original)), c.display())
    });
    let advice = match (hint, slice) {
        (RestHint::Response, Some((slice, path))) => format!(
            "If the tool takes a date range or count, narrow it; otherwise select fields or a \
             slice with _jq (e.g. _jq `{slice}` returns the rest of {path})"
        ),
        (RestHint::Response, None) => "If the tool takes a date range or count, narrow it; \
             otherwise select fields or a slice with _jq"
            .to_string(),
        (RestHint::AppendToFilter, Some((slice, path))) => format!(
            "This is the output of your _jq filter: narrow the filter, or append a slice to it \
             (e.g. append `| {slice}` to your _jq to get the rest of {path})"
        ),
        (RestHint::AppendToFilter, None) => {
            "This is the output of your _jq filter: narrow the filter".to_string()
        }
        (RestHint::None, _) => "The tool is not read-only and has already run: do not call it \
             again just to get the rest"
            .to_string(),
    };
    let note = format!(
        "{NOTE_PREFIX} — partial result, do not treat it as complete: {}. The full result was {} \
         bytes, over the client's tool-result size limit. {advice}.]",
        summary.join("; "),
        text.len()
    );
    let marker = marker(&cuts, text.len(), hint);
    // Object results also carry the marker inside the JSON, so it survives a
    // client that drops the note block or a model that only reads the data.
    if let Value::Object(map) = &mut value {
        map.insert(TRUNCATED.to_string(), marker.clone());
    }
    // The note goes first: some clients surface only the first block.
    result.content = vec![
        ContentBlock::text(note),
        ContentBlock::text(value.to_string()),
    ];
    result.structured_content = None;
    // An array result has nowhere to carry the marker in its JSON; the result
    // `_meta` carries it for every result, and `structuredContent` copies it.
    result
        .meta
        .get_or_insert_with(MetaObject::default)
        .insert(TRUNCATED.to_string(), marker);
    (result, true)
}

/// Key of the truncation marker: inside a trimmed object result and in the
/// trimmed result's `_meta`.
pub const TRUNCATED: &str = "_truncated";

/// How every truncation note starts.
const NOTE_PREFIX: &str = "[TRUNCATED";

/// Whether `result` was trimmed: a truncation note, then the data. True also
/// for a `_jq` output the worker trimmed before the result got here.
pub fn is_trimmed(result: &CallToolResult) -> bool {
    result.content.len() == 2
        && result.content[0]
            .as_text()
            .is_some_and(|text| text.text.starts_with(NOTE_PREFIX))
}

/// Size in bytes of the response behind `result`: the full size its
/// truncation marker records when it was already trimmed (by the `_jq`
/// worker), otherwise the size of its text.
pub fn full_bytes(result: &CallToolResult) -> usize {
    result
        .meta
        .as_ref()
        .and_then(|meta| meta.get(TRUNCATED))
        .and_then(|marker| marker.get("full_bytes"))
        .and_then(Value::as_u64)
        .and_then(|bytes| usize::try_from(bytes).ok())
        .unwrap_or_else(|| {
            result
                .content
                .iter()
                .filter_map(|content| content.as_text())
                .map(|text| text.text.len())
                .sum()
        })
}

/// The machine-readable account of a trim: per cut array its jq `path`, how
/// many items were `kept` of the `total`, whether the kept items are the
/// `first` or the `latest`, and, for a read-only tool's own response, the
/// `_jq` slice that returns the rest.
fn marker(cuts: &[Cut], full_bytes: usize, hint: RestHint) -> Value {
    let arrays: Vec<Value> = cuts
        .iter()
        .map(|cut| {
            // `path` is where the cut array is in the trimmed response;
            // `rest_jq` reads the full response, where it may sit elsewhere.
            let original = jq_path(&cut.original);
            let rest = if cut.kept_latest {
                format!("{original}[:{}]", cut.total - cut.kept)
            } else {
                format!("{original}[{}:]", cut.kept)
            };
            let mut entry = serde_json::json!({
                "path": jq_path(&cut.pointer),
                "kept": cut.kept,
                "total": cut.total,
                "kept_items": if cut.kept_latest { "latest" } else { "first" },
            });
            if hint == RestHint::Response {
                entry["rest_jq"] = Value::String(rest);
            }
            entry
        })
        .collect();
    serde_json::json!({ "arrays": arrays, "full_bytes": full_bytes })
}

/// The JSON schema of [`marker`], declared in every published output schema.
pub fn marker_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "description": "Present only when the response was trimmed to fit the client's size limit: the listed arrays are partial.",
        "properties": {
            "arrays": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "jq path of the cut array in the returned data; `.` is the data itself." },
                        "kept": { "type": "integer", "description": "Items returned." },
                        "total": { "type": "integer", "description": "Items in the full response." },
                        "kept_items": { "type": "string", "enum": ["first", "latest"], "description": "Whether the returned items are the first ones or the latest (time series)." },
                        "rest_jq": { "type": "string", "description": "A `_jq` slice that returns the items left out, applied to the tool's full response." }
                    },
                    "required": ["path", "kept", "total", "kept_items"]
                }
            },
            "full_bytes": { "type": "integer", "description": "Size of the full response in bytes." }
        },
        "required": ["arrays", "full_bytes"]
    })
}

/// The jq path for a pointer-like path: `/list/0/infos` → `.list[0].infos`,
/// and the empty (root) path → `.`.
fn jq_path(pointer: &str) -> String {
    let mut out = String::new();
    for segment in pointer.split('/').skip(1) {
        if segment.parse::<usize>().is_ok() {
            out.push_str(&format!("[{segment}]"));
        } else if segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !segment.starts_with(|c: char| c.is_ascii_digit())
        {
            out.push('.');
            out.push_str(segment);
        } else {
            out.push_str(&format!(".[{}]", serde_json::Value::from(segment)));
        }
    }
    if out.is_empty() { ".".to_string() } else { out }
}

/// JSON-pointer-like path (`/list/0/infos`) of the array with the largest
/// serialized size and more than one element, or `None`.
fn largest_array(value: &Value, path: String) -> Option<String> {
    // Longest first (element count), then largest: cutting the longest arrays
    // shortens series (history, events) and keeps the breadth of the record.
    // Cutting the largest outer array instead dropped whole sections, e.g.
    // financial_report kept 2 of 8 balance-sheet indicators with 42 quarters
    // each, rather than every indicator's recent quarters.
    let mut best: Option<((usize, usize), String)> = None;
    let mut consider = |candidate: Option<String>, value: &Value| {
        if let Some(candidate) = candidate {
            let node = pointer(value, &candidate);
            let rank = (
                node.and_then(Value::as_array).map_or(0, Vec::len),
                node.map_or(0, |v| v.to_string().len()),
            );
            if best.as_ref().is_none_or(|(best_rank, _)| rank > *best_rank) {
                best = Some((rank, candidate));
            }
        }
    };
    let root = value;
    let mut stack = vec![(path, value)];
    while let Some((path, node)) = stack.pop() {
        match node {
            Value::Array(items) => {
                if items.len() > 1 {
                    consider(Some(path.clone()), root);
                }
                for (i, item) in items.iter().enumerate() {
                    stack.push((format!("{path}/{i}"), item));
                }
            }
            Value::Object(map) => {
                for (key, child) in map {
                    stack.push((format!("{path}/{}", escape(key)), child));
                }
            }
            _ => {}
        }
    }
    best.map(|(_, path)| path)
}

fn escape(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

fn pointer<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    if path.is_empty() {
        Some(value)
    } else {
        value.pointer(path)
    }
}

fn pointer_mut<'a>(value: &'a mut Value, path: &str) -> Option<&'a mut Value> {
    if path.is_empty() {
        Some(value)
    } else {
        value.pointer_mut(path)
    }
}

/// True when the array is a past time series in ascending order (oldest
/// first, newest last), so the newest entries are the ones to keep. A series
/// that runs into the future — a calendar of upcoming events — keeps its head
/// instead: the nearest dates matter most there.
fn keep_tail_by_time(items: &[Value]) -> bool {
    let key_of = |item: &Value| -> Option<String> {
        let map = item.as_object()?;
        ["timestamp", "date", "time", "datetime", "trade_date"]
            .iter()
            .find_map(|k| map.get(*k))
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
    };
    let (Some(first), Some(last)) = (
        items.first().and_then(key_of),
        items.last().and_then(key_of),
    ) else {
        return false;
    };
    let (Some(first), Some(last)) = (to_unix(&first), to_unix(&last)) else {
        return false;
    };
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    first < last && last <= now
}

/// Seconds since the epoch for the time formats tool results use: unix
/// seconds (number or numeric string), `YYYY-MM-DD…` (RFC 3339 or date) and
/// `YYYYMMDD`. Dates count as their UTC midnight.
fn to_unix(text: &str) -> Option<i64> {
    let text = text.trim();
    if let Ok(secs) = text.parse::<f64>() {
        // `YYYYMMDD` also parses as a number; it is far below plausible
        // timestamps (1e9+) only when it is not one.
        if text.len() == 8 && !text.contains('.') {
            return ymd(&text[..4], &text[4..6], &text[6..8]);
        }
        return Some(secs as i64);
    }
    let date = text.get(..10)?;
    let mut parts = date.split(['-', '/', '.']);
    let midnight = ymd(parts.next()?, parts.next()?, parts.next()?)?;
    // Keep the time of day (`…THH:MM:SS`, assumed UTC as tool results emit
    // `Z`): intraday bars of one day would otherwise all compare equal.
    let time_of_day = text
        .get(10..19)
        .filter(|t| t.starts_with(['T', ' ']))
        .and_then(|t| {
            let h: i64 = t.get(1..3)?.parse().ok()?;
            let m: i64 = t.get(4..6)?.parse().ok()?;
            let s: i64 = t.get(7..9)?.parse().ok()?;
            Some(h * 3600 + m * 60 + s)
        })
        .unwrap_or(0);
    Some(midnight + time_of_day)
}

fn ymd(year: &str, month: &str, day: &str) -> Option<i64> {
    let month = time::Month::try_from(month.parse::<u8>().ok()?).ok()?;
    let date = time::Date::from_calendar_date(year.parse().ok()?, month, day.parse().ok()?).ok()?;
    Some(date.midnight().assume_utc().unix_timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn jq_path_turns_pointers_into_jq_paths() {
        assert_eq!(jq_path(""), ".", "the root is `.`");
        assert_eq!(jq_path("/items"), ".items", "a key is a field access");
        assert_eq!(
            jq_path("/list/b_s/indicators/4/values"),
            ".list.b_s.indicators[4].values",
            "an index is a bracket access"
        );
        assert_eq!(jq_path("/a-b"), r#".["a-b"]"#, "an odd key is quoted");
    }

    #[test]
    fn notice_names_the_jq_slice_for_the_rest() {
        let rows: Vec<_> = (0..2000)
            .map(|i| json!({ "id": i, "name": "x".repeat(20) }))
            .collect();
        let (result, trimmed) = limit(CallToolResult::success(vec![ContentBlock::text(
            json!({ "items": rows }).to_string(),
        )]));
        assert!(trimmed, "an oversized result must be trimmed");
        let note = &result.content[0].as_text().expect("the note is text").text;
        let kept = serde_json::from_str::<Value>(&result.content[1].as_text().expect("data").text)
            .expect("the data must stay valid JSON")["items"]
            .as_array()
            .map(Vec::len)
            .expect("items must stay an array");
        assert!(
            note.contains(&format!("_jq `.items[{kept}:]`")),
            "the note must name the slice after the kept rows: {note}"
        );
    }

    fn text_of(result: &CallToolResult, i: usize) -> String {
        result.content[i].as_text().unwrap().text.clone()
    }

    #[test]
    fn small_results_pass_through() {
        let result = CallToolResult::success(vec![ContentBlock::text(r#"{"a":1}"#)]);
        let (out, trimmed) = limit(result.clone());
        assert!(!trimmed, "a small result must not be trimmed");
        assert_eq!(out, result);
    }

    #[test]
    fn ascending_time_series_keep_the_newest_entries() {
        // A past series: 2000 daily bars ending today.
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let first = now - 1999 * 86_400;
        let candles: Vec<Value> = (0..2000)
            .map(|i| json!({"timestamp": format!("{}", first + i * 86_400), "close": "123.456789", "volume": "123456789"}))
            .collect();
        let result = CallToolResult::success(vec![ContentBlock::text(json!(candles).to_string())]);
        let (out, trimmed) = limit(result);
        assert!(trimmed, "an oversized result must be trimmed");
        let body = text_of(&out, 1);
        assert!(body.len() <= MAX_RESPONSE_BYTES, "{}", body.len());
        let kept: Vec<Value> = serde_json::from_str(&body).expect("still valid JSON");
        assert_eq!(
            kept.last().unwrap()["timestamp"],
            (first + 1999 * 86_400).to_string()
        );
        let note = text_of(&out, 0);
        assert!(
            note.contains("kept the latest") && note.contains("of 2000"),
            "{note}"
        );
    }

    #[test]
    fn intraday_series_of_one_day_keep_the_latest_bars() {
        // Minute bars, all on one (past) day: dates alone would compare equal.
        let start = time::OffsetDateTime::now_utc()
            .date()
            .saturating_sub(time::Duration::days(1));
        let bars: Vec<Value> = (0..960)
            .map(|i| {
                let t = start.midnight().assume_utc() + time::Duration::minutes(i);
                let ts = t
                    .format(&time::format_description::well_known::Rfc3339)
                    .expect("RFC 3339 formats");
                json!({"timestamp": ts, "close": "123.456789", "volume": "123456789", "turnover": "98765432.1"})
            })
            .collect();
        let result = CallToolResult::success(vec![ContentBlock::text(json!(bars).to_string())]);
        let (out, trimmed) = limit(result);
        assert!(trimmed, "960 minute bars exceed the limit");
        let kept: Vec<Value> = serde_json::from_str(&text_of(&out, 1)).expect("still valid JSON");
        let last = start.midnight().assume_utc() + time::Duration::minutes(959);
        let last = last
            .format(&time::format_description::well_known::Rfc3339)
            .expect("RFC 3339 formats");
        assert_eq!(
            kept.last().unwrap()["timestamp"],
            last,
            "the newest bar must be kept"
        );
    }

    #[test]
    fn long_series_are_shortened_before_whole_sections_are_dropped() {
        // financial_report-like: 20 indicators, each with 42 newest-first periods.
        let indicators: Vec<Value> = (0..20)
            .map(|i| {
                let values: Vec<Value> = (0..42)
                    .map(|q| json!({"period": format!("Q{} {}", q % 4 + 1, 2026 - q / 4), "value": "2494184186539.2273", "yoy": "12.345678"}))
                    .collect();
                json!({"title": format!("indicator {i}"), "accounts": [{"name": "x", "values": values}]})
            })
            .collect();
        let doc = json!({"list": {"b_s": {"indicators": indicators}}});
        let result = CallToolResult::success(vec![ContentBlock::text(doc.to_string())]);
        let (out, trimmed) = limit(result);
        assert!(trimmed, "the report exceeds the limit");
        let body: Value = serde_json::from_str(&text_of(&out, 1)).expect("still valid JSON");
        let kept = body["list"]["b_s"]["indicators"]
            .as_array()
            .expect("indicators");
        assert_eq!(kept.len(), 20, "every indicator must survive");
        let values = kept[0]["accounts"][0]["values"].as_array().expect("values");
        assert!(values.len() < 42, "the history is what gets shortened");
        assert_eq!(values[0]["period"], "Q1 2026", "the newest period is kept");
        let note = text_of(&out, 0);
        assert!(note.contains("more arrays cut the same way"), "{note}");
    }

    #[test]
    fn upcoming_calendars_keep_the_nearest_dates() {
        let today = time::OffsetDateTime::now_utc().date();
        let days: Vec<Value> = (0..60)
            .map(|i| {
                let date = today.saturating_add(time::Duration::days(i));
                json!({"date": date.to_string(), "infos": ["event ".repeat(400)]})
            })
            .collect();
        let result =
            CallToolResult::success(vec![ContentBlock::text(json!({"list": days}).to_string())]);
        let (out, trimmed) = limit(result);
        assert!(trimmed, "an oversized result must be trimmed");
        let body: Value = serde_json::from_str(&text_of(&out, 1)).unwrap();
        assert_eq!(
            body["list"][0]["date"],
            today.to_string(),
            "nearest day must be kept"
        );
        assert!(
            text_of(&out, 0).contains("kept the first"),
            "the notice must say the head was kept"
        );
    }

    #[test]
    fn nested_lists_are_cut_and_named() {
        let infos: Vec<Value> = (0..3000)
            .map(
                |i| json!({"symbol": format!("S{i}.US"), "content": "earnings release ".repeat(4)}),
            )
            .collect();
        let doc = json!({"list": [{"date": "2026-10-16", "infos": infos}], "partial": false});
        let result = CallToolResult::success(vec![ContentBlock::text(doc.to_string())]);
        let (out, trimmed) = limit(result);
        assert!(trimmed, "an oversized result must be trimmed");
        let body: Value = serde_json::from_str(&text_of(&out, 1)).unwrap();
        assert_eq!(body["partial"], false);
        assert!(
            body["list"][0]["infos"].as_array().unwrap().len() < 3000,
            "the nested infos array must be cut"
        );
        assert!(
            text_of(&out, 0).contains("/list/0/infos kept the first"),
            "the notice must name the cut path"
        );
        let marker = &body["_truncated"]["arrays"][0];
        assert_eq!(
            marker["path"], ".list[0].infos",
            "the marker names the jq path"
        );
        assert_eq!(marker["total"], 3000, "the marker carries the real total");
        assert_eq!(marker["kept_items"], "first", "a calendar keeps its head");
        assert_eq!(
            marker["rest_jq"],
            format!(".list[0].infos[{}:]", marker["kept"]),
            "the marker names the slice of the rest"
        );
        assert_eq!(
            out.meta.as_ref().and_then(|meta| meta.get("_truncated")),
            Some(&body["_truncated"]),
            "the result _meta carries the same marker"
        );
    }

    /// 30 past days, oldest first, each with a large payload, and day
    /// `with_infos` also carrying a long list: the list is cut first, then
    /// the days (keeping the latest, so the front is dropped).
    fn days_with_a_long_list(with_infos: usize) -> Value {
        let days: Vec<Value> = (0..30)
            .map(|i| {
                let mut day =
                    json!({"date": format!("2020-01-{:02}", i + 1), "payload": "p".repeat(3_000)});
                if i == with_infos {
                    day["infos"] = (0..2_000).map(|n| json!({ "n": n })).collect();
                }
                day
            })
            .collect();
        json!({ "list": days })
    }

    fn marker_of(out: &CallToolResult) -> Value {
        out.meta
            .as_ref()
            .and_then(|meta| meta.get(TRUNCATED))
            .cloned()
            .expect("a trimmed result carries a marker")
    }

    #[test]
    fn a_list_inside_a_cut_list_is_named_where_it_now_is() {
        let full = days_with_a_long_list(25);
        let (out, trimmed) = limit(CallToolResult::success(vec![ContentBlock::text(
            full.to_string(),
        )]));
        assert!(trimmed, "the document is over the limit");
        let body: Value = serde_json::from_str(&text_of(&out, 1)).expect("valid JSON");
        let days = body["list"].as_array().expect("days");
        let dropped = 30 - days.len();
        assert!(
            dropped > 0 && dropped <= 25,
            "the days are cut from the front and day 25 survives: {dropped}"
        );
        let marker = marker_of(&out);
        let infos = marker["arrays"]
            .as_array()
            .expect("arrays")
            .iter()
            .find(|cut| cut["path"].as_str().is_some_and(|p| p.ends_with(".infos")))
            .expect("the inner list is still listed");
        let index = 25 - dropped;
        assert_eq!(
            infos["path"],
            format!(".list[{index}].infos"),
            "the path follows the day to its index in the returned data"
        );
        let kept = infos["kept"].as_u64().expect("kept") as usize;
        assert_eq!(
            days[index]["infos"].as_array().map(Vec::len),
            Some(kept),
            "the path points at the cut list"
        );
        assert_eq!(
            infos["rest_jq"],
            format!(".list[25].infos[{kept}:]"),
            "the rest is read from the full response, where the day is still 25th"
        );
        let outer = marker["arrays"]
            .as_array()
            .expect("arrays")
            .iter()
            .find(|cut| cut["path"] == ".list")
            .expect("the days are listed");
        assert_eq!(
            outer["kept_items"], "latest",
            "a past series keeps its tail"
        );
        assert!(
            text_of(&out, 0).contains(&format!("/list/{index}/infos kept the first")),
            "the note names the list where it now is: {}",
            text_of(&out, 0)
        );
    }

    #[test]
    fn a_list_dropped_with_its_parent_item_is_not_listed() {
        let (out, trimmed) = limit(CallToolResult::success(vec![ContentBlock::text(
            days_with_a_long_list(2).to_string(),
        )]));
        assert!(trimmed, "the document is over the limit");
        let body: Value = serde_json::from_str(&text_of(&out, 1)).expect("valid JSON");
        assert!(
            body["list"]
                .as_array()
                .expect("days")
                .iter()
                .all(|day| day.get("infos").is_none()),
            "day 2 is among the dropped days"
        );
        let marker = marker_of(&out);
        let paths: Vec<&str> = marker["arrays"]
            .as_array()
            .expect("arrays")
            .iter()
            .filter_map(|cut| cut["path"].as_str())
            .collect();
        assert_eq!(
            paths,
            vec![".list"],
            "a list no longer in the data must not be named"
        );
    }

    #[test]
    fn trimmed_results_are_recognised_and_keep_their_full_size() {
        let rows: Vec<Value> = (0..3_000)
            .map(|i| json!({ "id": i, "name": "x".repeat(20) }))
            .collect();
        let text = json!(rows).to_string();
        let original = CallToolResult::success(vec![ContentBlock::text(text.clone())]);
        assert!(!is_trimmed(&original), "a single block is not trimmed");
        assert_eq!(
            full_bytes(&original),
            text.len(),
            "the text is the full size"
        );
        let (out, trimmed) = limit(original);
        assert!(
            trimmed && is_trimmed(&out),
            "the trimmed result is recognised"
        );
        assert_eq!(
            full_bytes(&out),
            text.len(),
            "the marker keeps the size of the full response"
        );
    }

    #[test]
    fn errors_are_never_trimmed() {
        let big = "x".repeat(MAX_RESPONSE_BYTES * 2);
        let result = CallToolResult::error(vec![ContentBlock::text(big)]);
        let (_, trimmed) = limit(result);
        assert!(!trimmed, "an error result must never be trimmed");
    }
}
