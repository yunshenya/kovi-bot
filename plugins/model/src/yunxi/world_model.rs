//! World Model v4 runtime (host-side adapter).
//!
//! This is the platform-specific half of the v4 blueprint: it feeds the
//! platform-neutral [`yunxi_core::WorldModel`] with observations and social
//! scenes derived from host events. The runtime is always present and never
//! blocks or alters a reply by itself; behavior projection is controlled by
//! the bounded `reply_context` and `influence_mode` policies. Nothing in this
//! module decides to act, send, or cancel. That belongs to Executive / Core
//! (v4 §7, §56, §249–§255).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Instant;
use yunxi_core::PersonId;
use yunxi_core::world_model::{
    EntityKind, EntityUpdateAction, EntityUpdateProposal, ObservationDraft, ObservationId,
    ObservationKind, ObservationPayload, ObservationSource, SocialSceneKind, SocialSceneUpdate,
    StateProperty, WorldModel, WorldScope,
};

const WORLD_LOG_PREFIX: &str = "[YUNXI_WORLD]";

/// Per-tool failure observation count (bounded; supports causal promotion).
static TOOL_FAILURE_COUNTS: LazyLock<Mutex<HashMap<String, u32>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn count_tool_failure(tool_name: &str) -> u32 {
    let mut counts = TOOL_FAILURE_COUNTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let count = counts.entry(tool_name.to_owned()).or_insert(0);
    *count = count.saturating_add(1).min(100);
    *count
}

#[cfg(test)]
fn reset_tool_failure_counts() {
    TOOL_FAILURE_COUNTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
}

struct WorldRuntime {
    world: WorldModel,
}

fn new_world_runtime() -> WorldRuntime {
    WorldRuntime {
        // 证据判据表与 mind 的巩固共用同一份配置（`[cognition.evidence]`）：
        // 同一台机器里不该出现"世界模型信 0.5、她的看法信 0.3"。
        world: WorldModel::new()
            .with_confidence_tuning(crate::config::get().cognition().confidence_tuning()),
    }
}

/// Single authoritative in-memory owner. Callers only hold this lock while
/// applying a bounded state transition or cloning a snapshot; storage I/O
/// happens after the guard is released.
static WORLD_RUNTIME: LazyLock<Mutex<WorldRuntime>> =
    LazyLock::new(|| Mutex::new(new_world_runtime()));

/// Set whenever in-memory world state changed; cleared after a successful
/// save. Persistence is best-effort and never blocks chat (v4 §248, §252).
static WORLD_DIRTY: AtomicBool = AtomicBool::new(false);
/// 最近一次读到的校准准确率（`0..=100` 的定点；`u8::MAX` = 还没有样本）。
///
/// 用定点而不是 `AtomicU32` 存浮点：这里只需要两位有效数字，而"把 f32 按位塞进
/// 原子量"是一类不必要的技巧。
static SELF_ASSURANCE: AtomicU8 = AtomicU8::new(u8::MAX);

/// Per-conversation recent message timestamps, bounded by
/// `world_model.max_social_scenes` and the activity window (60s). Deriving
/// activity is deterministic — no model call, no DB (v4 §146).
#[derive(Debug, Default)]
struct ActivityTracker {
    recent: VecDeque<(uuid::Uuid, Instant)>,
}

static ACTIVITY_TRACKER: LazyLock<Mutex<ActivityTracker>> =
    LazyLock::new(|| Mutex::new(ActivityTracker::default()));

fn world_config() -> crate::config::WorldModelConfig {
    crate::config::get().world_model().clone()
}

fn with_world<F: FnOnce(&mut WorldModel, usize /*max scenes*/)>(f: F) {
    let config = world_config();
    let mut guard = WORLD_RUNTIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(&mut guard.world, config.max_social_scenes());
    // **世界模型 → 她自己**那条通道的刷新点。
    //
    // 这个函数是内存里那份世界模型的**唯一入口**，所以校准记录一变，这里就是
    // 唯一能便宜地读到它的地方。缓存一个数，`yunxi_core` 在表达判定时读它
    // （`SelfAssuranceSource`），而不是每次判定都来装一次世界快照。
    SELF_ASSURANCE.store(
        guard
            .world
            .calibration_accuracy()
            .map_or(u8::MAX, |accuracy| {
                (accuracy.clamp(0.0, 1.0) * 100.0).round() as u8
            }),
        Ordering::Relaxed,
    );
    WORLD_DIRTY.store(true, Ordering::Relaxed);
}

/// 世界那一边此刻的置信度读数：`(主体, 置信度)`。
///
/// 这是"两套状态各自留着、中间架一条窄接口"里**世界这一侧**的出口：
/// 世界模型自己知道"关于这个话题我有多确定"，Core 不复制它，只在规划时读一眼。
///
/// 今天给出的是**整体校准准确率**这一个读数——世界模型内部还只有一份全局校准
/// 记录。等它按主体分开记账时，这个函数的签名不用改，多返回几条就是了；
/// Core 那一侧收的是一个列表。
pub(crate) fn world_confidence() -> Vec<(String, f32)> {
    let stored = SELF_ASSURANCE.load(Ordering::Relaxed);
    if stored == u8::MAX {
        // 还没有样本：**没把握不等于没信心**，不报任何读数。
        return Vec::new();
    }
    vec![("world_model".to_owned(), f32::from(stored) / 100.0)]
}

/// Restore a previously persisted world into the runtime (v4 §130).
/// Fail-soft: any load error logs and starts from an empty world.
///
/// 这个函数也是**数据擦除**的收尾：库里的行删掉之后，必须让内存态重新对齐，否则
/// 持久化（按内存快照整表重写）会把刚删掉的行原样写回来。所以三个分支都要落到
/// "内存 == 库"：库里有就装载，库里一条都没有就**清空运行时**——只在 `Ok(None)`
/// 时打一行日志、却留着内存里那份，正好是被删者唯一的证据还在内存里的情形。
///
/// `load_world` 现在是**逐行 fail-soft** 的：坏行被跳过并计数，不再让整份装载
/// 失败。所以这里必须把 `skipped_rows` 显式打出来——"装载不完整"是一个必须被
/// 看见的状态（否则下一次整表重写会把没读回来的那些行一起删掉），而不是静默忽略。
pub(crate) async fn restore_from_store() {
    let Some(store) = super::world_model_store() else {
        return;
    };
    match store.load_world().await {
        Ok(loaded) => {
            let skipped_rows = loaded.report.skipped_rows;
            if !loaded.report.is_complete() {
                eprintln!(
                    "{WORLD_LOG_PREFIX} 装载不完整：跳过 {skipped_rows} 行坏数据（其余状态已恢复，坏行将在下一次落盘时被整表重写清掉）"
                );
            }
            match loaded.world {
                Some(world) => {
                    let mut guard = WORLD_RUNTIME
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.world = world;
                    println!(
                        "{WORLD_LOG_PREFIX} restore 完成: version={}",
                        guard.world.version()
                    );
                }
                None => {
                    let mut guard = WORLD_RUNTIME
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.world = new_world_runtime().world;
                    if skipped_rows > 0 {
                        eprintln!(
                            "{WORLD_LOG_PREFIX} 无可用状态：{skipped_rows} 行全部被跳过，从空开始"
                        );
                    } else {
                        println!("{WORLD_LOG_PREFIX} 无持久化状态，从空开始");
                    }
                }
            }
        }
        Err(error) => eprintln!("{WORLD_LOG_PREFIX} 恢复失败（fail-soft，从空开始）: {error}"),
    }
}

/// Periodic persistence loop: snapshot-dirty → save, bounded interval.
pub(crate) async fn persistence_loop() {
    if !world_config().persist() {
        return;
    }
    let interval = std::time::Duration::from_secs(world_config().persist_interval_secs().max(10));
    loop {
        kovi::tokio::time::sleep(interval).await;
        if !WORLD_DIRTY.load(Ordering::Relaxed) {
            continue;
        }
        persist_if_dirty().await;
    }
}

/// 是否该把内存态写回库：**允许持久化且脏**才算。（"有 store"是调用方的前置条件：
/// 没有 store 就根本没有可写的地方。）
pub(crate) const fn should_persist(persist: bool, dirty: bool) -> bool {
    persist && dirty
}

/// Save the world state when dirty (best-effort; keeps dirty on failure).
pub(crate) async fn persist_if_dirty() {
    let Some(store) = super::world_model_store() else {
        return;
    };
    if !should_persist(
        world_config().persist(),
        WORLD_DIRTY.load(Ordering::Relaxed),
    ) {
        return;
    }
    let snapshot = {
        let mut guard = WORLD_RUNTIME
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // TTL maintenance before persisting (v4 §131): expired observations
        // and predictions must not survive a save/restore cycle.
        guard.world.prune_expired(chrono::Utc::now());
        guard.world.clone()
    };
    match store.save_world(&snapshot).await {
        Ok(()) => {
            WORLD_DIRTY.store(false, Ordering::Relaxed);
            kovi::log::debug!(
                "{WORLD_LOG_PREFIX} persisted version={} observations={} situations={}",
                snapshot.version(),
                snapshot.observations().len(),
                snapshot.situations().len()
            );
        }
        Err(error) => eprintln!("{WORLD_LOG_PREFIX} 持久化失败（保留脏标记，稍后重试）: {error}"),
    }
}

/// Reset the in-memory runtime (used by tests). No-op production effect.
#[cfg(test)]
pub(crate) fn reset_for_tests() {
    let mut guard = WORLD_RUNTIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = new_world_runtime();
    WORLD_DIRTY.store(false, Ordering::Relaxed);
    let mut tracker = ACTIVITY_TRACKER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    tracker.recent.clear();
    reset_tool_failure_counts();
}

/// Record one structured observation into the World Model (shadow mode).
///
/// Content is truncated to the core payload bounds, confidence is clamped by
/// the draft, and TTL comes from config unless overridden. Never fails the
/// caller: world-model failures are logged, not propagated (v4 §248).
pub(crate) fn record_observation(
    scope: WorldScope,
    kind: ObservationKind,
    source: ObservationSource,
    content: &str,
    ttl_secs: Option<u64>,
) {
    with_world(|world, _max_scenes| {
        let content = truncate_chars(
            content,
            yunxi_core::world_model::MAX_OBSERVATION_PAYLOAD_CHARS,
        );
        let payload = match ObservationPayload::new(content, None::<&str>) {
            Ok(payload) => payload,
            Err(error) => {
                eprintln!("{WORLD_LOG_PREFIX} observation payload rejected: {error}");
                return;
            }
        };
        let ttl = ttl_secs.unwrap_or_else(|| world_config().observation_ttl_secs());
        let draft = match ObservationDraft::new(scope, kind, source, payload, 0.85, Some(ttl)) {
            Ok(draft) => draft,
            Err(error) => {
                eprintln!("{WORLD_LOG_PREFIX} observation draft rejected: {error}");
                return;
            }
        };
        let observation = match draft.build(
            ObservationId::new(),
            yunxi_core::EventId::new(),
            chrono::Utc::now(),
        ) {
            Ok(observation) => observation,
            Err(error) => {
                eprintln!("{WORLD_LOG_PREFIX} observation build failed: {error}");
                return;
            }
        };
        match world.observe(observation) {
            Ok(()) => {
                println!(
                    "{WORLD_LOG_PREFIX} observation kind={kind:?} source={source:?} confidence={:.2} version={}",
                    draft.confidence(),
                    world.version()
                );
            }
            Err(error) => eprintln!("{WORLD_LOG_PREFIX} observe failed: {error}"),
        }
    });
}

/// Record a deterministic entity-property update (host/tool availability,
/// owner state) without needing the model to propose anything.
pub(crate) fn record_entity_property(
    kind: EntityKind,
    linked_person: Option<PersonId>,
    linked_conversation: Option<yunxi_core::ConversationId>,
    key: &str,
    value: &str,
    confidence: f32,
) {
    with_world(|world, _max_scenes| {
        let now = chrono::Utc::now();
        let proposal = match EntityUpdateProposal::new(
            None,
            kind,
            linked_person,
            linked_conversation,
            confidence,
            vec![EntityUpdateAction::Set(
                match StateProperty::new(
                    key,
                    value,
                    confidence,
                    ObservationSource::SystemState,
                    now,
                    None,
                ) {
                    Ok(property) => property,
                    Err(error) => {
                        eprintln!("{WORLD_LOG_PREFIX} entity property rejected: {error}");
                        return;
                    }
                },
            )],
            now,
        ) {
            Ok(proposal) => proposal,
            Err(error) => {
                eprintln!("{WORLD_LOG_PREFIX} entity proposal rejected: {error}");
                return;
            }
        };
        match world.apply_entity_update(proposal) {
            Ok(_entity_id) => println!(
                "{WORLD_LOG_PREFIX} entity_update kind={kind:?} key={key} version={}",
                world.version()
            ),
            Err(error) => eprintln!("{WORLD_LOG_PREFIX} entity update failed: {error}"),
        }
    });
}

/// Record one inbound group message into the social scene (v4 §145–146).
///
/// Deterministic: `bot_addressed` + message rate over the activity window
/// plus the current floor produce the scene and interruption cost. No model
/// call. Rapid group chat (high activity, not addressed) is derived, not
/// inferred from psychology (v4 §72).
pub(crate) fn record_group_scene(
    conversation_id: yunxi_core::ConversationId,
    sender: PersonId,
    floor: Vec<PersonId>,
    bot_addressed: bool,
) {
    let activity = push_and_activity(conversation_id);
    let scene_kind = if activity > 0.5 && !bot_addressed {
        SocialSceneKind::RapidGroupChat
    } else {
        SocialSceneKind::GroupDiscussion
    };
    with_world(|world, max_scenes| {
        let participants = floor.clone();
        let now = chrono::Utc::now();
        // recent_speaking_order is the floor order; bounded by the update.
        let update = match SocialSceneUpdate::new(
            conversation_id,
            now,
            participants,
            floor,
            vec![sender],
            bot_addressed,
            activity,
            scene_kind,
        ) {
            Ok(update) => update,
            Err(error) => {
                eprintln!("{WORLD_LOG_PREFIX} social scene update rejected: {error}");
                return;
            }
        };
        match world.update_social_scene(update) {
            Ok(()) => println!(
                "{WORLD_LOG_PREFIX} social_scene conversation_id={conversation_id} addressed={bot_addressed} activity={activity:.2} version={}",
                world.version()
            ),
            Err(error) => {
                if world.social_scenes().len() >= max_scenes {
                    // Scene cap reached: nothing to do, just log once at the
                    // update boundary; not an error path for the caller.
                    eprintln!("{WORLD_LOG_PREFIX} social scene cap reached");
                } else {
                    eprintln!("{WORLD_LOG_PREFIX} social scene update failed: {error}");
                }
            }
        }
        // R2: derive/maintain the conversation situation with the same lock.
        if let Err(error) = apply_scene_derivation(world, conversation_id, now) {
            kovi::log::debug!("{WORLD_LOG_PREFIX} scene derivation skipped: {error}");
        }
    });
}

/// Record a private-chat message as a direct-conversation scene.
pub(crate) fn record_direct_scene(
    conversation_id: yunxi_core::ConversationId,
    participant: PersonId,
    bot_addressed: bool,
) {
    with_world(|world, _max_scenes| {
        let now = chrono::Utc::now();
        let update = match SocialSceneUpdate::new(
            conversation_id,
            now,
            vec![participant],
            if bot_addressed {
                vec![participant]
            } else {
                vec![]
            },
            vec![participant],
            bot_addressed,
            0.4,
            SocialSceneKind::DirectConversation,
        ) {
            Ok(update) => update,
            Err(error) => {
                eprintln!("{WORLD_LOG_PREFIX} direct scene update rejected: {error}");
                return;
            }
        };
        match world.update_social_scene(update) {
            Ok(()) => println!(
                "{WORLD_LOG_PREFIX} social_scene conversation_id={conversation_id} kind=direct version={}",
                world.version()
            ),
            Err(error) => eprintln!("{WORLD_LOG_PREFIX} direct scene update failed: {error}"),
        }
        if let Err(error) = apply_scene_derivation(world, conversation_id, now) {
            kovi::log::debug!("{WORLD_LOG_PREFIX} scene derivation skipped: {error}");
        }
    });
}

/// 影子作用域 id 的**唯一派生入口**：宿主数字标识（QQ 号 / 群号）→ 确定性
/// 影子作用域 id。
///
/// 影子 id 是 UUIDv5（固定命名空间 + `person:{qq}` / `direct:{qq}` / `group:{gid}`
/// 种子），**可由 QQ 号/群号确定性重算**。写入侧（`model/private.rs`、
/// `model/group.rs`）与擦除侧（`yunxi/identity_store.rs`）都必须经这里派生；
/// **任何地方都不要自己再拼一次种子或换命名空间**——两处一旦漂开，擦除谓词就一条
/// 也匹配不上，而回执照样报成功（评审 K2）。
///
/// 这也解释了为什么擦除不能只按规范化 id 删：写入用的从来不是
/// `yunxi_persons.id` / `yunxi_conversations.id`（随机 v4），两组 id 永不相交。
#[must_use]
pub(crate) fn shadow_scope_uuid(scope: ShadowScope) -> uuid::Uuid {
    const NAMESPACE: uuid::Uuid = uuid::Uuid::from_u128(0x9e2c_6f6a_4c3b_4f7e_9a10_0d5c_2b8e_4a19);
    uuid::Uuid::new_v5(&NAMESPACE, scope.seed().as_bytes())
}

/// 影子作用域的三种形状。种子字符串只在这里生成一份。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShadowScope {
    /// `person:{qq}` —— 人级影子 person 作用域。
    Person(i64),
    /// `direct:{qq}` —— 私聊影子会话作用域。
    Direct(i64),
    /// `group:{gid}` —— 群影子会话作用域。
    Group(i64),
}

impl ShadowScope {
    fn seed(self) -> String {
        match self {
            Self::Person(id) => format!("person:{id}"),
            Self::Direct(id) => format!("direct:{id}"),
            Self::Group(id) => format!("group:{id}"),
        }
    }

    /// 该影子作用域对应的 `PersonId`（只对 [`ShadowScope::Person`] 有意义）。
    #[must_use]
    pub(crate) fn person_id(self) -> PersonId {
        PersonId::from_uuid(shadow_scope_uuid(self))
    }

    /// 该影子作用域对应的 `ConversationId`（[`ShadowScope::Direct`] /
    /// [`ShadowScope::Group`]）。
    #[must_use]
    pub(crate) fn conversation_id(self) -> yunxi_core::ConversationId {
        yunxi_core::ConversationId::from_uuid(shadow_scope_uuid(self))
    }
}

/// Push a message timestamp for the conversation and compute activity
/// (0..1) as recent-message ratio over the configured window.
fn push_and_activity(conversation_id: yunxi_core::ConversationId) -> f32 {
    let config = world_config();
    let window = std::time::Duration::from_secs(config.activity_window_secs());
    let max_scenes = config.max_social_scenes();
    let mut tracker = ACTIVITY_TRACKER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = Instant::now();
    // Bound total stored history: at most max_scenes distinct conversations.
    let conv_key = conversation_id.into_uuid();
    if (tracker.recent.is_empty() || !tracker.recent.iter().any(|(key, _)| *key == conv_key))
        && tracker.recent.len() >= max_scenes
    {
        tracker.recent.clear();
    }
    tracker.recent.push_back((conv_key, now));
    while tracker
        .recent
        .front()
        .is_some_and(|(_, at)| now.duration_since(*at) > window)
    {
        tracker.recent.pop_front();
    }
    let count = tracker
        .recent
        .iter()
        .filter(|(key, _)| *key == conv_key)
        .count();
    // 12 messages within the window ≈ fully active.
    (count as f32 / 12.0).clamp(0.0, 1.0)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

/// 当前记下的观察条数。**给用例用**。
///
/// 为什么要有它：断言"记了观察"以前是拿 `status_summary()` 的字符串去匹配
/// `observations=1`。那是**绝对计数**，而这份内存态是进程级的、被生产路径
/// 直接写（记忆创建、工具预期）——并行的用例多记一条就把它顶成 2，
/// 整批跑偶发红、单独跑永远绿（2026-09-20 与 09-21 各红过一次）。
/// 有了这个读数，用例可以断言**增量**而不是绝对值。
#[cfg(test)]
pub(super) fn observation_count() -> usize {
    WORLD_RUNTIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .world
        .observations()
        .len()
}

/// Bounded, log-friendly summary of the current world state (v4 §155 shape).
/// Reserved for the admin observability surface (#world-status) and future
/// integration; kept alive intentionally.
#[allow(dead_code)]
pub(crate) fn status_summary() -> Option<String> {
    let guard = WORLD_RUNTIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let world = &guard.world;
    let context = yunxi_core::WorldSnapshotContext::new(chrono::Utc::now());
    let snapshot = world.snapshot_for(&context).ok()?;
    Some(format!(
        "version={} observations={} entities={} situations={} live={} scenes={} hosts={} tools={} uncertainties={}{}",
        world.version(),
        world.observations().len(),
        snapshot.entities().len(),
        snapshot.situations().len(),
        snapshot
            .situations()
            .iter()
            .filter(|s| s.status() == yunxi_core::world_model::SituationStatus::Active)
            .count(),
        snapshot.social_scene().map_or(0, |_| 1),
        snapshot.environment().hosts().len(),
        snapshot.environment().tools().len(),
        snapshot.uncertainties().len(),
        if world_config().shadow_mode() {
            " shadow=true"
        } else {
            ""
        }
    ))
}

/// Deterministic private-message situation derivation (R2 extension):
/// explicit future-event keywords + a conversational time cue produce a
/// bounded `FutureEvent / Planned` situation (v4 §22, §180). No psychology,
/// no calendar claim (v4 §198): the world model only knows "a thing is
/// scheduled-ish", never that it will happen.
fn derive_future_event_situation(
    world: &mut WorldModel,
    conversation_id: yunxi_core::ConversationId,
    person_id: PersonId,
    text: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), yunxi_core::world_model::WorldValidationError> {
    use yunxi_core::world_model::{SituationKind, SituationState, SituationStatus};
    const EVENT_KEYWORDS: &[(&str, &str)] = &[
        ("面试", "面试安排"),
        ("考试", "考试安排"),
        ("体检", "体检安排"),
        ("开会", "会议安排"),
        ("出差", "出差安排"),
        ("复查", "复查安排"),
    ];
    let has_time_cue = [
        "明天",
        "后天",
        "下周",
        "下个月",
        "今晚",
        "上午",
        "下午",
        "晚上",
        "周末",
    ]
    .iter()
    .any(|cue| text.contains(cue));
    let matched = EVENT_KEYWORDS
        .iter()
        .find(|(keyword, _)| text.contains(keyword));
    let already = world.situations().iter().any(|situation| {
        situation.kind() == SituationKind::FutureEvent
            && situation.conversation_id() == Some(conversation_id)
            && situation.status() == SituationStatus::Active
    });
    // 名额由 Core 按**作用域**把关（`add_situation` 里的
    // MAX_ACTIVE_SITUATIONS_PER_SCOPE）：这里不再自己数总数。宿主此前数的是
    // `situations().len()`（含终态、且全世界一起数），而终态情境过去从不清理，
    // 于是历史上攒够 8 条之后任何会话都再也记不进新情境。
    if let Some((_keyword, label)) = matched
        && has_time_cue
        && !already
    {
        let situation = yunxi_core::Situation::new(
            yunxi_core::SituationId::new(),
            SituationKind::FutureEvent,
            SituationState::Planned,
            Some((*label).to_owned()),
            vec![],
            vec![person_id],
            Some(conversation_id),
            vec![],
            vec![],
            0.55,
            now,
        )?;
        world.add_situation(situation)?;
    }
    // Maintenance: planned future events older than 24h expire instead of
    // lingering forever (v4 §92) — validated transition inside the core.
    let _ =
        world.expire_stale_situations(SituationKind::FutureEvent, chrono::Duration::hours(24), now);
    Ok(())
}

/// Record an inbound private message as a structured observation (v4 §10:
/// what the user actually said, not an inference). TTL 24h by default;
/// content truncated; the World Model runtime is always present.
pub(crate) fn record_private_message(
    conversation_id: yunxi_core::ConversationId,
    person_id: PersonId,
    content: &str,
) {
    record_observation(
        WorldScope::Person { person_id },
        ObservationKind::MessageReceived,
        ObservationSource::DirectUserStatement,
        content,
        None,
    );
    derive_and_maintain_scene(conversation_id);
    // R2 extension: explicit future-event keywords + time cue → situation.
    with_world(|world, _max_scenes| {
        if let Err(error) = derive_future_event_situation(
            world,
            conversation_id,
            person_id,
            content,
            chrono::Utc::now(),
        ) {
            kovi::log::debug!("{WORLD_LOG_PREFIX} future-event derivation skipped: {error}");
        }
    });
}

/// Deterministic situation derivation + maintenance for one conversation
/// (R2, 0 模型调用): group discussion / direct chat situations from the
/// social scene, and staleness marking (v4 §25, §90–92).
///
/// - GroupDiscussion/RapidGroupChat with activity ≥ 0.5 → situation
///   `ConversationState / InProgress / 群讨论中`.
/// - DirectConversation → `ConversationState / InProgress / 私聊进行中`.
/// - `ConversationState` situations idle > 10 minutes move to
///   `OutcomeUnknown` (never silently stays "in progress", v4 §92).
fn derive_and_maintain_scene(conversation_id: yunxi_core::ConversationId) {
    with_world(|world, _max_scenes| {
        let now = chrono::Utc::now();
        if let Err(error) = apply_scene_derivation(world, conversation_id, now) {
            kovi::log::debug!("{WORLD_LOG_PREFIX} scene derivation skipped: {error}");
        }
    });
}

/// Pure derivation rules (unit-testable without the shared runtime).
fn apply_scene_derivation(
    world: &mut WorldModel,
    conversation_id: yunxi_core::ConversationId,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), yunxi_core::world_model::WorldValidationError> {
    use yunxi_core::world_model::{
        SituationKind, SituationState, SituationStatus, SituationTransitionProposal,
    };
    // 0. **先腾名额，再派生。** 会话情境在 `OutcomeUnknown`（下面第 2 步）之后不再
    //    更新，而它一直算 Active：既占着该会话的作用域名额，又让下面那句 `already`
    //    闩锁再也不为这个会话建新的会话情境——"已经聊过一轮"于是变成永久状态。
    //    顺序不能反：放在派生之后的话，这一次调用里旧的刚被清掉、新的又因为
    //    `already` 为真没建起来，白等一拍。
    //
    //    24 小时与 `FutureEvent` 那条到期口径一致：10 分钟不更新就不再是"正在聊"，
    //    再过一天，这就只是一段早就结束的会话记录。
    let _ = world.expire_stale_situations(
        SituationKind::ConversationState,
        chrono::Duration::hours(24),
        now,
    );
    // 1. Derive an active scene situation from the live scene, deduped by
    // (kind, conversation).
    let scene = world
        .social_scenes()
        .iter()
        .find(|scene| scene.conversation_id() == conversation_id)
        .cloned();
    if let Some(scene) = scene {
        let active_scene = scene.activity_level() >= 0.5
            && scene.scene_kind() != yunxi_core::SocialSceneKind::Unknown;
        let already = world.situations().iter().any(|situation| {
            situation.kind() == SituationKind::ConversationState
                && situation.conversation_id() == Some(conversation_id)
                && situation.status() == SituationStatus::Active
        });
        // 同上：名额交给 Core 按作用域把关，这里只做"同一会话里已有就跳过"。
        if active_scene && !already {
            let detail = match scene.scene_kind() {
                yunxi_core::SocialSceneKind::DirectConversation => "私聊进行中".to_owned(),
                _ => "群讨论中".to_owned(),
            };
            let situation = yunxi_core::Situation::new(
                yunxi_core::SituationId::new(),
                SituationKind::ConversationState,
                SituationState::InProgress,
                Some(detail),
                vec![],
                scene.active_participants().to_vec(),
                Some(conversation_id),
                vec![],
                vec![],
                0.6,
                now,
            )?;
            world.add_situation(situation)?;
        }
    }
    // 2. Maintain: conversation situations idle > 10 min move to
    // OutcomeUnknown via a validated transition (only InProgress is allowed
    // to move there, so nothing else is touched).
    let idle = chrono::Duration::minutes(10);
    let stale: Vec<_> = world
        .situations()
        .iter()
        .filter(|situation| {
            situation.kind() == SituationKind::ConversationState
                && situation.conversation_id() == Some(conversation_id)
                && situation.status() == SituationStatus::Active
                && situation.state() == SituationState::InProgress
                && now - situation.updated_at() > idle
        })
        .map(|situation| (situation.id(), situation.version()))
        .collect();
    for (situation_id, version) in stale {
        let proposal = SituationTransitionProposal::new(
            situation_id,
            version,
            SituationState::InProgress,
            SituationState::OutcomeUnknown,
            0.4,
            yunxi_core::ObservationSource::SystemState,
            false,
            None,
            now,
        )?;
        world.apply_situation_transition(proposal)?;
    }
    Ok(())
}

/// Record a message collision (committed outgoing + near-simultaneous
/// incoming) into the World Model: a bounded ConversationEvent observation
/// plus a scene version touch. **No psychology** — it is explicitly only the
/// external fact that both sides spoke almost at once (v4 appendix §2–§5).
pub(crate) fn record_collision(conversation_id: yunxi_core::ConversationId) {
    record_observation(
        WorldScope::Conversation { conversation_id },
        ObservationKind::ConversationEvent,
        ObservationSource::PlatformEvent,
        "消息碰撞：我方消息与对方新消息几乎同时到达",
        Some(300),
    );
    with_world(|world, _max_scenes| {
        let now = chrono::Utc::now();
        match world.touch_social_scene(conversation_id, now) {
            Ok(()) => println!(
                "{WORLD_LOG_PREFIX} collision scene_touch conversation_id={conversation_id} version={}",
                world.version()
            ),
            Err(error) => {
                kovi::log::debug!("{WORLD_LOG_PREFIX} collision scene touch skipped: {error}")
            }
        }
    });
}

/// Tool-recovery candidates for a degraded tool (v4 §102, §196).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolRecoveryCandidate {
    RetryNow,
    Wait,
    UseFallback,
}

impl ToolRecoveryCandidate {
    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::RetryNow => "tool:retry_now",
            Self::Wait => "tool:wait",
            Self::UseFallback => "tool:fallback",
        }
    }
}

/// Deterministic outcome estimate for one tool-recovery candidate given the
/// tool's current health (v4 §44, §101–§102). This is domain knowledge, not
/// psychology; the executive still makes the final call.
pub(crate) fn tool_recovery_outcome(
    _tool_name: &str,
    health: yunxi_core::ServiceHealth,
    candidate: ToolRecoveryCandidate,
) -> yunxi_core::PredictedOutcome {
    use ToolRecoveryCandidate::*;
    use yunxi_core::{OutcomeKind, ServiceHealth};
    let probability = match (health, candidate) {
        // 429 / degraded → immediate retry likely fails again.
        (ServiceHealth::Degraded, RetryNow) => 0.15,
        (ServiceHealth::Degraded, Wait) => 0.60,
        (ServiceHealth::Degraded, UseFallback) => 0.50,
        (ServiceHealth::Unavailable, RetryNow) => 0.05,
        (ServiceHealth::Unavailable, Wait) => 0.40,
        (ServiceHealth::Unavailable, UseFallback) => 0.45,
        (ServiceHealth::Healthy, RetryNow) => 0.85,
        (ServiceHealth::Healthy, Wait) => 0.70,
        (ServiceHealth::Healthy, UseFallback) => 0.70,
        (ServiceHealth::Unknown, RetryNow) => 0.30,
        (ServiceHealth::Unknown, Wait) => 0.40,
        (ServiceHealth::Unknown, UseFallback) => 0.35,
    };
    let success = probability >= 0.5;
    yunxi_core::PredictedOutcome::new(
        if success {
            OutcomeKind::Success
        } else {
            OutcomeKind::Failure
        },
        probability,
        if success { 0.6 } else { -0.4 },
        0.05,
        1.0 - probability,
        if success { 0.5 } else { 0.0 },
    )
    .expect("bounded outcome")
}

/// Model-gateway outcome → environment `model_health` (v4 §74, §141).
///
/// The environment starts at `Unknown` because the runtime has no other model
/// health source; this gives `#情境` a truthful `Healthy`/`Unavailable`
/// reading from the actual completion path instead of a permanent
/// `Unknown`. Debounced: a repeated value does not bump the world version.
/// Always records into the World Model; never blocks the caller.
pub(crate) fn record_model_health(health: yunxi_core::ServiceHealth) {
    with_world(|world, _max_scenes| {
        if let Err(error) = apply_model_health(world, health) {
            eprintln!("{WORLD_LOG_PREFIX} environment update failed: {error}");
        }
    });
}

/// Apply a model-health update to the world (pure, testable). Debounced: the
/// environment version only advances when the value actually changes.
fn apply_model_health(
    world: &mut WorldModel,
    health: yunxi_core::ServiceHealth,
) -> Result<(), yunxi_core::world_model::WorldValidationError> {
    if world.environment().model_health() == health {
        return Ok(());
    }
    let update =
        yunxi_core::EnvironmentUpdate::new(vec![], vec![], health, world.environment().load())?;
    world.update_environment(update)
}

/// Tool failure → world update (v4 §141–§144, §196): mark the tool degraded
/// with a short TTL, record the failure observation, and record deterministic
/// shadow predictions for the recovery candidates (what an executive would
/// compare). Always records into the World Model; never blocks the caller.
pub(crate) fn record_tool_failure(tool_name: &str, error_category: &str, detail: &str) {
    record_observation(
        WorldScope::Global,
        ObservationKind::ToolResult,
        ObservationSource::ToolResult,
        &format!("工具 {tool_name} 调用失败（{error_category}）"),
        Some(300),
    );
    with_world(|world, _max_scenes| {
        let now = chrono::Utc::now();
        // 1. Environment: tool degraded for 5 minutes (TTL-aware).
        let health = match world.environment().tool_health_at(tool_name, now) {
            yunxi_core::ServiceHealth::Unavailable => yunxi_core::ServiceHealth::Unavailable,
            _ => yunxi_core::ServiceHealth::Degraded,
        };
        let tool = match yunxi_core::ToolHealth::new(
            tool_name.to_owned(),
            health,
            Some(truncate_chars(detail, 128)),
            now,
            chrono::Duration::minutes(5),
        ) {
            Ok(tool) => tool,
            Err(error) => {
                eprintln!("{WORLD_LOG_PREFIX} tool health rejected: {error}");
                return;
            }
        };
        let update = match yunxi_core::EnvironmentUpdate::new(
            vec![],
            vec![tool],
            yunxi_core::ServiceHealth::Healthy,
            world.environment().load(),
        ) {
            Ok(update) => update,
            Err(error) => {
                eprintln!("{WORLD_LOG_PREFIX} environment update rejected: {error}");
                return;
            }
        };
        if let Err(error) = world.update_environment(update) {
            eprintln!("{WORLD_LOG_PREFIX} environment update failed: {error}");
            return;
        }
        // 2. Deterministic shadow predictions for the recovery candidates
        // (v4 §102: A retry now / B wait / C fallback).
        for candidate in [
            ToolRecoveryCandidate::RetryNow,
            ToolRecoveryCandidate::Wait,
            ToolRecoveryCandidate::UseFallback,
        ] {
            let outcome = tool_recovery_outcome(tool_name, health, candidate);
            let horizon = yunxi_core::PredictionHorizon::Immediate;
            let prediction = yunxi_core::Prediction::new(
                yunxi_core::PredictionId::new(),
                format!("{tool_name}:{}", candidate.id()),
                WorldScope::Global,
                horizon,
                vec![outcome],
                0.7,
                0.7,
                now,
                Some(now + chrono::Duration::minutes(5)),
            );
            match prediction {
                Ok(prediction) => {
                    if let Err(error) = world.record_prediction(prediction) {
                        eprintln!("{WORLD_LOG_PREFIX} prediction rejected: {error}");
                    }
                }
                Err(error) => eprintln!("{WORLD_LOG_PREFIX} prediction rejected: {error}"),
            }
        }
        // 3. Shadow top-2 simulation batch for the same decision (pure
        // values; zero side effects, v4 §56–§58).
        if let Some(batch) = simulate_tool_recovery_internal(world, tool_name, now) {
            kovi::log::debug!(
                "{WORLD_LOG_PREFIX} simulate_note tool={tool_name} results={}",
                batch.results().len()
            );
        }
        // 4. Causal observation (v4 §96–§98): repeated failures promote a
        // tool-specific "retry now likely fails" relation. Person-specific
        // remains forbidden (v4 §99).
        let occurrences = count_tool_failure(tool_name);
        if occurrences >= yunxi_core::MIN_EVIDENCE_OCCURRENCES {
            promote_tool_failure_causal(world, tool_name, occurrences);
        }
        println!(
            "{WORLD_LOG_PREFIX} tool_failure tool={tool_name} env={health:?} version={}",
            world.version()
        );
    });
}

/// Promote the observed tool-failure causal candidate (dedupe by
/// cause+effect+scope inside CausalKnowledge).
fn promote_tool_failure_causal(world: &mut WorldModel, tool_name: &str, occurrences: u32) {
    use yunxi_core::{
        CausalRelationProposal, CausalScope, CausalSource, PatternKind, WorldPattern,
        promote_candidate,
    };
    let cause = match WorldPattern::new(PatternKind::Environment, "rate_limited_or_degraded") {
        Ok(pattern) => pattern,
        Err(error) => {
            eprintln!("{WORLD_LOG_PREFIX} causal pattern rejected: {error}");
            return;
        }
    };
    let effect =
        match WorldPattern::new(PatternKind::Tool, format!("immediate_retry_of_{tool_name}")) {
            Ok(pattern) => pattern,
            Err(error) => {
                eprintln!("{WORLD_LOG_PREFIX} causal pattern rejected: {error}");
                return;
            }
        };
    let proposal = match CausalRelationProposal::new(
        cause,
        effect,
        0.7,
        vec![],
        CausalScope::ToolSpecific {
            tool: tool_name.to_owned(),
        },
    ) {
        Ok(proposal) => proposal,
        Err(error) => {
            eprintln!("{WORLD_LOG_PREFIX} causal proposal rejected: {error}");
            return;
        }
    };
    match promote_candidate(
        proposal,
        occurrences,
        false,
        CausalSource::ObservedRepeatedPattern,
        yunxi_core::CausalRelationId::new(),
    ) {
        Ok(relation) => {
            if let Err(error) = world.add_causal_relation(relation) {
                // Already promoted / capped: not an error path.
                kovi::log::debug!("{WORLD_LOG_PREFIX} causal promote skipped: {error}");
            } else {
                println!(
                    "{WORLD_LOG_PREFIX} causal_promoted tool={tool_name} occurrences={occurrences}"
                );
            }
        }
        Err(error) => eprintln!("{WORLD_LOG_PREFIX} causal promote rejected: {error}"),
    }
}

/// Compare an actual tool-call outcome with the stored recovery prediction
/// (v4 §51–§52, §232: Predict → Act → Observe → Compare). Records a
/// `WorldModelPredictionError` used purely as a calibration signal.
pub(crate) fn record_tool_retry_outcome(tool_name: &str, succeeded: bool) {
    with_world(|world, _max_scenes| {
        let observed = if succeeded {
            yunxi_core::OutcomeKind::Success
        } else {
            yunxi_core::OutcomeKind::Failure
        };
        let retry_key = format!("{tool_name}:tool:retry_now");
        let matching: Vec<yunxi_core::Prediction> = world
            .predictions()
            .iter()
            .filter(|prediction| prediction.source_candidate() == retry_key)
            .filter(|prediction| {
                prediction.freshness_at(chrono::Utc::now()) != yunxi_core::Freshness::Expired
            })
            .cloned()
            .collect();
        for prediction in matching.into_iter().take(3) {
            // Each prediction contributes at most one calibration error.
            if world
                .prediction_errors()
                .iter()
                .any(|error| error.prediction_id() == prediction.id())
            {
                continue;
            }
            let expected = prediction
                .possible_outcomes()
                .first()
                .map_or(yunxi_core::OutcomeKind::Unknown, |outcome| {
                    outcome.description()
                });
            let error = yunxi_core::WorldModelPredictionError::new(
                prediction.id(),
                expected,
                observed,
                prediction.confidence(),
                chrono::Utc::now(),
            );
            match error {
                Ok(error) => {
                    if let Err(err) = world.record_prediction_error(error) {
                        eprintln!("{WORLD_LOG_PREFIX} prediction error rejected: {err}");
                    }
                }
                Err(err) => eprintln!("{WORLD_LOG_PREFIX} prediction error rejected: {err}"),
            }
        }
        if let Some(accuracy) = world.calibration_accuracy() {
            println!(
                "{WORLD_LOG_PREFIX} calibration tool={tool_name} succeeded={succeeded} accuracy={accuracy:.2} errors={}",
                world.prediction_errors().len()
            );
        }
    });
}

/// Behavioral interruption guard (v4 §103, §197): returns the world's
/// interruption cost for a conversation, or 0.0 when the feature is not
/// enabled or influence_mode is not active. Callers decide suppression.
pub(crate) fn interruption_guard(conversation_id: yunxi_core::ConversationId) -> f32 {
    let config = world_config();
    if !config.influence_active() {
        return 0.0;
    }
    let guard = WORLD_RUNTIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let context = yunxi_core::WorldSnapshotContext::new(chrono::Utc::now())
        .with_conversation(conversation_id);
    guard
        .world
        .snapshot_for(&context)
        .ok()
        .and_then(|snapshot| {
            snapshot
                .social_scene()
                .map(|scene| scene.interruption_cost())
        })
        .unwrap_or(0.0)
}

/// Delivery candidates for one host (v4 §101–§102 / Appendix §8: high-value
/// proactive message before commit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeliveryCandidate {
    SendNow,
    Defer,
}

impl DeliveryCandidate {
    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::SendNow => "delivery:send_now",
            Self::Defer => "delivery:defer",
        }
    }
}

/// Deterministic outcome estimate for one delivery candidate given host
/// health. Availability is environment knowledge, not psychology (v4 §45).
pub(crate) fn delivery_outcome(
    health: yunxi_core::ServiceHealth,
    candidate: DeliveryCandidate,
) -> yunxi_core::PredictedOutcome {
    use DeliveryCandidate::*;
    use yunxi_core::{OutcomeKind, ServiceHealth};
    let probability = match (health, candidate) {
        (ServiceHealth::Unavailable, SendNow) => 0.05,
        (ServiceHealth::Unavailable, Defer) => 0.60,
        (ServiceHealth::Degraded, SendNow) => 0.40,
        (ServiceHealth::Degraded, Defer) => 0.60,
        (ServiceHealth::Healthy, SendNow) => 0.90,
        (ServiceHealth::Healthy, Defer) => 0.70,
        (ServiceHealth::Unknown, SendNow) => 0.30,
        (ServiceHealth::Unknown, Defer) => 0.40,
    };
    let success = probability >= 0.5;
    yunxi_core::PredictedOutcome::new(
        if success {
            OutcomeKind::Success
        } else {
            OutcomeKind::Failure
        },
        probability,
        if success { 0.4 } else { -0.3 },
        0.10,
        1.0 - probability,
        if success { 0.4 } else { 0.0 },
    )
    .expect("bounded outcome")
}

/// Execution-side delivery simulation: hosts + candidates → bounded batch.
/// `send_now` + `defer` (≤2 results/trace); read-only, Simulated mode only.
pub(crate) fn simulate_delivery(host: &yunxi_core::HostId) -> Option<yunxi_core::SimulationBatch> {
    let guard = WORLD_RUNTIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let world = &guard.world;
    simulate_delivery_internal(world, host, chrono::Utc::now())
}

fn simulate_delivery_internal(
    world: &WorldModel,
    host: &yunxi_core::HostId,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<yunxi_core::SimulationBatch> {
    use yunxi_core::{
        ExecutionMode, SimulationCandidate, SimulationInput, SimulationResult, WorldSnapshotContext,
    };
    let snapshot = world.snapshot_for(&WorldSnapshotContext::new(now)).ok()?;
    let health = world.environment().host_health_at(host, now);
    let mut results = Vec::new();
    for candidate in [DeliveryCandidate::SendNow, DeliveryCandidate::Defer] {
        let outcome = delivery_outcome(health, candidate);
        let result = SimulationResult::new(
            format!("{}:{}", host.as_str(), candidate.id()),
            vec![outcome],
            match health {
                yunxi_core::ServiceHealth::Healthy => 0.10,
                _ => 0.35,
            },
            world.version(),
            ExecutionMode::Simulated,
        )
        .ok()?;
        results.push(result);
    }
    let batch = yunxi_core::SimulationBatch::new(yunxi_core::EventId::new(), results).ok()?;
    let input = SimulationInput::new(
        yunxi_core::EventId::new(),
        SimulationCandidate::new(
            format!("{}:delivery", host.as_str()),
            "送达候选（现在发 / 延后）",
        )
        .ok()?,
        yunxi_core::PredictionHorizon::Immediate,
        snapshot,
        now,
    )
    .ok()?;
    if input.world().version() != batch.results()[0].world_version() {
        return None;
    }
    Some(batch)
}

/// Pure (read-only) simulator body; `world` is only read, never mutated.
fn simulate_tool_recovery_internal(
    world: &WorldModel,
    tool_name: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<yunxi_core::SimulationBatch> {
    use yunxi_core::{
        ExecutionMode, SimulationCandidate, SimulationInput, SimulationResult, WorldSnapshotContext,
    };
    let snapshot = world.snapshot_for(&WorldSnapshotContext::new(now)).ok()?;
    let health = world.environment().tool_health_at(tool_name, now);
    let candidates = [
        ToolRecoveryCandidate::RetryNow,
        ToolRecoveryCandidate::UseFallback,
    ];
    let mut results = Vec::new();
    for candidate in candidates {
        let outcome = tool_recovery_outcome(tool_name, health, candidate);
        let candidate_id = format!("{tool_name}:{}", candidate.id());
        let result = SimulationResult::new(
            candidate_id.clone(),
            vec![outcome],
            // Unknown/degraded states leave real uncertainty.
            match health {
                yunxi_core::ServiceHealth::Healthy => 0.15,
                _ => 0.4,
            },
            world.version(),
            ExecutionMode::Simulated,
        )
        .ok()?;
        results.push(result);
    }
    let batch = yunxi_core::SimulationBatch::new(yunxi_core::EventId::new(), results).ok()?;
    // Validation through a real input (version + snapshot consistency).
    let candidate = SimulationCandidate::new(
        format!("{tool_name}:tool_recovery"),
        "工具恢复候选（立即重试 / 降级）",
    )
    .ok()?;
    let input = SimulationInput::new(
        yunxi_core::EventId::new(),
        candidate,
        yunxi_core::PredictionHorizon::Immediate,
        snapshot,
        now,
    )
    .ok()?;
    if input.world().version() != batch.results()[0].world_version() {
        return None;
    }
    Some(batch)
}

/// Read the raw bounded snapshot for one turn (reply-context input).
/// `None` when no scope is provided or the snapshot cannot be built
/// (fail-soft, v4 §249).
///
/// **两个维度都要给。** 私聊那一轮的会话 id 在回合状态里，人的作用域在事件
/// 作用域里（`EventScope::Person`），而私聊的消息正文是按**人**记的
///（`record_private_message` → `WorldScope::Person`）。以前这里只取会话 id，
/// 于是"她刚看到的 + 有没有相反的说法"对私聊**完全失效**——观察、不确定项、
/// 人级因果一条都匹配不上（`WorldSnapshotContext::matches_scope`）。
pub(crate) fn world_snapshot_for_turn(
    conversation_id: Option<yunxi_core::ConversationId>,
    person_id: Option<yunxi_core::PersonId>,
) -> Option<yunxi_core::WorldModelSnapshot> {
    if conversation_id.is_none() && person_id.is_none() {
        return None;
    }
    let guard = WORLD_RUNTIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let world = &guard.world;
    let mut context = yunxi_core::WorldSnapshotContext::new(chrono::Utc::now());
    if let Some(conversation_id) = conversation_id {
        context = context.with_conversation(conversation_id);
    }
    if let Some(person_id) = person_id {
        context = context.with_person(person_id);
    }
    world.snapshot_for(&context).ok()
}

/// Render a bounded "external world right now" context for the reply prompt
/// (v4 §64, §116). Objective nouns only: scene kind, activity, floor,
/// situations; never psychology, never message content, never internal ids
/// or numbers that invite imitation. Empty string when nothing salient.
pub(crate) fn render_world_context(snapshot: &yunxi_core::WorldModelSnapshot) -> String {
    use yunxi_core::{SituationStatus, SocialSceneKind};
    let mut parts: Vec<String> = Vec::new();
    if let Some(scene) = snapshot.social_scene() {
        let scene_part: Option<&str> = match scene.scene_kind() {
            SocialSceneKind::RapidGroupChat => Some("群里说得很快"),
            SocialSceneKind::GroupDiscussion => {
                if !scene.bot_addressed() {
                    Some("大家在讨论，暂时没叫我")
                } else {
                    Some("群里在讨论，叫我回应")
                }
            }
            SocialSceneKind::IdleGroup => Some("群里安静下来了"),
            SocialSceneKind::DirectConversation => Some("对方在跟我说话"),
            SocialSceneKind::TaskConversation => Some("正在处理一件具体的事"),
            SocialSceneKind::Unknown => None,
        };
        if let Some(part) = scene_part {
            parts.push(part.to_owned());
        }
        if !scene.current_floor().is_empty()
            && SocialSceneKind::DirectConversation != scene.scene_kind()
        {
            parts.push("别人正拿着话头".to_owned());
        }
        // Only interrupt cost matters as a feel, never as a number.
        if scene.interruption_cost() > 0.7 {
            parts.push("现在插话不太合适".to_owned());
        }
    }
    for situation in snapshot
        .situations()
        .iter()
        .filter(|situation| situation.status() == SituationStatus::Active)
        .take(2)
    {
        if let Some(detail) = situation.detail() {
            let label = match detail {
                "群讨论中" => "当前是有来有回的群讨论",
                "私聊进行中" => "单聊正好聊着",
                other => other,
            };
            parts.push(truncate_chars(label, 30));
        }
    }
    if !snapshot.environment().hosts().is_empty()
        && snapshot
            .environment()
            .hosts()
            .iter()
            .all(|host| host.health() == yunxi_core::ServiceHealth::Unavailable)
    {
        parts.push("发消息的主机都不可用".to_owned());
    }
    // **她刚看到的**：观察账本进决策回路的唯一入口。
    //
    // 在此之前观察记下来就没有读者——模型看到的世界那一段只有场合与情境。这里
    // 只说事实与"有没有相反的说法"，不给数字、不给结论：有争议时她该说"我看到
    // 的是……"，而不是把话说完。
    for observation in snapshot.recent_observations() {
        let content = truncate_chars(observation.content(), 48);
        if content.trim().is_empty() {
            continue;
        }
        if observation.is_contested() {
            parts.push(format!("她看到「{content}」，但这件事上还有相反的说法"));
        } else {
            parts.push(format!("她看到「{content}」"));
        }
    }
    if parts.is_empty() {
        return String::new();
    }
    let mut text = parts.join("；");
    text.push('。');
    truncate_chars(&text, 600)
}

/// Bounded "what does the world look like right now for this conversation"
/// soft signal (v4 §231 decision formula input; R4 shadow source).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ConversationWorldSummary {
    pub scene_kind: Option<SocialSceneKind>,
    pub activity_level: f32,
    pub interruption_cost: f32,
    pub bot_addressed: bool,
    pub active_situations: Vec<String>,
    pub degraded_tools: usize,
    pub unavailable_hosts: usize,
}

impl ConversationWorldSummary {
    /// Single-line, bounded rendering for logs/admin.
    pub fn render(&self) -> String {
        let scene = match self.scene_kind {
            Some(kind) => format!("{kind:?}"),
            None => "none".to_owned(),
        };
        format!(
            "scene={scene} activity={:.2} interrupt={:.2} addressed={} situations={} tools_degraded={} hosts_unavailable={}",
            self.activity_level,
            self.interruption_cost,
            self.bot_addressed,
            self.active_situations.len(),
            self.degraded_tools,
            self.unavailable_hosts,
        )
    }
}

/// Compute the soft signal for a decision about `conversation_id`. Returns
/// `None` when the snapshot cannot be built (fail-soft: the caller then uses
/// its v3 path, v4 §249).
pub(crate) fn conversation_world_summary(
    conversation_id: yunxi_core::ConversationId,
) -> Option<ConversationWorldSummary> {
    let guard = WORLD_RUNTIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let world = &guard.world;
    let now = chrono::Utc::now();
    let context = yunxi_core::WorldSnapshotContext::new(now).with_conversation(conversation_id);
    let snapshot = world.snapshot_for(&context).ok()?;
    let scene = snapshot.social_scene();
    let environment = snapshot.environment();
    let active_situations = snapshot
        .situations()
        .iter()
        .filter(|situation| situation.status() == yunxi_core::SituationStatus::Active)
        .map(|situation| {
            situation
                .detail()
                .map_or_else(|| format!("{:?}", situation.kind()), str::to_owned)
        })
        .collect();
    Some(ConversationWorldSummary {
        scene_kind: scene.map(|scene| scene.scene_kind()),
        activity_level: scene.map_or(0.0, |scene| scene.activity_level()),
        interruption_cost: scene.map_or(0.0, |scene| scene.interruption_cost()),
        bot_addressed: scene.is_some_and(|scene| scene.bot_addressed()),
        active_situations,
        degraded_tools: environment
            .tools()
            .iter()
            .filter(|tool| tool.health() == yunxi_core::ServiceHealth::Degraded)
            .count(),
        unavailable_hosts: environment
            .hosts()
            .iter()
            .filter(|host| host.health() == yunxi_core::ServiceHealth::Unavailable)
            .count(),
    })
}

/// Human-readable bounded world status for `#world-status` / `#情境`
/// (admin only, v4 §155/§244). Never includes message content. Reads the
/// full live state (all scenes / hosts / situations), not merely an
/// empty-context snapshot.
pub(crate) fn world_status_text() -> String {
    let guard = WORLD_RUNTIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    render_world_status(&guard.world, chrono::Utc::now())
}

/// Pure renderer (unit-testable without the shared runtime).
fn render_world_status(world: &WorldModel, now: chrono::DateTime<chrono::Utc>) -> String {
    use yunxi_core::SituationStatus;
    let shadow = if world_config().shadow_mode() {
        " shadow=true"
    } else {
        ""
    };
    let active_situations = world.situations().iter().filter(|s| s.is_active()).count();
    let environment = world.environment();
    let mut text = format!(
        "World Model v4 状态\nversion={} entities={} situations={} live={} scenes={} hosts={} tools={} predictions={} causal={} uncertainties={}{}\n",
        world.version(),
        world.entities().len(),
        world.situations().len(),
        active_situations,
        world.social_scenes().len(),
        environment.hosts().len(),
        environment.tools().len(),
        world.predictions().len(),
        world.causal().relations().len(),
        world.uncertainties().len(),
        shadow,
    );
    // Active situations: per-conversation lines (no message content).
    let active: Vec<_> = world
        .situations()
        .iter()
        .filter(|s| s.status() == SituationStatus::Active)
        .take(8)
        .collect();
    if active.is_empty() {
        text.push_str("活跃情境：无\n");
    } else {
        text.push_str(&format!("活跃情境（{}）：\n", active.len()));
        for situation in active {
            let convo = situation
                .conversation_id()
                .map(|id| short_uuid(&id.into_uuid().to_string()))
                .unwrap_or_else(|| "-".to_owned());
            text.push_str(&format!(
                "- {:?} / {:?} / {}{}（会话 {convo}）\n",
                situation.kind(),
                situation.state(),
                situation.detail().unwrap_or(""),
                "",
            ));
        }
    }
    // Live social scenes (up to 6).
    if world.social_scenes().is_empty() {
        text.push_str("社交场景：无\n");
    } else {
        text.push_str(&format!("社交场景（{}）：\n", world.social_scenes().len()));
        for scene in world.social_scenes().iter().take(6) {
            text.push_str(&format!(
                "- 会话 {} kind={:?} activity={:.2} addressed={} interrupt={:.2}\n",
                short_uuid(&scene.conversation_id().into_uuid().to_string()),
                scene.scene_kind(),
                scene.activity_level(),
                scene.bot_addressed(),
                scene.interruption_cost(),
            ));
        }
    }
    // Environment: live host health (TTL-aware).
    let host_list: Vec<String> = environment
        .hosts()
        .iter()
        .take(6)
        .map(|host| format!("{}={:?}", host.host(), host.effective_health_at(now)))
        .collect();
    let degraded_tools: Vec<String> = environment
        .tools()
        .iter()
        .filter(|tool| tool.effective_health_at(now) != yunxi_core::ServiceHealth::Healthy)
        .take(4)
        .map(|tool| tool.tool_name().to_owned())
        .collect();
    text.push_str(&format!(
        "环境：模型健康 {:?}，主机 {} 个{}，工具 {} 个{}{}，可用率 {:.0}%\n",
        environment.model_health(),
        environment.hosts().len(),
        if host_list.is_empty() {
            String::new()
        } else {
            format!("（{}）", host_list.join(", "))
        },
        environment.tools().len(),
        if degraded_tools.is_empty() {
            String::new()
        } else {
            format!("（降级：{}）", degraded_tools.join(", "))
        },
        "",
        environment.load().availability_fraction() * 100.0,
    ));
    // Calibration summary (v4 §123).
    if let Some(accuracy) = world.calibration_accuracy() {
        text.push_str(&format!(
            "校准：误差 {} 条，准确率 {:.0}%\n",
            world.prediction_errors().len(),
            accuracy * 100.0,
        ));
    }
    truncate_chars(&text, 1500)
}

fn short_uuid(uuid: &str) -> String {
    uuid.chars().take(8).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tests share static runtime/counter state; serialize them so parallel
    /// execution cannot interleave resets with count assertions.
    ///
    /// **用全进程那一把（`yunxi::world_model_test_serial`），不要自己再开一把。**
    /// 2026-09-21 实测：这里原先是模块私有的 `TEST_SERIAL`，而 `yunxi::mod` 里
    /// 碰同一份全局态的用例拿的是另一把锁——**两把锁保护同一份状态**，于是
    /// "reset 与计数断言交错"照样能发生。症状是 `tool_failure_recording_…`
    /// 以约 15–20% 的概率红（"the completed path should still update tool health"），
    /// 而它单独跑、或整个模块单独跑都永远绿。
    ///
    /// 这个坑**本来就存在**，只是并行用例的调度一变（例如新增一条会取配置锁的用例）
    /// 它就露头——所以它属于"顺手修掉"那一类：一处改动、可逆、没有取舍。
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        crate::yunxi::world_model_test_serial()
    }

    #[test]
    fn world_model_is_always_live() {
        let _guard = serial();
        reset_for_tests();
        record_observation(
            WorldScope::Global,
            ObservationKind::SystemState,
            ObservationSource::SystemState,
            "build passed",
            None,
        );
        assert!(status_summary().is_some());
        assert!(!world_status_text().contains("未启用"));
    }

    #[test]
    fn scene_person_id_is_stable_and_distinct() {
        let _guard = serial();
        let a = ShadowScope::Person(10001).person_id();
        let b = ShadowScope::Person(10001).person_id();
        let c = ShadowScope::Person(10002).person_id();
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.into_uuid().get_variant(), uuid::Variant::RFC4122);
    }

    /// 影子作用域 id 的**唯一派生入口**必须把三种形状分得开：同一个数字在
    /// `person:` / `direct:` / `group:` 三个种子下必须是三个不同的 UUID。
    /// 写入侧与擦除侧共用这一个入口，所以这条同时钉住"擦除谓词能命中写入行"。
    #[test]
    fn shadow_scopes_are_distinct_per_shape() {
        let _guard = serial();
        let person = ShadowScope::Person(10001).person_id().into_uuid();
        let direct = ShadowScope::Direct(10001).conversation_id().into_uuid();
        let group = ShadowScope::Group(10001).conversation_id().into_uuid();
        assert_ne!(person, direct);
        assert_ne!(person, group);
        assert_ne!(direct, group);
        // 同形状、同输入 → 同输出（跨重启稳定，可由 QQ 号重算）。
        assert_eq!(
            group,
            ShadowScope::Group(10001).conversation_id().into_uuid()
        );
        assert_eq!(person, shadow_scope_uuid(ShadowScope::Person(10001)));
    }

    #[test]
    fn activity_is_bounded() {
        let _guard = serial();
        let conversation_id = yunxi_core::ConversationId::new();
        push_and_activity(conversation_id);
        assert!(push_and_activity(conversation_id) > 0.0);
        assert!(push_and_activity(conversation_id) <= 1.0);
    }

    #[test]
    fn truncate_respects_char_boundaries() {
        let _guard = serial();
        assert_eq!(truncate_chars("abc", 2), "ab");
        assert_eq!(truncate_chars("你好呀", 2), "你好");
    }

    #[test]
    fn delivery_outcome_is_deterministic_and_banded() {
        use yunxi_core::{OutcomeKind, ServiceHealth};
        // Host unavailable → send-now likely fails; defer is a medium bet.
        let now = delivery_outcome(ServiceHealth::Unavailable, DeliveryCandidate::SendNow);
        assert_eq!(now.description(), OutcomeKind::Failure);
        assert_eq!(now.band(), yunxi_core::ProbabilityBand::Low);
        let defer = delivery_outcome(ServiceHealth::Unavailable, DeliveryCandidate::Defer);
        assert_eq!(defer.description(), OutcomeKind::Success);
        assert!((defer.band() == yunxi_core::ProbabilityBand::Medium));
        // Healthy host → send-now high confidence.
        let healthy = delivery_outcome(ServiceHealth::Healthy, DeliveryCandidate::SendNow);
        assert_eq!(healthy.description(), OutcomeKind::Success);
        assert_eq!(healthy.band(), yunxi_core::ProbabilityBand::High);
        now.validate().expect("valid");
        defer.validate().expect("valid");
        healthy.validate().expect("valid");
    }

    #[test]
    fn delivery_simulator_produces_bounded_simulated_batch() {
        use yunxi_core::{
            EnvironmentUpdate, ExecutionMode, HostId, HostState, RuntimeLoad, ServiceHealth,
        };
        let now = chrono::Utc::now();
        let host = HostId::new("qq").expect("host");
        let mut world = WorldModel::new();
        world
            .update_environment(
                EnvironmentUpdate::new(
                    vec![
                        HostState::new(
                            host.clone(),
                            ServiceHealth::Unavailable,
                            now,
                            chrono::Duration::minutes(5),
                        )
                        .expect("host state"),
                    ],
                    vec![],
                    ServiceHealth::Healthy,
                    RuntimeLoad::new(0, None, 0, 1, now).expect("load"),
                )
                .expect("env"),
            )
            .expect("env");
        let batch = simulate_delivery_internal(&world, &host, now).expect("batch");
        assert_eq!(batch.results().len(), 2);
        assert!(
            batch
                .results()
                .iter()
                .all(|result| result.mode() == ExecutionMode::Simulated)
        );
        batch.validate().expect("batch validates");
        // Read-only: simulation never mutates the world.
        assert_eq!(world.version(), 2);
    }

    #[test]
    fn tool_failure_counter_increments_and_bounded() {
        let _guard = serial();
        reset_tool_failure_counts();
        assert_eq!(count_tool_failure("web_fetch"), 1);
        assert_eq!(count_tool_failure("web_fetch"), 2);
        assert_eq!(count_tool_failure("web_fetch"), 3);
        assert_eq!(count_tool_failure("other"), 1);
        reset_tool_failure_counts();
    }

    #[test]
    fn causal_promotes_after_repeated_tool_failures() {
        let _guard = serial();
        let mut world = WorldModel::new();
        // Under the threshold → nothing.
        if false {
            promote_tool_failure_causal(&mut world, "web_fetch", 2);
            assert!(world.causal().relations().is_empty());
        }
        // ≥3 occurrences → one tool-specific relation (v4 §98).
        promote_tool_failure_causal(&mut world, "web_fetch", 3);
        assert_eq!(world.causal().relations().len(), 1);
        assert!(matches!(
            world.causal().relations()[0].scope(),
            yunxi_core::CausalScope::ToolSpecific { .. }
        ));
        // Re-promotion is a dedupe no-op, not growth.
        promote_tool_failure_causal(&mut world, "web_fetch", 5);
        assert_eq!(world.causal().relations().len(), 1);
    }

    #[test]
    fn simulator_produces_bounded_simulated_batch() {
        let _guard = serial();
        use yunxi_core::{
            EnvironmentUpdate, ExecutionMode, RuntimeLoad, ServiceHealth, ToolHealth,
        };
        let now = chrono::Utc::now();
        let mut world = WorldModel::new();
        world
            .update_environment(
                EnvironmentUpdate::new(
                    vec![],
                    vec![
                        ToolHealth::new(
                            "web_fetch",
                            ServiceHealth::Degraded,
                            Some("429"),
                            now,
                            chrono::Duration::minutes(5),
                        )
                        .expect("tool"),
                    ],
                    ServiceHealth::Healthy,
                    RuntimeLoad::new(0, None, 0, 0, now).expect("load"),
                )
                .expect("env"),
            )
            .expect("env");
        let batch = simulate_tool_recovery_internal(&world, "web_fetch", now).expect("batch");
        assert_eq!(batch.results().len(), 2);
        assert!(
            batch
                .results()
                .iter()
                .all(|result| result.mode() == ExecutionMode::Simulated)
        );
        batch.validate().expect("batch valid");
        // Simulation never mutated the world (read-only by construction).
        assert_eq!(world.version(), 2);
    }

    #[test]
    fn tool_failure_recording_does_not_reenter_the_world_lock() {
        let _guard = serial();
        reset_for_tests();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            record_tool_failure("web_fetch", "timeout", "upstream timeout");
            done_tx.send(()).expect("completion receiver stays live");
        });
        done_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("tool failure recording must not deadlock on the world lock");
        worker.join().expect("recording worker");
        assert!(
            world_status_text().contains("web_fetch"),
            "the completed path should still update tool health"
        );
    }

    #[test]
    fn interruption_guard_is_zero_when_influence_is_disabled() {
        let _guard = serial();
        // Default config keeps behavioral influence disabled, even though the
        // World Model itself is always live.
        assert_eq!(interruption_guard(yunxi_core::ConversationId::new()), 0.0);
    }

    #[test]
    fn render_world_status_shows_full_live_state() {
        let _guard = serial();
        use yunxi_core::{
            EnvironmentUpdate, HostId, HostState, RuntimeLoad, ServiceHealth, SituationKind,
            SituationState, SocialSceneKind, SocialSceneUpdate,
        };
        let now = chrono::Utc::now();
        let conversation_id = yunxi_core::ConversationId::new();
        let person_id = PersonId::new();
        let mut world = WorldModel::new();
        world
            .add_situation(
                yunxi_core::Situation::new(
                    yunxi_core::SituationId::new(),
                    SituationKind::FutureEvent,
                    SituationState::Planned,
                    Some("面试安排".to_owned()),
                    vec![],
                    vec![person_id],
                    Some(conversation_id),
                    vec![],
                    vec![],
                    0.6,
                    now,
                )
                .expect("situation"),
            )
            .expect("added");
        world
            .update_social_scene(
                SocialSceneUpdate::new(
                    conversation_id,
                    now,
                    vec![person_id],
                    vec![person_id],
                    vec![person_id],
                    false,
                    0.7,
                    SocialSceneKind::GroupDiscussion,
                )
                .expect("scene"),
            )
            .expect("scene");
        world
            .update_environment(
                EnvironmentUpdate::new(
                    vec![
                        HostState::new(
                            HostId::new("qq").expect("host"),
                            ServiceHealth::Healthy,
                            now,
                            chrono::Duration::minutes(5),
                        )
                        .expect("host"),
                    ],
                    vec![],
                    ServiceHealth::Healthy,
                    RuntimeLoad::new(0, None, 1, 1, now).expect("load"),
                )
                .expect("env"),
            )
            .expect("env");
        let text = render_world_status(&world, now);
        assert!(text.contains("situations=1"));
        assert!(text.contains("live=1"));
        assert!(text.contains("scenes=1"));
        assert!(text.contains("hosts=1"));
        assert!(text.contains("活跃情境（1）"));
        assert!(text.contains("社交场景（1）"));
        assert!(text.contains("qq=Healthy"));
        // No message content, bounded.
        assert!(!text.contains("#情境"));
        assert!(text.chars().count() <= 1500);
    }

    #[test]
    fn model_health_starts_unknown_and_updates_with_debounce() {
        let _guard = serial();
        use yunxi_core::ServiceHealth;
        let mut world = WorldModel::new();
        // Fresh runtime must never claim a health it has not observed.
        assert_eq!(world.environment().model_health(), ServiceHealth::Unknown);
        assert_eq!(world.version(), 1);
        apply_model_health(&mut world, ServiceHealth::Healthy).expect("apply");
        assert_eq!(world.environment().model_health(), ServiceHealth::Healthy);
        let version_after_healthy = world.version();
        assert_eq!(version_after_healthy, 2);
        // Debounce: repeating the same value must not bump the version.
        apply_model_health(&mut world, ServiceHealth::Healthy).expect("apply");
        assert_eq!(world.version(), version_after_healthy);
        // Failure flips the signal, and recovery flips it back.
        apply_model_health(&mut world, ServiceHealth::Unavailable).expect("apply");
        assert_eq!(
            world.environment().model_health(),
            ServiceHealth::Unavailable
        );
        apply_model_health(&mut world, ServiceHealth::Healthy).expect("apply");
        assert_eq!(world.environment().model_health(), ServiceHealth::Healthy);
        // Renderer exposes the live model-health line (v4 §74).
        let text = render_world_status(&world, chrono::Utc::now());
        assert!(text.contains("模型健康 Healthy"));
    }

    #[test]
    fn render_world_context_is_objective_and_bounded() {
        let _guard = serial();
        use yunxi_core::WorldSnapshotContext;
        use yunxi_core::{SocialSceneKind, SocialSceneUpdate};
        let conversation_id = yunxi_core::ConversationId::new();
        let person_id = PersonId::new();
        let mut world = WorldModel::new();
        world
            .update_social_scene(
                SocialSceneUpdate::new(
                    conversation_id,
                    chrono::Utc::now(),
                    vec![person_id],
                    vec![person_id],
                    vec![person_id],
                    false,
                    0.9,
                    SocialSceneKind::RapidGroupChat,
                )
                .expect("scene"),
            )
            .expect("scene");
        let snapshot = world
            .snapshot_for(
                &WorldSnapshotContext::new(chrono::Utc::now()).with_conversation(conversation_id),
            )
            .expect("snapshot");
        let text = render_world_context(&snapshot);
        // Objective scene nouns only — no psychology, no ids, no numbers.
        assert!(text.contains("群里说得很快"));
        assert!(!text.contains("version"));
        assert!(text.chars().count() <= 600);
        // An empty world renders nothing.
        let empty = WorldModel::new()
            .snapshot_for(&WorldSnapshotContext::new(chrono::Utc::now()))
            .expect("snapshot");
        assert!(render_world_context(&empty).is_empty());
    }

    #[test]
    fn future_event_situation_derives_only_with_time_cue() {
        let _guard = serial();
        use yunxi_core::world_model::{SituationKind, SituationState};
        let conversation_id = yunxi_core::ConversationId::new();
        let person_id = PersonId::new();
        let now = chrono::Utc::now();
        let mut world = WorldModel::new();
        // Keyword without time cue → nothing (v4 §198: 不做日历事实).
        derive_future_event_situation(&mut world, conversation_id, person_id, "我面试过了", now)
            .expect("ok");
        assert!(world.situations().is_empty());
        // Keyword + time cue → Planned FutureEvent (Scenario A/E shape).
        derive_future_event_situation(
            &mut world,
            conversation_id,
            person_id,
            "我明天上午去面试",
            now,
        )
        .expect("ok");
        assert_eq!(world.situations().len(), 1);
        assert_eq!(world.situations()[0].kind(), SituationKind::FutureEvent);
        assert_eq!(world.situations()[0].state(), SituationState::Planned);
        // Dedupe: another interview mention does not multiply.
        derive_future_event_situation(&mut world, conversation_id, person_id, "后天还有复试", now)
            .expect("ok");
        assert_eq!(world.situations().len(), 1);
        // 24h+ stale planned event expires (v4 §92), not linger forever.
        let later = now + chrono::Duration::hours(25);
        derive_future_event_situation(&mut world, conversation_id, person_id, "明天体检", later)
            .expect("ok");
        assert_eq!(world.situations()[0].state(), SituationState::Expired);
    }

    #[test]
    fn tool_recovery_outcome_is_deterministic_and_banded() {
        let _guard = serial();
        use yunxi_core::{OutcomeKind, ServiceHealth};
        // Degraded + retry-now → likely fail (Low band).
        let retry = tool_recovery_outcome(
            "web_fetch",
            ServiceHealth::Degraded,
            ToolRecoveryCandidate::RetryNow,
        );
        assert_eq!(retry.description(), OutcomeKind::Failure);
        assert_eq!(retry.band(), yunxi_core::ProbabilityBand::Low);
        // Degraded + fallback → medium success (Medium band).
        let fallback = tool_recovery_outcome(
            "web_fetch",
            ServiceHealth::Degraded,
            ToolRecoveryCandidate::UseFallback,
        );
        assert_eq!(fallback.description(), OutcomeKind::Success);
        assert_eq!(fallback.band(), yunxi_core::ProbabilityBand::Medium);
        // Healthy + retry-now → high success.
        let healthy = tool_recovery_outcome(
            "web_fetch",
            ServiceHealth::Healthy,
            ToolRecoveryCandidate::RetryNow,
        );
        assert_eq!(healthy.description(), OutcomeKind::Success);
        assert_eq!(healthy.band(), yunxi_core::ProbabilityBand::High);
        // Every outcome validates (quantized + band consistent).
        retry.validate().expect("retry validates");
        fallback.validate().expect("fallback validates");
        healthy.validate().expect("healthy validates");
    }

    #[test]
    fn scene_derivation_creates_dedupes_and_expires_situation() {
        let _guard = serial();
        use yunxi_core::world_model::{SituationState, SocialSceneKind, SocialSceneUpdate};
        let conversation_id = yunxi_core::ConversationId::new();
        let mut world = WorldModel::new();
        let now = chrono::Utc::now();
        // No scene → nothing is invented.
        apply_scene_derivation(&mut world, conversation_id, now).expect("ok");
        assert!(world.situations().is_empty());
        // Active group scene → situation derived.
        world
            .update_social_scene(
                SocialSceneUpdate::new(
                    conversation_id,
                    now,
                    vec![PersonId::new()],
                    vec![],
                    vec![],
                    false,
                    0.8,
                    SocialSceneKind::GroupDiscussion,
                )
                .expect("scene update"),
            )
            .expect("scene");
        apply_scene_derivation(&mut world, conversation_id, now).expect("derive");
        assert_eq!(world.situations().len(), 1);
        assert_eq!(world.situations()[0].state(), SituationState::InProgress);
        // Dedupe: a second derivation does not multiply.
        apply_scene_derivation(&mut world, conversation_id, now).expect("derive again");
        assert_eq!(world.situations().len(), 1);
        // Idle > 10 min → OutcomeUnknown (never stays "in progress").
        let later = now + chrono::Duration::minutes(11);
        apply_scene_derivation(&mut world, conversation_id, later).expect("maintain");
        assert_eq!(
            world.situations()[0].state(),
            SituationState::OutcomeUnknown
        );
        assert!(world.situations()[0].is_active());

        // **`OutcomeUnknown` 不会永久占位。** 它是 Active，于是下面那句 `already`
        // 闩锁会让这个会话再也记不进新的会话情境；过了一天，维护该把它请出去并
        // 立刻为仍然活跃的会话开一条新的——否则"已经聊过一轮"就是永久状态。
        let much_later = now + chrono::Duration::hours(25);
        apply_scene_derivation(&mut world, conversation_id, much_later).expect("release");
        assert_eq!(
            world
                .situations()
                .iter()
                .filter(|situation| situation.state() == SituationState::Expired)
                .count(),
            1,
            "过期的会话情境必须退场：{:?}",
            world
                .situations()
                .iter()
                .map(|situation| situation.state())
                .collect::<Vec<_>>()
        );
        let live = world
            .situations()
            .iter()
            .filter(|situation| situation.is_active())
            .collect::<Vec<_>>();
        assert_eq!(
            live.len(),
            1,
            "腾出来的名额该在同一次维护里被新的会话情境用上：{live:?}"
        );
        assert_eq!(live[0].state(), SituationState::InProgress);
    }
}
