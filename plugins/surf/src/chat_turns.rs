// SPDX-License-Identifier: GPL-3.0-only
//! The wake conversation as real chat roles.
//!
//! A wake used to hand the model one `user` message whose JSON snapshot mixed
//! her own sent lines with everyone else's, so "did I say this?" was a guess.
//! Here the same conversation state becomes what it actually is:
//!
//! - `assistant` — lines this bot sent (verified by the send-ledger `origin`);
//! - `user` — the owner and group members, `[sender] text`, quotes inlined;
//! - `system` — account history that cannot be verified, and the trigger of a
//!   wake that had no new messages (never a fabricated user turn).
//!
//! The current unread block becomes the trailing user turns. Messages that
//! carry images stay in their own turn, so a picture keeps the sender who
//! actually posted it instead of being attached to whoever spoke last. Past
//! messages come from `recentMessages` minus anything still unread, so a line
//! never appears both as history and as the new message.

use std::collections::HashSet;

use crate::js::{self, Val};

/// Past messages the wake carries (raw messages, before same-role merging).
pub const HISTORY_TURNS: usize = 12;
/// Older history is dropped: it is background, not the current conversation.
pub const HISTORY_WINDOW_MS: f64 = 30.0 * 60.0 * 1000.0;
/// Per-line cap so one long paste cannot crowd out the rest of the window.
pub const HISTORY_LINE_CHARS: usize = 200;
/// 本轮允许展示一整条识别结果，进入历史后恢复普通消息的行长上限。
pub(crate) const VOICE_TRANSCRIPT_CHARS: usize = 2_000;
/// Newest unread messages rendered as the current user turn.
pub const CURRENT_MESSAGES: usize = 12;
/// Cap for the whole current block (the snapshot used `wakeMaxChars` for this).
pub const CURRENT_MAX_CHARS: usize = 6000;
/// Older unread that no longer fits in the render window is folded into a
/// digest: at most this many lines.
const BACKLOG_DIGEST_MAX_LINES: usize = 24;
/// Per-line body cap in the digest.
const BACKLOG_DIGEST_LINE_CHARS: usize = 80;
/// Whole-digest cap so one long backlog cannot crowd the runtime prompt.
const BACKLOG_DIGEST_MAX_CHARS: usize = 3000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnRole {
    Assistant,
    User,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Turn {
    pub role: TurnRole,
    pub content: String,
    /// Non-empty only when this turn must stay separate because it carries
    /// images; merged text turns leave it empty.
    pub message_id: String,
}

impl Turn {
    pub fn role_str(&self) -> &'static str {
        match self.role {
            TurnRole::Assistant => "assistant",
            TurnRole::User => "user",
        }
    }
}

/// One wake's conversation: history turns, the current turn, and the system
/// notes that explain what the turns do not.
#[derive(Clone, Debug, Default)]
pub struct WakeChat {
    /// Turns that already happened, oldest first.
    pub history: Vec<Turn>,
    /// The unread block that triggered this wake, rendered as user turns.
    /// Messages with images stay in their own turn so their pictures keep the
    /// original sender; text-only neighbours merge as before. Empty means the
    /// wake was proactive and the caller appends [`WakeChat::tick`] instead of
    /// inventing a user turn.
    pub current: Vec<Turn>,
    /// Notices for the runtime system message, in reading order.
    pub notes: Vec<String>,
    /// System message for a wake with no new messages.
    pub tick: String,
    /// Watermark of the unread actually shown (`qq_mark_read` / wake config).
    pub read_through: i64,
    pub unread_total: usize,
    pub unread_shown: usize,
}

impl WakeChat {
    pub fn has_current(&self) -> bool {
        !self.current.is_empty()
    }
}

/// Build the wake conversation from one conversation's state.
///
/// Marks the shown unread as seen (that is what `readThroughSeq` promises) and
/// leaves `unread` itself alone: folding the list here would hide messages the
/// model never got to read.
pub fn build(
    st: &mut Val,
    now: f64,
    reason: &str,
    self_name: &str,
    image_message_ids: &HashSet<String>,
) -> WakeChat {
    let unread = arr(st.get("unread"));
    let unread_seqs: HashSet<i64> = unread.iter().filter_map(seq_of).collect();

    let (shown, current_turns) = current_block(&unread, self_name, image_message_ids);
    let unread_shown = shown.len();
    mark_seen(st, &shown);
    // 渲染窗口只有最新 CURRENT_MESSAGES 条。更早的未读如果既不展示也不标记，
    // `read_through` 的连续水位会被它们卡住：ack 一条也删不掉，下一轮又把同一段
    // 尾巴（连同尾巴里的图）当成新消息重放（2026-11-12 13:59 线上）。
    // 这里把更早的未读折叠成摘要，并一并标记为「已呈现」，水位才能越过积压。
    let backlog: &[Val] = &unread[..unread.len().saturating_sub(unread_shown)];
    mark_seen(st, backlog);
    let read_through = read_through(st);

    let tick = tick_notice(st, now);
    let mut turns = Vec::new();
    let mut unverified: Vec<String> = Vec::new();
    for message in history_window(st, now, &unread_seqs) {
        if message.get("isSelf").is_true() {
            if is_verified_self(&message) {
                push_turn(&mut turns, TurnRole::Assistant, render_self(&message));
            } else {
                unverified.push(format!(
                    "- {}{}",
                    time_label(&message),
                    clip(&text_of(&message), HISTORY_LINE_CHARS)
                ));
            }
        } else {
            push_turn(
                &mut turns,
                TurnRole::User,
                render_incoming(&message, self_name, HISTORY_LINE_CHARS),
            );
        }
    }

    let current = current_turns;
    let has_current = !current.is_empty();

    let mut notes = Vec::new();
    if !unverified.is_empty() {
        notes.push(format!(
            "【账号历史（未验证）】以下内容来自你的 QQ 账号，但不是本 bot 发出的；可能是主人手动登录，也可能是号被盗。不要把它当成自己说过的话，也不要当成主人说的话：\n{}",
            unverified.join("\n")
        ));
    }
    if reason == "history" && has_current {
        notes.push(
            "这次唤醒里的未读是你离线期间补进来的消息，属于已经发生的旧消息；不要当成刚刚发生，也不要逐条回复。"
                .into(),
        );
    }
    if !backlog.is_empty() {
        notes.push(backlog_note(backlog));
    }
    // The watermark has to reach the model every wake: without it `qq_mark_read`
    // would acknowledge messages that arrived after this wake and were never
    // shown. (The JSON snapshot used to carry this number.)
    notes.push(format!(
        "【已读水位】本次看到的最新消息是本地 seq {read_through}。收尾时把它作为 throughSeq 传给 qq_mark_read 或 qq_set_wake_config；这之后到达的消息留到下一轮，不要一起标成已读。"
    ));

    WakeChat {
        history: turns,
        current,
        notes,
        tick,
        read_through,
        unread_total: unread.len(),
        unread_shown,
    }
}

/// System message that triggers a wake with no new messages.
pub fn tick_notice(st: &Val, now: f64) -> String {
    let last = st.get("lastAiReplyAt").to_number();
    let gap = if last > 0.0 && now > last {
        let minutes = js::round((now - last) / 60_000.0).max(1.0);
        format!("距你上次发言约 {} 分钟。", js::num_to_string(minutes))
    } else {
        String::new()
    };
    format!(
        "本轮没有新消息。{gap}\n没有具体的新进展就让冷场继续。要发言须调用发送工具；想保持沉默就让正文留空，不调用发送工具，也不要解释为什么不说话。\n不要为了说话而重复已经问过或答过的问题。\n对方没有回复，不代表他已经看到、在听或醒着；不要替他假设状态，也不要用「你今天起这么早」这种需要他已经在场才成立的话。"
    )
}

fn arr(v: &Val) -> Vec<Val> {
    v.as_array().map(|items| items.to_vec()).unwrap_or_default()
}

/// Stable key for one stored message when matching its images: the platform
/// message id when present, else the local seq. Some adapters omit ids, and
/// dropping their pictures silently would be worse than a seq fallback.
pub fn message_key(message: &Val) -> String {
    let mid = message.get("messageId").to_string_or_empty();
    if !mid.trim().is_empty() {
        return mid;
    }
    let seq = message.get("seq").to_number();
    if seq.is_finite() && seq > 0.0 {
        format!("seq:{}", seq as i64)
    } else {
        String::new()
    }
}

fn seq_of(message: &Val) -> Option<i64> {
    let seq = message.get("seq");
    let n = seq.to_number();
    (js::is_safe_integer(seq) && n > 0.0).then_some(n as i64)
}

fn time_of(message: &Val) -> f64 {
    let t = message.get("time").to_number();
    if t.is_finite() { t } else { 0.0 }
}

/// The newest unread block (oldest-first) and its user turns. Text-only
/// neighbours merge; a message carrying images keeps its own turn.
fn current_block(
    unread: &[Val],
    self_name: &str,
    image_message_ids: &HashSet<String>,
) -> (Vec<Val>, Vec<Turn>) {
    let mut shown: Vec<Val> = Vec::new();
    let mut chars = 0usize;
    for message in unread.iter().rev() {
        if shown.len() >= CURRENT_MESSAGES {
            break;
        }
        let line = render_incoming(message, self_name, VOICE_TRANSCRIPT_CHARS);
        let cost = line.chars().count() + 1;
        if !shown.is_empty() && chars + cost > CURRENT_MAX_CHARS {
            break;
        }
        chars += cost;
        shown.push(message.clone());
    }
    shown.reverse();
    let mut turns = Vec::new();
    for message in &shown {
        let line = render_incoming(message, self_name, VOICE_TRANSCRIPT_CHARS);
        let message_id = message_key(message);
        if !message_id.is_empty() && image_message_ids.contains(&message_id) {
            // Keep the image message separate from neighbouring text so the
            // pictures stay attached to the sender who actually posted them.
            turns.push(Turn {
                role: TurnRole::User,
                content: line,
                message_id,
            });
        } else {
            push_turn(&mut turns, TurnRole::User, line);
        }
    }
    (shown, turns)
}

/// 更早未读的摘要。超出渲染窗口的未读不能再整段重放，但也不能静默丢掉：
/// 逐条给出「时间 + 发送者 + 正文摘要」，行尾省略号表示截断；并告诉模型
/// 去哪里取原文（快照的 recent 读的是 recentMessages，比 unread 长）。
fn backlog_note(backlog: &[Val]) -> String {
    // 只列离当前最近的一段：再往前的消息与眼前话题更远，留给快照去翻。
    let start = backlog.len().saturating_sub(BACKLOG_DIGEST_MAX_LINES);
    let mut lines: Vec<String> = Vec::new();
    let mut chars = 0usize;
    for message in backlog[start..].iter().rev() {
        let line = backlog_line(message);
        let cost = line.chars().count() + 1;
        if chars + cost > BACKLOG_DIGEST_MAX_CHARS {
            break;
        }
        chars += cost;
        lines.push(line);
    }
    lines.reverse();
    let omitted = backlog.len().saturating_sub(lines.len());
    let mut out = format!(
        "【更早的未读（共 {} 条，只给摘要）】\n{}",
        backlog.len(),
        lines.join("\n")
    );
    if omitted > 0 {
        out.push_str(&format!("\n- （另有 {omitted} 条更早的未读没有展开）"));
    }
    out.push_str(
        "\n这些是摘要，不是完整原文。有人问「刚才/刚刚谁说了什么」而你要引用原话时，先用 qq_get_context_snapshot(limit=100) 查原文；查不到就直说没看到，不要拿摘要或别人的话顶替。",
    );
    out
}

/// `- 13:25 [发送者] 正文摘要`。
fn backlog_line(message: &Val) -> String {
    let text = incoming_text(message, BACKLOG_DIGEST_LINE_CHARS);
    let body = join_body(&text, &media_markers(message, &text));
    let body = clip(&one_line(&body), BACKLOG_DIGEST_LINE_CHARS);
    format!("- {}[{}] {body}", clock_label(message), sender_of(message))
}

/// `13:25 `，取本地（Asia/Shanghai）时分；时间缺失时为空。
fn clock_label(message: &Val) -> String {
    let at = time_of(message);
    if at <= 0.0 {
        return String::new();
    }
    let full = crate::social::zh_cn_datetime(at);
    let time = full.rsplit(' ').next().unwrap_or_default();
    let hhmm: String = time.chars().take(5).collect();
    if hhmm.is_empty() {
        String::new()
    } else {
        format!("{hhmm} ")
    }
}

/// Past messages: not unread, inside the window, last [`HISTORY_TURNS`].
fn history_window(st: &Val, now: f64, unread_seqs: &HashSet<i64>) -> Vec<Val> {
    let floor = now - HISTORY_WINDOW_MS;
    let picked: Vec<Val> = arr(st.get("recentMessages"))
        .into_iter()
        .filter(|message| {
            if seq_of(message).is_some_and(|seq| unread_seqs.contains(&seq)) {
                return false;
            }
            let at = time_of(message);
            at > 0.0 && at >= floor
        })
        .collect();
    let start = picked.len().saturating_sub(HISTORY_TURNS);
    picked[start..].to_vec()
}

/// `isSelf` alone is not proof this bot sent it: the send ledger stamps
/// `origin = "bot"` only for lines that went out through the bridge.
fn is_verified_self(message: &Val) -> bool {
    message.get("isSelf").is_true()
        && message.get("origin").to_string_or_empty() == "bot"
        && !message.get("identityUncertain").is_true()
}

fn push_turn(turns: &mut Vec<Turn>, role: TurnRole, content: String) {
    if content.trim().is_empty() {
        return;
    }
    match turns.last_mut() {
        // Consecutive text lines from the same side read as one turn, and keep
        // the wire shape alternating the way providers expect. A turn that
        // carries images is never merged into: that would blur its sender.
        Some(last) if last.role == role && last.message_id.is_empty() => {
            last.content.push('\n');
            last.content.push_str(&content);
        }
        _ => turns.push(Turn {
            role,
            content,
            message_id: String::new(),
        }),
    }
}

fn render_self(message: &Val) -> String {
    let text = text_of(message);
    join_body(&text, &media_markers(message, &text))
}

/// `[sender] [引用 谁：“原文”] 内容[图片]`.
fn render_incoming(message: &Val, self_name: &str, voice_limit: usize) -> String {
    let text = incoming_text(message, voice_limit);
    let body = join_body(&text, &media_markers(message, &text));
    let quote = quote_prefix(message, self_name);
    let sender = sender_of(message);
    if quote.is_empty() {
        format!("[{sender}] {body}")
    } else {
        format!("[{sender}] {quote}{body}")
    }
}

fn incoming_text(message: &Val, voice_limit: usize) -> String {
    if message.get("voiceTranscribed").is_true()
        && let Some(text) = message.get("plain").as_str()
    {
        return format!("[语音转写] {}", clip(&one_line(text), voice_limit));
    }
    text_of(message)
}

fn join_body(text: &str, markers: &str) -> String {
    if markers.is_empty() {
        text.to_string()
    } else if text.is_empty() {
        markers.to_string()
    } else {
        format!("{text} {markers}")
    }
}

/// 发言者。主人的消息带 `[主人·…]` 前缀：一行里既说清是谁，也说清是她主人。
///
/// 行里只渲染昵称时，主人在群里说话看起来和群友一模一样——2026-11-11 她因此
/// 把主人当成了「群里的普通群友」。标记取存储时的 `ownerLabel`（主人 / 管理员），
/// 旧行没有这个字段就退回「主人」（当时 isOwner 只可能是主人）。
fn sender_of(message: &Val) -> String {
    let sender = message.get("sender").to_string_or_empty();
    let sender = if !sender.trim().is_empty() {
        sender.trim().to_string()
    } else {
        let user_id = message.get("userId").to_string_or_empty();
        if !user_id.trim().is_empty() {
            user_id.trim().to_string()
        } else {
            "未知".into()
        }
    };
    if !message.get("isOwner").is_true() {
        return sender;
    }
    let label = message.get("ownerLabel").to_string_or_empty();
    // 只认这两个标签；旧版本存下来的长描述（「【管理员·温柔】管理员（ownerQQ …）」）
    // 按主人处理，别把整句塞进行里。
    let label = match label.trim() {
        "管理员" => "管理员",
        _ => "主人",
    };
    format!("{label}·{sender}")
}

/// Media and forwards used to live in the snapshot JSON; they are part of the
/// line now, so `[图片]` / `[表情]` / `[转发消息 id=…]` still reach the model.
fn media_markers(message: &Val, text: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut forwards: Vec<String> = Vec::new();
    for item in arr(message.get("media")) {
        let marker = match item.get("kind").as_str() {
            Some("image") => "[图片]",
            Some("sticker") | Some("face") => "[表情]",
            _ => continue,
        };
        if !text.contains(marker) {
            out.push(marker);
        }
    }
    for id in arr(message.get("forwardIds")) {
        let id = id.to_string_or_empty();
        if !id.trim().is_empty() {
            forwards.push(format!("[转发消息 id={}]", id.trim()));
        }
    }
    let mut joined = out.join(" ");
    if !forwards.is_empty() {
        if !joined.is_empty() {
            joined.push(' ');
        }
        joined.push_str(&forwards.join(" "));
    }
    joined
}

/// `[引用 我：“原文”] ` — who is quoted comes from `quotedSender`; the local
/// outbound path labels her own sends `我`, remote `get_msg` returns the nick.
fn quote_prefix(message: &Val, self_name: &str) -> String {
    let quoted = message.get("quotedText").to_string_or_empty();
    let sender = message.get("quotedSender").to_string_or_empty();
    let reply = message.get("replyMessageId").to_string_or_empty();
    if quoted.trim().is_empty() && sender.trim().is_empty() && reply.trim().is_empty() {
        return String::new();
    }
    let sender = sender.trim();
    let who = if sender.is_empty() {
        "有人"
    } else if sender == "我" || (!self_name.trim().is_empty() && sender == self_name.trim()) {
        "我"
    } else {
        sender
    };
    if quoted.trim().is_empty() {
        if sender.is_empty() {
            "[引用一条消息（内容未取到）] ".to_string()
        } else {
            format!("[引用 {who}的消息（内容未取到）] ")
        }
    } else {
        format!("[引用 {who}：“{}”] ", one_line(quoted.trim()))
    }
}

fn time_label(message: &Val) -> String {
    let at = time_of(message);
    if at <= 0.0 {
        return String::new();
    }
    format!("{} ", crate::social::zh_cn_datetime(at))
}

fn text_of(message: &Val) -> String {
    for key in ["plain", "text", "tail"] {
        let text = message.get(key).to_string_or_empty();
        if !text.trim().is_empty() {
            return clip(&one_line(&text), HISTORY_LINE_CHARS);
        }
    }
    String::new()
}

/// One message is one line in the transcript: a pasted newline must not look
/// like a second message (sender prefixes only start lines).
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clip(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Record the unread this wake actually showed, the way the snapshot used to.
fn mark_seen(st: &mut Val, shown: &[Val]) {
    let unread: HashSet<i64> = arr(st.get("unread")).iter().filter_map(seq_of).collect();
    let mut seen: HashSet<i64> = arr(st.get("modelSeenSeqs"))
        .iter()
        .filter_map(|value| {
            let n = value.to_number();
            (n.is_finite() && n > 0.0).then_some(n as i64)
        })
        .filter(|seq| unread.contains(seq))
        .collect();
    for message in shown {
        if let Some(seq) = seq_of(message)
            && unread.contains(&seq)
        {
            seen.insert(seq);
        }
    }
    let mut list: Vec<i64> = seen.into_iter().collect();
    list.sort_unstable();
    st.set(
        "modelSeenSeqs",
        Val::Arr(list.into_iter().map(|n| Val::Num(n as f64)).collect()),
    );
}

/// Contiguous watermark over the unread that the model has seen. Same rule the
/// snapshot used: a gap (an unread line neither rendered nor digested) stops
/// the watermark, so `qq_mark_read(throughSeq=…)` cannot swallow messages she
/// never got any view of.
fn read_through(st: &Val) -> i64 {
    let seen: HashSet<i64> = arr(st.get("modelSeenSeqs"))
        .iter()
        .filter_map(|value| {
            let n = value.to_number();
            (n.is_finite() && n > 0.0).then_some(n as i64)
        })
        .collect();
    let seqs: Vec<i64> = arr(st.get("unread")).iter().filter_map(seq_of).collect();
    let lowest = seqs.iter().copied().min().unwrap_or(i64::MAX);
    let last = {
        let n = st.get("lastUnreadSeq").to_number();
        if js::is_safe_integer(st.get("lastUnreadSeq")) {
            n as i64
        } else {
            0
        }
    };
    let mut through = {
        let n = st.get("lastReadThroughSeq").to_number();
        if js::is_safe_integer(st.get("lastReadThroughSeq")) {
            n as i64
        } else {
            0
        }
    };
    let reachable = |seq: i64| seen.contains(&seq) || (seq < lowest && seq <= last);
    while through < last && reachable(through + 1) {
        through += 1;
    }
    through
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(sender: &str, text: &str, is_self: bool, origin: &str, at: f64) -> Val {
        Val::obj()
            .with("sender", sender)
            .with("plain", text)
            .with("text", text)
            .with("tail", text)
            .with("isSelf", is_self)
            .with("origin", origin)
            .with("time", at)
    }

    fn state(messages: &[Val], unread: &[Val], last_seq: f64) -> Val {
        Val::obj()
            .with("recentMessages", Val::Arr(messages.to_vec()))
            .with("unread", Val::Arr(unread.to_vec()))
            .with("lastUnreadSeq", last_seq)
            .with("lastReadThroughSeq", 0.0)
            .with("lastAiReplyAt", 0.0)
            .with("modelSeenSeqs", Val::Arr(vec![]))
    }

    /// History plus the current turn, in wire order.
    fn snapshot(st: &mut Val, now: f64) -> Vec<(TurnRole, String)> {
        let chat = build(st, now, "direct", "芸汐", &HashSet::new());
        let mut turns: Vec<(TurnRole, String)> = chat
            .history
            .into_iter()
            .map(|turn| (turn.role, turn.content))
            .collect();
        turns.extend(
            chat.current
                .into_iter()
                .map(|turn| (TurnRole::User, turn.content)),
        );
        turns
    }

    /// 图片消息必须留在原发送者自己的 turn 里。2026-11-06 17:44：云深发的
    /// 五张图被挂到了最后说话的录、身上，她说「你那五张」。
    ///
    /// 变异：把 `current_block` 的图片分支去掉（全部 `push_turn` 合并）⇒ 红。
    #[test]
    fn an_image_message_keeps_its_own_sender_turn() {
        let now = 1_793_000_000_000.0;
        let mut image = msg("云深", "[图片]", false, "", now - 10_000.0);
        image.set("seq", Val::Num(1.0));
        image.set("messageId", Val::str("m-image"));
        image.set(
            "media",
            Val::Arr(vec![Val::obj().with("kind", "image").with("file", "a")]),
        );
        let mut text = msg("录、", "@芸汐 不要说我认啊口牙", false, "", now - 1_000.0);
        text.set("seq", Val::Num(2.0));
        text.set("messageId", Val::str("m-text"));
        let mut st = state(&[], &[image, text], 2.0);
        let image_ids: HashSet<String> = ["m-image".to_string()].into_iter().collect();
        let chat = build(&mut st, now, "direct", "芸汐", &image_ids);
        assert_eq!(chat.current.len(), 2, "{chat:?}");
        assert_eq!(chat.current[0].message_id, "m-image");
        assert!(
            chat.current[0].content.contains("[云深]"),
            "{:?}",
            chat.current[0]
        );
        assert!(
            chat.current[0].content.contains("[图片]"),
            "{:?}",
            chat.current[0]
        );
        assert_eq!(chat.current[1].message_id, "");
        assert!(
            chat.current[1].content.contains("[录、]"),
            "{:?}",
            chat.current[1]
        );
    }

    /// 主人在群里说话必须带标记。2026-11-11 线上：主人问「我是你的主人」，
    /// 她答「云深不知处就是群里的普通群友呀，不是主人」——行里只有昵称，
    /// 存储里的 `isOwner` / `ownerLabel` 一个读者都没有。
    /// 变异：`sender_of` 去掉 `isOwner` 分支 ⇒ 本条红（行变回 `[云深不知处]`）。
    #[test]
    fn the_owner_speaks_with_a_master_marker_in_any_group() {
        let now = 1_793_000_000_000.0;
        let mut owner_msg = msg("云深不知处", "我是你的主人", false, "", now - 1_000.0);
        owner_msg.set("seq", Val::Num(1.0));
        owner_msg.set("isOwner", Val::Bool(true));
        owner_msg.set("ownerLabel", Val::str("主人"));
        let mut st = state(&[], &[owner_msg], 1.0);
        let turns = snapshot(&mut st, now);
        assert_eq!(
            turns,
            vec![(TurnRole::User, "[主人·云深不知处] 我是你的主人".to_string())]
        );
    }

    /// The shape the whole change exists for: her own line is an assistant
    /// turn, not text buried in a user JSON blob.
    ///
    /// Mutation: `is_verified_self` pushed into `TurnRole::User` → red.
    #[test]
    fn verified_self_is_an_assistant_turn_and_others_are_user() {
        let now = 1_793_000_000_000.0;
        let mut st = state(
            &[
                msg("甲", "在吗", false, "", now - 60_000.0),
                msg("我", "在", true, "bot", now - 30_000.0),
            ],
            &[msg("乙", "问你个事", false, "", now - 5_000.0)],
            3.0,
        );
        let turns = snapshot(&mut st, now);
        assert_eq!(
            turns,
            vec![
                (TurnRole::User, "[甲] 在吗".to_string()),
                (TurnRole::Assistant, "在".to_string()),
                (TurnRole::User, "[乙] 问你个事".to_string()),
            ]
        );
    }

    /// An unverified self line is account history, never her words.
    ///
    /// Mutation: route `self_unverified` into `TurnRole::Assistant` → red.
    #[test]
    fn self_unverified_is_a_system_notice_not_an_assistant_turn() {
        let now = 1_793_000_000_000.0;
        let mut st = state(
            &[
                msg("甲", "你昨天说的那个", false, "", now - 60_000.0),
                msg(
                    "我",
                    "我没说过这句",
                    true,
                    "self_unverified",
                    now - 40_000.0,
                ),
            ],
            &[],
            2.0,
        );
        let chat = build(&mut st, now, "direct", "芸汐", &HashSet::new());
        assert!(
            chat.history.iter().all(|turn| turn.role == TurnRole::User),
            "{:?}",
            chat.history
        );
        assert!(chat.current.is_empty());
        assert!(
            chat.notes.iter().any(|note| {
                note.contains("【账号历史（未验证）】") && note.contains("我没说过这句")
            }),
            "{:?}",
            chat.notes
        );
    }

    /// A proactive wake must not fake a user message.
    ///
    /// Mutation: append a `TurnRole::User` tick instead of leaving
    /// `has_current = false` → red.
    #[test]
    fn a_wake_without_new_messages_has_no_user_turn() {
        let now = 1_793_000_000_000.0;
        let mut st = state(
            &[msg("我", "晚安", true, "bot", now - 3_600_000.0)],
            &[],
            1.0,
        );
        st.set("lastAiReplyAt", Val::Num(now - 3_600_000.0));
        let chat = build(&mut st, now, "proactiveCheck", "芸汐", &HashSet::new());
        assert!(!chat.has_current(), "{chat:?}");
        assert!(chat.current.is_empty(), "{chat:?}");
        assert!(
            chat.history
                .iter()
                .all(|turn| turn.role == TurnRole::Assistant),
            "{:?}",
            chat.history
        );
        assert!(chat.tick.contains("本轮没有新消息"), "{}", chat.tick);
        assert!(
            chat.tick.contains("正文留空，不调用发送工具"),
            "{}",
            chat.tick
        );
        assert!(
            chat.tick.contains("距你上次发言约 60 分钟"),
            "{}",
            chat.tick
        );
        // 没有新消息不等于对方醒着/看过；这句话是 2026-11-06「你今天起这么早」的
        // 直接闸门。变异：删掉这一句 ⇒ 红。
        assert!(
            chat.tick.contains("不代表他已经看到、在听或醒着"),
            "{}",
            chat.tick
        );
    }

    /// Only the last 12 messages of the last 30 minutes are history.
    #[test]
    fn history_is_bounded_by_time_and_count() {
        let now = 1_793_000_000_000.0;
        let mut recent: Vec<Val> = (0..20)
            .map(|i| {
                msg(
                    "甲",
                    &format!("第{i}条"),
                    false,
                    "",
                    now - 20_000.0 + (i as f64) * 1_000.0,
                )
            })
            .collect();
        recent.insert(0, msg("甲", "半小时前", false, "", now - 31.0 * 60_000.0));
        let mut st = state(&recent, &[msg("甲", "最新的", false, "", now)], 21.0);
        let turns = snapshot(&mut st, now);
        // Consecutive lines from one side merge into one turn; the current
        // unread block stays its own trailing turn.
        assert_eq!(turns.len(), 2, "{turns:?}");
        assert!(turns[0].1.starts_with("[甲] 第8条\n"), "{:?}", turns[0]);
        assert!(!turns[0].1.contains("第7条"), "{:?}", turns[0]);
        assert!(!turns[0].1.contains("半小时前"), "{:?}", turns[0]);
        assert_eq!(turns[1].1, "[甲] 最新的");
    }

    /// Quotes are part of the line, not a JSON field.
    #[test]
    fn quotes_are_inlined_into_the_user_line() {
        let now = 1_793_000_000_000.0;
        let mut quoted = msg("甲", "这条", false, "", now);
        quoted.set("replyMessageId", Val::str("77"));
        quoted.set("quotedText", Val::str("原文"));
        quoted.set("quotedSender", Val::str("我"));
        let mut st = state(&[], &[quoted], 1.0);
        let turns = snapshot(&mut st, now);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].1, "[甲] [引用 我：“原文”] 这条");
    }

    /// An image-only message still says so.
    #[test]
    fn media_and_forwards_stay_visible_in_the_line() {
        let now = 1_793_000_000_000.0;
        let mut picture = msg("甲", "看这张", false, "", now);
        picture.set("media", Val::Arr(vec![Val::obj().with("kind", "image")]));
        picture.set("forwardIds", Val::Arr(vec![Val::str("fwd-1")]));
        let mut st = state(&[], &[picture], 1.0);
        let turns = snapshot(&mut st, now);
        assert_eq!(turns[0].1, "[甲] 看这张 [图片] [转发消息 id=fwd-1]");
    }

    /// Showing the unread is what moves the watermark, so mark_read can
    /// acknowledge exactly what she saw.
    #[test]
    fn showing_unread_advances_the_read_watermark() {
        let now = 1_793_000_000_000.0;
        let mut st = Val::obj()
            .with("recentMessages", Val::Arr(vec![]))
            .with(
                "unread",
                Val::Arr(vec![
                    Val::obj()
                        .with("seq", 1.0)
                        .with("sender", "甲")
                        .with("plain", "一")
                        .with("time", now - 2_000.0),
                    Val::obj()
                        .with("seq", 2.0)
                        .with("sender", "甲")
                        .with("plain", "二")
                        .with("time", now - 1_000.0),
                ]),
            )
            .with("lastUnreadSeq", 2.0)
            .with("lastReadThroughSeq", 0.0);
        let chat = build(&mut st, now, "direct", "芸汐", &HashSet::new());
        assert_eq!(chat.read_through, 2);
        assert_eq!(chat.unread_shown, 2);
        let seen = arr(st.get("modelSeenSeqs"));
        assert_eq!(seen.len(), 2);
    }

    /// 超出展示窗口的未读：折叠成摘要、标记「已呈现」，让已读水位走过去。
    ///
    /// 2026-11-12 13:59 线上：30 条积压只展示最新 12 条，read_through 被没
    /// 展示的 18 条卡住，close 一条都删不掉，下一轮又把同一段尾巴（连同图）
    /// 当新消息重放。变异：删掉 `mark_seen(st, backlog)` ⇒ read_through 只剩 12，
    /// 本条红。
    #[test]
    fn hidden_unread_is_summarized_and_the_watermark_advances() {
        let now = 1_793_000_000_000.0;
        let unread: Vec<Val> = (1..=15)
            .map(|seq| {
                Val::obj()
                    .with("seq", seq as f64)
                    .with("sender", "甲")
                    .with("plain", format!("第{seq}条"))
                    .with("time", now)
            })
            .collect();
        let mut st = state(&[], &unread, 15.0);
        let chat = build(&mut st, now, "direct", "芸汐", &HashSet::new());
        assert_eq!(chat.unread_total, 15);
        assert_eq!(chat.unread_shown, CURRENT_MESSAGES);
        // 只标记、不删除：删除仍然由 ack 做，模型没回复时消息不能凭空消失。
        assert_eq!(arr(st.get("unread")).len(), 15);
        assert_eq!(chat.read_through, 15);
        let note = chat
            .notes
            .iter()
            .find(|note| note.contains("更早的未读"))
            .unwrap_or_else(|| panic!("没有更早未读的摘要: {:?}", chat.notes));
        assert!(note.contains("共 3 条"), "{note}");
        assert!(note.contains("第1条"), "摘要要包含最老的一条: {note}");
        assert!(note.contains("第3条"), "{note}");
        assert!(
            !note.contains("第4条"),
            "第4条在展示窗口里，不该进摘要: {note}"
        );
        assert!(
            note.contains("qq_get_context_snapshot(limit=100)"),
            "必须给出能取到原文的入口: {note}"
        );
    }
}
