//! Core 回合的长期记忆写入（设计见 `docs/yunxi-memory-v2-writeback.md`）。
//!
//! Core 接管回复之后长期记忆就断流了：唯一会写 `kovi_bot_memories` 的是 V1 的
//! `MEMORY_REPOSITORY`，而 V1 如今只处理极少数回合；与此同时 Core 的召回按 context
//! **前缀**读旧表（群 `group_chat%`、私聊 `private_chat%`），于是"写"和"读"两头都停在
//! 旧世界——她的新对话既不进长期记忆，也不在召回里。
//!
//! 这一层把"她真的回了"的回合补回 v2；适配器已有的兼容投影会把它同步回旧表，
//! 所以召回与后台立刻重新有数据，且新旧两表口径一致。
//!
//! 三个刻意的取舍（详细理由见设计页）：
//!
//! - **只有投递成功才写**：`ExpressionOutcome::Delivered` 之前不算数；
//! - **只有入站过的回合才写**：入站行在 ingress 暂存，投递时取用。主动消息
//!   （autonomous tick）没有入站行，本轮不写——那是缺口，不是遗漏；
//! - **写失败绝不影响回复**：只 WARN，丢这一条。
//!
//! 2026-09-14 补的那条（`silent_turn_writeback_enabled`）：上面第一条只管"她回了"
//! 的回合，于是**读过但判沉默**的回合连痕迹都没有——短期上下文里她明明读过
//! （`conversation.recent_events`），一小时后却像从没发生过；而没被抽样进 Core 的
//! 噪声反倒被 Host 的观察流留了档。现在沉默回合也落一条**入站行**（没有回复行），
//! 重要度低一档，并吃每会话每小时的护栏。

use chrono::{DateTime, Local, Utc};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use yunxi_core::{
    ConversationKind, EventId, IdentityStore, MAX_MEMORY_CONTENT_BYTES, MAX_MEMORY_CONTENT_CHARS,
    Memory, MemoryDraft, MemoryKind, MemoryScope, MemoryStore, MindSource, PersonId,
    conversation_context_tag, noted_during_tag, speaker_tag,
};

/// 暂存多少条"已入站、还没投递"的回合。超出按入站顺序淘汰最旧的。
///
/// 取值只需覆盖"排队 + 规划 + 发送"这段窗口里的并发事件：一条消息从入站到投递是
/// 秒级，而暂存只在 Core 的事件循环里被消费（进程重启即清空，丢的那一轮不补写）。
const MAX_PENDING_TURNS: usize = 256;

/// 写入的重要度（v2 口径 0..=100）。
///
/// legacy 投影会换算成 `ceil(v2/10)` = 4，与历史 `group_chat` 语料的平均 5.5 同量级；
/// 低于 Core 的保护阈值，所以它会随 `memory.retention_days`（默认 30 天）自然老去。
/// 数值从 Core 的阈值派生：两者漂开会让"机械留档该老去"这件事悄悄失效。
const WRITEBACK_IMPORTANCE: u8 = yunxi_core::MEMORY_PROTECTED_IMPORTANCE.saturating_sub(30);

/// 沉默回合落档时打的标签，方便日后按标签统计或清理这一批。
pub(crate) const SILENT_TURN_TAG: &str = "silent_turn";

/// 沉默回合护栏的统计窗口：一小时。
const SILENT_TURN_WINDOW_SECS: u64 = 3_600;

/// 护栏状态最多记多少个会话；超过就整体清空（宁可多放行一个窗口，也不让
/// 进程内状态无界增长）。
const MAX_SILENT_TURN_SCOPES: usize = 1_024;

/// 单条正文（入站与回复各自）的字符上限。
///
/// 定得比记忆本身的限额（4096 字符 / 8192 字节）小得多，是因为**渲染会膨胀**：
/// 私聊那条是 JSON，正文里的引号与换行都要转义，最坏情况下字节数翻几倍。1000 字符
/// 留足了余量，代价只是超长回复的记忆副本被截断（发出去的内容不受影响）。
const MAX_TEXT_CHARS: usize = 1_000;

/// 一轮待写的入站行。
struct PendingTurn {
    scope: MemoryScope,
    line: String,
    occurred_at: DateTime<Utc>,
    /// 入站顺序，用于容量淘汰。
    sequence: u64,
    /// 入站行是不是已经被写过了。
    ///
    /// 一个回合会跑**多轮**（工具轮 + 跟进轮，共用同一个 `event_id`）：跟进轮真正
    /// 发出可见回复时，入站行不能再写第二遍——但那条回复必须写。所以"写过没有"
    /// 是这条暂存自己的状态，不再靠"取走即销毁"来表达（那个做法会把跟进轮的
    /// 可见回复整条丢掉，2026-09-18 线上：她说"看到你发的照片"，因为那张照片是
    /// 她上一轮发的，而那一轮没进历史）。
    inbound_written: bool,
    /// 这一轮是不是**归 Core** 的（`visible_reply_allowed`）。
    ///
    /// 观察副本（Host 路为了让 Core 也看到而注入的那一份）是 false：它偶尔也会
    /// 真的说话（Mind 的 AgendaResume 会越过 Silent 基线），那次的回复必须写；
    /// 但它什么都没说时，这条消息的记忆归 Host 的观察流，Core 再写一份就是同一句
    /// 话落两份。所以区别只在 [`MemoryWriteback::record_silent_turn`] 里生效。
    core_owned: bool,
    /// Who said the inbound line (`PersonId`), not the current turn's user.
    speaker: Option<PersonId>,
    /// Group vs DM. `MemoryScope` cannot stand in for this: DMs also have a
    /// conversation id, and hydrate loads both Conversation and Person rows.
    conversation_kind: Option<ConversationKind>,
}

/// Speaker + conversation kind carried from ingress to the write.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct InboundAttribution {
    pub speaker: Option<PersonId>,
    pub conversation_kind: Option<ConversationKind>,
}

/// 一轮投递出去之后要写进长期记忆的那几行：入站行（第一次认领时）+ 她的回复。
#[derive(Debug, Clone, PartialEq)]
struct DeliveredMemory {
    scope: MemoryScope,
    lines: Vec<(String, DateTime<Utc>)>,
    reply: String,
    speaker: Option<PersonId>,
    conversation_kind: Option<ConversationKind>,
}

/// [`MemoryWriteback::claim_pending`] 的结果。
enum PendingClaim {
    /// 第一次认领：入站行还没写过，这条给你，连同她的回复一起写。
    Fresh {
        scope: MemoryScope,
        line: String,
        occurred_at: DateTime<Utc>,
        speaker: Option<PersonId>,
        conversation_kind: Option<ConversationKind>,
    },
    /// 同一个 `event_id` 的**后续轮**（工具轮之后的跟进轮）：入站行已经在写了，
    /// 这一轮只负责把她说的话补上。
    FollowUp { scope: MemoryScope },
    /// 没有暂存：主动消息（已知缺口）或进程重启后丢了暂存。
    Missing,
}

#[derive(Default)]
struct PendingTurns {
    entries: HashMap<EventId, PendingTurn>,
    sequence: u64,
}

/// Core 回合的入站暂存 + 落库。
pub(crate) struct MemoryWriteback {
    pending: Mutex<PendingTurns>,
    /// 沉默回合落档的每小时名额（按会话/人计），窗口是滑动的。
    silent_turns: Mutex<HashMap<MemoryScope, VecDeque<Instant>>>,
}

impl MemoryWriteback {
    fn new() -> Self {
        Self {
            pending: Mutex::new(PendingTurns::default()),
            silent_turns: Mutex::new(HashMap::new()),
        }
    }

    /// ingress 侧：把这一轮的入站行挂到事件上。
    ///
    /// 事件进 Core 之前调用。取用有两条互斥的收尾路径：投递成功 →
    /// [`Self::record_delivered_turn`]（对方说的 + 她回的），什么都没发出去 →
    /// [`Self::record_silent_turn`]（只留"她读到过"，且只对 `core_owned` 的回合）。
    pub(crate) fn stash_inbound(
        &self,
        event_id: EventId,
        scope: MemoryScope,
        line: String,
        occurred_at: DateTime<Utc>,
        core_owned: bool,
        attribution: InboundAttribution,
    ) {
        let Ok(mut pending) = self.pending.lock() else {
            // 锁中毒只可能是别的线程 panic 时留下的；记忆是尽力而为，不能反过来
            // 拖垮回复链路。
            kovi::log::warn!("Yunxi memory writeback stash is poisoned; skipping inbound line");
            return;
        };
        if pending.entries.len() >= MAX_PENDING_TURNS
            && let Some(oldest) = pending
                .entries
                .iter()
                .min_by_key(|(_, turn)| turn.sequence)
                .map(|(event_id, _)| *event_id)
        {
            pending.entries.remove(&oldest);
        }
        pending.sequence = pending.sequence.wrapping_add(1);
        let sequence = pending.sequence;
        pending.entries.insert(
            event_id,
            PendingTurn {
                scope,
                line,
                occurred_at,
                sequence,
                core_owned,
                inbound_written: false,
                speaker: attribution.speaker,
                conversation_kind: attribution.conversation_kind,
            },
        );
    }

    /// 投递侧：这一轮真的发出去了，把「对方说的 + 她回的」写进长期记忆。
    ///
    /// **一个回合可能跑多轮**（工具轮 + 跟进轮，共用同一个 `event_id`）：入站行只写
    /// 第一次，后面每一轮把她真正说出去的话补上。以前这里用"取走即销毁"表达"只写
    /// 一次"，于是跟进轮的可见回复整条丢掉——2026-09-18 线上就是这么让她把自己发的
    /// 照片说成"你发的"（那张照片不在她的历史里）。
    ///
    /// 没有暂存时：主动消息（已知缺口，见 `docs/yunxi-memory-v2-writeback.md`）保持安静；
    /// **手上明明有话说却没有暂存**才是异常，记一行 warn（以前它静默 `return`，所以
    /// 这个缺口在日志里完全看不见）。
    pub(crate) async fn record_delivered_turn(&self, event_id: EventId, reply: &str) {
        if !crate::config::get().memory().core_writeback_enabled() {
            return;
        }
        let Some(pair) = self.delivered_memory(event_id, reply) else {
            return;
        };
        let Some(store) = super::memory_store() else {
            kovi::log::warn!("Yunxi memory writeback skipped: memory store is unavailable");
            return;
        };
        for (line, occurred_at) in &pair.lines {
            match write_memory(
                store.as_ref(),
                pair.scope,
                line,
                MemoryKind::Conversation,
                WRITEBACK_IMPORTANCE,
                *occurred_at,
                writeback_line_tags(line, &pair.reply, pair.speaker, pair.conversation_kind),
                MindSource::Conversation,
            )
            .await
            {
                Ok(_) => {}
                Err(error) => kovi::log::warn!(
                    "Yunxi memory writeback failed: event_id={event_id} scope={:?} error={error}",
                    pair.scope
                ),
            }
        }
    }

    /// 这一轮投递出去之后要写进长期记忆的那几行（认领入站暂存；只算、不落库）。
    ///
    /// `None` = 没有可写的（没有暂存，或既没有入站行也没有回复）。
    fn delivered_memory(&self, event_id: EventId, reply: &str) -> Option<DeliveredMemory> {
        let reply = reply_line(reply);
        let claim = self.claim_pending(event_id);
        let scope = match &claim {
            PendingClaim::Fresh { scope, .. } | PendingClaim::FollowUp { scope } => *scope,
            PendingClaim::Missing => {
                if !reply.is_empty() {
                    kovi::log::warn!(
                        "Yunxi memory writeback skipped: no stashed inbound line for event_id={event_id} (her reply is not entering history)"
                    );
                }
                return None;
            }
        };
        let mut lines: Vec<(String, DateTime<Utc>)> = Vec::new();
        let (speaker, conversation_kind) = match claim {
            PendingClaim::Fresh {
                line,
                occurred_at,
                speaker,
                conversation_kind,
                ..
            } => {
                lines.push((line, occurred_at));
                (speaker, conversation_kind)
            }
            PendingClaim::FollowUp { .. } | PendingClaim::Missing => (None, None),
        };
        if !reply.is_empty() {
            lines.push((reply.clone(), Utc::now()));
        }
        (!lines.is_empty()).then_some(DeliveredMemory {
            scope,
            lines,
            reply,
            speaker,
            conversation_kind,
        })
    }

    /// 回合收尾时什么都没发出去。`yielded` = 这一轮是被推迟、等重投的点名：同一个
    /// 事件号还会再走一轮，入站暂存要原样留给那一轮与回复配对，不能在这里按
    /// "读过、没说"结掉。
    pub(crate) async fn settle_unanswered_turn(&self, event_id: EventId, yielded: bool) {
        if yielded {
            return;
        }
        self.record_silent_turn(event_id).await;
    }

    /// 回合结束了，但什么都没发出去：把入站行按"她读到过"落档。
    ///
    /// 与 [`Self::record_delivered_turn`] 的差别只有三条：没有回复行（她确实没说
    /// 过话，不能写进"她参与过的对话"）、重要度低一档（不与真实对话抢召回）、
    /// 吃每会话每小时的护栏（热闹的群不该把召回池冲淡）。没有暂存就是空操作，
    /// 所以主动消息天然不受影响。
    ///
    /// 观察副本（`core_owned=false`）直接跳过：那条消息 Host 的观察流已经记过，
    /// Core 再写一份就是同一句话落两份。
    pub(crate) async fn record_silent_turn(&self, event_id: EventId) {
        // 先取再判开关：入口已经关闭时暂存里不会有新条目，而已有的条目不该
        // 因为开关被关掉就永远留在暂存里等淘汰。
        let Some(turn) = self.take_pending(event_id) else {
            return;
        };
        if !turn.core_owned {
            return;
        }
        // `config::get()` 返回临时 Arc，先绑成局部变量再借用它的一节。
        let config = crate::config::get();
        let memory = config.memory();
        if !memory.core_writeback_enabled() || !memory.silent_turn_writeback_enabled() {
            return;
        }
        let limit = memory.silent_turn_hourly_limit();
        let Some(store) = super::memory_store() else {
            kovi::log::warn!("Yunxi silent turn memory skipped: memory store is unavailable");
            return;
        };
        // 名额在真的准备写之前才申领：存储不可用不该白白吃掉这一小时的额度。
        if !self.claim_silent_turn_slot(turn.scope, limit) {
            kovi::log::info!(
                "Yunxi silent turn memory skipped: event_id={event_id} scope={:?} reason=hourly_limit limit={limit}",
                turn.scope
            );
            return;
        }
        let importance = memory.silent_turn_importance();
        match write_memory(
            store.as_ref(),
            turn.scope,
            &turn.line,
            MemoryKind::Conversation,
            importance,
            turn.occurred_at,
            silent_turn_tags(turn.speaker, turn.conversation_kind),
            MindSource::Conversation,
        )
        .await
        {
            Ok(_) => kovi::log::info!(
                "Yunxi silent turn memory recorded: event_id={event_id} scope={:?} importance={importance}",
                turn.scope
            ),
            Err(error) => kovi::log::warn!(
                "Yunxi silent turn memory failed: event_id={event_id} scope={:?} error={error}",
                turn.scope
            ),
        }
    }

    /// 取走这一轮的入站暂存（投递与沉默两条收尾路径共用）。
    /// 认领这一轮的入站行（**第一次**才拿到），条目留在暂存里给同一轮的后续轮用。
    fn claim_pending(&self, event_id: EventId) -> PendingClaim {
        let Ok(mut pending) = self.pending.lock() else {
            kovi::log::warn!("Yunxi memory writeback stash is poisoned; skipping turn");
            return PendingClaim::Missing;
        };
        let Some(turn) = pending.entries.get_mut(&event_id) else {
            return PendingClaim::Missing;
        };
        if turn.inbound_written {
            return PendingClaim::FollowUp { scope: turn.scope };
        }
        turn.inbound_written = true;
        PendingClaim::Fresh {
            scope: turn.scope,
            line: turn.line.clone(),
            occurred_at: turn.occurred_at,
            speaker: turn.speaker,
            conversation_kind: turn.conversation_kind,
        }
    }

    /// 把这一轮的暂存丢掉（沉默那条路用：它写完整条就结束，不会再有后续轮）。
    fn take_pending(&self, event_id: EventId) -> Option<PendingTurn> {
        let Ok(mut pending) = self.pending.lock() else {
            kovi::log::warn!("Yunxi memory writeback stash is poisoned; skipping turn");
            return None;
        };
        pending.entries.remove(&event_id)
    }

    /// 申领一条"沉默回合落档"名额：同一会话每小时最多 `limit` 条。
    ///
    /// 检查与记账在同一把锁里完成，避免并发下超发。锁中毒时返回 `false`：记忆是
    /// 尽力而为，这条路径不该把回合拖垮。
    fn claim_silent_turn_slot(&self, scope: MemoryScope, limit: usize) -> bool {
        let Ok(mut grants) = self.silent_turns.lock() else {
            return false;
        };
        if grants.len() > MAX_SILENT_TURN_SCOPES {
            grants.clear();
        }
        let now = Instant::now();
        let window = Duration::from_secs(SILENT_TURN_WINDOW_SECS);
        let seen = grants.entry(scope).or_default();
        while seen
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= window)
        {
            seen.pop_front();
        }
        if seen.len() >= limit {
            return false;
        }
        seen.push_back(now);
        true
    }

    /// 暂存条数（诊断与测试用）。
    #[cfg(test)]
    fn pending_len(&self) -> usize {
        self.pending
            .lock()
            .map(|pending| pending.entries.len())
            .unwrap_or_default()
    }
}

/// 进程级实例，与 `memory_store()` / `relation_store()` 同一套注册方式。
static WRITEBACK: OnceLock<Arc<MemoryWriteback>> = OnceLock::new();

/// 幂等安装（重复调用返回同一实例）。
pub(crate) fn install() -> Arc<MemoryWriteback> {
    Arc::clone(WRITEBACK.get_or_init(|| Arc::new(MemoryWriteback::new())))
}

pub(crate) fn writeback() -> Option<Arc<MemoryWriteback>> {
    WRITEBACK.get().cloned()
}

/// 群聊入站行，与 V1 的 `group_chat` 语料同形：
/// `[HH:MM:SS] 群成员 QQ=<号码> 群名片="<名片>" QQ昵称="<昵称>": <正文>`（时间按本机时区渲染）。
///
/// **身份以 QQ 号为准，两张名字都只是显示**：群名片经常被改（有人会把自己改成群里
/// 另一个人的名字），QQ 昵称也可能改，两者还可能撞车。只记一张名字的话，长期记忆里
/// "某某说过什么"会张冠李戴，而且事后无法分辨。号是稳定的，所以三样都写。
///
/// 未设置的那张写空串（`群名片=""`）：**"没设"本身是信息**，用"未设置昵称"之类的
/// 哨兵塞进名字字段会被当成名字读。
pub(crate) fn group_inbound_line(
    user_id: i64,
    speaker: PersonId,
    names: &SenderNames,
    text: &str,
    at: DateTime<Utc>,
) -> String {
    format!(
        "[{}] 群成员 speaker_id={} QQ={} 群名片={} QQ昵称={}: {}",
        at.with_timezone(&Local).format("%H:%M:%S"),
        speaker,
        user_id,
        serde_json::Value::String(names.card.clone()),
        serde_json::Value::String(names.nickname.clone()),
        bounded_text(text)
    )
}

/// 私聊入站行，与 V1 的 `private_chat` 语料同形（同一份 JSON 形状）。
///
/// 与群聊同一条原则：QQ 号是身份，昵称只是显示（改个昵称不该变成"另一个人"）。
pub(crate) fn private_inbound_line(
    user_id: i64,
    speaker: PersonId,
    nickname: &str,
    text: &str,
) -> String {
    serde_json::json!({
        "消息类型": "私聊",
        "发送者": {
            "QQ号": user_id,
            "QQ昵称": nickname.trim(),
            "speaker_id": speaker.to_string(),
        },
        "正文": bounded_text(text),
    })
    .to_string()
}

fn writeback_line_tags(
    line: &str,
    reply: &str,
    speaker: Option<PersonId>,
    conversation_kind: Option<ConversationKind>,
) -> Vec<String> {
    if !reply.is_empty() && line == reply {
        let mut tags = vec![yunxi_core::OWN_OUTGOING_TAG.to_owned()];
        if let Some(tag) = conversation_kind.and_then(conversation_context_tag) {
            tags.push(tag.to_owned());
        }
        return tags;
    }
    attribution_tags(speaker, conversation_kind)
}

fn silent_turn_tags(
    speaker: Option<PersonId>,
    conversation_kind: Option<ConversationKind>,
) -> Vec<String> {
    let mut tags = vec![SILENT_TURN_TAG.to_owned()];
    tags.extend(attribution_tags(speaker, conversation_kind));
    tags
}

fn attribution_tags(
    speaker: Option<PersonId>,
    conversation_kind: Option<ConversationKind>,
) -> Vec<String> {
    let mut tags = Vec::new();
    if let Some(speaker) = speaker {
        tags.push(speaker_tag(speaker));
    }
    if let Some(tag) = conversation_kind.and_then(conversation_context_tag) {
        tags.push(tag.to_owned());
    }
    tags
}

/// Model-composed notes are not quotes. Stamp `context:*` and
/// `noted_during:<PersonId>`; reserve `speaker:` for inbound utterances.
fn model_note_tags(
    noted_during: Option<PersonId>,
    conversation_kind: Option<ConversationKind>,
) -> Vec<String> {
    let mut tags = Vec::new();
    if let Some(person_id) = noted_during {
        tags.push(noted_during_tag(person_id));
    }
    if let Some(tag) = conversation_kind.and_then(conversation_context_tag) {
        tags.push(tag.to_owned());
    }
    tags
}

/// 她说出去的话。与 V1 一致：一条回复（多段气泡由调用方用换行连接）。
/// 空回复返回空串，调用方据此决定不写这一条。
pub(crate) fn reply_line(reply: &str) -> String {
    let bounded = bounded_text(reply);
    if bounded.is_empty() {
        return String::new();
    }
    format!("芸汐: {bounded}")
}

/// Prompt-side stand-in for a line she already sent. Keeps the fact that she
/// replied without feeding the wording back as a style few-shot.
pub(crate) const OWN_REPLY_GIST: &str = "芸汐当时回过一句";

fn is_bot_authored_line(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("芸汐:") || line.starts_with("芸汐：") || line.starts_with("主动发起话题:")
}

/// Replace her own verbatim lines with a gist. Other speakers stay intact.
#[must_use]
pub(crate) fn gist_bot_authored_text(text: &str) -> String {
    let mut replaced = false;
    let mut lines = Vec::new();
    for line in text.lines() {
        if is_bot_authored_line(line) {
            replaced = true;
            lines.push(OWN_REPLY_GIST.to_owned());
        } else {
            lines.push(line.to_owned());
        }
    }
    if !replaced && is_bot_authored_line(text) {
        return OWN_REPLY_GIST.to_owned();
    }
    if text.ends_with('\n') && !lines.is_empty() {
        format!("{}\n", lines.join("\n"))
    } else {
        lines.join("\n")
    }
}

/// Memory injection: tagged own replies, or lines that look like her speech,
/// become a gist. User-authored memories are unchanged.
#[must_use]
pub(crate) fn gist_memory_for_prompt(memory: &Memory) -> String {
    if memory
        .tags()
        .iter()
        .any(|tag| tag == yunxi_core::OWN_OUTGOING_TAG)
    {
        return OWN_REPLY_GIST.to_owned();
    }
    let gisted = gist_bot_authored_text(memory.content());
    yunxi_core::format_memory_for_recall(memory, &gisted)
}

/// 群印象行：某位成员说话时的氛围与话题（群作用域的一条 `Conversation` 记忆）。
///
/// **为什么带上 `QQ=<号码>`**：群作用域里按人检索（`person_memory_keywords`）的关键词
/// 就是 `QQ=<号码>`，凭这个才能把"他说过的话/他此刻的氛围"筛出来。以前这里写的是
/// `成员 <号码>`，形式上是同一个信息、检索上却完全不可见（审计 A10）。
///
/// 两张名字这里不写：印象行描述的是氛围与话题，不是"谁说了什么"，多带名字只会让它
/// 看起来像一句引言。
pub(crate) fn group_impression_line(user_id: i64, atmosphere: &str, topics: &[String]) -> String {
    format!(
        "[群印象] 成员 QQ={} 说话时的氛围：{}；提到的话题：{}",
        user_id,
        if atmosphere.trim().is_empty() {
            "（无）"
        } else {
            atmosphere.trim()
        },
        if topics.is_empty() {
            "（无）".to_owned()
        } else {
            topics.join("、")
        },
    )
}

/// 收口正文长度。按字符截断，所以不会切坏多字节字符。
pub(crate) fn bounded_text(value: &str) -> String {
    value.trim().chars().take(MAX_TEXT_CHARS).collect()
}

/// 说话人的两张名字：**群名片**与 **QQ 昵称**。
///
/// 为什么要两张都给：群名片经常被改——有人会因为喜欢群里的张三而把自己也改成
/// "张三"。只把"名片优先的那一张"记进长期记忆，下一次她就只看到一个"张三"，
/// 分不出这是谁（用户 2026-09-16 指出）。两张都写、再加上行里的 QQ 号，才既能
/// 称呼对方、又能认出是谁。
///
/// 两张都**不作身份**：认人只比号（见 `CORE_MEMORY_IDENTITY_INSTRUCTION`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SenderNames {
    /// 群名片（私聊为空）。空串表示"没设"，不是"名字叫空"。
    pub(crate) card: String,
    /// QQ 昵称。
    pub(crate) nickname: String,
}

impl SenderNames {
    /// 从原始字段收集：各自收口（压空白、截 80 字），空的就空着。
    #[must_use]
    pub(crate) fn from_raw(card: Option<&str>, nickname: Option<&str>) -> Self {
        Self {
            card: normalized_name(card).unwrap_or_default(),
            nickname: normalized_name(nickname).unwrap_or_default(),
        }
    }

    /// 一个用于**显示**的名字：群名片优先，空则 QQ 昵称，两者都空才兜底。
    ///
    /// 只给"确实需要单个名字"的地方用（限流记账、回复对象标签）。**记忆行不要用它**
    /// ——那正是"只留一张名字"的旧错。
    #[must_use]
    pub(crate) fn display(&self) -> String {
        [self.card.as_str(), self.nickname.as_str()]
            .into_iter()
            .find(|value| !value.trim().is_empty())
            .map_or_else(|| "未设置昵称".to_string(), str::to_string)
    }

    /// Person-profile line: current group card first, QQ nickname secondary.
    /// Empty when both names are blank so we do not invent a label.
    #[must_use]
    pub(crate) fn addressing_context_line(&self) -> Option<String> {
        if self.card.is_empty() && self.nickname.is_empty() {
            return None;
        }
        Some(format!(
            "此刻称呼：群名片={}；QQ昵称={}。默认用当前群名片称呼对方，名片为空时再用 QQ 昵称。对方明确要求换叫法时按对方说的来。",
            serde_json::Value::String(self.card.clone()),
            serde_json::Value::String(self.nickname.clone()),
        ))
    }
}

/// 收口一张名字：压掉多余空白、最多 80 字；空/纯空白返回 `None`。
fn normalized_name(value: Option<&str>) -> Option<String> {
    let normalized = value
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(80)
        .collect::<String>();
    (!normalized.is_empty()).then_some(normalized)
}

/// 说话人的显示名：**群名片优先，空值退回昵称**，两者都没有才兜底。
///
/// 注意"空字符串"不是"没有"：QQ 上报的名片常常是 `Some("")`（没设群名片），
/// 直接 `card.or(nickname)` 会挑中那个空串，最后记成"未设置昵称"——线上第一轮
/// 写入就踩了这个坑。
pub(crate) fn sender_label(card: Option<&str>, nickname: Option<&str>) -> String {
    SenderNames::from_raw(card, nickname).display()
}

/// `source` 是**必填**参数，不是在这里按 kind 猜的默认值：来源决定这条记忆日后被
/// 引用时算哪一档证据（0.9 / 0.7 / …），猜错就等于悄悄改了证据强度。每个调用点都
/// 知道自己的内容从哪来，让它自己说。
///
/// 加上 `source` 就撞上 clippy 的参数门槛（8/7）。用豁免而不是打包成一个结构体：
/// 这几个参数各自独立、没有天然分组，与本仓库其它构造点一致（`SelfModel::new`、
/// `ProactiveCandidate::new` 同样如此）。
#[allow(clippy::too_many_arguments)]
async fn write_memory(
    store: &dyn MemoryStore,
    scope: MemoryScope,
    content: &str,
    kind: MemoryKind,
    importance: u8,
    occurred_at: DateTime<Utc>,
    tags: impl IntoIterator<Item = impl AsRef<str>>,
    source: MindSource,
) -> Result<Memory, yunxi_core::MemoryStoreError> {
    // 渲染后的正文（含 JSON 结构）也必须落在记忆的限额内，否则 `MemoryDraft::new`
    // 会整条拒绝——那样丢的是一条记忆，而不是被截断的正文。这里宁可显式跳过并留痕。
    if content.chars().count() > MAX_MEMORY_CONTENT_CHARS
        || content.len() > MAX_MEMORY_CONTENT_BYTES
    {
        return Err(yunxi_core::MemoryStoreError::InvalidRequest {
            reason: format!(
                "rendered memory line exceeds limits: chars={} bytes={}",
                content.chars().count(),
                content.len()
            ),
        });
    }
    let draft = MemoryDraft::new(scope, kind, content, occurred_at)
        .and_then(|draft| draft.with_importance(importance))
        .and_then(|draft| draft.with_tags(tags.into_iter().map(|tag| tag.as_ref().to_owned())))
        .map_err(|error| yunxi_core::MemoryStoreError::InvalidRequest {
            reason: error.to_string(),
        })?
        .with_source(source);
    store.remember(&draft).await
}

/// 往 Core 的长期记忆里写一条**属于某个人**的记忆（按 QQ 号解析成 person 作用域）。
///
/// 给"发生在别处、但内容属于这个人"的事实用——目前是通话记录。**必须写进 Core 的
/// 记忆库**：生产回复路径读的是它，而 legacy 那份只服务旧路径（Core 侧的兼容读路径
/// 按台账 §15 已删）。只写 legacy 的后果就是"刚通过电话，她一点都不记得"
/// （2026-09-16 用户实测：私聊与群聊都问不出来）。
pub(crate) async fn remember_person_memory(
    user_id: i64,
    content: &str,
    kind: MemoryKind,
    importance: u8,
    tags: &[&str],
) -> anyhow::Result<()> {
    let identities = super::identity_store()
        .ok_or_else(|| anyhow::anyhow!("身份存储不可用，无法归属这条记忆"))?;
    let external = super::qq::person(user_id)?;
    let person_id = identities.resolve_external_identity(&external).await?;
    let store = super::memory_store().ok_or_else(|| anyhow::anyhow!("记忆存储不可用"))?;
    let mut tags: Vec<String> = tags.iter().map(|tag| (*tag).to_owned()).collect();
    if !tags
        .iter()
        .any(|tag| tag == yunxi_core::CONTEXT_DIRECT_TAG || tag == yunxi_core::CONTEXT_GROUP_TAG)
    {
        tags.push(yunxi_core::CONTEXT_DIRECT_TAG.to_owned());
    }
    write_memory(
        store.as_ref(),
        MemoryScope::Person(person_id),
        content,
        kind,
        importance,
        Utc::now(),
        tags,
        MindSource::Conversation,
    )
    .await?;
    Ok(())
}

/// 一条长期要求归谁。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StandingRequirementOwner {
    /// 这一轮的发言人（Core 事件里就有他，任何会话类型都拿得到）。
    Speaker(PersonId),
    /// 没有发言人，但投递目标本身就是一个人（私聊）：用这个 QQ 号去解析。
    PrivatePeer(i64),
}

/// **"是谁说的"**：长期要求必须挂到人身上，所以这一步不能含糊。
///
/// - 有发言人：就是他（群聊也一样——那正是修掉的那个洞：以前按投递目标存成**会话**作用域，
///   而档案块读的是人作用域，群里说的"以后叫我小明"于是永远不进档案）；
/// - 没有发言人但目标是私聊：投递目标就是那个人；
/// - 群里又没有发言人（她主动发起的回合）：**拒绝**，而不是退回会话作用域——宁可这一条不写，
///   也不要让"这个群的要求"冒充"他的要求"。
fn standing_requirement_owner(
    speaker_person_id: Option<PersonId>,
    destination: crate::model::MessageDestination,
) -> Result<StandingRequirementOwner, String> {
    match (speaker_person_id, destination) {
        (Some(person_id), _) => Ok(StandingRequirementOwner::Speaker(person_id)),
        (None, crate::model::MessageDestination::Private(user_id)) => {
            Ok(StandingRequirementOwner::PrivatePeer(user_id))
        }
        (None, crate::model::MessageDestination::Group(_)) => {
            Err("这条长期要求需要知道是谁说的，本轮没有发言人".to_string())
        }
    }
}

/// 执行 `memory.remember`：把模型写下的内容落进长期记忆。
///
/// 作用域只能由宿主推出来，模型无法指定——否则它可以往任意私聊对象或群里写记忆。
/// 返回值是给模型看的回执（成功或失败原因都会进对话）。
///
/// **长期要求（`kind=profile`）不在这里定策略**：作用域（人）、类别、重要度（保护阈值）、
/// 同 subject 覆盖，全在 `yunxi_core::remember_standing_requirement` 里。宿主只负责回答
/// "**是谁说的**"（`speaker_person_id`，来自 Core 事件的发言人），因为那是平台的事。
pub(crate) async fn remember_model_memory(
    destination: crate::model::MessageDestination,
    speaker_person_id: Option<PersonId>,
    request: yunxi_core::MemoryRequest,
    encoding: Option<yunxi_core::EncodingStrength>,
) -> Result<String, String> {
    let Some(store) = super::memory_store() else {
        return Err("记忆存储不可用".to_string());
    };
    if request.kind() == MemoryKind::Profile {
        let person_id = match standing_requirement_owner(speaker_person_id, destination)? {
            StandingRequirementOwner::Speaker(person_id) => person_id,
            StandingRequirementOwner::PrivatePeer(user_id) => super::person_id_for_qq(user_id)
                .await
                .ok_or_else(|| "这条长期要求归不到人：身份存储不可用".to_string())?,
        };
        let Some(subject) = request.subject() else {
            return Err("长期要求需要一个 subject（例如“称呼”）".to_string());
        };
        let written = yunxi_core::remember_standing_requirement(
            store.as_ref(),
            person_id,
            subject,
            request.content(),
            Utc::now(),
        )
        .await
        .map_err(|error| format!("写入失败: {error}"))?;
        // 留痕：长期要求会**每轮**出现在她面前，改口与覆盖必须可追。
        println!(
            "[INFO] 模型自记长期要求 person={person_id} subject={subject:?} importance={}: {}",
            written.importance(),
            written.content()
        );
        return Ok(format!(
            "已记住长期要求（{subject}，重要度 {}）：{}",
            written.importance(),
            written.content()
        ));
    }

    let scope = model_memory_scope(destination).await?;
    // **重要度由 Core 的编码判据定，模型只给内容。** 没有判据就不写——
    // 退回某个默认值等于让"她记得住什么"重新变成一个拍出来的数。
    let Some(strength) = encoding else {
        return Err("这一轮没有 Core 的记忆编码判据，不写".to_string());
    };
    let Some(draft) = request
        .encoded_draft(scope, Utc::now(), strength)
        .map_err(|error| format!("记忆内容不可用：{error}"))?
    else {
        // Core 判过：这件事不值得进长期记忆。模型想记也不行。
        return Ok("这件事不值得长期记住，没写。".to_string());
    };
    let conversation_kind = match destination {
        crate::model::MessageDestination::Private(_) => Some(ConversationKind::Direct),
        crate::model::MessageDestination::Group(_) => Some(ConversationKind::Group),
    };
    let draft = draft
        .with_tags(model_note_tags(speaker_person_id, conversation_kind))
        .map_err(|error| format!("记忆标签不可用：{error}"))?;
    let written = store
        .remember(&draft)
        .await
        .map_err(|error| format!("写入失败: {error}"))?;
    // 留痕：她能自己记什么、记成什么重要度，是这类"模型自主写入"最需要可审计的部分。
    println!(
        "[INFO] 模型自记记忆 scope={:?} kind={:?} importance={}: {}",
        scope,
        request.kind(),
        written.importance(),
        request.content()
    );
    Ok(format!(
        "已记住（{}，重要度 {}）：{}",
        model_kind_label(request.kind()),
        written.importance(),
        request.content()
    ))
}

async fn model_memory_scope(
    destination: crate::model::MessageDestination,
) -> Result<MemoryScope, String> {
    let identities = super::identity_store().ok_or_else(|| "身份存储不可用".to_string())?;
    match destination {
        crate::model::MessageDestination::Private(user_id) => {
            let external = super::qq::person(user_id).map_err(|error| error.to_string())?;
            let person_id = identities
                .resolve_external_identity(&external)
                .await
                .map_err(|error| error.to_string())?;
            Ok(MemoryScope::Person(person_id))
        }
        crate::model::MessageDestination::Group(group_id) => {
            let external = super::qq::group(group_id).map_err(|error| error.to_string())?;
            let conversation_id = identities
                .resolve_external_conversation(&external)
                .await
                .map_err(|error| error.to_string())?;
            Ok(MemoryScope::Conversation(conversation_id))
        }
    }
}

const fn model_kind_label(kind: MemoryKind) -> &'static str {
    match kind {
        MemoryKind::Fact => "事实",
        MemoryKind::Preference => "偏好",
        MemoryKind::Event => "事件",
        MemoryKind::Conversation => "对话",
        MemoryKind::Profile => "档案",
        MemoryKind::Emotion => "情绪",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use yunxi_core::{
        CONTEXT_DIRECT_TAG, CONTEXT_GROUP_TAG, ConversationId, PersonId, speaker_tag,
    };

    fn test_speaker() -> PersonId {
        PersonId::from_uuid(uuid::Uuid::from_u128(0x000a_11ce))
    }

    fn other_speaker() -> PersonId {
        PersonId::from_uuid(uuid::Uuid::from_u128(0x_b0b))
    }

    /// 2026-09-13 18:54:08 +08:00。
    fn at(hour: u32, minute: u32) -> DateTime<Utc> {
        Local
            .with_ymd_and_hms(2026, 9, 13, hour, minute, 0)
            .single()
            .expect("有效时间")
            .with_timezone(&Utc)
    }

    /// 长期要求必须挂到人身上：群聊里说的也归**说话的那个人**，没有发言人就不写。
    #[test]
    fn a_standing_requirement_is_owned_by_the_speaker_not_by_the_destination() {
        let speaker = PersonId::new();
        let group = crate::model::MessageDestination::Group(9_372_001);
        let private = crate::model::MessageDestination::Private(9_372_002);

        // 群聊里有发言人 → 归他本人（这就是修掉的那个洞）。
        assert_eq!(
            super::standing_requirement_owner(Some(speaker), group),
            Ok(StandingRequirementOwner::Speaker(speaker))
        );
        // 没有发言人但是私聊 → 投递目标就是那个人。
        assert_eq!(
            super::standing_requirement_owner(None, private),
            Ok(StandingRequirementOwner::PrivatePeer(9_372_002))
        );
        // 群里又没有发言人 → 拒绝，而不是记成"这个群的要求"。
        assert!(
            super::standing_requirement_owner(None, group).is_err(),
            "群里没有发言人时不许退回会话作用域——那正是她忘记的那个形态"
        );
    }

    #[test]
    fn addressing_context_prefers_the_group_card() {
        let names = SenderNames::from_raw(Some("群里的名片"), Some("QQ上的昵称"));
        let line = names.addressing_context_line().expect("names present");
        assert!(line.contains("群名片=\"群里的名片\""), "{line}");
        assert!(line.contains("QQ昵称=\"QQ上的昵称\""), "{line}");
        assert!(line.contains("默认用当前群名片"), "{line}");
        assert!(
            SenderNames::from_raw(None, None)
                .addressing_context_line()
                .is_none()
        );
    }

    #[test]
    fn own_reply_writeback_is_tagged_for_recall_exclusion() {
        let reply = reply_line("刚才那句叫错了");
        assert_eq!(
            super::writeback_line_tags(&reply, &reply, None, None),
            vec![yunxi_core::OWN_OUTGOING_TAG.to_owned()]
        );
        let inbound = group_inbound_line(
            1,
            test_speaker(),
            &SenderNames::from_raw(Some("名片"), Some("昵称")),
            "更正一下",
            at(16, 0),
        );
        let inbound_tags = super::writeback_line_tags(
            &inbound,
            &reply,
            Some(test_speaker()),
            Some(ConversationKind::Group),
        );
        assert!(
            !inbound_tags
                .iter()
                .any(|tag| tag == yunxi_core::OWN_OUTGOING_TAG),
            "inbound lines must not carry own_reply: {inbound_tags:?}"
        );
        assert!(
            inbound_tags.contains(&speaker_tag(test_speaker())),
            "{inbound_tags:?}"
        );
        assert!(
            inbound_tags.iter().any(|tag| tag == CONTEXT_GROUP_TAG),
            "{inbound_tags:?}"
        );
    }

    #[test]
    fn group_lines_carry_both_names_and_the_stable_qq_id() {
        let names = SenderNames::from_raw(Some("月月（叉腰！）"), Some("不忻"));
        let speaker = test_speaker();
        let line = group_inbound_line(
            2_503_880_869,
            speaker,
            &names,
            " 竟然知道村八分嘛 ",
            at(18, 54),
        );
        assert_eq!(
            line,
            format!(
                "[18:54:00] 群成员 speaker_id={speaker} QQ=2503880869 群名片=\"月月（叉腰！）\" QQ昵称=\"不忻\": 竟然知道村八分嘛"
            )
        );
    }

    /// 用户 2026-09-16 的场景：他把群名片改成群里另一个人的名字（张三），
    /// 好让长期记忆里"某某说过什么"还能分清是谁。
    ///
    /// 判据是**两张名字与号同时在场**：只留一张（旧写法是"名片优先"的那一张）时，
    /// 下一次她只会看到一个"张三"，分不出说话的到底是号 111 还是那个真的张三。
    #[test]
    fn a_borrowed_group_card_cannot_hide_who_spoke() {
        let names = SenderNames::from_raw(Some("张三"), Some("张三"));
        let line = group_inbound_line(111, test_speaker(), &names, "在吗", at(9, 0));
        assert!(line.contains("QQ=111"), "{line}");
        assert!(
            line.contains(&format!("speaker_id={}", test_speaker())),
            "{line}"
        );
        assert!(line.contains("群名片=\"张三\""), "{line}");
        assert!(line.contains("QQ昵称=\"张三\""), "{line}");

        // 没设名片时留空串，而不是把昵称顶替进名片字段——顶替会让两栏看起来一样，
        // 事后就分不出"他当时到底设没设名片"。
        let no_card = SenderNames::from_raw(Some(""), Some("不忻"));
        let line = group_inbound_line(222, test_speaker(), &no_card, "在吗", at(9, 0));
        assert!(line.contains("群名片=\"\""), "{line}");
        assert!(line.contains("QQ昵称=\"不忻\""), "{line}");
    }

    /// 群印象行也必须带号：按人检索的关键词就是 `QQ=<号码>`（审计 A10）。
    ///
    /// 这条钉的是**检索可见性**，不是文案：以前这里写 `成员 <号码>`，看着同样是"记了是谁"，
    /// 但按人检索用的是 `QQ=<号码>` 这个词，于是这条记忆永远搜不到。
    #[test]
    fn group_impressions_carry_the_identity_marker() {
        let line = group_impression_line(111, "轻松", &["游戏".to_owned(), "考试".to_owned()]);
        assert!(line.contains("QQ=111"), "{line}");
        assert!(line.contains("轻松"), "{line}");
        assert!(line.contains("游戏、考试"), "{line}");
        // 没有氛围或话题时写"（无）"，而不是留一个空槽让读的人自己猜。
        let empty = group_impression_line(222, "   ", &[]);
        assert!(empty.contains("QQ=222"), "{empty}");
        assert!(empty.contains("氛围：（无）"), "{empty}");
        assert!(empty.contains("话题：（无）"), "{empty}");
    }

    #[test]
    fn private_lines_keep_the_json_shape_and_strip_padding() {
        let speaker = test_speaker();
        let line = private_inbound_line(3_052_405_886, speaker, "云深不知处", " speak English ");
        let value: serde_json::Value = serde_json::from_str(&line).expect("应是 JSON");
        assert_eq!(value["消息类型"], "私聊");
        assert_eq!(value["发送者"]["QQ昵称"], "云深不知处");
        assert_eq!(value["发送者"]["QQ号"], 3_052_405_886_i64);
        assert_eq!(value["发送者"]["speaker_id"], speaker.to_string());
        assert_eq!(value["正文"], "speak English");
    }

    #[test]
    fn reply_lines_are_prefixed_with_her_name_and_empty_stays_empty() {
        assert_eq!(reply_line(" 怎么啦，七七？ "), "芸汐: 怎么啦，七七？");
        assert!(reply_line("   ").is_empty());
    }

    #[test]
    fn bot_authored_lines_are_gisted_instead_of_injected_verbatim() {
        let verbatim = "芸汐: 七七，这是又怎么啦呀";
        let gisted = gist_bot_authored_text(verbatim);
        assert_eq!(gisted, OWN_REPLY_GIST);
        assert!(!gisted.contains("七七，这是又"));
        assert!(!gisted.contains("怎么啦"));

        let mixed = "QQ=1 群名片=七七：今天好累\n芸汐: 七七，这是又怎么啦呀\nQQ=2：哈哈";
        let mixed_gisted = gist_bot_authored_text(mixed);
        assert!(mixed_gisted.contains("QQ=1 群名片=七七：今天好累"));
        assert!(mixed_gisted.contains("QQ=2：哈哈"));
        assert!(mixed_gisted.contains(OWN_REPLY_GIST));
        assert!(!mixed_gisted.contains("这是又怎么啦"));

        let proactive = gist_bot_authored_text("主动发起话题: 你们还在吗");
        assert_eq!(proactive, OWN_REPLY_GIST);
        assert!(!proactive.contains("你们还在吗"));

        let draft = MemoryDraft::new(
            MemoryScope::Global,
            MemoryKind::Conversation,
            "七七，这是又怎么啦呀",
            Utc::now(),
        )
        .expect("draft")
        .with_tags([yunxi_core::OWN_OUTGOING_TAG])
        .expect("tag");
        let tagged =
            Memory::from_draft(yunxi_core::MemoryId::new(), &draft, Utc::now()).expect("memory");
        let tagged_gisted = gist_memory_for_prompt(&tagged);
        assert_eq!(tagged_gisted, OWN_REPLY_GIST);
        assert!(!tagged_gisted.contains("七七"));

        let user_draft = MemoryDraft::new(
            MemoryScope::Global,
            MemoryKind::Conversation,
            "QQ=1 群名片=七七：今天好累",
            Utc::now(),
        )
        .expect("user draft");
        let user = Memory::from_draft(yunxi_core::MemoryId::new(), &user_draft, Utc::now())
            .expect("user memory");
        let gisted = gist_memory_for_prompt(&user);
        assert!(gisted.contains("QQ=1 群名片=七七：今天好累"), "{gisted}");
        assert!(
            gisted.contains(yunxi_core::UNKNOWN_CONTEXT_LABEL),
            "{gisted}"
        );
        assert!(gisted.contains(yunxi_core::UNLABELED_SPEAKER), "{gisted}");
    }

    #[test]
    fn gist_keeps_the_original_group_speaker_not_the_current_one() {
        let alice = test_speaker();
        let bob = other_speaker();
        let draft = MemoryDraft::new(
            MemoryScope::Conversation(ConversationId::new()),
            MemoryKind::Conversation,
            "我喜欢爵士",
            Utc::now(),
        )
        .expect("draft")
        .with_tags([speaker_tag(alice), CONTEXT_GROUP_TAG.to_owned()])
        .expect("tags");
        let memory =
            Memory::from_draft(yunxi_core::MemoryId::new(), &draft, Utc::now()).expect("memory");
        let rendered = gist_memory_for_prompt(&memory);
        assert!(rendered.contains("群聊"), "{rendered}");
        assert!(
            rendered.contains(&format!("speaker_id={alice}")),
            "{rendered}"
        );
        assert!(rendered.contains("我喜欢爵士"), "{rendered}");
        assert!(
            !rendered.contains(&bob.to_string()),
            "current speaker must not replace the author: {rendered}"
        );
    }

    #[test]
    fn stash_preserves_speaker_and_conversation_kind_for_write_tags() {
        let writeback = MemoryWriteback::new();
        let event_id = EventId::new();
        let speaker = test_speaker();
        writeback.stash_inbound(
            event_id,
            MemoryScope::Person(speaker),
            "私聊里只有我说过这句话".to_string(),
            Utc::now(),
            true,
            InboundAttribution {
                speaker: Some(speaker),
                conversation_kind: Some(ConversationKind::Direct),
            },
        );
        match writeback.claim_pending(event_id) {
            PendingClaim::Fresh {
                speaker: claimed,
                conversation_kind,
                ..
            } => {
                assert_eq!(claimed, Some(speaker));
                assert_eq!(conversation_kind, Some(ConversationKind::Direct));
            }
            _ => panic!("expected fresh claim"),
        }
        let inbound_tags = super::writeback_line_tags(
            "私聊里只有我说过这句话",
            "芸汐: 嗯",
            Some(speaker),
            Some(ConversationKind::Direct),
        );
        assert!(
            inbound_tags.contains(&speaker_tag(speaker)),
            "{inbound_tags:?}"
        );
        assert!(
            inbound_tags.iter().any(|tag| tag == CONTEXT_DIRECT_TAG),
            "{inbound_tags:?}"
        );
        assert!(
            !inbound_tags
                .iter()
                .any(|tag| tag == yunxi_core::OWN_OUTGOING_TAG),
            "own_reply is only on the reply: {inbound_tags:?}"
        );
        let reply_tags = super::writeback_line_tags(
            "芸汐: 嗯",
            "芸汐: 嗯",
            Some(speaker),
            Some(ConversationKind::Direct),
        );
        assert!(
            reply_tags
                .iter()
                .any(|tag| tag == yunxi_core::OWN_OUTGOING_TAG),
            "{reply_tags:?}"
        );
        assert!(
            reply_tags.iter().any(|tag| tag == CONTEXT_DIRECT_TAG),
            "{reply_tags:?}"
        );
        assert!(
            !reply_tags.contains(&speaker_tag(speaker)),
            "reply is not a quote of the current user: {reply_tags:?}"
        );
        assert!(
            !inbound_tags.iter().any(|tag| tag == CONTEXT_GROUP_TAG),
            "{inbound_tags:?}"
        );
    }

    #[test]
    fn model_notes_use_noted_during_not_speaker() {
        let speaker = test_speaker();
        let tags = super::model_note_tags(Some(speaker), Some(ConversationKind::Group));
        assert!(
            tags.contains(&yunxi_core::noted_during_tag(speaker)),
            "{tags:?}"
        );
        assert!(tags.iter().any(|tag| tag == CONTEXT_GROUP_TAG), "{tags:?}");
        assert!(
            !tags.contains(&speaker_tag(speaker)),
            "model-composed notes are not quotes: {tags:?}"
        );
    }

    /// 名片是空串（没设群名片）时，**显示名**要退回昵称。
    ///
    /// 这条只管"需要一个名字"的地方（限流记账、回复对象标签）。记忆行不用它——
    /// 那里两张名字各写各的，空名片就写空串。
    #[test]
    fn empty_group_card_falls_back_to_nickname() {
        assert_eq!(sender_label(Some(""), Some("不忻")), "不忻");
        assert_eq!(sender_label(Some("   "), Some("不忻")), "不忻");
        assert_eq!(sender_label(Some(" 七七铺 "), Some("不忻")), "七七铺");
        assert_eq!(sender_label(None, Some("不忻")), "不忻");
        assert_eq!(sender_label(Some(""), Some("")), "未设置昵称");
        assert_eq!(sender_label(None, None), "未设置昵称");
    }

    /// 截断只能截正文，不能把 JSON 结构切坏——切坏了这条记忆会连读都读不出来。
    #[test]
    fn over_long_text_is_truncated_before_rendering() {
        let long = "芸".repeat(MAX_TEXT_CHARS + 500);
        let names = SenderNames::from_raw(Some("某人"), Some("某人"));
        let group = group_inbound_line(1_234_567, test_speaker(), &names, &long, at(9, 0));
        assert_eq!(group.matches('芸').count(), MAX_TEXT_CHARS);

        let private = private_inbound_line(1_234_567, test_speaker(), "某人", &long);
        let value: serde_json::Value = serde_json::from_str(&private).expect("截断后仍是合法 JSON");
        assert_eq!(
            value["正文"].as_str().expect("正文").chars().count(),
            MAX_TEXT_CHARS
        );

        // 最坏情况（正文全是需要转义的引号与换行）也要留在记忆的字节限额内。
        let hostile = "\"\\\n".repeat(MAX_TEXT_CHARS);
        let hostile_names = SenderNames::from_raw(Some("某人"), Some("某人"));
        for line in [
            group_inbound_line(
                1_234_567,
                test_speaker(),
                &hostile_names,
                &hostile,
                at(9, 0),
            ),
            private_inbound_line(1_234_567, test_speaker(), "某人", &hostile),
            reply_line(&hostile),
        ] {
            assert!(
                line.chars().count() <= MAX_MEMORY_CONTENT_CHARS,
                "chars={}",
                line.chars().count()
            );
            assert!(
                line.len() <= MAX_MEMORY_CONTENT_BYTES,
                "bytes={}",
                line.len()
            );
        }
    }

    #[test]
    fn stash_is_bounded_and_evicts_the_oldest() {
        let writeback = MemoryWriteback::new();
        let oldest = EventId::new();
        writeback.stash_inbound(
            oldest,
            MemoryScope::Global,
            "old".to_string(),
            Utc::now(),
            true,
            InboundAttribution::default(),
        );
        for _ in 0..MAX_PENDING_TURNS {
            writeback.stash_inbound(
                EventId::new(),
                MemoryScope::Global,
                "new".to_string(),
                Utc::now(),
                true,
                InboundAttribution::default(),
            );
        }
        assert_eq!(writeback.pending_len(), MAX_PENDING_TURNS);
        let pending = writeback.pending.lock().expect("锁可用");
        assert!(
            !pending.entries.contains_key(&oldest),
            "最早的一条应该先被淘汰"
        );
    }

    /// **同一回合的后续轮也要拿得到自己的那一条。**
    ///
    /// 一个回合会跑多轮（工具轮 + 跟进轮，共用 `event_id`）：第一轮认领入站行，
    /// 跟进轮真正发出可见回复时必须还能认领到——否则那句回复**整条丢掉**。
    /// 2026-09-18 线上：她 15:39:43 发的照片（工具轮的跟进轮）没进历史，下一轮
    /// 她便把自己发的照片说成"你发的"。
    #[test]
    fn a_follow_up_round_still_claims_its_own_reply() {
        let writeback = MemoryWriteback::new();
        let event_id = EventId::new();
        writeback.stash_inbound(
            event_id,
            MemoryScope::Global,
            "对方说的话".to_string(),
            Utc::now(),
            true,
            InboundAttribution::default(),
        );

        match writeback.claim_pending(event_id) {
            PendingClaim::Fresh { line, .. } => assert_eq!(line, "对方说的话"),
            _ => panic!("第一轮应该认领到入站行"),
        }
        // 跟进轮：入站行不再重复给，但**必须不是 Missing**——不然那句回复写不出去。
        assert!(
            matches!(
                writeback.claim_pending(event_id),
                PendingClaim::FollowUp { .. }
            ),
            "同一 event 的后续轮要能继续认领"
        );
        assert!(
            matches!(
                writeback.claim_pending(event_id),
                PendingClaim::FollowUp { .. }
            ),
            "多轮之后仍然有效（一个回合可以有三轮以上）"
        );
        // 没暂存过的 event 才是 Missing。
        assert!(matches!(
            writeback.claim_pending(EventId::new()),
            PendingClaim::Missing
        ));
    }

    /// 沉默那条路仍然"取走即销毁"：投递与沉默是两条互斥的收尾路径，
    /// 谁先取到谁写，取过之后不能再被另一条路径取一次，否则同一轮会被写两遍。
    #[test]
    fn taking_a_pending_turn_consumes_it_exactly_once() {
        let writeback = MemoryWriteback::new();
        let event_id = EventId::new();
        writeback.stash_inbound(
            event_id,
            MemoryScope::Global,
            "行".to_string(),
            Utc::now(),
            true,
            InboundAttribution::default(),
        );
        assert!(writeback.take_pending(event_id).is_some());
        assert!(writeback.take_pending(event_id).is_none());
    }

    /// 被推迟的点名：让出的那一轮收尾时不能把入站行按"读过、没说"结掉，重投那一轮
    /// （同一个事件号）投递出去后，写进长期记忆的那一对与第一次就答时一模一样。
    #[test]
    fn a_deferred_mention_stores_the_same_memory_pair_as_a_first_attempt() {
        let runtime = kovi::tokio::runtime::Runtime::new().expect("应创建测试运行时");
        let writeback = MemoryWriteback::new();
        let scope = MemoryScope::Conversation(yunxi_core::ConversationId::new());
        let attribution = InboundAttribution {
            speaker: Some(PersonId::new()),
            conversation_kind: Some(ConversationKind::Group),
        };
        let inbound_at = Utc::now();
        let stash = |event_id| {
            writeback.stash_inbound(
                event_id,
                scope,
                "七七: @芸汐 明天几点集合".to_string(),
                inbound_at,
                true,
                attribution,
            );
        };
        let first_attempt = EventId::new();
        let deferred = EventId::new();
        let settled_as_silent = EventId::new();
        stash(first_attempt);
        stash(deferred);
        stash(settled_as_silent);

        runtime.block_on(writeback.settle_unanswered_turn(deferred, true));
        let expected = writeback
            .delivered_memory(first_attempt, "八点，别迟到")
            .expect("第一次就答：入站行 + 回复");
        let retried = writeback
            .delivered_memory(deferred, "八点，别迟到")
            .expect("重投那一轮必须还能拿到原来的入站行");
        assert_eq!(retried.scope, expected.scope);
        assert_eq!(retried.speaker, expected.speaker);
        assert_eq!(retried.conversation_kind, expected.conversation_kind);
        assert_eq!(retried.reply, expected.reply);
        let texts = |memory: &DeliveredMemory| {
            memory
                .lines
                .iter()
                .map(|(line, _)| line.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            texts(&retried),
            texts(&expected),
            "同样的一对：原入站行 + 她的回复"
        );
        assert_eq!(
            retried.lines[0], expected.lines[0],
            "入站行连时间都是原消息的，不是重投那一刻"
        );

        // 旧行为：让出那一轮按沉默结掉，重投之后她的回复就配不上入站行了。
        runtime.block_on(writeback.settle_unanswered_turn(settled_as_silent, false));
        assert!(
            writeback
                .delivered_memory(settled_as_silent, "八点，别迟到")
                .is_none()
        );
    }

    #[test]
    fn observation_copies_do_not_leave_a_silent_turn_memory() {
        // 观察副本（Host 路注入的那一份）什么都没说时不该落档：那条消息的记忆归
        // Host 的观察流，Core 再写一份就是同一句话落两份。判据是它连"每小时名额"
        // 都不该动——名额只服务于真的会落档的回合。
        let writeback = MemoryWriteback::new();
        let group = MemoryScope::Conversation(yunxi_core::ConversationId::new());
        let event_id = EventId::new();
        writeback.stash_inbound(
            event_id,
            group,
            "行".to_string(),
            Utc::now(),
            false,
            InboundAttribution::default(),
        );
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(writeback.record_silent_turn(event_id));
        assert!(
            !writeback
                .silent_turns
                .lock()
                .expect("锁可用")
                .contains_key(&group),
            "观察副本不该占用沉默回合的名额"
        );
        assert!(
            writeback.take_pending(event_id).is_none(),
            "取过的暂存不该留在表里"
        );
    }

    #[test]
    fn silent_turn_slots_are_capped_per_scope() {
        // 护栏按作用域计：同一群第 limit+1 条不再落档，另一个群不受影响。
        let writeback = MemoryWriteback::new();
        let group = MemoryScope::Conversation(yunxi_core::ConversationId::new());
        let other = MemoryScope::Conversation(yunxi_core::ConversationId::new());
        assert!(writeback.claim_silent_turn_slot(group, 2));
        assert!(writeback.claim_silent_turn_slot(group, 2));
        assert!(
            !writeback.claim_silent_turn_slot(group, 2),
            "同一会话超过上限后不该再放行"
        );
        assert!(
            writeback.claim_silent_turn_slot(other, 2),
            "护栏是每会话的，别的会话不该被连坐"
        );
    }

    #[test]
    fn expired_silent_turn_slots_are_recycled() {
        // 窗口是滑动的：一小时前的名额不该继续占着。
        let writeback = MemoryWriteback::new();
        let group = MemoryScope::Conversation(yunxi_core::ConversationId::new());
        let expired = Instant::now()
            .checked_sub(Duration::from_secs(SILENT_TURN_WINDOW_SECS + 60))
            .expect("测试时钟应能回退");
        writeback
            .silent_turns
            .lock()
            .expect("锁可用")
            .entry(group)
            .or_default()
            .push_back(expired);
        assert!(
            writeback.claim_silent_turn_slot(group, 1),
            "过期的名额应该被回收后重新可用"
        );
    }
}
