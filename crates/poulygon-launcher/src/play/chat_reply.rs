//! Owner-gated live chat replies from the brain.
//!
//! Only a `chat_reply` link frame can queue a public chat message here. The
//! brain owns the switch and its rate limits; this module adds the client-side
//! validation, deduplication and 30-second gate required by CHAT-INTENT.md.
use serde_json::Value;
use std::{
    collections::HashSet,
    sync::{Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Earliest spacing between two accepted replies.
const REPLY_SPACING: Duration = Duration::from_secs(30);
/// Maximum reply length in characters.
const MAX_TEXT_CHARS: usize = 100;

static SEEN_REPLY_IDS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
static PENDING_REPLIES: OnceLock<Mutex<Vec<(String, String)>>> = OnceLock::new();
static LAST_ACCEPTED: OnceLock<Mutex<Option<Duration>>> = OnceLock::new();

fn utc_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.)
}

fn valid_text(text: &str) -> bool {
    !text.is_empty()
        && text.chars().count() <= MAX_TEXT_CHARS
        && !text.starts_with('/')
        && !text.chars().any(|c| c == '\n' || c == '\r')
}

/// Accepts one brain `chat_reply` frame. Returns false when the frame is
/// malformed, a repeated reply_id, or inside the 30-second client gate.
pub fn push_link_reply(value: &Value) -> bool {
    if value.get("kind").and_then(|v| v.as_str()) != Some("chat_reply")
        || value.get("v").and_then(|v| v.as_u64()) != Some(1)
    {
        return false;
    }
    let Some(reply_id) = value.get("reply_id").and_then(|v| v.as_str()) else {
        return false;
    };
    if reply_id.is_empty() {
        return false;
    }
    let Some(text) = value.get("text").and_then(|v| v.as_str()) else {
        return false;
    };
    if !valid_text(text) {
        return false;
    }
    let seen = SEEN_REPLY_IDS.get_or_init(Default::default);
    let Ok(mut ids) = seen.lock() else {
        return false;
    };
    if !ids.insert(reply_id.to_owned()) {
        return false;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let last = LAST_ACCEPTED.get_or_init(Default::default);
    let Ok(mut last) = last.lock() else {
        return false;
    };
    if last.is_some_and(|at| now.saturating_sub(at) < REPLY_SPACING) {
        return false;
    }
    *last = Some(now);
    PENDING_REPLIES
        .get_or_init(Default::default)
        .lock()
        .map(|mut q| q.push((reply_id.to_owned(), text.to_owned())))
        .is_ok()
}

/// Takes accepted replies for the game loop to send. Each entry carries its
/// reply_id so the send can be logged with the exact frame identity.
pub fn drain_link_replies() -> Vec<(String, String)> {
    PENDING_REPLIES
        .get_or_init(Default::default)
        .lock()
        .map(|mut q| std::mem::take(&mut *q))
        .unwrap_or_default()
}

/// UTC epoch seconds for the chat_sent event.
pub fn utc_seconds() -> f64 {
    utc_now()
}
