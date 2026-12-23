//! Capture received chat as structured events and queue ownership claims.
//!
//! No outbound chat is ever built or sent here.

use serde_json::{Value, json};
use std::time::Duration;

const NEAR_SPEAKER_DISTANCE: f32 = 24.;
const NEAR_HOME_DISTANCE: f32 = 20.;
const MAX_TEXT_CHARS: usize = 512;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HomeClaimSource {
    Chat,
    Attack,
}

#[derive(Clone, Debug)]
pub struct HomeClaim {
    pub sender: String,
    pub at: f64,
    pub source: HomeClaimSource,
    pub text: String,
    /// Brain link frame id, empty for local chat or attack claims.
    pub claim_id: String,
}

/// Claim ids already handled, so a repeated link frame is a no-op.
static SEEN_CLAIM_IDS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::OnceLock::new();
/// Claims received from brain link frames, drained by the game loop.
static LINK_CLAIMS: std::sync::OnceLock<std::sync::Mutex<Vec<HomeClaim>>> =
    std::sync::OnceLock::new();

/// Accepts one brain `home_claim` link frame. Returns false for a repeated
/// claim_id or a frame without the expected fields; never sends anything.
pub fn push_link_claim(value: &Value) -> bool {
    let Some(claim_id) = value.get("claim_id").and_then(|v| v.as_str()) else {
        return false;
    };
    if claim_id.is_empty() {
        return false;
    }
    let seen = SEEN_CLAIM_IDS.get_or_init(Default::default);
    let Ok(mut set) = seen.lock() else {
        return false;
    };
    if set.contains(claim_id) {
        return false;
    }
    let Some(sender) = value.get("sender").and_then(|v| v.as_str()) else {
        return false;
    };
    if value.get("intent").and_then(|v| v.as_str()) != Some("home_claim")
        || value.get("kind").and_then(|v| v.as_str()) != Some("home_claim")
    {
        return false;
    }
    let claim = HomeClaim {
        sender: sanitize(sender),
        at: value.get("at").and_then(|v| v.as_f64()).unwrap_or(0.),
        source: HomeClaimSource::Chat,
        text: value
            .get("text")
            .and_then(|v| v.as_str())
            .map(sanitize)
            .unwrap_or_default(),
        claim_id: claim_id.to_owned(),
    };
    set.insert(claim_id.to_owned());
    LINK_CLAIMS
        .get_or_init(Default::default)
        .lock()
        .map(|mut q| q.push(claim))
        .is_ok()
}

/// Takes link-frame claims for the single home_revoked path.
pub fn drain_link_claims() -> Vec<HomeClaim> {
    LINK_CLAIMS
        .get_or_init(Default::default)
        .lock()
        .map(|mut q| std::mem::take(&mut *q))
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Intent {
    OwnershipClaim,
    Hostile,
    Friendly,
    #[default]
    Other,
}

impl Intent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OwnershipClaim => "ownership_claim",
            Self::Hostile => "hostile",
            Self::Friendly => "friendly",
            Self::Other => "other",
        }
    }
}

#[derive(Default)]
pub struct ChatCapture {
    last_row: u64,
    pending_claims: Vec<HomeClaim>,
}

pub struct SpeakerContext<'a> {
    pub local_name: &'a str,
    pub feet: [f32; 3],
    pub home: Option<[f32; 3]>,
    pub at_home: bool,
    pub speakers: &'a [(String, [f32; 3])],
    pub known_names: &'a [String],
}

#[derive(Default)]
struct Classification {
    own_name_mentioned: bool,
    whisper_to_us: bool,
    nearby_speaker: bool,
    ownership_phrase: bool,
    addressed: bool,
    intent: Intent,
}

impl ChatCapture {
    /// Drains resolved chat rows added since the last call, classifies them,
    /// and returns one structured event per row.
    pub fn capture(
        &mut self,
        ui: &client_ui::ui_runtime::UiRuntime,
        context: &SpeakerContext<'_>,
        now: Duration,
        epoch: f64,
    ) -> Vec<Value> {
        let mut records = Vec::new();
        for (row_id, row) in ui.chat().observed_rows() {
            if row_id <= self.last_row {
                continue;
            }
            self.last_row = row_id;
            let text = sanitize(&row.message);
            if text.is_empty() {
                continue;
            }
            let kind = format!("{:?}", row.kind).to_lowercase();
            let sender = row
                .source
                .as_deref()
                .map(|s| sanitize(s))
                .filter(|s| !s.is_empty());
            let sender_lower = sender
                .as_deref()
                .map(|s| s.to_lowercase())
                .unwrap_or_default();
            let is_own_sender = !context.local_name.is_empty()
                && sender_lower == context.local_name.to_lowercase();
            let mut match_info: Option<(f32, Option<f32>)> = None;
            for (name, position) in context.speakers {
                let name_lower = name.to_lowercase();
                if !sender_lower.is_empty()
                    && (sender_lower == name_lower || sender_lower.contains(&name_lower))
                {
                    let distance = horizontal(context.feet, *position);
                    let home_distance = context
                        .home
                        .map(|home| horizontal(home, *position));
                    if match_info.is_none_or(|(best, _)| distance < best) {
                        match_info = Some((distance, home_distance));
                    }
                }
            }
            let home_distance = match_info.and_then(|(_, home_distance)| home_distance);
            let known_sender = match_info.is_some()
                || context
                    .known_names
                    .iter()
                    .any(|name| !sender_lower.is_empty() && sender_lower == name.to_lowercase());
            let nearby_speaker = match_info.is_some_and(|(distance, _)| distance <= NEAR_SPEAKER_DISTANCE);
            let near_home_speaker = context
                .home
                .is_some_and(|_| home_distance.is_some_and(|d| d <= NEAR_HOME_DISTANCE));
            let mut classification = classify(
                &text,
                &kind,
                context.local_name,
                is_own_sender,
                known_sender,
                nearby_speaker,
            );
            if !classification.addressed && !is_own_sender {
                classification.addressed =
                    classification.ownership_phrase || (nearby_speaker && known_sender);
            }
            let addressed = classification.addressed && !is_own_sender;
            let intent = classification.intent;
            let event = json!({
                "kind": "chat_received",
                "time": epoch,
                "t": now.as_secs_f64(),
                "chat_seq": row_id,
                "sender": sender,
                "message_kind": kind,
                "text": text,
                "sender_distance": match_info.map(|(distance, _)| distance),
                "at_home": context.at_home,
                "addressed": addressed,
                "intent": intent.as_str(),
                "own_name_mentioned": classification.own_name_mentioned,
                "whisper_to_us": classification.whisper_to_us,
                "nearby_speaker": nearby_speaker,
                "near_home": near_home_speaker,
                "known_sender": known_sender,
                "ownership_phrase": classification.ownership_phrase,
            });
            if addressed
                && intent == Intent::OwnershipClaim
                && near_home_speaker
                && !is_own_sender
                && let Some(name) = sender.as_deref()
            {
                self.pending_claims.push(HomeClaim {
                    sender: name.to_owned(),
                    at: epoch,
                    source: HomeClaimSource::Chat,
                    text: text.clone(),
                    claim_id: String::new(),
                });
            }
            records.push(event);
        }
        records
    }

    /// Takes the ownership claims queued for the home logic to handle.
    pub fn drain_home_claims(&mut self) -> Vec<HomeClaim> {
        std::mem::take(&mut self.pending_claims)
    }
}

fn horizontal(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[2] - b[2])
}

fn classify(
    text: &str,
    kind: &str,
    local_name: &str,
    is_own_sender: bool,
    known_sender: bool,
    nearby_speaker: bool,
) -> Classification {
    let lower = text.to_lowercase();
    let tokens = tokenize(&lower);
    let whisper_to_us = matches!(kind, "whisper") && !is_own_sender;
    let own_name_mentioned = !local_name.is_empty()
        && !is_own_sender
        && lower
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .any(|word| word == local_name.to_lowercase());
    let ownership_phrase = !is_own_sender && phrases_match(&tokens);
    let intent = if ownership_phrase {
        Intent::OwnershipClaim
    } else if contains_word(&tokens, HOSTILE_WORDS) {
        Intent::Hostile
    } else if contains_word(&tokens, FRIENDLY_WORDS) {
        Intent::Friendly
    } else {
        Intent::Other
    };
    let addressed = !is_own_sender
        && (whisper_to_us
            || own_name_mentioned
            || (nearby_speaker && known_sender)
            || ownership_phrase);
    Classification {
        own_name_mentioned,
        whisper_to_us,
        nearby_speaker,
        ownership_phrase,
        addressed,
        intent,
    }
}

fn tokenize(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(|s| s.replace('\'', ""))
        .filter(|s| !s.is_empty())
        .collect()
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut current = vec![0; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        current[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            current[j + 1] = (prev[j + 1] + 1)
                .min(current[j] + 1)
                .min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut current);
    }
    prev[b.len()]
}

fn token_matches(actual: &str, expected: &str) -> bool {
    if actual == expected {
        return true;
    }
    let aliases: &[&[&str]] = match expected {
        "my" => &[&["my", "mah", "ma", "mi", "mine", "mines", "mye"]],
        "you" => &[&["you", "u", "yu", "ya", "yuo"]],
        "could" => &[&["could", "can", "coud", "coulda"]],
        "out" => &[&["out", "outta", "owt", "ouut", "away", "lost"]],
        "sleeping" => &[&["sleeping", "sleepin", "sleepn", "sleping", "sliping", "sleep"]],
        "stop" => &[&["stop", "quit", "stahp", "stpo"]],
        "leave" => &[&["leave", "leav", "leve", "gtfo"]],
        "house" => &[&[
            "house", "hous", "howse", "home", "base", "bed", "shelter", "hut",
            "room", "build", "place", "camp",
        ]],
        "is" => &[&["is", "iz", "s"]],
        "mine" => &[&["mine", "mines", "myne"]],
        "get" => &[&["get", "git", "gt", "gonna"]],
        _ => &[],
    };
    if aliases
        .iter()
        .any(|group| group.contains(&actual) && group.contains(&expected))
    {
        return true;
    }
    let tolerance = if expected.len() <= 4 { 1 } else { 2 };
    edit_distance(actual, expected) <= tolerance
}

fn phrase_match(tokens: &[String], phrase: &[&str]) -> bool {
    let mut at = 0;
    for (index, expected) in phrase.iter().enumerate() {
        let max_start = if index == 0 {
            tokens.len().saturating_sub(1)
        } else {
            (at + 3).min(tokens.len().saturating_sub(1))
        };
        if at > max_start {
            return false;
        }
        let Some(found) = (at..=max_start).find(|&i| token_matches(&tokens[i], expected)) else {
            return false;
        };
        at = found + 1;
    }
    true
}

fn phrases_match(tokens: &[String]) -> bool {
    const OWNERSHIP_PHRASES: &[&[&str]] = &[
        &["my", "house"],
        &["get", "out"],
        &["leave"],
        &["this", "is", "mine"],
        &["that", "is", "mine"],
        &["stop", "sleeping"],
        &["who", "said", "you", "could"],
    ];
    OWNERSHIP_PHRASES
        .iter()
        .any(|phrase| phrase_match(tokens, phrase))
}

fn contains_word(tokens: &[String], words: &[&str]) -> bool {
    tokens.iter().any(|token| words.contains(&token.as_str()))
}

const HOSTILE_WORDS: &[&str] = &[
    "kill", "killyou", "die", "attack", "stupid", "idiot", "gtfo", "grief",
    "griefer", "thief", "steal", "hacker", "cheater", "report", "destroy",
    "smash", "trash", "scum", "noob",
];

const FRIENDLY_WORDS: &[&str] = &[
    "hi", "hey", "hello", "welcome", "thanks", "thank", "nice", "good", "sorry",
    "friend", "trade", "glad", "awesome", "cool", "haha", "lol", "xd", "ymin",
];

fn sanitize(input: &str) -> String {
    let mut out = String::new();
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_control() {
            continue;
        }
        out.push(c);
    }
    for marker in ["bearer ", "authorization:", "token=", "password=", "passwd=", "xuid=", "api_key="] {
        if let Some(at) = out.to_ascii_lowercase().find(marker) {
            let end = out[at..]
                .find(|c: char| c.is_whitespace() || c == ',' || c == ';')
                .map(|offset| at + offset)
                .unwrap_or(out.len());
            out.replace_range(at..end, "[redacted]");
        }
    }
    let segments: Vec<String> = out
        .split_whitespace()
        .map(|word| {
            let stripped = word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
            if looks_like_secret(stripped) {
                "[redacted]".to_owned()
            } else {
                word.to_owned()
            }
        })
        .collect();
    let mut result = segments.join(" ");
    if result.chars().count() > MAX_TEXT_CHARS {
        result = result.chars().take(MAX_TEXT_CHARS).collect();
    }
    result
}

fn looks_like_secret(word: &str) -> bool {
    if word.len() >= 12 && word.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    if word.len() >= 20 && word.chars().all(|c| c.is_ascii_hexdigit()) {
        return true;
    }
    if word.split('.').count() == 3
        && word
            .split('.')
            .all(|part| part.len() >= 8 && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
    {
        return true;
    }
    if word.len() >= 24
        && word.chars().all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '=')
        && word.chars().any(|c| c.is_ascii_uppercase())
        && word.chars().any(|c| c.is_ascii_digit())
    {
        return true;
    }
    false
}
