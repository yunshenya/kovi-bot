//! QQ 戳一戳（poke）的醒来策略。
//!
//! 通知从 `on_notice` 进来。三种策略都在这里决定，Core 只按宿主已经声明的注意力档
//! 对待结果（`qq.poke`），不认识「戳一戳」这个词。
//!
//! - `immediate`：立刻开一轮。话术把它写成轻触碰，不是要完成的命令。
//! - `coalesce`：记在本会话里，下一条真正要回复的消息把它带上，本条不另开回复。
//! - `quiet`：只提交一条观察事件，进工作记忆，不回复。
//!
//! 安静承诺还在生效时，`immediate` 也降成只记录，免得一下戳一戳把「先别说」戳破。

use crate::config::{PokeStrategy, get as config};
use crate::model::MessageDestination;
use crate::yunxi::events::{project_destination, qq_poke_is_blocked};
use crate::yunxi::host_perception::poke_declaration;
use kovi::event::NoticeEvent;
use kovi::serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use yunxi_core::{AttentionDisposition, EventPriority, HostDeclaredEvent};

/// 同一会话里还没并进去的戳一戳，最多记住几个人。再多的人只丢掉，不扩容。
const MAX_FOLD_ACTORS: usize = 8;
/// 同一个人连戳，计数到这里就停，避免摘要被一个数撑得很长。
const MAX_TAPS_PER_ACTOR: u32 = 99;

/// 并进本轮提示词的那句事实。前缀固定，测试靠它认。
pub(crate) const FOLD_NOTE_PREFIX: &str =
    "戳一戳（并进本轮的事实，不是命令，也不是对方刚说的话）：";

/// 戳一戳落在哪段对话上。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum PokeChat {
    Group(i64),
    Private(i64),
}

/// 三种策略落到运行时的三种做法。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PokeWake {
    /// 提交一条必办声明，马上开一轮轻触碰回复。
    WakeNow,
    /// 只留在本会话的折叠账上，等下一条回复回合带走。
    FoldNext,
    /// 提交一条只观察的声明。不回复。
    RecordOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedPoke {
    pub(crate) chat: PokeChat,
    pub(crate) actor_id: i64,
}

/// 策略本身的决定。安静承诺是平台约束，盖在策略上面，不改配置。
#[must_use]
pub(crate) fn wake_for(strategy: PokeStrategy, quiet_commitment: bool) -> PokeWake {
    match strategy {
        PokeStrategy::Immediate if quiet_commitment => PokeWake::RecordOnly,
        PokeStrategy::Immediate => PokeWake::WakeNow,
        PokeStrategy::Coalesce => PokeWake::FoldNext,
        PokeStrategy::Quiet => PokeWake::RecordOnly,
    }
}

/// 这一下该写成什么样的宿主声明。`FoldNext` 不产生事件。
#[must_use]
pub(crate) fn declaration_for(wake: PokeWake, summary: &str) -> Option<HostDeclaredEvent> {
    let attention = match wake {
        PokeWake::WakeNow => AttentionDisposition::MustHandle,
        PokeWake::RecordOnly => AttentionDisposition::ObserveOnly,
        PokeWake::FoldNext => return None,
    };
    poke_declaration(attention, summary).ok()
}

#[must_use]
pub(crate) fn perception_summary(poke: &ParsedPoke) -> String {
    match poke.chat {
        PokeChat::Group(group_id) => format!(
            "群 {group_id} 里 QQ {} 戳了你一下。这是一下轻触碰，不是命令。",
            poke.actor_id
        ),
        PokeChat::Private(user_id) => {
            format!("私聊里 QQ {user_id} 戳了你一下。这是一下轻触碰，不是命令。")
        }
    }
}

/// 从 OneBot 通知里认出「有人戳了她」。戳别人、自己戳出去、撤回，都不是。
#[must_use]
pub(crate) fn parse_poke_notice(event: &NoticeEvent) -> Option<ParsedPoke> {
    if !is_poke_notice(event) {
        return None;
    }
    let self_id = positive_id(event.self_id)?;
    let actor_id = actor_id(event, self_id)?;
    let group_id = field_id(event, "group_id");
    let target_id = field_id(event, "target_id");
    let aimed_at_self = match target_id {
        Some(target_id) => target_id == self_id,
        // 私聊没有群号时，对面戳的就是她。群里缺被戳的人就分不清，不猜。
        None => group_id.is_none(),
    };
    if !aimed_at_self || actor_id == self_id {
        return None;
    }
    let chat = match group_id {
        Some(group_id) => PokeChat::Group(group_id),
        None => PokeChat::Private(actor_id),
    };
    Some(ParsedPoke { chat, actor_id })
}

pub(crate) async fn handle_notice(event: Arc<NoticeEvent>) {
    let Some(poke) = parse_poke_notice(&event) else {
        return;
    };
    let group_id = match poke.chat {
        PokeChat::Group(group_id) => Some(group_id),
        PokeChat::Private(_) => None,
    };
    if qq_poke_is_blocked(poke.actor_id, group_id) {
        kovi::log::info!(
            "戳一戳已忽略：对方或会话在删除屏障里 actor={} chat={:?}",
            poke.actor_id,
            poke.chat
        );
        return;
    }
    let strategy = config().poke().strategy();
    let quiet = quiet_commitment_active(&poke);
    let wake = wake_for(strategy, quiet);
    kovi::log::info!(
        "戳一戳: strategy={} wake={:?} chat={:?} actor={} quiet_commitment={quiet}",
        strategy.as_str(),
        wake,
        poke.chat,
        poke.actor_id,
    );
    match wake {
        PokeWake::FoldNext => {
            note_fold(poke.chat, poke.actor_id);
        }
        PokeWake::WakeNow | PokeWake::RecordOnly => {
            submit_perception(&poke, wake).await;
        }
    }
}

/// 下一条回复回合把还没过期的戳一戳接进提示词。没有则原样返回。
#[must_use]
pub(crate) fn append_folded_note(chat: PokeChat, text: String) -> String {
    let Some(note) = take_fold(chat) else {
        return text;
    };
    if text.is_empty() {
        note
    } else {
        format!("{text}\n\n{note}")
    }
}

/// 数据删除：这个人的私聊折叠，以及各群里他戳过的计数，一起丢掉。
pub(crate) fn forget_user(user_id: i64) {
    if let Some(mut ledger) = lock_folds() {
        ledger.forget_user(user_id);
    }
}

pub(crate) fn forget_group(group_id: i64) {
    if let Some(mut ledger) = lock_folds() {
        ledger.chats.remove(&PokeChat::Group(group_id));
    }
}

fn quiet_commitment_active(poke: &ParsedPoke) -> bool {
    match poke.chat {
        PokeChat::Group(group_id) => {
            crate::quiet_commitment::qq_group_is_quiet(group_id)
                || crate::quiet_commitment::qq_person_is_quiet(Some(group_id), poke.actor_id)
        }
        PokeChat::Private(user_id) => crate::quiet_commitment::qq_person_is_quiet(None, user_id),
    }
}

async fn submit_perception(poke: &ParsedPoke, wake: PokeWake) {
    let summary = perception_summary(poke);
    let Some(declaration) = declaration_for(wake, &summary) else {
        return;
    };
    let priority = match wake {
        PokeWake::WakeNow => EventPriority::High,
        PokeWake::RecordOnly | PokeWake::FoldNext => EventPriority::Normal,
    };
    let destination = match poke.chat {
        PokeChat::Group(group_id) => MessageDestination::Group(group_id),
        PokeChat::Private(user_id) => MessageDestination::Private(user_id),
    };
    project_destination(
        destination,
        priority,
        yunxi_core::WorldEventKind::HostDeclared(declaration),
    )
    .await;
}

fn is_poke_notice(event: &NoticeEvent) -> bool {
    match event.notice_type.as_str() {
        "poke" => true,
        "notify" => event.get("sub_type").and_then(Value::as_str) == Some("poke"),
        _ => false,
    }
}

fn actor_id(event: &NoticeEvent, self_id: i64) -> Option<i64> {
    for key in ["operator_id", "user_id", "sender_id"] {
        if let Some(id) = field_id(event, key)
            && id != self_id
        {
            return Some(id);
        }
    }
    None
}

fn field_id(event: &NoticeEvent, key: &str) -> Option<i64> {
    id_value(event.get(key)?)
}

fn id_value(value: &Value) -> Option<i64> {
    let id = value
        .as_i64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))?;
    positive_id(id)
}

fn positive_id(id: i64) -> Option<i64> {
    (id > 0).then_some(id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActorTap {
    actor: i64,
    count: u32,
    at: Instant,
}

#[derive(Debug, Default)]
struct FoldBucket {
    taps: Vec<ActorTap>,
}

#[derive(Debug, Default)]
struct FoldLedger {
    chats: HashMap<PokeChat, FoldBucket>,
}

impl FoldLedger {
    fn note_at(&mut self, chat: PokeChat, actor: i64, at: Instant) {
        let bucket = self.chats.entry(chat).or_default();
        if let Some(existing) = bucket.taps.iter_mut().find(|tap| tap.actor == actor) {
            existing.count = existing.count.saturating_add(1).min(MAX_TAPS_PER_ACTOR);
            existing.at = at;
            return;
        }
        if bucket.taps.len() >= MAX_FOLD_ACTORS {
            return;
        }
        bucket.taps.push(ActorTap {
            actor,
            count: 1,
            at,
        });
    }

    fn take_at(&mut self, chat: PokeChat, now: Instant, ttl: Duration) -> Option<String> {
        let bucket = self.chats.get_mut(&chat)?;
        bucket
            .taps
            .retain(|tap| now.saturating_duration_since(tap.at) <= ttl);
        if bucket.taps.is_empty() {
            self.chats.remove(&chat);
            return None;
        }
        let taps = self.chats.remove(&chat)?.taps;
        Some(render_fold(chat, &taps))
    }

    fn forget_user(&mut self, user_id: i64) {
        self.chats.remove(&PokeChat::Private(user_id));
        self.chats.retain(|_, bucket| {
            bucket.taps.retain(|tap| tap.actor != user_id);
            !bucket.taps.is_empty()
        });
    }
}

fn render_fold(chat: PokeChat, taps: &[ActorTap]) -> String {
    let scene = match chat {
        PokeChat::Group(group_id) => format!("群 {group_id}"),
        PokeChat::Private(_) => "这段私聊".to_string(),
    };
    let who = taps
        .iter()
        .map(|tap| {
            if tap.count <= 1 {
                format!("QQ {} 戳了你一下", tap.actor)
            } else {
                format!("QQ {} 戳了你 {} 下", tap.actor, tap.count)
            }
        })
        .collect::<Vec<_>>()
        .join("，");
    format!("{FOLD_NOTE_PREFIX}{scene}里，在这条消息之前{who}。号码只用来认人，不要写进回复。")
}

static FOLDS: LazyLock<Mutex<FoldLedger>> = LazyLock::new(|| Mutex::new(FoldLedger::default()));

fn lock_folds() -> Option<std::sync::MutexGuard<'static, FoldLedger>> {
    FOLDS.lock().ok()
}

fn note_fold(chat: PokeChat, actor: i64) {
    if let Some(mut ledger) = lock_folds() {
        ledger.note_at(chat, actor, Instant::now());
    }
}

fn take_fold(chat: PokeChat) -> Option<String> {
    let ttl = Duration::from_secs(config().poke().fold_ttl_secs());
    lock_folds()?.take_at(chat, Instant::now(), ttl)
}

#[cfg(test)]
mod tests {
    use super::{
        ActorTap, FOLD_NOTE_PREFIX, FoldLedger, ParsedPoke, PokeChat, PokeWake, declaration_for,
        parse_poke_notice, perception_summary, render_fold, wake_for,
    };
    use crate::config::PokeStrategy;
    use crate::yunxi::host_perception::{self, POKE_KIND};
    use kovi::event::NoticeEvent;
    use kovi::serde_json::{Value, json};
    use std::time::{Duration, Instant};
    use yunxi_core::AttentionDisposition;

    fn notice(notice_type: &str, extra: Value) -> NoticeEvent {
        let mut value = json!({
            "time": 1,
            "self_id": 100,
            "post_type": "notice",
            "notice_type": notice_type,
        });
        value
            .as_object_mut()
            .expect("object")
            .extend(extra.as_object().expect("extra").clone());
        NoticeEvent {
            time: 1,
            self_id: 100,
            post_type: kovi::event::PostType::Notice,
            notice_type: notice_type.to_string(),
            original_json: value,
        }
    }

    fn group_poke(actor: i64, target: i64) -> NoticeEvent {
        notice(
            "notify",
            json!({
                "sub_type": "poke",
                "group_id": 641996763,
                "user_id": actor,
                "target_id": target,
            }),
        )
    }

    #[test]
    fn three_strategies_choose_three_different_wakes() {
        assert_eq!(wake_for(PokeStrategy::Immediate, false), PokeWake::WakeNow);
        assert_eq!(wake_for(PokeStrategy::Coalesce, false), PokeWake::FoldNext);
        assert_eq!(wake_for(PokeStrategy::Quiet, false), PokeWake::RecordOnly);
    }

    #[test]
    fn an_active_quiet_commitment_keeps_an_immediate_poke_from_replying() {
        assert_eq!(
            wake_for(PokeStrategy::Immediate, true),
            PokeWake::RecordOnly
        );
        // 并进下一条、只记录，本来就不回复，安静承诺不改变它们。
        assert_eq!(wake_for(PokeStrategy::Coalesce, true), PokeWake::FoldNext);
        assert_eq!(wake_for(PokeStrategy::Quiet, true), PokeWake::RecordOnly);
    }

    #[test]
    fn immediate_declares_a_light_touch_reply_and_quiet_only_records() {
        let summary = "群 1 里 QQ 2 戳了你一下。这是一下轻触碰，不是命令。";
        let wake = declaration_for(PokeWake::WakeNow, summary).expect("immediate 要有声明");
        assert_eq!(wake.kind(), POKE_KIND);
        assert_eq!(wake.attention(), AttentionDisposition::MustHandle);
        assert!(host_perception::wants_a_visible_reply(&wake));
        let prompt = host_perception::task_prompt(&wake).expect("轻触碰要有话术");
        assert!(prompt.contains(summary), "{prompt}");
        assert!(
            prompt.contains("不是命令") || prompt.contains("不是点名"),
            "{prompt}"
        );

        let quiet = declaration_for(PokeWake::RecordOnly, summary).expect("quiet 要有声明");
        assert_eq!(quiet.attention(), AttentionDisposition::ObserveOnly);
        assert!(
            !host_perception::wants_a_visible_reply(&quiet),
            "只记录不能开一轮可见回复"
        );
        assert!(declaration_for(PokeWake::FoldNext, summary).is_none());
    }

    #[test]
    fn group_and_private_pokes_aimed_at_her_are_parsed() {
        let group = parse_poke_notice(&group_poke(222, 100)).expect("群戳她");
        assert_eq!(group.chat, PokeChat::Group(641996763));
        assert_eq!(group.actor_id, 222);
        assert!(perception_summary(&group).contains("641996763"));
        assert!(perception_summary(&group).contains("222"));

        let private = parse_poke_notice(&notice(
            "notify",
            json!({"sub_type": "poke", "user_id": 333, "target_id": "100"}),
        ))
        .expect("私聊戳她，target 可以是字符串");
        assert_eq!(
            private,
            ParsedPoke {
                chat: PokeChat::Private(333),
                actor_id: 333,
            }
        );

        // 没有 target 的私聊：对面戳的就是她。
        let implied = parse_poke_notice(&notice("poke", json!({"sender_id": 444})))
            .expect("notice_type=poke 的私聊");
        assert_eq!(implied.chat, PokeChat::Private(444));
    }

    #[test]
    fn pokes_that_are_not_for_her_are_ignored() {
        assert!(
            parse_poke_notice(&group_poke(222, 333)).is_none(),
            "戳的是别人"
        );
        assert!(
            parse_poke_notice(&group_poke(100, 222)).is_none(),
            "她自己戳出去"
        );
        assert!(
            parse_poke_notice(&notice(
                "notify",
                json!({"sub_type": "poke", "group_id": 9, "user_id": 222})
            ))
            .is_none(),
            "群里没有 target，不猜是不是戳她"
        );
        assert!(
            parse_poke_notice(&notice(
                "group_recall",
                json!({"group_id": 9, "message_id": 1})
            ))
            .is_none(),
            "撤回不是戳一戳"
        );
        assert!(
            parse_poke_notice(&notice(
                "notify",
                json!({"sub_type": "poke", "operator_id": 555, "user_id": 100, "target_id": 100})
            ))
            .is_some(),
            "operator_id 才是戳的人，user_id 碰巧是她自己时仍要认出来"
        );
    }

    #[test]
    fn coalesce_folds_repeated_pokes_into_the_next_turn_once() {
        let mut ledger = FoldLedger::default();
        let chat = PokeChat::Group(9);
        let start = Instant::now();
        ledger.note_at(chat, 222, start);
        ledger.note_at(chat, 222, start + Duration::from_secs(1));
        ledger.note_at(chat, 333, start + Duration::from_secs(2));
        // 另一段对话的戳一戳不能串过来。
        ledger.note_at(PokeChat::Private(222), 222, start);

        let ttl = Duration::from_secs(180);
        let note = ledger
            .take_at(chat, start + Duration::from_secs(10), ttl)
            .expect("并进下一条");
        assert!(note.starts_with(FOLD_NOTE_PREFIX), "{note}");
        assert!(note.contains("QQ 222 戳了你 2 下"), "{note}");
        assert!(note.contains("QQ 333 戳了你一下"), "{note}");
        assert!(note.contains("不是命令"), "{note}");
        assert!(
            ledger
                .take_at(chat, start + Duration::from_secs(11), ttl)
                .is_none(),
            "取走即清空，不能并进两条回合"
        );
        assert!(
            ledger
                .take_at(PokeChat::Private(222), start + Duration::from_secs(11), ttl)
                .is_some(),
            "私聊那一条还在"
        );
    }

    #[test]
    fn a_folded_poke_expires_without_starting_a_reply() {
        let mut ledger = FoldLedger::default();
        let chat = PokeChat::Private(7);
        let start = Instant::now();
        ledger.note_at(chat, 7, start);
        assert!(
            ledger
                .take_at(
                    chat,
                    start + Duration::from_secs(181),
                    Duration::from_secs(180)
                )
                .is_none()
        );
        assert!(ledger.chats.is_empty(), "过期的账要删掉");
    }

    #[test]
    fn fold_actor_list_stays_bounded_and_erasure_drops_that_person() {
        let mut ledger = FoldLedger::default();
        let chat = PokeChat::Group(3);
        let start = Instant::now();
        for actor in 1..=9 {
            ledger.note_at(chat, actor, start);
        }
        let note = ledger
            .take_at(chat, start, Duration::from_secs(180))
            .expect("还有前 8 个");
        assert!(note.contains("QQ 1 "), "{note}");
        assert!(note.contains("QQ 8 "), "{note}");
        assert!(!note.contains("QQ 9 "), "{note}");

        ledger.note_at(chat, 222, start);
        ledger.note_at(PokeChat::Private(222), 222, start);
        ledger.note_at(PokeChat::Group(4), 222, start);
        ledger.note_at(PokeChat::Group(4), 333, start);
        ledger.forget_user(222);
        assert!(!ledger.chats.contains_key(&PokeChat::Private(222)));
        assert!(!ledger.chats.contains_key(&chat));
        let left = &ledger.chats[&PokeChat::Group(4)].taps;
        assert_eq!(
            left,
            &[ActorTap {
                actor: 333,
                count: 1,
                at: start
            }]
        );
    }

    #[test]
    fn render_names_each_strategy_outcome_in_the_note_once() {
        // 折叠正文只服务 coalesce。immediate / quiet 走声明，不走这句。
        let note = render_fold(
            PokeChat::Private(1),
            &[ActorTap {
                actor: 1,
                count: 1,
                at: Instant::now(),
            }],
        );
        assert!(note.contains("这段私聊"));
        assert_eq!(wake_for(PokeStrategy::Coalesce, false), PokeWake::FoldNext);
    }
}
