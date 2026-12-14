//! Spaces one member's requests to an upstream endpoint so they stay within
//! the gateway's per-member rate limit.
//!
//! The gateway allows each member a few calls per second per endpoint and
//! answers the rest with 429002 / 429003. MCP clients call tools in parallel
//! (ChatGPT pages a screener ten pages at a time; `finance_calendar` fetches
//! its days side by side), so a burst of calls from one member failed even
//! though each call alone was fine: in the week to 2026-12-14 about 95% of
//! `screener_search` and `filings` failures were these 429s. Requests now
//! queue here, evenly spaced, and only a wait longer than [`MAX_WAIT`] gives
//! up and lets the request through to meet the 429 handling as before.
//!
//! The limits are read off production (the most calls per second a throttled
//! member had answered), not documented: screener search and filings 2, the
//! finance calendar 10. Each is spaced a little wider than the limit.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use tokio::time::Instant;

/// An upstream endpoint and how many calls per second one member may make.
#[derive(Debug, Clone, Copy)]
pub struct Limit {
    /// Names the endpoint in the pacing table.
    pub key: &'static str,
    /// The time between two calls from one member.
    pub spacing: Duration,
}

/// `POST /v1/quote/ai/screener/search`: about 2 calls per second.
pub const SCREENER_SEARCH: Limit = Limit {
    key: "screener_search",
    spacing: Duration::from_millis(520),
};

/// `GET /v1/quote/filings`: about 2 calls per second.
pub const FILINGS: Limit = Limit {
    key: "filings",
    spacing: Duration::from_millis(520),
};

/// `GET /v1/quote/finance_calendar`: about 10 calls per second.
pub const FINANCE_CALENDAR: Limit = Limit {
    key: "finance_calendar",
    spacing: Duration::from_millis(110),
};

/// The longest a call waits for its turn. Past it the call goes out at once:
/// a client that floods one endpoint should meet the 429s, not hold calls
/// open until the client times out.
pub const MAX_WAIT: Duration = Duration::from_secs(10);

/// Entries kept before stale ones are dropped, so the table stays bounded.
const PRUNE_AT: usize = 4096;

/// When each (member, endpoint) may next send a call.
static NEXT_SLOT: LazyLock<Mutex<HashMap<(u64, &'static str), Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Waits until `member` may call the endpoint of `limit`, at most [`MAX_WAIT`].
pub async fn wait_turn(member: &str, limit: Limit) {
    if let Some(at) = reserve(member_key(member), limit, Instant::now()) {
        tokio::time::sleep_until(at).await;
    }
}

/// The member a token belongs to, as a pacing key: its `member_id` claim, or
/// the token itself for a token without one. Either way only a hash is kept.
pub fn member_of(token: &str) -> String {
    crate::auth::jwt::subject(token)
        .and_then(|sub| match &sub["member_id"] {
            serde_json::Value::String(id) => Some(id.clone()),
            serde_json::Value::Number(id) => Some(id.to_string()),
            _ => None,
        })
        .unwrap_or_else(|| token.to_string())
}

fn member_key(member: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    member.hash(&mut hasher);
    hasher.finish()
}

/// Books the next slot for `member` at `limit` and returns when it starts,
/// or `None` to go at once: the slot is now, or further off than
/// [`MAX_WAIT`] (then nothing is booked, so a flood does not push every later
/// call further out).
fn reserve(member: u64, limit: Limit, now: Instant) -> Option<Instant> {
    let mut slots = NEXT_SLOT.lock().unwrap_or_else(|e| e.into_inner());
    if slots.len() >= PRUNE_AT {
        slots.retain(|_, next| *next > now);
    }
    let next = slots.entry((member, limit.key)).or_insert(now);
    let at = (*next).max(now);
    if at.duration_since(now) > MAX_WAIT {
        return None;
    }
    *next = at + limit.spacing;
    (at > now).then_some(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST: Limit = Limit {
        key: "test",
        spacing: Duration::from_millis(500),
    };

    #[test]
    fn one_members_calls_are_spaced_and_other_members_are_not_held_up() {
        let now = Instant::now();
        let a = member_key("a-calls-spaced");
        assert_eq!(reserve(a, TEST, now), None, "the first call goes at once");
        assert_eq!(
            reserve(a, TEST, now),
            Some(now + Duration::from_millis(500)),
            "the second waits one spacing"
        );
        assert_eq!(
            reserve(a, TEST, now),
            Some(now + Duration::from_millis(1000)),
            "the third waits two"
        );
        let b = member_key("b-calls-spaced");
        assert_eq!(reserve(b, TEST, now), None, "another member is not held up");
        let later = now + Duration::from_secs(5);
        assert_eq!(
            reserve(a, TEST, later),
            None,
            "a member that paused goes at once"
        );
    }

    #[test]
    fn a_flood_past_the_longest_wait_goes_out_instead_of_queueing() {
        let now = Instant::now();
        let a = member_key("a-flood");
        let booked = (0..100).filter(|_| reserve(a, TEST, now).is_some()).count();
        assert_eq!(
            booked,
            (MAX_WAIT.as_millis() / TEST.spacing.as_millis()) as usize,
            "calls are booked up to MAX_WAIT ahead, the rest go at once"
        );
    }

    #[test]
    fn the_member_is_the_token_member_id() {
        use base64::Engine;
        let b64 = |s: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s);
        let claims = serde_json::json!({ "sub": r#"{"member_id":3162}"# }).to_string();
        let token = format!("{}.{}.sig", b64(r#"{"alg":"none"}"#), b64(&claims));
        assert_eq!(member_of(&token), "3162");
        assert_eq!(
            member_of("not-a-jwt"),
            "not-a-jwt",
            "falls back to the token"
        );
    }
}
