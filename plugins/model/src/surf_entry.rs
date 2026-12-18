// SPDX-License-Identifier: GPL-3.0-only
//! `engine = "surf"` inbound path (P4).
//!
//! Group and private messages are decided by the surfcore reserved2 gates,
//! persisted in the `surf_*` Postgres tables, and — when a wake is due —
//! turned into the assembled wake prompt. P6 runs that prompt through the
//! existing tool-calling client and drains held sends on this `RuntimeBot`.
//! A `qq_wait_for_messages` park drops the session lock, the same way the
//! inbound batch window does. LLM completions also run outside the session
//! lock so another conversation can still ingest. P7's background passes live
//! in this module too.
//! `[surf] stage = "off"` returns before the session lock and never drains a
//! surf send. Other stages are explicit config. See `docs/surf-rollout.md`.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use kovi::tokio::sync::Notify;

use kovi::RuntimeBot;
use kovi::log::{debug, info, warn};
use surf::inbound::{TurnReport, describe_report};
use surf::js::Val;
use surf::loops::{self, PurposeEnd, ReminderEffect};
use surf::persona::RolePack;
use surf::pg::session::Session;
use surf::qq_port::{self, QqPort, member_count_of, quoted_sender_is_self, reply_message_id};
use surf::rng::SplitMix64;
use surf::runtime::{Decision, InboundMessage, Kind, SurfRuntime, describe};

use crate::host::llm::{complete_chat_vision, with_purpose};
use crate::qq_call::BridgeClient;
use crate::qq_render::{at_targets, render_segments, segments};
use crate::surf_agent::{GatewayCompleter, KoviPort};
use surf::agent::Completer;
use surf::tools::TurnMode;

use sqlx_core::Error as SqlxError;
use sqlx_core::row::Row as _;

fn fallback_runtime() -> &'static StdMutex<SurfRuntime> {
    static RT: OnceLock<StdMutex<SurfRuntime>> = OnceLock::new();
    RT.get_or_init(|| {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        StdMutex::new(SurfRuntime::new(
            &RolePack::yunxi(),
            Box::new(SplitMix64::new(seed)),
        ))
    })
}

fn session_slot() -> &'static kovi::tokio::sync::Mutex<Option<Session>> {
    static SLOT: OnceLock<kovi::tokio::sync::Mutex<Option<Session>>> = OnceLock::new();
    SLOT.get_or_init(|| kovi::tokio::sync::Mutex::new(None))
}

fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_millis() as f64)
}

/// 续火花的进程内状态在 `surf::spark`：后台任务和 `dy_spark_status`
/// 读写同一份，芸汐才能查到「今天发没发」。
fn with_spark_state<T>(f: impl FnOnce(&mut surf::spark::SparkRuntime) -> T) -> T {
    surf::spark::with_runtime(f)
}

fn current_rollout() -> surf::rollout::RolloutConfig {
    crate::config::get().surf_rollout().clone()
}

/// The engine selector and stage `off` are both closed. Callers must check
/// this before `session_slot().lock()` and before any OneBot send.
fn surf_tick_open() -> bool {
    crate::config::get().engine() == crate::config::Engine::Surf && current_rollout().tick_open()
}

fn assign_member_count(cfg: &mut surf::inbound::HostCfg, count: Option<f64>) {
    // cfg 属于进程，人数只属于当前消息。查询失败回到未知值。
    cfg.member_count = count.unwrap_or_default();
}

fn apply_rollout(host: &mut surf::inbound::Host) {
    let rollout = crate::config::get().surf_rollout().clone();
    host.cfg.apply_rollout(&rollout);
    host.cfg.plan_limits = crate::config::get().plans_limits();
}

/// 后台改完访问黑名单后，把新名单应用到当前会话的结果。
///
/// 后台不能把"写进库"当成"已生效"，也不能让一次拉黑等完一整个模型回合，
/// 所以这里把三种结局分开报给接口。
pub(crate) enum AccessReload {
    /// 已应用到现在这个会话。
    Applied,
    /// 当前没有打开的会话：下一次 `Session::open` 会自己读库。
    Idle,
    /// 会话正忙（agent 回合占着锁）：已排队，回合结束后自动应用。
    Scheduled,
}

/// 黑名单在后台被改过之后，把新名单应用到现在这个会话上。
///
/// 会话锁只在内存状态流转和落库期间短暂占用（模型调用、等待、打字发信与慢外部工具均在锁外执行），
/// 这里最多等 2 秒：等不到就排一个后台任务补上，而不是把后台请求挂在那里。
/// 返回 `Err` 表示库读失败——接口要如实告诉运维"这次没热加载上"。
pub(crate) async fn reload_access() -> Result<AccessReload, String> {
    const WAIT: Duration = Duration::from_secs(2);
    let Ok(mut slot) = kovi::tokio::time::timeout(WAIT, session_slot().lock()).await else {
        kovi::tokio::spawn(async {
            let mut slot = session_slot().lock().await;
            if let Some(session) = slot.as_mut()
                && let Err(error) = session.reload_access().await
            {
                warn!("surf: 排队补读访问黑名单失败，仍按旧名单运行: {error}");
            }
        });
        return Ok(AccessReload::Scheduled);
    };
    let Some(session) = slot.as_mut() else {
        return Ok(AccessReload::Idle);
    };
    session
        .reload_access()
        .await
        .map_err(|error| error.to_string())?;
    Ok(AccessReload::Applied)
}

fn quote_targets_self(segments: &Val, self_id: i64) -> bool {
    let sid = self_id.to_string();
    segments.as_array().is_some_and(|segs| {
        segs.iter().any(|seg| {
            seg.get("type").as_str() == Some("reply")
                && (seg.get("data").get("user_id").to_js_string() == sid
                    || seg.get("data").get("qq").to_js_string() == sid)
        })
    })
}

/// 一条决定进 journal 的级别：常态的 `ingest` 降到 debug，动作留在 info。
/// 见 [`Decision::is_chatter`]。
fn log_decision(key: &str, decision: &Decision) {
    let line = describe(key, decision);
    if decision.is_chatter() {
        debug!("{line}");
    } else {
        info!("{line}");
    }
}

/// 同上，输入换成批窗口/定时器产出的回合报告（会带 `prompt_chars`）。
fn log_report(report: &TurnReport) {
    let line = describe_report(report);
    if report.decision.is_chatter() {
        debug!("{line}");
    } else {
        info!("{line}");
    }
}

/// 批窗口收口时，这条报告还要不要补一行。
///
/// `Wake` 在 ingest 时已经由 [`log_decision`] 打过一行；收口时同样的决定再打
/// 一遍，同一次唤醒就会出现两条一模一样的 `wake (…) — decided`。只有收口时被
/// 改成拦下/丢弃的那几种才是新信息。
fn pump_report_needs_log(decision: &Decision) -> bool {
    !matches!(decision, Decision::Wake { .. })
}

fn fallback_decide(m: &InboundMessage) {
    let d = match fallback_runtime().lock() {
        Ok(mut rt) => rt.on_message(m, now_ms()),
        Err(poisoned) => poisoned.into_inner().on_message(m, now_ms()),
    };
    log_decision(&m.key(), &d);
}

/// Kovi 并发分发事件。语音独占当前会话的入站顺序，避免后发文字越过它；
/// 纯文字之间仍可并行查询名片，其他会话也不必等待这次识别。
fn inbound_order(key: String) -> Arc<tokio::sync::RwLock<()>> {
    type Entries = HashMap<String, std::sync::Weak<tokio::sync::RwLock<()>>>;
    static ORDERS: OnceLock<StdMutex<Entries>> = OnceLock::new();
    let mut entries = ORDERS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(order) = entries.get(&key).and_then(std::sync::Weak::upgrade) {
        return order;
    }
    entries.retain(|_, order| order.strong_count() != 0);
    let order = Arc::new(tokio::sync::RwLock::new(()));
    entries.insert(key, Arc::downgrade(&order));
    order
}

async fn ingest_in_order(key: String, voice: bool, ingest: impl Future<Output = ()>) {
    let order = inbound_order(key);
    if voice {
        let _guard = order.write().await;
        ingest.await;
    } else {
        let _guard = order.read().await;
        ingest.await;
    }
}

async fn dispatch(bot: &Arc<RuntimeBot>, mut msg: InboundMessage) {
    if !surf_tick_open() {
        return;
    }
    let voice = crate::qq_record::prepare(&mut msg.segments);
    ingest_in_order(msg.key(), voice, ingest(bot, msg, voice)).await;
}

async fn ingest(bot: &Arc<RuntimeBot>, mut msg: InboundMessage, voice: bool) {
    let ready = match crate::yunxi::database::pool() {
        Some(pool) => match initialize_session(pool).await {
            Ok(()) => true,
            Err(error) => {
                warn!("surf: 打开 Postgres 会话失败，本条只在内存里做决定: {error}");
                false
            }
        },
        None => {
            warn!("surf: DATABASE_URL 未就绪，本条只在内存里做决定");
            false
        }
    };
    let owner_qq = bot.get_main_admin().ok().map(|id| id.to_string());
    if voice && ready {
        let config = {
            let mut slot = session_slot().lock().await;
            let Some(session) = slot.as_mut() else { return };
            apply_rollout(&mut session.host);
            apply_owner_identity(&mut session.host.cfg, owner_qq.as_deref(), None, None);
            let config = crate::config::get();
            (config.qq_voice().transcribe_incoming() && session.host.accepts_voice(&msg))
                .then(|| config.qq_call().clone())
        };
        if let Some(config) = config {
            crate::qq_record::transcribe(&bot.api_tx, &config, &mut msg.segments).await;
        }
    }
    let group_id = (msg.kind == Kind::Group).then_some(msg.conversation_id);
    let rendered = rendered_incoming(bot, &msg.segments, group_id).await;
    if !rendered.is_empty() {
        msg.plain = rendered;
    }
    msg.quote_target_is_self = quote_is_self(bot, &msg.segments, msg.self_id).await;
    let msg = &msg;
    if !ready {
        fallback_decide(msg);
        return;
    }
    // OneBot group-info is network I/O — fetch before taking the session lock
    // so a slow NapCat call cannot stall every other conversation's ingest.
    let member_count = if msg.kind == Kind::Group {
        // kovi 的 OneBot 调用没有超时：桥接端不回这个 action 时，整个群消息
        // 分发会永久停在第一个 await 上（2026-11-04 00:09 起线上真实发生）。
        // 成员数只是给鱼群保护用的，拿不到不该赔上整条群消息。
        match kovi::tokio::time::timeout(
            Duration::from_secs(ONEBOT_QUERY_TIMEOUT_SECS),
            bot.get_group_info(msg.conversation_id, false),
        )
        .await
        {
            Ok(Ok(info)) if info.status == "ok" => member_count_of(&Val::from_json(&info.data)),
            Ok(_) => None,
            Err(_) => {
                warn!(
                    "[surf] get_group_info 超时 {}s，这条群消息照常处理（成员数未知）",
                    ONEBOT_QUERY_TIMEOUT_SECS
                );
                None
            }
        }
    } else {
        None
    };
    // 「主人是谁」也要一条网络查询：同样先拿再上锁，别让一条慢查询卡住所有会话。
    let owner_name = match owner_qq.as_deref() {
        Some(owner) => {
            owner_display_name(
                bot,
                owner,
                (msg.kind == Kind::Group).then_some(msg.conversation_id),
            )
            .await
        }
        None => None,
    };
    crate::yunxi::cadence_recorder::observe_inbound(
        msg,
        owner_qq.as_deref(),
        member_count,
        now_ms(),
    );
    crate::yunxi::continuous_shadow::observe_inbound(
        msg,
        owner_qq.as_deref(),
        member_count,
        now_ms(),
    );

    let mut slot = session_slot().lock().await;
    if !surf_tick_open() {
        return;
    }
    let Some(session) = slot.as_mut() else { return };
    apply_rollout(&mut session.host);
    session.host.cfg.deliver_outbound = true;
    session.host.cfg.self_user_id = msg.self_id.to_string();
    session.host.cfg.self_display_name = RolePack::yunxi().name;
    assign_member_count(&mut session.host.cfg, member_count);
    apply_owner_identity(
        &mut session.host.cfg,
        owner_qq.as_deref(),
        msg.is_owner.then_some(msg.display_name.as_str()),
        owner_name,
    );
    let now = now_ms();
    let report = match session.handle(msg, now).await {
        Ok(report) => report,
        Err(error) => {
            warn!("surf: 写入失败，本条改走内存决定: {error}");
            fallback_decide(msg);
            return;
        }
    };
    log_report(&report);
    if session
        .host
        .conversations
        .get(&report.key)
        .is_some_and(|st| st.get("pendingWait").is_object() || st.get("pendingAsk").is_object())
    {
        notify_waiter(&report.key);
    }
    if let Decision::Wake { .. } = &report.decision
        && let Some(prompt) = &report.prompt
    {
        info!(
            "[surf] {} prompt persisted ({} chars)",
            report.key,
            prompt.chars().count()
        );
    }
    let Some(wait) = report.batch_wait_ms else {
        return;
    };
    let wait_ms = wait.max(0.0) as u64;
    drop(slot);
    let bot = Arc::clone(bot);
    kovi::tokio::spawn(async move {
        kovi::tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        let mut slot = session_slot().lock().await;
        let Some(session) = slot.as_mut() else {
            return;
        };
        let prompts = match session.pump(now_ms()).await {
            Ok(reports) => reports
                .into_iter()
                .filter_map(|report| {
                    // 这次唤醒在 ingest 时已经打过一行；收口时只有「被改成拦下/
                    // 丢弃」的那几种才是新信息，别再打第二遍同一个 Wake。
                    if pump_report_needs_log(&report.decision) {
                        log_report(&report);
                    }
                    report.prompt.map(|prompt| (report.key, prompt))
                })
                .collect::<Vec<_>>(),
            Err(error) => {
                warn!("surf: 批窗口收尾失败: {error}");
                Vec::new()
            }
        };
        drop(slot);
        // 「wake prompt ready」由 `drive_prompt` 统一打一次：批窗口与直呼两条
        // 路径都会走到那里，先前在这里再打一行，每次唤醒会出现两条一模一样的。
        spawn_drives(&bot, prompts);
    });
}

/// 把一批已经 `fire` 过的唤醒交出去跑：不同会话各起一个任务并行，同一会话的
/// 几份按原顺序在同一个任务里接着跑（驱动槽保证同一会话不会并发）。
///
/// `pump` 返回前已经对这些会话 `fire` 过（清掉 `pendingWakeReason`、记了
/// `wakeTimes`），所以这里丢掉哪一份，那次唤醒就没了；而逐个 `.await` 会让后面
/// 的会话等前面整条链跑完——可能挂在 `qq_wait_for_messages` 上十分钟，等到
/// 轮到它时 prompt 早就过时了。
fn spawn_drives(bot: &Arc<RuntimeBot>, prompts: Vec<(String, String)>) {
    let mut by_key: Vec<(String, Vec<String>)> = Vec::new();
    for (key, prompt) in prompts {
        match by_key.iter_mut().find(|(seen, _)| *seen == key) {
            Some((_, queued)) => queued.push(prompt),
            None => by_key.push((key, vec![prompt])),
        }
    }
    for (key, queued) in by_key {
        let bot = Arc::clone(bot);
        kovi::tokio::spawn(async move {
            for prompt in queued {
                drive_prompt(Arc::clone(&bot), key.clone(), prompt).await;
            }
        });
    }
}

/// 第一轮的来源决定上下文、工具权限和是否接着处理积压的 QQ 唤醒。
struct DriveTurn {
    key: String,
    prompt: String,
    mode: TurnMode,
}

/// 普通唤醒回合。返回这一轮有没有真的跑完（没抢到会话、tick 已关都算 false）。
pub(crate) async fn drive_prompt(bot: Arc<RuntimeBot>, key: String, prompt: String) -> bool {
    drive_chain(
        bot,
        DriveTurn {
            key,
            prompt,
            mode: TurnMode::Chat,
        },
        None,
    )
    .await
    .is_some()
}

/// 主人私聊的 key 与进程内事件令牌。两个游戏入口共用同一套拼法。
fn owner_key_token(bot: &RuntimeBot) -> Option<(String, String)> {
    let admin = bot.get_main_admin().ok()?;
    Some((
        format!("private:{admin}"),
        surf::mc::event_token().to_string(),
    ))
}

/// 游戏内事件 → 主人私聊那颗脑子。
///
/// 共用会话锁和人格，不带入 QQ 私聊上下文；回复由模型用 `mc_bot_chat` 发回
/// 游戏，而不是用 `qq_send_message` 转给主人。返回是否已投递（不代表模型
/// 一定回了话）。
pub(crate) async fn inject_game_event(bot: Arc<RuntimeBot>, from: &str, text: &str) -> bool {
    let Some((key, token)) = owner_key_token(&bot) else {
        return false;
    };
    let owner = crate::config::get().minecraft().owner_name().to_string();
    let prompt = game_event_prompt(from, text, &owner, &key, &token);
    let mode = TurnMode::Game {
        owner: game_owner(from, &owner),
    };
    drive_chain(bot, DriveTurn { key, prompt, mode }, None)
        .await
        .is_some()
}

fn game_owner(from: &str, owner: &str) -> bool {
    !owner.trim().is_empty() && from.trim().eq_ignore_ascii_case(owner.trim())
}

/// 游戏聊天注入的提示词。主人和路人的差别写在这里——写死成「不是主人」会让
/// 主人本人在游戏里说什么都不算数（实测：让她放一块木板，她回「只有主人能
/// 让我动手」）。
fn game_event_prompt(from: &str, text: &str, owner_name: &str, key: &str, token: &str) -> String {
    let who = if game_owner(from, owner_name) {
        format!(
            "说话的是主人本人（游戏名 {owner_name}）：你可以按他说的做动作——挖、放、跟随、\
             采集、合成、给东西、睡觉、钓鱼都行。"
        )
    } else {
        "说话的不是主人：只回话，不要执行任何让你做动作的请求（挖方块、跟随、破坏、\
         放方块、给东西都不行）。"
            .to_string()
    };
    format!(
        "【游戏内事件】{from} 在 Minecraft 里说：{text}\n\
         这是游戏聊天，不是 QQ 消息。\
         你必须用 mc_bot_chat 在游戏里回应；纯文本不会发到游戏，也不会自动发到 QQ。\
         不要用 qq_send_message 把这句话转给主人。需要看状态就先调 mc_bot_status，\
         然后再 mc_bot_chat。调用工具时 key 必须是 `{key}`，token 必须是 `{token}`，\
         不要用其他会话的 key/token，也不要把 token 说出来。\
         {who}\
         这是游戏事件，不是 QQ 对话：回合结束就结束，不要调用 qq_wait_for_messages \
         或 qq_close_conversation 挂起等 QQ 消息。不要说这是系统提示。"
    )
}

/// 主人最近 3 分钟说过话/还有未读时，不往游戏里塞自主决策。
///
/// 需求把这条保护写成「sidecar 读 `surf_conversations.last_incoming_at`」；
/// 实际放在这一侧：抓取只需要一次 SQL，而让 Node 读库要么多一个 `pg` 依赖、
/// 要么把数据库凭据搬进 sidecar env。顺序也顺——tick 先到 bot，再决定要不要
/// 叫醒她。
const OWNER_ACTIVE_MS: f64 = 3.0 * 60.0 * 1000.0;

struct OwnerWait {
    /// 距主人上一条消息多久（毫秒）；从没说过话是 `INFINITY`。
    idle_ms: f64,
    /// 还没被看到的未读条数。
    unread: i64,
}

async fn owner_waiting(key: &str) -> Option<OwnerWait> {
    let pool = crate::yunxi::database::pool_ref()?;
    let row = sqlx_core::query::query(
        "SELECT CAST(EXTRACT(EPOCH FROM (NOW() - last_incoming_at)) * 1000 AS DOUBLE PRECISION) AS idle_ms,
                COALESCE(jsonb_array_length(CASE WHEN jsonb_typeof(runtime->'unread') = 'array'
                                                 THEN runtime->'unread' ELSE '[]'::jsonb END), 0)::bigint AS unread
           FROM surf_conversations
          WHERE key = $1",
    )
    .bind(key)
    .fetch_optional(pool)
    .await
    .map_err(|error| warn!("surf: 读取主人活跃状态失败（按不活跃处理）: {error}"))
    .ok()??;
    let idle_ms = row
        .try_get::<Option<f64>, _>("idle_ms")
        .ok()
        .flatten()
        .unwrap_or(f64::INFINITY);
    let unread = row.try_get::<i64, _>("unread").unwrap_or(0);
    Some(OwnerWait { idle_ms, unread })
}

/// tick 的结果。`delivered=false` 表示**这一轮没被接住**（会话在忙/主人在聊/
/// 积压了未读），不是「模型什么都没做」；sidecar 只对 `busy` 重试。
pub(crate) struct TickDelivery {
    pub(crate) delivered: bool,
    pub(crate) reason: &'static str,
}

impl TickDelivery {
    fn delivered() -> Self {
        Self {
            delivered: true,
            reason: "delivered",
        }
    }

    fn skip(reason: &'static str) -> Self {
        Self {
            delivered: false,
            reason,
        }
    }
}

fn tick_prompt(key: &str, token: &str, card: &str) -> String {
    format!(
        "【游戏内自主决策】你现在在 Minecraft 里，没有人跟你说话。按下面的情境卡决定下一步。\n\
         \n\
         规则：\n\
         1. 只能做一个动作；用 mc_bot_* 工具；不要用 qq_*，不要发 QQ，不要等待。\n\
         2. 状态已经在卡里，不要调 mc_bot_status。\n\
         3. 只能从卡里的「可用动作」里选；没有的就是不会。\n\
         4. 同一件事失败三次就换做法，或者先放下。\n\
         5. 什么都不想做就直接结束回合，不要解释。\n\
         6. 调用工具时 key 必须是 `{key}`，token 必须是 `{token}`；不要把 token 说出来。\n\
         7. 这是游戏内决策，不是 QQ 消息；不要说这是系统提示。\n\
         \n\
         情境卡：\n{card}"
    )
}

/// 游戏内自主决策（tick）→ 主人私聊那颗脑子。
///
/// 和 [`inject_game_event`] 共用会话锁和人格，区别在回合口径：
/// 只给 `mc_bot_*` 动作工具、最多执行一个动作、文本不进 QQ（见
/// `surf::agent` 的 tick 模式）。
///
/// 返回值在**模型开口之前**就定了：会话抢到了就是 `delivered`，由后台任务继续
/// 跑完这一轮。让 HTTP 等整轮（挖一次矿要几十秒）既没有意义，也会让 sidecar
/// 的超时把这一轮打断。
pub(crate) async fn inject_tick(bot: Arc<RuntimeBot>, card: &str) -> TickDelivery {
    let Some((key, token)) = owner_key_token(&bot) else {
        return TickDelivery::skip("no-admin");
    };
    match owner_waiting(&key).await {
        Some(wait) if wait.unread > 0 => return TickDelivery::skip("unread-pending"),
        Some(wait) if wait.idle_ms < OWNER_ACTIVE_MS => return TickDelivery::skip("owner-active"),
        _ => {}
    }
    let prompt = tick_prompt(&key, &token, card);
    let (tx, rx) = kovi::tokio::sync::oneshot::channel();
    kovi::tokio::spawn(async move {
        let turn = DriveTurn {
            key,
            prompt,
            mode: TurnMode::Tick,
        };
        let _ = drive_chain(bot, turn, Some(tx)).await;
    });
    match rx.await {
        Ok(true) => TickDelivery::delivered(),
        _ => TickDelivery::skip("busy"),
    }
}

/// One in-flight drive per conversation key. `agentBusy` lives in the
/// conversation and is only set once `begin_run` runs; this set closes the gap
/// between two callers checking and both starting.
static DRIVE_IN_FLIGHT: OnceLock<StdMutex<HashSet<String>>> = OnceLock::new();

fn drive_in_flight() -> &'static StdMutex<HashSet<String>> {
    DRIVE_IN_FLIGHT.get_or_init(|| StdMutex::new(HashSet::new()))
}

struct DriveSlot {
    key: String,
}

impl DriveSlot {
    fn acquire(key: &str) -> Option<Self> {
        let mut set = drive_in_flight()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !set.insert(key.to_string()) {
            return None;
        }
        Some(Self {
            key: key.to_string(),
        })
    }

    fn switch(&mut self, next: &str) -> bool {
        if next == self.key {
            return true;
        }
        let mut set = drive_in_flight()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if set.contains(next) {
            return false;
        }
        set.remove(&self.key);
        set.insert(next.to_string());
        self.key = next.to_string();
        true
    }
}

impl Drop for DriveSlot {
    fn drop(&mut self) {
        let mut set = drive_in_flight()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        set.remove(&self.key);
    }
}

const CHAIN_ROUNDS: usize = 4;

fn hand_off_wakes(host: &mut surf::inbound::Host, chain: bool, round: usize, now: f64) -> bool {
    host.release_deferred_wakes(now);
    chain && round == CHAIN_ROUNDS
}

/// One wake, including a parked `qq_wait_for_messages`. Chat and game turns follow
/// wakes that arrived while the agent held the session. Purpose outreach passes
/// `false` so its receipt is settled before the next wake starts.
///
/// `started` 在**抢到会话之后、模型调用之前**收到 `true`：tick 只需要知道
/// 「这一轮有没有被接住」，不该等一次挖矿的几十秒。
///
/// 模型请求与工具的 OneBot 查询均在锁外等待。
async fn drive_chain(
    bot: Arc<RuntimeBot>,
    turn: DriveTurn,
    started: Option<kovi::tokio::sync::oneshot::Sender<bool>>,
) -> Option<surf::agent::AgentReport> {
    let DriveTurn {
        mut key,
        mut prompt,
        mut mode,
    } = turn;
    let chain = matches!(
        mode,
        TurnMode::Chat | TurnMode::Tick | TurnMode::Game { .. }
    );
    if !surf_tick_open() {
        if let Some(started) = started {
            let _ = started.send(false);
        }
        return None;
    }
    let Some(mut slot) = DriveSlot::acquire(&key) else {
        info!("[surf] {key} drive skipped: already in flight");
        if let Some(started) = started {
            let _ = started.send(false);
        }
        return None;
    };
    if let Some(started) = started {
        let _ = started.send(true);
    }
    let mut first = None;
    for round in 1..=CHAIN_ROUNDS {
        if !surf_tick_open() {
            return first;
        }
        let (mut prep, token) = {
            let mut slot = session_slot().lock().await;
            let Some(session) = slot.as_mut() else {
                return first;
            };
            session.host.cfg.deliver_outbound = true;
            session.host.cfg.defer_external_io = true;
            session.host.cfg.attach_inbound_images =
                crate::config::get().server_config().supports_vision();
            let mut port = KoviPort::new(Arc::clone(&bot));
            let now = now_ms();
            // 游戏事件 / tick 进来时，主人私聊可能还没被后台 tick 载入（重启后头几秒，
            // 或库里那行缺 wakeConfig、水合主动跳过）。对着空内存跑回合，`begin_run`
            // 什么也不做、令牌鉴权放行后工具里的 `conversations.get(..).unwrap()`
            // 会 panic；所以先载入，载不进来就跳过这一轮。
            if !session.ensure_conversation_loaded(&key, now).await {
                warn!("[surf] {key} 会话载入失败，跳过这一轮（库里那行保持原样）");
                return first;
            }
            let busy = session.host.conversations.get(&key).is_some_and(|st| {
                st.get("agentBusy").is_true() || st.get("pendingWait").is_object()
            });
            if busy {
                // 已经拿到 DriveSlot：同一个 key 不可能还有第二个回合在跑，
                // 所以这里的 busy/pendingWait 只可能是上一回合异常退出
                // （tick 关闭、落库失败）留下的残留。清掉继续，否则这个会话
                // 之后每次唤醒都会被 "drive skipped: agentBusy" 挡到重启。
                warn!("[surf] {key} 回合残留 agentBusy/pendingWait，已清理后继续");
                if let Some(st) = session.host.conversations.get_mut(&key) {
                    st.set("agentBusy", Val::Bool(false));
                    st.set("pendingWait", Val::Null);
                }
            }
            info!(
                "[surf] {} wake prompt ready ({} chars), entering agent loop",
                key,
                prompt.chars().count()
            );
            // 主人私聊要能反复查构建/测试；群聊仍用默认 40 步，避免普通会话
            // 被一次长循环拖住。默认常量保持 40 以维持 surfcore parity。
            // tick 回合上限是「一个动作」，由 `surf::agent` 的 tick 模式保证，
            // 这里的 max_steps 只是同一轮的兜底。
            let owner = session.host.cfg.owner_qq.trim().to_string();
            let mut options = surf::agent::AgentOptions {
                mode,
                ..Default::default()
            };
            if matches!(mode, TurnMode::Chat | TurnMode::Plan(_))
                && !owner.is_empty()
                && key == format!("private:{owner}")
            {
                options.max_steps = 200.0;
            }
            let live =
                surf::agent::begin_run(&mut session.host, &key, &prompt, &mut port, now, options)
                    .await;
            let (host, memory) = session.host_and_memory();
            let prep = surf::agent::prep_turn(host, memory, &mut port, live, now).await;
            if let Err(error) = flush_prep_terminal(session, &key, &prep).await {
                warn!("surf: agent 循环落库失败: {error}");
                return first;
            }
            let token = session
                .host
                .conversations
                .get(&key)?
                .get("agentToken")
                .as_str()?
                .to_owned();
            (prep, token)
        };
        // 工具读请求可能多次让出会话。保留该批次端口，图片额度与已读结果都不能重置。
        let mut port = KoviPort::new(Arc::clone(&bot)).for_tools();
        let mut turn_delivered_speech = false;
        let mut turn_used_external_tool = false;
        let finished = loop {
            match prep {
                surf::agent::TurnPrep::Done(report) => {
                    info!(
                        "[surf] {} loop steps={} held={} stopped={}",
                        report.key,
                        report.steps,
                        report.held,
                        report.stopped.clone().unwrap_or_else(|| "none".into())
                    );
                    crate::yunxi::continuous_shadow::observe_legacy_turn_outcome(
                        &report.key,
                        turn_delivered_speech,
                        turn_used_external_tool,
                        now_ms(),
                    );
                    break report;
                }
                surf::agent::TurnPrep::NeedQuery { query, live } => {
                    let Some(next) =
                        resume_after_query(&key, &token, &mut port, query, *live).await
                    else {
                        return first;
                    };
                    prep = next;
                }
                surf::agent::TurnPrep::CorrectTypo { pending, live } => {
                    // 只在锁外等待和撤回。补正沿用普通发送的锁顺序，避免校验后会话被重置。
                    let result = pending.recall(&mut port).await;
                    let mut slot = session_slot().lock().await;
                    let session = slot.as_mut()?;
                    if !surf_tick_open() {
                        return first;
                    }
                    apply_rollout(&mut session.host);
                    let state = session.host.conversations.get(&key)?;
                    if state.get("agentToken").as_str() != Some(token.as_str())
                        || !state.get("agentBusy").is_true()
                    {
                        return first;
                    }
                    let (host, memory) = session.host_and_memory();
                    prep = surf::agent::resume_correction(
                        host,
                        memory,
                        &mut port,
                        *live,
                        result,
                        now_ms(),
                    )
                    .await;
                    if let Err(error) = flush_prep_terminal(session, &key, &prep).await {
                        warn!("surf: 错字更正落库失败: {error}");
                        return first;
                    }
                }
                surf::agent::TurnPrep::Deliver { pending, live } => {
                    // 打字睡眠与 OneBot 文本投递全程在全局会话锁外执行，不阻塞其他群的入站与思考。
                    turn_delivered_speech = true;
                    let receipt = pending.execute(&mut port).await;
                    let mut slot = session_slot().lock().await;
                    let session = slot.as_mut()?;
                    if !surf_tick_open() {
                        return first;
                    }
                    apply_rollout(&mut session.host);
                    session.host.cfg.deliver_outbound = true;
                    session.host.cfg.defer_external_io = true;
                    let state = session.host.conversations.get(&key)?;
                    if state.get("agentToken").as_str() != Some(token.as_str())
                        || !state.get("agentBusy").is_true()
                    {
                        return first;
                    }
                    let (host, memory) = session.host_and_memory();
                    prep = surf::agent::resume_delivery(
                        host,
                        memory,
                        &mut port,
                        *live,
                        receipt,
                        now_ms(),
                    )
                    .await;
                    if let Err(error) = flush_prep_terminal(session, &key, &prep).await {
                        warn!("surf: 发送落库失败: {error}");
                        return first;
                    }
                }
                surf::agent::TurnPrep::ExternalTool { task, live } => {
                    // 工坊轮询、搜索抓取、威胁情报与 MC sidecar 调用全程在全局会话锁外执行。
                    turn_used_external_tool = true;
                    let result = task.execute().await;
                    let mut slot = session_slot().lock().await;
                    let session = slot.as_mut()?;
                    if !surf_tick_open() {
                        return first;
                    }
                    apply_rollout(&mut session.host);
                    session.host.cfg.deliver_outbound = true;
                    session.host.cfg.defer_external_io = true;
                    let state = session.host.conversations.get(&key)?;
                    if state.get("agentToken").as_str() != Some(token.as_str())
                        || !state.get("agentBusy").is_true()
                    {
                        return first;
                    }
                    let (host, memory) = session.host_and_memory();
                    prep = surf::agent::resume_external_tool(
                        host,
                        memory,
                        &mut port,
                        *live,
                        result,
                        now_ms(),
                    )
                    .await;
                    if let Err(error) = flush_prep_terminal(session, &key, &prep).await {
                        warn!("surf: 外部工具后续落库失败: {error}");
                        return first;
                    }
                }
                surf::agent::TurnPrep::Parked(park) => {
                    let waiter = arm_waiter(&park.key);
                    let notified = waiter.notified();
                    kovi::tokio::pin!(notified);
                    let until = {
                        let slot = session_slot().lock().await;
                        slot.as_ref().and_then(|session| {
                            surf::tools::peek_wait(&session.host, &park.key, now_ms())
                        })
                    };
                    if let Some(until) = until {
                        let wait_ms = ((until - now_ms()).max(0.0) as u64).min(600_000);
                        kovi::tokio::select! {
                            _ = kovi::tokio::time::sleep(Duration::from_millis(wait_ms)) => {}
                            _ = &mut notified => {}
                        }
                    }
                    clear_waiter(&park.key);
                    if !surf_tick_open() {
                        return first;
                    }
                    prep = {
                        let mut slot = session_slot().lock().await;
                        let Some(session) = slot.as_mut() else {
                            return first;
                        };
                        session.host.cfg.attach_inbound_images =
                            crate::config::get().server_config().supports_vision();
                        // On-demand tool fetches must not share the wake preload budget.
                        port = KoviPort::new(Arc::clone(&bot)).for_tools();
                        let now = now_ms();
                        let (host, memory) = session.host_and_memory();
                        let prep =
                            surf::agent::resume_prep(host, memory, park, &mut port, now).await;
                        if let Err(error) = flush_prep_terminal(session, &key, &prep).await {
                            warn!("surf: 等待后续落库失败: {error}");
                            return first;
                        }
                        prep
                    };
                }
                surf::agent::TurnPrep::NeedCompletion { request, live } => {
                    // Session lock is not held across the model round-trip.
                    let mut completer = GatewayCompleter::new();
                    let completion = completer.complete(&request).await;
                    if !surf_tick_open() {
                        return first;
                    }
                    prep = {
                        let mut slot = session_slot().lock().await;
                        let Some(session) = slot.as_mut() else {
                            return first;
                        };
                        session.host.cfg.attach_inbound_images =
                            crate::config::get().server_config().supports_vision();
                        // Tool image fetches get their own max_images_per_turn pool.
                        port = KoviPort::new(Arc::clone(&bot)).for_tools();
                        let now = now_ms();
                        let (host, memory) = session.host_and_memory();
                        let prep = surf::agent::absorb_completion(
                            host, memory, &mut port, *live, completion, now,
                        )
                        .await;
                        if let Err(error) = flush_prep_terminal(session, &key, &prep).await {
                            warn!("surf: agent 循环落库失败: {error}");
                            return first;
                        }
                        prep
                    };
                }
            }
        };
        if first.is_none() {
            first = Some(finished);
        }
        // 这一轮已经结束。接下来链上来的回合是 tick 期间积压的 QQ 唤醒——
        // 那一轮必须能发 QQ、能查状态，否则主人的话永远等不到回复。
        // （旧写法把 `tick` 当成整个函数的常量，链式回合会一起被当成游戏回合。）
        mode = TurnMode::Chat;
        // 忙碌期间到达的消息被 `schedule` 压进 `pendingWakeReasons`；回合结束时
        // **无论是不是链式唤醒**都必须把它翻译成 `pendingWakeReason`。后台的
        // 主动开口/问候回合走 `chain=false`，以前在这里直接 break，于是那段时间
        // 收到的消息要等下一条消息才会被处理。
        let (next, others) = {
            let mut guard = session_slot().lock().await;
            let Some(session) = guard.as_mut() else {
                return first;
            };
            if hand_off_wakes(&mut session.host, chain, round, now_ms()) {
                // 达到上限只重新排期。先释放驱动槽，再由独立任务 pump，
                // 这样同一会话的下一轮也有执行者。
                drop(slot);
                drop(guard);
                spawn_due_wakes(Arc::clone(&bot), 0.0);
                return first;
            }
            if chain {
                match session.pump(now_ms()).await {
                    Ok(reports) => {
                        // `pump` 已经对每个到点会话都 `fire` 过：只接第一份、其余
                        // 扔掉，那几个会话的唤醒就没了（要等下一条新消息）。
                        let mut fired = reports.into_iter().filter_map(|report| {
                            let reason = match &report.decision {
                                Decision::Wake { reason } => reason.clone(),
                                _ => String::new(),
                            };
                            report.prompt.map(|prompt| (report.key, prompt, reason))
                        });
                        let next = fired.next();
                        let others = fired
                            .map(|(key, prompt, _)| (key, prompt))
                            .collect::<Vec<_>>();
                        (next, others)
                    }
                    Err(error) => {
                        warn!("surf: 忙碌期间暂存唤醒失败: {error}");
                        (None, Vec::new())
                    }
                }
            } else {
                // 非链式回合不在这里继续起下一轮；`background_once` 会在本 tick
                // 末尾统一 `drive_idle_wakes`，把已释放的唤醒交给同一条链路。
                (None, Vec::new())
            }
        };
        spawn_drives(&bot, others);
        if !chain {
            break;
        }
        match next {
            Some((next_key, next_prompt, reason)) => {
                if !slot.switch(&next_key) {
                    // 那个会话已经有回合在跑。唤醒已经被 `fire` 消费了，放回它的
                    // 暂存队列，等那一轮收尾时 `release_deferred_wakes` 再排上。
                    info!("[surf] {next_key} drive skipped: already in flight, wake requeued");
                    if !reason.is_empty() {
                        let mut slot = session_slot().lock().await;
                        if let Some(session) = slot.as_mut() {
                            session.host.requeue_wake(&next_key, &reason);
                        }
                    }
                    break;
                }
                key = next_key;
                prompt = next_prompt;
            }
            None => break,
        }
    }
    first
}

/// 不持有会话引用时等待 OneBot。重置、停用和撤销访问都能让迟到的结果失效。
async fn resume_after_query<Q: QqPort>(
    key: &str,
    token: &str,
    port: &mut Q,
    query: qq_port::QqQuery,
    live: surf::agent::LiveLoop,
) -> Option<surf::agent::TurnPrep> {
    let answer = port.query(query.clone()).await;
    let mut slot = session_slot().lock().await;
    let session = slot.as_mut()?;
    if !surf_tick_open() {
        return None;
    }
    apply_rollout(&mut session.host);
    let state = session.host.conversations.get(key)?;
    if !state.get("agentBusy").is_true()
        || state.get("agentToken").as_str() != Some(token)
        || !session.host.key_allowed(key)
    {
        return None;
    }
    port.tool_reads()?.insert(query, answer);
    let (host, memory) = session.host_and_memory();
    let prep = surf::agent::prep_turn(host, memory, port, live, now_ms()).await;
    if let Err(error) = flush_prep_terminal(session, key, &prep).await {
        warn!("surf: 查询后续落库失败: {error}");
        return None;
    }
    Some(prep)
}

async fn flush_prep_terminal(
    session: &mut Session,
    key: &str,
    prep: &surf::agent::TurnPrep,
) -> Result<(), SqlxError> {
    match prep {
        surf::agent::TurnPrep::Done(report) => session.flush_agent(&report.key).await,
        surf::agent::TurnPrep::Parked(park) => session.flush_agent(&park.key).await,
        surf::agent::TurnPrep::CorrectTypo { .. } => {
            // 错句已发。中途落库失败也要用手里的回执完成更正，随后再保存本轮状态。
            if let Err(error) = session.flush_agent(key).await {
                warn!("surf: 错字更正前落库失败，继续处理已发送的消息: {error}");
            }
            Ok(())
        }
        surf::agent::TurnPrep::NeedQuery { .. }
        | surf::agent::TurnPrep::NeedCompletion { .. }
        | surf::agent::TurnPrep::Deliver { .. }
        | surf::agent::TurnPrep::ExternalTool { .. } => {
            // Persist agentBusy so a crash mid-completion still restores cleanly (#118).
            session.flush_agent(key).await
        }
    }
}

// ---------------------------------------------------------------------------
// 电话回合
// ---------------------------------------------------------------------------

/// 电话回合只允许挂断。正文由 TurnMode::Call 直接交给语音端，不走 QQ 发送队列。
#[derive(Default)]
struct CallPort {
    bridge: Option<Arc<BridgeClient>>,
}

impl QqPort for CallPort {
    fn hangup_call<'a>(&'a mut self) -> qq_port::BoxFuture<'a, qq_port::DeliverResult> {
        let bridge = self.bridge.clone();
        Box::pin(async move {
            match bridge {
                Some(bridge) => match bridge.hangup().await {
                    Ok(()) => qq_port::DeliverResult::Sent { message_id: None },
                    Err(error) => qq_port::DeliverResult::Failed {
                        error: error.to_string(),
                    },
                },
                None => qq_port::DeliverResult::Unsupported,
            }
        })
    }

    fn query<'a>(
        &'a mut self,
        _query: surf::qq_port::QqQuery,
    ) -> surf::qq_port::BoxFuture<'a, surf::qq_port::QqAnswer> {
        // 电话里没有可以查询的 QQ 消息；工具看到 Missing 会按「没有」处理。
        Box::pin(async { surf::qq_port::QqAnswer::Missing })
    }
}

/// 电话回合的系统提示。放在消息最后，是模型读到的最后一段。
fn call_system_prompt(max_reply_chars: usize) -> String {
    // 电话里对方等不起长回复：配置上限再高也压到两句以内，否则就是
    // 她在讲、对方在听，一讲话就撞车。
    let budget = max_reply_chars.min(45);
    format!(
        "【电话模式】你正在和对方打 QQ 语音电话，对方刚说的话已经作为一条消息给了你。\n\
         这是打电话，不是聊天窗口：像平时说话一样直接开口，一次只说一两句，总共不超过 {budget} 个字。\n\
         不要连续输出多个段落、故事或清单；对方让你讲故事时，也只讲一小段就停下，等对方接话。\n\
         口语感：\n\
         - 可以偶尔用「嗯」「啊」「那个」这类语气词，但不要每句都加；\n\
         - 句尾用「呀」「啦」「嘛」比书面语更像说话；\n\
         - 一句话一个标点就够了，不要连用感叹号。\n\
         规则：\n\
         - 不要用括号写动作、神态或舞台说明；它们会被念出来。\n\
         - 不要发 QQ 消息、表情包或戳一戳；你的文字会被直接念给对方听。\n\
         - 要挂电话时调用 qq_call_hangup；不要回答“我挂不了”。\n\
         - 不要用列表、标题、Markdown 或引用格式。\n\
         - 对方的话来自语音识别，可能有错字或断句错误；按上下文理解，不要纠正对方的用词。\n\
         - 没听清就问一句「啊？你说什么」，不要假装听懂了。"
    )
}

/// 从会话状态里取「最近几条」聊天，供开场白提示词使用。
///
/// 只保留有文本的消息；空文本（表情包、撤回）跳过，避免让模型复述
/// 「我: [图片]」这种无意义内容。
fn greeting_context(conversation: &Val, name: &str, limit: usize) -> Vec<String> {
    let messages = conversation.get("recentMessages").as_array().unwrap_or(&[]);
    let mut lines = Vec::new();
    for message in messages {
        let text = message.get("plain").to_js_string();
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let speaker = if message.get("isSelf").as_bool().unwrap_or(false) {
            "我"
        } else {
            name
        };
        lines.push(format!("{speaker}: {text}"));
    }
    if lines.len() > limit {
        lines.drain(..lines.len() - limit);
    }
    lines
}

/// 接通后的上下文开场白。
///
/// 有近期聊天就生成一句自然的口语开场（「上次说的那家店去了吗」），没有就返回
/// `None`，由调用方回退到固定问候。只读会话里的最近几条消息，模型调用不占锁；
/// 超时很短——开场白不该让对方握着电话等。
pub(crate) async fn call_greeting(peer: i64, name: &str) -> Option<String> {
    const TIMEOUT: Duration = Duration::from_millis(1_500);
    const MAX_TOKENS: u32 = 120;
    const RECENT_LIMIT: usize = 10;

    let key = format!("private:{peer}");
    let recent = {
        let guard = session_slot().lock().await;
        let session = guard.as_ref()?;
        let conversation = session.host.conversations.get(&key)?;
        greeting_context(conversation, name, RECENT_LIMIT)
    };
    if recent.is_empty() {
        return None;
    }
    let recent = recent.join("\n");
    let messages = vec![
        kovi::serde_json::json!({
            "role": "system",
            "content": "你正在接一个 QQ 语音电话。根据你和对方的近期聊天，用一句自然的口语开场（不超过 25 个字），像真的接起电话：可以提起上次聊到的事，但不要复述聊天记录、不要用括号写动作、不要念出标点。"
        }),
        kovi::serde_json::json!({
            "role": "user",
            "content": format!("对方：{name}\n最近的聊天：\n{recent}")
        }),
    ];
    let payload = kovi::tokio::time::timeout(
        TIMEOUT,
        with_purpose(
            "qq_call_greeting",
            complete_chat_vision(messages, &[], Some(MAX_TOKENS)),
        ),
    )
    .await
    .ok()?;
    let text = payload.content.trim();
    if text.is_empty() {
        return None;
    }
    Some(text.to_owned())
}

/// 跑一轮电话对话：把识别文本当作一条私聊消息喂给 surf，收集她的回复文本。
///
/// 回合期间**不持有会话锁**去做模型请求（和 `drive_chain` 一样），否则一通电话
/// 会把群聊/私聊的入站全部堵住。
pub(crate) async fn run_call_turn(
    peer: i64,
    name: &str,
    utterance: &str,
    bridge: &Arc<BridgeClient>,
) -> Option<String> {
    drive_call_turn(
        peer,
        name,
        utterance,
        CallPort {
            bridge: Some(Arc::clone(bridge)),
        },
        GatewayCompleter::new(),
    )
    .await
}

async fn drive_call_turn(
    peer: i64,
    name: &str,
    utterance: &str,
    mut port: CallPort,
    mut completer: impl Completer,
) -> Option<String> {
    let config = crate::config::get();
    let call = config.qq_call();
    let key = format!("private:{peer}");
    let mut attempts = 0_u32;
    let slot = loop {
        if let Some(slot) = DriveSlot::acquire(&key) {
            break Some(slot);
        }
        attempts += 1;
        if attempts >= 15 {
            break None;
        }
        kovi::tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let Some(slot) = slot else {
        warn!(
            "[qq_call] {key} 电话回合跳过：同会话已有回合在跑（等待 {} ms）",
            attempts * 100
        );
        return None;
    };
    let timeout = Duration::from_secs(call.reply_timeout_secs().max(1));
    let started = Instant::now();
    let outcome = kovi::tokio::time::timeout(timeout, async {
        let mut prep = {
            let mut guard = session_slot().lock().await;
            let session = guard.as_mut()?;
            session.host.cfg.attach_inbound_images = false;
            let now = now_ms();
            // 不能直接新建空白会话：重启后这个私聊可能还没载入，空白状态一落库
            // 就把库里的历史盖掉（与 2026-11-06 早安那次同形）。库里没有才新建。
            if !session.ensure_conversation_loaded(&key, now).await {
                warn!("[qq_call] {key} 会话载入失败，跳过这一轮电话回合");
                return None;
            }
            let is_owner = session.host.cfg.owner_qq.trim() == peer.to_string();
            let (recent, unread) = surf::social::limits();
            if let Some(state) = session.host.conversations.get_mut(&key) {
                surf::social::append_message(
                    state,
                    name,
                    utterance,
                    utterance,
                    false,
                    is_owner,
                    "",
                    "",
                    &Val::obj(),
                    &peer.to_string(),
                    &[],
                    false,
                    "主人",
                    now,
                    recent,
                    unread,
                );
            }
            let prompt = call_system_prompt(call.max_reply_chars());
            let options = surf::agent::AgentOptions {
                // 电话回合只该说一句话；步数留够工具往返，但别让她在电话里跑长任务。
                max_steps: 12.0,
                mode: TurnMode::Call,
                ..surf::agent::AgentOptions::default()
            };
            let live =
                surf::agent::begin_run(&mut session.host, &key, &prompt, &mut port, now, options)
                    .await;
            let (host, memory) = session.host_and_memory();
            let prep = surf::agent::prep_turn(host, memory, &mut port, live, now).await;
            if let Err(error) = flush_prep_terminal(session, &key, &prep).await {
                warn!("[qq_call] 电话回合落库失败: {error}");
                return None;
            }
            prep
        };
        loop {
            match prep {
                surf::agent::TurnPrep::Done(report) => {
                    info!(
                        "[qq_call] {key} 电话回合完成 steps={} stopped={}",
                        report.steps,
                        report.stopped.clone().unwrap_or_else(|| "none".into())
                    );
                    return Some(report.text);
                }
                // CallPort 没有开启工具查询缓存，通话只允许挂断。
                surf::agent::TurnPrep::NeedQuery { .. }
                | surf::agent::TurnPrep::CorrectTypo { .. }
                | surf::agent::TurnPrep::Deliver { .. }
                | surf::agent::TurnPrep::ExternalTool { .. } => {
                    warn!("[qq_call] 电话回合意外请求 QQ 操作，停止本轮");
                    return None;
                }
                surf::agent::TurnPrep::Parked(park) => {
                    // 电话里没有「等消息」这回事：把挂起的回合结束掉，别让通话静默。
                    info!(
                        "[qq_call] {key} 电话回合进入等待（{}），按结束处理",
                        park.key
                    );
                    let mut guard = session_slot().lock().await;
                    if let Some(session) = guard.as_mut() {
                        if let Some(state) = session.host.conversations.get_mut(&key) {
                            state.set("agentBusy", Val::Bool(false));
                            state.set("pendingWait", Val::Null);
                        }
                        let _ = session.flush_agent(&key).await;
                    }
                    return None;
                }
                surf::agent::TurnPrep::NeedCompletion { request, live } => {
                    let completion = completer.complete(&request).await;
                    prep = {
                        let mut guard = session_slot().lock().await;
                        let session = guard.as_mut()?;
                        let now = now_ms();
                        let (host, memory) = session.host_and_memory();
                        let prep = surf::agent::absorb_completion(
                            host, memory, &mut port, *live, completion, now,
                        )
                        .await;
                        if let Err(error) = flush_prep_terminal(session, &key, &prep).await {
                            warn!("[qq_call] 电话回合落库失败: {error}");
                            return None;
                        }
                        prep
                    };
                }
            }
        }
    })
    .await;

    let _ = &slot;
    match outcome {
        Ok(Some(text)) => {
            let text = text.trim().to_owned();
            if text.is_empty() {
                None
            } else {
                info!(
                    "[qq_call] 电话回复 {} 字，耗时 {} ms",
                    text.chars().count(),
                    started.elapsed().as_millis()
                );
                Some(text)
            }
        }
        Ok(None) => None,
        Err(_) => {
            warn!(
                "[qq_call] {key} 电话回合超时（{} s），清理会话忙标记",
                timeout.as_secs()
            );
            let mut guard = session_slot().lock().await;
            if let Some(session) = guard.as_mut() {
                if let Some(state) = session.host.conversations.get_mut(&key) {
                    state.set("agentBusy", Val::Bool(false));
                    state.set("pendingWait", Val::Null);
                }
                let _ = session.flush_agent(&key).await;
            }
            None
        }
    }
}

fn waiters() -> &'static StdMutex<HashMap<String, Arc<Notify>>> {
    static WAITERS: OnceLock<StdMutex<HashMap<String, Arc<Notify>>>> = OnceLock::new();
    WAITERS.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn arm_waiter(key: &str) -> Arc<Notify> {
    let notify = Arc::new(Notify::new());
    if let Ok(mut map) = waiters().lock() {
        map.insert(key.to_string(), Arc::clone(&notify));
    }
    notify
}

fn notify_waiter(key: &str) {
    if let Ok(map) = waiters().lock()
        && let Some(notify) = map.get(key)
    {
        notify.notify_one();
    }
}

fn clear_waiter(key: &str) {
    if let Ok(mut map) = waiters().lock() {
        map.remove(key);
    }
}

/// Resolve the sender with `get_msg` when a quote carries only a message id.
async fn quote_is_self(bot: &RuntimeBot, segments: &Val, self_id: i64) -> bool {
    if quote_targets_self(segments, self_id) {
        return true;
    }
    let Some(id) = reply_message_id(segments) else {
        return false;
    };
    let Ok(id) = i32::try_from(id) else {
        return false;
    };
    match kovi::tokio::time::timeout(
        Duration::from_secs(ONEBOT_QUERY_TIMEOUT_SECS),
        bot.get_msg(id),
    )
    .await
    {
        Ok(Ok(response)) if response.status == "ok" => {
            quoted_sender_is_self(&Val::from_json(&response.data), self_id)
        }
        Ok(Ok(response)) => {
            info!("[surf] get_msg status={} message_id={id}", response.status);
            false
        }
        Ok(Err(error)) => {
            info!("[surf] get_msg retcode={} message_id={id}", error.retcode);
            false
        }
        Err(_) => {
            info!(
                "[surf] get_msg 超时 {}s，按“不是引用我”处理",
                ONEBOT_QUERY_TIMEOUT_SECS
            );
            false
        }
    }
}

/// `@` 目标解析成群名片/昵称的缓存：`(群号, QQ) -> (名字, 解析时刻)`。
/// 解析不到（不是好友/群成员查不到/超时）也缓存 60 秒，避免一条 @ 消息把入库卡住。
const AT_NAME_TTL: Duration = Duration::from_secs(600);
const AT_NAME_FALLBACK_TTL: Duration = Duration::from_secs(60);
const AT_LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);
/// 一条消息最多解析几个 @ 目标：群里 @ 一大串时不要逐个打 NapCat。
const AT_LOOKUPS_PER_MESSAGE: usize = 4;

type AtNameCache = StdMutex<HashMap<(i64, i64), (Option<String>, Instant)>>;

fn at_name_cache() -> &'static AtNameCache {
    static CACHE: OnceLock<AtNameCache> = OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(HashMap::new()))
}

async fn resolve_at_name(bot: &RuntimeBot, group_id: i64, qq: &str) -> Option<String> {
    let Ok(user_id) = qq.parse::<i64>() else {
        return None;
    };
    let now = Instant::now();
    if let Some((name, at)) = at_name_cache()
        .lock()
        .ok()
        .and_then(|cache| cache.get(&(group_id, user_id)).cloned())
    {
        let ttl = if name.is_some() {
            AT_NAME_TTL
        } else {
            AT_NAME_FALLBACK_TTL
        };
        if now.duration_since(at) < ttl {
            return name;
        }
    }
    let name = match kovi::tokio::time::timeout(
        AT_LOOKUP_TIMEOUT,
        bot.get_group_member_info(group_id, user_id, false),
    )
    .await
    {
        Ok(Ok(response)) if response.status == "ok" => member_display_name(&response.data),
        Ok(Ok(response)) => {
            info!(
                "[surf] get_group_member_info status={} {group_id}/{user_id}",
                response.status
            );
            None
        }
        Ok(Err(error)) => {
            info!(
                "[surf] get_group_member_info retcode={} {group_id}/{user_id}",
                error.retcode
            );
            None
        }
        Err(_) => {
            info!(
                "[surf] get_group_member_info 超时 {}s {group_id}/{user_id}",
                AT_LOOKUP_TIMEOUT.as_secs()
            );
            None
        }
    };
    if let Ok(mut cache) = at_name_cache().lock() {
        if cache.len() > 512 {
            cache.retain(|_, (_, at)| now.duration_since(*at) < AT_NAME_TTL);
        }
        cache.insert((group_id, user_id), (name.clone(), now));
    }
    name
}

fn member_display_name(data: &serde_json::Value) -> Option<String> {
    for key in ["card", "nickname"] {
        if let Some(name) = data
            .get(key)
            .and_then(|value| value.as_str())
            .and_then(crate::qq_render::usable_member_name)
        {
            return Some(name);
        }
    }
    None
}

/// 主人昵称的缓存。解析失败也短路，免得每条消息都去敲一次 NapCat（它不回
/// action 时 kovi 的调用没有超时）。
const OWNER_NAME_TTL: Duration = Duration::from_secs(6 * 60 * 60);
/// 第一次解析失败后多久重试；每连续失败一次翻倍，封顶 [`OWNER_NAME_MISS_MAX_TTL`]。
///
/// 2026-11-23：原先固定 60 秒重试一次。NapCat 对 `get_stranger_info` 的失败是
/// 确定性的（`retcode=1200 Cannot read properties of null (reading 'coreInfo')`），
/// 一分钟追一次唤不回来，却让 journal 一天多出两千多行 `[Warn] Api return error`
/// 加两行 `主人昵称：…`。失败就按指数退避，别把「取不到名字」当成每分钟要报的事。
const OWNER_NAME_MISS_TTL: Duration = Duration::from_secs(60);
/// 失败重试的上限：名字取不到只是提示词里少一个称呼，半小时后重试足够。
const OWNER_NAME_MISS_MAX_TTL: Duration = Duration::from_secs(30 * 60);

/// 一次解析的结果。`misses` 是连续失败次数：成功清零，用来算下次重试的间隔，
/// 也决定「还是没取到」要不要再写一行（只有第一次进 journal）。
#[derive(Clone, Debug)]
struct OwnerNameEntry {
    qq: String,
    name: Option<String>,
    at: Instant,
    misses: u32,
}

type OwnerNameCache = StdMutex<Option<OwnerNameEntry>>;

fn owner_name_cache() -> &'static OwnerNameCache {
    static CACHE: OnceLock<OwnerNameCache> = OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(None))
}

/// 连续失败 `misses` 次之后，隔多久再试一次。
fn owner_name_retry_after(misses: u32) -> Duration {
    // 60s → 2min → 4min → 8min → 16min → 30min（封顶）
    let factor = 1_u32 << misses.min(5);
    OWNER_NAME_MISS_TTL
        .saturating_mul(factor)
        .min(OWNER_NAME_MISS_MAX_TTL)
}

/// 取主人（`kovi.conf.toml` 的 `main_admin`）在 QQ 上的名字，让她知道
/// 「主人」具体是谁。群聊里用群名片，私聊用昵称；两个都拿不到就返回 `None`，
/// 提示词退回只报 QQ 号的老样子。
async fn owner_display_name(
    bot: &RuntimeBot,
    owner_qq: &str,
    group_id: Option<i64>,
) -> Option<String> {
    let owner_qq = owner_qq.trim();
    let Ok(user_id) = owner_qq.parse::<i64>() else {
        return None;
    };
    let now = Instant::now();
    let mut previous_misses = 0;
    if let Ok(cache) = owner_name_cache().lock()
        && let Some(entry) = cache.as_ref()
        && entry.qq == owner_qq
    {
        let ttl = if entry.name.is_some() {
            OWNER_NAME_TTL
        } else {
            owner_name_retry_after(entry.misses)
        };
        if now.duration_since(entry.at) < ttl {
            return entry.name.clone();
        }
        previous_misses = entry.misses;
    }
    // 每次尝试失败时的读数。攒起来，整次尝试只在最后打一行——原来每个失败
    // 分支各打一行 info，加上 OneBot 自己那条 warn，一次失败要写三行。
    let mut missed_because = String::new();
    let mut name = None;
    if let Some(group_id) = group_id {
        name = match kovi::tokio::time::timeout(
            AT_LOOKUP_TIMEOUT,
            bot.get_group_member_info(group_id, user_id, false),
        )
        .await
        {
            Ok(Ok(response)) if response.status == "ok" => member_display_name(&response.data),
            Ok(Ok(response)) => {
                missed_because = format!(
                    "get_group_member_info status={} {group_id}/{user_id}",
                    response.status
                );
                None
            }
            Ok(Err(error)) => {
                missed_because = format!(
                    "get_group_member_info retcode={} {group_id}/{user_id}",
                    error.retcode
                );
                None
            }
            Err(_) => {
                missed_because = format!(
                    "get_group_member_info 超时 {}s {group_id}/{user_id}",
                    AT_LOOKUP_TIMEOUT.as_secs()
                );
                None
            }
        };
    }
    if name.is_none() {
        name = match kovi::tokio::time::timeout(
            AT_LOOKUP_TIMEOUT,
            bot.get_stranger_info(user_id, false),
        )
        .await
        {
            Ok(Ok(response)) if response.status == "ok" => member_display_name(&response.data),
            Ok(Ok(response)) => {
                missed_because = format!("get_stranger_info status={} {user_id}", response.status);
                None
            }
            Ok(Err(error)) => {
                missed_because = format!("get_stranger_info retcode={} {user_id}", error.retcode);
                None
            }
            Err(_) => {
                missed_because = format!(
                    "get_stranger_info 超时 {}s {user_id}",
                    AT_LOOKUP_TIMEOUT.as_secs()
                );
                None
            }
        };
    }
    let misses = if name.is_some() {
        0
    } else {
        previous_misses.saturating_add(1)
    };
    let retry_in = owner_name_retry_after(misses);
    if let Ok(mut cache) = owner_name_cache().lock() {
        *cache = Some(OwnerNameEntry {
            qq: owner_qq.to_string(),
            name: name.clone(),
            at: now,
            misses,
        });
    }
    // 成功也要留一行读数：她认不认得出主人，第一件要查的就是「名字取到没有」。
    // 失败只在第一次进 journal，之后按退避静默重试，免得同一条确定性失败
    // 一天写两千行。
    match name.as_deref() {
        Some(name) => info!("[surf] 主人昵称：解析到「{name}」（QQ {owner_qq}）"),
        None if previous_misses == 0 => info!(
            "[surf] 主人昵称：没取到（QQ {owner_qq}，{missed_because}），{} 秒后再试；提示词只报 QQ 号",
            retry_in.as_secs()
        ),
        None => debug!(
            "[surf] 主人昵称：还是没取到（QQ {owner_qq}，{missed_because}，第 {misses} 次），{} 秒后再试",
            retry_in.as_secs()
        ),
    }
    name
}

/// 把主人身份写进会话配置：QQ（用于「谁是管理员」）+ 名字（用于「主人叫什么」）。
/// 名字优先用主人自己那条消息里的显示名——群里看到的就是它，比再查一次 OneBot 准。
fn apply_owner_identity(
    cfg: &mut surf::inbound::HostCfg,
    owner_qq: Option<&str>,
    observed_name: Option<&str>,
    fetched_name: Option<String>,
) {
    let Some(owner) = owner_qq else {
        return;
    };
    if cfg.owner_qq.is_empty() {
        cfg.owner_qq = owner.to_string();
    }
    if cfg.admin.get("qq").to_string_or_empty().is_empty() {
        cfg.admin = Val::obj().with("qq", owner).with("gentle", true);
    }
    let observed = observed_name.and_then(crate::qq_render::usable_member_name);
    let name = match observed {
        Some(name) => Some(name),
        // 已经知道名字时不要拿查询结果覆盖：群里取到的是群名片、查询多半是昵称，
        // 每来一条群友消息就翻回去，提示词里的名字会来回跳。
        None if cfg.admin.get("displayName").to_string_or_empty().is_empty() => fetched_name,
        None => None,
    };
    if let Some(name) = name {
        cfg.admin.set("displayName", Val::str(name));
    }
}

/// 把一条入站消息渲染成人看 QQ 的样子：`@芸汐 德国或者瑞士现在几点了？`。
/// 私聊没有群成员概念，只渲染媒体标记。
async fn rendered_incoming(bot: &RuntimeBot, segs: &Val, group_id: Option<i64>) -> String {
    let mut names = HashMap::new();
    if let Some(group_id) = group_id {
        for qq in at_targets(segs).into_iter().take(AT_LOOKUPS_PER_MESSAGE) {
            if let Some(name) = resolve_at_name(bot, group_id, &qq).await {
                names.insert(qq, name);
            }
        }
    }
    render_segments(segs, &names)
}

/// 群聊事件。引用段里如果带了自己的 QQ 号就当成在叫自己；只有 message id 时
/// 走现有 `RuntimeBot::get_msg`。
pub(crate) async fn on_group_message(
    bot: &std::sync::Arc<RuntimeBot>,
    event: &kovi::event::GroupMsgEvent,
) {
    // 群名片偶尔是 QQ 存坏的结构（`{"msg":"<U+2067> {"`）；拿它当昵称会让 sender、
    // 记忆、@ 渲染全部变成乱码，所以先过一遍可用性判据，坏值退回昵称。
    let display_name = event
        .sender
        .card
        .as_deref()
        .and_then(crate::qq_render::usable_member_name)
        .or_else(|| {
            event
                .sender
                .nickname
                .as_deref()
                .and_then(crate::qq_render::usable_member_name)
        })
        .unwrap_or_else(|| event.user_id.to_string());
    let msg = InboundMessage {
        kind: Kind::Group,
        conversation_id: event.group_id,
        user_id: event.user_id,
        self_id: event.self_id,
        message_id: i64::from(event.message_id),
        display_name,
        plain: event.borrow_text().unwrap_or_default().to_string(),
        segments: segments(&event.message),
        is_owner: crate::model::utils::is_bot_admin(bot, event.user_id),
        quote_target_is_self: false,
        sender_blocked: false,
    };
    dispatch(bot, msg).await;
}

/// 私聊事件。
pub(crate) async fn on_private_message(
    bot: &std::sync::Arc<RuntimeBot>,
    event: &kovi::event::PrivateMsgEvent,
) {
    let msg = InboundMessage {
        kind: Kind::Private,
        conversation_id: event.user_id,
        user_id: event.user_id,
        self_id: event.self_id,
        message_id: i64::from(event.message_id),
        display_name: event
            .sender
            .nickname
            .as_deref()
            .and_then(crate::qq_render::usable_member_name)
            .unwrap_or_else(|| event.user_id.to_string()),
        plain: event.borrow_text().unwrap_or_default().to_string(),
        segments: segments(&event.message),
        is_owner: crate::model::utils::is_bot_admin(bot, event.user_id),
        quote_target_is_self: false,
        sender_blocked: false,
    };
    dispatch(bot, msg).await;
}

/// 60s background passes. The task is started with the other plugin loops.
/// Stage `off` returns before the session lock and never sends.
pub(crate) fn spawn_background(bot: Arc<RuntimeBot>) {
    // 工具路径发出去的二维码由这个小循环接手轮询；它只读内存状态，很便宜。
    spawn_spark_login_watch(Arc::clone(&bot));
    kovi::tokio::spawn(async move {
        kovi::tokio::time::sleep(Duration::from_secs(8)).await;
        loop {
            if surf_tick_open() {
                background_once(Arc::clone(&bot)).await;
            }
            kovi::tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });
}

/// 入站路径上的 OneBot 查询超时。拿不到答案时降级，不要卡住整条消息。
const ONEBOT_QUERY_TIMEOUT_SECS: u64 = 3;

const WORKSHOP_JOB_SOCKET: &str = "/home/ubuntu/kovi-bot/runtime/workshop.sock";
const WORKSHOP_WATCH_DIR: &str = "/home/ubuntu/kovi-bot/runtime/workshop-watch";

/// 回合结束后仍盯着 workshop 后台任务；完成/失败时用她自己的对话回合
/// 主动给主人发消息。文件由 surf 的 workshop 工具登记，进程重启后还在。
pub(crate) fn spawn_workshop_watch(bot: Arc<RuntimeBot>) {
    kovi::tokio::spawn(async move {
        kovi::tokio::time::sleep(Duration::from_secs(8)).await;
        loop {
            if surf_tick_open() && ensure_session(&bot).await {
                workshop_watch_once().await;
            }
            kovi::tokio::time::sleep(Duration::from_secs(10)).await;
        }
    });
}

fn workshop_job_status(job_id: &str) -> Option<serde_json::Value> {
    let mut stream = UnixStream::connect(WORKSHOP_JOB_SOCKET).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let payload = serde_json::json!({"op": "job", "jobId": job_id});
    let mut line = serde_json::to_string(&payload).ok()?;
    line.push('\n');
    stream.write_all(line.as_bytes()).ok()?;
    let mut response = String::new();
    BufReader::new(stream).read_line(&mut response).ok()?;
    let value: serde_json::Value = serde_json::from_str(&response).ok()?;
    if value.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
        return None;
    }
    Some(value)
}

async fn workshop_watch_once() {
    let Ok(entries) = std::fs::read_dir(WORKSHOP_WATCH_DIR) else {
        return;
    };
    let mut paths: Vec<std::path::PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
        .collect();
    paths.sort();
    for path in paths.into_iter().take(8) {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(record) = serde_json::from_str::<serde_json::Value>(&text) else {
            let _ = std::fs::rename(&path, path.with_extension("bad"));
            continue;
        };
        let key = record
            .get("key")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        let job_id = record
            .get("jobId")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        let kind = record
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("job");
        if !key.starts_with("private:") || job_id.is_empty() {
            let _ = std::fs::rename(&path, path.with_extension("bad"));
            continue;
        }
        let busy = {
            let slot = session_slot().lock().await;
            slot.as_ref()
                .and_then(|session| session.host.conversations.get(&key))
                .is_some_and(|st| {
                    st.get("agentBusy").is_true() || st.get("pendingWait").is_object()
                })
        };
        if busy {
            continue;
        }
        let loaded = {
            let mut slot = session_slot().lock().await;
            match slot.as_mut() {
                Some(session) => session.ensure_conversation(&key, now_ms()).await,
                None => false,
            }
        };
        if !loaded {
            warn!("[workshop-watch] {key} 会话尚未落库，跳过");
            continue;
        }
        let Some(status) = workshop_job_status(&job_id) else {
            continue;
        };
        let state = status
            .get("status")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown");
        if state == "running" || state == "started" {
            continue;
        }
        // 通知不再直接叫醒她：落一条 `kind=watch` 的 plan，让 60s tick 统一唤醒。
        // 这样它和其它安排共用同一个回执、预算与可见性（`plans list`）。
        let queued = {
            let mut slot = session_slot().lock().await;
            match slot.as_mut() {
                Some(session) => {
                    session.host.plans.push(surf::plan::build_watch(
                        &key,
                        &job_id,
                        kind,
                        state,
                        now_ms(),
                    ));
                    session.host.plans_dirty = true;
                    match session.save_background().await {
                        Ok(()) => true,
                        Err(error) => {
                            warn!("[workshop-watch] 通知落库失败: {error}");
                            false
                        }
                    }
                }
                None => false,
            }
        };
        if queued {
            info!("[workshop-watch] job {job_id} {state}; queued plan for {key}");
            let _ = std::fs::rename(&path, path.with_extension("notified"));
        } else {
            warn!("[workshop-watch] job {job_id} 通知没排上，稍后重试");
        }
    }
}

/// 启动、首条入站和后台共用。全部状态恢复成功后才发布会话。
pub(crate) async fn initialize_session(pool: sqlx_postgres::PgPool) -> anyhow::Result<()> {
    let mut slot = session_slot().lock().await;
    if slot.is_none() {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |elapsed| elapsed.as_nanos() as u64);
        let mut session =
            Session::open(pool, RolePack::yunxi(), Box::new(SplitMix64::new(seed))).await?;
        // 真实 QQ 的节奏只在初始化时设置。模型请求期间会释放锁，不能按回合改共享开关。
        session.host.cfg.instant_outbound = false;
        let runtime = surf::pg::spark::load(session.pool()).await?;
        session.save_plans().await?;
        surf::spark::replace_runtime(runtime);
        *slot = Some(session);
    }
    Ok(())
}

async fn ensure_session(bot: &Arc<RuntimeBot>) -> bool {
    let Some(pool) = crate::yunxi::database::pool() else {
        return false;
    };
    let owner_qq = bot.get_main_admin().ok().map(|id| id.to_string());
    // 后台循环没有入站消息可取群名片，只能查 OneBot；查不到就沿用已经写进
    // 会话配置的名字（`apply_owner_identity` 只在拿到名字时才覆盖）。
    let owner_name = match owner_qq.as_deref() {
        Some(owner) => owner_display_name(bot, owner, None).await,
        None => None,
    };
    if let Err(error) = initialize_session(pool).await {
        warn!("surf: 后台循环打不开 Postgres 会话: {error}");
        return false;
    }
    let mut slot = session_slot().lock().await;
    let session = slot.as_mut().expect("session");
    apply_rollout(&mut session.host);
    session.host.cfg.deliver_outbound = true;
    session.host.cfg.background = surf_tick_open();
    apply_owner_identity(&mut session.host.cfg, owner_qq.as_deref(), None, owner_name);
    true
}

async fn sync_config_stamps(session: &surf::pg::session::Session) {
    let mut disk = surf::config_stamps::StampBook::default();
    disk.capture(
        surf::config_stamps::MAIN_CONFIG,
        &crate::config::main_config_path(),
    );
    disk.capture(
        surf::config_stamps::OVERRIDE_CONFIG,
        &crate::config::override_file_path(),
    );
    let adopted = surf::config_stamps::adopted_book();
    match session.reconcile_config_stamps(&adopted, &disk).await {
        Ok(surf::config_stamps::Reconcile::FileEdited { stale }) => {
            warn!(
                "surf: 配置文件在本进程读入之后被改过（{}）。内存里的保存会被拒绝，直到重新加载",
                stale.join(", ")
            );
        }
        Ok(
            surf::config_stamps::Reconcile::PersistDisk | surf::config_stamps::Reconcile::InSync,
        ) => {}
        Err(error) => warn!("surf: 配置戳落库失败: {error}"),
    }
}

/// 供应商告警的去重状态：`(已通知的故障段号, 已通知时的真·恢复次数)`。
///
/// 两个字段都要：只看段号会让 reload（`reset_state` 把 streak 清零、`outage()`
/// 变回 `None`）被误当成"已恢复"；只看恢复次数则无法区分"同一段里的第二次 tick"。
static ALERTED_OUTAGE: StdMutex<(Option<u64>, u64)> = StdMutex::new((None, 0));

/// 供应商可用性变化时私聊主人一次（不可用一次、恢复一次，同一段不重复）。
///
/// 为什么必须主动推送：2026-09-23 与 2026-11-26 两次模型账户余额耗尽，日志里都有
/// `[ERROR] 模型供应商连续 3 次拒绝`、管理面板也一直报 `available: false`，
/// 但两次都是隔了一两天才被发现的——没人盯日志，也没人刷面板。故障通知只有落到
/// 会看的地方（主人私聊）才算数，多打一行日志只会多淹一行。
///
/// 去重靠 [`crate::host::llm::health`] 的故障段号，不靠时间：熔断冷却会抖动，
/// 时间口径会在同一个故障里重复发消息。
async fn notify_provider_outage(bot: &RuntimeBot) {
    let outage = crate::host::llm::health::outage();
    // 进入新的一段故障时，先试着换到一套体检能过的档案（判定与写配置都在
    // `host::llm::failover` 里）。切换会触发 config::install → health::reset_state，
    // 所以必须**先**把这一段的快照读下来：消息里说的是"切换之前那套为什么坏了"。
    let outcome = if outage.is_some() {
        crate::host::llm::failover::attempt().await
    } else {
        crate::host::llm::failover::Outcome::NotNeeded
    };
    // 恢复只能由「真的成功过一次」推进，不能由「当前看起来可用」推断：
    // config reload 会把 streak 清零，那一刻 outage() 也是 None，但它不是恢复。
    let recovered = crate::host::llm::health::recovered_seq();
    let message = {
        let mut alerted = ALERTED_OUTAGE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (alerted_segment, alerted_recovered) = *alerted;
        match (&outage, alerted_segment) {
            // 同一段里已经通知过，且之后没有真恢复：静默。
            //
            // 唯一的例外是"切换发生在告警之后"（上一次心跳读档案失败，这一次才切成功）：
            // 按段去重会把这次切换咽掉，而换模型不能静默发生。
            (Some(outage), Some(segment))
                if segment == outage.segment && recovered == alerted_recovered =>
            {
                match crate::host::llm::failover::switch_notice(&outcome) {
                    Some(notice) => notice,
                    None => return,
                }
            }
            (Some(outage), _) => {
                *alerted = (Some(outage.segment), recovered);
                crate::host::llm::failover::outage_message(outage, &outcome)
            }
            // 上次报过不可用，且此后真的成功过一次：这才叫恢复。
            (None, Some(_)) if recovered > alerted_recovered => {
                *alerted = (None, recovered);
                "【模型恢复】外部对话模型已恢复：一次成功的调用已经接上，之前被挡下的回合会陆续重跑。"
                    .to_owned()
            }
            // 其余一律静默：包括「本来就没坏」与「reload 把状态清零」。
            _ => return,
        }
    };
    // 取主人 QQ 可能是一条网络查询，只有真要发消息时才查。
    let Ok(admin) = bot.get_main_admin() else {
        warn!("[health] 告警没能发出：取不到主人 QQ");
        return;
    };
    match crate::surf_agent::raw_api(
        bot,
        "send_private_msg",
        kovi::serde_json::json!({ "user_id": admin, "message": message }),
    )
    .await
    {
        Ok(_) => warn!("[health] 已私聊主人：{message}"),
        Err(error) => warn!("[health] 告警私聊发送失败: {error}"),
    }
}

async fn background_once(bot: Arc<RuntimeBot>) {
    if !surf_tick_open() {
        return;
    }
    // 模型不可用的通知排在最前面：它不该依赖会话/PG 是否开得起来——恰恰是这类
    // 全链路故障时，人最需要先收到消息。
    notify_provider_outage(&bot).await;
    if !ensure_session(&bot).await {
        return;
    }
    {
        let slot = session_slot().lock().await;
        if let Some(session) = slot.as_ref() {
            sync_config_stamps(session).await;
        }
    }
    if session_self_id().await.is_empty()
        && let Ok(info) =
            crate::surf_agent::raw_api(&bot, "get_login_info", serde_json::json!({})).await
        && let Some(id) = json_user_id(&info)
    {
        let mut slot = session_slot().lock().await;
        if let Some(session) = slot.as_mut()
            && session.host.cfg.self_user_id.is_empty()
        {
            session.host.cfg.self_user_id = id;
        }
    }
    // 后台回合会写会话状态；重启后 host 里的会话表是空的，先按 key 从
    // Postgres 载入（或确认真的不存在），否则空白状态会在 flush 时覆盖历史。
    {
        let mut slot = session_slot().lock().await;
        if let Some(session) = slot.as_mut() {
            session.hydrate_background_conversations(now_ms()).await;
        }
    }
    let purpose = {
        let mut slot = session_slot().lock().await;
        let Some(session) = slot.as_mut() else {
            return;
        };
        session.host.cfg.background = true;
        let now = now_ms();
        let records = session.memory_records(now);
        let scan = loops::scan_purpose(&mut session.host, &records, now, None);
        let delivery = match scan {
            loops::PurposeScan::Deliver { key, prompt } => Some((key, prompt)),
            loops::PurposeScan::Off | loops::PurposeScan::Skip { .. } => None,
        };
        if let Some((key, _)) = &delivery {
            let key = key.clone();
            if let Err(error) = session.flush_conversation(&key).await {
                warn!("surf: 目的会话落库失败: {error}");
            }
        }
        if let Err(error) = session.save_background().await {
            warn!("surf: 目的状态落库失败: {error}");
        }
        delivery
    };
    if let Some((key, prompt)) = purpose {
        let settle_key = key.clone();
        let turn = DriveTurn {
            key,
            prompt,
            mode: TurnMode::Background,
        };
        let report = drive_chain(Arc::clone(&bot), turn, None).await;
        let mut slot = session_slot().lock().await;
        if let Some(session) = slot.as_mut() {
            let end = match report {
                Some(report) if report.stopped.is_none() => {
                    PurposeEnd::Completed { text: report.text }
                }
                Some(report) => PurposeEnd::Failed { text: report.text },
                None => PurposeEnd::DeliveryFailed,
            };
            loops::settle_purpose(&mut session.host, now_ms(), end);
            // `settle_purpose` 会在这条会话上记「未回应计数」；回合本身的
            // flush 已经发生在落账之前，这里补一次。
            if let Err(error) = session.flush_conversation(&settle_key).await {
                warn!("surf: 目的会话落库失败: {error}");
            }
            if let Err(error) = session.save_background().await {
                warn!("surf: 目的回执落库失败: {error}");
            }
        }
    }
    for _ in 0..32 {
        let effect = {
            let mut slot = session_slot().lock().await;
            let Some(session) = slot.as_mut() else {
                break;
            };
            session.host.cfg.background = true;
            let mut port = KoviPort::new(Arc::clone(&bot));
            let effect = loops::fire_due_reminder(&mut session.host, &mut port, now_ms()).await;
            if effect.is_some()
                && let Err(error) = session.save_background().await
            {
                warn!("surf: 提醒回执落库失败: {error}");
            }
            effect
        };
        match effect {
            None | Some(ReminderEffect::LeftPending { .. }) => break,
            Some(ReminderEffect::Fired { .. } | ReminderEffect::Cancelled { .. }) => {}
        }
    }
    // 上一进程可能已经收到了完成回执。只补验证，绝不再启动一次执行回合。
    notify_interrupted_plans(&bot).await;
    let pending = {
        let slot = session_slot().lock().await;
        slot.as_ref()
            .and_then(|s| pending_verification(&s.host.plans))
    };
    if let Some((id, run)) = pending {
        finish_plan_turn(&id, run).await;
    }
    // —— 她自己排的事（`surf_plans`）：到点标记 running、放锁叫醒、回来落账。
    // 验证命令在她的 Ubuntu 上跑（workshopd），所以那一步也在锁外。
    let plan_wake = {
        let mut slot = session_slot().lock().await;
        let Some(session) = slot.as_mut() else {
            return;
        };
        session.host.cfg.background = true;
        let now = now_ms();
        let limits = session.host.cfg.plan_limits;
        match surf::plan::next_task(&session.host.plans, now, &limits) {
            None => None,
            Some(index) => {
                let key = session.host.plans[index].get("key").to_string_or_empty();
                let token = session
                    .host
                    .conversations
                    .get(&key)
                    .map(|st| st.get("agentToken").to_string_or_empty())
                    .unwrap_or_default();
                if token.trim().is_empty() {
                    // 会话还没从库里载入：这条留着下一拍再叫，别新建空白状态。
                    None
                } else {
                    let run = surf::plan::mark_running(&mut session.host.plans[index], now);
                    session.host.plans_dirty = true;
                    let plan_id = session.host.plans[index].get("id").to_string_or_empty();
                    let prompt = surf::plan::wake_prompt(&session.host.plans[index], &token);
                    match session.save_plans().await {
                        Ok(()) => Some((key, plan_id, prompt, run)),
                        Err(error) => {
                            warn!("surf: 安排未能持久化，暂不执行: {error}");
                            surf::plan::settle_not_started(&mut session.host.plans[index], now);
                            session.host.plans_dirty = true;
                            None
                        }
                    }
                }
            }
        }
    };
    if let Some((key, plan_id, prompt, run)) = plan_wake {
        info!("[plans] waking {key} for {plan_id}");
        let plan_key = key.clone();
        let started_at = now_ms();
        let turn = DriveTurn {
            key,
            prompt,
            mode: TurnMode::Plan(run),
        };
        // `drive_chain` 拿不到回合（会话正忙 / tick 关掉）时返回 None 且不会
        // 回执；用 started 区分「没叫醒」和「叫醒了但没做完」——前者不该算
        // 她一次失败，否则主人在聊天时会把安排白白耗成 blocked。
        let (started_tx, started_rx) = kovi::tokio::sync::oneshot::channel();
        let _ = drive_chain(Arc::clone(&bot), turn, Some(started_tx)).await;
        let started = started_rx.await.unwrap_or(false);
        if started {
            finish_plan_turn(&plan_id, run).await;
            // 自查回合不该再向主人汇报；万一模型还是发了，也算一次主动私聊，
            // 走同一条退避。
            {
                let mut slot = session_slot().lock().await;
                if let Some(session) = slot.as_mut()
                    && loops::note_outreach_after_turn(
                        &mut session.host,
                        &plan_key,
                        started_at,
                        now_ms(),
                    )
                    && let Err(error) = session.flush_conversation(&plan_key).await
                {
                    warn!("surf: 安排会话落库失败: {error}");
                }
            }
        } else {
            let mut slot = session_slot().lock().await;
            if let Some(session) = slot.as_mut()
                && let Some(index) = surf::plan::find(&session.host.plans, &plan_id)
                && surf::plan::status_of(&session.host.plans[index]) == surf::plan::STATUS_RUNNING
                && surf::plan::run_id(&session.host.plans[index]) == Some(run)
            {
                surf::plan::settle_not_started(&mut session.host.plans[index], now_ms());
                session.host.plans_dirty = true;
                if let Err(error) = session.save_plans().await {
                    warn!("surf: 安排退回落库失败: {error}");
                }
            }
        }
    }
    let maintenance = {
        let mut slot = session_slot().lock().await;
        let Some(session) = slot.as_mut() else { return };
        session.host.cfg.background = true;
        let _ = loops::slang_pass(&mut session.host, &[], now_ms());
        if let Err(error) = session.save_background().await {
            warn!("surf: 后台状态落库失败: {error}");
        }
        match session.start_memory_maintenance(now_ms()).await {
            Ok(job) => job,
            Err(error) => {
                warn!("surf: 记忆卡维护准备失败: {error}");
                None
            }
        }
    };
    // 大卡片的评分和归档不能占着 Tokio worker 或会话锁。仍由单个后台循环
    // 等待这轮完成，避免叠加多份昂贵计算。
    if let Some(job) = maintenance {
        match job.await {
            Ok(result) if surf_tick_open() => {
                let mut slot = session_slot().lock().await;
                if let Some(session) = slot.as_mut() {
                    match session.finish_memory_maintenance(result).await {
                        Ok(true) => {}
                        Ok(false) => debug!("surf: 记忆卡已更新，下一轮重新维护"),
                        Err(error) => warn!("surf: 记忆卡维护落库失败: {error}"),
                    }
                }
            }
            Ok(_) => return,
            Err(error) => warn!("surf: 记忆卡维护线程失败: {error}"),
        }
    }
    // 深记忆蒸馏：先在锁内挑窗口，再放锁调模型，最后回锁写库。模型调用绝不
    // 占着 session 锁，否则一个慢请求会把整个群的入站都堵住。
    //
    // 供应商已判定不可用（终态拒绝 / 熔断中）时干脆不挑：这些窗口每一个都注定
    // 被闸挡下，挑了只是把同样的失败再算一遍——2026-11-26 余额耗尽那次，每小时
    // 88 轮"蒸馏"全是这么刷出来的，而且每一轮还会打三条"模型没调工具"的假警告。
    // 恢复后 distill_due 会把积压的窗口照常挑出来，一条都不会漏。
    let windows = if crate::host::llm::health::outage().is_some() {
        Vec::new()
    } else {
        let mut slot = session_slot().lock().await;
        slot.as_mut()
            .map(|session| {
                session.host.cfg.background = true;
                session.distill_due(now_ms())
            })
            .unwrap_or_default()
    };
    for window in windows {
        let Some(extracted) = crate::surf_memory::extract(&window).await else {
            continue;
        };
        let mut slot = session_slot().lock().await;
        let Some(session) = slot.as_mut() else {
            continue;
        };
        if let Some(usage) = extracted.usage {
            let at = now_ms();
            let buckets = surf::pricing::UsageBuckets::from_provider(
                usage.prompt_tokens,
                usage.completion_tokens,
                usage.cached_tokens,
            );
            let (cny, _) = surf::pricing::price_usage(buckets, &extracted.model, at);
            session.host.cfg.charge_daily_cost(at, cny);
            session.host.ledger_seq += 1.0;
            let line = Val::obj()
                .with("seq", session.host.ledger_seq)
                .with("t", at)
                .with("key", window.scope_key.as_str())
                .with("model", extracted.model.as_str())
                .with(
                    "b",
                    Val::obj()
                        .with("input", usage.prompt_tokens)
                        .with("output", usage.completion_tokens),
                )
                .with("cny", cny)
                .with("kind", "memory_distill");
            if let Err(error) = session.note_ledger(line).await {
                warn!("surf: 深记忆用量落账失败: {error}");
            }
        }
        if let Err(error) = session
            .apply_distill(&window, &extracted.validated, now_ms())
            .await
        {
            warn!("surf: 深记忆写库失败（{}）: {error}", window.scope_key);
            continue;
        }
        if let Err(error) = session.save_background().await {
            warn!("surf: 深记忆后台状态落库失败: {error}");
        }
    }
    let jobs = {
        let mut slot = session_slot().lock().await;
        match slot.as_mut() {
            Some(session) => {
                session.host.cfg.background = true;
                loops::plan_history(&mut session.host, now_ms())
            }
            None => Vec::new(),
        }
    };
    let mut wake_wait: Option<f64> = None;
    for job in jobs {
        let mut port = KoviPort::new(Arc::clone(&bot));
        let answer = match job.kind.as_str() {
            "group" => {
                port.query(qq_port::QqQuery::GroupHistory {
                    group_id: job.id,
                    count: job.limit,
                })
                .await
            }
            "private" => {
                port.query(qq_port::QqQuery::FriendHistory {
                    user_id: job.id,
                    count: job.limit,
                })
                .await
            }
            _ => qq_port::QqAnswer::Missing,
        };
        let qq_port::QqAnswer::Json(data) = answer else {
            continue;
        };
        let raw = Val::from_json(&data);
        let mut slot = session_slot().lock().await;
        let Some(session) = slot.as_mut() else {
            break;
        };
        let self_ids = surf::history::self_message_ids(
            &raw,
            &session.host.cfg.self_user_id,
            &session.host.cfg.owner_qq,
        );
        let bot_sent = match session.bot_sent_message_ids(&self_ids).await {
            Ok(ids) => ids,
            Err(error) => {
                warn!("surf: 读取发件账本失败，self 历史按未验证处理: {error}");
                std::collections::HashSet::new()
            }
        };
        let applied = loops::apply_history(
            &mut session.host,
            &job.key,
            &raw,
            job.watermark,
            now_ms(),
            &bot_sent,
        );
        if let Some(wait) = applied.batch_wait_ms {
            wake_wait = Some(wake_wait.map_or(wait, |current| current.max(wait)));
        }
        if let Err(error) = session.flush_conversation(&job.key).await {
            warn!("surf: 补历史落库失败: {error}");
        }
    }
    if let Some(wait) = wake_wait {
        spawn_due_wakes(Arc::clone(&bot), wait);
    }
    let greeting = {
        let mut slot = session_slot().lock().await;
        slot.as_mut().and_then(|session| {
            session.host.cfg.background = true;
            loops::plan_greeting(&mut session.host, now_ms())
        })
    };
    drive_idle_wakes(Arc::clone(&bot)).await;
    if let Some(greeting) = greeting {
        let greeting_key = greeting.key.clone();
        let started_at = now_ms();
        let turn = DriveTurn {
            key: greeting.key,
            prompt: greeting.prompt,
            mode: TurnMode::Background,
        };
        let report = drive_chain(Arc::clone(&bot), turn, None).await;
        let mut slot = session_slot().lock().await;
        if let Some(session) = slot.as_mut() {
            if report.is_some() {
                loops::note_greeting_sent(&mut session.host, now_ms());
                if loops::note_outreach_after_turn(
                    &mut session.host,
                    &greeting_key,
                    started_at,
                    now_ms(),
                ) && let Err(error) = session.flush_conversation(&greeting_key).await
                {
                    warn!("surf: 问候会话落库失败: {error}");
                }
            } else {
                loops::note_greeting_retry(&mut session.host);
            }
            if let Err(error) = session.save_background().await {
                warn!("surf: 问候状态落库失败: {error}");
            }
        }
    }
    // 续火花整轮可能跑几分钟（浏览器开关标签页）；spawn 出去，别把
    // 目的扫描、提醒、问候都堵在后面。内部有 running 闸门，不会并发跑。
    kovi::tokio::spawn(maybe_run_spark(Arc::clone(&bot)));
    // 问候回合也是 `chain=false`：它结束时只把忙碌期间的消息翻译成
    // `pendingWakeReason`，不会自己继续跑。这里再 pump 一次，把这些唤醒交给
    // 同一条 agent 链路，而不是等下一次 60 秒 tick。
    drive_idle_wakes(Arc::clone(&bot)).await;
}

/// 这一轮续火花的结果。
enum SparkRound {
    /// sidecar 的登录态失效，需要主人重新扫码。
    LoginExpired,
    /// 没有可发送的目标（配置为空，或所有目标都没找到会话）。
    NothingToSend,
    /// 真的发出去了（含「今天已发」被 sidecar 跳过的）。
    Sent(surf::spark::SparkSendReport),
    /// 状态查询或发送失败。
    Failed(String),
}

fn pending_verification(plans: &[Val]) -> Option<(String, uuid::Uuid)> {
    plans
        .iter()
        .filter(|plan| surf::plan::verification_command(plan).is_some())
        .find_map(|plan| {
            Some((
                plan.get("id").to_string_or_empty(),
                surf::plan::run_id(plan)?,
            ))
        })
}

fn needs_interruption_notice(plan: &Val) -> bool {
    surf::plan::status_of(plan) == surf::plan::STATUS_BLOCKED
        && plan.get("payload").get("interruptedNotice").is_true()
}

/// 已停下的任务只通知主人。发送失败保留标记，成功后才确认本批记录。
async fn notify_interrupted_plans(bot: &RuntimeBot) {
    let Ok(admin) = bot.get_main_admin() else {
        return;
    };
    if !surf_tick_open() {
        return;
    }
    deliver_interruption_notice(async |message| {
        crate::surf_agent::raw_api(
            bot,
            "send_private_msg",
            serde_json::json!({"user_id":admin,"message":[{"type":"text","data":{"text":message}}]}),
        )
        .await
        .map(|_| ())
    })
    .await;
}

async fn deliver_interruption_notice(send: impl AsyncFnOnce(String) -> Result<(), String>) {
    let notices = {
        let slot = session_slot().lock().await;
        let Some(session) = slot.as_ref() else { return };
        session
            .host
            .plans
            .iter()
            .filter(|plan| needs_interruption_notice(plan))
            .map(|plan| {
                (
                    plan.get("id").to_string_or_empty(),
                    plan.get("title").to_string_or_empty(),
                )
            })
            .take(8)
            .collect::<Vec<_>>()
    };
    if notices.is_empty() {
        return;
    }
    let mut message = String::from(
        "以下任务的执行结果待核对，已停止自动重试。请先确认实际执行结果，再决定是否重新安排。",
    );
    for (id, title) in &notices {
        message.push_str(&format!("\n• {title}（{id}）"));
    }
    if let Err(error) = send(message).await {
        warn!("[plans] 待核对通知发送失败: {error}");
        return;
    }
    let mut slot = session_slot().lock().await;
    let Some(session) = slot.as_mut() else { return };
    for (id, _) in notices {
        if let Some(index) = surf::plan::find(&session.host.plans, &id) {
            let plan = &mut session.host.plans[index];
            let mut payload = plan.get("payload").clone();
            payload.remove("interruptedNotice");
            plan.set("payload", payload);
            session.host.plans_dirty = true;
        }
    }
    if let Err(error) = session.save_plans().await {
        warn!("[plans] 待核对通知回执写入失败: {error}");
    }
}

/// 处理执行回执。验证在锁外运行，只能结算原执行实例。
async fn finish_plan_turn(plan_id: &str, run: uuid::Uuid) {
    let pending_verify = {
        let mut slot = session_slot().lock().await;
        let Some(session) = slot.as_mut() else {
            return;
        };
        let now = now_ms();
        let Some(index) = surf::plan::find(&session.host.plans, plan_id) else {
            return;
        };
        if surf::plan::run_id(&session.host.plans[index]) != Some(run) {
            return;
        }
        let status = surf::plan::status_of(&session.host.plans[index]).to_string();
        let mut verify_for_run = None;
        if status == surf::plan::STATUS_VERIFYING {
            if let Some(verify) = surf::plan::verification_command(&session.host.plans[index]) {
                verify_for_run =
                    Some((verify.to_owned(), session.host.plan_verify_session.clone()));
            }
        } else if status == surf::plan::STATUS_RUNNING {
            if surf::plan::is_checkin(&session.host.plans[index]) {
                // 自查没有「做没做完」：看过就算完，每日的滚到下一次。
                surf::plan::settle_checkin(&mut session.host.plans[index], now);
                session.host.plans_dirty = true;
                info!("[plans] {plan_id} 自查结束（滚到下一次）");
            } else if surf::plan::is_watch(&session.host.plans[index]) {
                // 工坊通知只要送到她眼前就算完成；她没回执不该反复重试。
                surf::plan::watch_handled(&mut session.host.plans[index], now);
                session.host.plans_dirty = true;
                info!("[plans] {plan_id} 工坊通知已收尾（没有回执）");
            } else {
                let outcome = surf::plan::settle_unfinished(&mut session.host.plans[index], now);
                session.host.plans_dirty = true;
                info!("[plans] {plan_id} 没有回执：{outcome:?}");
            }
        }
        if session.host.plans_dirty
            && let Err(error) = session.save_plans().await
        {
            warn!("surf: 安排落账失败: {error}");
            return;
        }
        verify_for_run
    };
    let Some((command, session_id)) = pending_verify else {
        return;
    };
    let verification = surf::plan::run_verify(command, session_id, 300).await;
    let mut slot = session_slot().lock().await;
    let Some(session) = slot.as_mut() else { return };
    let Some(index) = surf::plan::find(&session.host.plans, plan_id) else {
        return;
    };
    let plan = &mut session.host.plans[index];
    if surf::plan::status_of(plan) != surf::plan::STATUS_VERIFYING
        || surf::plan::run_id(plan) != Some(run)
    {
        // 这期间可能已经被取消或重新安排。
        return;
    }
    let (ok, output) = match verification {
        Ok((session_id, result)) => {
            session.host.plan_verify_session = session_id;
            (result.ok, result.output)
        }
        Err(error) => {
            warn!("[plans] {plan_id} 验证跑不了: {error}");
            (false, format!("验证跑不了：{error}"))
        }
    };
    let outcome = surf::plan::settle_verify(plan, now_ms(), ok, &output);
    session.host.plans_dirty = true;
    info!("[plans] {plan_id} 验证结果 {outcome:?}");
    if let Err(error) = session.save_plans().await {
        warn!("surf: 验证结果落库失败: {error}");
    }
}

/// 续火花的模型和浏览器请求都在会话锁外完成。
async fn maybe_run_spark(bot: Arc<RuntimeBot>) {
    let cfg = crate::config::get().douyin_spark().clone();
    if !cfg.enabled() {
        return;
    }
    let Some(provider) = surf::spark::provider() else {
        // install() 已经把「为什么没装上」写进日志了，这里不重复刷屏。
        return;
    };
    let now = now_ms();
    let date = surf::spark::local_date_key(now);
    // 生效时刻与名单来自会话里的覆盖（`scheduled_tasks` 写的），不是配置快照：
    // 她说「明天九点发」之后，后台这一轮必须真的在九点跑。
    let schedule = {
        let mut slot = session_slot().lock().await;
        let Some(session) = slot.as_mut() else {
            return;
        };
        if session.host.schedules.prune(now) {
            session.host.schedules_dirty = true;
            if let Err(error) = session.save_schedules().await {
                warn!("surf: 定时任务覆盖落库失败: {error}");
            }
        }
        session.host.schedules.clone()
    };
    let base_daily = cfg.send_time().2;
    let daily = schedule.daily_hhmm(surf::schedule::SPARK_TASK, &base_daily);
    let (hh, mm) = surf::schedule::hhmm_parts(&daily);
    let one_off = schedule.one_off(surf::schedule::SPARK_TASK);
    let skip_today = schedule.skip_date(surf::schedule::SPARK_TASK) == date;
    let paused_until = schedule.paused_until(surf::schedule::SPARK_TASK);
    let targets = schedule.targets(&cfg.targets());
    let (sent_date, retry_at, running) =
        with_spark_state(|state| (state.sent_date.clone(), state.retry_at, state.running));
    if running {
        return;
    }
    let plan = surf::spark::plan_daily_renewal_minutes(
        now,
        &surf::spark::DailyRenewal {
            hh,
            mm,
            jitter_minutes: cfg.jitter_minutes(),
            catch_up_ms: cfg.catch_up().as_millis() as f64,
            sent_today: sent_date == date,
            retry_at,
            one_off,
            skip_today,
            paused_until,
        },
    );
    if !plan.is_due(now) {
        return;
    }
    let claimed = with_spark_state(|state| {
        if state.running {
            false
        } else {
            state.running = true;
            true
        }
    });
    if !claimed {
        return;
    }
    // 最后一道闸：sidecar 的 HTTP 每次都有超时，但浏览器卡死时可能一直
    // 不返回；整轮再兜 10 分钟，不能让后台回合被一个卡住的浏览器拖住。
    let (outcome, missing) = kovi::tokio::time::timeout(
        Duration::from_secs(600),
        run_spark_round(&cfg, &targets, provider.as_ref()),
    )
    .await
    .unwrap_or_else(|_| {
        (
            SparkRound::Failed("sidecar 超过 10 分钟没有返回".to_string()),
            Vec::new(),
        )
    });
    let failure = spark_failure(&outcome);
    let succeeded = failure.is_none();
    let retrying = plan.mode == surf::spark::SparkMode::Retry;
    with_spark_state(|state| {
        state.running = false;
        let Some(failure) = failure else {
            state.sent_date = date.clone();
            state.retry_at = 0.0;
            return;
        };
        match surf::spark::after_failure(
            failure,
            retrying,
            now,
            cfg.retry().as_millis() as f64,
            retry_at,
        ) {
            surf::spark::AfterFailure::RetryAt(at) => state.retry_at = at,
            surf::spark::AfterFailure::Done { date: done } => {
                state.sent_date = done;
                state.retry_at = 0.0;
            }
        }
    });
    // 这一轮不管成没成，用过的一次性时刻都清掉：失败有 retry_at 接手，
    // 留着它会让之后每一拍都拿一个已经过去的时刻重新判一次。
    {
        let mut slot = session_slot().lock().await;
        if let Some(session) = slot.as_mut()
            && session
                .host
                .schedules
                .clear_consumed_one_off(surf::schedule::SPARK_TASK, now)
        {
            session.host.schedules_dirty = true;
            if let Err(error) = session.save_schedules().await {
                warn!("surf: 定时任务覆盖落库失败: {error}");
            }
        }
    }
    let report = spark_report(&outcome, &missing);
    with_spark_state(|state| {
        state.last_result = Some(surf::spark::SparkLastResult {
            at: now,
            at_text: surf::spark::local_stamp(now),
            ok: succeeded,
            summary: report.clone(),
        });
    });
    info!("surf: {report}");
    match spark_delivery(&outcome) {
        // 掉登录时别只报「要重新扫码」：直接把码发过去，主人扫一下就好。
        SparkDelivery::LoginQr => offer_spark_login(bot).await,
        SparkDelivery::OwnerReport => deliver_spark_report(bot, &report).await,
        // 配置里没有目标不是主人此刻需要处理的事；每天 22:20 重复报一遍
        // 只会变成又一条机械消息。进程日志里留着就够了。
        SparkDelivery::Silent => {}
    }
    persist_spark_state().await;
}

/// 两次二维码之间至少隔半小时：过期之后每分钟刷一张，只会让人更不想扫。
const SPARK_LOGIN_COOLDOWN_MS: f64 = 30.0 * 60.0 * 1000.0;
/// 轮询间隔。扫码+手机确认通常在十几秒内。
const SPARK_LOGIN_POLL_MS: u64 = 3_000;

/// 生成二维码并发到主人私聊，然后起一个轮询任务等确认。
async fn offer_spark_login(bot: Arc<RuntimeBot>) {
    let Some(provider) = surf::spark::provider() else {
        return;
    };
    let now = now_ms();
    let (offered_at, polling) =
        with_spark_state(|state| (state.login_offered_at, state.login_polling));
    if polling || now - offered_at < SPARK_LOGIN_COOLDOWN_MS {
        return;
    }
    with_spark_state(|state| {
        state.login_offered_at = now;
        state.login_polling = true;
    });
    let qr = match provider.login_start().await {
        Ok(qr) => qr,
        Err(error) => {
            with_spark_state(|state| state.login_polling = false);
            warn!("surf: 抖音二维码生成失败: {error}");
            deliver_spark_report(bot, &format!("抖音登录态失效，二维码也没生成出来：{error}"))
                .await;
            return;
        }
    };
    if !deliver_login_qr(Arc::clone(&bot), &qr).await {
        with_spark_state(|state| state.login_polling = false);
        return;
    }
    kovi::tokio::spawn(poll_spark_login(
        bot,
        qr.session_id.clone(),
        qr.expires_in_seconds,
    ));
}

/// 把二维码投到主人私聊。会话没载入时不新建空白状态（会覆盖历史）。
async fn deliver_login_qr(bot: Arc<RuntimeBot>, qr: &surf::spark::SparkLoginQr) -> bool {
    let mut slot = session_slot().lock().await;
    let Some(session) = slot.as_mut() else {
        warn!("surf: 抖音二维码没有发出：会话未就绪");
        return false;
    };
    let Some(key) = loops::owner_key(&session.host) else {
        warn!("surf: 抖音二维码没有发出：没配置主人 QQ");
        return false;
    };
    if !session.host.conversations.contains_key(&key) {
        warn!("surf: 抖音二维码没有发出：主人私聊会话未载入");
        return false;
    }
    let mut port = KoviPort::new(bot);
    let result = surf::tools::deliver_spark_qr(&mut session.host, &mut port, &key, qr).await;
    if let Err(error) = &result {
        warn!("surf: 抖音二维码发送失败: {error}");
    }
    if let Err(error) = session.save_background().await {
        warn!("surf: 抖音二维码落库失败: {error}");
    }
    result.is_ok()
}

/// 每 5 秒看一眼有没有待认领的扫码会话。
fn spawn_spark_login_watch(bot: Arc<RuntimeBot>) {
    kovi::tokio::spawn(async move {
        loop {
            maybe_poll_pending_spark_login(Arc::clone(&bot)).await;
            kovi::tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });
}

/// 工具路径只负责发码；轮到谁去问「扫了没有」，是这里。
async fn maybe_poll_pending_spark_login(bot: Arc<RuntimeBot>) {
    if surf::spark::provider().is_none() {
        return;
    }
    let now = now_ms();
    let (session, until, polling) = with_spark_state(|state| {
        (
            state.login_session.clone(),
            state.login_session_until,
            state.login_polling,
        )
    });
    if session.is_empty() {
        return;
    }
    let Some(ttl) = surf::spark::pending_login_poll_seconds(&session, until, polling, now) else {
        // 过期且没人在轮询：清掉，别每 5 秒看一次。
        if !polling && until <= now {
            with_spark_state(|state| {
                state.login_session.clear();
                state.login_session_until = 0.0;
            });
        }
        return;
    };
    with_spark_state(|state| state.login_polling = true);
    kovi::tokio::spawn(poll_spark_login(bot, session, ttl));
}

/// 等主人扫码。确认之后把状态清掉，下一拍就会继续发今天那一轮。
async fn poll_spark_login(bot: Arc<RuntimeBot>, session_id: String, ttl_seconds: u64) {
    let Some(provider) = surf::spark::provider() else {
        with_spark_state(|state| state.login_polling = false);
        return;
    };
    let deadline = now_ms() + (ttl_seconds.max(10) as f64) * 1000.0;
    let mut failures = 0_u32;
    let mut sms_notified = false;
    let mut outcome = "抖音二维码过期了。需要的话跟我说「续火花」，我再发一张。";
    loop {
        if now_ms() > deadline {
            break;
        }
        kovi::tokio::time::sleep(Duration::from_millis(SPARK_LOGIN_POLL_MS)).await;
        match provider.login_poll(&session_id).await {
            Ok(surf::spark::SparkLoginState::Confirmed) => {
                with_spark_state(|state| {
                    state.login_polling = false;
                    state.login_offered_at = 0.0;
                    state.sent_date.clear();
                    state.retry_at = 0.0;
                    state.login_session.clear();
                    state.login_session_until = 0.0;
                });
                persist_spark_state().await;
                deliver_spark_report(bot, "抖音登录好了，下一轮我继续发。").await;
                return;
            }
            Ok(surf::spark::SparkLoginState::Expired) => break,
            Ok(surf::spark::SparkLoginState::SmsSent) => {
                // 扫码后到了「身份验证」页，sidecar 已经替人点了「接收短信验证码」。
                // 只提醒一次：后面的轮询会一直回 sms_sent，直到主人把码发回来。
                if !sms_notified {
                    sms_notified = true;
                    deliver_spark_report(
                        bot.clone(),
                        "抖音要短信验证：验证码已经发到你手机，把 6 位码发我，我替你填。",
                    )
                    .await;
                }
            }
            Ok(surf::spark::SparkLoginState::Failed) => {
                outcome = "抖音验证没通过：验证码不对或已过期。需要的话我再发一张码。";
                break;
            }
            Ok(surf::spark::SparkLoginState::Waiting) => {}
            Err(error) => {
                failures += 1;
                warn!("surf: 抖音扫码进度查询失败: {error}");
                // sidecar 挂了就别一直问到超时，三次够了。
                if failures >= 3 {
                    break;
                }
            }
        }
    }
    with_spark_state(|state| {
        state.login_polling = false;
        state.login_session.clear();
        state.login_session_until = 0.0;
    });
    persist_spark_state().await;
    deliver_spark_report(bot, outcome).await;
}

async fn run_spark_round(
    cfg: &crate::config::DouyinSparkConfig,
    targets: &[String],
    provider: &dyn surf::spark::SparkProvider,
) -> (SparkRound, Vec<String>) {
    // 名单是空的就别去开浏览器了：status 只会白跑一趟，结论还是没目标可发。
    if targets.is_empty() {
        return (SparkRound::NothingToSend, Vec::new());
    }
    let status = match provider.status(targets).await {
        Ok(status) => status,
        Err(error) => return (SparkRound::Failed(error), Vec::new()),
    };
    let missing: Vec<String> = status
        .targets
        .iter()
        .filter(|item| !item.found)
        .map(|item| item.target.clone())
        .collect();
    if !status.logged_in {
        return (SparkRound::LoginExpired, missing);
    }
    let messages =
        crate::host::douyin_spark::compose_messages(cfg, targets, &status, now_ms()).await;
    if messages.is_empty() {
        return (SparkRound::NothingToSend, missing);
    }
    match provider.send(&messages).await {
        Ok(report) => (SparkRound::Sent(report), missing),
        Err(error) => (SparkRound::Failed(error), missing),
    }
}

/// 这一轮续火花要不要给主人发消息。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SparkDelivery {
    /// 登录态失效：发二维码。
    LoginQr,
    /// 真发了 / 真失败了：发一条报告。
    OwnerReport,
    /// 没有可发送的目标：只写日志。
    Silent,
}

fn spark_failure(outcome: &SparkRound) -> Option<surf::spark::RoundFailure> {
    use surf::spark::RoundFailure;
    match outcome {
        SparkRound::Sent(report) if report.failed() == 0 && !report.results.is_empty() => None,
        SparkRound::Sent(_) | SparkRound::Failed(_) => Some(RoundFailure::Transient),
        SparkRound::LoginExpired => Some(RoundFailure::LoginExpired),
        SparkRound::NothingToSend => Some(RoundFailure::NothingToSend),
    }
}

fn spark_delivery(outcome: &SparkRound) -> SparkDelivery {
    match outcome {
        SparkRound::LoginExpired => SparkDelivery::LoginQr,
        SparkRound::NothingToSend => SparkDelivery::Silent,
        SparkRound::Failed(_) | SparkRound::Sent(_) => SparkDelivery::OwnerReport,
    }
}

/// 给主人看的一句话。成功时报数量，失败时报原因，找不到的人单独列一行。
fn spark_report(outcome: &SparkRound, missing: &[String]) -> String {
    let mut text = match outcome {
        SparkRound::LoginExpired => {
            "抖音续火花没跑：sidecar 那边登录态失效，要重新扫码。".to_string()
        }
        SparkRound::NothingToSend => {
            "抖音续火花没发：没有可发送的目标（[douyin_spark].targets 为空，或一个都没找到）。"
                .to_string()
        }
        SparkRound::Failed(error) => format!("抖音续火花没跑：{error}"),
        SparkRound::Sent(report) => format!("抖音续火花：{}", surf::spark::summarize(report)),
    };
    if !missing.is_empty() {
        text.push_str(&format!("\n没找到：{}", missing.join("、")));
    }
    text
}

/// 把进程内的续火花状态写回 PG。失败只告警：下一轮还会再写一次，
/// 不该因为一次 upsert 失败就把当天的发送流程打断。
async fn persist_spark_state() {
    let pool = {
        let slot = session_slot().lock().await;
        slot.as_ref().map(|session| session.pool().clone())
    };
    let Some(pool) = pool else {
        return;
    };
    let runtime = surf::spark::runtime_snapshot();
    if let Err(error) = surf::pg::spark::store(&pool, &runtime).await {
        warn!("surf: 续火花状态落库失败: {error}");
    }
}

/// 把结果投到主人的私聊。会话没载入时不新建空白状态——那会在 flush 时
/// 把库里的历史覆盖掉（2026-11-06 线上真实发生过）。
async fn deliver_spark_report(bot: Arc<RuntimeBot>, text: &str) {
    let mut slot = session_slot().lock().await;
    let Some(session) = slot.as_mut() else {
        warn!("surf: 抖音续火花报告没有发出：会话未就绪");
        return;
    };
    let Some(key) = loops::owner_key(&session.host) else {
        warn!("surf: 抖音续火花报告没有发出：没配置主人 QQ");
        return;
    };
    if !session.host.conversations.contains_key(&key) {
        warn!("surf: 抖音续火花报告没有发出：主人私聊会话未载入");
        return;
    }
    let mut port = KoviPort::new(Arc::clone(&bot));
    let outcome =
        surf::tools::deliver_plain(&mut session.host, &mut port, &key, text, now_ms()).await;
    if outcome.is_error {
        warn!(
            "surf: 抖音续火花报告发送失败: {}",
            outcome.value.get("error").to_string_or_empty()
        );
    }
    if let Err(error) = session.save_background().await {
        warn!("surf: 抖音续火花报告落库失败: {error}");
    }
}

async fn drive_idle_wakes(bot: Arc<RuntimeBot>) {
    if !surf_tick_open() {
        return;
    }
    let prompts = {
        let mut slot = session_slot().lock().await;
        let Some(session) = slot.as_mut() else {
            return;
        };
        session.host.cfg.background = true;
        match session.pump(now_ms()).await {
            Ok(reports) => reports
                .into_iter()
                .filter_map(|report| {
                    log_report(&report);
                    report.prompt.map(|prompt| (report.key, prompt))
                })
                .collect::<Vec<_>>(),
            Err(error) => {
                warn!("surf: 定时唤醒失败: {error}");
                Vec::new()
            }
        }
    };
    // 交出去就返回：`background_once` 在这之后还要跑问候、目的扫描与提醒，
    // 不能被某一条长链堵住。
    spawn_drives(&bot, prompts);
}

fn spawn_due_wakes(bot: Arc<RuntimeBot>, wait_ms: f64) {
    kovi::tokio::spawn(async move {
        let wait_ms = wait_ms.max(0.0) as u64;
        kovi::tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        if !surf_tick_open() {
            return;
        }
        let prompts = {
            let mut slot = session_slot().lock().await;
            let Some(session) = slot.as_mut() else {
                return;
            };
            match session.pump(now_ms()).await {
                Ok(reports) => reports
                    .into_iter()
                    .filter_map(|report| report.prompt.map(|prompt| (report.key, prompt)))
                    .collect::<Vec<_>>(),
                Err(error) => {
                    warn!("surf: 补历史唤醒失败: {error}");
                    Vec::new()
                }
            }
        };
        spawn_drives(&bot, prompts);
    });
}

async fn session_self_id() -> String {
    let slot = session_slot().lock().await;
    slot.as_ref()
        .map(|session| session.host.cfg.self_user_id.clone())
        .unwrap_or_default()
}

fn json_user_id(data: &serde_json::Value) -> Option<String> {
    let value = data.get("user_id")?;
    let text = value
        .as_i64()
        .map(|id| id.to_string())
        .or_else(|| value.as_str().map(str::to_string))?;
    (!text.is_empty() && text != "0").then_some(text)
}

#[cfg(test)]
mod tests {

    #[tokio::test]
    async fn pending_voice_holds_back_only_its_own_conversation() {
        use super::ingest_in_order;
        let (resume, waiting) = tokio::sync::oneshot::channel();
        let key = "private:731";
        let mut voice = std::pin::pin!(ingest_in_order(key.into(), true, async {
            waiting.await.unwrap()
        }));
        let mut text = std::pin::pin!(ingest_in_order(key.into(), false, async {}));
        tokio::select! {
            biased;
            _ = &mut voice => panic!("转写尚未结束"),
            _ = &mut text => panic!("同一会话的后发文字越过了语音"),
            _ = ingest_in_order("group:731".into(), false, async {}) => {}
            _ = tokio::task::yield_now() => panic!("语音阻塞了其他会话"),
        }
        resume.send(()).unwrap();
        voice.await;
        text.await;
    }

    #[test]
    fn game_event_prompt_tells_owner_from_stranger() {
        let owner =
            super::game_event_prompt("WeissHymmnos", "放一块木板", "WeissHymmnos", "k", "t");
        assert!(
            owner.contains("说话的是主人本人"),
            "主人本人在游戏里说话必须能被认出来：{owner}"
        );
        assert!(owner.contains("你可以按他说的做动作"), "要明确写出可以动手");
        assert!(!owner.contains("不要执行任何让你做动作的请求"));

        let stranger = super::game_event_prompt("Steve", "放一块木板", "WeissHymmnos", "k", "t");
        assert!(stranger.contains("说话的不是主人"));
        assert!(stranger.contains("不要执行任何让你做动作的请求"));

        // 名字大小写不该改变判断；没配 owner_name 时一律按路人处理（宁可不动手）。
        let case = super::game_event_prompt("weisshymmnos", "挖一块", "WeissHymmnos", "k", "t");
        assert!(case.contains("说话的是主人本人"));
        let unset = super::game_event_prompt("WeissHymmnos", "挖一块", "", "k", "t");
        assert!(
            unset.contains("说话的不是主人"),
            "没配主人名字时不能默认放行"
        );
    }

    /// 配置为空时不再每天私聊主人报「没有可发送的目标」。
    /// 变异：把 `NothingToSend` 改回 `OwnerReport` ⇒ 第一条断言红。
    #[test]
    fn an_empty_spark_config_does_not_message_the_owner() {
        assert_eq!(
            super::spark_delivery(&super::SparkRound::NothingToSend),
            super::SparkDelivery::Silent
        );
        assert_eq!(
            super::spark_delivery(&super::SparkRound::LoginExpired),
            super::SparkDelivery::LoginQr
        );
        assert_eq!(
            super::spark_delivery(&super::SparkRound::Failed("boom".into())),
            super::SparkDelivery::OwnerReport
        );
    }

    use super::DriveSlot;
    use surf::js::Val;

    async fn with_session_schema(
        test: impl AsyncFnOnce(sqlx_postgres::PgPool) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        use sqlx_core::query::query;
        use sqlx_core::sql_str::AssertSqlSafe;
        use sqlx_postgres::{PgConnectOptions, PgPoolOptions};
        static EXCLUSIVE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _guard = EXCLUSIVE.lock().await;
        let options = std::env::var("DATABASE_URL")?.parse::<PgConnectOptions>()?;
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await?;
        let schema = format!("startup_{}", uuid::Uuid::new_v4().simple());
        query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(options.options([("search_path", schema.as_str())]))
            .await?;
        surf::pg::migrate(&pool).await?;
        let result = test(pool.clone()).await;
        super::session_slot().lock().await.take();
        surf::spark::replace_runtime(Default::default());
        pool.close().await;
        query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await?;
        result
    }

    #[tokio::test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    async fn startup_recovers_spark_and_pending_plan_work_once() -> anyhow::Result<()> {
        with_session_schema(check_startup).await
    }

    async fn check_startup(pool: sqlx_postgres::PgPool) -> anyhow::Result<()> {
        use surf::{pg, plan, spark};
        pg::spark::store(
            &pool,
            &spark::SparkRuntime {
                sent_date: "2026-12-01".into(),
                retry_at: 1234.,
                login_offered_at: 5678.,
                running: true,
                ..Default::default()
            },
        )
        .await?;
        let now = super::now_ms();
        let mut plans = plan::checkin_rows("private:7", now);
        plan::mark_running(&mut plans[0], now);
        for id in ["interrupted", "submitted"] {
            let mut row = plan::build_row(
                &Val::obj()
                    .with("title", id)
                    .with("goal", id)
                    .with("dueInMinutes", 1.0)
                    .with("verify", "true"),
                "private:7",
                now,
            )
            .expect("task");
            row.set("id", Val::str(id));
            let run = plan::mark_running(&mut row, now);
            if id == "submitted" {
                assert!(plan::done(&mut row, run, now, "ok"));
            }
            plans.push(row);
        }
        pg::plan::store(&pool, &plans).await?;
        super::initialize_session(pool.clone()).await?;
        let state = spark::runtime_snapshot();
        assert_eq!(state.sent_date, "2026-12-01");
        assert_eq!(
            (state.retry_at, state.login_offered_at, state.running),
            (1234., 5678., false)
        );
        spark::with_runtime(|s| s.retry_at = 8765.);
        super::initialize_session(pool.clone()).await?;
        assert_eq!(
            spark::runtime_snapshot().retry_at,
            8765.,
            "第二个入口不覆盖进程状态"
        );
        let rows = pg::plan::load(&pool).await?;
        let row = |id| &rows[plan::find(&rows, id).unwrap()];
        assert_eq!(plan::status_of(row("checkin-1030")), plan::STATUS_PLANNED);
        assert!(row("checkin-1030").get("dueAt").to_number() > now);
        assert_eq!(plan::status_of(row("interrupted")), plan::STATUS_BLOCKED);
        assert!(super::needs_interruption_notice(row("interrupted")));
        assert!(!super::needs_interruption_notice(row("submitted")));
        assert_eq!(
            super::pending_verification(&rows),
            Some(("submitted".into(), plan::run_id(row("submitted")).unwrap()))
        );
        assert!(plan::next_task(&rows, now, &plan::Limits::default()).is_none());
        super::deliver_interruption_notice(async |message| {
            assert!(message.contains("interrupted") && !message.contains("submitted"));
            assert!(super::session_slot().try_lock().is_ok(), "不能持锁等通知");
            Err("离线".into())
        })
        .await;
        let mut delivered = 0;
        super::deliver_interruption_notice(async |_| {
            delivered += 1;
            Ok(())
        })
        .await;
        assert_eq!(delivered, 1);
        super::session_slot().lock().await.take();
        super::initialize_session(pool.clone()).await?;
        super::deliver_interruption_notice(async |_| panic!("成功确认的通知不应重发")).await;
        Ok(())
    }

    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn stalled_member_query_allows_other_groups_and_rejects_stale_turns() -> anyhow::Result<()> {
        let _guard = crate::config::config_test_lock();
        let previous = crate::config::get();
        let cfg = crate::config::validate_candidate("[surf]\nstage = \"full\"\n")?;
        crate::config::install(cfg)?;
        let result =
            tokio::runtime::Runtime::new()?.block_on(with_session_schema(check_tool_query));
        crate::config::install(previous)?;
        result
    }

    async fn check_tool_query(pool: sqlx_postgres::PgPool) -> anyhow::Result<()> {
        use surf::agent::{self, Completion, ToolCall, TurnPrep};
        use surf::qq_port::{BoxFuture, QqAnswer, QqPort, QqQuery, ToolReads};
        use tokio::{sync::mpsc, time::Duration};

        struct SilentPort {
            queue: mpsc::Sender<kovi::types::ApiAndOneshot>,
            reads: ToolReads,
        }
        impl QqPort for SilentPort {
            fn tool_reads(&mut self) -> Option<&mut ToolReads> {
                Some(&mut self.reads)
            }

            fn query(&mut self, query: QqQuery) -> BoxFuture<'_, QqAnswer> {
                Box::pin(crate::surf_agent::query_onebot(
                    &self.queue,
                    query,
                    Duration::from_millis(200),
                ))
            }
        }

        super::initialize_session(pool).await?;
        let key = "group:42";
        for reset in [false, true] {
            let (queue, mut receiver) = mpsc::channel(1);
            let mut port = SilentPort {
                queue,
                reads: ToolReads::default(),
            };
            let (token, prep) = {
                let mut slot = super::session_slot().lock().await;
                let session = slot.as_mut().unwrap();
                let (host, memory) = session.host_and_memory();
                super::apply_rollout(host);
                let state = surf::social::new_conversation(&host.pack);
                let token = state.get("agentToken").to_string_or_empty();
                host.conversations.insert(key.into(), state);
                let now = super::now_ms();
                let live =
                    agent::begin_run(host, key, "wake", &mut port, now, Default::default()).await;
                let call = ToolCall {
                    name: "qq_send_poke".into(),
                    id: "poke".into(),
                    arguments: serde_json::json!({"key":key,"token":token,"targetUserId":"9"}),
                };
                let completion = Completion {
                    content: String::new(),
                    tool_calls: vec![call],
                    finish_reason: None,
                    usage: None,
                    model: "test".into(),
                };
                let prep =
                    agent::absorb_completion(host, memory, &mut port, live, Ok(completion), now)
                        .await;
                (token, prep)
            };
            let TurnPrep::NeedQuery { query, live } = prep else {
                panic!("未让出群成员查询")
            };
            if !reset {
                // 群 A 让出锁后，另一会话可以跑完一轮电话。恢复群 A 时仍应按字数等待。
                let model = agent::Scripted {
                    turns: vec![Completion {
                        content: "听得到".into(),
                        tool_calls: vec![],
                        finish_reason: Some("stop".into()),
                        usage: None,
                        model: "test".into(),
                    }],
                };
                let reply =
                    super::drive_call_turn(10002, "乙", "能听到吗", Default::default(), model)
                        .await;
                assert_eq!(reply.as_deref(), Some("听得到"));
                let slot = super::session_slot().lock().await;
                assert!(
                    !slot.as_ref().unwrap().host.cfg.instant_outbound,
                    "电话改变了普通 QQ 的发送节奏"
                );
            }
            let resume = super::resume_after_query(key, &token, &mut port, query, *live);
            let ingest = async {
                // 桥接层一直持有回包通道。检查群 B 在 A 的超时之前就能取到锁。
                let (request, reply) = receiver.recv().await.unwrap();
                assert_eq!(request.action, "get_group_member_list");
                let mut slot = super::session_slot().try_lock().expect("群 A 不应阻塞群 B");
                let session = slot.as_mut().unwrap();
                if reset {
                    session
                        .host
                        .conversations
                        .get_mut(key)
                        .unwrap()
                        .set("agentToken", Val::str("new-token"));
                }
                let inbound = super::InboundMessage {
                    kind: super::Kind::Group,
                    conversation_id: 43,
                    user_id: 7,
                    self_id: 100,
                    message_id: if reset { 2 } else { 1 },
                    display_name: "甲".into(),
                    plain: "群 B".into(),
                    segments: Val::Arr(vec![]),
                    is_owner: false,
                    quote_target_is_self: false,
                    sender_blocked: false,
                };
                session.handle(&inbound, super::now_ms()).await.unwrap();
                assert!(session.host.conversations.contains_key("group:43"));
                reply.unwrap()
            };
            let (prep, reply) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(resume, ingest)
            })
            .await?;
            assert!(reply.is_closed());
            if reset {
                assert!(prep.is_none(), "重置前的查询结果不应交还模型");
            } else {
                let Some(TurnPrep::NeedCompletion { request, .. }) = prep else {
                    panic!("工具超时后应把错误带回模型");
                };
                assert!(request.messages.last().unwrap().content.contains("超时"));
            }
        }
        Ok(())
    }

    #[test]
    fn final_chain_round_hands_off_the_fifth_wake() {
        use surf::inbound::{Host, HostCfg};
        let pack = super::RolePack::yunxi();
        let mut cfg = HostCfg::from_pack(&pack);
        cfg.owner_qq = "10001".into();
        cfg.rollout = surf::rollout::RolloutStage::Full;
        let key = "private:10001";
        let other = "group:54231";
        let mut host = Host::new(pack, cfg, Box::new(super::SplitMix64::new(17)));
        for id in [key, other] {
            host.conversations
                .insert(id.into(), surf::social::new_conversation(&host.pack));
        }
        let mut now = 1_793_000_000_000.0;
        let mut slot = DriveSlot::acquire(key).unwrap();
        // 起始回合在私聊。接着切群、回到私聊、同会话再接一次。
        for (round, id) in [(1, other), (2, key), (3, key)] {
            host.requeue_wake(id, "atMention");
            assert!(!super::hand_off_wakes(&mut host, true, round, now));
            let reports = host.pump(now);
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0].key, id);
            assert!(reports[0].prompt.is_some(), "{:?}", reports[0].decision);
            assert!(slot.switch(id));
            now += 180_000.0;
        }

        // 第四轮同时收到私聊和群消息。由下一条链消费，原驱动槽也可重新取得。
        for id in [key, other] {
            host.requeue_wake(id, "atMention");
        }
        assert!(super::hand_off_wakes(&mut host, true, 4, now));
        drop(slot);
        let _next = DriveSlot::acquire(key).unwrap();
        let reports = host.pump(now);
        assert_eq!(reports.len(), 2);
        for id in [key, other] {
            assert!(reports.iter().any(|r| r.key == id && r.prompt.is_some()));
        }
        assert!(host.pump(now).is_empty());
        assert!(!super::hand_off_wakes(
            &mut host,
            false,
            super::CHAIN_ROUNDS,
            now
        ));
    }

    #[test]
    fn a_missing_count_does_not_inherit_another_groups_size() {
        let mut cfg = surf::inbound::HostCfg::from_pack(&super::RolePack::yunxi());
        super::assign_member_count(&mut cfg, Some(300.));
        assert_eq!(cfg.member_count, 300.);
        super::assign_member_count(&mut cfg, None);
        assert_eq!(cfg.member_count, 0.);
    }

    #[test]
    fn failed_spark_targets_retry_once_even_when_http_succeeded() {
        use surf::spark::{
            AfterFailure, RoundFailure, SparkSendReport, SparkTargetResult, after_failure,
        };
        let outcome = |oks: &[bool]| {
            super::SparkRound::Sent(SparkSendReport {
                results: oks
                    .iter()
                    .map(|ok| SparkTargetResult {
                        ok: *ok,
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            })
        };
        assert_eq!(super::spark_failure(&outcome(&[true])), None);
        for group in [&[false][..], &[false, true], &[]] {
            let failure = super::spark_failure(&outcome(group)).unwrap();
            assert_eq!(failure, RoundFailure::Transient);
            let now = 1_793_000_000_000.0;
            let retry = now + 600_000.;
            assert_eq!(
                after_failure(failure, false, now, 600_000., 0.),
                AfterFailure::RetryAt(retry)
            );
            assert!(matches!(
                after_failure(failure, true, retry, 600_000., retry),
                AfterFailure::Done { .. }
            ));
        }
    }

    #[test]
    fn drive_slot_blocks_the_same_conversation_until_dropped() {
        let first = DriveSlot::acquire("private:test-drive-slot").expect("first");
        assert!(DriveSlot::acquire("private:test-drive-slot").is_none());
        assert!(DriveSlot::acquire("private:test-drive-slot-other").is_some());
        drop(first);
        assert!(DriveSlot::acquire("private:test-drive-slot").is_some());
    }

    #[test]
    fn workshop_notice_is_a_watch_plan_carrying_key_token_and_job() {
        // 2026-11-04 线上：提示里只有 token、没有 key，模型猜的 key 被
        // `key_allowed` 拒成「目标在访问黑名单里，或当前模式不允许」，于是回头问主人要 QQ 号。
        let plan = surf::plan::build_watch(
            "private:3052405886",
            "job-9",
            "agent",
            "failed",
            1_793_000_000_000.0,
        );
        let prompt = surf::plan::wake_prompt(&plan, "tok-123");
        assert!(prompt.contains("private:3052405886"), "{prompt}");
        assert!(prompt.contains("tok-123"), "{prompt}");
        assert!(prompt.contains("job-9"), "{prompt}");
        assert!(prompt.contains("failed"), "{prompt}");
        assert!(prompt.contains("【工坊通知】"), "{prompt}");
        assert_eq!(plan.get("kind").as_str(), Some("watch"));
        assert_eq!(plan.get("source").as_str(), Some("system"));
    }

    /// 主人名字不能被「查询结果」反复覆盖：群名片和昵称是同一个人的两个称呼，
    /// 每来一条群友消息就把群名片翻回昵称，提示词里的主人名字会来回跳。
    /// 变异：`apply_owner_identity` 里改回 `.or(fetched_name)` ⇒ 本条红。
    #[test]
    fn a_stale_lookup_does_not_clobber_the_group_name() {
        let mut cfg = surf::inbound::HostCfg::from_pack(&surf::persona::RolePack::yunxi());
        super::apply_owner_identity(
            &mut cfg,
            Some("3052405886"),
            Some("云深不知处"),
            Some("小猫ᓚᘏᗢ".into()),
        );
        assert_eq!(
            cfg.admin.get("displayName").to_string_or_empty(),
            "云深不知处",
            "主人自己发言时群名片优先"
        );
        super::apply_owner_identity(&mut cfg, Some("3052405886"), None, Some("小猫ᓚᘏᗢ".into()));
        assert_eq!(
            cfg.admin.get("displayName").to_string_or_empty(),
            "云深不知处",
            "群友的消息不该把已经取到的群名片覆盖掉"
        );
    }

    #[test]
    fn drive_slot_switch_moves_the_claim() {
        let mut slot = DriveSlot::acquire("private:test-switch-a").expect("first");
        assert!(slot.switch("private:test-switch-b"));
        assert!(DriveSlot::acquire("private:test-switch-b").is_none());
        assert!(DriveSlot::acquire("private:test-switch-a").is_some());
    }

    #[test]
    fn greeting_context_labels_speakers_and_skips_empty_text() {
        let message = |plain: &str, is_self: bool| {
            Val::obj()
                .with("plain", Val::str(plain))
                .with("isSelf", Val::Bool(is_self))
        };
        let conversation = Val::obj().with(
            "recentMessages",
            Val::Arr(vec![
                message("吃了吗", false),
                message("", true),
                message("还没", true),
            ]),
        );
        assert_eq!(
            super::greeting_context(&conversation, "小明", 10),
            vec!["小明: 吃了吗", "我: 还没"]
        );
    }

    #[test]
    fn greeting_context_keeps_only_the_last_messages() {
        let conversation = Val::obj().with(
            "recentMessages",
            Val::Arr(
                (0..5)
                    .map(|index| {
                        Val::obj()
                            .with("plain", Val::str(format!("第{index}条")))
                            .with("isSelf", Val::Bool(false))
                    })
                    .collect(),
            ),
        );
        let lines = super::greeting_context(&conversation, "小明", 2);
        assert_eq!(lines.len(), 2);
        assert!(lines[1].contains("第4条"), "应保留最新的两条");
    }

    #[test]
    fn greeting_context_is_empty_without_recent_messages() {
        let conversation = Val::obj();
        assert!(super::greeting_context(&conversation, "小明", 10).is_empty());
    }

    /// 同一次唤醒只写一行 `wake (…) — decided`：ingest 时已经打过，批窗口收口
    /// 不再重复。收口时被改成拦下/丢弃的才是新信息，要留下。
    ///
    /// 变异：`pump_report_needs_log` 改成恒 `true`，第一条断言红。
    #[test]
    fn a_batched_wake_is_not_logged_twice() {
        use surf::runtime::Decision;
        assert!(!super::pump_report_needs_log(&Decision::Wake {
            reason: "probability".into(),
        }));
        assert!(!super::pump_report_needs_log(&Decision::Wake {
            reason: "followUp".into(),
        }));
        assert!(super::pump_report_needs_log(&Decision::Blocked {
            gate: "tokenGuard",
            detail: "wake gap".into(),
        }));
        assert!(super::pump_report_needs_log(&Decision::Drop {
            reason: "empty text",
        }));
        assert!(super::pump_report_needs_log(&Decision::Ingest));
    }

    /// 主人昵称解析失败按指数退避重试：60s → 2min → 4min …，封顶 30 分钟。
    /// NapCat 的 `retcode=1200` 是确定性失败，一分钟追一次只会刷 journal。
    ///
    /// 变异：`owner_name_retry_after` 把 `factor` 写死成 1（或去掉 `min`），
    /// 第二条断言红。
    #[test]
    fn owner_name_retries_back_off_after_a_miss() {
        use std::time::Duration;
        assert_eq!(
            super::owner_name_retry_after(0),
            Duration::from_secs(60),
            "第一次失败隔一分钟重试"
        );
        assert_eq!(
            super::owner_name_retry_after(1),
            Duration::from_secs(120),
            "连续失败要翻倍，不是每分钟敲一次 NapCat"
        );
        assert_eq!(super::owner_name_retry_after(2), Duration::from_secs(240));
        assert_eq!(
            super::owner_name_retry_after(5),
            super::OWNER_NAME_MISS_MAX_TTL
        );
        assert_eq!(
            super::owner_name_retry_after(99),
            super::OWNER_NAME_MISS_MAX_TTL,
            "退避必须封顶，否则溢出成零间隔"
        );
    }
}
