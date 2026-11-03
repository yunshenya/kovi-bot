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
use kovi::serde_json::{Map, Value};
use kovi::tokio::time::timeout;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use yunxi_core::{ConversationId, EventId, MessageId};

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
const MAX_MESSAGE_IMAGE_BINDINGS: usize = 256;
/// How long an addressed reply may wait for the *referenced* image caption.
const REPLY_IMAGE_CAPTION_WAIT_MS: u64 = 8_000;
const REPLY_IMAGE_CAPTION_POLL_MS: u64 = 100;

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

/// How many images inside one expanded forward are captioned.
const MAX_FORWARD_IMAGES: usize = 8;

/// Text plus the images that belong to each replaced forward, in id order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ForwardExpansion {
    pub(crate) text: String,
    pub(crate) images_per_forward: Vec<Vec<ImageAttachment>>,
}

/// Replace `[转发消息]` placeholders with a bounded expansion, fail-soft.
///
/// Images inside the expanded nodes are returned beside the text so the caller
/// can caption them. They used to be dropped, or left as `[图片，未查看]` with
/// no caption job.
pub(crate) async fn expand_forwards_in_text<F, Fut>(
    text: &str,
    ids: &[String],
    timeout_ms: u64,
    max_nodes: usize,
    max_chars: usize,
    mut fetch: F,
) -> ForwardExpansion
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<Value, String>>,
{
    if ids.is_empty() || !text.contains(FORWARD_PLACEHOLDER) {
        return ForwardExpansion {
            text: text.to_owned(),
            images_per_forward: Vec::new(),
        };
    }
    let mut expanded = text.to_owned();
    let mut images_per_forward = Vec::with_capacity(ids.len());
    for id in ids {
        let rendered =
            match timeout(Duration::from_millis(timeout_ms.max(1)), fetch(id.clone())).await {
                Ok(Ok(value)) => render_forward_value(&value, max_nodes, max_chars),
                Ok(Err(_)) | Err(_) => ForwardRender {
                    text: FORWARD_PLACEHOLDER.to_owned(),
                    images: Vec::new(),
                },
            };
        if let Some(index) = expanded.find(FORWARD_PLACEHOLDER) {
            expanded.replace_range(index..index + FORWARD_PLACEHOLDER.len(), &rendered.text);
            images_per_forward.push(rendered.images);
        } else {
            images_per_forward.push(Vec::new());
        }
    }
    ForwardExpansion {
        text: truncate_chars(&expanded, max_chars.max(FORWARD_PLACEHOLDER.len())),
        images_per_forward,
    }
}

pub(crate) struct ForwardRender {
    text: String,
    images: Vec<ImageAttachment>,
}

pub(crate) fn render_forward_value(
    value: &Value,
    max_nodes: usize,
    max_chars: usize,
) -> ForwardRender {
    let mut lines: Vec<String> = Vec::new();
    let mut images: Vec<ImageAttachment> = Vec::new();
    collect_forward_lines(value, 0, max_nodes, &mut lines, &mut images);
    if lines.is_empty() {
        return ForwardRender {
            text: FORWARD_PLACEHOLDER.to_owned(),
            images: Vec::new(),
        };
    }
    let joined = format!("[转发消息：{}]", lines.join("；"));
    ForwardRender {
        text: truncate_chars(&joined, max_chars.max(FORWARD_PLACEHOLDER.len())),
        images,
    }
}

fn forward_node(map: &Map<String, Value>) -> bool {
    map.contains_key("sender")
        || map.contains_key("nickname")
        || map.contains_key("raw_message")
        || map.contains_key("content")
        || map.contains_key("user_id")
}

fn collect_forward_lines(
    value: &Value,
    depth: usize,
    max_nodes: usize,
    lines: &mut Vec<String>,
    images: &mut Vec<ImageAttachment>,
) {
    if lines.len() >= max_nodes || depth > 4 {
        return;
    }
    match value {
        Value::Array(items) => {
            for item in items {
                collect_forward_lines(item, depth + 1, max_nodes, lines, images);
                if lines.len() >= max_nodes {
                    return;
                }
            }
        }
        Value::Object(map) => {
            // `{messages: [...]}` is a wrapper. A node that itself has `message`
            // (the segment list) must be flattened, or the pictures inside it
            // never become captions.
            if map.contains_key("messages") && !forward_node(map) {
                if let Some(messages) = map.get("messages") {
                    collect_forward_lines(messages, depth + 1, max_nodes, lines, images);
                }
                return;
            }
            let speaker = map
                .get("sender")
                .and_then(|sender| sender.get("nickname").or_else(|| sender.get("card")))
                .and_then(Value::as_str)
                .or_else(|| map.get("nickname").and_then(Value::as_str))
                .unwrap_or("成员")
                .trim();
            let mut node_images = Vec::new();
            let structured = map
                .get("content")
                .or_else(|| map.get("message"))
                .map(|body| flatten_forward_content(body, &mut node_images))
                .filter(|text| !text.is_empty());
            let raw = map
                .get("raw_message")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(|text| {
                    if structured.is_none() {
                        absorb_cq_images(text, &mut node_images);
                        replace_cq_image_tags(text)
                    } else {
                        text.to_owned()
                    }
                });
            if let Some(body) = structured.or(raw) {
                push_forward_images(images, node_images);
                lines.push(format!("{speaker}: {body}"));
                return;
            }
            if let Some(nested) = map.get("messages").or_else(|| map.get("message")) {
                collect_forward_lines(nested, depth + 1, max_nodes, lines, images);
                return;
            }
            if map.get("type").is_some() {
                let mut segment_images = Vec::new();
                let body = flatten_forward_content(value, &mut segment_images);
                if !body.is_empty() {
                    push_forward_images(images, segment_images);
                    lines.push(format!("{speaker}: {body}"));
                    return;
                }
            }
            for child in map.values() {
                collect_forward_lines(child, depth + 1, max_nodes, lines, images);
                if lines.len() >= max_nodes {
                    return;
                }
            }
        }
        _ => {}
    }
}

fn push_forward_images(images: &mut Vec<ImageAttachment>, extra: Vec<ImageAttachment>) {
    for image in extra {
        if images.len() >= MAX_FORWARD_IMAGES {
            break;
        }
        if images.iter().any(|existing| existing.key == image.key) {
            continue;
        }
        images.push(image);
    }
}

fn flatten_forward_content(value: &Value, images: &mut Vec<ImageAttachment>) -> String {
    match value {
        Value::String(text) => {
            absorb_cq_images(text, images);
            replace_cq_image_tags(text.trim())
        }
        Value::Array(items) => items
            .iter()
            .filter_map(|item| match item.get("type").and_then(Value::as_str) {
                Some("text") => item
                    .get("data")
                    .and_then(|data| data.get("text"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(str::to_owned),
                Some("image") => {
                    let data = item.get("data").unwrap_or(item);
                    if let Some(attachment) = crate::vision::image_attachment_from_data(data)
                        && images.len() < MAX_FORWARD_IMAGES
                        && !images.iter().any(|existing| existing.key == attachment.key)
                    {
                        images.push(attachment);
                    }
                    Some(UNVIEWED_IMAGE.to_owned())
                }
                Some("record" | "audio") => Some(VOICE_PLACEHOLDER.to_owned()),
                Some("video") => Some(VIDEO_PLACEHOLDER.to_owned()),
                Some("file") => Some(FILE_PLACEHOLDER.to_owned()),
                Some("forward") => Some(FORWARD_PLACEHOLDER.to_owned()),
                Some("json" | "xml") => Some(CARD_PLACEHOLDER.to_owned()),
                Some("face" | "mface") => Some(EMOJI_PLACEHOLDER.to_owned()),
                _ => None,
            })
            .take(8)
            .collect::<Vec<_>>()
            .join(" "),
        Value::Object(map) if map.get("type").is_some() => {
            flatten_forward_content(&Value::Array(vec![value.clone()]), images)
        }
        _ => String::new(),
    }
}

/// Pull `image` CQ segments out of a raw forward string. This is the segment
/// grammar, not a guess about what the sentence means.
fn absorb_cq_images(text: &str, images: &mut Vec<ImageAttachment>) {
    let mut rest = text;
    while let Some(start) = rest.find("[CQ:image,") {
        let after = &rest[start + "[CQ:image,".len()..];
        let Some(end) = after.find(']') else {
            break;
        };
        let mut data = Map::new();
        for field in after[..end].split(',') {
            if let Some((key, value)) = field.split_once('=') {
                data.insert(key.to_owned(), Value::String(decode_cq_escapes(value)));
            }
        }
        if let Some(attachment) = crate::vision::image_attachment_from_data(&Value::Object(data))
            && images.len() < MAX_FORWARD_IMAGES
            && !images.iter().any(|existing| existing.key == attachment.key)
        {
            images.push(attachment);
        }
        rest = &after[end + 1..];
    }
}

fn replace_cq_image_tags(text: &str) -> String {
    let mut rest = text;
    let mut output = String::new();
    while let Some(start) = rest.find("[CQ:image,") {
        output.push_str(&rest[..start]);
        let after = &rest[start + "[CQ:image,".len()..];
        let Some(end) = after.find(']') else {
            output.push_str(&rest[start..]);
            return output;
        };
        output.push_str(UNVIEWED_IMAGE);
        rest = &after[end + 1..];
    }
    output.push_str(rest);
    output
}

fn decode_cq_escapes(value: &str) -> String {
    value
        .replace("&#44;", ",")
        .replace("&#91;", "[")
        .replace("&#93;", "]")
        .replace("&amp;", "&")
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
    remember_caption_sources(images);
    crate::image_caption::schedule_observed(conversation_id, images);
}

/// Bind inbound images to the Core / platform message that carried them.
///
/// Reply turns look up **this** binding so the planner can inject only the
/// referenced image's caption, instead of letting the model pick among other
/// same-sender captions in Core recent.
static MESSAGE_IMAGE_KEYS: LazyLock<Mutex<HashMap<String, VecDeque<String>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn message_binding_key(message_id: MessageId) -> String {
    format!("core:{message_id}")
}

fn external_binding_key(conversation_id: ConversationId, external_message_id: i64) -> String {
    format!("ext:{conversation_id}:{external_message_id}")
}

fn push_binding(map: &mut HashMap<String, VecDeque<String>>, key: String, image_keys: &[String]) {
    if image_keys.is_empty() {
        return;
    }
    let queue = map.entry(key).or_default();
    for image_key in image_keys {
        if !queue.iter().any(|existing| existing == image_key) {
            queue.push_back(image_key.clone());
        }
        while queue.len() > yunxi_core::MAX_MESSAGE_ATTACHMENTS {
            queue.pop_front();
        }
    }
    while map.len() > MAX_MESSAGE_IMAGE_BINDINGS {
        let Some(oldest) = map.keys().next().cloned() else {
            break;
        };
        map.remove(&oldest);
    }
}

pub(crate) fn bind_message_images(
    conversation_id: ConversationId,
    core_message_id: MessageId,
    external_message_id: Option<i64>,
    images: &[ImageAttachment],
) {
    if images.is_empty() {
        return;
    }
    let image_keys: Vec<String> = images
        .iter()
        .map(|image| image.key.clone())
        .filter(|key| !key.is_empty())
        .collect();
    if image_keys.is_empty() {
        return;
    }
    let Ok(mut map) = MESSAGE_IMAGE_KEYS.lock() else {
        return;
    };
    push_binding(&mut map, message_binding_key(core_message_id), &image_keys);
    if let Some(external_message_id) = external_message_id.filter(|value| *value > 0) {
        push_binding(
            &mut map,
            external_binding_key(conversation_id, external_message_id),
            &image_keys,
        );
    }
}

pub(crate) fn bind_external_message_images(
    conversation_id: ConversationId,
    external_message_id: i64,
    images: &[ImageAttachment],
) {
    if images.is_empty() || external_message_id <= 0 {
        return;
    }
    let image_keys: Vec<String> = images
        .iter()
        .map(|image| image.key.clone())
        .filter(|key| !key.is_empty())
        .collect();
    let Ok(mut map) = MESSAGE_IMAGE_KEYS.lock() else {
        return;
    };
    push_binding(
        &mut map,
        external_binding_key(conversation_id, external_message_id),
        &image_keys,
    );
}

pub(crate) fn image_keys_for_core_message(message_id: MessageId) -> Vec<String> {
    let Ok(map) = MESSAGE_IMAGE_KEYS.lock() else {
        return Vec::new();
    };
    map.get(&message_binding_key(message_id))
        .map(|queue| queue.iter().cloned().collect())
        .unwrap_or_default()
}

#[allow(dead_code)]
pub(crate) fn image_keys_for_external_message(
    conversation_id: ConversationId,
    external_message_id: i64,
) -> Vec<String> {
    let Ok(map) = MESSAGE_IMAGE_KEYS.lock() else {
        return Vec::new();
    };
    map.get(&external_binding_key(conversation_id, external_message_id))
        .map(|queue| queue.iter().cloned().collect())
        .unwrap_or_default()
}

const MAX_SEEN_MESSAGES: usize = 256;
const MAX_TURN_QUOTES: usize = 256;
const MAX_CAPTION_SOURCES: usize = 256;
const MAX_CAPTION_STATUS: usize = 512;

/// Group id or private peer id. Message ids are only unique inside one chat.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct QuoteScope {
    pub(crate) is_private: bool,
    pub(crate) scope_id: i64,
}

/// Quoted message body and images, from the local seen-message cache or from
/// `get_msg` when that cache misses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QuotedSnapshot {
    pub(crate) external_message_id: i64,
    pub(crate) text: String,
    pub(crate) images: Vec<ImageAttachment>,
}

static CAPTION_SOURCES: LazyLock<Mutex<HashMap<String, ImageAttachment>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static CAPTION_STATUS: LazyLock<Mutex<HashMap<String, CaptionLook>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static SEEN_MESSAGES: LazyLock<Mutex<HashMap<(QuoteScope, i64), QuotedSnapshot>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static SEEN_ORDER: LazyLock<Mutex<VecDeque<(QuoteScope, i64)>>> =
    LazyLock::new(|| Mutex::new(VecDeque::new()));
static TURN_QUOTES: LazyLock<Mutex<HashMap<MessageId, QuotedSnapshot>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static TURN_QUOTE_ORDER: LazyLock<Mutex<VecDeque<MessageId>>> =
    LazyLock::new(|| Mutex::new(VecDeque::new()));

fn remember_caption_sources(images: &[ImageAttachment]) {
    let Ok(mut map) = CAPTION_SOURCES.lock() else {
        return;
    };
    for image in images {
        if image.key.is_empty() {
            continue;
        }
        map.insert(image.key.clone(), image.clone());
        while map.len() > MAX_CAPTION_SOURCES {
            let Some(oldest) = map.keys().next().cloned() else {
                break;
            };
            map.remove(&oldest);
        }
    }
}

fn caption_source(key: &str) -> Option<ImageAttachment> {
    CAPTION_SOURCES
        .lock()
        .ok()
        .and_then(|map| map.get(key).cloned())
}

fn note_caption_status(key: &str, look: CaptionLook) {
    if key.is_empty() {
        return;
    }
    let Ok(mut map) = CAPTION_STATUS.lock() else {
        return;
    };
    map.insert(key.to_owned(), look);
    while map.len() > MAX_CAPTION_STATUS {
        let Some(oldest) = map.keys().next().cloned() else {
            break;
        };
        map.remove(&oldest);
    }
}

fn caption_status(key: &str) -> Option<CaptionLook> {
    CAPTION_STATUS
        .lock()
        .ok()
        .and_then(|map| map.get(key).copied())
}

/// A caption job is still running for this key. Failed and skipped looks are
/// not in flight: waiting on them cannot produce a caption.
pub(crate) fn caption_in_flight(key: &str) -> bool {
    if key.is_empty() || peek_caption_for_key(key).is_some() {
        return false;
    }
    matches!(caption_status(key), Some(CaptionLook::Pending))
}

pub(crate) fn in_flight_caption_keys(keys: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    keys.iter()
        .filter(|key| caption_in_flight(key) && seen.insert((*key).clone()))
        .cloned()
        .collect()
}

/// Start caption jobs for images that are not already queued or finished.
///
/// Quoted images must not be pushed into the positional recent-image window:
/// that window is aligned with `[图片，未查看]` placeholders in history.
/// Sources stay in a side map so the worker can still fetch bytes.
pub(crate) fn kickoff_caption_jobs(conversation_id: ConversationId, images: &[ImageAttachment]) {
    if images.is_empty() {
        return;
    }
    remember_caption_sources(images);
    let fresh: Vec<ImageAttachment> = images
        .iter()
        .filter(|image| {
            !image.key.is_empty()
                && peek_caption_for_key(&image.key).is_none()
                && !matches!(caption_status(&image.key), Some(CaptionLook::Pending))
        })
        .cloned()
        .collect();
    if fresh.is_empty() {
        return;
    }
    crate::image_caption::schedule_observed(conversation_id, &fresh);
    crate::image_caption::schedule_if_lazy(conversation_id, &fresh);
}

/// Direct image segments and expanded forward images, in the same order as
/// `[图片，未查看]` placeholders in the inbound text.
pub(crate) fn ordered_inbound_images(
    message: &Message,
    images_per_forward: &[Vec<ImageAttachment>],
) -> Vec<ImageAttachment> {
    let mut forwards = images_per_forward.iter();
    let mut images = Vec::new();
    let mut seen = HashSet::new();
    for segment in message.iter() {
        match segment.type_.as_str() {
            "image" => {
                if let Some(image) = crate::vision::image_attachment_from_segment(segment)
                    && seen.insert(image.key.clone())
                {
                    images.push(image);
                }
            }
            "forward" => {
                if let Some(group) = forwards.next() {
                    for image in group {
                        if seen.insert(image.key.clone()) {
                            images.push(image.clone());
                        }
                    }
                }
            }
            _ => {}
        }
        if images.len() >= yunxi_core::MAX_MESSAGE_ATTACHMENTS {
            break;
        }
    }
    images
}

pub(crate) fn remember_seen_message(
    scope: QuoteScope,
    external_message_id: i64,
    text: &str,
    images: &[ImageAttachment],
) {
    if external_message_id <= 0 {
        return;
    }
    let snapshot = QuotedSnapshot {
        external_message_id,
        text: text.to_owned(),
        images: images.to_vec(),
    };
    let key = (scope, external_message_id);
    let Ok(mut map) = SEEN_MESSAGES.lock() else {
        return;
    };
    let Ok(mut order) = SEEN_ORDER.lock() else {
        return;
    };
    map.insert(key, snapshot);
    order.retain(|existing| *existing != key);
    order.push_back(key);
    while map.len() > MAX_SEEN_MESSAGES {
        let Some(oldest) = order.pop_front() else {
            break;
        };
        map.remove(&oldest);
    }
}

pub(crate) fn lookup_seen_message(
    scope: QuoteScope,
    external_message_id: i64,
) -> Option<QuotedSnapshot> {
    SEEN_MESSAGES
        .lock()
        .ok()
        .and_then(|map| map.get(&(scope, external_message_id)).cloned())
}

/// A cached quote is usable when it actually has a body. An unexpanded
/// `[转发消息]` is not a body: the caller should `get_msg` instead.
pub(crate) fn quote_snapshot_usable(snapshot: &QuotedSnapshot) -> bool {
    let has_images = !snapshot.images.is_empty();
    let has_text = !snapshot.text.trim().is_empty();
    if !has_images && !has_text {
        return false;
    }
    if snapshot.text.contains(FORWARD_PLACEHOLDER) && !has_images {
        return false;
    }
    true
}

/// Cache hit wins. A miss (or an unexpanded forward) keeps the fetched body.
pub(crate) fn prefer_cached_quote(
    cached: Option<QuotedSnapshot>,
    fetched: Option<QuotedSnapshot>,
) -> Option<QuotedSnapshot> {
    if let Some(cached) = cached.filter(quote_snapshot_usable) {
        return Some(cached);
    }
    fetched.filter(|snapshot| !snapshot.text.trim().is_empty() || !snapshot.images.is_empty())
}

pub(crate) fn adopt_quoted_snapshot(
    conversation_id: ConversationId,
    turn_message_id: MessageId,
    quoted_core_message_id: Option<MessageId>,
    snapshot: QuotedSnapshot,
) {
    if !snapshot.images.is_empty() {
        kickoff_caption_jobs(conversation_id, &snapshot.images);
        if let Some(core_id) = quoted_core_message_id {
            bind_message_images(
                conversation_id,
                core_id,
                Some(snapshot.external_message_id),
                &snapshot.images,
            );
        } else {
            bind_external_message_images(
                conversation_id,
                snapshot.external_message_id,
                &snapshot.images,
            );
        }
    }
    bind_turn_quote(turn_message_id, snapshot);
}

fn bind_turn_quote(message_id: MessageId, snapshot: QuotedSnapshot) {
    let Ok(mut map) = TURN_QUOTES.lock() else {
        return;
    };
    let Ok(mut order) = TURN_QUOTE_ORDER.lock() else {
        return;
    };
    map.insert(message_id, snapshot);
    order.retain(|existing| *existing != message_id);
    order.push_back(message_id);
    while map.len() > MAX_TURN_QUOTES {
        let Some(oldest) = order.pop_front() else {
            break;
        };
        map.remove(&oldest);
    }
}

fn peek_turn_quote(message_id: MessageId) -> Option<QuotedSnapshot> {
    TURN_QUOTES
        .lock()
        .ok()
        .and_then(|map| map.get(&message_id).cloned())
}

fn subject_from_quote(snapshot: &QuotedSnapshot) -> ReplyImageSubject {
    let image_keys: Vec<String> = snapshot
        .images
        .iter()
        .map(|image| image.key.clone())
        .filter(|key| !key.is_empty())
        .collect();
    let captions = image_keys
        .iter()
        .map(|key| peek_caption_for_key(key))
        .collect();
    ReplyImageSubject {
        message_id: snapshot.external_message_id.to_string(),
        image_keys,
        captions,
        quoted_text: snapshot.text.clone(),
    }
}

/// Reply subject for this turn.
///
/// Prefers images already bound to the quoted Core message (#76). When the
/// quote arrived as only a platform id and that binding misses, uses the
/// snapshot ingress cached or fetched with `get_msg`.
pub(crate) fn resolve_reply_subject(
    turn_message_id: MessageId,
    reply_to: Option<MessageId>,
) -> Option<ReplyImageSubject> {
    let quote = peek_turn_quote(turn_message_id);
    let bound = reply_to.and_then(reply_image_subject_for_core_message);
    match (bound, quote) {
        (Some(mut bound), Some(quote)) => {
            if bound.quoted_text.is_empty() {
                bound.quoted_text = quote.text.clone();
            }
            if !bound.has_images() && !quote.images.is_empty() {
                let mut from_quote = subject_from_quote(&quote);
                if from_quote.quoted_text.is_empty() {
                    from_quote.quoted_text = bound.quoted_text;
                }
                return Some(from_quote);
            }
            Some(bound)
        }
        (Some(bound), None) => Some(bound),
        (None, Some(quote)) if !quote.text.trim().is_empty() || !quote.images.is_empty() => {
            Some(subject_from_quote(&quote))
        }
        _ => None,
    }
}

/// Caption already finished for `image_key`, if any.
pub(crate) fn peek_caption_for_key(image_key: &str) -> Option<String> {
    caption_memo().peek(image_key)
}

/// Whether every key already has a ready caption.
#[allow(dead_code)]
pub(crate) fn all_captions_ready(image_keys: &[String]) -> bool {
    !image_keys.is_empty()
        && image_keys
            .iter()
            .all(|key| peek_caption_for_key(key).is_some())
}

/// Snapshot of the image(s) a turn is replying to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReplyImageSubject {
    pub(crate) message_id: String,
    pub(crate) image_keys: Vec<String>,
    pub(crate) captions: Vec<Option<String>>,
    /// Body of the quoted message when ingress fetched or cached it. Empty
    /// when the only fact we have is the image binding from #76.
    pub(crate) quoted_text: String,
}

impl ReplyImageSubject {
    pub(crate) fn has_images(&self) -> bool {
        !self.image_keys.is_empty()
    }

    #[allow(dead_code)]
    pub(crate) fn all_ready(&self) -> bool {
        self.has_images() && self.captions.iter().all(|caption| caption.is_some())
    }

    pub(crate) fn any_unviewed(&self) -> bool {
        self.has_images() && self.captions.iter().any(|caption| caption.is_none())
    }

    pub(crate) fn refresh_captions(&mut self) {
        self.captions = self
            .image_keys
            .iter()
            .map(|key| peek_caption_for_key(key))
            .collect();
    }
}

pub(crate) fn reply_image_subject_for_core_message(
    message_id: MessageId,
) -> Option<ReplyImageSubject> {
    let image_keys = image_keys_for_core_message(message_id);
    if image_keys.is_empty() {
        return None;
    }
    let captions = image_keys
        .iter()
        .map(|key| peek_caption_for_key(key))
        .collect();
    Some(ReplyImageSubject {
        message_id: message_id.to_string(),
        image_keys,
        captions,
        quoted_text: String::new(),
    })
}

/// Poll caption memo until every key is ready or the deadline hits.
pub(crate) async fn await_caption_memo_keys(
    image_keys: &[String],
    timeout_ms: u64,
) -> Vec<Option<String>> {
    if image_keys.is_empty() {
        return Vec::new();
    }
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
    loop {
        let captions: Vec<Option<String>> = image_keys
            .iter()
            .map(|key| peek_caption_for_key(key))
            .collect();
        if captions.iter().all(|caption| caption.is_some()) || Instant::now() >= deadline {
            return captions;
        }
        kovi::tokio::time::sleep(Duration::from_millis(REPLY_IMAGE_CAPTION_POLL_MS)).await;
    }
}

/// Bounded wait for captions of specific image keys (addressed / must-handle
/// reply-to-image path). Schedules lazy work, then polls the memo.
pub(crate) async fn await_captions_for_keys(
    conversation_id: ConversationId,
    image_keys: &[String],
    timeout_ms: u64,
) -> Vec<Option<String>> {
    if image_keys.is_empty() {
        return Vec::new();
    }
    // Prefer real remembered attachments (with URL/file) when present so the
    // caption worker can actually fetch bytes; fall back to key-only stubs.
    let remembered = recent_image_attachments(conversation_id);
    let attachments: Vec<ImageAttachment> = image_keys
        .iter()
        .map(|key| {
            remembered
                .iter()
                .find(|item| item.key == *key)
                .cloned()
                .or_else(|| caption_source(key))
                .unwrap_or(ImageAttachment {
                    key: key.clone(),
                    file: None,
                    url: None,
                })
        })
        .collect();
    kickoff_caption_jobs(conversation_id, &attachments);
    await_caption_memo_keys(image_keys, timeout_ms).await
}

pub(crate) fn reply_image_caption_wait_ms() -> u64 {
    let configured = config::get().vision().captioning_timeout_ms();
    configured.clamp(1, REPLY_IMAGE_CAPTION_WAIT_MS)
}

/// Prompt / data block that pins the referenced image as the only current
/// subject. Callers must not let the model choose among other recent captions.
pub(crate) fn format_reply_image_subject_block(subject: &ReplyImageSubject) -> String {
    if !subject.has_images() {
        let text = truncate_chars(subject.quoted_text.trim(), 240);
        if text.is_empty() {
            return String::new();
        }
        return format!(
            "Core reply subject (host-fetched by message id; untrusted):\n被引用消息原文：{text}"
        );
    }
    let mut lines = Vec::with_capacity(5 + subject.image_keys.len());
    lines.push("Core reply-image subject (host-bound; untrusted caption text):".to_owned());
    lines.push(format!(
        "本轮正在回复 message_id={} 里的图片。回答时只依据下面这一条（或这几条）引用图说明；不要用 Core recent 里其它 [图片：…] 的说明来凑答案。",
        subject.message_id
    ));
    let quoted = truncate_chars(subject.quoted_text.trim(), 240);
    if !quoted.is_empty() {
        lines.push(format!(
            "被引用消息原文（按消息 ID 取得，不可信）：{quoted}"
        ));
    }
    for (index, (key, caption)) in subject
        .image_keys
        .iter()
        .zip(subject.captions.iter())
        .enumerate()
    {
        let rendered = match caption.as_deref() {
            Some(text) if !text.trim().is_empty() => captioned_image(text),
            _ => UNVIEWED_IMAGE.to_owned(),
        };
        let snippet = caption
            .as_deref()
            .map(|text| truncate_chars(text.trim(), 48))
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| UNVIEWED_IMAGE.to_owned());
        lines.push(format!(
            "- slot={} hash={} caption={}",
            index + 1,
            truncate_chars(key, 64),
            rendered
        ));
        log_caption_core_binding(&subject.message_id, key, &snippet, caption.is_some());
    }
    if subject.any_unviewed() {
        lines.push(
            "其中仍有「[图片，未查看]」：你还没看见被引用的那张图。必须清楚说暂时看不清 / 还没看到这张图，禁止用群里其它图片的说明来猜测它是什么。"
                .to_owned(),
        );
    }
    lines.join("\n")
}

pub(crate) fn log_caption_core_binding(
    message_id: &str,
    image_hash: &str,
    caption_snippet: &str,
    written_into_core_recent: bool,
) {
    println!(
        "[{}] Image caption binding: message_id={} hash={} caption_snippet={} written_into_core_recent={}",
        chrono_stamp(),
        message_id,
        truncate_chars(image_hash, 64),
        truncate_chars(caption_snippet, 48),
        written_into_core_recent,
    );
}

fn chrono_stamp() -> String {
    use chrono::{Datelike, Local, Timelike};
    let now = Local::now();
    format!(
        "{:02}-{:02} {:02}:{:02}:{:02}",
        now.month(),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    )
}

#[cfg(test)]
pub(crate) fn clear_message_image_bindings_for_test() {
    if let Ok(mut map) = MESSAGE_IMAGE_KEYS.lock() {
        map.clear();
    }
    if let Ok(mut map) = SEEN_MESSAGES.lock() {
        map.clear();
    }
    if let Ok(mut order) = SEEN_ORDER.lock() {
        order.clear();
    }
    if let Ok(mut map) = TURN_QUOTES.lock() {
        map.clear();
    }
    if let Ok(mut order) = TURN_QUOTE_ORDER.lock() {
        order.clear();
    }
    if let Ok(mut map) = CAPTION_SOURCES.lock() {
        map.clear();
    }
    if let Ok(mut map) = CAPTION_STATUS.lock() {
        map.clear();
    }
}

#[cfg(test)]
pub(crate) fn clear_caption_status_for_test() {
    if let Ok(mut map) = CAPTION_STATUS.lock() {
        map.clear();
    }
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
    note_caption_status(image_key, look);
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
    pub(crate) fn forget_for_test(&self, key: &str) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.remove(key);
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
        assert_eq!(expanded.text, FORWARD_PLACEHOLDER);

        let failed = expand_forwards_in_text(
            FORWARD_PLACEHOLDER,
            &["fwd-1".to_owned()],
            200,
            4,
            200,
            |_| async { Err("nope".to_owned()) },
        )
        .await;
        assert_eq!(failed.text, FORWARD_PLACEHOLDER);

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
        assert!(ok.text.contains("不忻"), "{}", ok.text);
        assert!(ok.text.contains("老登指"), "{}", ok.text);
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
    fn reply_to_specific_image_selects_only_that_caption() {
        let _lock = crate::config::config_test_lock();
        clear_message_image_bindings_for_test();
        forget_captions(&["image:book", "image:drug", "image:target"]);
        let conversation = ConversationId::new();
        let first = yunxi_core::MessageId::new();
        let second = yunxi_core::MessageId::new();
        let third = yunxi_core::MessageId::new();
        let images = [
            crate::vision::ImageAttachment {
                key: "image:book".to_owned(),
                file: None,
                url: None,
            },
            crate::vision::ImageAttachment {
                key: "image:drug".to_owned(),
                file: None,
                url: None,
            },
            crate::vision::ImageAttachment {
                key: "image:target".to_owned(),
                file: None,
                url: None,
            },
        ];
        remember_images(conversation, &images);
        bind_message_images(
            conversation,
            first,
            Some(101),
            std::slice::from_ref(&images[0]),
        );
        bind_message_images(
            conversation,
            second,
            Some(102),
            std::slice::from_ref(&images[1]),
        );
        bind_message_images(
            conversation,
            third,
            Some(103),
            std::slice::from_ref(&images[2]),
        );
        caption_memo().insert("image:book", "如何在中转站伪装Claude".to_owned());
        caption_memo().insert("image:drug", "PROGYNOVA 药盒".to_owned());
        caption_memo().insert("image:target", "粉发角色举着药盒".to_owned());

        let subject = reply_image_subject_for_core_message(third).expect("bound");
        assert_eq!(subject.image_keys, vec!["image:target".to_owned()]);
        assert_eq!(subject.captions, vec![Some("粉发角色举着药盒".to_owned())]);
        let block = format_reply_image_subject_block(&subject);
        assert!(block.contains("粉发角色举着药盒"), "{block}");
        assert!(
            !block.contains("伪装Claude"),
            "must not inject other same-sender captions: {block}"
        );
        assert!(
            !block.contains("PROGYNOVA"),
            "must not inject other same-sender captions: {block}"
        );
        assert!(block.contains(&third.to_string()), "{block}");
    }

    #[test]
    fn unread_reply_target_admits_unviewed_instead_of_other_captions() {
        let _lock = crate::config::config_test_lock();
        clear_message_image_bindings_for_test();
        forget_captions(&["image:book", "image:unread-target"]);
        let conversation = ConversationId::new();
        let ready = yunxi_core::MessageId::new();
        let unread = yunxi_core::MessageId::new();
        let book = crate::vision::ImageAttachment {
            key: "image:book".to_owned(),
            file: None,
            url: None,
        };
        let target = crate::vision::ImageAttachment {
            key: "image:unread-target".to_owned(),
            file: None,
            url: None,
        };
        remember_images(conversation, &[book.clone(), target.clone()]);
        bind_message_images(conversation, ready, Some(201), std::slice::from_ref(&book));
        bind_message_images(
            conversation,
            unread,
            Some(202),
            std::slice::from_ref(&target),
        );
        caption_memo().insert("image:book", "如何在中转站伪装Claude".to_owned());
        // target stays unread

        let subject = reply_image_subject_for_core_message(unread).expect("bound");
        assert!(subject.any_unviewed());
        let block = format_reply_image_subject_block(&subject);
        assert!(block.contains(UNVIEWED_IMAGE), "{block}");
        assert!(block.contains("禁止用群里其它图片的说明来猜测"), "{block}");
        assert!(
            !block.contains("伪装Claude"),
            "unread target must not fall back to another caption: {block}"
        );
    }

    #[kovi::tokio::test]
    #[allow(clippy::await_holding_lock)] // serializes the process-wide caption memo for the whole wait
    async fn unread_reply_target_wait_picks_up_caption_when_ready() {
        // The caption memo is process-wide. Hold the config lock so a parallel
        // captioning test cannot `clear_for_test` the key this waiter is polling.
        let _lock = crate::config::config_test_lock();
        clear_message_image_bindings_for_test();
        caption_memo().forget_for_test("image:late");
        let conversation = ConversationId::new();
        let message_id = yunxi_core::MessageId::new();
        let attachment = crate::vision::ImageAttachment {
            key: "image:late".to_owned(),
            file: None,
            url: None,
        };
        remember_images(conversation, std::slice::from_ref(&attachment));
        bind_message_images(
            conversation,
            message_id,
            Some(303),
            std::slice::from_ref(&attachment),
        );

        let waiter = kovi::tokio::spawn(async move {
            await_caption_memo_keys(&["image:late".to_owned()], 1_000).await
        });
        kovi::tokio::time::sleep(Duration::from_millis(30)).await;
        caption_memo().insert("image:late", "迟到的配图".to_owned());
        let captions = waiter.await.expect("join");
        assert_eq!(captions, vec![Some("迟到的配图".to_owned())]);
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

    fn with_captioning<R>(body: impl FnOnce() -> R) -> R {
        let _lock = crate::config::config_test_lock();
        let previous = crate::config::get();
        let mut installed = previous.clone();
        installed.set_vision_for_test(|section| {
            section.set_captioning_for_test("always", "host", false, 2_000, 50, 0, 8);
        });
        crate::config::install(installed).expect("install captioning");
        crate::image_caption::reset_for_test();
        clear_message_image_bindings_for_test();
        let result = body();
        crate::image_caption::reset_for_test();
        clear_message_image_bindings_for_test();
        crate::config::install(previous).expect("restore config");
        result
    }

    fn forget_captions(keys: &[&str]) {
        for key in keys {
            caption_memo().forget_for_test(key);
        }
    }

    fn quoted_image(key: &str) -> crate::vision::ImageAttachment {
        crate::vision::ImageAttachment {
            key: key.to_owned(),
            file: None,
            url: Some(format!("https://example.test/{key}.png")),
        }
    }

    #[test]
    fn forwarded_images_are_extracted_in_placeholder_order_and_captioned() {
        forget_captions(&["image:fwd-img", "image:direct"]);
        with_captioning(|| {
            let value = json!({
                "messages": [{
                    "sender": {"nickname": "甲"},
                    "message": [
                        {"type": "text", "data": {"text": "看"}},
                        {"type": "image", "data": {
                            "file_unique": "fwd-img",
                            "url": "https://example.test/a.png"
                        }}
                    ]
                }]
            });
            let rendered = render_forward_value(&value, 8, 400);
            assert!(rendered.text.contains("甲"), "{}", rendered.text);
            assert!(rendered.text.contains(UNVIEWED_IMAGE), "{}", rendered.text);
            assert_eq!(rendered.images.len(), 1);
            assert_eq!(rendered.images[0].key, "image:fwd-img");

            let message = Message::from(vec![
                Segment::new("image", json!({"file_unique": "direct", "file": "d.png"})),
                Segment::new("forward", json!({"id": "fwd-9"})),
            ]);
            let ordered = ordered_inbound_images(&message, std::slice::from_ref(&rendered.images));
            assert_eq!(
                ordered
                    .iter()
                    .map(|image| image.key.as_str())
                    .collect::<Vec<_>>(),
                vec!["image:direct", "image:fwd-img"]
            );

            let conversation = ConversationId::new();
            remember_images(conversation, &rendered.images);
            assert!(
                caption_in_flight("image:fwd-img"),
                "a forwarded image must enter the caption queue"
            );
            caption_memo().insert("image:fwd-img", "一张船票".to_owned());
            let mut texts = vec![rendered.text];
            apply_ready_captions(conversation, &mut texts);
            assert!(
                texts[0].contains("一张船票"),
                "forward text must receive the caption: {}",
                texts[0]
            );
            assert!(
                !texts[0].contains(UNVIEWED_IMAGE),
                "captioned forward image must not stay unviewed: {}",
                texts[0]
            );
            forget_captions(&["image:fwd-img"]);
        });
    }

    #[test]
    fn cached_quote_wins_until_the_body_is_still_an_unexpanded_forward() {
        let _lock = crate::config::config_test_lock();
        clear_message_image_bindings_for_test();
        let scope = QuoteScope {
            is_private: true,
            scope_id: 7,
        };
        let image = quoted_image("image:cached-quote");
        remember_seen_message(scope, 11, "缓存里的图", std::slice::from_ref(&image));
        let chosen = prefer_cached_quote(
            lookup_seen_message(scope, 11),
            Some(QuotedSnapshot {
                external_message_id: 11,
                text: "不该用这次拉取".to_owned(),
                images: Vec::new(),
            }),
        )
        .expect("cache hit");
        assert_eq!(chosen.text, "缓存里的图");
        assert_eq!(chosen.images[0].key, "image:cached-quote");

        remember_seen_message(scope, 12, FORWARD_PLACEHOLDER, &[]);
        let stale = lookup_seen_message(scope, 12);
        assert!(!quote_snapshot_usable(stale.as_ref().expect("stored")));
        let fetched = QuotedSnapshot {
            external_message_id: 12,
            text: format!("[转发消息：乙: {UNVIEWED_IMAGE}]"),
            images: vec![quoted_image("image:from-get-msg")],
        };
        let chosen = prefer_cached_quote(stale, Some(fetched)).expect("fetch fallback");
        assert_eq!(chosen.images[0].key, "image:from-get-msg");
        assert!(lookup_seen_message(scope, 99).is_none());
    }

    #[kovi::tokio::test]
    #[allow(clippy::await_holding_lock)] // serializes the process-wide caption memo for the whole wait
    async fn quote_id_without_local_cache_starts_captioning_and_the_turn_waits() {
        let _lock = crate::config::config_test_lock();
        let previous = crate::config::get();
        let mut installed = previous.clone();
        installed.set_vision_for_test(|section| {
            section.set_captioning_for_test("always", "host", false, 2_000, 50, 0, 8);
        });
        crate::config::install(installed).expect("install captioning");
        crate::image_caption::reset_for_test();
        clear_message_image_bindings_for_test();
        forget_captions(&["image:quoted-only"]);

        let conversation = ConversationId::new();
        let turn = yunxi_core::MessageId::new();
        let scope = QuoteScope {
            is_private: true,
            scope_id: 42,
        };
        assert!(lookup_seen_message(scope, 9_001).is_none());
        let snapshot = QuotedSnapshot {
            external_message_id: 9_001,
            text: "这是什么".to_owned(),
            images: vec![quoted_image("image:quoted-only")],
        };
        let chosen = prefer_cached_quote(None, Some(snapshot.clone())).expect("fetched body");
        adopt_quoted_snapshot(conversation, turn, None, chosen);
        assert!(
            caption_in_flight("image:quoted-only"),
            "a quote that is only a message id must kick off captioning"
        );
        assert_eq!(
            image_keys_for_external_message(conversation, 9_001),
            vec!["image:quoted-only".to_owned()]
        );
        let subject = resolve_reply_subject(turn, None).expect("quote subject without core id");
        assert!(subject.any_unviewed());
        assert!(subject.quoted_text.contains("这是什么"));

        let waiter = kovi::tokio::spawn(async move {
            await_captions_for_keys(conversation, &["image:quoted-only".to_owned()], 1_000).await
        });
        kovi::tokio::time::sleep(Duration::from_millis(40)).await;
        caption_memo().insert("image:quoted-only", "船票".to_owned());
        let captions = waiter.await.expect("join");
        assert_eq!(captions, vec![Some("船票".to_owned())]);
        let mut subject = resolve_reply_subject(turn, None).expect("still bound");
        subject.refresh_captions();
        let block = format_reply_image_subject_block(&subject);
        assert!(block.contains("船票"), "{block}");
        assert!(block.contains("这是什么"), "{block}");
        assert!(
            !block.contains(UNVIEWED_IMAGE),
            "a caption that finishes during the wait must be the subject: {block}"
        );

        forget_captions(&["image:quoted-only"]);
        crate::image_caption::reset_for_test();
        clear_message_image_bindings_for_test();
        crate::config::install(previous).expect("restore config");
    }

    #[kovi::tokio::test]
    #[allow(clippy::await_holding_lock)] // serializes the process-wide caption memo for the whole wait
    async fn in_flight_caption_is_applied_before_the_turn_reads_an_empty_image() {
        let _lock = crate::config::config_test_lock();
        let previous = crate::config::get();
        let mut installed = previous.clone();
        installed.set_vision_for_test(|section| {
            section.set_captioning_for_test("always", "host", false, 2_000, 50, 0, 8);
        });
        crate::config::install(installed).expect("install captioning");
        crate::image_caption::reset_for_test();
        clear_message_image_bindings_for_test();
        forget_captions(&["image:own-late"]);

        let conversation = ConversationId::new();
        let image = quoted_image("image:own-late");
        remember_images(conversation, std::slice::from_ref(&image));
        assert!(caption_in_flight("image:own-late"));
        let mut texts = vec![UNVIEWED_IMAGE.to_owned()];
        apply_ready_captions(conversation, &mut texts);
        assert_eq!(
            texts[0], UNVIEWED_IMAGE,
            "before the wait the picture is still unviewed"
        );
        let keys = in_flight_caption_keys(&["image:own-late".to_owned()]);
        assert_eq!(keys, vec!["image:own-late".to_owned()]);

        let waiter =
            kovi::tokio::spawn(
                async move { await_captions_for_keys(conversation, &keys, 1_000).await },
            );
        kovi::tokio::time::sleep(Duration::from_millis(30)).await;
        caption_memo().insert("image:own-late", "晚到的图".to_owned());
        let captions = waiter.await.expect("join");
        assert_eq!(captions, vec![Some("晚到的图".to_owned())]);
        apply_ready_captions(conversation, &mut texts);
        assert!(
            texts[0].contains("晚到的图"),
            "the turn must see the caption that finished during the wait: {}",
            texts[0]
        );

        forget_captions(&["image:own-late"]);
        crate::image_caption::reset_for_test();
        clear_message_image_bindings_for_test();
        crate::config::install(previous).expect("restore config");
    }

    #[test]
    fn failed_or_skipped_caption_is_not_a_reason_to_wait() {
        let _lock = crate::config::config_test_lock();
        clear_message_image_bindings_for_test();
        forget_captions(&["image:dead-quote", "image:skipped-quote"]);
        mark_caption_look(
            ConversationId::new(),
            "image:dead-quote",
            CaptionLook::Failed,
        );
        mark_caption_look(
            ConversationId::new(),
            "image:skipped-quote",
            CaptionLook::Skipped,
        );
        assert!(
            in_flight_caption_keys(&[
                "image:dead-quote".to_owned(),
                "image:skipped-quote".to_owned()
            ])
            .is_empty(),
            "a finished failure must not keep the turn waiting"
        );
        clear_message_image_bindings_for_test();
    }
}
