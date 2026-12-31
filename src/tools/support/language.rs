//! Which language upstream answers in, from a client's `accept-language`.
//!
//! Upstream offers English, Simplified and Traditional Chinese and defaults
//! to Simplified Chinese when asked for nothing, which a model answering in
//! English then has to translate. Every request therefore asks upstream for
//! exactly one of `en`, `zh-CN` or `zh-HK`, picked from the client's
//! preferred tag (English when it names none, `*`, or another language), and
//! the SDK quote/trade contexts use the same. The same language decides how
//! a year-last date in the response is read (see `iso_date::YearLast`).

use axum::http::HeaderMap;
use longbridge::Language;

use crate::tools::support::iso_date::YearLast;

/// The language upstream answers in when the client sends no
/// `accept-language` (see `McpContext::accept_language`).
pub const DEFAULT_ACCEPT_LANGUAGE: &str = "en";

/// The client's own `accept-language`, the one source of the request's
/// language for both the context (`McpContext::upstream_language`) and the
/// date order `call_tool` reads results in ([`year_last_for`]).
pub(crate) fn client_accept_language(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("accept-language")
        .and_then(|value| value.to_str().ok())
}

/// How upstream writes a year-last date for this request: in the language
/// it answers in, derived as for the context.
pub(crate) fn year_last_for(headers: Option<&HeaderMap>) -> YearLast {
    YearLast::for_language(upstream_language_for(
        headers.and_then(client_accept_language),
    ))
}

/// The language upstream answers in for a client's `accept-language` (see
/// `McpContext::upstream_language`); also read in `call_tool`, before any
/// context exists, to know how upstream writes dates.
pub(crate) fn upstream_language_for(header: Option<&str>) -> Language {
    sdk_language(
        header
            .filter(|lang| names_a_language(lang))
            .unwrap_or(DEFAULT_ACCEPT_LANGUAGE),
    )
}

/// Whether an `accept-language` value names a language rather than "any":
/// its preferred tag is neither empty nor `*`.
pub(crate) fn names_a_language(value: &str) -> bool {
    let tag = preferred_language_tag(value);
    !tag.is_empty() && tag != "*"
}

/// The preferred tag of an `accept-language` value: the highest `q`, the
/// first of equals (`en-US,en;q=0.9,zh-CN;q=0.8` → `en-US`,
/// `zh-CN;q=0.5,en;q=0.9` → `en`). A tag with `q=0` is refused, not
/// preferred, and `*` ("any") yields to a named language
/// (`*, zh-CN;q=0.9` → `zh-CN`); it is the answer only when nothing is named.
pub(crate) fn preferred_language_tag(value: &str) -> &str {
    let mut best = ("", 0.0_f32);
    let mut any = "";
    for entry in value.split(',') {
        let mut parts = entry.split(';');
        let tag = parts.next().unwrap_or_default().trim();
        let weight = parts
            .find_map(|param| {
                let (name, q) = param.split_once('=')?;
                name.trim().eq_ignore_ascii_case("q").then(|| q.trim())
            })
            .map_or(1.0, |q| q.parse::<f32>().unwrap_or(0.0));
        if tag == "*" {
            if weight > 0.0 {
                any = tag;
            }
        } else if !tag.is_empty() && weight > best.1 {
            best = (tag, weight);
        }
    }
    if best.0.is_empty() { any } else { best.0 }
}

/// The one tag sent upstream for an SDK language.
pub(crate) fn language_tag(language: Language) -> &'static str {
    match language {
        Language::ZH_CN => "zh-CN",
        Language::ZH_HK => "zh-HK",
        Language::EN => "en",
    }
}

/// The language for an `accept-language` value, by its preferred tag; it sets
/// the SDK contexts and, as [`language_tag`], the header every upstream call
/// carries. A value listing Chinese only as a fallback
/// (`en-US,en;q=0.9,zh-CN;q=0.8`) is English.
pub(crate) fn sdk_language(value: &str) -> Language {
    let tag = preferred_language_tag(value).to_ascii_lowercase();
    let mut subtags = tag.split(['-', '_']);
    match subtags.next() {
        Some("zh") => {}
        // Cantonese is written in Traditional characters.
        Some("yue") => return Language::ZH_HK,
        _ => return Language::EN,
    }
    // The script decides when given (`zh-Hans-HK` is Simplified); otherwise
    // the regions that write Traditional. Any other Chinese, a bare `zh`
    // included, is Simplified, upstream's own default.
    let subtags: Vec<&str> = subtags.collect();
    // `chs` / `cht` are the legacy Windows tags for the two scripts.
    let traditional = if subtags
        .iter()
        .any(|subtag| matches!(*subtag, "hans" | "chs"))
    {
        false
    } else {
        subtags
            .iter()
            .any(|subtag| matches!(*subtag, "hant" | "cht" | "hk" | "tw" | "mo"))
    };
    if traditional {
        Language::ZH_HK
    } else {
        Language::ZH_CN
    }
}

#[cfg(test)]
mod tests {
    /// The SDK contexts follow the preferred tag, as upstream does for the
    /// forwarded header: Chinese listed only as a fallback is not Chinese.
    #[test]
    fn sdk_language_follows_the_preferred_tag() {
        use longbridge::Language;
        for (header, expected) in [
            ("en-US,en;q=0.9,zh-CN;q=0.8", Language::EN),
            ("zh-CN,zh;q=0.9,en;q=0.8", Language::ZH_CN),
            ("zh-Hans", Language::ZH_CN),
            ("zh-HK", Language::ZH_HK),
            ("zh-TW,zh;q=0.9", Language::ZH_HK),
            ("ja-JP", Language::EN),
            ("en", Language::EN),
            ("zh", Language::ZH_CN),
            ("zh,en;q=0.9", Language::ZH_CN),
            ("zh-SG", Language::ZH_CN),
            ("zh-MY", Language::ZH_CN),
            ("zh-Hans-HK", Language::ZH_CN),
            ("zh-MO", Language::ZH_HK),
            ("zh-Hant", Language::ZH_HK),
            ("zh-Hant-TW", Language::ZH_HK),
            ("zh_TW", Language::ZH_HK),
            ("zhx", Language::EN),
            ("zh-CHT", Language::ZH_HK),
            ("zh-CHS", Language::ZH_CN),
            ("yue-HK", Language::ZH_HK),
            ("yue", Language::ZH_HK),
        ] {
            assert_eq!(super::sdk_language(header), expected, "{header}");
        }
        assert!(!super::names_a_language("*;q=0.5"), "only * is any");
        assert!(
            super::names_a_language("en-US,*;q=0.1"),
            "en-US is preferred"
        );
        for (header, tag) in [
            ("zh-CN;q=0.5, en;q=0.9", "en"),
            ("en;q=0.8, zh-HK", "zh-HK"),
            ("zh-CN, en", "zh-CN"),
            ("zh-CN;q=0, en;q=0.1", "en"),
            ("de;q=abc, en;q=0.5", "en"),
            ("zh-CN;Q=0.1, en", "en"),
            ("zh-CN;q = 0.1, en", "en"),
            ("*, zh-CN;q=0.9", "zh-CN"),
            ("*", "*"),
            ("*;q=0, en;q=0", ""),
        ] {
            assert_eq!(super::preferred_language_tag(header), tag, "{header}");
        }
    }
}
