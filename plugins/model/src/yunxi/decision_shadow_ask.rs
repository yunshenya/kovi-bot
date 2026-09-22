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
//! # 一个已知的口径偏移（如实写）
//!
//! 复用的协议原文问的是"是否存在一个**值得稍后发出**的想法"，而这里要问的是
//! "面对**这一条**消息你会不会开口"。两者不完全相同，但方向是**偏保守**的：
//! 它不预设"总得说点什么"。偏移写在这里，不假装两者是一回事。

use super::decision_shadow_log::ShadowAskPolicy;
use super::replay_store;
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
}

/// 第一道门（注意力判据）的令牌桶。
static ATTENTION_GATE_BUCKET: std::sync::Mutex<Option<Bucket>> = std::sync::Mutex::new(None);
/// 第二道门（规划器内部）的令牌桶。
static PLANNER_BOUNDARY_BUCKET: std::sync::Mutex<Option<Bucket>> = std::sync::Mutex::new(None);

/// 这个频道的桶。抽成函数是为了让"两个频道**不共用**一个桶"能被断言——
/// 共用只会表现为小的那个总体一条读数都攒不出来，而那要等很久才看得出来。
fn bucket_for(channel: ShadowAskChannel) -> &'static std::sync::Mutex<Option<Bucket>> {
    match channel {
        ShadowAskChannel::AttentionGate => &ATTENTION_GATE_BUCKET,
        ShadowAskChannel::PlannerBoundary => &PLANNER_BOUNDARY_BUCKET,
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

/// 这一条问不问（进程内限额，按频道各算各的）。
fn take_allowance(channel: ShadowAskChannel, policy: ShadowAskPolicy) -> bool {
    let now = Instant::now();
    let Ok(mut slot) = bucket_for(channel).lock() else {
        return false;
    };
    let current = slot.unwrap_or(Bucket {
        tokens: policy.burst,
        last_refill: now,
    });
    let (allowed, next) = decide(current, now, policy);
    *slot = Some(next);
    allowed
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
        match crate::model::ModelGateway::complete_detached(&mut messages, 8).await {
            Some(response) => record(event_id, &response.content, rule).await,
            None => {
                kovi::log::info!("决策 shadow 提问没有拿到答案（模型不可用）：event_id={event_id}");
                // **这一格也要留下痕迹**（见 `UNAVAILABLE_READING`）：否则"问了、模型没答"
                // 与"压根没问"在库里同形，成品率只能靠翻 journalctl 才数得出来。
                write_reading(event_id, UNAVAILABLE_READING, rule).await;
            }
        }
    });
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

/// 把模型给的那句话翻成一格账，然后写回那一行（按 `event_id`）。
async fn record(event_id: EventId, answer: &str, rule: Option<&'static str>) {
    let cell = ledger_cell(answer);
    if cell == UNREADABLE_READING {
        let sample: String = answer.trim().chars().take(40).collect();
        kovi::log::info!(
            "决策 shadow 答案认不出来，账本记 {UNREADABLE_READING}：\
             event_id={event_id} answer={sample:?}"
        );
    }
    write_reading(event_id, cell, rule).await;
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
async fn write_reading(event_id: EventId, decision: &'static str, rule: Option<&'static str>) {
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
    match update_reading_with_retry(&pool, event_id, decision, rule).await {
        Ok(0) => kovi::log::warn!(
            "决策 shadow 读数没写进去（按 event_id 没找到那一行）：event_id={event_id}"
        ),
        Ok(_) => kovi::log::info!("决策 shadow 读数已写入：event_id={event_id} 答案={decision}"),
        Err(error) => {
            kovi::log::warn!("决策 shadow 读数落库失败: event_id={event_id} error={error}")
        }
    }
}

/// 召回探测一次拿几条（与 `memory.search` 的默认上限同量级）。
const RECALL_PROBE_LIMIT: usize = 8;

/// **这一轮如果召回，会不会有东西**——第 4 步的读数（§9.114）。
///
/// 与说话那条通道同族，但**不问模型**：它跑的是**生产的召回**本身
/// （`PeerContext::recall_filtered` 那条路），只把命中数记下来。
/// 所以它测的是"库里有没有可召回的东西"，不是"她想不想查"。
///
/// **拿不到上下文就什么都不写**（那一格留 `NULL` = 没测过）——
/// 不许写成 0：0 的含义是"测了、库里没有"，与"没测成"是两件事（§9.108 那条教训）。
pub(crate) async fn note_recall_probe(
    event_id: EventId,
    target: crate::yunxi::peer_context::PeerTarget,
    text: String,
) {
    let Some(peer) = crate::yunxi::peer_context::PeerContext::from_runtime() else {
        return;
    };
    let Ok(hits) = peer
        .recall_filtered(target, &text, RECALL_PROBE_LIMIT, &[], None)
        .await
    else {
        return;
    };
    let Some(pool) = super::database::pool_ref().cloned() else {
        return;
    };
    if let Err(error) = write_recall_hits(&pool, event_id, hits.len()).await {
        kovi::log::warn!("召回探测读数落库失败: event_id={event_id} error={error}");
    }
}

/// 把命中数写到那一行（抽出来是为了**能断言**：探针要运行时与库才能跑，
/// 而这一格判错没有任何症状——`NULL` 与 `0` 的区别就是全部价值）。
async fn write_recall_hits(
    pool: &PgPool,
    event_id: EventId,
    hits: usize,
) -> Result<u64, sqlx_core::error::Error> {
    // **要重试**：探针跑在闸门那一刻，而回放行是**之后**才落库的
    //（`append` 在感知层收尾时写）。第一版没有重试，真机上 11 个被挡下的回合里
    // **3 个读数是 NULL**——不是"没东西"，是那次 UPDATE 打空了、读数静默丢掉。
    // shadow 那条路早就为同一件事加过重试（`update_reading_with_retry`），
    // 这里照抄它的形状：只对"写了 0 行"重试，真报错立刻返回。
    let mut affected = 0;
    for attempt in 0..UPDATE_ATTEMPTS {
        let outcome = sqlx_core::query::query(&format!(
            "UPDATE {} SET recall_hits = $2 WHERE event_id = $1",
            replay_store::TABLE
        ))
        .bind(event_id.into_uuid())
        .bind(i32::try_from(hits).unwrap_or(i32::MAX))
        .execute(pool)
        .await?;
        affected = outcome.rows_affected();
        if affected > 0 {
            return Ok(affected);
        }
        if attempt + 1 < UPDATE_ATTEMPTS {
            kovi::tokio::time::sleep(UPDATE_RETRY_DELAY).await;
        }
    }
    Ok(affected)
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
    match super::core_model::parse_autonomous_intent_response(answer) {
        // `continue` = 她那边有一个值得开口的想法。
        Some(yunxi_core::ConversationTurnDirective::Continue) => Some("would_speak"),
        // `wait` / `end` 都落在"不开口"这一档：协议问的是**这一轮**要不要说话，
        // 而 `end` 与 `wait` 在这一档上的差别（"结束"对"再等等"）不影响这条读数。
        Some(_) => Some("would_stay_silent"),
        None => None,
    }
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
) -> Result<u64, sqlx_core::error::Error> {
    let mut affected = 0;
    for attempt in 0..UPDATE_ATTEMPTS {
        affected = update_reading(pool, event_id, decision, rule).await?;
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
) -> Result<u64, sqlx_core::error::Error> {
    // **只写 `shadow_decision`，不动 `model_consulted`**：那一列回答的是
    // "**这一轮**问过模型没有"，而这一轮的答案是没有（影子是另一次调用，
    // 见 `host_instruction_catalogue` 里"旁路调用"那段）。改它会把决策覆盖的
    // 分母弄脏——那正是这条读数要量的东西。
    let outcome = sqlx_core::query::query(&format!(
        "UPDATE {} SET shadow_decision = $2, shadow_rule = $3 WHERE event_id = $1",
        replay_store::TABLE
    ))
    .bind(event_id.into_uuid())
    .bind(decision.to_owned())
    // **原因与读数同一条 UPDATE**：分成两条写的话，中间那一刻库里会有
    // "有读数、没原因"的行，而那一刻恰好可能是进程被重启/被打断的时刻。
    .bind(rule.map(str::to_owned))
    .execute(pool)
    .await?;
    Ok(outcome.rows_affected())
}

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

/// 把"最近对话 + 这一条"折成给 shadow 提问看的那几段。
///
/// 只带**有界的最近几条**：这是"她会怎么回应这个场合"的最小充分上下文，
/// 而不是把生产请求那一整份搬过来（那既贵又不必要——按定义这一轮压根没组装过它）。
#[must_use]
pub(crate) fn shadow_context(
    persona: &str,
    recent: &[(String, bool)],
    current: Option<&str>,
) -> Vec<crate::model::BotMemory> {
    use crate::model::{BotMemory, Roles};
    let mut messages = vec![
        BotMemory {
            role: Roles::System,
            content: persona.trim().to_owned(),
        },
        BotMemory {
            role: Roles::System,
            content: super::core_model::CORE_AUTONOMOUS_INTENT_PROTOCOL.to_owned(),
        },
    ];
    for (text, from_agent) in recent.iter().rev().take(MAX_RECENT).rev() {
        messages.push(BotMemory {
            role: if *from_agent {
                Roles::Assistant
            } else {
                Roles::User
            },
            content: text.clone(),
        });
    }
    if let Some(current) = current.filter(|text| !text.trim().is_empty()) {
        messages.push(BotMemory {
            role: Roles::User,
            content: current.to_owned(),
        });
    }
    // **协议再发一次，这次放在最后一条 user 上。**
    //
    // 这不是"多加一段提示词"——**是同一份协议正文换个位置**（常量只有一份，
    // 允许清单与提示词台账都不受影响）。真机上量出来的必要性：
    //
    // 第一版只把协议放在**开头**那一条 system 上，于是历史里一旦出现**她自己说过的话**
    // （assistant 消息），模型就转成"继续这场对话"的模式，答出来的是聊天正文
    // （2026-09-21 14:20 真机样本：`answer="怎么突然吓到了呀？是不是看到了"`），
    // 解析不了 ⇒ 这一格留空。离线对拍（同样的报文形状打同一个端点，8 段历史 × 2 遍）：
    //
    // | 形状 | 可解析 |
    // |---|---|
    // | 只在开头（第一版） | 1/3（有她的发言时全废） |
    // | **末尾再作一条 user（现在这个）** | **14/16** |
    // | 末尾再作一条 system | 12/16 |
    // | 人格与协议并成一条 system | 1/3 |
    //
    // 剩下那 2/16 是"当前消息直接问她"（如"好看吗"）——那些会走
    // `决策 shadow 答案认不出来` 那条日志，**留空而不是猜一个**。
    messages.push(BotMemory {
        role: Roles::User,
        content: super::core_model::CORE_AUTONOMOUS_INTENT_PROTOCOL.to_owned(),
    });
    messages
}

#[cfg(test)]
mod tests {
    use super::{
        Bucket, MAX_RECENT, UNAVAILABLE_READING, UNREADABLE_READING, decide, ledger_cell,
        reading_for_answer, shadow_context, should_ask, update_reading, update_reading_with_retry,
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

    /// 上下文：人设 + 协议打头，最近对话有界，当前消息在最后。
    #[test]
    fn the_shadow_context_is_bounded_and_keeps_the_current_message_last() {
        let recent: Vec<(String, bool)> = (0..MAX_RECENT + 5)
            .map(|index| (format!("第 {index} 句"), index % 2 == 1))
            .collect();
        let messages = shadow_context("你叫芸汐。", &recent, Some("现在这一句"));
        // 两段系统（人设 + 协议）+ 有界的最近 + 当前 + **末尾那条协议**
        assert_eq!(messages.len(), 2 + MAX_RECENT + 1 + 1);
        assert_eq!(messages[0].role, Roles::System);
        assert!(messages[0].content.contains("芸汐"));
        assert!(messages[1].content.contains("continue"));
        // **最后一条是协议，不是当前消息**——真机上"协议在开头"这一形状会被
        // "历史里有她自己的发言"带成聊天正文（见 `shadow_context` 里那张表）。
        // 变异：删掉末尾那次 push ⇒ 这条红。
        let last = messages.last().expect("有最后一条");
        assert_eq!(last.role, Roles::User);
        assert!(
            last.content.contains("只输出一个小写英文单词"),
            "末尾那条必须是**协议正文**，模型真正回答的是它：{:?}",
            last.content
        );
        let conversation_tail = messages.get(messages.len() - 2).expect("倒数第二条");
        assert_eq!(conversation_tail.role, Roles::User);
        assert_eq!(conversation_tail.content, "现在这一句");
        // 最近那几条取的是**最新的**那些（旧的被丢掉）。
        assert!(messages[2].content.contains(&format!("第 {} 句", 5)));
    }

    /// **召回探测那一格：`NULL`（没测）与 `0`（测了没有）必须分得开。**
    ///
    /// 这条盯的是第 4 步的读数（§9.114）：被第一道门挡下的回合里"如果召回会不会有东西"。
    /// 它判错没有任何症状——`0` 与 `NULL` 在图表上都是"没有"，而处置完全相反
    /// （一个是"库里确实没有"，一个是"这一次没测成"）。§9.108 修的就是这一族。
    ///
    /// 变异（两条都要跑）：
    /// ① 去掉 `WHERE event_id = $1` ⇒ 旁证那一行被一起改了，第 3 条断言红；
    /// ② 绑定写成常量 0 ⇒ 第 2 条断言红。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn the_recall_probe_writes_zero_but_leaves_untested_alone() {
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
                    policy_version: format!("{REPLAY_POLICY_VERSION}+recall-{tag}-{suffix}"),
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
                };
                let probed = turn("probed");
                let untouched = turn("untouched");
                let probed_event: yunxi_core::EventId = uuid::Uuid::new_v4().into();
                let untouched_event: yunxi_core::EventId = uuid::Uuid::new_v4().into();
                let not_asked = ShadowRecord {
                    consulted: false,
                    decision: None,
                };
                for (replay, event_id) in [(&probed, probed_event), (&untouched, untouched_event)] {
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

                let hits = |policy_version: String| {
                    let pool = pool.clone();
                    async move {
                        query_scalar::<_, Option<i32>>(&format!(
                            "SELECT recall_hits FROM {TABLE} WHERE policy_version = $1"
                        ))
                        .bind(policy_version)
                        .fetch_one(&pool)
                        .await
                        .expect("read back")
                    }
                };

                assert_eq!(
                    hits(probed.policy_version.clone()).await,
                    None,
                    "起点：没测过 ⇒ NULL（不是 0）"
                );
                assert_eq!(
                    super::write_recall_hits(&pool, probed_event, 0)
                        .await
                        .expect("write zero"),
                    1,
                    "测了、库里没有 ⇒ 写 0"
                );
                assert_eq!(
                    hits(probed.policy_version.clone()).await,
                    Some(0),
                    "**0 要真的落库**：它与 NULL 的区别就是这一格的全部价值"
                );
                assert_eq!(
                    hits(untouched.policy_version.clone()).await,
                    None,
                    "**不许波及别人**：那一行的 event_id 不是它"
                );
                assert_eq!(
                    super::write_recall_hits(&pool, probed_event, 3)
                        .await
                        .expect("write three"),
                    1
                );
                assert_eq!(hits(probed.policy_version.clone()).await, Some(3));
                assert_eq!(
                    super::write_recall_hits(&pool, uuid::Uuid::new_v4().into(), 1)
                        .await
                        .expect("write missing"),
                    0,
                    "没有那一行就老实返回 0 行"
                );

                sqlx_core::query::query(&format!(
                    "DELETE FROM {TABLE} WHERE policy_version LIKE $1"
                ))
                .bind(format!("{REPLAY_POLICY_VERSION}+recall-{tag}%"))
                .execute(&pool)
                .await
                .expect("cleanup");
            });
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
                    update_reading(&pool, target_event, "would_speak", Some("not_sampled"))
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
                    update_reading(&pool, uuid::Uuid::new_v4().into(), "would_speak", None)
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
                    update_reading_with_retry(&pool, event_id, "would_speak", None)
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

    /// **三个词翻成两档，方向不能反。**
    ///
    /// 变异：把 `Continue` 那一支并进 `Some(_)`（两个分支等价） ⇒ 这条红。
    /// 这一格此前没有网：映射写在 `record` 里，而 `record` 要库才跑得到。
    #[test]
    fn the_answer_maps_to_the_right_side_of_the_ledger() {
        assert_eq!(reading_for_answer("continue"), Some("would_speak"));
        assert_eq!(reading_for_answer("wait"), Some("would_stay_silent"));
        assert_eq!(reading_for_answer("end"), Some("would_stay_silent"));
        // 大小写与包裹的引号/句号都归一到同一个结论（协议要求小写，但不靠它自觉）。
        assert_eq!(reading_for_answer(" Wait. "), Some("would_stay_silent"));
        // **认不出来 = 没有读数**，不是猜一个。
        assert_eq!(reading_for_answer("好的，我想想"), None);
        assert_eq!(reading_for_answer(""), None);
    }

    /// **认不出的答案要在账本上留一格，而不是留空。**
    ///
    /// 留空与"这一轮压根没问过"在库里同形，于是真机上那 6 次认不出、4 次没答
    /// 只能靠翻日志才数得出来（24 小时 22 次提问只产出 12 条读数，
    /// 而分歧率 1/12 的分母里根本没体现另外 10 次）。
    ///
    /// 变异（两条都要跑）：
    /// ① `unwrap_or(UNREADABLE_READING)` 换成 `unwrap_or(UNAVAILABLE_READING)`
    ///    ⇒ 第 2 条断言红；
    /// ② 把 `UNREADABLE_READING` 与 `UNAVAILABLE_READING` 两个字面量改成同一个
    ///    字符串 ⇒ 第 3 条断言红（"模型没答"与"答了认不出"必须是两种收场）。
    #[test]
    fn an_unreadable_answer_still_leaves_a_visible_cell() {
        // 有读数的照旧（标记不许把读数顶掉）。
        assert_eq!(ledger_cell("continue"), "would_speak");
        assert_eq!(ledger_cell("wait"), "would_stay_silent");
        // 真机上真实出现过的那一条（模型转成聊天模式，开始回那条消息）。
        assert_eq!(ledger_cell("啊，你是说我的名字和《"), UNREADABLE_READING);
        assert_eq!(ledger_cell(""), UNREADABLE_READING);
        assert_ne!(
            UNREADABLE_READING, UNAVAILABLE_READING,
            "两种『没产出读数』的收场必须分得开，否则库里又要靠猜"
        );
    }

    /// 当前消息为空时**不硬塞一条空的**（空 user 消息会让模型去猜要回什么）。
    #[test]
    fn an_empty_current_message_is_not_appended() {
        let messages = shadow_context("", &[], None);
        assert_eq!(messages.len(), 3);
        let messages = shadow_context("", &[], Some("   "));
        assert_eq!(messages.len(), 3);
    }
}
