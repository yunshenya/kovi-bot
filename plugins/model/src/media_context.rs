//! Structural media context: placeholders, forward expansion, lazy captions,
//! and the unaddressed understanding / silence-override gates.
//!
//! Placeholders are **segment-type rendering**, not lexical detection of user
//! text. Command parsing may still match literals; this module never inspects
//! user wording to decide meaning.

use crate::config;
use crate::vision::ImageAttachment;
use anyhow::Result;
use kovi::bot::message::{Message, Segment};
use kovi::serde_json::Value;
use kovi::tokio::time::timeout;
use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use yunxi_core::{ConversationId, EventId};

/// Uncaptioned image. History must never store an empty string for a picture.
pub(crate) const UNVIEWED_IMAGE: &str = "[图片，未查看]";
pub(crate) const VOICE_PLACEHOLDER: &str = "[语音]";
pub(crate) const VIDEO_PLACEHOLDER: &str = "[视频]";
pub(crate) const FILE_PLACEHOLDER: &str = "[文件]";
pub(crate) const FORWARD_PLACEHOLDER: &str = "[转发消息]";
pub(crate) const CARD_PLACEHOLDER: &str = "[卡片]";
pub(crate) const EMOJI_PLACEHOLDER: &str = "[表情]";

const MAX_PLACEHOLDER_CHARS: usize = 240;
const MAX_CAPTION_CHARS: usize = 80;
const MAX_RECENT_IMAGES: usize = 24;
const MAX_GATE_REASONS: usize = 256;
const MAX_CAPTION_CACHE: usize = 256;

/// Caption prefix written into history after a successful look.
pub(crate) fn captioned_image(caption: &str) -> String {
    let caption = truncate_chars(caption.trim(), MAX_CAPTION_CHARS);
    if caption.is_empty() {
        UNVIEWED_IMAGE.to_owned()
    } else {
        format!("[图片：{caption}]")
    }
}

/// JSON / XML card rendered from structural title/summary fields.
pub(crate) fn card_placeholder(title: &str, summary: &str) -> String {
    let title = truncate_chars(title.trim(), 80);
    let summary = truncate_chars(summary.trim(), 120);
    match (title.is_empty(), summary.is_empty()) {
        (true, true) => CARD_PLACEHOLDER.to_owned(),
        (false, true) => format!("[卡片：{title}]"),
        (true, false) => format!("[卡片：{summary}]"),
        (false, false) => format!("[卡片：{title}/{summary}]"),
    }
}

/// Combine user text with structural media placeholders. Never returns empty
/// when the message carries a recognised media / forward / card segment.
pub(crate) fn compose_inbound_text(text: &str, message: &Message) -> String {
    let text = text.trim();
    let placeholders = media_placeholders(message);
    if placeholders.is_empty() {
        return text.to_owned();
    }
    if text.is_empty() {
        return placeholders.join(" ");
    }
    format!("{text} {}", placeholders.join(" "))
}

/// One placeholder per recognised media segment, in arrival order.
pub(crate) fn media_placeholders(message: &Message) -> Vec<String> {
    message
        .iter()
        .filter_map(placeholder_for_segment)
        .take(yunxi_core::MAX_MESSAGE_ATTACHMENTS)
        .collect()
}

fn placeholder_for_segment(segment: &Segment) -> Option<String> {
    match segment.type_.as_str() {
        "image" => Some(UNVIEWED_IMAGE.to_owned()),
        "record" | "audio" => Some(VOICE_PLACEHOLDER.to_owned()),
        "video" => Some(VIDEO_PLACEHOLDER.to_owned()),
        "file" => Some(FILE_PLACEHOLDER.to_owned()),
        "forward" => Some(FORWARD_PLACEHOLDER.to_owned()),
        "json" | "xml" => Some(card_placeholder_from_segment(segment)),
        "face" | "mface" => Some(emoji_placeholder(segment)),
        _ => None,
    }
}

/// 表情段的结构占位。`summary` 是商城表情自带的短说明，只渲染出来，
/// 不拿它判断这句话想干什么。
fn emoji_placeholder(segment: &Segment) -> String {
    let Some(summary) = segment
        .data
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    else {
        return EMOJI_PLACEHOLDER.to_owned();
    };
    let summary = truncate_chars(summary, 40);
    if summary.is_empty() {
        EMOJI_PLACEHOLDER.to_owned()
    } else {
        format!("[表情：{summary}]")
    }
}

fn card_placeholder_from_segment(segment: &Segment) -> String {
    let payload = card_payload(&segment.data);
    let (title, summary) = extract_card_title_summary(&payload);
    card_placeholder(&title, &summary)
}

/// Walk a card payload for title / summary / prompt / desc. Field names are
/// the card schema, not user-text keyword detection.
pub(crate) fn extract_card_title_summary(value: &Value) -> (String, String) {
    let mut title = String::new();
    let mut summary = String::new();
    collect_card_fields(value, 0, &mut title, &mut summary);
    (title, summary)
}

fn card_payload(data: &Value) -> Value {
    match data {
        Value::Object(map) => {
            let raw = map
                .get("data")
                .cloned()
                .or_else(|| map.get("meta").cloned())
                .unwrap_or_else(|| Value::Object(map.clone()));
            match raw {
                Value::String(text) => {
                    kovi::serde_json::from_str(&text).unwrap_or(Value::String(text))
                }
                other => other,
            }
        }
        Value::String(text) => {
            kovi::serde_json::from_str(text).unwrap_or(Value::String(text.clone()))
        }
        other => other.clone(),
    }
}

fn collect_card_fields(value: &Value, depth: usize, title: &mut String, summary: &mut String) {
    if depth > 6 {
        return;
    }
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                match key.as_str() {
                    "title" | "prompt" | "tag" if title.is_empty() => {
                        if let Some(text) = json_string(child) {
                            *title = text;
                        }
                    }
                    "desc" | "summary" | "brief" | "content" if summary.is_empty() => {
                        if let Some(text) = json_string(child) {
                            *summary = text;
                        }
                    }
                    _ => collect_card_fields(child, depth + 1, title, summary),
                }
            }
        }
        Value::Array(items) => {
            for item in items.iter().take(8) {
                collect_card_fields(item, depth + 1, title, summary);
            }
        }
        _ => {}
    }
}

fn json_string(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Forward ids carried by `forward` segments, in order.
pub(crate) fn forward_ids(message: &Message) -> Vec<String> {
    message
        .iter()
        .filter(|segment| segment.type_ == "forward")
        .filter_map(|segment| {
            ["id", "resid", "res_id"]
                .iter()
                .find_map(|field| segment.data.get(*field).and_then(Value::as_str))
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        })
        .take(4)
        .collect()
}

/// Replace `[转发消息]` placeholders with a bounded expansion, fail-soft.
pub(crate) async fn expand_forwards_in_text<F, Fut>(
    text: &str,
    ids: &[String],
    timeout_ms: u64,
    max_nodes: usize,
    max_chars: usize,
    mut fetch: F,
) -> String
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<Value, String>>,
{
    if ids.is_empty() || !text.contains(FORWARD_PLACEHOLDER) {
        return text.to_owned();
    }
    let mut expanded = text.to_owned();
    for id in ids {
        let body = match timeout(Duration::from_millis(timeout_ms.max(1)), fetch(id.clone())).await
        {
            Ok(Ok(value)) => render_forward_value(&value, max_nodes, max_chars),
            Ok(Err(_)) | Err(_) => FORWARD_PLACEHOLDER.to_owned(),
        };
        if let Some(index) = expanded.find(FORWARD_PLACEHOLDER) {
            expanded.replace_range(index..index + FORWARD_PLACEHOLDER.len(), &body);
        }
    }
    truncate_chars(&expanded, max_chars.max(FORWARD_PLACEHOLDER.len()))
}

pub(crate) fn render_forward_value(value: &Value, max_nodes: usize, max_chars: usize) -> String {
    let mut lines: Vec<String> = Vec::new();
    collect_forward_lines(value, 0, max_nodes, &mut lines);
    if lines.is_empty() {
        return FORWARD_PLACEHOLDER.to_owned();
    }
    let joined = format!("[转发消息：{}]", lines.join("；"));
    truncate_chars(&joined, max_chars.max(FORWARD_PLACEHOLDER.len()))
}

fn collect_forward_lines(value: &Value, depth: usize, max_nodes: usize, lines: &mut Vec<String>) {
    if lines.len() >= max_nodes || depth > 4 {
        return;
    }
    match value {
        Value::Array(items) => {
            for item in items {
                collect_forward_lines(item, depth + 1, max_nodes, lines);
                if lines.len() >= max_nodes {
                    return;
                }
            }
        }
        Value::Object(map) => {
            if let Some(messages) = map.get("messages").or_else(|| map.get("message")) {
                collect_forward_lines(messages, depth + 1, max_nodes, lines);
                return;
            }
            let speaker = map
                .get("sender")
                .and_then(|sender| sender.get("nickname").or_else(|| sender.get("card")))
                .and_then(Value::as_str)
                .or_else(|| map.get("nickname").and_then(Value::as_str))
                .unwrap_or("成员")
                .trim();
            let body = map
                .get("raw_message")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    map.get("content")
                        .or_else(|| map.get("message"))
                        .map(flatten_forward_content)
                })
                .unwrap_or_default();
            if !body.is_empty() {
                lines.push(format!("{speaker}: {body}"));
            } else {
                for child in map.values() {
                    collect_forward_lines(child, depth + 1, max_nodes, lines);
                    if lines.len() >= max_nodes {
                        return;
                    }
                }
            }
        }
        _ => {}
    }
}

fn flatten_forward_content(value: &Value) -> String {
    match value {
        Value::String(text) => text.trim().to_owned(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| {
                item.get("type")
                    .and_then(Value::as_str)
                    .and_then(|kind| match kind {
                        "text" => item
                            .get("data")
                            .and_then(|data| data.get("text"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|text| !text.is_empty())
                            .map(str::to_owned),
                        "image" => Some(UNVIEWED_IMAGE.to_owned()),
                        "record" | "audio" => Some(VOICE_PLACEHOLDER.to_owned()),
                        "video" => Some(VIDEO_PLACEHOLDER.to_owned()),
                        "file" => Some(FILE_PLACEHOLDER.to_owned()),
                        "forward" => Some(FORWARD_PLACEHOLDER.to_owned()),
                        "json" | "xml" => Some(CARD_PLACEHOLDER.to_owned()),
                        "face" | "mface" => Some(EMOJI_PLACEHOLDER.to_owned()),
                        _ => None,
                    })
            })
            .take(8)
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

/// True when our own uncaptioned / unexpanded markers are still in the window.
#[cfg(test)]
pub(crate) fn context_looks_missing(texts: &[&str]) -> bool {
    texts.iter().any(|text| text_has_media_placeholder(text))
}

#[cfg(test)]
fn text_has_media_placeholder(text: &str) -> bool {
    text.contains(UNVIEWED_IMAGE)
        || text.contains(FORWARD_PLACEHOLDER)
        || text == CARD_PLACEHOLDER
        || text.contains(VOICE_PLACEHOLDER)
        || text.contains(VIDEO_PLACEHOLDER)
        || text.contains(FILE_PLACEHOLDER)
}

/// Texts the unaddressed gate may inspect: the current line plus anything
/// **after her last already-sent reply**. Older placeholders stay in history
/// but must not veto a fresh plain-text turn.
///
/// `history_oldest_first` is `(is_own_reply, text)`. When she has not spoken
/// in the window, only `current` is returned — a stale forward from an hour
/// ago is not "the message being answered".
pub(crate) fn texts_since_last_own_reply<'a>(
    current: &'a str,
    history_oldest_first: &[(bool, &'a str)],
) -> Vec<&'a str> {
    let last_own = history_oldest_first
        .iter()
        .rposition(|(own_reply, _)| *own_reply);
    let mut scoped: Vec<&str> = match last_own {
        Some(index) => history_oldest_first[index + 1..]
            .iter()
            .map(|(_, text)| *text)
            .collect(),
        None => Vec::new(),
    };
    if !current.is_empty() {
        scoped.push(current);
    }
    scoped
}

/// Structural "still missing" after scoping. Forwards that are still
/// `[转发消息]` already failed or were skipped at ingress — they are never
/// retried — so they do not count. Images whose caption look is Failed or
/// Skipped are likewise terminal. Pending (or unknown after a restart) images
/// and untranscribed voice/video/file in the scoped window still count.
pub(crate) fn actionable_context_missing(
    texts: &[&str],
    conversation_id: Option<ConversationId>,
) -> bool {
    let has_unviewed_image = texts.iter().any(|text| text.contains(UNVIEWED_IMAGE));
    let has_untranscribed = texts.iter().any(|text| {
        text.contains(VOICE_PLACEHOLDER)
            || text.contains(VIDEO_PLACEHOLDER)
            || text.contains(FILE_PLACEHOLDER)
            || *text == CARD_PLACEHOLDER
    });
    if has_unviewed_image {
        match conversation_id.and_then(uncaptioned_image_look) {
            Some(CaptionLook::Failed | CaptionLook::Skipped) => {}
            Some(CaptionLook::Pending) | None => return true,
        }
    }
    has_untranscribed
}

/// Self-assessment the reply step may emit (optional INTERACTION_CUES fields).
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct TurnAssessment {
    pub(crate) understanding_confidence: Option<f32>,
    pub(crate) context_missing: Option<bool>,
    pub(crate) reconsideration_reason: Option<String>,
    pub(crate) reconsideration_confidence: Option<f32>,
}

impl TurnAssessment {
    pub(crate) fn from_parts(
        understanding_confidence: Option<f32>,
        context_missing: Option<bool>,
        reconsideration_reason: Option<String>,
        reconsideration_confidence: Option<f32>,
    ) -> Self {
        Self {
            understanding_confidence: understanding_confidence.filter(|value| value.is_finite()),
            context_missing,
            reconsideration_reason: reconsideration_reason
                .map(|reason| truncate_chars(reason.trim(), 160))
                .filter(|reason| !reason.is_empty()),
            reconsideration_confidence: reconsideration_confidence
                .filter(|value| value.is_finite()),
        }
    }
}

/// Why an unaddressed speak plan should be dropped. `None` = let it through.
pub(crate) fn unaddressed_silence_reason(
    unaddressed: bool,
    context_missing: bool,
    assessment: &TurnAssessment,
    proposed_silence: bool,
    would_speak: bool,
    conversation_id: Option<ConversationId>,
) -> Option<GateReason> {
    if !unaddressed || !would_speak {
        return None;
    }
    let config = config::get();
    let understanding = config.understanding();
    if !understanding.turn_confidence_gate_enabled() {
        return silence_override_reason(proposed_silence, assessment, understanding);
    }
    // #48's intent is "if she didn't understand, don't speak" — that is a
    // model judgment. `model_flag=false` must not be overridden by leftover
    // placeholders elsewhere in the window. Structural veto only applies when
    // she did not say the context was fine, the config switch is on, and the
    // remaining placeholders are still actionable (pending, not Failed/Skipped).
    if assessment.context_missing != Some(false) {
        let caption = conversation_id.and_then(uncaptioned_image_look);
        let structural = understanding.uncaptioned_blocks_unaddressed()
            && context_missing
            && !matches!(caption, Some(CaptionLook::Failed | CaptionLook::Skipped));
        let model_missing = assessment.context_missing == Some(true);
        if structural || model_missing {
            return Some(GateReason {
                code: "context_missing",
                detail: format!(
                    "uncaptioned_or_unexpanded context_missing={} model_flag={:?} caption={}",
                    context_missing,
                    assessment.context_missing,
                    caption.map(CaptionLook::as_str).unwrap_or("none")
                ),
            });
        }
    }
    if let Some(confidence) = assessment.understanding_confidence
        && confidence < understanding.min_understanding_confidence()
    {
        return Some(GateReason {
            code: "understanding_low",
            detail: format!(
                "confidence={confidence:.3} min={:.3}",
                understanding.min_understanding_confidence()
            ),
        });
    }
    silence_override_reason(proposed_silence, assessment, understanding)
}

fn silence_override_reason(
    proposed_silence: bool,
    assessment: &TurnAssessment,
    understanding: &crate::config::UnderstandingConfig,
) -> Option<GateReason> {
    if !proposed_silence || !understanding.silence_override_gate_enabled() {
        return None;
    }
    let Some(confidence) = assessment.reconsideration_confidence else {
        return Some(GateReason {
            code: "silence_override_rejected",
            detail: "missing_confidence".to_owned(),
        });
    };
    if assessment.reconsideration_reason.is_none() {
        return Some(GateReason {
            code: "silence_override_rejected",
            detail: format!("missing_reason confidence={confidence:.3}"),
        });
    }
    if confidence < understanding.silence_override_min_confidence() {
        return Some(GateReason {
            code: "silence_override_rejected",
            detail: format!(
                "confidence={confidence:.3} min={:.3} reason={}",
                understanding.silence_override_min_confidence(),
                assessment.reconsideration_reason.as_deref().unwrap_or("-")
            ),
        });
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptionLook {
    Pending,
    Failed,
    Skipped,
}

impl CaptionLook {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GateReason {
    pub(crate) code: &'static str,
    pub(crate) detail: String,
}

impl GateReason {
    pub(crate) fn as_replay_reason(&self) -> String {
        format!("{}:{}", self.code, self.detail)
    }
}

static GATE_REASONS: Mutex<VecDeque<(EventId, String)>> = Mutex::new(VecDeque::new());

pub(crate) fn remember_gate_reason(event_id: EventId, reason: String) {
    let Ok(mut pending) = GATE_REASONS.lock() else {
        return;
    };
    if pending.len() >= MAX_GATE_REASONS {
        pending.pop_front();
    }
    pending.push_back((event_id, reason));
}

pub(crate) fn take_gate_reason(event_id: EventId) -> Option<String> {
    let mut pending = GATE_REASONS.lock().ok()?;
    let index = pending.iter().position(|(id, _)| *id == event_id)?;
    pending.remove(index).map(|(_, reason)| reason)
}

/// Recent inbound images, keyed by conversation, for lazy captioning.
///
/// Process-local: captions are not in the DB/ledger, so a restart empties this
/// cache. Overlay then leaves `[图片，未查看]` until a new look finishes.
/// The unaddressed gate is scoped to the current turn, so a cold cache no
/// longer silences later plain-text messages.
#[derive(Clone, Debug)]
struct RecentImage {
    attachment: ImageAttachment,
    caption: Option<String>,
    look: CaptionLook,
    at: Instant,
}

static RECENT_IMAGES: LazyLock<Mutex<HashMap<ConversationId, VecDeque<RecentImage>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn remember_images(conversation_id: ConversationId, images: &[ImageAttachment]) {
    if images.is_empty() {
        return;
    }
    let Ok(mut map) = RECENT_IMAGES.lock() else {
        return;
    };
    let queue = map.entry(conversation_id).or_default();
    for image in images {
        if let Some(existing) = queue
            .iter_mut()
            .find(|item| item.attachment.key == image.key)
        {
            existing.attachment = image.clone();
            existing.at = Instant::now();
            continue;
        }
        queue.push_back(RecentImage {
            attachment: image.clone(),
            caption: None,
            look: CaptionLook::Pending,
            at: Instant::now(),
        });
        while queue.len() > MAX_RECENT_IMAGES {
            queue.pop_front();
        }
    }
    drop(map);
    crate::image_caption::schedule_observed(conversation_id, images);
}

pub(crate) fn recent_image_attachments(conversation_id: ConversationId) -> Vec<ImageAttachment> {
    let Ok(map) = RECENT_IMAGES.lock() else {
        return Vec::new();
    };
    map.get(&conversation_id)
        .into_iter()
        .flatten()
        .map(|item| item.attachment.clone())
        .collect()
}

pub(crate) fn store_caption(conversation_id: ConversationId, image_key: &str, caption: String) {
    let Ok(mut map) = RECENT_IMAGES.lock() else {
        return;
    };
    if let Some(queue) = map.get_mut(&conversation_id)
        && let Some(item) = queue
            .iter_mut()
            .find(|item| item.attachment.key == image_key)
    {
        item.caption = Some(caption);
    }
}

pub(crate) fn mark_caption_look(
    conversation_id: ConversationId,
    image_key: &str,
    look: CaptionLook,
) {
    let Ok(mut map) = RECENT_IMAGES.lock() else {
        return;
    };
    if let Some(queue) = map.get_mut(&conversation_id)
        && let Some(item) = queue
            .iter_mut()
            .find(|item| item.attachment.key == image_key)
        && item.caption.is_none()
    {
        item.look = look;
    }
}

/// 尚未配上图的最近图片里，优先 pending，其次 failed，再 skipped。
pub(crate) fn uncaptioned_image_look(conversation_id: ConversationId) -> Option<CaptionLook> {
    let Ok(map) = RECENT_IMAGES.lock() else {
        return None;
    };
    let queue = map.get(&conversation_id)?;
    let mut pending = false;
    let mut failed = false;
    let mut skipped = false;
    for item in queue {
        if item.caption.is_some() {
            continue;
        }
        match item.look {
            CaptionLook::Pending => pending = true,
            CaptionLook::Failed => failed = true,
            CaptionLook::Skipped => skipped = true,
        }
    }
    if pending {
        Some(CaptionLook::Pending)
    } else if failed {
        Some(CaptionLook::Failed)
    } else if skipped {
        Some(CaptionLook::Skipped)
    } else {
        None
    }
}

/// Replace uncaptioned image markers with captions, in arrival order.
///
/// Returns how many captions were consumed so a caller overlaying several
/// history lines can keep a single cursor instead of restarting at caption 0
/// for every message (that reuse bug patched the first caption onto every
/// later placeholder).
#[cfg(test)]
pub(crate) fn overlay_captions(text: &str, captions: &[String]) -> String {
    overlay_captions_from(text, captions, 0).0
}

#[cfg(test)]
fn overlay_captions_from(text: &str, captions: &[String], start: usize) -> (String, usize) {
    let slots: Vec<Option<&str>> = captions.iter().map(|c| Some(c.as_str())).collect();
    overlay_caption_slots_from(text, &slots, start)
}

fn overlay_caption_slots_from(text: &str, slots: &[Option<&str>], start: usize) -> (String, usize) {
    if start >= slots.len() || !text.contains(UNVIEWED_IMAGE) {
        return (text.to_owned(), start);
    }
    let mut next = start;
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find(UNVIEWED_IMAGE) {
        output.push_str(&rest[..index]);
        match slots.get(next) {
            Some(Some(caption)) => {
                output.push_str(&captioned_image(caption));
                next += 1;
            }
            Some(None) => {
                // Keep placeholder; still consume this image slot so later
                // captions do not slide onto the wrong message.
                output.push_str(UNVIEWED_IMAGE);
                next += 1;
            }
            None => output.push_str(UNVIEWED_IMAGE),
        }
        rest = &rest[index + UNVIEWED_IMAGE.len()..];
    }
    output.push_str(rest);
    (output, next)
}

/// Overlay captions across many history lines with one shared caption cursor.
#[cfg(test)]
pub(crate) fn overlay_captions_across(texts: &mut [String], captions: &[String]) {
    let slots: Vec<Option<&str>> = captions.iter().map(|c| Some(c.as_str())).collect();
    overlay_caption_slots_across(texts, &slots);
}

/// Overlay optional caption slots (None = leave unviewed, still advance).
pub(crate) fn overlay_caption_slots_across(texts: &mut [String], slots: &[Option<&str>]) {
    if slots.is_empty() {
        return;
    }
    let mut next = 0usize;
    for text in texts {
        if next >= slots.len() {
            break;
        }
        let (overlaid, consumed) = overlay_caption_slots_from(text, slots, next);
        *text = overlaid;
        next = consumed;
    }
}

/// Bounded per-image caption cache with timeout and fail-soft.
pub(crate) struct CaptionMemo {
    entries: Mutex<HashMap<String, (String, Instant)>>,
}

impl Default for CaptionMemo {
    fn default() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }
}

impl CaptionMemo {
    pub(crate) fn peek(&self, key: &str) -> Option<String> {
        let Ok(entries) = self.entries.lock() else {
            return None;
        };
        entries
            .get(key)
            .and_then(|(text, expires_at)| (*expires_at > Instant::now()).then(|| text.clone()))
    }

    pub(crate) fn insert(&self, key: &str, text: String) {
        let text = truncate_caption(&text, MAX_CAPTION_CHARS);
        if text.is_empty() {
            return;
        }
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };
        if entries.len() >= MAX_CAPTION_CACHE
            && let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, (_, expires_at))| *expires_at)
                .map(|(key, _)| key.clone())
        {
            entries.remove(&oldest);
        }
        entries.insert(
            key.to_owned(),
            (text, Instant::now() + Duration::from_secs(60 * 60)),
        );
    }

    #[cfg(test)]
    pub(crate) fn clear_for_test(&self) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.clear();
        }
    }

    #[cfg(test)]
    pub(crate) async fn get_or_caption<F, Fut>(
        &self,
        key: &str,
        timeout_ms: u64,
        analyze: F,
    ) -> Option<String>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<String>>,
    {
        if let Ok(entries) = self.entries.lock()
            && let Some((text, expires_at)) = entries.get(key)
            && *expires_at > Instant::now()
        {
            return Some(text.clone());
        }
        let result = timeout(Duration::from_millis(timeout_ms.max(1)), analyze()).await;
        let text = match result {
            Ok(Ok(text)) => {
                let text = truncate_chars(text.trim(), MAX_CAPTION_CHARS);
                if text.is_empty() {
                    return None;
                }
                text
            }
            Ok(Err(_)) | Err(_) => return None,
        };
        self.insert(key, text.clone());
        Some(text)
    }
}

static CAPTION_MEMO: LazyLock<CaptionMemo> = LazyLock::new(CaptionMemo::default);

pub(crate) fn caption_memo() -> &'static CaptionMemo {
    &CAPTION_MEMO
}

pub(crate) fn truncate_caption(value: &str, max_chars: usize) -> String {
    truncate_chars(value, max_chars)
}

/// Overlay captions that already finished. Never starts a blocking look.
///
/// Uses the same arrival-ordered image window that produced recent
/// placeholders. Slots without a ready caption stay `[图片，未查看]` and still
/// consume a cursor position so an older ready caption (e.g. a cat) cannot
/// slide onto a newer message's placeholder.
pub(crate) fn apply_ready_captions(conversation_id: ConversationId, texts: &mut [String]) {
    let config = config::get();
    let vision = config.vision();
    let window = vision.captioning_window_images() as usize;
    let max = vision.captioning_max_images() as usize;
    let mut attachments = recent_image_attachments(conversation_id);
    if attachments.len() > window {
        let drain = attachments.len() - window;
        attachments.drain(..drain);
    }
    if attachments.len() > max {
        let drain = attachments.len() - max;
        attachments.drain(..drain);
    }
    if attachments.is_empty() {
        return;
    }
    for image in &attachments {
        if let Some(caption) = caption_memo().peek(&image.key) {
            store_caption(conversation_id, &image.key, caption);
        }
    }
    // Rebuild slots only for the windowed keys, in that same order.
    let Ok(map) = RECENT_IMAGES.lock() else {
        return;
    };
    let queue = match map.get(&conversation_id) {
        Some(queue) => queue,
        None => return,
    };
    let slots: Vec<Option<String>> = attachments
        .iter()
        .map(|image| {
            queue
                .iter()
                .find(|item| item.attachment.key == image.key)
                .and_then(|item| item.caption.clone())
        })
        .collect();
    drop(map);
    if slots.iter().all(|slot| slot.is_none()) {
        return;
    }
    let slot_refs: Vec<Option<&str>> = slots.iter().map(|slot| slot.as_deref()).collect();
    overlay_caption_slots_across(texts, &slot_refs);
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    let mut bounded = String::new();
    for character in value.chars().take(max_chars) {
        if bounded.len() + character.len_utf8() > MAX_PLACEHOLDER_CHARS {
            break;
        }
        bounded.push(character);
    }
    bounded
}

#[cfg(test)]
mod tests {
    use super::*;
    use kovi::serde_json::json;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn image() -> Segment {
        Segment::new("image", json!({"file_unique": "img-1", "file": "a.png"}))
    }

    fn text(value: &str) -> Segment {
        Segment::new("text", json!({"text": value}))
    }

    #[test]
    fn placeholders_cover_image_forward_and_card() {
        let image_only = Message::from(vec![image()]);
        assert_eq!(compose_inbound_text("", &image_only), UNVIEWED_IMAGE);

        let with_text = Message::from(vec![image(), text("差一点")]);
        assert_eq!(
            compose_inbound_text("差一点", &with_text),
            format!("差一点 {UNVIEWED_IMAGE}")
        );

        let forward = Message::from(vec![Segment::new("forward", json!({"id": "fwd-1"}))]);
        assert_eq!(compose_inbound_text("", &forward), FORWARD_PLACEHOLDER);

        let face = Message::from(vec![Segment::new("face", json!({"id": "14"}))]);
        assert_eq!(compose_inbound_text("", &face), EMOJI_PLACEHOLDER);
        let mface = Message::from(vec![Segment::new(
            "mface",
            json!({"emoji_id": "1", "summary": "笑哭"}),
        )]);
        assert_eq!(compose_inbound_text("", &mface), "[表情：笑哭]");
        assert_eq!(
            compose_inbound_text("在吗", &mface),
            format!("在吗 [表情：笑哭]")
        );
        assert_eq!(forward_ids(&forward), vec!["fwd-1".to_string()]);

        let card = Message::from(vec![Segment::new(
            "json",
            json!({
                "data": "{\"prompt\":\"分享\",\"meta\":{\"news\":{\"title\":\"老登是什么意思\",\"desc\":\"2000-2005\"}}}"
            }),
        )]);
        let rendered = compose_inbound_text("", &card);
        assert!(
            rendered.contains("[卡片：") && rendered.contains("老登是什么意思"),
            "{rendered}"
        );
        assert!(rendered.contains("2000-2005"), "{rendered}");
    }

    #[tokio::test]
    async fn forward_expansion_fails_soft_on_timeout_and_error() {
        let expanded = expand_forwards_in_text(
            FORWARD_PLACEHOLDER,
            &["fwd-1".to_owned()],
            20,
            4,
            200,
            |_| async {
                kovi::tokio::time::sleep(Duration::from_millis(80)).await;
                Ok(json!({"messages": []}))
            },
        )
        .await;
        assert_eq!(expanded, FORWARD_PLACEHOLDER);

        let failed = expand_forwards_in_text(
            FORWARD_PLACEHOLDER,
            &["fwd-1".to_owned()],
            200,
            4,
            200,
            |_| async { Err("nope".to_owned()) },
        )
        .await;
        assert_eq!(failed, FORWARD_PLACEHOLDER);

        let ok = expand_forwards_in_text(
            FORWARD_PLACEHOLDER,
            &["fwd-1".to_owned()],
            200,
            4,
            400,
            |_| async {
                Ok(json!({
                    "messages": [{
                        "sender": {"nickname": "不忻"},
                        "raw_message": "老登指 2000–2005 年出生的人"
                    }]
                }))
            },
        )
        .await;
        assert!(ok.contains("不忻"), "{ok}");
        assert!(ok.contains("老登指"), "{ok}");
    }

    #[tokio::test]
    async fn caption_memo_caches_and_times_out() {
        let memo = CaptionMemo::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let first_calls = Arc::clone(&calls);
        let caption = memo
            .get_or_caption("img-1", 200, move || {
                let calls = Arc::clone(&first_calls);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok("截图里在解释老登".to_owned())
                }
            })
            .await;
        assert_eq!(caption.as_deref(), Some("截图里在解释老登"));

        let second_calls = Arc::clone(&calls);
        let again = memo
            .get_or_caption("img-1", 200, move || {
                let calls = Arc::clone(&second_calls);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok("不应再调用".to_owned())
                }
            })
            .await;
        assert_eq!(again.as_deref(), Some("截图里在解释老登"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let timed_out = memo
            .get_or_caption("img-slow", 20, || async {
                kovi::tokio::time::sleep(Duration::from_millis(80)).await;
                Ok("太慢".to_owned())
            })
            .await;
        assert_eq!(timed_out, None);
    }

    #[test]
    fn overlay_replaces_unviewed_markers_in_order() {
        let history = format!("{UNVIEWED_IMAGE} 然后 {UNVIEWED_IMAGE}");
        let overlaid = overlay_captions(&history, &["一只猫".to_owned(), "一张截图".to_owned()]);
        assert_eq!(overlaid, "[图片：一只猫] 然后 [图片：一张截图]");
    }

    #[test]
    fn overlay_across_messages_does_not_reuse_the_first_caption() {
        let mut texts = vec![
            format!("先看 {UNVIEWED_IMAGE}"),
            format!("再看 {UNVIEWED_IMAGE}"),
        ];
        overlay_captions_across(&mut texts, &["一只猫".to_owned(), "一张截图".to_owned()]);
        assert_eq!(texts[0], "先看 [图片：一只猫]");
        assert_eq!(texts[1], "再看 [图片：一张截图]");
    }

    #[test]
    fn pending_middle_slot_does_not_slide_later_caption_onto_earlier_placeholder() {
        let mut texts = vec![
            format!("甲 {UNVIEWED_IMAGE}"),
            format!("乙 {UNVIEWED_IMAGE}"),
            format!("丙 {UNVIEWED_IMAGE}"),
        ];
        let slots = [None, Some("一只猫"), Some("一张截图")];
        overlay_caption_slots_across(&mut texts, &slots);
        assert_eq!(texts[0], format!("甲 {UNVIEWED_IMAGE}"));
        assert_eq!(texts[1], "乙 [图片：一只猫]");
        assert_eq!(texts[2], "丙 [图片：一张截图]");
    }

    #[test]
    fn stale_placeholder_far_back_is_not_the_message_being_answered() {
        let current = "这句是纯文字，跟那条转发无关";
        let history = [
            (false, FORWARD_PLACEHOLDER),
            (true, "我刚才回过了"),
            (false, "好的"),
        ];
        let scoped = texts_since_last_own_reply(current, &history);
        assert_eq!(scoped, vec!["好的", current]);
        assert!(!context_looks_missing(&scoped));
        assert!(!actionable_context_missing(&scoped, None));
    }

    #[test]
    fn no_prior_reply_scopes_only_the_current_line() {
        let current = "纯文字";
        let history = [(false, FORWARD_PLACEHOLDER), (false, UNVIEWED_IMAGE)];
        let scoped = texts_since_last_own_reply(current, &history);
        assert_eq!(scoped, vec![current]);
        assert!(!actionable_context_missing(&scoped, None));
    }

    fn understanding_for_test(
        gate: bool,
        min_understanding: f32,
        blocks: bool,
        override_gate: bool,
        override_min: f32,
    ) -> crate::config::UnderstandingConfig {
        let mut config = crate::config::UnderstandingConfig::default();
        config.set_turn_gates_for_test(
            gate,
            min_understanding,
            blocks,
            override_gate,
            override_min,
        );
        config
    }

    fn with_understanding<R>(
        config: crate::config::UnderstandingConfig,
        body: impl FnOnce() -> R,
    ) -> R {
        let _lock = crate::config::config_test_lock();
        let previous = crate::config::get();
        let mut installed = previous.clone();
        installed.set_understanding_for_test(|section| *section = config);
        crate::config::install(installed).expect("install");
        let result = body();
        crate::config::install(previous).expect("restore");
        result
    }

    #[test]
    fn confidence_gate_silences_unaddressed_missing_context_but_not_addressed() {
        with_understanding(understanding_for_test(true, 0.55, true, true, 0.7), || {
            let assessment = TurnAssessment::default();
            assert_eq!(
                unaddressed_silence_reason(true, true, &assessment, false, true, None)
                    .map(|reason| reason.code),
                Some("context_missing")
            );
            assert_eq!(
                unaddressed_silence_reason(false, true, &assessment, false, true, None),
                None,
                "被点名时应允许自然追问，而不是强制沉默"
            );

            let low = TurnAssessment::from_parts(Some(0.2), None, None, None);
            assert_eq!(
                unaddressed_silence_reason(true, false, &low, false, true, None)
                    .map(|reason| reason.code),
                Some("understanding_low")
            );
            assert_eq!(
                unaddressed_silence_reason(false, false, &low, false, true, None),
                None
            );
        });
    }

    #[test]
    fn silence_override_requires_reason_and_confidence() {
        with_understanding(understanding_for_test(true, 0.55, true, true, 0.7), || {
            let speaking = TurnAssessment::default();
            assert_eq!(
                unaddressed_silence_reason(true, false, &speaking, true, true, None)
                    .map(|reason| reason.code),
                Some("silence_override_rejected")
            );

            let weak = TurnAssessment::from_parts(
                Some(0.9),
                Some(false),
                Some("想接梗".to_owned()),
                Some(0.4),
            );
            let rejected = unaddressed_silence_reason(true, false, &weak, true, true, None)
                .expect("below threshold");
            assert_eq!(rejected.code, "silence_override_rejected");
            assert!(rejected.detail.contains("0.400"), "{}", rejected.detail);

            let strong = TurnAssessment::from_parts(
                Some(0.9),
                Some(false),
                Some("对方在接刚才那张图的梗".to_owned()),
                Some(0.85),
            );
            assert_eq!(
                unaddressed_silence_reason(true, false, &strong, true, true, None),
                None
            );
        });
    }

    #[test]
    fn uncaptioned_blocks_switch_still_gates_structural_veto() {
        with_understanding(understanding_for_test(true, 0.55, false, true, 0.7), || {
            let assessment = TurnAssessment::default();
            assert_eq!(
                unaddressed_silence_reason(true, true, &assessment, false, true, None),
                None,
                "switch off: leftover placeholders are not a structural veto"
            );
            let model_missing = TurnAssessment::from_parts(Some(0.4), Some(true), None, None);
            assert_eq!(
                unaddressed_silence_reason(true, false, &model_missing, false, true, None)
                    .map(|reason| reason.code),
                Some("context_missing"),
                "the model's own missing flag still silences when the switch is off"
            );
        });
        with_understanding(understanding_for_test(true, 0.55, true, true, 0.7), || {
            let assessment = TurnAssessment::default();
            assert_eq!(
                unaddressed_silence_reason(true, true, &assessment, false, true, None)
                    .map(|reason| reason.code),
                Some("context_missing"),
                "switch on: structural missing still gates when she did not say the context is fine"
            );
        });
    }

    #[test]
    fn model_flag_false_is_not_overridden_by_structural_placeholders() {
        with_understanding(understanding_for_test(true, 0.55, true, true, 0.7), || {
            let history = [UNVIEWED_IMAGE, "差一点"];
            assert!(context_looks_missing(&history));
            let model_said_not_missing = TurnAssessment::from_parts(
                Some(0.95),
                Some(false),
                Some("在解析那半句".to_owned()),
                Some(0.95),
            );
            assert_eq!(
                unaddressed_silence_reason(true, true, &model_said_not_missing, false, true, None),
                None,
                "model_flag=false is her judgment that she understood; #48 must not veto it"
            );
        });
    }

    #[test]
    fn uncaptioned_current_image_still_silences_when_the_model_does_not_claim_understanding() {
        with_understanding(understanding_for_test(true, 0.55, true, true, 0.7), || {
            let reason = unaddressed_silence_reason(
                true,
                true,
                &TurnAssessment::default(),
                false,
                true,
                None,
            )
            .expect("pending uncaptioned image in the turn being answered still gates");
            assert_eq!(reason.code, "context_missing");
        });
    }

    #[test]
    fn context_missing_replay_reason_includes_caption_look() {
        with_understanding(understanding_for_test(true, 0.55, true, true, 0.7), || {
            let conversation = ConversationId::new();
            let attachment = crate::vision::ImageAttachment {
                key: "image:gate".to_owned(),
                file: None,
                url: Some("data:image/png;base64,aaa".to_owned()),
            };
            remember_images(conversation, std::slice::from_ref(&attachment));
            mark_caption_look(conversation, "image:gate", CaptionLook::Pending);
            let pending = unaddressed_silence_reason(
                true,
                true,
                &TurnAssessment::default(),
                false,
                true,
                Some(conversation),
            )
            .expect("missing context");
            assert_eq!(pending.code, "context_missing");
            assert!(
                pending.detail.contains("caption=pending"),
                "{}",
                pending.detail
            );

            mark_caption_look(conversation, "image:gate", CaptionLook::Failed);
            assert_eq!(
                unaddressed_silence_reason(
                    true,
                    true,
                    &TurnAssessment::default(),
                    false,
                    true,
                    Some(conversation),
                ),
                None,
                "a terminally failed caption must not keep silencing later turns"
            );

            mark_caption_look(conversation, "image:gate", CaptionLook::Skipped);
            assert_eq!(
                unaddressed_silence_reason(
                    true,
                    true,
                    &TurnAssessment::default(),
                    false,
                    true,
                    Some(conversation),
                ),
                None,
                "a budget-skipped caption must not keep silencing later turns"
            );
        });
    }
}
