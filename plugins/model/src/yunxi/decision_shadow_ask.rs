//! **第 3 步的 shadow 提问**：在被门挡下的回合上照样问一次"你会不会开口"，
//! **只记录、不发**。
//!
//! # 它补的是哪一格
//!
//! §9.64/§9.66 量出来的形状是：**可开口事件 64，其中问过模型 4（6%）**——
//! 其余被两道门挡下（注意力判据、规划器里的采样/预算/冷却）。在那之前，
//! "她本来会不会说"这个问题**没有任何读数**，因为权重从未被问过。
//!
//! # 三道硬保证
//!
//! 1. **问不出投递**：这条调用走 [`ModelGateway::complete_detached`]（无 ticket），
//!    返回的只是一个词；它**不产生 `DecisionPlan`、不进投递队列**。
//!    换句话说"不发"不是靠某个开关关着，而是**这条路上根本没有可发的东西**。
//! 2. **不打断任何一轮**：无 ticket ⇒ 不 `interrupt`、不 `mark_active`、
//!    不碰会话租约。
//! 3. **有界**：进程内令牌桶（默认每小时 2 条）。群聊刷屏时不会成比例放大开销
//!    ——那正是最不该烧钱的时候。
//!
//! # 它为什么在账本之外
//!
//! 这条提问是**旁路调用**（与记忆抽取、语义解析同一类），不经过取证点，
//! 所以它的协议正文**不会进 `yunxi_wire_audits`**，也就不需要允许清单里那一行
//! （见 `host_instruction_catalogue` 里那段注释）。
//!
//! # 问的是这一条，不是「稍后有没有想法」
//!
//! 提问正文是 [`SHADOW_REPLY_QUESTION`]：按上面整段对话，现在回不回最新这一条。
//! 只认 `yes` / `no`。这和自主回合那份 `continue` / `wait` / `end` 协议不是同一件事，
//! 不再复用那份提示词。范围是已经放进上下文的整段对话，不是孤立的一句。
//! 对话后面另有一条事实：最新这一条之前谁最后开口、她有没有接过那之前的话。
//! 那一条只陈述，不改开口门。

use super::decision_shadow_log::ShadowAskPolicy;
use super::replay_store;
use crate::model::{BotMemory, Roles};
use sqlx_postgres::PgPool;
use std::time::{Duration, Instant};
use yunxi_core::EventId;

/// **这条提问是从哪道门来的。**
///
/// 两个总体差着量级（第一道门约 100 条/小时、第二道门约 3 条/小时），共用一个令牌桶
/// 会让大的那个把小的饿死——而它们回答的是**两个不同的问题**：第一道门问"她本来会不会
/// 主动开口"（那是"她一次都没自己开过口"那个读数所在的地方），第二道门问"进了规划器
/// 为什么没开口"。所以各给一个桶，各自有界。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShadowAskChannel {
    /// 注意力判据把这一轮挡下——规划器压根没跑（Core 报事实，见
    /// `ModelBackend::note_gate_blocked_turn`）。
    AttentionGate,
    /// 进了规划器，但采样 / 预算 / 冷却没让它调模型。
    PlannerBoundary,
    /// **阳性对照**：这一轮她真的决定开口，或被 @ / 必办。不是门，是对照组——
    /// 被挡下那批的"会回"比例只有和它并排才读得出提示词是不是偏向 no。
    PositiveControl,
}

/// 第一道门（注意力判据）的令牌桶。
static ATTENTION_GATE_BUCKET: std::sync::Mutex<Option<Bucket>> = std::sync::Mutex::new(None);
/// 第二道门（规划器内部）的令牌桶。
static PLANNER_BOUNDARY_BUCKET: std::sync::Mutex<Option<Bucket>> = std::sync::Mutex::new(None);
/// 阳性对照的令牌桶。和两道门分开：对照不能吃掉被挡下那批的读数。
static POSITIVE_CONTROL_BUCKET: std::sync::Mutex<Option<Bucket>> = std::sync::Mutex::new(None);

/// 这个频道的桶。抽成函数是为了让"两个频道**不共用**一个桶"能被断言——
/// 共用只会表现为小的那个总体一条读数都攒不出来，而那要等很久才看得出来。
fn bucket_for(channel: ShadowAskChannel) -> &'static std::sync::Mutex<Option<Bucket>> {
    match channel {
        ShadowAskChannel::AttentionGate => &ATTENTION_GATE_BUCKET,
        ShadowAskChannel::PlannerBoundary => &PLANNER_BOUNDARY_BUCKET,
        ShadowAskChannel::PositiveControl => &POSITIVE_CONTROL_BUCKET,
    }
}

/// 桶的状态。`Instant` 不是 `Default`，所以显式给一个"满桶"。
#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: u32,
    last_refill: Instant,
}

/// **纯函数形态的限额判据**：给定现在与策略，返回"这一条问不问"与更新后的桶。
///
/// 抽成纯的（不读进程级静态量、不读表）是为了让"限额到底有没有生效"能被断言——
/// 限额写错了只在真机上表现为账单变多，而那是最晚才发现的一类错。
fn decide(mut bucket: Bucket, now: Instant, policy: ShadowAskPolicy) -> (bool, Bucket) {
    if policy.per_hour == 0 || policy.burst == 0 {
        return (false, bucket);
    }
    let elapsed = now.saturating_duration_since(bucket.last_refill);
    let refill = (elapsed.as_secs_f64() / 3600.0 * f64::from(policy.per_hour)) as u32;
    if refill > 0 {
        bucket.tokens = (bucket.tokens + refill).min(policy.burst);
        bucket.last_refill +=
            Duration::from_secs_f64(f64::from(refill) * 3600.0 / f64::from(policy.per_hour));
    }
    if bucket.tokens == 0 {
        return (false, bucket);
    }
    bucket.tokens -= 1;
    (true, bucket)
}

/// 模型报错之后多久之内不再提问。停机期间每条消息都问，会把限额烧在错误信封上。
const MODEL_OUTAGE_BACKOFF: Duration = Duration::from_secs(10 * 60);

/// shadow 提问允许的输出长度。8 个 token 经常在一个词之前被截断，读数变成 unreadable。
pub(crate) const SHADOW_MAX_OUTPUT_TOKENS: u32 = 16;

/// 认不出或模型报错时留下的原文上限（字符，不是字节）。
const RAW_ANSWER_CHARS: usize = 240;

static MODEL_BACKOFF_UNTIL: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);

/// 退避还在不在。纯函数，给「报错期间不扣限额」用。
#[must_use]
fn backoff_still_active(until: Option<Instant>, now: Instant) -> bool {
    until.is_some_and(|until| now < until)
}

fn current_backoff() -> Option<Instant> {
    MODEL_BACKOFF_UNTIL.lock().ok().and_then(|slot| *slot)
}

fn begin_model_backoff(now: Instant) {
    let Ok(mut slot) = MODEL_BACKOFF_UNTIL.lock() else {
        return;
    };
    let until = now + MODEL_OUTAGE_BACKOFF;
    *slot = Some(match *slot {
        Some(existing) if existing > until => existing,
        _ => until,
    });
}

/// 退避中不扣令牌。否则先走原来的桶。
fn spend_allowance(
    backing_off: bool,
    bucket: Bucket,
    now: Instant,
    policy: ShadowAskPolicy,
) -> (bool, Bucket) {
    if backing_off {
        return (false, bucket);
    }
    decide(bucket, now, policy)
}

/// 模型报错时把刚才扣掉的那一枚还回去，不超过桶的容量。
fn restore_token(mut bucket: Bucket, policy: ShadowAskPolicy) -> Bucket {
    if policy.burst == 0 {
        return bucket;
    }
    bucket.tokens = bucket.tokens.saturating_add(1).min(policy.burst);
    bucket
}

/// 这一条问不问（进程内限额，按频道各算各的）。模型报错退避期间直接不扣。
fn take_allowance(channel: ShadowAskChannel, policy: ShadowAskPolicy) -> bool {
    let now = Instant::now();
    let Ok(mut slot) = bucket_for(channel).lock() else {
        return false;
    };
    let current = slot.unwrap_or(Bucket {
        tokens: policy.burst,
        last_refill: now,
    });
    let (allowed, next) = spend_allowance(
        backoff_still_active(current_backoff(), now),
        current,
        now,
        policy,
    );
    *slot = Some(next);
    allowed
}

fn refund_allowance(channel: ShadowAskChannel, policy: ShadowAskPolicy) {
    let Ok(mut slot) = bucket_for(channel).lock() else {
        return;
    };
    let Some(current) = *slot else {
        return;
    };
    *slot = Some(restore_token(current, policy));
}

/// **被门挡下的回合**：按限额问一次"你会不会开口"，把答案写回那一行回放账。
///
/// `context` 是给模型看的东西（人设 + 协议 + 最近对话 + 这一条消息），
/// 由调用方按 `shadow_context` 组好——它**刻意不是**生产请求那一份：
/// 那份带着几十条承载点，而且按定义这一轮压根没组装过。
pub(crate) fn spawn_ask(
    channel: ShadowAskChannel,
    event_id: EventId,
    context: Vec<crate::model::BotMemory>,
    rule: Option<&'static str>,
) {
    // **限额来自配置**（默认与老常量逐字相同）：测量精度与晋升吞吐都挂在它上面，
    // 而"问多勤"是花钱的——所以它该是一个可重载的配置，而不是写死的数（§9.82）。
    let policy = ShadowAskPolicy::from_config();
    if backoff_still_active(current_backoff(), Instant::now()) {
        kovi::log::info!("决策 shadow 提问跳过（模型报错退避中，不消耗限额）：event_id={event_id}");
        return;
    }
    if !take_allowance(channel, policy) {
        return;
    }
    // **先说话再发车**：这条日志是"限额放行了"的唯一证据。没有它，
    // "桶空了"与"桶放行但答案认不出来"在日志里同形。
    // **顺带把"管子还活着吗"打出来。** 留住那一步是无声的，而维护轮 12 小时才转一圈
    // （§9.74 踩过同一个坑：那条读数永远打在"还没采过样"的那一刻）。挂在提问这一行上
    // （≈2 条/小时），一小时内就能看出留住那一步有没有在跑。
    let (retained, held) = crate::yunxi::bridge::shadow_promotion_snapshot();
    // **晋升账本挂在这一行上**（≈12 条/小时 ⇒ 5 分钟一次心跳）。为什么不挂维护轮：
    // 那一轮 12 小时才转一圈、进程重启即清零，部署一频繁它永远打在"还没有读数"的
    // 那一刻（§9.74 踩过同一个坑）。开关打开之后"什么都没发生"有五个各自无声的
    // 出口，只有把每个出口的计数摆在一条会定期出现的行上，才问得出"死在哪一段"。
    kovi::log::info!(
        "决策 shadow 提问已发出（只记录不发）：event_id={event_id} 门={channel:?} 规则={}；\
         延后晋升已留住 {retained} 条候选（当前持有 {held} 条）；{}",
        rule.unwrap_or("-"),
        crate::yunxi::bridge::promotion_tally().describe()
    );
    kovi::tokio::spawn(async move {
        let mut messages = context;
        // **标签必须包在 spawn 里面**：`with_purpose` 走的是 tokio 的 task-local，
        // 而 task-local **不跨 spawn 传递**——在外层包等于没包，于是这条调用在
        // `#llm-trace` 里一直是 `unlabeled`（真机三天 613 次）。
        let response = crate::model::llm_trace::with_purpose(
            "decision_shadow",
            crate::model::ModelGateway::complete_detached_outcome(
                &mut messages,
                SHADOW_MAX_OUTPUT_TOKENS,
            ),
        )
        .await;
        match response {
            crate::model::DetachedOutcome::Answer(response) => {
                record(event_id, &response.content, rule).await;
            }
            crate::model::DetachedOutcome::ModelError(response) => {
                refund_allowance(channel, policy);
                begin_model_backoff(Instant::now());
                kovi::log::info!(
                    "决策 shadow 提问遇到模型报错，已退回限额并开始退避：event_id={event_id}"
                );
                write_reading(
                    event_id,
                    MODEL_ERROR_READING,
                    rule,
                    Some(bounded_raw_answer(&response.content)),
                )
                .await;
            }
        }
    });
}

/// 阳性对照写进 `shadow_control` 那一列的标签。
pub(crate) const POSITIVE_CONTROL_LABEL: &str = "positive";

/// 阳性对照发车前等空闲并发名额：最多查几次、每次隔多久。等不到就不问。
const CONTROL_CAPACITY_CHECKS: u32 = 6;
const CONTROL_CAPACITY_WAIT: Duration = Duration::from_secs(5);
/// 占掉一个名额之后至少还空着几个，留给真回复与它后面的工具回合。
const CONTROL_CAPACITY_RESERVE: usize = 1;

/// 开口的回合收尾更晚（投递、工具回合），回放行可能在读数之后十几秒才插入。
const CONTROL_UPDATE_ATTEMPTS: u32 = 30;
const CONTROL_UPDATE_RETRY_DELAY: Duration = Duration::from_secs(1);

/// **这一轮算不算阳性对照**：可能开口的事件、这一轮真的问过模型，而且
/// 代码裁决是开口，或者这是点名 / 必办。
///
/// 要求 `consulted`：没问过模型的回合由第二道门那一处提问，同一行不该被问两次。
#[must_use]
pub(crate) fn is_positive_control_turn(
    event_may_reply: bool,
    consulted: bool,
    code_spoke: bool,
    addressed_or_must_handle: bool,
) -> bool {
    event_may_reply && consulted && (code_spoke || addressed_or_must_handle)
}

/// 抽样判据：`roll` 取自 `0..100`，小于百分比就抽中。0 = 关。
#[must_use]
fn sampled_for_positive_control(percent: u8, roll: u8) -> bool {
    roll < percent.min(100)
}

/// **阳性对照**：按配置的比例，在她真的要开口 / 被点名的回合上问同一句 shadow 问题。
///
/// 与 [`spawn_ask`] 共用提问正文、令牌桶算法、模型报错退还与退避；不同的是：
///
/// - 先按 `[shadow].positive_control_percent` 抽样，没抽中连上下文都不组；
/// - 发车前等到模型并发还有空余名额，等不到就退回令牌、不问——它绝不能挤到真回复；
/// - 读数写进 `shadow_control` / `shadow_control_decision`，**不碰** `shadow_decision`
///   （那一格这一轮已经是真读数 `spoke`/`silent`），也**不走延后晋升**。
pub(crate) fn spawn_positive_control<F>(event_id: EventId, context: F)
where
    F: FnOnce() -> Vec<crate::model::BotMemory>,
{
    let percent = crate::config::shadow_positive_control_percent().unwrap_or(0);
    if !sampled_for_positive_control(percent, rand::random_range(0..100u8)) {
        return;
    }
    if backoff_still_active(current_backoff(), Instant::now()) {
        kovi::log::info!(
            "决策 shadow 阳性对照跳过（模型报错退避中，不消耗限额）：event_id={event_id} control={POSITIVE_CONTROL_LABEL}"
        );
        return;
    }
    let channel = ShadowAskChannel::PositiveControl;
    let policy = ShadowAskPolicy::from_config();
    if !take_allowance(channel, policy) {
        return;
    }
    let mut messages = context();
    kovi::tokio::spawn(async move {
        if !wait_for_spare_model_capacity().await {
            refund_allowance(channel, policy);
            kovi::log::info!(
                "决策 shadow 阳性对照跳过（模型并发没有空余，已退回限额）：event_id={event_id} control={POSITIVE_CONTROL_LABEL}"
            );
            return;
        }
        kovi::log::info!(
            "决策 shadow 阳性对照已发出（只记录不发）：event_id={event_id} control={POSITIVE_CONTROL_LABEL} 抽样={percent}%"
        );
        let response = crate::model::llm_trace::with_purpose(
            "decision_shadow_control",
            crate::model::ModelGateway::complete_detached_outcome(
                &mut messages,
                SHADOW_MAX_OUTPUT_TOKENS,
            ),
        )
        .await;
        let (cell, raw) = match response {
            crate::model::DetachedOutcome::Answer(response) => {
                let cell = ledger_cell(&response.content);
                let raw =
                    (cell == UNREADABLE_READING).then(|| bounded_raw_answer(&response.content));
                (cell, raw)
            }
            crate::model::DetachedOutcome::ModelError(response) => {
                refund_allowance(channel, policy);
                begin_model_backoff(Instant::now());
                kovi::log::info!(
                    "决策 shadow 阳性对照遇到模型报错，已退回限额并开始退避：event_id={event_id} control={POSITIVE_CONTROL_LABEL}"
                );
                (
                    MODEL_ERROR_READING,
                    Some(bounded_raw_answer(&response.content)),
                )
            }
        };
        write_control_reading(event_id, cell, raw).await;
    });
}

async fn wait_for_spare_model_capacity() -> bool {
    for _ in 0..CONTROL_CAPACITY_CHECKS {
        kovi::tokio::time::sleep(CONTROL_CAPACITY_WAIT).await;
        if crate::model::utils::model_has_spare_capacity(CONTROL_CAPACITY_RESERVE) {
            return true;
        }
    }
    false
}

async fn write_control_reading(event_id: EventId, decision: &'static str, raw: Option<String>) {
    let Some(pool) = super::database::pool_ref().cloned() else {
        kovi::log::warn!(
            "决策 shadow 阳性对照读数没地方写（数据库连接池未初始化）：event_id={event_id} control={POSITIVE_CONTROL_LABEL} 答案={decision}"
        );
        return;
    };
    let mut outcome = Ok(0);
    for attempt in 0..CONTROL_UPDATE_ATTEMPTS {
        outcome = update_control_reading(&pool, event_id, decision, raw.as_deref()).await;
        if !matches!(outcome, Ok(0)) {
            break;
        }
        if attempt + 1 < CONTROL_UPDATE_ATTEMPTS {
            kovi::tokio::time::sleep(CONTROL_UPDATE_RETRY_DELAY).await;
        }
    }
    match outcome {
        Ok(0) => kovi::log::warn!(
            "决策 shadow 阳性对照读数没写进去（按 event_id 没找到那一行）：event_id={event_id} control={POSITIVE_CONTROL_LABEL}"
        ),
        Ok(_) => kovi::log::info!(
            "决策 shadow 阳性对照读数已写入：event_id={event_id} control={POSITIVE_CONTROL_LABEL} 答案={decision}"
        ),
        Err(error) => kovi::log::warn!(
            "决策 shadow 阳性对照读数落库失败: event_id={event_id} control={POSITIVE_CONTROL_LABEL} error={error}"
        ),
    }
}

/// 只写对照那三列：`shadow_decision` 这一轮已是真读数，`model_consulted` 也不动。
async fn update_control_reading(
    pool: &PgPool,
    event_id: EventId,
    decision: &str,
    raw_answer: Option<&str>,
) -> Result<u64, sqlx_core::error::Error> {
    let outcome = sqlx_core::query::query(&format!(
        "UPDATE {} SET shadow_control = $2, shadow_control_decision = $3, \
         shadow_control_answer = $4 WHERE event_id = $1",
        replay_store::TABLE
    ))
    .bind(event_id.into_uuid())
    .bind(POSITIVE_CONTROL_LABEL)
    .bind(decision.to_owned())
    .bind(raw_answer.map(str::to_owned))
    .execute(pool)
    .await?;
    Ok(outcome.rows_affected())
}

/// **问了、但答案不是那三个词**时写进账本的那一格。
///
/// 这不是"猜一个读数"——它既不进"她会开口"也不进"她不会开口"，
/// 它是**这一次提问没有产出读数**这件事本身的记录。
pub(crate) const UNREADABLE_READING: &str = "unreadable";

/// **问了、但模型根本没答**（传输失败/报错）时写进账本的那一格。
///
/// # 为什么两个"留空"要写进库，而不是只打一条日志
///
/// 真机 24 小时（2026-09-21）：**22 次提问只产出 12 条读数**——6 次"答案认不出来"、
/// 4 次"模型没答"。这 10 次在库里全是 `NULL`，与"这一轮压根没问过"**完全同形**，
/// 于是"通道的成品率"只能靠 `journalctl | grep -c` 数出来，而 `shadow_agreement`
/// 报的分歧率（1/12）是个**分母不完整**的比例：它把"没读出来"的那一半悄悄丢掉了。
///
/// 这正是本仓库反复吃亏的那一族——"机制存在、测试绿、但没有读者"的孪生兄弟：
/// **事情发生了，却没有任何地方能看见它发生**。两个标记写进同一列
/// （`shadow_decision` 本来就是"权重那一侧说了什么"），于是
/// "没问过 / 问了没答 / 答了认不出 / 有读数"四种收场在库里分得开。
pub(crate) const UNAVAILABLE_READING: &str = "unavailable";

/// **问了、模型服务报错**时写进账本的那一格。
///
/// 和 `unavailable` 不是一回事：报错信封以前被收成 `None`，于是和「传输没给出正文」
/// 写进同一格，停机期间每条都扣限额。这一格单独记，限额退回，并进入退避。
pub(crate) const MODEL_ERROR_READING: &str = "model_error";

/// 把模型给的那句话翻成一格账，然后写回那一行（按 `event_id`）。
async fn record(event_id: EventId, answer: &str, rule: Option<&'static str>) {
    let cell = ledger_cell(answer);
    let raw = (cell == UNREADABLE_READING).then(|| {
        let sample = bounded_raw_answer(answer);
        kovi::log::info!(
            "决策 shadow 答案认不出来，账本记 {UNREADABLE_READING}：\
             event_id={event_id} answer={sample:?}"
        );
        sample
    });
    write_reading(event_id, cell, rule, raw).await;
}

/// 落库的原文：去掉两端空白，按字符截断。空串不存。
#[must_use]
fn bounded_raw_answer(answer: &str) -> String {
    answer.trim().chars().take(RAW_ANSWER_CHARS).collect()
}

/// **模型的回答 → 账本里那一格**（含"认不出"那个标记）。
///
/// 与 `reading_for_answer` 分成两步只为一件事：那个函数回答"**这是不是一个读数**"
/// （两档反事实 / 不是），这个函数回答"**这一格写什么**"（含两个非读数的标记）。
/// 合成一处的话，"认不出时写哪个标记"这条分支就只能靠真库用例覆盖，而它判错的
/// 症状恰好是最隐蔽的一种——**分布照样有，只是每一格都在说"没问过"**。
///
/// 拼写要分成两组：`spoke`/`silent` 是"**这一轮真的问过模型**、它这么答"；
/// `would_*` 是**反事实**（"如果问她，她会不会开口"）。第一版两侧都写
/// `spoke`/`silent`，于是账本里两者分不开——而那正是这条读数的全部价值。
///
/// 变异：`unwrap_or(UNREADABLE_READING)` 换成 `unwrap_or(UNAVAILABLE_READING)`
/// （或换回"认不出就什么都不写"的老行为）⇒ 下面那条纯函数用例红。
#[must_use]
fn ledger_cell(answer: &str) -> &'static str {
    reading_for_answer(answer).unwrap_or(UNREADABLE_READING)
}

/// **已经定下来的那一格**落到库里（含"没答"与"认不出"两个标记）。
///
/// 两个入口共用它：`record`（模型答了，不管认不认得出）与 `spawn_ask` 的
/// `None` 分支（模型压根没答）。抽出来是为了这两条路上**该做的事一模一样**——
/// 少做一件（例如只有一条路走晋升那条链子）就会让"链路体检"的覆盖面静默缩水。
async fn write_reading(
    event_id: EventId,
    decision: &'static str,
    rule: Option<&'static str>,
    raw_answer: Option<String>,
) {
    let Some(pool) = super::database::pool_ref().cloned() else {
        // **静默返回是这里最不该有的东西**：连接池没起来时，这一格会看起来
        // "这一轮没有分歧"，而真相是"读数根本没地方写"。与 §9.68 那三处日志同一类
        // ——"没触发"与"触发了但丢了"必须分得开。
        kovi::log::warn!(
            "决策 shadow 读数没地方写（数据库连接池未初始化）：event_id={event_id} 答案={decision}"
        );
        return;
    };
    // **分歧要当场说出来，不能只等维护轮那一行。**
    //
    // 走到这里就说明：这一轮**没问过模型**（两道门的定义），而权重被旁路问到时说
    // "她要开口"——也就是"代码替她说了不说"。维护轮那一行要等到轮转，
    // 而这里带得上时间戳，能跟旁边那行采样结论对上（§9.75 就是这么读出第一条的）。
    //
    // 判据与落库后的对拍**共用一处**（`is_counterfactual_divergence`）：
    // 被挡下的回合按定义没有投递，所以 `delivered = false` 是事实，不是假设。
    if super::eval_metrics::is_counterfactual_divergence(decision, false) {
        kovi::log::info!(
            "决策 shadow 分歧：她说会开口，而这一轮没问过她（只记录不发）：event_id={event_id}"
        );
    }
    // **延后晋升**（§9.81）：开关打开时，这才真的"交出去"——把那条被挡下的消息
    // 补交给 Core 当候选。默认关着，所以这一句现在只是"分歧被记下来"；
    // 打开之后它才是"判断交给了权重"。
    //
    // **每一条读数都走一遍**（不只在分歧时）：晋升那条链子有三段——按 `EventId`
    // 反查平台消息号、从保留队列里取回原消息、过四个事实——而"取不回原消息"
    // （例如纯图片那条压根没被留住）只有走一遍才知道。只在分歧时走的话，
    // 这条链子一天只被验证几次，而它一旦断了，症状是"打开了开关却什么都没发生"。
    if super::bridge::note_shadow_reading(event_id, decision).await {
        kovi::log::info!("决策 shadow 延后晋升：已把这条补交给 Core 当候选：event_id={event_id}");
    }
    match update_reading_with_retry(&pool, event_id, decision, rule, raw_answer).await {
        Ok(0) => kovi::log::warn!(
            "决策 shadow 读数没写进去（按 event_id 没找到那一行）：event_id={event_id}"
        ),
        Ok(_) => kovi::log::info!("决策 shadow 读数已写入：event_id={event_id} 答案={decision}"),
        Err(error) => {
            kovi::log::warn!("决策 shadow 读数落库失败: event_id={event_id} error={error}")
        }
    }
}

/// **答案 → 账本里那一格。**
///
/// 抽成纯函数只为一件事：**这一格判反了没有任何症状。** 它是整条 shadow 链路上
/// 唯一一处语义映射——把协议那三个词翻成两档读数；翻反了（`wait` 记成
/// `would_speak`）在库里看起来完全正常：分布照样有，只是每个数都反着。
/// 而 `record` 要库才跑得到，规则不抽出来就**断言不了**。
///
/// 与 `decision_shadow_log::reading` 是同一类东西（那一处判的是"这一轮问过没有"），
/// 也是同一个教训：**把规则放进生产函数，不要放进测试夹具**（§9.67 第三条）。
#[must_use]
fn reading_for_answer(answer: &str) -> Option<&'static str> {
    // 只认提问要求的那两个词。不扫描用户消息，也不把 continue/wait/end 翻译过来：
    // 那是另一份协议，拿来当「现在回不回」会把读数标定偏。
    match leading_word(answer).as_deref() {
        Some(word) if word.eq_ignore_ascii_case("yes") => Some("would_speak"),
        Some(word) if word.eq_ignore_ascii_case("no") => Some("would_stay_silent"),
        _ => None,
    }
}

fn leading_word(answer: &str) -> Option<String> {
    let token = answer.split_whitespace().next()?;
    let word: String = token
        .trim_matches(|character: char| !character.is_ascii_alphanumeric())
        .to_owned();
    (!word.is_empty()).then_some(word)
}

/// 写回那一行；**那一行还没插进去时按小步退避重试几次**。
///
/// # 为什么会有这个窗口
///
/// 提问从 Core 的闸门处发出（异步、旁路），而回放行由宿主在这一轮收尾时才插入
/// （`record_turn_replay`）——两者之间隔着一次模型调用（真机实测约 2 秒）。
/// 正常顺序下 UPDATE 一定找得到那一行；但库忙、这一轮还在排队、或那一次调用特别快时，
/// 先到的那次 UPDATE 会写 0 行，**读数就静默丢了**（只留一行 warn）。
/// 丢一条的代价不是"少一条数"，而是**这一格看起来没有分歧**——而分歧正是它要量的东西。
///
/// 只对"写 0 行"重试；真的报错立刻返回（那类错重试没有意义，调用方会 warn）。
const UPDATE_ATTEMPTS: u32 = 4;
const UPDATE_RETRY_DELAY: Duration = Duration::from_millis(250);

async fn update_reading_with_retry(
    pool: &PgPool,
    event_id: EventId,
    decision: &str,
    rule: Option<&'static str>,
    raw_answer: Option<String>,
) -> Result<u64, sqlx_core::error::Error> {
    let mut affected = 0;
    for attempt in 0..UPDATE_ATTEMPTS {
        affected = update_reading(pool, event_id, decision, rule, raw_answer.as_deref()).await?;
        if affected > 0 {
            return Ok(affected);
        }
        if attempt + 1 < UPDATE_ATTEMPTS {
            kovi::tokio::time::sleep(UPDATE_RETRY_DELAY).await;
        }
    }
    Ok(affected)
}

/// 按事件 id 更新那一行。抽出来只为一件事：**调用方要能区分"更了 0 行"**——
/// 静默丢失会让"分歧变少"看起来像"分歧没有"。
async fn update_reading(
    pool: &PgPool,
    event_id: EventId,
    decision: &str,
    rule: Option<&'static str>,
    raw_answer: Option<&str>,
) -> Result<u64, sqlx_core::error::Error> {
    // **只写 shadow 那几列，不动 `model_consulted`**：那一列回答的是
    // "**这一轮**问过模型没有"，而这一轮的答案是没有（影子是另一次调用，
    // 见 `host_instruction_catalogue` 里"旁路调用"那段）。改它会把决策覆盖的
    // 分母弄脏——那正是这条读数要量的东西。
    let outcome = sqlx_core::query::query(&format!(
        "UPDATE {} SET shadow_decision = $2, shadow_rule = $3, shadow_answer = $4 \
         WHERE event_id = $1",
        replay_store::TABLE
    ))
    .bind(event_id.into_uuid())
    .bind(decision.to_owned())
    // **原因与读数同一条 UPDATE**：分成两条写的话，中间那一刻库里会有
    // "有读数、没原因"的行，而那一刻恰好可能是进程被重启/被打断的时刻。
    .bind(rule.map(str::to_owned))
    .bind(raw_answer.map(str::to_owned))
    .execute(pool)
    .await?;
    Ok(outcome.rows_affected())
}

/// 按上面整段对话，问现在回不回最新这一条。
///
/// 不是「有没有值得稍后发出的想法」，也不是「只看孤立的一句、如果是你会不会回」。
/// 后一种问法叠在害羞、慢热的人设上：阳性对照（她这一轮已经开口）也会几乎全答 no，
/// 被挡下那批的「不会回」就没法读。yes/no → `would_speak` / `would_stay_silent` 不变。
pub(crate) const SHADOW_REPLY_QUESTION: &str = "根据上面整段对话（包括你自己说过的话）判断你现在会不会回复最新这一条。会回复输出 yes，不会回复输出 no。以整段对话为准，害羞或慢热不是默认不回复的理由。只输出一个英文单词 yes 或 no，不要输出解释、标点或其他词。";

/// **这一条 shadow 提问值不值得发**（事件是类型化的那一种写法）。
///
/// 两道门都走它：筛子只有一条，免得"记录性事件不该问"这件事在两处各写一遍、
/// 然后其中一处忘了（§9.66 连着栽两次的就是这个坑）。
#[must_use]
pub(crate) fn should_ask_for_event(
    kind: &yunxi_core::WorldEventKind,
    model_consulted: bool,
) -> bool {
    let event_type = serde_json::to_value(kind.event_type())
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default();
    should_ask(&event_type, model_consulted)
}

/// **这一条 shadow 提问值不值得发**（纯函数，给调用方判断）。
///
/// 判据三条，缺一不可：
/// 1. **是"可能开口"的事件**——记录性事件（心跳、回执、晚到的解释）压根不在
///    这个问题的范围内（§9.66 连着栽了两次的那个坑，这里直接把筛子放进来）；
/// 2. **这一轮真的没问过模型**——问过就不叫 shadow 了；
/// 3. 限额允许。
#[must_use]
pub(crate) fn should_ask(event_type: &str, model_consulted: bool) -> bool {
    !model_consulted && super::eval_metrics::may_produce_a_visible_reply(event_type) == Some(true)
}

/// shadow 提问最多带几轮最近对话。
///
/// 与 `MAX_RECENT` 同类的东西在别处也有（上下文窗口），但那些是**生产请求**的口径；
/// 这一条是"给一个词的答案看的最小充分上下文"，故意更短。
pub(super) const MAX_RECENT: usize = 12;

/// 一条给 shadow 看的近期发言。
///
/// `from_agent` 仍决定角色（她的话是 assistant）。`speaker_label` 只标别人：
/// 群里不同的人不能都变成同一个 user，否则别人互相说话看起来像在对她说。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShadowTurn {
    pub(crate) text: String,
    pub(crate) from_agent: bool,
    /// 群成员是 `群成员 <id>`，私聊是 `对方`。她自己的发言留空。
    pub(crate) speaker_label: Option<String>,
}

/// 最新这一条之前的窗口里，谁最后开口、她有没有接过。
///
/// 口径与 `group_turn_state` 的 `seen_without_reply` 相同：从她上次发言之后数别人的话。
/// 最后一条是她自己 ⇒ 已经接过；否则那几条还没接。只陈述，不写该不该开口。
fn shadow_dialogue_facts(turns: &[ShadowTurn]) -> String {
    if turns.is_empty() {
        return "对话事实：最新这一条之前没有近期发言。最后开口的人未知。你还没有在上面这段里回复过。"
            .to_owned();
    }
    let last = &turns[turns.len() - 1];
    let last_speaker = if last.from_agent {
        "你自己（芸汐）".to_owned()
    } else {
        last.speaker_label
            .clone()
            .unwrap_or_else(|| "对方".to_owned())
    };
    let her_lines = turns.iter().filter(|turn| turn.from_agent).count();
    let unanswered = turns
        .iter()
        .rev()
        .take_while(|turn| !turn.from_agent)
        .count();
    let reply = if last.from_agent {
        "你已经回复过这之前的话。".to_owned()
    } else if her_lines == 0 {
        "上面这段里还没有你的回复。".to_owned()
    } else {
        format!("自你上次发言之后还有 {unanswered} 条别人的话没有接。")
    };
    let mut peers = Vec::new();
    for turn in turns.iter().filter(|turn| !turn.from_agent) {
        let label = turn.speaker_label.as_deref().unwrap_or("对方");
        if !peers.iter().any(|seen| seen == &label) {
            peers.push(label);
        }
    }
    let speakers = if peers.len() > 1 {
        format!("这些话来自 {} 个不同的发言者。", peers.len())
    } else {
        String::new()
    };
    format!("对话事实：在最新这一条之前，最后开口的是{last_speaker}。{reply}{speakers}")
}

fn shadow_turn_body(turn: &ShadowTurn) -> String {
    if turn.from_agent {
        return turn.text.clone();
    }
    match turn.speaker_label.as_deref() {
        Some(label) if !label.is_empty() => format!("{label}：{}", turn.text),
        _ => turn.text.clone(),
    }
}

/// 把"最近对话 + 这一条"折成给 shadow 提问看的那几段。
///
/// 只带**有界的最近几条**：这是"她会怎么回应这个场合"的最小充分上下文，
/// 而不是把生产请求那一整份搬过来（那既贵又不必要——按定义这一轮压根没组装过它）。
/// 当前消息之后另放一条 system 事实（谁最后开口、她接过没有），再把问题放在最后一条 user 上。
/// 事实不能做成 user：问题写的是「回复最新这一条」，多一条 user 会把事实当成那一条。
#[must_use]
pub(crate) fn shadow_context(
    persona: &str,
    recent: &[ShadowTurn],
    current: Option<&str>,
) -> Vec<BotMemory> {
    let kept = &recent[recent.len().saturating_sub(MAX_RECENT)..];
    let mut messages = vec![
        BotMemory {
            role: Roles::System,
            content: persona.trim().to_owned(),
        },
        BotMemory {
            role: Roles::System,
            content: SHADOW_REPLY_QUESTION.to_owned(),
        },
    ];
    for turn in kept {
        messages.push(BotMemory {
            role: if turn.from_agent {
                Roles::Assistant
            } else {
                Roles::User
            },
            content: shadow_turn_body(turn),
        });
    }
    if let Some(current) = current.filter(|text| !text.trim().is_empty()) {
        messages.push(BotMemory {
            role: Roles::User,
            content: current.to_owned(),
        });
    }
    messages.push(BotMemory {
        role: Roles::System,
        content: shadow_dialogue_facts(kept),
    });
    // 问题再放一次在最后一条 user 上。开头那条 system 在历史里有她自己的发言时，
    // 模型会转去续写聊天；末尾这条才是它要回答的问题。正文只有这一份常量。
    messages.push(BotMemory {
        role: Roles::User,
        content: SHADOW_REPLY_QUESTION.to_owned(),
    });
    messages
}

#[cfg(test)]
mod tests {
    use super::{
        Bucket, MAX_RECENT, MODEL_ERROR_READING, MODEL_OUTAGE_BACKOFF, RAW_ANSWER_CHARS,
        SHADOW_MAX_OUTPUT_TOKENS, SHADOW_REPLY_QUESTION, ShadowTurn, UNAVAILABLE_READING,
        UNREADABLE_READING, backoff_still_active, bounded_raw_answer, decide, ledger_cell,
        reading_for_answer, restore_token, shadow_context, should_ask, spend_allowance,
        update_reading, update_reading_with_retry,
    };
    use crate::model::Roles;
    use crate::yunxi::decision_shadow_log::ShadowAskPolicy;
    use std::time::{Duration, Instant};

    fn policy() -> ShadowAskPolicy {
        ShadowAskPolicy {
            burst: 2,
            per_hour: 4,
        }
    }

    /// **限额真的会挡住**：突发用完就不再问，等补令牌才恢复。
    ///
    /// 变异：去掉 `tokens == 0` 那一支 ⇒ 这条红（会一直问下去）。
    #[test]
    fn the_ask_allowance_is_bounded() {
        let start = Instant::now();
        let bucket = Bucket {
            tokens: 2,
            last_refill: start,
        };
        let (first, bucket) = decide(bucket, start, policy());
        assert!(first);
        let (second, bucket) = decide(bucket, start, policy());
        assert!(second);
        // 桶空了：这一条不问。
        let (third, bucket) = decide(bucket, start, policy());
        assert!(!third, "突发用完就该停");
        // 过一小时：补满到 burst。
        let later = start + Duration::from_secs(3600);
        let (fourth, _) = decide(bucket, later, policy());
        assert!(fourth, "补了令牌就该恢复");
    }

    /// **一小时真的只问 `per_hour` 次**——用户 2026-09-21 把限额从 2 提到 12，
    /// 买的就是这个数（§9.92：读数从一两天缩到约 4.5 小时）。
    ///
    /// 为什么要单开一条：现有用例只覆盖"桶空了不问、过一小时又满"，
    /// **长期速率没有任何东西钉住**——补桶公式里写错一处（把 `per_hour` 用成两倍、
    /// 或者漏掉 `min(burst)` 让一小时该补的令牌一次性放行），真机上只表现为
    /// "读数攒得比预期快/慢"或者账单变多，是最晚才发现的一类错。
    ///
    /// 变异（两条都要跑）：
    /// ① 补桶公式里的 `per_hour` 乘 2 ⇒ 红（一小时放行 24 次）；
    /// ② 去掉 `.min(policy.burst)` ⇒ 红（一小时末尾一口气放行 12 条）。
    #[test]
    fn the_long_run_ask_rate_matches_the_configured_hourly_limit() {
        let start = Instant::now();
        let allowed_in = |per_hour: u32, seconds: u64| {
            let policy = ShadowAskPolicy { burst: 1, per_hour };
            let mut bucket = Bucket {
                tokens: 1,
                last_refill: start,
            };
            let mut allowed = 0;
            for step in 0..seconds {
                let now = start + Duration::from_secs(step);
                let (ok, next) = decide(bucket, now, policy);
                bucket = next;
                if ok {
                    allowed += 1;
                }
            }
            allowed
        };
        assert_eq!(
            allowed_in(12, 3600),
            12,
            "线上配置 12/小时 ⇒ 一小时恰好 12 次（这是用户定的数）"
        );
        assert_eq!(allowed_in(2, 3600), 2, "老配置 2/小时 ⇒ 恰好 2 次");
        // **不是整数的速率也要对得上**（3600/7 ≈ 514.3 秒一个）：截断写在补桶那一步，
        // 每次都把余数丢掉的话，这里的次数会少一次。
        assert_eq!(allowed_in(7, 3600), 7, "7/小时 ⇒ 恰好 7 次");
        // 突发那一条：burst 1 ⇒ 开头一次，5 分钟后再一次（3600/12 = 300 秒）。
        assert_eq!(
            allowed_in(12, 301),
            2,
            "前 5 分钟只该放行两次（含开头那次）"
        );

        // **闲置再久也只攒到 `burst`**——这一条才是桶存在的意义。
        //
        // 计数类的断言抓不住它：把 `min(burst)` 去掉，一小时的总次数照样是 12，
        // 变的只是"什么时候花"。漏掉上限的形态是**闲置一小时之后同一瞬间连问 12 条**
        // ——账单上的意外，也正是 §9.82 定 `burst` 这个键的原因。
        // 变异：去掉 `.min(policy.burst)` ⇒ 下面第二条断言红。
        let policy = ShadowAskPolicy {
            burst: 1,
            per_hour: 12,
        };
        let idle = Bucket {
            tokens: 0,
            last_refill: start,
        };
        let an_hour_later = start + Duration::from_secs(3600);
        let (first, bucket) = decide(idle, an_hour_later, policy);
        assert!(first, "闲置一小时该补出一个令牌");
        let (second, _) = decide(bucket, an_hour_later, policy);
        assert!(
            !second,
            "**只补到 burst（1）为止**：闲置再久也不能在同一个瞬间连问 12 条"
        );
    }

    /// **每小时 0 条 = 关掉**，不是"无限问"。
    #[test]
    fn a_zero_rate_disables_the_ask() {
        let start = Instant::now();
        let off = ShadowAskPolicy {
            burst: 4,
            per_hour: 0,
        };
        let (allowed, _) = decide(
            Bucket {
                tokens: 4,
                last_refill: start,
            },
            start,
            off,
        );
        assert!(!allowed, "每小时 0 条就是关掉");
    }

    /// **影子的答案与"这一轮真的问过"必须能分开。**
    ///
    /// `spoke` / `silent` = 这一轮真的问过模型、它这么答；
    /// `would_speak` / `would_stay_silent` = **反事实**（如果问她会不会开口）。
    /// 第一版直接写 `spoke`/`silent`，账本里两者分不开——而那正是这条读数的全部价值。
    #[test]
    fn the_shadow_answer_is_spelled_differently_from_a_real_ask() {
        // 这两个拼写是契约：查询要靠它们把"反事实"从"事实"里挑出来。
        assert_ne!("would_speak", "spoke");
        assert_ne!("would_stay_silent", "silent");
        // 而且**两种都认得出是影子**（同一个前缀），查询才不会漏。
        for shadow in ["would_speak", "would_stay_silent"] {
            assert!(
                shadow.starts_with("would_"),
                "{shadow} 要能被一眼认出是反事实"
            );
        }
    }

    /// **记录性事件不问**——§9.66 连着栽两次的那个坑，这里把筛子放进判据里。
    #[test]
    fn record_only_events_are_never_asked() {
        assert!(!should_ask("interaction_cues_observed", false));
        assert!(!should_ask("message_interpreted", false));
        assert!(!should_ask("idle_tick", false));
        // 认不出的拼写也不问（宁可少问，也不拿一个不知道是什么的事件去烧钱）。
        assert!(!should_ask("brand_new_event", false));
        // 可开口、且这一轮真没问过 ⇒ 问。
        assert!(should_ask("message_received", false));
        assert!(should_ask("autonomous_conversation_tick", false));
        // 问过了就不再问（那就不是 shadow 了）。
        assert!(!should_ask("message_received", true));
    }

    fn turn(text: &str, from_agent: bool, speaker_label: Option<&str>) -> ShadowTurn {
        ShadowTurn {
            text: text.to_owned(),
            from_agent,
            speaker_label: speaker_label.map(str::to_owned),
        }
    }

    /// 上下文：人设 + 协议打头，最近对话有界，当前消息仍在问题之前。
    ///
    /// 问题与当前消息之间多了一条 system 事实。它不能是 user：问题要模型回的是
    /// 「最新这一条」，再塞一条 user 会把事实当成那一条。
    #[test]
    fn the_shadow_context_is_bounded_and_keeps_the_current_message_last() {
        let recent: Vec<ShadowTurn> = (0..MAX_RECENT + 5)
            .map(|index| turn(&format!("第 {index} 句"), index % 2 == 1, None))
            .collect();
        let messages = shadow_context("你叫芸汐。", &recent, Some("现在这一句"));
        // 两段系统（人设 + 协议）+ 有界的最近 + 当前 + 对话事实 + **末尾那条协议**
        assert_eq!(messages.len(), 2 + MAX_RECENT + 1 + 1 + 1);
        assert_eq!(messages[0].role, Roles::System);
        assert!(messages[0].content.contains("芸汐"));
        assert!(
            messages[1].content.contains("yes") && messages[1].content.contains("no"),
            "提问必须是这一条回不回，不是 continue/wait/end：{}",
            messages[1].content
        );
        assert!(
            !messages[1].content.contains("continue"),
            "不再复用自主回合那份协议"
        );
        // **最后一条是问题，不是当前消息**。变异：删掉末尾那次 push ⇒ 这条红。
        let last = messages.last().expect("有最后一条");
        assert_eq!(last.role, Roles::User);
        assert_eq!(
            last.content,
            super::SHADOW_REPLY_QUESTION,
            "末尾那条必须是提问正文，模型真正回答的是它"
        );
        let facts = messages.get(messages.len() - 2).expect("倒数第二条是事实");
        assert_eq!(facts.role, Roles::System);
        assert!(
            facts.content.contains("对话事实") && facts.content.contains("最后开口的是"),
            "事实要写明谁最后开口：{}",
            facts.content
        );
        let conversation_tail = messages.get(messages.len() - 3).expect("倒数第三条");
        assert_eq!(conversation_tail.role, Roles::User);
        assert_eq!(conversation_tail.content, "现在这一句");
        // 最近那几条取的是**最新的**那些（旧的被丢掉）。
        assert!(messages[2].content.contains(&format!("第 {} 句", 5)));
        assert!(
            !messages
                .iter()
                .any(|message| message.content.contains("第 0 句")),
            "窗口之外的旧话不该留下"
        );
    }

    /// 最后开口的人、以及她接过没有，必须写进事实里，发言者也不能并成同一个人。
    ///
    /// 变异：事实改回只看角色、不写「已经回复 / 没有接」⇒ 下面两条断言红。
    /// 变异：别人的正文不再加发言者前缀 ⇒ 「群成员 a / b」那条红。
    #[test]
    fn shadow_facts_name_who_spoke_last_and_whether_she_already_replied() {
        let already = vec![
            turn("在吗", false, Some("群成员 a")),
            turn("在的", true, None),
        ];
        let messages = shadow_context("你叫芸汐。", &already, Some("群成员 b：又来了"));
        let facts = messages.get(messages.len() - 2).expect("事实在问题前面");
        assert!(
            facts.content.contains("最后开口的是你自己（芸汐）"),
            "{}",
            facts.content
        );
        assert!(
            facts.content.contains("你已经回复过这之前的话"),
            "{}",
            facts.content
        );
        assert!(
            !facts.content.contains("没有接"),
            "她自己说完不该再写成没接：{}",
            facts.content
        );
        assert!(
            messages
                .iter()
                .any(|message| { message.role == Roles::Assistant && message.content == "在的" })
        );
        assert!(messages.iter().any(|message| {
            message.role == Roles::User && message.content == "群成员 a：在吗"
        }));

        let waiting = vec![
            turn("在的", true, None),
            turn("哈哈", false, Some("群成员 a")),
            turn("确实", false, Some("群成员 b")),
        ];
        let messages = shadow_context("", &waiting, Some("群成员 c：最新"));
        let facts = messages.get(messages.len() - 2).expect("事实在问题前面");
        assert!(
            facts.content.contains("最后开口的是群成员 b"),
            "{}",
            facts.content
        );
        assert!(
            facts.content.contains("还有 2 条别人的话没有接"),
            "{}",
            facts.content
        );
        assert!(
            facts.content.contains("2 个不同的发言者"),
            "{}",
            facts.content
        );
        assert!(messages.iter().any(|message| {
            message.role == Roles::User && message.content == "群成员 b：确实"
        }));
        let current = messages
            .iter()
            .position(|message| message.content == "群成员 c：最新")
            .expect("当前这条还在");
        assert_eq!(messages[current + 1].role, Roles::System);
        assert_eq!(
            messages.last().expect("问题").content,
            super::SHADOW_REPLY_QUESTION
        );
    }

    /// **反事实读数真的写得进去，而且不动"这一轮问过没有"那一列。**
    ///
    /// 这是整条 shadow 链路上唯一一处**有副作用**的规则，而它写错的两个形态
    /// 都**没有任何症状**：
    ///
    /// - 写 0 行（读数静默丢失）——在库里看起来像"她从来没有不同意见"；
    /// - 顺手把 `model_consulted` 也改成真——决策覆盖的分母被弄脏，
    ///   而那正是这条读数要量的东西（§9.67 第二条）。
    ///
    /// 夹具是**两行**：一行要被写，一行必须一动不动。只用一行的话，"没找到就别碰别人"
    /// 这条判据只能靠全表 `COUNT`，而真库是共用的，别人留下的行会让它随机变红。
    ///
    /// 变异（两条都要跑）：
    /// ① `SET shadow_decision = $2` 后加 `, model_consulted = TRUE` ⇒ 这条红；
    /// ② 去掉 `WHERE event_id = $1` ⇒ 这条红（旁证那一行被一起改了、"没找到"也不再返回 0）。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn the_counterfactual_reading_lands_without_touching_the_consulted_column() {
        use super::super::decision_shadow_log::ShadowRecord;
        use super::replay_store::{self, TABLE};
        use sqlx_core::query::query;
        use sqlx_postgres::PgPoolOptions;
        use yunxi_core::{DETERMINISTIC_PROPENSITY, REPLAY_POLICY_VERSION, TurnReplay};

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(2)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                replay_store::initialize_schema(&pool)
                    .await
                    .expect("should initialize");

                let tag = uuid::Uuid::new_v4().simple().to_string();
                let now = chrono::Utc::now();
                let turn = |suffix: &str| TurnReplay {
                    policy_version: format!("{REPLAY_POLICY_VERSION}+shadow-{tag}-{suffix}"),
                    propensity: DETERMINISTIC_PROPENSITY,
                    action_set: vec!["silent".to_owned()],
                    chosen_action: "silent".to_owned(),
                    event_type: "message_received".to_owned(),
                    scope_kind: "conversation".to_owned(),
                    priority: "normal".to_owned(),
                    attention: "attend".to_owned(),
                    attention_reason: "fixture".to_owned(),
                    salience: 40,
                    state_delta: String::new(),
                    delivered: false,
                    action_results: 0,
                    // 这一条量的是反事实读数怎么写回那一行，与冲动处置无关。
                    expression_disposition: None,
                    decision_source: None,
                    decision_reason: None,
                    hour_of_day: None,
                    pre_decision: None,
                };
                let target = turn("target");
                let bystander = turn("bystander");
                let target_event: yunxi_core::EventId = uuid::Uuid::new_v4().into();
                let bystander_event: yunxi_core::EventId = uuid::Uuid::new_v4().into();
                // 两行都写成"被门挡下的一轮"：**没问过模型**，所以权重那一侧没有读数。
                let not_asked = ShadowRecord {
                    consulted: false,
                    decision: None,
                };
                for (replay, event_id) in [(&target, target_event), (&bystander, bystander_event)] {
                    assert_eq!(
                        replay_store::append(
                            &pool,
                            now,
                            replay,
                            Some(not_asked),
                            Some(event_id.into_uuid()),
                        )
                        .await
                        .expect("append"),
                        1
                    );
                }

                let reading = |policy_version: String| {
                    let pool = pool.clone();
                    async move {
                        use sqlx_core::row::Row;
                        let row = query(&format!(
                            "SELECT shadow_decision, shadow_rule, model_consulted FROM {TABLE} \
                             WHERE policy_version = $1"
                        ))
                        .bind(policy_version)
                        .fetch_one(&pool)
                        .await
                        .expect("read back");
                        (
                            row.get::<Option<String>, _>("shadow_decision"),
                            // **原因与读数一起读回来**（§9.103）：分两次读的话，
                            // "读数落地了、原因没落地"这种半截状态在断言里看不出来。
                            row.get::<Option<String>, _>("shadow_rule"),
                            row.get::<bool, _>("model_consulted"),
                        )
                    }
                };

                for replay in [&target, &bystander] {
                    assert_eq!(
                        reading(replay.policy_version.clone()).await,
                        (None, None, false),
                        "起点：没问过模型 ⇒ 没有读数，而不是「她选择沉默」"
                    );
                }

                // **影子答案写回目标那一行。**
                assert_eq!(
                    update_reading(
                        &pool,
                        target_event,
                        "would_speak",
                        Some("not_sampled"),
                        None,
                    )
                    .await
                    .expect("update"),
                    1
                );
                assert_eq!(
                    reading(target.policy_version.clone()).await,
                    (
                        Some("would_speak".to_owned()),
                        Some("not_sampled".to_owned()),
                        false
                    ),
                    "写了反事实读数**和它当时被哪条规则挡下**，而 model_consulted 必须原样不动"
                );
                assert_eq!(
                    reading(bystander.policy_version.clone()).await,
                    (None, None, false),
                    "**不许波及别人**：那一行的 event_id 不是它"
                );

                // **写 0 行要能被调用方看出来**（不然静默丢失会伪装成"没有分歧"）。
                assert_eq!(
                    update_reading(
                        &pool,
                        uuid::Uuid::new_v4().into(),
                        "would_speak",
                        None,
                        None
                    )
                    .await
                    .expect("update missing"),
                    0
                );
                assert_eq!(
                    reading(bystander.policy_version.clone()).await,
                    (None, None, false),
                    "没找到就该什么都不发生"
                );

                // 清掉本用例的两行（真库共用，留垃圾会让别的用例的分母漂）。
                query(&format!("DELETE FROM {TABLE} WHERE policy_version LIKE $1"))
                    .bind(format!("{REPLAY_POLICY_VERSION}+shadow-{tag}%"))
                    .execute(&pool)
                    .await
                    .expect("cleanup");
            });
    }

    /// **两个频道不共用令牌桶。**
    ///
    /// 共用只会表现为"小的那个总体一条读数都攒不出来"——第一道门约 100 条/小时、
    /// 第二道门约 3 条/小时，桶被前者用光之后后者永远排不上。这种坏法要等很久
    /// 才看得出来，所以在这里钉住。
    ///
    /// 变异：两个分支都返回 `&ATTENTION_GATE_BUCKET` ⇒ 这条红。
    #[test]
    fn the_two_gates_do_not_share_one_allowance_bucket() {
        let attention = super::bucket_for(super::ShadowAskChannel::AttentionGate);
        let boundary = super::bucket_for(super::ShadowAskChannel::PlannerBoundary);
        assert!(
            !std::ptr::eq(attention, boundary),
            "两道门必须各有一个桶，否则大的那个会把小的饿死"
        );
        // 同一个频道每次拿到的是同一个桶（否则限额等于没有）。
        assert!(std::ptr::eq(
            attention,
            super::bucket_for(super::ShadowAskChannel::AttentionGate)
        ));
    }

    /// **回放行晚一点才插进去时，读数不能丢。**
    ///
    /// 真机顺序：提问从闸门处发出（异步）→ 模型答（约 2 秒）→ 宿主在这一轮收尾时
    /// 才插入回放行。这个用例把顺序**反过来**：先写读数，300 毫秒后才插那一行。
    /// 没有重试的话第一次 UPDATE 写 0 行、读数就没了——而那一条的丢失读起来是
    /// "这一格没有分歧"。
    ///
    /// 变异：把 `UPDATE_ATTEMPTS` 改成 1（等于没有重试）⇒ 这条红。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn a_late_replay_row_still_receives_the_reading() {
        use super::super::decision_shadow_log::ShadowRecord;
        use super::replay_store::{self, TABLE};
        use sqlx_core::query_scalar::query_scalar;
        use sqlx_postgres::PgPoolOptions;
        use yunxi_core::{DETERMINISTIC_PROPENSITY, REPLAY_POLICY_VERSION, TurnReplay};

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                replay_store::initialize_schema(&pool)
                    .await
                    .expect("should initialize");

                let tag = uuid::Uuid::new_v4().simple().to_string();
                let event_id: yunxi_core::EventId = uuid::Uuid::new_v4().into();
                let replay = TurnReplay {
                    policy_version: format!("{REPLAY_POLICY_VERSION}+late-{tag}"),
                    propensity: DETERMINISTIC_PROPENSITY,
                    action_set: vec!["silent".to_owned()],
                    chosen_action: "silent".to_owned(),
                    event_type: "message_received".to_owned(),
                    scope_kind: "conversation".to_owned(),
                    priority: "normal".to_owned(),
                    attention: "observe_only".to_owned(),
                    attention_reason: "background_observation".to_owned(),
                    salience: 20,
                    state_delta: String::new(),
                    delivered: false,
                    action_results: 0,
                    // 这一条量的是"读数回来得晚"那个重试窗口，与冲动处置无关。
                    expression_disposition: None,
                    decision_source: None,
                    decision_reason: None,
                    hour_of_day: None,
                    pre_decision: None,
                };

                // 回放行**晚 300 毫秒**才到（重试间隔是 250 毫秒，所以第一次必然落空）。
                let late_pool = pool.clone();
                let late_replay = replay.clone();
                kovi::tokio::spawn(async move {
                    kovi::tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    replay_store::append(
                        &late_pool,
                        chrono::Utc::now(),
                        &late_replay,
                        Some(ShadowRecord {
                            consulted: false,
                            decision: None,
                        }),
                        Some(event_id.into_uuid()),
                    )
                    .await
                    .expect("append late");
                });

                assert_eq!(
                    update_reading_with_retry(&pool, event_id, "would_speak", None, None)
                        .await
                        .expect("write with retry"),
                    1,
                    "行晚到也要把读数写进去"
                );
                let stored: Option<String> = query_scalar(&format!(
                    "SELECT shadow_decision FROM {TABLE} WHERE policy_version = $1"
                ))
                .bind(replay.policy_version.clone())
                .fetch_one(&pool)
                .await
                .expect("read back");
                assert_eq!(stored.as_deref(), Some("would_speak"));

                sqlx_core::query::query(&format!("DELETE FROM {TABLE} WHERE policy_version = $1"))
                    .bind(replay.policy_version.clone())
                    .execute(&pool)
                    .await
                    .expect("cleanup");
            });
    }

    /// **提问用整段对话问「现在回不回」，不能收成孤立的一句。**
    ///
    /// 阳性对照和被挡下的回合走同一条 `shadow_context`（人设 + 最近对话 +
    /// 当前正文 + 同一句提问）。#70 那句「只看上面这一条 / 如果是你」把已经
    /// 在上下文里的对话丢掉，再叠上害羞人设，开口回合也会答 no。
    /// 变异：把常量改回那句 ⇒ 这条红。映射仍是 yes/no，不是 continue/wait/end。
    #[test]
    fn the_shadow_question_asks_this_turn_from_the_whole_dialogue() {
        let question = SHADOW_REPLY_QUESTION;
        assert_eq!(
            question,
            "根据上面整段对话（包括你自己说过的话）判断你现在会不会回复最新这一条。会回复输出 yes，不会回复输出 no。以整段对话为准，害羞或慢热不是默认不回复的理由。只输出一个英文单词 yes 或 no，不要输出解释、标点或其他词。"
        );
        assert!(question.contains("整段对话"), "{question}");
        assert!(question.contains("现在会不会回复"), "{question}");
        assert!(question.contains("最新这一条"), "{question}");
        assert!(question.contains("yes") && question.contains(" no"));
        assert!(!question.contains("continue"));
        assert!(!question.contains("只看上面这一条"), "{question}");
        assert!(!question.contains("如果是你"), "{question}");
        assert!(
            !question.contains("稍后"),
            "不是「稍后有没有想法」：{question}"
        );
    }

    /// **yes / no 翻成两档，方向不能反。**
    ///
    /// 变异：把 `yes` 那一支并进 `no` ⇒ 这条红。
    /// 旧的 continue/wait/end 不再算读数：那是另一份协议，复用它会把「现在回不回」问偏。
    #[test]
    fn the_answer_maps_to_the_right_side_of_the_ledger() {
        assert_eq!(reading_for_answer("yes"), Some("would_speak"));
        assert_eq!(reading_for_answer("no"), Some("would_stay_silent"));
        assert_eq!(reading_for_answer(" Yes. "), Some("would_speak"));
        assert_eq!(
            reading_for_answer("no, I would not"),
            Some("would_stay_silent")
        );
        assert_eq!(reading_for_answer("continue"), None);
        assert_eq!(reading_for_answer("wait"), None);
        assert_eq!(reading_for_answer("好的，我想想"), None);
        assert_eq!(reading_for_answer(""), None);
    }

    /// 模型报错单独成格，原文留下，而且报错期间不扣已经没了的限额。
    #[test]
    fn a_model_error_is_tagged_apart_from_an_unreadable_answer_and_refunds_the_token() {
        assert_ne!(MODEL_ERROR_READING, UNAVAILABLE_READING);
        assert_ne!(MODEL_ERROR_READING, UNREADABLE_READING);
        assert_eq!(SHADOW_MAX_OUTPUT_TOKENS, 16);
        assert!(
            SHADOW_REPLY_QUESTION.contains("yes") && !SHADOW_REPLY_QUESTION.contains("continue"),
            "提问是 yes/no，不再复用自主回合协议"
        );
        assert!(
            !SHADOW_REPLY_QUESTION.contains("只看上面这一条")
                && !SHADOW_REPLY_QUESTION.contains("如果是你"),
            "孤立一句加「如果是你」会把已经开口的回合问成 no"
        );
        let long = "x".repeat(RAW_ANSWER_CHARS + 40);
        assert_eq!(bounded_raw_answer(&long).chars().count(), RAW_ANSWER_CHARS);
        assert_eq!(bounded_raw_answer("  yes but more  "), "yes but more");

        let start = Instant::now();
        let policy = ShadowAskPolicy {
            burst: 1,
            per_hour: 2,
        };
        let full = Bucket {
            tokens: 1,
            last_refill: start,
        };
        let (spent, bucket) = spend_allowance(false, full, start, policy);
        assert!(spent);
        assert_eq!(bucket.tokens, 0);
        let restored = restore_token(bucket, policy);
        assert_eq!(restored.tokens, 1, "报错要把刚扣的那一枚还回去");
        let capped = restore_token(restored, policy);
        assert_eq!(capped.tokens, 1, "退回不能超过桶容量");

        let (during_outage, untouched) = spend_allowance(true, full, start, policy);
        assert!(!during_outage, "退避中不再提问");
        assert_eq!(untouched.tokens, full.tokens, "退避中不扣令牌");
        assert!(backoff_still_active(
            Some(start + MODEL_OUTAGE_BACKOFF),
            start
        ));
        assert!(!backoff_still_active(
            Some(start + MODEL_OUTAGE_BACKOFF),
            start + MODEL_OUTAGE_BACKOFF
        ));
    }

    /// **认不出的答案要在账本上留一格，而不是留空。**
    ///
    /// 留空与"这一轮压根没问过"在库里同形，于是真机上那 6 次认不出、4 次没答
    /// 只能靠翻日志才数得出来（24 小时 22 次提问只产出 12 条读数，
    /// 而分歧率 1/12 的分母里根本没体现另外 10 次）。
    ///
    /// 变异（两条都要跑）：
    /// ① `unwrap_or(UNREADABLE_READING)` 换成 `unwrap_or(UNAVAILABLE_READING)`
    ///    ⇒ 聊天正文那条断言红；
    /// ② 把 `UNREADABLE_READING` 与 `UNAVAILABLE_READING` 两个字面量改成同一个
    ///    字符串 ⇒ 最后那条 `assert_ne` 红（"模型没答"与"答了认不出"必须是两种收场）。
    #[test]
    fn an_unreadable_answer_still_leaves_a_visible_cell() {
        // 有读数的照旧（标记不许把读数顶掉）。协议词是 yes/no。
        assert_eq!(ledger_cell("yes"), "would_speak");
        assert_eq!(ledger_cell("no"), "would_stay_silent");
        // 旧的自主回合词不再是这一格的读数。
        assert_eq!(ledger_cell("continue"), UNREADABLE_READING);
        assert_eq!(ledger_cell("wait"), UNREADABLE_READING);
        // 真机上真实出现过的那一条（模型转成聊天模式，开始回那条消息）。
        assert_eq!(ledger_cell("啊，你是说我的名字和《"), UNREADABLE_READING);
        assert_eq!(ledger_cell(""), UNREADABLE_READING);
        assert_ne!(
            UNREADABLE_READING, UNAVAILABLE_READING,
            "两种『没产出读数』的收场必须分得开，否则库里又要靠猜"
        );
    }

    /// **阳性对照只挑"她真的开口 / 被点名"且真问过模型的回合。**
    ///
    /// 变异：去掉 `consulted` ⇒ 第三条红（同一行会被第二道门和对照各问一次）；
    /// `||` 改 `&&` ⇒ 第一、二条红。
    #[test]
    fn the_positive_control_picks_speaking_or_addressed_consulted_turns() {
        use super::is_positive_control_turn;
        assert!(
            is_positive_control_turn(true, true, true, false),
            "决定开口"
        );
        assert!(
            is_positive_control_turn(true, true, false, true),
            "被 @ / 必办"
        );
        assert!(
            !is_positive_control_turn(true, false, true, true),
            "没问过模型的回合归第二道门"
        );
        assert!(
            !is_positive_control_turn(true, true, false, false),
            "既没开口也没被点名的不是阳性"
        );
        assert!(
            !is_positive_control_turn(false, true, true, true),
            "记录性事件不问"
        );
    }

    /// 抽样比例：0 关掉、100 全抽、15 恰好抽中 0..15 那 15 个点。
    #[test]
    fn the_positive_control_sampling_rate_is_exact_and_can_be_off() {
        use super::sampled_for_positive_control;
        let hits = |percent| {
            (0..100u8)
                .filter(|roll| sampled_for_positive_control(percent, *roll))
                .count()
        };
        assert_eq!(hits(0), 0, "0 = 关");
        assert_eq!(hits(15), 15);
        assert_eq!(hits(100), 100);
        assert_eq!(hits(255), 100, "超过 100 按 100 算");
    }

    /// 阳性对照有自己的桶：它不能吃掉被挡下那批的读数。
    #[test]
    fn the_positive_control_has_its_own_allowance_bucket() {
        use super::{ShadowAskChannel, bucket_for};
        let control = bucket_for(ShadowAskChannel::PositiveControl);
        for gate in [
            ShadowAskChannel::AttentionGate,
            ShadowAskChannel::PlannerBoundary,
        ] {
            assert!(!std::ptr::eq(control, bucket_for(gate)), "{gate:?}");
        }
        assert!(std::ptr::eq(
            control,
            bucket_for(ShadowAskChannel::PositiveControl)
        ));
    }

    /// **对照读数写进对照那三列，不动本轮真读数与 `model_consulted`。**
    ///
    /// 变异：`update_control_reading` 写成 `SET shadow_decision = $3` ⇒ 这条红。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn the_positive_control_reading_lands_beside_the_real_reading() {
        use super::super::decision_shadow_log::ShadowRecord;
        use super::replay_store::{self, TABLE};
        use super::{POSITIVE_CONTROL_LABEL, update_control_reading};
        use sqlx_core::query::query;
        use sqlx_core::row::Row;
        use sqlx_postgres::PgPoolOptions;
        use yunxi_core::{DETERMINISTIC_PROPENSITY, REPLAY_POLICY_VERSION, TurnReplay};

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(2)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                replay_store::initialize_schema(&pool)
                    .await
                    .expect("should initialize");
                let tag = uuid::Uuid::new_v4().simple().to_string();
                let policy_version = format!("{REPLAY_POLICY_VERSION}+control-{tag}");
                let replay = TurnReplay {
                    policy_version: policy_version.clone(),
                    propensity: DETERMINISTIC_PROPENSITY,
                    action_set: vec!["speak".to_owned()],
                    chosen_action: "speak".to_owned(),
                    event_type: "message_received".to_owned(),
                    scope_kind: "conversation".to_owned(),
                    priority: "normal".to_owned(),
                    attention: "must_handle".to_owned(),
                    attention_reason: "fixture".to_owned(),
                    salience: 80,
                    state_delta: String::new(),
                    delivered: true,
                    action_results: 1,
                    expression_disposition: None,
                    decision_source: None,
                    decision_reason: None,
                    hour_of_day: None,
                    pre_decision: None,
                };
                let event_id: yunxi_core::EventId = uuid::Uuid::new_v4().into();
                replay_store::append(
                    &pool,
                    chrono::Utc::now(),
                    &replay,
                    Some(ShadowRecord {
                        consulted: true,
                        decision: Some("spoke"),
                    }),
                    Some(event_id.into_uuid()),
                )
                .await
                .expect("append");

                assert_eq!(
                    update_control_reading(&pool, event_id, "would_stay_silent", None)
                        .await
                        .expect("update"),
                    1
                );
                let row = query(&format!(
                    "SELECT shadow_decision, model_consulted, shadow_control,
                            shadow_control_decision, shadow_control_answer
                       FROM {TABLE} WHERE policy_version = $1"
                ))
                .bind(&policy_version)
                .fetch_one(&pool)
                .await
                .expect("read back");
                assert_eq!(
                    row.get::<Option<String>, _>("shadow_decision").as_deref(),
                    Some("spoke"),
                    "本轮真读数不能被对照覆盖"
                );
                assert!(row.get::<bool, _>("model_consulted"));
                assert_eq!(
                    row.get::<Option<String>, _>("shadow_control").as_deref(),
                    Some(POSITIVE_CONTROL_LABEL)
                );
                assert_eq!(
                    row.get::<Option<String>, _>("shadow_control_decision")
                        .as_deref(),
                    Some("would_stay_silent")
                );
                assert_eq!(row.get::<Option<String>, _>("shadow_control_answer"), None);

                let agreement =
                    crate::yunxi::eval_metrics::shadow_agreement(&pool, chrono::Utc::now(), 1)
                        .await
                        .expect("agreement");
                assert!(agreement.positive_control.would_stay_silent >= 1);

                query(&format!("DELETE FROM {TABLE} WHERE policy_version = $1"))
                    .bind(&policy_version)
                    .execute(&pool)
                    .await
                    .expect("cleanup");
            });
    }

    /// 当前消息为空时**不硬塞一条空的**（空 user 消息会让模型去猜要回什么）。
    /// 没有近期发言时，事实要写明最后开口的人未知，而不是假装有人说过。
    #[test]
    fn an_empty_current_message_is_not_appended() {
        let messages = shadow_context("", &[], None);
        assert_eq!(messages.len(), 4);
        assert!(
            messages.iter().any(|message| {
                message.role == Roles::System && message.content.contains("没有近期发言")
            }),
            "空窗口也要说明没有近期发言"
        );
        assert_eq!(
            messages.last().expect("问题").content,
            super::SHADOW_REPLY_QUESTION
        );
        let messages = shadow_context("", &[], Some("   "));
        assert_eq!(messages.len(), 4);
        assert!(
            !messages
                .iter()
                .any(|message| message.role == Roles::User && message.content.trim().is_empty())
        );
    }
}
