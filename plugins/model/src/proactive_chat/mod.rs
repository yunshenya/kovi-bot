//! # 主动聊天模块
//!
//! 提供智能主动聊天功能，包括：
//! - 基于情绪和社交信心的主动聊天判断
//! - 智能目标选择（群聊或私聊）
//! - 活跃度检测和时机判断
//! - 话题生成和个性化聊天

use crate::group_access;
use crate::model::{
    MessageDestination, OutgoingSource, TrackedSendError, send_tracked_message_with_revalidation,
};
use crate::topic_generator::TopicGenerator;
use crate::yunxi;
use crate::yunxi::bridge::CoreBridge;
use crate::yunxi::delivery::ReachOutDeliveryOutcome;
use crate::yunxi::peer_context::{
    ACTIVITY_THRESHOLD_EQUIVALENT_TO_LEGACY_LEVEL_3, PeerContext, PeerTarget,
    TRUST_THRESHOLD_EQUIVALENT_TO_LEGACY_LEVEL_2,
};
use anyhow::Result;
use chrono::Local;
use kovi::tokio::time::sleep;
use kovi::{Message, RuntimeBot};
use rand::RngExt;
use rand::prelude::IndexedRandom;
use std::sync::Arc;
use std::time::Duration;
use yunxi_core::{
    ActionOutcome, ActionResult, ConversationId, ConversationKind, ConversationTurnDirective,
    ExpressionOutcome, MemoryStore, MessageContent, PersonId, ProactiveOpportunity, ProposedAction,
    SpeakAction, SpeakMedium,
};

/// 该不该用电话：**只看配置与动机**，不碰桥、不碰机器人。
///
/// 抽成自由函数是为了能单测：剩下的那一步（`can_dial`）要问桥，而"动机在不在白名单、
/// 通话通道开没开"是纯配置判据。它的错法是**安静的**——配了 `call_motives` 却一直发消息，
/// 运行时不报任何错，只是"她从来不打"。
fn call_medium_wanted(motive: yunxi_core::ProactiveMotive) -> bool {
    crate::config::get().proactive().may_call_for(motive) && crate::qq_call::outgoing_available()
}

/// 解析群会话对应的 QQ 群号；身份映射缺失/数据库失败时返回 None（调用方
/// 必须按"未知"处理，而不是当作未禁言）。
async fn proactive_group_id(conversation_id: ConversationId) -> Option<i64> {
    let store = crate::yunxi::identity_store()?;
    store
        .qq_external_conversations_for_id(conversation_id)
        .await
        .ok()?
        .into_iter()
        .find_map(|(external_id, kind)| {
            (kind == ConversationKind::Group)
                .then(|| external_id.parse::<i64>().ok())
                .flatten()
        })
}

/// 由 Core 的人拿 QQ 号。
///
/// 主动读数那条路只有 QQ 号入口（`PeerContext` 的关系、互动与记忆锚点都按宿主编号
/// 取），而 tick 那条路手上是 `PersonId`。一个人映射到**恰好一个** QQ 号时才算数：
/// 零个（还没建立外部身份）或多个（换过号、无法判定送给哪个）都返回 `None`——
/// 这正是 `qq_external_identity_for_delivery` 的 `LIMIT 2` 判据。
async fn qq_user_id_for_person(person_id: PersonId) -> Option<i64> {
    let store = crate::yunxi::identity_store()?;
    store
        .qq_external_identity_for_delivery(person_id)
        .await
        .ok()??
        .parse::<i64>()
        .ok()
}

mod observation;
pub mod startup;

use observation::{ProactiveBlock, ProactiveGate, ProactiveOutcome};

pub(crate) const GLOBAL_PROACTIVE_STATE_KEY: &str = "proactive:global";

/// 她自己主动开口那一条记忆的重要度（Core 的 0..=100 刻度）。
///
/// 取 30 与 legacy 的相近：主动开场白是她的话，但作为"事实依据"比对方的真实发言低
/// 一档（`memory_writeback` 的普通对话是 40，沉默回合更低）。它不该压过真实对话。
/// 主动接触留下的记忆：明显低于 Core 的保护阈值，属于"该自然老去"的那一档。
const PROACTIVE_IMPORTANCE: u8 = yunxi_core::MEMORY_PROTECTED_IMPORTANCE.saturating_sub(40);

fn bridge_reach_out_outcome(outcome: &ActionOutcome) -> ReachOutDeliveryOutcome {
    match outcome {
        ActionOutcome::Expression(ExpressionOutcome::Delivered { .. }) => {
            ReachOutDeliveryOutcome::Delivered
        }
        ActionOutcome::Expression(ExpressionOutcome::DeliveryIndeterminate { .. }) => {
            ReachOutDeliveryOutcome::Indeterminate
        }
        _ => ReachOutDeliveryOutcome::Failed,
    }
}

fn prepared_grace_duration(configured_ms: u64) -> Duration {
    if configured_ms == 0 {
        Duration::ZERO
    } else {
        Duration::from_millis(configured_ms.clamp(300, 1_000))
    }
}

fn target_state_key(scope: &str, subject_id: i64) -> String {
    format!("proactive:{scope}:{subject_id}")
}

/// 判定一个群"现在是否有人在聊天"：在场窗口内至少有配置要求的真人消息条数。
///
/// 口径由 `[proactive] group_activity_window_secs / group_activity_min_messages`
/// 决定；主动模块与话题生成器共用这一个函数，避免两处判定漂移。
///
/// "真人消息"的判据是**她没有主动开口**（`proactive` 标签），这比 legacy 的
/// "context 不以 `proactive_` 开头"更精确：她自己发出去的话不算有人在聊天。
pub(crate) async fn group_has_live_conversation(context: &PeerContext, group_id: i64) -> bool {
    let proactive_config = crate::config::get().proactive().clone();
    let since = Local::now()
        - chrono::Duration::seconds(proactive_config.group_activity_window_secs() as i64);
    context
        .group_human_message_count(group_id, since)
        .await
        .is_ok_and(|count| {
            count as usize >= proactive_config.group_activity_min_messages() as usize
        })
}

fn main_admin_state_key(subject_id: i64) -> String {
    target_state_key("main_admin", subject_id)
}

/// "因某个动机开口"的独立配额键（`proactive:motive:<id>`）。
///
/// 与目标/主人键同形，于是复用同一个限频账本与同一套按日计数，不必新表；也不会和
/// 目标冷却的语义搅在一起——它记的是"这类理由今天用掉几次"。
fn motive_state_key(motive: yunxi_core::ProactiveMotive) -> String {
    format!("proactive:motive:{}", motive.ledger_id())
}

/// 一次成功开口要记进账本的键：全局 + 目标，**因好奇开口时再加一个动机键**。
///
/// 动机键是好奇子配额的计数来源（[`ProactiveChatManager::curiosity_quota_available`]
/// 读它）。其余动机暂时没有独立配额，就不记，免得账本里堆没人读的行。
fn sent_state_keys(target_key: String, motive: yunxi_core::ProactiveMotive) -> Vec<String> {
    let mut keys = vec![GLOBAL_PROACTIVE_STATE_KEY.to_string(), target_key];
    if motive == yunxi_core::ProactiveMotive::Curiosity {
        keys.push(motive_state_key(motive));
    }
    keys
}

async fn configured_owner_target() -> Option<i64> {
    match yunxi::canonical_owner_qq_id_authoritative().await {
        Some(route) => route,
        None => crate::config::get().proactive().main_admin(),
    }
}

/// 主动聊天管理器
///
/// 负责管理机器人的主动聊天行为，包括判断时机、选择目标、生成话题等
pub struct ProactiveChatManager {
    /// Core 的一致性读入口（作用域解析、关系、档案、最近记忆、群活跃度）。
    context: Arc<PeerContext>,
    /// 话题生成器，用于生成个性化话题
    topic_generator: TopicGenerator,
    /// 机器人实例，用于发送消息
    bot: Arc<RuntimeBot>,
    /// Shared Core bridge used only for best-effort idle observations.
    yunxi_bridge: Option<Arc<CoreBridge>>,
}

struct PlannedPrivateReachOut {
    /// 这次主动接触本身。`SpeakAction` 就是 Core 的表达动作——收口之后它取代了
    /// 原来的 `ReachOutIntent`，所以"媒介"这件事只有一处定义。
    speak: SpeakAction,
    /// 这次开口的动机。**由这里显式带上，而不是从 `SpeakAction` 里掏**：动机是 Core
    /// 打分时定的，观测（以及后面的好奇子配额）都要用它，而 `SpeakAction` 是按表达
    /// 动作收口的类型，不该为了记账多长一个字段。
    motive: yunxi_core::ProactiveMotive,
    mind_reference: Option<yunxi::MindProactiveReference>,
}

impl ProactiveChatManager {
    pub fn new(context: Arc<PeerContext>, bot: Arc<RuntimeBot>) -> Self {
        Self::new_with_bridge(context, bot, None)
    }

    pub(crate) fn new_with_bridge(
        context: Arc<PeerContext>,
        bot: Arc<RuntimeBot>,
        yunxi_bridge: Option<Arc<CoreBridge>>,
    ) -> Self {
        let topic_generator = TopicGenerator::new(Arc::clone(&context));
        Self {
            context,
            topic_generator,
            bot,
            yunxi_bridge,
        }
    }

    pub async fn start_proactive_chat_loop(&self) {
        // 服务重启后先等待一个检查周期，避免启动瞬间把重启误判成新的主动时机。
        let initial_interval = crate::config::get().proactive().check_interval_secs();
        sleep(Duration::from_secs(initial_interval)).await;
        loop {
            let proactive_config = crate::config::get().proactive().clone();
            if !proactive_config.enabled() {
                sleep(Duration::from_secs(proactive_config.check_interval_secs())).await;
                continue;
            }
            if let Some(bridge) = &self.yunxi_bridge {
                bridge.observe_idle_tick();
            }

            // 最信任用户有独立、严格限额的关心频率，不与群聊随机目标竞争。
            let main_admin_message_sent = match self.try_initiate_main_admin_chat().await {
                Ok(sent) => sent,
                Err(error) => {
                    eprintln!("Failed to initiate main-admin chat: {}", error);
                    false
                }
            };

            // 常规主动聊天仍遵循全局冷却与活跃度限制。
            if !main_admin_message_sent
                && self.should_initiate_chat().await
                && let Err(e) = self.try_initiate_chat().await
            {
                eprintln!("Failed to initiate chat: {}", e);
            }

            // 等待一段时间再检查
            sleep(Duration::from_secs(proactive_config.check_interval_secs())).await;
        }
    }

    /// Neuro-sama 风格的自主会话心跳。它和低频随机主动消息分开运行，
    /// 只处理已经有真实对话、且最近收到过芸汐回复的会话。
    pub async fn start_autonomous_conversation_loop(&self) {
        let initial_interval = crate::config::get()
            .proactive()
            .autonomous_conversation_check_interval_secs();
        sleep(Duration::from_secs(initial_interval)).await;
        loop {
            let proactive_config = crate::config::get().proactive().clone();
            if proactive_config.enabled() && proactive_config.autonomous_conversation_enabled() {
                self.run_autonomous_conversation_tick(&proactive_config)
                    .await;
            }
            sleep(Duration::from_secs(
                proactive_config.autonomous_conversation_check_interval_secs(),
            ))
            .await;
        }
    }

    async fn run_autonomous_conversation_tick(
        &self,
        proactive_config: &crate::config::ProactiveConfig,
    ) {
        let Some(bridge) = &self.yunxi_bridge else {
            return;
        };
        let Some(claim) =
            yunxi::autonomous::claim_due_with_context(proactive_config, chrono::Utc::now())
        else {
            return;
        };
        // 群聊自主续聊与随机主动消息共用同一条"在场"要求：群里确实有人在聊天
        // 才接话。她回复后没人接话时停在 Wait 等新的入站，而不是自己把话接下去。
        // 群被 #禁言、或解析不出群号（fail-open，不改变既有行为）时的处理见下。
        if claim.conversation_kind == ConversationKind::Group
            && let Some(group_id) = proactive_group_id(claim.conversation_id).await
        {
            let paused = crate::model::utils::is_group_paused(group_id).await;
            let live_conversation = if paused {
                false
            } else {
                group_has_live_conversation(&self.context, group_id).await
            };
            if !live_conversation {
                kovi::log::info!(
                    "Yunxi autonomous conversation tick skipped: conversation_id={} group={group_id} paused={paused} live_conversation={live_conversation}",
                    claim.conversation_id,
                );
                yunxi::autonomous::finish_claim_token(
                    claim.conversation_id,
                    claim.token,
                    chrono::Utc::now(),
                    false,
                    ConversationTurnDirective::Wait,
                    proactive_config,
                );
                return;
            }
        }
        match bridge
            .submit_autonomous_conversation_tick(
                claim.conversation_id,
                claim.conversation_kind,
                claim.person_id,
                claim.token,
                self.tick_readings(claim.person_id).await,
            )
            .await
        {
            Ok(yunxi_core::Admission::Accepted) => {
                kovi::log::info!(
                    "Yunxi autonomous conversation tick admitted: conversation_id={} kind={:?} person_id={:?}",
                    claim.conversation_id,
                    claim.conversation_kind,
                    claim.person_id,
                );
            }
            Ok(admission) => {
                // A bounded low-priority queue may reject a tick while the
                // bot is busy. Keep the lifecycle retryable, but back off so
                // the 3-second scheduler cannot become a hot loop.
                yunxi::autonomous::retry_claim_token(claim.conversation_id, claim.token);
                kovi::log::debug!(
                    "Yunxi autonomous conversation tick scheduled for retry: conversation_id={} admission={admission:?}",
                    claim.conversation_id,
                );
            }
            Err(error) => {
                yunxi::autonomous::retry_claim_token(claim.conversation_id, claim.token);
                kovi::log::warn!(
                    "Yunxi autonomous conversation tick submission failed; scheduled for retry: conversation_id={} error={error}",
                    claim.conversation_id,
                );
            }
        }
    }

    async fn should_initiate_chat(&self) -> bool {
        if !self.can_send_within_budget().await.is_allowed() {
            return false;
        }
        let probability = crate::config::get().proactive().push_probability_percent() as u32;
        probability > 0 && rand::rng().random_ratio(probability, 100)
    }

    /// 全局预算：人设能量、全局冷却与每日上限。它与"群里是不是有人在聊天"
    /// 这类目标相关的时机判断分开，否则群聊的"在场才插话"要求会被"整体最近
    /// 很热闹就别说话"的私聊条件抵消掉。
    async fn can_send_within_budget(&self) -> ProactiveGate {
        let personality = crate::yunxi::bot_state::bot_state().await;

        // 检查基本条件
        if personality.energy_level < 5 || personality.social_confidence < 4 {
            return ProactiveGate::Blocked(ProactiveBlock::Other);
        }

        let readings = self.global_proactive_readings().await;
        if readings.cooldown_active {
            return ProactiveGate::Blocked(ProactiveBlock::Cooldown);
        }
        if readings.daily_limit_reached {
            return ProactiveGate::Blocked(ProactiveBlock::DailyLimit);
        }

        ProactiveGate::Allowed
    }

    /// **全局冷却与当日配额的读数**（只读，不改状态）。
    ///
    /// 它有两个读者，而且必须是同一份读数：
    ///
    /// 1. 宿主自己的调度闸门（[`Self::can_send_within_budget`]）——决定"这一轮要
    ///    不要去找人"；
    /// 2. **Core 的主动判定**（`ProactiveContext`）——决定"她此刻想不想、许不许
    ///    开口"。在把读数送过去之前，那两个字段在生产里永远是 `false`，
    ///    `ProactiveSilenceReason::GlobalCooldown` / `GlobalDailyLimit` 因此从来
    ///    没有出现过：理由丢在了提前 return 里。
    ///
    /// 全局冷却与每日上限都读**持久化**状态（`yunxi_proactive_states`）。
    ///
    /// legacy 这里还有一条"最近有没有主动记忆"的兜底，那是升级期的兼容口径：
    /// 现在只有一个账本（迁移已把 8 行原值搬进 Core），再看记忆只会把
    /// "她刚刚发过"数两遍。
    async fn global_proactive_readings(&self) -> yunxi::proactive::HostGateReadings {
        let proactive_config = crate::config::get().proactive().clone();
        let now = Local::now();
        let cooldown_boundary =
            now - chrono::Duration::seconds(proactive_config.cooldown_secs() as i64);
        let today = now.format("%Y-%m-%d").to_string();
        let global_state = self.proactive_state(GLOBAL_PROACTIVE_STATE_KEY).await;
        yunxi::proactive::HostGateReadings {
            cooldown_active: global_state
                .as_ref()
                .and_then(|state| state.last_sent_at)
                .is_some_and(|last_sent| last_sent > cooldown_boundary),
            daily_limit_reached: global_state.as_ref().is_some_and(|state| {
                state.daily_count_for(&today) >= proactive_config.daily_limit() as u32
            }),
        }
    }

    /// 读一个主动限频状态键。
    async fn proactive_state(
        &self,
        state_key: &str,
    ) -> Option<crate::yunxi::proactive_state_store::ProactiveState> {
        let store = yunxi::proactive_state_store()?;
        let key = crate::yunxi::proactive_state_store::decode_state_key(state_key)?;
        match store.load(&key).await {
            Ok(state) => state,
            Err(error) => {
                kovi::log::warn!(
                    "读取主动限频状态失败（按无状态处理）: key={state_key} error={error}"
                );
                None
            }
        }
    }

    /// 私聊的"全局空闲"要求：最近整体互动不多时才主动找人说话。群聊不使用
    /// 这条规则——用户要的是"有人聊天时她才接话"，而不是"越安静越要找人说
    /// 话"，所以群聊改由 [`Self::group_has_live_conversation`] 判定。
    async fn global_chat_is_quiet(&self) -> bool {
        let inactivity_boundary = Local::now()
            - chrono::Duration::seconds(
                crate::config::get().proactive().inactivity_threshold_secs() as i64,
            );
        // "整体最近很热闹吗"＝全局作用域里窗口内的真人记忆条数。legacy 是在内存里
        // 数全量记忆；这里只数 `global` 作用域——私聊与群聊各自的作用域记忆不在其中，
        // 所以这个判据的语义变成"有没有跨会话的公共动静"，与"某个会话很热闹"分开。
        self.global_recent_activity_count(inactivity_boundary).await < 3
    }

    /// 全局作用域里窗口内的记忆条数（不含她自己主动发出去的）。
    async fn global_recent_activity_count(&self, since: chrono::DateTime<Local>) -> usize {
        let Some(store) = yunxi::memory_store() else {
            return 0;
        };
        let Ok(query) = yunxi_core::MemoryQuery::new(yunxi_core::MemoryScope::Global, "", 32)
        else {
            return 0;
        };
        match store.recall(&query).await {
            Ok(memories) => memories
                .into_iter()
                .filter(|memory| {
                    memory.occurred_at().with_timezone(&Local) > since
                        && !memory
                            .tags()
                            .iter()
                            .any(|tag| tag == crate::yunxi::peer_context::PROACTIVE_TAG)
                })
                .count(),
            Err(error) => {
                kovi::log::warn!("读取全局活动失败（按安静处理）: {error}");
                0
            }
        }
    }

    async fn can_send_regular_chat(&self) -> ProactiveGate {
        let budget = self.can_send_within_budget().await;
        if !budget.is_allowed() {
            return budget;
        }
        if !self.global_chat_is_quiet().await {
            // "整体最近很热闹"是压制，不是冷却也不是配额——归到 Other。
            return ProactiveGate::Blocked(ProactiveBlock::Other);
        }
        ProactiveGate::Allowed
    }

    /// 群聊主动消息的"在场"要求：窗口内至少要有这么多条真人消息。
    ///
    /// 芸汐不在冷清的群里冷不丁发消息，只在别人正在聊天时插一句。窗口与
    /// 条数由 `[proactive] group_activity_window_secs / group_activity_min_messages`
    /// 控制。
    async fn group_has_live_conversation(&self, group_id: i64) -> bool {
        group_has_live_conversation(&self.context, group_id).await
    }

    async fn try_initiate_chat(&self) -> Result<()> {
        // 获取所有群组和用户
        let groups = self.get_active_groups().await;
        let users = self.get_active_users().await;

        // 随机选择一个目标
        let target = self.select_chat_target(groups, users).await;

        match target {
            ChatTarget::Group(group_id) => {
                self.initiate_group_chat(group_id).await?;
            }
            ChatTarget::User(user_id) => {
                self.initiate_private_chat(user_id).await?;
            }
            ChatTarget::None => {
                // 没有合适的目标，跳过这次主动聊天
            }
        }

        Ok(())
    }

    /// 把主动开口要用的**宿主侧读数**取齐，打包成 Core 的 `InitiativeRequest`。
    ///
    /// 抽出来（2026-09-18）是因为它有**两个**使用方，而此前只有私聊那条路能拿到它：
    /// - 私聊主动接触：拿到之后调 Core 的专用判定 API；
    /// - 自主会话回合：读数要**挂在 tick 事件上**送进 Core 的回合（见
    ///   `AutonomousConversationTickEvent`）。
    ///
    /// 返回 `None` 的每一种情况都是"这次不必开口"，理由各不相同，所以各自都打了日志
    /// ——**不要让"为什么不开口"只活在一个 `None` 里**。
    async fn proactive_request_for(
        &self,
        user_id: i64,
    ) -> Result<Option<(yunxi_core::InitiativeRequest, yunxi::MindProactiveSignals)>> {
        let Some(identity_store) = yunxi::identity_store() else {
            kovi::log::warn!("Yunxi proactive identity store is unavailable");
            return Ok(None);
        };
        let external = match yunxi::qq::person(user_id) {
            Ok(external) => external,
            Err(error) => {
                kovi::log::warn!("Yunxi proactive identity reference is invalid: {error}");
                return Ok(None);
            }
        };
        let person_id = match identity_store.resolve_identity(&external).await {
            Ok(person_id) => person_id,
            Err(error) => {
                kovi::log::warn!("Yunxi proactive identity resolution failed: {error}");
                return Ok(None);
            }
        };
        let context = Arc::clone(&self.context);
        let (last_private_interaction, _) =
            context.peer_activity(user_id).await.unwrap_or((None, 0));
        let Some(relation) = context.relation(user_id).await? else {
            // 还没建立关系行 = 她还不认识这个人，没有理由为他挑一个开口方向。
            return Ok(None);
        };
        let peer = yunxi::proactive::PeerSignals::new(relation, last_private_interaction);
        let personality = crate::yunxi::bot_state::bot_state().await;
        let memories = context
            .recent_anchors(PeerTarget::User(user_id), None, 16)
            .await?;
        let mind_signals = yunxi::mind_proactive_signals(person_id).await;
        // 情境好奇在**打分之前**就要算好：它决定"因好奇开口"这一支是否成立，而它自己
        // 来自这个人的 affect（per-person）与他名下的未解问题/好奇记录。
        let situational = yunxi::proactive::situational_curiosity(
            person_id,
            mind_signals.open_curiosity_salience,
        )
        .await;
        let request = yunxi::proactive::project_private_request(
            person_id,
            &peer,
            &personality,
            &memories,
            mind_signals.salience,
            situational,
            Local::now(),
            crate::model::utils::model_load_percent(),
            // 宿主自己的两道全局闸门：**送进判定**而不是在它之前 return，
            // 这样"为什么这一轮没开口"在 Core 那边是一个结构化理由。
            self.global_proactive_readings().await,
            yunxi::proactive::configured_tuning(),
        )?;
        Ok(Some((request, mind_signals)))
    }

    /// 这次 tick 要挂在事件上的那份宿主读数。
    ///
    /// 与私聊主动那条**同一份投影**（[`Self::proactive_request_for`]）：判定在 Core 的
    /// 回合里做，读数就得跟着事件走，否则 Core 手上只有路由、"这一轮为什么存在"它一无所知。
    ///
    /// 取不到读数时返回空的读数而不是失败：群聊 tick 本来就没有"单个人"这个落点，
    /// 私聊里也可能出现没有关系行、身份映射零/多个的人。**空的读数不等于"不许开口"**，
    /// 它只是"这一轮没有可判的依据"——判定那边的行为由 Core 定，这里不替它决定。
    async fn tick_readings(
        &self,
        person_id: Option<PersonId>,
    ) -> yunxi::autonomous::AutonomousTickReadings {
        let Some(person_id) = person_id else {
            return yunxi::autonomous::AutonomousTickReadings::default();
        };
        let Some(user_id) = qq_user_id_for_person(person_id).await else {
            return yunxi::autonomous::AutonomousTickReadings::default();
        };
        let Ok(Some((request, _mind_signals))) = self.proactive_request_for(user_id).await else {
            return yunxi::autonomous::AutonomousTickReadings::default();
        };
        // 两条路各自解析过一次身份：**同一个人才把读数挂上去**。不一致说明映射在这两次
        // 读取之间变了（或映射本身有歧义），那种时候宁可这一轮没有读数，也不能把
        // 另一个人的关系与记忆当成他的。
        if request.person_id != person_id {
            kovi::log::warn!(
                "Yunxi autonomous tick readings skipped: person identity changed between lookups"
            );
            return yunxi::autonomous::AutonomousTickReadings::default();
        }
        yunxi::autonomous::AutonomousTickReadings {
            context: Some(request.context),
            candidate: Some(request.candidate),
            tuning: Some(request.tuning),
        }
    }

    async fn plan_private_reach_out(
        &self,
        user_id: i64,
    ) -> Result<Option<(ProactiveOpportunity, yunxi::MindProactiveSignals)>> {
        let Some((request, mind_signals)) = self.proactive_request_for(user_id).await? else {
            return Ok(None);
        };
        // **判定在 Core 里**：她自己的状态（情绪、人格、关系、未结之事、预期
        // 压力、念头）只有 runtime 有，宿主这边算不出来。宿主只出候选。
        let Some(bridge) = &self.yunxi_bridge else {
            kovi::log::debug!("Yunxi proactive decision skipped: Core bridge is unavailable");
            return Ok(None);
        };
        match bridge.decide_initiative(request).await {
            Some(Ok(yunxi_core::ProactiveDecision::ReachOut(opportunity))) => {
                Ok(Some((opportunity, mind_signals)))
            }
            Some(Ok(yunxi_core::ProactiveDecision::Silent(reason))) => {
                kovi::log::debug!("Yunxi proactive decision stayed silent: {reason:?}");
                Ok(None)
            }
            Some(Err(error)) => {
                kovi::log::warn!("Yunxi proactive decision was rejected: {error}");
                Ok(None)
            }
            // 通道关闭或应答丢失：这一轮不开口。主动开口本来就可以被放弃，
            // 不该因为它把主动循环带崩。
            None => Ok(None),
        }
    }

    /// 这次主动接触用消息还是电话。
    ///
    /// 两道判据都必须过，缺一不可：
    /// 1. **该不该**——配置里的 `call_motives` 白名单（默认只有 `check_in`）；
    /// 2. **行不行**——通话通道开着、外呼没关、对方在通话名单里、当前没有正在进行的通话。
    ///
    /// 第二道在这里再判一次是有意的：`SpeakAction` 一旦带着 `Call` 走到投递，
    /// 宿主就只有拨号一条路；等拨号失败再退化成发消息，等于把一句"喂，是我"当正文
    /// 发出去，读起来很怪。所以不满足条件时**在这里**就退回消息，而不是让它在下面失败。
    async fn reach_out_medium(
        &self,
        user_id: i64,
        motive: yunxi_core::ProactiveMotive,
    ) -> SpeakMedium {
        let config_handle = crate::config::get();
        if !call_medium_wanted(motive) {
            return SpeakMedium::Message;
        }
        let config = config_handle.qq_call().clone();
        let main_admin = self.bot.get_main_admin().ok();
        if !crate::qq_call::can_dial(&config, main_admin, user_id).await {
            // 名单外或正通话中：如实记一条，然后退回消息。静默退回会让"为什么她从不
            // 打电话"变成不可排查的问题。
            kovi::log::info!(
                "Yunxi proactive call not available, falling back to a message: user={user_id} \
                 motive={motive}"
            );
            return SpeakMedium::Message;
        }
        crate::yunxi::host_mediums::qq_call_medium()
    }

    async fn generate_private_reach_out(
        &self,
        user_id: i64,
    ) -> Result<Option<PlannedPrivateReachOut>> {
        let Some((opportunity, mind_signals)) = self.plan_private_reach_out(user_id).await? else {
            return Ok(None);
        };
        let motive = opportunity.motive();
        let Some(topic) = self
            .topic_generator
            .generate_memory_based_topic_with_motive_and_mind_topic(
                None,
                Some(user_id),
                Some(motive),
                mind_signals.topic.as_deref(),
            )
            .await?
        else {
            return Ok(None);
        };
        if topic.proactive_motive != Some(motive) {
            return Ok(None);
        }
        let medium = self.reach_out_medium(user_id, motive).await;
        SpeakAction::from_opportunity(opportunity, MessageContent::text(topic.content), medium)
            .map(|speak| {
                Some(PlannedPrivateReachOut {
                    speak,
                    motive,
                    mind_reference: mind_signals.reference,
                })
            })
            .map_err(Into::into)
    }

    async fn deliver_private_reach_out(
        &self,
        user_id: i64,
        speak: &SpeakAction,
    ) -> ReachOutDeliveryOutcome {
        if let Some(bridge) = &self.yunxi_bridge {
            return match bridge
                .dispatch_action(user_id, ProposedAction::Speak(speak.clone()))
                .await
            {
                Ok(Some(ActionResult::Executed { outcome, .. })) => {
                    bridge_reach_out_outcome(&outcome)
                }
                Ok(_) => ReachOutDeliveryOutcome::Failed,
                Err(error) if error.is_indeterminate() => ReachOutDeliveryOutcome::Indeterminate,
                Err(_) => ReachOutDeliveryOutcome::Failed,
            };
        }
        let Some(identity_store) = yunxi::identity_store() else {
            return ReachOutDeliveryOutcome::Failed;
        };
        yunxi::delivery::send_reach_out(&self.bot, &identity_store, speak, user_id).await
    }

    /// 由模型结合关系、情绪与近期互动决定是否主动关心最信任用户。
    async fn try_initiate_main_admin_chat(&self) -> Result<bool> {
        let Some(main_admin) = configured_owner_target().await else {
            return Ok(false);
        };
        let gate = self.can_send_main_admin(main_admin).await;
        if let Some(reason) = gate.block() {
            // 观测：门禁跑在动机计算之前，被拦的这一次在现有顺序里没有动机，
            // 所以补一次只读投影（不发模型调用、不写状态），否则"好奇被挡了几次"
            // 永远数不出来。
            let motive = self.observe_would_be_motive(main_admin).await;
            ProactiveOutcome::Blocked { motive, reason }.record(&format!("private:{main_admin}"));
            return Ok(false);
        }
        if !self.should_decide_main_admin_chat(main_admin).await {
            return Ok(false);
        }

        let decision_key = main_admin_state_key(main_admin);
        self.record_proactive_event(Some(&decision_key), &[], Local::now())
            .await?;

        let Some(planned) = self.generate_private_reach_out(main_admin).await? else {
            return Ok(false);
        };
        let message = planned.speak.content.as_text().to_string();

        // Model generation can take long enough for another event to invalidate
        // cooldown, daily-limit, or recent-interaction state.
        let gate = self.can_send_main_admin(main_admin).await;
        if let Some(reason) = gate.block() {
            ProactiveOutcome::Blocked {
                motive: Some(planned.motive),
                reason,
            }
            .record(&format!("private:{main_admin}"));
            return Ok(false);
        }
        if yunxi::canonical_owner_matches_authoritative(main_admin).await != Some(true) {
            return Ok(false);
        }
        if planned.motive == yunxi_core::ProactiveMotive::Curiosity
            && !self.curiosity_quota_available().await
        {
            ProactiveOutcome::Blocked {
                motive: Some(planned.motive),
                reason: ProactiveBlock::CuriosityQuota,
            }
            .record(&format!("private:{main_admin}"));
            return Ok(false);
        }
        let Some(mind_delivery_permit) =
            yunxi::pin_mind_proactive_reference(planned.mind_reference).await
        else {
            return Ok(false);
        };
        let delivery = self
            .deliver_private_reach_out(main_admin, &planned.speak)
            .await;
        drop(mind_delivery_permit);
        if !delivery.is_terminal_attempt() {
            return Ok(false);
        }
        let target_key = target_state_key("private", main_admin);
        // 决策键与全局/目标键一起记账：分开写会让"刚决策过"和"刚发过"在两个事务里，
        // 崩溃时留下半份状态。
        self.record_proactive_event(
            Some(&decision_key),
            &sent_state_keys(target_key, planned.motive),
            Local::now(),
        )
        .await?;
        if delivery.confirms_delivery() {
            ProactiveOutcome::Spoke(planned.motive).record(&format!("private:{main_admin}"));
            if let Some(reference) = planned.mind_reference {
                yunxi::mark_mind_proactive_used(reference);
            }
            self.context
                .append_proactive_line(
                    PeerTarget::User(main_admin),
                    &format!("主动关心: {}", message),
                    PROACTIVE_IMPORTANCE,
                )
                .await?;
        }
        Ok(true)
    }

    /// 记一次主动决策和/或成功发送（全局冷却、每日上限、目标冷却的唯一写入口）。
    async fn record_proactive_event(
        &self,
        decision_key: Option<&str>,
        sent_keys: &[String],
        occurred_at: chrono::DateTime<Local>,
    ) -> Result<()> {
        let Some(store) = yunxi::proactive_state_store() else {
            anyhow::bail!("Yunxi proactive state store 尚未初始化，拒绝在没有限频账本时主动开口");
        };
        let decision = decision_key
            .map(|key| {
                yunxi::proactive_state_store::decode_state_key(key)
                    .ok_or_else(|| anyhow::anyhow!("无法解析主动状态键: {key}"))
            })
            .transpose()?;
        let mut sent = Vec::with_capacity(sent_keys.len());
        for key in sent_keys {
            sent.push(
                yunxi::proactive_state_store::decode_state_key(key)
                    .ok_or_else(|| anyhow::anyhow!("无法解析主动状态键: {key}"))?,
            );
        }
        store.record(decision.as_ref(), &sent, occurred_at).await?;
        Ok(())
    }

    async fn can_send_main_admin(&self, main_admin: i64) -> ProactiveGate {
        let proactive_config = crate::config::get().proactive().clone();
        let now = Local::now();
        let today = now.format("%Y-%m-%d").to_string();
        let boundary =
            now - chrono::Duration::seconds(proactive_config.main_admin_cooldown_secs() as i64);
        let target_boundary =
            now - chrono::Duration::seconds(proactive_config.target_cooldown_secs() as i64);
        let global_boundary =
            now - chrono::Duration::seconds(proactive_config.cooldown_secs() as i64);
        let main_key = main_admin_state_key(main_admin);
        let target_key = target_state_key("private", main_admin);
        let main_state = self.proactive_state(&main_key).await;
        let target_state = self.proactive_state(&target_key).await;
        let global_state = self.proactive_state(GLOBAL_PROACTIVE_STATE_KEY).await;

        if main_state
            .as_ref()
            .and_then(|state| state.last_sent_at)
            .is_some_and(|last_sent| last_sent > boundary)
            || target_state
                .as_ref()
                .and_then(|state| state.last_sent_at)
                .is_some_and(|last_sent| last_sent > target_boundary)
            || global_state
                .as_ref()
                .and_then(|state| state.last_sent_at)
                .is_some_and(|last_sent| last_sent > global_boundary)
        {
            return ProactiveGate::Blocked(ProactiveBlock::Cooldown);
        }
        if main_state.as_ref().is_some_and(|state| {
            state.daily_count_for(&today) >= proactive_config.main_admin_daily_limit() as u32
        }) || global_state.as_ref().is_some_and(|state| {
            state.daily_count_for(&today) >= proactive_config.daily_limit() as u32
        }) {
            return ProactiveGate::Blocked(ProactiveBlock::DailyLimit);
        }

        // "最近刚私聊过就先别主动"——从事实推导（person 作用域最近一条对话记忆），
        // 不再读一个会被别处写歪的档案字段。
        let interaction_boundary = now
            - chrono::Duration::seconds(proactive_config.recent_interaction_cooldown_secs() as i64);
        if self
            .context
            .peer_activity(main_admin)
            .await
            .is_ok_and(|(last_private, _)| {
                last_private.is_some_and(|last_private| last_private > interaction_boundary)
            })
        {
            return ProactiveGate::Blocked(ProactiveBlock::Other);
        }

        ProactiveGate::Allowed
    }

    /// 主人专属的"该不该花一次模型决策"判据。
    ///
    /// 只看持久化的 `last_decision_at`。legacy 这里还扫一遍旧的
    /// `proactive_main_admin_decision` 记忆作为升级期兜底——那张表归档后那批行不存在，
    /// 留着它只会每次多查一次库然后永远为假。
    async fn should_decide_main_admin_chat(&self, main_admin: i64) -> bool {
        let proactive_config = crate::config::get().proactive().clone();
        let decision_key = main_admin_state_key(main_admin);
        let decision_boundary = Local::now()
            - chrono::Duration::seconds(proactive_config.main_admin_decision_interval_secs() as i64);
        !self
            .proactive_state(&decision_key)
            .await
            .and_then(|state| state.last_decision_at)
            .is_some_and(|last_decision| last_decision > decision_boundary)
    }

    async fn get_active_groups(&self) -> Vec<i64> {
        let one_day_ago = Local::now() - chrono::Duration::days(1);
        // 候选来自 Core 的 world scene：`activity_level > 等价于 legacy 等级 3 的阈值`
        // 且场景在一天内更新过。**语义变化是有意的**：legacy 的 `activity_level` 是单调
        // 累加（"曾经活跃过几次"），world scene 是此刻的活跃度且会衰减——对"现在群里有人
        // 在聊才插话"这个判据来说，后者才是对的问题。
        let candidates = self
            .context
            .active_group_candidates(
                one_day_ago,
                ACTIVITY_THRESHOLD_EQUIVALENT_TO_LEGACY_LEVEL_3,
                32,
            )
            .await
            .unwrap_or_else(|error| {
                kovi::log::warn!("读取群活跃候选失败，本次不选群: {error}");
                Vec::new()
            });
        let mut authorized = Vec::with_capacity(candidates.len());
        for group_id in candidates {
            if group_access::is_authorized_group(group_id)
                .await
                .unwrap_or(false)
            {
                authorized.push(group_id);
            }
        }
        if authorized.is_empty() {
            return authorized;
        }
        // 只在"现在真的有人在聊"的群里选目标；冷清的群不进候选，避免随机
        // 选中之后才在发送前被否掉、白白浪费一次主动时机。
        let proactive_config = crate::config::get().proactive().clone();
        let since = Local::now()
            - chrono::Duration::seconds(proactive_config.group_activity_window_secs() as i64);
        let mut live = Vec::with_capacity(authorized.len());
        for group_id in authorized {
            if self.context.group_has_live_conversation(group_id).await {
                live.push(group_id);
            }
        }
        let _ = since;
        live
    }

    async fn get_active_users(&self) -> Vec<i64> {
        let three_days_ago = Local::now() - chrono::Duration::days(3);
        let main_admin = configured_owner_target().await;
        self.context
            .active_user_candidates(
                three_days_ago,
                main_admin,
                TRUST_THRESHOLD_EQUIVALENT_TO_LEGACY_LEVEL_2,
                32,
            )
            .await
            .unwrap_or_else(|error| {
                kovi::log::warn!("读取主动私聊候选失败，本次不选私聊对象: {error}");
                Vec::new()
            })
    }

    async fn select_chat_target(&self, groups: Vec<i64>, users: Vec<i64>) -> ChatTarget {
        let personality = crate::yunxi::bot_state::bot_state().await;

        let mut targets = Vec::new();
        if personality.social_confidence >= 5 {
            targets.extend(groups.into_iter().map(ChatTarget::Group));
        }
        targets.extend(users.into_iter().map(ChatTarget::User));

        targets
            .choose(&mut rand::rng())
            .cloned()
            .unwrap_or(ChatTarget::None)
    }

    async fn initiate_group_chat(&self, group_id: i64) -> Result<()> {
        // Profile persistence can outlive an authorization revocation. Check the
        // current allowlist before doing any model work and again before send.
        if !group_access::is_authorized_group(group_id)
            .await
            .unwrap_or(false)
        {
            return Ok(());
        }
        if !self.can_send_within_budget().await.is_allowed() {
            return Ok(());
        }
        // 冷清的群不打扰：只有窗口内确实有人聊天时才考虑插话。放在生成话题
        // 之前，避免为一次注定不会发送的消息消耗模型调用。
        if !self.group_has_live_conversation(group_id).await {
            kovi::log::debug!(
                "Yunxi proactive group chat skipped: group {group_id} has no live conversation"
            );
            return Ok(());
        }
        if !self
            .can_send_to_target("group", group_id)
            .await
            .is_allowed()
        {
            return Ok(());
        }
        // 检查是否应该在这个群组发起对话
        if !self
            .topic_generator
            .should_initiate_conversation(Some(group_id), None)
            .await
        {
            return Ok(());
        }

        // 生成话题
        if let Some(topic) = self
            .topic_generator
            .generate_memory_based_topic(Some(group_id), None)
            .await?
        {
            let content = topic.content.clone();

            // 发送消息
            if !group_access::is_authorized_group(group_id)
                .await
                .unwrap_or(false)
                || !self.can_send_within_budget().await.is_allowed()
                || !self.group_has_live_conversation(group_id).await
                || !self
                    .can_send_to_target("group", group_id)
                    .await
                    .is_allowed()
            {
                return Ok(());
            }
            let grace =
                prepared_grace_duration(crate::config::get().proactive().prepared_grace_ms());
            let send_result = send_tracked_message_with_revalidation(
                &self.bot,
                MessageDestination::Group(group_id),
                Message::from(content.clone()),
                OutgoingSource::Proactive,
                None,
                || async {
                    if !grace.is_zero() {
                        sleep(grace).await;
                    }
                    self.can_send_within_budget().await.is_allowed()
                        && self.group_has_live_conversation(group_id).await
                        && self
                            .can_send_to_target("group", group_id)
                            .await
                            .is_allowed()
                },
            )
            .await;
            let delivery = match send_result {
                Ok(_) => ReachOutDeliveryOutcome::Delivered,
                Err(TrackedSendError::TransportIndeterminate(detail)) => {
                    eprintln!(
                        "[WARN] 主动群聊消息投递结果不确定 (群组: {}): {}",
                        group_id, detail
                    );
                    ReachOutDeliveryOutcome::Indeterminate
                }
                Err(TrackedSendError::DuplicateIdempotency) => {
                    ReachOutDeliveryOutcome::Indeterminate
                }
                Err(error) => {
                    if matches!(
                        error,
                        TrackedSendError::InvalidTarget | TrackedSendError::Transport(_)
                    ) {
                        eprintln!(
                            "[ERROR] 主动群聊消息发送失败 (群组: {}): {}",
                            group_id, error
                        );
                    }
                    return Ok(());
                }
            };
            if !delivery.is_terminal_attempt() {
                return Ok(());
            }

            let target_key = target_state_key("group", group_id);
            self.record_proactive_event(
                None,
                &[GLOBAL_PROACTIVE_STATE_KEY.to_string(), target_key],
                Local::now(),
            )
            .await?;

            // Only confirmed delivery may become conversation memory. An
            // indeterminate attempt still consumes cooldown to prevent replay.
            if delivery.confirms_delivery() {
                self.context
                    .append_proactive_line(
                        PeerTarget::Group(group_id),
                        &content,
                        PROACTIVE_IMPORTANCE,
                    )
                    .await?;
            }
        }

        Ok(())
    }

    async fn initiate_private_chat(&self, user_id: i64) -> Result<bool> {
        let target = format!("private:{user_id}");
        let gate = self.can_send_to_target("private", user_id).await;
        if let Some(reason) = gate.block() {
            let motive = self.observe_would_be_motive(user_id).await;
            ProactiveOutcome::Blocked { motive, reason }.record(&target);
            return Ok(false);
        }
        // 检查是否应该向这个用户发起对话
        if !self
            .topic_generator
            .should_initiate_conversation(None, Some(user_id))
            .await
        {
            return Ok(false);
        }

        let Some(planned) = self.generate_private_reach_out(user_id).await? else {
            return Ok(false);
        };
        let content = planned.speak.content.as_text().to_string();

        // 模型生成可能久到让状态翻面，所以两道门再各判一次。分开写而不是 `||` 连着：
        // 被拦下时要按**原因**记账，连在一起就只剩一个 bool，原因丢了。
        let gate = self.can_send_regular_chat().await;
        if let Some(reason) = gate.block() {
            ProactiveOutcome::Blocked {
                motive: Some(planned.motive),
                reason,
            }
            .record(&target);
            return Ok(false);
        }
        let gate = self.can_send_to_target("private", user_id).await;
        if let Some(reason) = gate.block() {
            ProactiveOutcome::Blocked {
                motive: Some(planned.motive),
                reason,
            }
            .record(&target);
            return Ok(false);
        }
        if planned.motive == yunxi_core::ProactiveMotive::Curiosity
            && !self.curiosity_quota_available().await
        {
            ProactiveOutcome::Blocked {
                motive: Some(planned.motive),
                reason: ProactiveBlock::CuriosityQuota,
            }
            .record(&target);
            return Ok(false);
        }
        let Some(mind_delivery_permit) =
            yunxi::pin_mind_proactive_reference(planned.mind_reference).await
        else {
            return Ok(false);
        };
        let delivery = self
            .deliver_private_reach_out(user_id, &planned.speak)
            .await;
        drop(mind_delivery_permit);
        if !delivery.is_terminal_attempt() {
            return Ok(false);
        }

        let target_key = target_state_key("private", user_id);
        self.record_proactive_event(
            None,
            &sent_state_keys(target_key, planned.motive),
            Local::now(),
        )
        .await?;
        if delivery.confirms_delivery() {
            ProactiveOutcome::Spoke(planned.motive).record(&target);
            if let Some(reference) = planned.mind_reference {
                yunxi::mark_mind_proactive_used(reference);
            }
            self.context
                .append_proactive_line(PeerTarget::User(user_id), &content, PROACTIVE_IMPORTANCE)
                .await?;
        }
        Ok(true)
    }

    /// 被拦下时补算"本来会是哪个动机"。
    ///
    /// 只读：`plan_private_reach_out` 不发模型调用、不写任何状态，失败也按"未归属"
    /// 处理——观测不该把主动链路带崩，更不该因为它多出一条消息。
    async fn observe_would_be_motive(&self, user_id: i64) -> Option<yunxi_core::ProactiveMotive> {
        match self.plan_private_reach_out(user_id).await {
            Ok(Some((opportunity, _))) => Some(opportunity.motive()),
            Ok(None) => None,
            Err(error) => {
                kovi::log::debug!(
                    "Yunxi proactive observation could not project a motive: user={user_id} error={error}"
                );
                None
            }
        }
    }

    /// "因好奇开口"今天还够不够子配额。
    ///
    /// 判据放在**计划之后**：动机只有算完才知道，而子配额是按动机分的。额度 = 当日主动
    /// 总量上限 × `[proactive] curiosity_share_percent`（默认一半）。
    ///
    /// 读不到账本时放行（fail-open）：硬保证是全局日上限，子配额只是**分配策略**，
    /// 不该因为一次读取失败就永久关掉她这一支。
    async fn curiosity_quota_available(&self) -> bool {
        let config = crate::config::get().proactive().clone();
        let cap =
            (u32::from(config.daily_limit()) * u32::from(config.curiosity_share_percent())) / 100;
        if cap == 0 {
            // 0% = 明确关掉"因好奇开口"这一支，而不是"随便发"。
            return false;
        }
        let today = Local::now().format("%Y-%m-%d").to_string();
        self.proactive_state(&motive_state_key(yunxi_core::ProactiveMotive::Curiosity))
            .await
            .map(|state| state.daily_count_for(&today) < cap)
            .unwrap_or(true)
    }

    async fn can_send_to_target(&self, scope: &str, subject_id: i64) -> ProactiveGate {
        let proactive_config = crate::config::get().proactive().clone();
        let now = Local::now();
        let boundary =
            now - chrono::Duration::seconds(proactive_config.target_cooldown_secs() as i64);
        let state_key = target_state_key(scope, subject_id);
        if self
            .proactive_state(&state_key)
            .await
            .and_then(|state| state.last_sent_at)
            .is_some_and(|last_sent| last_sent > boundary)
        {
            return ProactiveGate::Blocked(ProactiveBlock::Cooldown);
        }

        let interaction_boundary = now
            - chrono::Duration::seconds(proactive_config.recent_interaction_cooldown_secs() as i64);
        if scope == "private"
            && self
                .context
                .peer_activity(subject_id)
                .await
                .is_ok_and(|(last_private, _)| {
                    last_private.is_some_and(|last_private| last_private > interaction_boundary)
                })
        {
            return ProactiveGate::Blocked(ProactiveBlock::Other);
        }
        // 群聊不再用"最近有过互动"来抑制主动消息：现在的要求正好相反——只有
        // 群里刚刚有人在聊天时才会插话，是否够"热"由
        // `group_has_live_conversation` 判断，这里只保留目标冷却。
        ProactiveGate::Allowed
    }
}

#[cfg(test)]
fn is_sent_proactive_context(context: &str) -> bool {
    matches!(context, "proactive_group_chat" | "proactive_private_chat")
}

#[derive(Debug, Clone)]
enum ChatTarget {
    Group(i64),
    User(i64),
    None,
}

#[cfg(test)]
mod tests {
    use super::{
        ReachOutDeliveryOutcome, bridge_reach_out_outcome, call_medium_wanted,
        is_sent_proactive_context, prepared_grace_duration,
    };
    use std::time::Duration;
    use yunxi_core::{ActionOutcome, ExpressionOutcome};

    /// 该不该用电话：动机白名单 + 通道开着，**两条都要**。
    ///
    /// 这条以前没有测试，而它决定"她会不会主动打电话"——配错的表现是安静的：一直发消息，
    /// 运行时不报错。桥那一步（`can_dial`）由 `qq_call` 的替身测试覆盖（见
    /// `qq_call::tests::can_dial_agrees_with_a_real_dial`）。
    #[test]
    fn only_whitelisted_motives_can_choose_the_call_medium() {
        use yunxi_core::ProactiveMotive;

        let _serial = crate::config::config_test_lock();
        let previous = crate::config::get();

        // 注意两个键分属两节：`outgoing_enabled` 在 `[qq_call]`，`call_motives` 在
        // `[proactive]`。放错节会被**静默忽略**（未知键当前不报错）——第一版就踩了，
        // 于是"清空白名单"那条断言读到的是默认白名单。
        let install = |qq_call_extra: &str, proactive_extra: &str| {
            let source = format!(
                "[qq_call]\nenabled = true\nbridge_token_env = \"KOVI_TEST_UNSET\"\n\
                 bridge_token_file = \"/tmp/kovi-test-token\"\n\
                 pulse_server = \"unix:/tmp/kovi-test-pulse\"\n{qq_call_extra}\n\
                 [proactive]\n{proactive_extra}"
            );
            crate::config::install(
                crate::config::validate_candidate(&source).expect("候选配置应合法"),
            )
            .expect("应安装测试配置");
        };

        // 默认 `call_motives = ["check_in"]` 且通道开着。
        install("", "");
        assert!(
            call_medium_wanted(ProactiveMotive::CheckIn),
            "白名单内的动机可以打电话"
        );
        for other in [
            ProactiveMotive::FollowUp,
            ProactiveMotive::Share,
            ProactiveMotive::React,
            ProactiveMotive::Curiosity,
        ] {
            assert!(
                !call_medium_wanted(other),
                "{other:?} 不在白名单里，不该选电话"
            );
        }

        // 清空白名单 = 从不主动打电话。
        install("", "call_motives = []\n");
        assert!(!call_medium_wanted(ProactiveMotive::CheckIn));

        // 动机在白名单、但通道关掉：仍然不发电话（第二条判据也要生效）。
        install(
            "outgoing_enabled = false\n",
            "call_motives = [\"check_in\"]\n",
        );
        assert!(
            !call_medium_wanted(ProactiveMotive::CheckIn),
            "通道关了就不该选电话"
        );

        crate::config::install(previous).expect("应还原配置");
    }

    #[test]
    fn skipped_main_admin_decision_does_not_start_global_cooldown() {
        assert!(!is_sent_proactive_context("proactive_main_admin_decision"));
        assert!(is_sent_proactive_context("proactive_private_chat"));
    }

    #[test]
    fn proactive_prepared_grace_is_disabled_or_tightly_bounded() {
        assert_eq!(prepared_grace_duration(0), Duration::ZERO);
        assert_eq!(prepared_grace_duration(1), Duration::from_millis(300));
        assert_eq!(prepared_grace_duration(500), Duration::from_millis(500));
        assert_eq!(prepared_grace_duration(5_000), Duration::from_millis(1_000));
    }

    #[test]
    fn indeterminate_reach_out_suppresses_retry_without_confirming_memory() {
        let outcome = bridge_reach_out_outcome(&ActionOutcome::Expression(
            ExpressionOutcome::DeliveryIndeterminate {
                reason: "response channel cancelled".to_owned(),
                conversation_id: None,
            },
        ));

        assert_eq!(outcome, ReachOutDeliveryOutcome::Indeterminate);
        assert!(outcome.is_terminal_attempt());
        assert!(!outcome.confirms_delivery());
    }
}
