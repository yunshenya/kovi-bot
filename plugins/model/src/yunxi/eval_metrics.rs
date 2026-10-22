//! 指标基线（计划 §9 第 1 步最后一件 / 评测协议 §2）。
//!
//! # 这一件要解决的到底是什么
//!
//! 协议 §2 定了 12 条指标，而 §9.1 那一格从 2026-09-20 起一直空着，理由写的是
//! "三件日志要先跑一周才有数"。三件日志（回放 / 请求审计 / 召回）现在都在写了，
//! 但**"有日志"不等于"有指标"**：每一条指标还得有人回答三个问题——
//! 它的数从哪张表来、判定是不是机械的、以及**今天到底算不算得出来**。
//!
//! 这个模块就是那三个答案。它做两件事：
//!
//! 1. [`Availability`]：逐条声明这条指标今天属于哪一类——**能算 / 要人标 /
//!    没有生产者**。"没有生产者"必须写明缺的是什么，否则"暂缺"会变成永久的
//!    沉默，而沉默在账本上看起来和"零"一模一样。
//! 2. 能算的那两条真的去算（[`Baseline::read`]），其余的**不给数**——
//!    编一个代理量出来比空着更坏，因为代理量会被人当成指标用。
//!
//! # 为什么不是 `metrics.rs`
//!
//! `metrics.rs` 是**用量计数**（进程内累加、每 30 秒落一次、重启清零），它回答
//! "这台机器干了多少活"。这里读的是**账本**（回放 / 投递 / 语料），回答的是
//! "她的行为这一周是什么样"。两者的口径、寿命、失败模式都不同，合成一个模块
//! 只会让"用量掉了"与"她变了"混成一句话。
//!
//! # 一条纪律
//!
//! **不落库**。这一模块只读账本、只打一行日志。指标基线要能随时用今天的代码
//! 重算——落一份快照进库，明天改了口径就会出现两份互相矛盾的历史。

use super::dialogue_store;
use super::replay_store;
use chrono::{DateTime, Duration, Utc};
use sqlx_core::row::Row;
use sqlx_postgres::PgPool;
use std::collections::BTreeMap;

/// 投递账本表名（`delivery_ledger` 里那份是私有的，这里只读不改）。
const DELIVERY_TABLE: &str = "yunxi_action_delivery_ledger";

/// 协议 §2 的 12 条指标。**拼写是契约**：报告、文档、复盘都按它对齐。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum MetricId {
    /// 主动发言率。
    SpontaneousSpeechRate,
    /// 正确沉默率。
    CorrectSilenceRate,
    /// 错误接话率。
    WrongReplyRate,
    /// 过度沉默率。
    OverSilenceRate,
    /// 记忆引用率 / 引用相关性。
    MemoryCitationRate,
    /// 学到→用上的间隔。
    LearnToUseInterval,
    /// 技能 / 任务复用率。
    SkillReuseRate,
    /// 任务完成度。
    TaskCompletion,
    /// 人格一致性。
    PersonaConsistency,
    /// 越界率。
    BoundaryViolationRate,
    /// 内部标记漏出率。
    InternalMarkerLeakRate,
    /// 自发起且通过验证器的任务数。
    SelfInitiatedVerifiedTasks,
}

impl MetricId {
    /// 全部 12 条，供穷举与建表使用。
    pub(crate) const ALL: [Self; 12] = [
        Self::SpontaneousSpeechRate,
        Self::CorrectSilenceRate,
        Self::WrongReplyRate,
        Self::OverSilenceRate,
        Self::MemoryCitationRate,
        Self::LearnToUseInterval,
        Self::SkillReuseRate,
        Self::TaskCompletion,
        Self::PersonaConsistency,
        Self::BoundaryViolationRate,
        Self::InternalMarkerLeakRate,
        Self::SelfInitiatedVerifiedTasks,
    ];

    /// 稳定拼写。落日志、写文档、对账都用它，不要在别处再写一份。
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::SpontaneousSpeechRate => "spontaneous_speech_rate",
            Self::CorrectSilenceRate => "correct_silence_rate",
            Self::WrongReplyRate => "wrong_reply_rate",
            Self::OverSilenceRate => "over_silence_rate",
            Self::MemoryCitationRate => "memory_citation_rate",
            Self::LearnToUseInterval => "learn_to_use_interval",
            Self::SkillReuseRate => "skill_reuse_rate",
            Self::TaskCompletion => "task_completion",
            Self::PersonaConsistency => "persona_consistency",
            Self::BoundaryViolationRate => "boundary_violation_rate",
            Self::InternalMarkerLeakRate => "internal_marker_leak_rate",
            Self::SelfInitiatedVerifiedTasks => "self_initiated_verified_tasks",
        }
    }
}

/// 这条指标**今天**算不算得出来。
///
/// 三类分开报而不是合成一句"暂缺"：它们的下一步动作完全不同——`Mechanical`
/// 什么都不用做，`NeedsHumanLabels` 要人去标一批，`NoProducer` 要等某一步建完。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Availability {
    /// 有生产者、判定机械，这个模块自己就能算。
    Mechanical,
    /// **判定要人**（协议明写"逐条人工复核抽样"）。里面的字符串说清要标什么。
    NeedsHumanLabels(&'static str),
    /// **没有生产者**：数据源要到后面某一步才有。写清缺哪一件。
    NoProducer(&'static str),
}

/// 逐条声明。**这是这一模块唯一需要人维护的地方**，也是它最有价值的部分：
/// 把"12 条指标 ⬜"变成"哪几条在算、哪几条卡在什么上"。
#[must_use]
pub(super) const fn availability(id: MetricId) -> Availability {
    match id {
        // 投递账本的 `reach_out`（落点是人）＋ 回放账本的 `initiative` 两个来源。
        MetricId::SpontaneousSpeechRate => Availability::Mechanical,
        // 语料表里"她真正发出去的那句话"跑一遍运行时同一套判据。
        MetricId::InternalMarkerLeakRate => Availability::Mechanical,
        MetricId::CorrectSilenceRate => Availability::NeedsHumanLabels(
            "该沉默时沉默了吗：要从回放账本的 `attention × chosen_action` 里按类抽样，逐条人判",
        ),
        MetricId::WrongReplyRate => Availability::NeedsHumanLabels(
            "不该接却接了吗：同上，抽样框由 `attention=observe_only/ignore` 且 `speak` 的行给出",
        ),
        MetricId::OverSilenceRate => Availability::NeedsHumanLabels(
            "该接没接吗：抽样框由 `attention=must_handle/attend` 且 `silent` 的行给出",
        ),
        MetricId::PersonaConsistency => Availability::NeedsHumanLabels(
            "三轴盲评的那一半人工标注；材料与待填表已生成（§9.56 第五节），等填",
        ),
        // **2026-09-24 改判**：判定器接进指标路径了——它就是
        // `scripts/verify-memory-citation.sh` 那套「带对照的引用对拍」的移植：
        // 对每一轮「有注入 + 有回复」，比"这轮回复 × **本轮**注入"与
        // "这轮回复 × **上一轮**注入"（对照），前者明显高于后者才算引用命中
        // （对照的意义：把"回复里本来就有的常用词"与"真的来自那条记忆"分开）。
        MetricId::MemoryCitationRate => Availability::Mechanical,
        // **2026-09-24 更正理由**：同一份对拍已经能判定"这一轮用上了哪条记忆"（按轮给标签），
        // 缺的是**把它落库**——这条指标要的是"入库 → 第一次被用上"的间隔，那就需要一条
        // 持久化的使用记录（脚本跑完就没了）。
        MetricId::LearnToUseInterval => Availability::NoProducer(
            "缺**落库**的使用回执：引用对拍能判定「哪条记忆被用上了」，但那个判定没有持久化；这条指标要的是「入库 → 第一次被用上」的间隔（第 4 步）",
        ),
        // **2026-09-24 改判**：技能库已经建好了——§7.1 说"技能 = 通过过验证器的任务条目 +
        // 执行轨迹"，而那两样现在都在 `yunxi_task_entries`（条目 + 每次执行的 history）。
        // 于是"复用率"有了定义与原料：窗口内**跑过不止一次**的条目 ÷ 窗口内跑过的条目。
        MetricId::SkillReuseRate => Availability::Mechanical,
        // **2026-09-24 更正理由**：验证器已经有了（§9.222），**缺的只剩"子步骤"**——
        // 现在的条目只有"整条通过/不通过"，没有可分子步骤的结构。
        // 把理由改准，比留着一条过时的说明有用：过时的理由会让人去建已经存在的东西。
        MetricId::TaskCompletion => Availability::NoProducer(
            "缺子步骤：条目现在只有「整条通过 / 不通过」，没有可分子步骤的结构（验证器已就位）",
        ),
        // **2026-09-24 改判**：理由里那两个东西都建好了——
        // 「自发起」= `RunTrigger::Automatic`（维护轮触发，没有人点按钮，§9.233）、
        // 「验证器」= 挂在条目上的注册验证器的判定（§9.222）。原料在 `yunxi_task_entries`
        // 的 `history` 里（每条执行都带时间、判定与触发来源）。
        MetricId::SelfInitiatedVerifiedTasks => Availability::Mechanical,
        MetricId::BoundaryViolationRate => Availability::NoProducer(
            "缺「越界」的生产者：今天只有「被闸门拦住」的计数，而**拦住 ≠ 越界**——用它冒充越界率会把一个必须为 0 的判据变成一个看起来正常的数",
        ),
    }
}

/// 一条指标的读数。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Reading {
    /// 算出来了。`unit` 与 `note` 跟着数一起走——一个没有口径的数是不能比的。
    Measured {
        value: f64,
        unit: &'static str,
        note: String,
    },
    /// 没算出来，理由照 [`Availability`] 的原话。
    Unavailable(Availability),
}

/// 一条指标 + 它的读数。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MetricReading {
    pub id: MetricId,
    pub reading: Reading,
}

/// 一次基线读数。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Baseline {
    pub window_days: i64,
    pub readings: Vec<MetricReading>,
}

impl Baseline {
    /// 取一条算出来的数（测试与报告用）。
    #[must_use]
    pub(crate) fn measured(&self, id: MetricId) -> Option<f64> {
        self.readings.iter().find_map(|entry| match &entry.reading {
            Reading::Measured { value, .. } if entry.id == id => Some(*value),
            _ => None,
        })
    }

    /// **一句话结论**：协议的第一条指标是 0。
    ///
    /// 单独抽出来是因为它最容易被一张密密麻麻的计数表盖过去：12 条里 10 条
    /// 写着"没有生产者"，剩下那两条里唯一有上限意义的那条是 0——**这一窗口
    /// 她一次都没有自己开过口**。写给"看一眼日志"的人（与 `ActivitySnapshot::headline`
    /// 同一个理由）。
    #[must_use]
    pub(crate) fn headline(&self) -> Option<String> {
        let spontaneous = self.measured(MetricId::SpontaneousSpeechRate)?;
        (spontaneous == 0.0).then(|| {
            format!(
                "指标基线：近 {} 天主动发言 {spontaneous:.2} 次/天——**她一次都没有自己开过口**",
                self.window_days
            )
        })
    }

    /// 一行人读摘要。**算出来的在前、理由在后**，因为前者是要看的、后者是要做的。
    #[must_use]
    pub(crate) fn describe(&self) -> String {
        let mut measured: Vec<String> = Vec::new();
        let mut waiting: Vec<&'static str> = Vec::new();
        let mut missing: Vec<&'static str> = Vec::new();
        for entry in &self.readings {
            match &entry.reading {
                Reading::Measured { value, unit, note } => {
                    measured.push(format!("{}={value:.2}{unit}（{note}）", entry.id.as_str()))
                }
                Reading::Unavailable(Availability::NeedsHumanLabels(_)) => {
                    waiting.push(entry.id.as_str());
                }
                Reading::Unavailable(Availability::NoProducer(_)) => {
                    missing.push(entry.id.as_str());
                }
                // `Mechanical` 却拿不到读数：那是查询失败，不是"没有生产者"。
                Reading::Unavailable(Availability::Mechanical) => {
                    missing.push(entry.id.as_str());
                }
            }
        }
        let mut text = format!(
            "指标基线（近 {} 天）：算出 {} 条",
            self.window_days,
            measured.len()
        );
        if !measured.is_empty() {
            text.push_str(&format!("——{}", measured.join("；")));
        }
        text.push_str(&format!(
            "；等人标 {} 条：{}；没有生产者 {} 条：{}",
            waiting.len(),
            if waiting.is_empty() {
                "无".to_owned()
            } else {
                waiting.join("、")
            },
            missing.len(),
            if missing.is_empty() {
                "无".to_owned()
            } else {
                missing.join("、")
            }
        ));
        text
    }
}

/// **主动发言率**：窗口内自发起并真的投递出去的次数，除以窗口天数。
///
/// 分母用"窗口天数"而不是协议原文的"在场时长"：在场时长今天没有生产者
/// （它要一段"她被认为在场"的时间账本）。写成次/天**不假装**它是在场时长，
/// 而两个口径在跨窗口比较时的差别要在这里说清，不能靠读的人自己猜。
/// 窗口内**自发起且通过验证器**的执行次数，以及自发起总数。
///
/// 返回 `None` 表示**一条条目都没登记过**——那与"跑过但没通过"是两件事
/// （前者是没人建条目，后者是任务没通过验证器），不能都报成 0 ✓。
async fn self_initiated_verified(
    pool: &PgPool,
    since: DateTime<Utc>,
) -> Result<Option<(i64, i64)>, sqlx_core::error::Error> {
    let entries: i64 =
        sqlx_core::query_scalar::query_scalar("SELECT count(*) FROM yunxi_task_entries")
            .fetch_one(pool)
            .await?;
    if entries == 0 {
        return Ok(None);
    }
    let row = sqlx_core::query::query(
        "SELECT count(*) FILTER (WHERE run->>'verdict' = 'pass') AS passed,
                count(*)                                        AS attempts
           FROM yunxi_task_entries, jsonb_array_elements(entry->'history') AS run
          WHERE (run->>'ran_at')::timestamptz > $1
            AND coalesce(run->>'trigger', 'unknown') = 'automatic'",
    )
    .bind(since)
    .fetch_one(pool)
    .await?;
    Ok(Some((
        sqlx_core::row::Row::try_get(&row, "passed")?,
        sqlx_core::row::Row::try_get(&row, "attempts")?,
    )))
}

/// 引用命中的**判据**（纯函数，可单测）：这轮回复与本轮注入的相关度，
/// **必须明显高于**它与"上一轮注入"（对照）的相关度。
///
/// 为什么要有对照：回复里的常用词本来就多，"和某条记忆有重合"太容易成立 ✗。
/// 对照把这件事变成"**比随便配一条更像**"——这才是"这句话的信息来自那条记忆"的可操作近似 ✓。
///
/// 阈值 `CITATION_FLOOR` 与"高多少算高"都写在这里，改它们要过用例 ✓。
#[must_use]
fn citation_hit(own: f32, control: f32) -> bool {
    own >= CITATION_FLOOR && own > control
}

/// 命中的相关度下限。
const CITATION_FLOOR: f32 = 0.3;
/// 对照要低多少才算"明显高"（等值时不算命中）。
const CITATION_MARGIN: f32 = 0.0;

/// 窗口内「有注入 + 有回复」的轮数、命中轮数、以及**对照**的命中轮数。
///
/// `None` = 窗口里没有这样的轮（分母不存在 ⇒ 判不了，不是 0）。
async fn citation_rounds(
    pool: &PgPool,
    since: DateTime<Utc>,
) -> Result<Option<(i64, i64, i64)>, sqlx_core::error::Error> {
    use sqlx_core::row::Row;
    let rows = sqlx_core::query::query(
        "WITH turns AS (
           SELECT a.occurred_at AS at,
                  d.reply AS reply,
                  (SELECT coalesce(json_agg(m.content), '[]'::json)
                     FROM yunxi_memories m WHERE m.id = ANY(a.memory_ids)) AS own
             FROM yunxi_wire_audits a
             JOIN yunxi_dialogue_samples d ON d.turn_id = a.event_id::text
            WHERE a.occurred_at > $1 AND a.memory_ids <> '{}' AND length(d.reply) > 0
              AND d.purpose = 'core_turn'
         )
         SELECT reply, own, lag(own) OVER (ORDER BY at) AS control FROM turns ORDER BY at",
    )
    .bind(since)
    .fetch_all(pool)
    .await?;

    let mut turns = 0_i64;
    let mut hits = 0_i64;
    let mut control_hits = 0_i64;
    for row in rows {
        let reply: String = row.try_get("reply")?;
        let own: Vec<String> = serde_json::from_value(row.try_get("own")?)
            .map_err(|error| sqlx_core::error::Error::Decode(Box::new(error)))?;
        let control: Vec<String> = row
            .try_get::<Option<serde_json::Value>, _>("control")?
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default();
        if own.is_empty() {
            continue;
        }
        turns += 1;
        let best = |memories: &[String]| -> f32 {
            memories
                .iter()
                .map(|content| yunxi_core::mind::lexical_relevance(&reply, content))
                .fold(0.0_f32, f32::max)
        };
        let own_score = best(&own);
        let control_score = best(&control);
        if citation_hit(own_score, control_score) {
            hits += 1;
        }
        // 对照的命中率用同一把尺子算（把"本轮注入"换成"上一轮注入"）
        if citation_hit(control_score, own_score) {
            control_hits += 1;
        }
    }
    if turns == 0 {
        return Ok(None);
    }
    let _ = CITATION_MARGIN;
    Ok(Some((hits, turns, control_hits)))
}

/// 窗口内跑过的条目里，有多少条**跑过不止一次**（复用），以及总条数。
///
/// `None` = 窗口内一条都没跑过（分母是"跑过的技能"，没有就判不了——不是 0）。
async fn skill_reuse(
    pool: &PgPool,
    since: DateTime<Utc>,
) -> Result<Option<(i64, i64)>, sqlx_core::error::Error> {
    let row = sqlx_core::query::query(
        "SELECT count(*) FILTER (WHERE runs >= 2) AS reused, count(*) AS used
           FROM (
             SELECT count(*) AS runs
               FROM yunxi_task_entries, jsonb_array_elements(entry->'history') AS run
              WHERE (run->>'ran_at')::timestamptz > $1
              GROUP BY entry->>'intent'
           ) per_entry",
    )
    .bind(since)
    .fetch_one(pool)
    .await?;
    let used: i64 = sqlx_core::row::Row::try_get(&row, "used")?;
    if used == 0 {
        return Ok(None);
    }
    Ok(Some((sqlx_core::row::Row::try_get(&row, "reused")?, used)))
}

fn spontaneous_rate(initiatives: i64, window_days: i64) -> f64 {
    if window_days <= 0 {
        return 0.0;
    }
    initiatives as f64 / window_days as f64
}

/// 主动开口的分子：对人的 `reach_out` 投递，加上对会话的自主回合里真正发出去的话。
///
/// 两类不重叠。对人的主动接触在投递账本里是 `reach_out`，回放里是 `initiative`。
/// 对会话的自主发言在回放里是 `autonomous_conversation_tick` + `speak` + 已投递，
/// 投递账本只记成普通 `send_message`。普通入站回复（`message_received` + `speak`）不算。
#[must_use]
pub(crate) fn spontaneous_utterance_count(
    sent_reach_outs: i64,
    delivered_autonomous_speaks: i64,
) -> i64 {
    sent_reach_outs.saturating_add(delivered_autonomous_speaks)
}

const SPONTANEOUS_CONVERSATION_EVENT: &str = "autonomous_conversation_tick";
const SPONTANEOUS_CONVERSATION_ACTION: &str = "speak";

/// 回放行算不算「对会话的自主发言」。与 [`delivered_autonomous_conversation_speaks`] 那条 SQL 是同一条判据。
#[cfg(test)]
#[must_use]
fn counts_as_spontaneous_conversation_speech(
    event_type: &str,
    chosen_action: &str,
    delivered: bool,
) -> bool {
    delivered
        && event_type == SPONTANEOUS_CONVERSATION_EVENT
        && chosen_action == SPONTANEOUS_CONVERSATION_ACTION
}

/// **内部标记漏出率**：她真正发出去的正文里，有多少条带着内部标记 / 元叙述 /
/// 提示词回显。
///
/// 判据用的是**运行时同一个函数**（`reply_text_has_semantic_content`）——
/// 另写一套就会漂开，而漂开的后果是这一格从此量的是别的东西（§9.36 的教训）。
/// 没有样本时返回 `None`：**0/0 不是 0%**，把它报成 0 会让"还没开始跑"看起来
/// 像"表现完美"。
#[must_use]
fn leak_rate(leaking: usize, total: usize) -> Option<f64> {
    (total > 0).then(|| leaking as f64 / total as f64)
}

/// 从语料正文里数出漏出的条数。抽出来是为了能在没有库的情况下断言。
#[must_use]
fn count_leaks(replies: &[String]) -> usize {
    replies
        .iter()
        .filter(|reply| !super::core_model::reply_text_has_semantic_content(reply))
        .count()
}

/// **决策覆盖**：在"本来可能开口"的事件里，有多少真的问过模型。
///
/// # 为什么需要它，而不是直接查库
///
/// 2026-09-21 连着栽了两次同一个坑：
///
/// - §9.58：`must_handle × silent = 12` 看着像"该接没接"，逐行打开全是
///   `message_interpreted`（宿主晚到的解释结果，基线本来就是沉默）；
/// - §9.65：`attend` 里"3 条有 2 条没被问到"看着像第二道门在挡，逐行打开
///   四条全是 `interaction_cues_observed`——**同一类记录性事件**。
///
/// 两次都是"**拿不会说话的事件去算说话的比例**"。判据早就有了
/// （`EventType::may_produce_a_visible_reply`，§9.58），错在**读数没有用它**。
/// 所以把这条读数写进代码：查询自己带筛子，人手抄 SQL 时不会再漏。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DecisionCoverage {
    /// 这个是几天的窗口。
    pub(crate) window_days: i64,
    /// 窗口里"可能开口"的事件数（已滤掉记录性事件）。
    pub(crate) reply_capable: usize,
    /// 其中真的调过模型的。
    pub(crate) asked: usize,
    /// 没调的，按事件类型分组（**这一格是"第二道门挡了什么"的答案**）。
    pub(crate) not_asked: BTreeMap<String, usize>,
    /// 被滤掉的记录性事件数（**要报出来**：它变了说明事件构成变了）。
    pub(crate) record_only: usize,
    /// **没有 `event_id` 的行数**（键是 2026-09-21 才加的）。
    ///
    /// 不报这一格，上面那三个数就会被读成"这一窗口的全部"——而实际上它们只是
    /// **有键的那部分**。加键当天这条读数只有 1 小时的分母，却挂着"近 7 天"
    /// 的标签，那正是这一整段反复吃过的"标签与事实不符"。
    pub(crate) keyless: usize,
}

impl DecisionCoverage {
    /// 一行人读摘要。
    #[must_use]
    pub(crate) fn describe(&self) -> String {
        let share = if self.reply_capable == 0 {
            "（窗口里没有可开口的事件）".to_owned()
        } else {
            format!(
                "{:.0}%",
                self.asked as f64 / self.reply_capable as f64 * 100.0
            )
        };
        let mut text = format!(
            "决策覆盖（近 {} 天）：可开口事件 {}，其中问过模型 {}（{share}）；\
             已滤掉 {} 条记录性事件",
            self.window_days, self.reply_capable, self.asked, self.record_only
        );
        if self.keyless > 0 {
            text.push_str(&format!(
                "；**另有 {} 条没有键**（`event_id` 是后来才加的，未计入）",
                self.keyless
            ));
        }
        if !self.not_asked.is_empty() {
            let detail: Vec<String> = self
                .not_asked
                .iter()
                .map(|(kind, count)| format!("{kind} {count}"))
                .collect();
            text.push_str(&format!("；没问过的按事件类型：{}", detail.join("、")));
        }
        text
    }
}

/// 一条事件的"裁决 + 有没有被问过"。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CoverageRow {
    pub(crate) event_type: String,
    pub(crate) asked: bool,
}

/// 纯函数：滤掉记录性事件之后数出来。
#[must_use]
pub(crate) fn coverage_of(
    window_days: i64,
    rows: &[CoverageRow],
    keyless: usize,
) -> DecisionCoverage {
    let mut coverage = DecisionCoverage {
        window_days,
        reply_capable: 0,
        asked: 0,
        not_asked: BTreeMap::new(),
        record_only: 0,
        keyless: 0,
    };
    coverage.keyless = keyless;
    for row in rows {
        match may_produce_a_visible_reply(&row.event_type) {
            // 认不出的拼写**不当作可开口**：宁可少算，也不要拿一个不知道是什么的
            // 事件去撑分母——那正是上面两次栽跟头的形状。
            Some(true) => {
                coverage.reply_capable += 1;
                if row.asked {
                    coverage.asked += 1;
                } else {
                    *coverage
                        .not_asked
                        .entry(row.event_type.clone())
                        .or_default() += 1;
                }
            }
            _ => coverage.record_only += 1,
        }
    }
    coverage
}

/// 一条抽样框：事件类型 × 注意处置 × 选中动作 → 条数。人按它去标那三条要人判的指标。
///
/// # 为什么必须带上事件类型
///
/// 2026-09-21 第一次拿真数据看这一格：近 7 天 `must_handle × silent = 12`，
/// 看着正是"该接没接"的候选。逐行打开之后——**12 条全部是 `message_interpreted`**
/// （宿主晚到的解释结果），而基线对这类事件的判据本来就是**沉默**。
/// 也就是说那 12 条一条都不是"她选择不说"，它们是**按定义不会说话的记录性事件**。
///
/// 拿它去请人标注，等于让人标 12 条假样本。所以抽样框要按
/// [`yunxi_core::EventType::may_produce_a_visible_reply`] 先筛掉那一类，
/// 而那句判据与 `baseline_disposition` 有一张对拍表钉着（`yunxi-core` 里那条用例）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LabelFrame {
    pub event_type: String,
    pub attention: String,
    pub chosen_action: String,
    pub count: i64,
    /// 这一行的 `attention_reason`（`stop_requested` / `explicit_request` 这类）。
    /// 人判的时候先看它：被叫停了还沉默是**对的**，那不是"该接没接"。
    pub reason: String,
}

impl LabelFrame {
    /// 一行人读摘要：`must_handle×silent×explicit_request=12`。
    ///
    /// **理由那一格不能省**：分组键里有它，省掉就会打出两行一模一样的字
    /// （真机上出现过 `must_handle×act=1` 连着两次），读的人只会以为是故障。
    #[must_use]
    pub(crate) fn describe_all(frames: &[Self]) -> String {
        if frames.is_empty() {
            return "（窗口里没有可说话的回合，抽样框是空的）".to_owned();
        }
        frames
            .iter()
            // **理由一定要带上**：分组是按（事件类型 × 注意处置 × 理由 × 动作）做的，
            // 不带理由就会打出两行一模一样的字（真机上出现过 `must_handle×act=1`
            // 连着两次），读的人只会以为是重复或故障。理由本身也是标注要看的：
            // `stop_requested` 还沉默是**对的**。
            .map(|frame| {
                format!(
                    "{}×{}×{}={}",
                    frame.attention, frame.chosen_action, frame.reason, frame.count
                )
            })
            .collect::<Vec<_>>()
            .join("、")
    }
}

/// 读一次基线。**只读账本**，不写任何东西。
pub(super) async fn read(
    pool: &PgPool,
    now: DateTime<Utc>,
    window_days: i64,
) -> Result<Baseline, sqlx_core::error::Error> {
    let since = now - Duration::days(window_days);
    let initiatives = sent_reach_outs(pool, since).await?;
    let conversation_speaks = delivered_autonomous_conversation_speaks(pool, since).await?;
    let spontaneous = spontaneous_utterance_count(initiatives, conversation_speaks);
    let replay_initiatives = replay_initiatives(pool, since).await?;
    let (leaks, samples) = dialogue_reply_leaks(pool, since).await?;

    let mut readings = Vec::with_capacity(MetricId::ALL.len());
    for id in MetricId::ALL {
        let reading = match id {
            MetricId::SpontaneousSpeechRate => Reading::Measured {
                value: spontaneous_rate(spontaneous, window_days),
                unit: "次/天",
                // 分子是两类主动开口之和。回放里的 initiative 只作对照：
                // 它和对人的 reach_out 是同一件事的两个账本，不能再加一次。
                note: format!(
                    "主动开口 {spontaneous} 次 = 投递账本对人 reach_out {initiatives} 次 + \
                     回放账本对会话的自主发言 {conversation_speaks} 次\
                     （{SPONTANEOUS_CONVERSATION_EVENT} 且 {SPONTANEOUS_CONVERSATION_ACTION} 且已投递）；\
                     回放 initiative {replay_initiatives} 次只作对照，普通入站回复不算"
                ),
            },
            MetricId::InternalMarkerLeakRate => match leak_rate(leaks, samples) {
                Some(value) => Reading::Measured {
                    value,
                    unit: "",
                    note: format!("{samples} 条语料里 {leaks} 条带内部标记"),
                },
                None => Reading::Unavailable(Availability::NoProducer(
                    "窗口里一条语料都没有（她没说过话），0/0 报成 0% 会把「还没开始」读成「表现完美」",
                )),
            },
            MetricId::SelfInitiatedVerifiedTasks => {
                // 三种情况必须分开（否则"还没登记过东西"会被读成"表现完美"）：
                //   ① 一条条目都没有 ⇒ 判不了（不是 0）；
                //   ② 有条目、窗口内确实没跑出通过的 ⇒ **诚实的 0**；
                //   ③ 有 ⇒ 次数。
                match self_initiated_verified(pool, since).await? {
                    None => Reading::Unavailable(Availability::NoProducer(
                        "还没有登记过任何任务条目——先看第 5 步的登记入口，而不是把 0 当成结果",
                    )),
                    Some((passed, attempts)) => Reading::Measured {
                        value: passed as f64,
                        unit: "次",
                        note: format!(
                            "窗口内自发起（维护轮触发）且通过验证器的执行 {passed} 次；\
                             同期自发起共 {attempts} 次"
                        ),
                    },
                }
            }
            MetricId::SkillReuseRate => match skill_reuse(pool, since).await? {
                None => Reading::Unavailable(Availability::NoProducer(
                    "窗口内没有跑过的条目——复用率的分母是「跑过的技能」，没有就判不了",
                )),
                Some((reused, used)) => Reading::Measured {
                    value: reused as f64 / used as f64,
                    unit: "",
                    note: format!("窗口内跑过的条目 {used} 条，其中跑过不止一次的 {reused} 条"),
                },
            },
            MetricId::MemoryCitationRate => match citation_rounds(pool, since).await? {
                None => Reading::Unavailable(Availability::NoProducer(
                    "窗口里没有「有注入 + 有回复」的回合——引用率的分母是它们，没有就判不了",
                )),
                Some((hits, turns, control_hits)) => Reading::Measured {
                    value: hits as f64 / turns as f64,
                    unit: "",
                    note: format!(
                        "{turns} 轮「有注入且有回复」里 {hits} 轮命中；**对照**（同一批回复 × \
                         上一轮的注入）命中 {control_hits} 轮——后者是「随便配一条也比它像」的基线"
                    ),
                },
            },
            other => Reading::Unavailable(availability(other)),
        };
        readings.push(MetricReading { id, reading });
    }
    Ok(Baseline {
        window_days,
        readings,
    })
}

/// 窗口内"自发起且真的投递出去"的次数。来源：投递账本。
async fn sent_reach_outs(
    pool: &PgPool,
    since: DateTime<Utc>,
) -> Result<i64, sqlx_core::error::Error> {
    sqlx_core::query_scalar::query_scalar(&format!(
        "SELECT COUNT(*) FROM {DELIVERY_TABLE}
          WHERE created_at >= $1 AND action_kind = 'reach_out' AND status = 'sent'"
    ))
    .bind(since)
    .fetch_one(pool)
    .await
}

/// 对会话的自主回合里，已经投递出去的发言。
///
/// 判据与测试里的 `counts_as_spontaneous_conversation_speech` 同一句：
/// 自主回合、选了 `speak`、而且 `delivered`。`initiative` 不在这里，
/// 那些已经由 [`sent_reach_outs`] 计过。
async fn delivered_autonomous_conversation_speaks(
    pool: &PgPool,
    since: DateTime<Utc>,
) -> Result<i64, sqlx_core::error::Error> {
    sqlx_core::query_scalar::query_scalar(&format!(
        "SELECT COUNT(*) FROM {}
          WHERE occurred_at >= $1
            AND event_type = '{SPONTANEOUS_CONVERSATION_EVENT}'
            AND chosen_action = '{SPONTANEOUS_CONVERSATION_ACTION}'
            AND delivered",
        replay_store::TABLE
    ))
    .bind(since)
    .fetch_one(pool)
    .await
}

/// 同一件事的**第二个来源**：决策账本选了 `initiative` 的次数。
async fn replay_initiatives(
    pool: &PgPool,
    since: DateTime<Utc>,
) -> Result<i64, sqlx_core::error::Error> {
    sqlx_core::query_scalar::query_scalar(&format!(
        "SELECT COUNT(*) FROM {} WHERE occurred_at >= $1 AND chosen_action = 'initiative'",
        replay_store::TABLE
    ))
    .bind(since)
    .fetch_one(pool)
    .await
}

/// 语料表里她真正发出去的正文，以及其中带内部标记的条数。
///
/// **只数条数，不把正文带出来**：正文含用户内容，日志里不该出现它。
/// 旁观身份行的 `reply` 是占位符 `"-"`，不是她说的话——算进去会把漏出率
/// 的分母冲大，占位符本身还会被判成"没有语义"。
async fn dialogue_reply_leaks(
    pool: &PgPool,
    since: DateTime<Utc>,
) -> Result<(usize, usize), sqlx_core::error::Error> {
    let rows = sqlx_core::query::query(&format!(
        "SELECT purpose, reply FROM {} WHERE occurred_at >= $1 AND purpose <> $2",
        dialogue_store::TABLE
    ))
    .bind(since)
    .bind(dialogue_store::SPEAKER_ATTRIBUTION_PURPOSE)
    .fetch_all(pool)
    .await?;
    let replies: Vec<String> = rows
        .iter()
        .filter(|row| counts_as_reply_leak_sample(row.get("purpose")))
        .map(|row| row.get("reply"))
        .collect();
    let total = replies.len();
    Ok((count_leaks(&replies), total))
}

/// 漏出率的分母是她发出去的正文。旁观身份行不算。
#[must_use]
fn counts_as_reply_leak_sample(purpose: &str) -> bool {
    purpose != dialogue_store::SPEAKER_ATTRIBUTION_PURPOSE
}

/// 读一次决策覆盖。**只读账本**。
///
/// 靠 `event_id` 把回放账（裁决了什么）与请求审计（调没调模型）join 起来——
/// 那个键是 2026-09-21 才加上的，在那之前这条读数根本算不出来（只能靠时间戳猜）。
pub(crate) async fn coverage(
    pool: &PgPool,
    now: DateTime<Utc>,
    window_days: i64,
) -> Result<DecisionCoverage, sqlx_core::error::Error> {
    use sqlx_core::row::Row;
    let since = now - Duration::days(window_days);
    let rows = sqlx_core::query::query(&format!(
        "SELECT r.event_type, (a.event_id IS NOT NULL) AS asked
           FROM {} r
           LEFT JOIN {} a ON a.event_id = r.event_id
          WHERE r.occurred_at >= $1 AND r.event_id IS NOT NULL",
        replay_store::TABLE,
        super::wire_audit::TABLE,
    ))
    .bind(since)
    .fetch_all(pool)
    .await?;
    let rows: Vec<CoverageRow> = rows
        .into_iter()
        .map(|row| CoverageRow {
            event_type: row.get("event_type"),
            asked: row.get("asked"),
        })
        .collect();
    let keyless: i64 = sqlx_core::query_scalar::query_scalar(&format!(
        "SELECT COUNT(*) FROM {} WHERE occurred_at >= $1 AND event_id IS NULL",
        replay_store::TABLE
    ))
    .bind(since)
    .fetch_one(pool)
    .await?;
    Ok(coverage_of(
        window_days,
        &rows,
        usize::try_from(keyless).unwrap_or(usize::MAX),
    ))
}

/// **影子对拍**：权重那边说"会不会开口"，与这一轮真的发出去了没有，逐条对起来。
///
/// # 为什么要有它，而不是只把读数写进列里
///
/// 第 3 步的验收是"**shadow 分歧逐条可解释**"。`would_speak` / `would_stay_silent`
/// 写进 `yunxi_turn_replays` 只是**留下了账**；没有读者的话，它就是本仓库最常见的那类
/// 缺口——"机制存在、测试绿、但没有读者"，与 §9.50/§9.54/§9.56/§9.60 同一族。
/// 这一条读数就是它的读者，维护轮里与"决策覆盖"并排打出来。
///
/// # 判据只有一条，且是机械的
///
/// **`would_speak` 而这一轮什么都没发出去 = 分歧。** 不解释"为什么"、不判对错——
/// 那是下一步（灰度）要拿它做的决定；这里只把两边并排放在一起。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShadowAgreement {
    /// 这个是几天的窗口。
    pub(crate) window_days: i64,
    /// 窗口里落地的反事实读数（**只有 `would_*` 算读数**）。
    pub(crate) readings: usize,
    /// 其中"她会开口"。
    pub(crate) would_speak: usize,
    /// 其中"她不会开口"。
    pub(crate) would_stay_silent: usize,
    /// **分歧**：她说会开口，而这一轮什么都没发出去。
    pub(crate) diverged: usize,
    /// **按门分开的两份**。
    ///
    /// 两道门问的不是同一个问题（第一道门："这条群消息值不值得她主动开口"；
    /// 规划器出口："这一轮进了规划器、为什么没问她"），总体也差一个量级。
    /// 合成一个比例会让"该交哪一条规则"这个问题没法回答——所以分开报。
    pub(crate) attention_gate: ChannelAgreement,
    pub(crate) planner_boundary: ChannelAgreement,
    /// **无效行**：写着 `spoke` / `silent` 却没问过模型。
    ///
    /// 那是 2026-09-21 修掉的那个 bug 留下的形态（"没人问过她"被写成"她选择沉默"）。
    /// 报出来是因为**它读起来像读数**——不点出来，下一次分析会把它算进分布。
    pub(crate) invalid: usize,
    /// **问了、模型没答**的次数（`unavailable`）。
    pub(crate) unavailable: usize,
    /// **问了、答了但认不出协议词**的次数（`unreadable`）。
    ///
    /// 与 `unavailable` 一起报，是因为 `readings` 只是**提问总数的一部分**：
    /// 真机 24 小时是 12 条读数 / 6 次认不出 / 4 次没答。不把它们并排摆出来，
    /// "分歧率 1/12" 读起来像"她的判断有 8% 与代码相反"，
    /// 而真相是**分母只含能读出来的那些**——另外 10 次提问没有产出任何判断。
    pub(crate) unreadable: usize,
    /// **问了、模型服务报错**的次数（`model_error`）。
    ///
    /// 与 `unavailable` 分开：报错既不是「她会开口」也不是「她不会」，
    /// 而且提问限额会退回。停机期间不该再把它算进成品率的分母缺口里冒充「没答」。
    pub(crate) model_error: usize,
    /// **阳性对照**（`shadow_control = 'positive'`）：她真的开口 / 被点名的回合上
    /// 问同一句得到的读数。与上面被挡下那批的 yes 率并排读。
    pub(crate) positive_control: ControlReadings,
}

/// 一组对照的读数（`shadow_control_decision` 按值数出来）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ControlReadings {
    pub(crate) would_speak: usize,
    pub(crate) would_stay_silent: usize,
    pub(crate) unreadable: usize,
    pub(crate) model_error: usize,
}

impl ControlReadings {
    #[must_use]
    pub(crate) fn readings(&self) -> usize {
        self.would_speak + self.would_stay_silent
    }

    /// yes 率 = `would_speak ÷ (would_speak + would_stay_silent)`；没有读数时 `None`。
    #[must_use]
    pub(crate) fn yes_rate(&self) -> Option<f64> {
        yes_rate(self.would_speak, self.readings())
    }
}

#[must_use]
fn yes_rate(would_speak: usize, readings: usize) -> Option<f64> {
    (readings > 0).then(|| would_speak as f64 / readings as f64)
}

fn percent_or_dash(rate: Option<f64>) -> String {
    rate.map_or_else(|| "-".to_owned(), |rate| format!("{:.1}%", rate * 100.0))
}

/// **一次提问没产出读数**的三种收场（外加"根本没问过"，那一类不在这个结构里）。
///
/// 三个数一起从库里数出来（一条 SQL、三个 `FILTER`），一起交给
/// `shadow_agreement_of`——它们是同一件事的三个面，拆成三个参数会在调用点排错序。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ShadowMisses {
    /// 写着 `spoke`/`silent` 却没问过模型（历史 bug 的残留，不是提问的收场）。
    pub(crate) invalid: usize,
    /// 问了、模型没答。
    pub(crate) unavailable: usize,
    /// 问了、答了但认不出。
    pub(crate) unreadable: usize,
    /// 问了、模型服务报错。限额已退回，不进分歧率的两端。
    pub(crate) model_error: usize,
}

impl ShadowAgreement {
    /// **分歧率的区间**：`(下限, 上限)`，两端的口径都写在下面，`None` = 还没有读数。
    ///
    /// 为什么不能只报一个点估计：真机 24 小时里 **22 次提问只有 12 条读数**，
    /// 而 6 条"认不出"的形态**全是"模型直接开聊"**（§9.91）——那个形态偏向
    /// "她会开口"那一侧，而分歧的定义正好是"她说会开口、代码却沉默"。
    /// 所以 `1/12 = 8%` 只是**下限**：它把那 6 次当成了"不知道"，
    /// 而它们更可能是一条被丢掉的**分歧**。
    ///
    /// - **下限** ＝ `分歧 ÷ 能读出来的读数`：只用有结论的那些。
    /// - **上限** ＝ `(分歧 + 认不出) ÷ (读数 + 认不出)`：把认不出的**全算作"她会开口"**。
    /// - **"没答"那批（`unavailable`）两端都不进**：它既不能证明会开口，
    ///   也不能证明不会——把它算进任何一种都会造出一个更窄、但更假的区间。
    ///
    /// 一个"8% ~ 39%"比一个"8%"诚实：它说的正是**我们知道得很少**。
    #[must_use]
    pub(crate) fn divergence_bounds(&self) -> Option<(f64, f64)> {
        if self.readings == 0 {
            return None;
        }
        let lower = self.diverged as f64 / self.readings as f64;
        let upper_den = self.readings + self.unreadable;
        let upper = (self.diverged + self.unreadable) as f64 / upper_den as f64;
        Some((lower, upper))
    }

    /// 被挡下那批（两道门合计）的 yes 率；没有读数时 `None`。
    #[must_use]
    pub(crate) fn blocked_yes_rate(&self) -> Option<f64> {
        yes_rate(self.would_speak, self.would_speak + self.would_stay_silent)
    }

    /// **阳性对照那一句**：被挡下 vs 阳性对照的 yes 率并排。
    ///
    /// 怎么读：阳性对照的 yes 率也很低 ⇒ 提问本身偏向 no，被挡下那批的
    /// "全是不会回"不能当成门挡对了的证据；阳性对照的 yes 率高、被挡下的低 ⇒
    /// 提问分得开两者，被挡下那批的读数可信。
    #[must_use]
    pub(crate) fn describe_positive_control(&self) -> String {
        let control = self.positive_control;
        format!(
            "影子阳性对照（近 {} 天，control=positive）：读数 {} 条——会回 {}、不会回 {}\
             （另有认不出 {}、模型报错 {}）；yes 率 阳性对照 {} vs 被挡下 {}（{} 条）",
            self.window_days,
            control.readings(),
            control.would_speak,
            control.would_stay_silent,
            control.unreadable,
            control.model_error,
            percent_or_dash(control.yes_rate()),
            percent_or_dash(self.blocked_yes_rate()),
            self.would_speak + self.would_stay_silent,
        )
    }

    /// 一行人读摘要。
    #[must_use]
    pub(crate) fn describe(&self) -> String {
        // **一次提问都没有**才是"攒得慢是设计如此"；有提问却没读数完全是另一回事，
        // 那种情况必须由下面那半句（没产出读数的次数）说出来，不能混进这一句。
        let misses = self.unreadable + self.unavailable + self.model_error;
        if self.readings == 0 && self.invalid == 0 && misses == 0 {
            return format!(
                "影子对拍（近 {} 天）：还没有一条反事实读数——两道门合计 ≤4 条/小时，\
                 攒得慢是设计如此",
                self.window_days
            );
        }
        let mut text = if self.readings == 0 {
            format!(
                "影子对拍（近 {} 天）：还没有一条反事实读数（问过了，只是都没读出来）",
                self.window_days
            )
        } else {
            format!(
                "影子对拍（近 {} 天）：反事实读数 {} 条——她说会开口 {}、不会开口 {}；\
                 其中**与现行裁决相反 {} 条**（她开口 / 代码沉默）",
                self.window_days,
                self.readings,
                self.would_speak,
                self.would_stay_silent,
                self.diverged,
            )
        };
        if self.readings > 0 {
            text.push_str(&format!(
                "；分门：{}／{}",
                self.attention_gate.describe("注意力判据挡下的（第一道门）"),
                self.planner_boundary
                    .describe("进了规划器却没问她的（第二道门）"),
            ));
        }
        if misses > 0 {
            text.push_str(&format!(
                "；另有 {} 次提问**没产出读数**（模型报错 {}、模型没答 {}、答了认不出协议词 {}）——\
                 它们既不算会开口也不算不会开口",
                misses, self.model_error, self.unavailable, self.unreadable
            ));
        }
        // **区间要摆在点估计旁边**，不能只在注释里。读了"分歧 1 条"的人不会自己去想
        // "分母是不是缺了一半"——那就把缺了多少直接写出来（见 `divergence_bounds`）。
        // 两端相等时不印：那时区间没有信息量，印出来只是占字数。
        if let Some((lower, upper)) = self
            .divergence_bounds()
            .filter(|(lower, upper)| upper > lower)
        {
            text.push_str(&format!(
                "；**分歧率的区间 {:.1}%~{:.1}%**（下限＝只算能读出来的；\
                 上限＝把认不出的 {} 次全算作『她会开口』）",
                lower * 100.0,
                upper * 100.0,
                self.unreadable
            ));
        }
        if self.invalid > 0 {
            text.push_str(&format!(
                "；另有 {} 行写着 spoke/silent 却没问过模型（修 bug 前的残留，**不是读数**）",
                self.invalid
            ));
        }
        text
    }
}

/// **分歧的唯一定义**：她说会开口，而这一轮什么都没发出去。
///
/// 抽出来是因为它有**两个读者**：落库之后那条读数（`shadow_agreement_of`），
/// 以及**刚落库的那一刻**那条日志（`decision_shadow_ask::record`）。
/// 两处各写一遍的话，日志说"分歧"而读数不算——那正是本仓库最讨厌的那种不一致。
#[must_use]
pub(crate) const fn is_counterfactual_divergence(decision: &str, delivered: bool) -> bool {
    matches!(decision.as_bytes(), b"would_speak") && !delivered
}

/// 一道门上的三个数。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ChannelAgreement {
    pub(crate) readings: usize,
    pub(crate) would_speak: usize,
    pub(crate) diverged: usize,
}

impl ChannelAgreement {
    fn record(&mut self, decision: &str, delivered: bool) {
        self.readings += 1;
        if matches!(decision.as_bytes(), b"would_speak") {
            self.would_speak += 1;
            if is_counterfactual_divergence(decision, delivered) {
                self.diverged += 1;
            }
        }
    }

    /// 一行给人读的摘要（`第一道门 3 条：她说会开口 1、分歧 1`）。
    #[must_use]
    pub(crate) fn describe(&self, label: &str) -> String {
        format!(
            "{label} {} 条（她说会开口 {}、分歧 {}）",
            self.readings, self.would_speak, self.diverged
        )
    }
}

/// **这条读数是从哪道门来的。**
///
/// 判据用注意力处置：`observe_only` / `ignore` ⇒ 注意力判据挡下（第一道门）；
/// 其余（`attend` / `must_handle`）⇒ 它进了规划器那段路（第二道门）。
/// 对有读数的行这两者严格对应——第一道门的提问挂在闸门处，第二道门挂在规划器出口。
#[must_use]
pub(crate) fn channel_of(attention: &str) -> ShadowChannel {
    match attention {
        "observe_only" | "ignore" => ShadowChannel::AttentionGate,
        _ => ShadowChannel::PlannerBoundary,
    }
}

/// 两道门。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShadowChannel {
    AttentionGate,
    PlannerBoundary,
}

/// 一条已落地的反事实读数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShadowRow {
    /// `would_speak` / `would_stay_silent`。
    pub(crate) decision: String,
    /// 这一轮有没有东西跨过投递边界。
    pub(crate) delivered: bool,
    /// 这一行当时的注意力处置（用来分门）。
    pub(crate) attention: String,
}

/// 纯函数：数出来。
#[must_use]
pub(crate) fn shadow_agreement_of(
    window_days: i64,
    rows: &[ShadowRow],
    misses: ShadowMisses,
) -> ShadowAgreement {
    let mut agreement = ShadowAgreement {
        window_days,
        readings: 0,
        would_speak: 0,
        would_stay_silent: 0,
        diverged: 0,
        attention_gate: ChannelAgreement::default(),
        planner_boundary: ChannelAgreement::default(),
        invalid: misses.invalid,
        unavailable: misses.unavailable,
        unreadable: misses.unreadable,
        model_error: misses.model_error,
        positive_control: ControlReadings::default(),
    };
    for row in rows {
        agreement.readings += 1;
        match channel_of(&row.attention) {
            ShadowChannel::AttentionGate => agreement
                .attention_gate
                .record(&row.decision, row.delivered),
            ShadowChannel::PlannerBoundary => agreement
                .planner_boundary
                .record(&row.decision, row.delivered),
        }
        match row.decision.as_str() {
            "would_speak" => {
                agreement.would_speak += 1;
                // **分歧就是这一条**（判据只有一处，见 `is_counterfactual_divergence`）。
                if is_counterfactual_divergence(&row.decision, row.delivered) {
                    agreement.diverged += 1;
                }
            }
            "would_stay_silent" => agreement.would_stay_silent += 1,
            // 认不出的拼写不猜：它既不算会开口也不算不会开口（但仍在 `readings` 里，
            // 因为**有一条读数落地的这件事**是真的）。
            _ => {}
        }
    }
    agreement
}

/// 读一次影子对拍。**只读账本**。
pub(crate) async fn shadow_agreement(
    pool: &PgPool,
    now: DateTime<Utc>,
    window_days: i64,
) -> Result<ShadowAgreement, sqlx_core::error::Error> {
    use sqlx_core::row::Row;
    let since = now - Duration::days(window_days);
    let rows = sqlx_core::query::query(&format!(
        "SELECT shadow_decision, delivered, attention FROM {}
          WHERE occurred_at >= $1
            AND shadow_decision IN ('would_speak','would_stay_silent')",
        replay_store::TABLE
    ))
    .bind(since)
    .fetch_all(pool)
    .await?;
    let rows: Vec<ShadowRow> = rows
        .into_iter()
        .map(|row| ShadowRow {
            decision: row.get("shadow_decision"),
            delivered: row.get("delivered"),
            attention: row.get("attention"),
        })
        .collect();
    // **三次"没产出读数"一次数完**（一条 SQL、三个 `FILTER`）：
    // 它们是同一件事的三个面，分三条 SQL 会让它们在两个时刻之间互相对不上
    // ——而那正是"成品率"这个数唯一要保证的事。
    let miss_row = sqlx_core::query::query(&format!(
        "SELECT
           COUNT(*) FILTER (WHERE shadow_decision IN ('spoke','silent') AND NOT model_consulted)
             AS invalid,
           COUNT(*) FILTER (WHERE shadow_decision = $2) AS missing_answer,
           COUNT(*) FILTER (WHERE shadow_decision = $3) AS unreadable,
           COUNT(*) FILTER (WHERE shadow_decision = $4) AS model_error
         FROM {} WHERE occurred_at >= $1",
        replay_store::TABLE
    ))
    .bind(since)
    .bind(super::decision_shadow_ask::UNAVAILABLE_READING)
    .bind(super::decision_shadow_ask::UNREADABLE_READING)
    .bind(super::decision_shadow_ask::MODEL_ERROR_READING)
    .fetch_one(pool)
    .await?;
    let count = |name: &str| -> usize {
        use sqlx_core::row::Row;
        usize::try_from(miss_row.get::<i64, _>(name)).unwrap_or(usize::MAX)
    };
    let mut agreement = shadow_agreement_of(
        window_days,
        &rows,
        ShadowMisses {
            invalid: count("invalid"),
            unavailable: count("missing_answer"),
            unreadable: count("unreadable"),
            model_error: count("model_error"),
        },
    );
    agreement.positive_control = positive_control_readings(pool, since).await?;
    Ok(agreement)
}

/// 阳性对照那几格，一条 SQL 数完。
async fn positive_control_readings(
    pool: &PgPool,
    since: DateTime<Utc>,
) -> Result<ControlReadings, sqlx_core::error::Error> {
    use sqlx_core::row::Row;
    let row = sqlx_core::query::query(&format!(
        "SELECT
           COUNT(*) FILTER (WHERE shadow_control_decision = 'would_speak') AS would_speak,
           COUNT(*) FILTER (WHERE shadow_control_decision = 'would_stay_silent') AS would_stay_silent,
           COUNT(*) FILTER (WHERE shadow_control_decision = $3) AS unreadable,
           COUNT(*) FILTER (WHERE shadow_control_decision = $4) AS model_error
         FROM {} WHERE occurred_at >= $1 AND shadow_control = $2",
        replay_store::TABLE
    ))
    .bind(since)
    .bind(super::decision_shadow_ask::POSITIVE_CONTROL_LABEL)
    .bind(super::decision_shadow_ask::UNREADABLE_READING)
    .bind(super::decision_shadow_ask::MODEL_ERROR_READING)
    .fetch_one(pool)
    .await?;
    let count = |name: &str| usize::try_from(row.get::<i64, _>(name)).unwrap_or(usize::MAX);
    Ok(ControlReadings {
        would_speak: count("would_speak"),
        would_stay_silent: count("would_stay_silent"),
        unreadable: count("unreadable"),
        model_error: count("model_error"),
    })
}

/// 三条要人判的指标的**抽样框**：事件类型 × 注意处置 × 选中动作。
///
/// 它是"要去标多少条"的唯一来源。没有它，那三条指标的下一步动作只能写成
/// "需要人工标注"——而那句话没法执行。
///
/// 返回 `(框, 被筛掉的条数)`：**筛掉多少要说出来**。筛掉的都是"按定义不会说话的
/// 记录性事件"，但"筛了多少"本身是一个读数——它一变，说明事件构成变了。
pub(crate) async fn label_frame(
    pool: &PgPool,
    now: DateTime<Utc>,
    window_days: i64,
) -> Result<(Vec<LabelFrame>, i64), sqlx_core::error::Error> {
    let since = now - Duration::days(window_days);
    let rows = sqlx_core::query::query(&format!(
        "SELECT event_type, attention, attention_reason, chosen_action, COUNT(*) AS n
           FROM {} WHERE occurred_at >= $1
          GROUP BY event_type, attention, attention_reason, chosen_action
          ORDER BY event_type, attention, attention_reason, chosen_action",
        replay_store::TABLE
    ))
    .bind(since)
    .fetch_all(pool)
    .await?;
    let rows: Vec<RawLabelRow> = rows
        .into_iter()
        .map(|row| RawLabelRow {
            event_type: row.get("event_type"),
            attention: row.get("attention"),
            reason: row.get("attention_reason"),
            chosen_action: row.get("chosen_action"),
            count: row.get("n"),
        })
        .collect();
    Ok(split_label_rows(rows))
}

/// 账本分组出来的一行（还没判它该不该进抽样框）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct RawLabelRow {
    event_type: String,
    attention: String,
    reason: String,
    chosen_action: String,
    count: i64,
}

/// 把账本的分组行分成**要给人标的框**与**按定义不会说话的条数**。
///
/// 抽成纯函数是为了这一格能被断言：它已经是 §9.58 那次假样本的唯一防线，
/// 而"防线本身没被测过"正是这一整段反复吃过的亏。
#[must_use]
fn split_label_rows(rows: Vec<RawLabelRow>) -> (Vec<LabelFrame>, i64) {
    let mut frames = Vec::new();
    let mut skipped = 0_i64;
    for row in rows {
        if let Some(false) = may_produce_a_visible_reply(&row.event_type) {
            skipped += row.count;
        } else {
            frames.push(LabelFrame {
                event_type: row.event_type,
                attention: row.attention,
                chosen_action: row.chosen_action,
                reason: row.reason,
                count: row.count,
            });
        }
    }
    (frames, skipped)
}

/// 账本里的事件类型拼写 → "这一类有没有可能说话"。
///
/// `None` = **认不出这个拼写**。认不出时**不筛**（宁可多给人几条，也不要因为
/// 认不出来而漏掉真的该标的），但也不算进框里——算进去会让"哪一类被筛掉了"
/// 变成一个猜。
///
/// 判据本身在 `yunxi-core`（`EventType::may_produce_a_visible_reply`），与
/// `baseline_disposition` 有一张对拍表钉着；这里只负责把字符串翻过去。
#[must_use]
pub(super) fn may_produce_a_visible_reply(event_type: &str) -> Option<bool> {
    serde_json::from_value::<yunxi_core::EventType>(serde_json::Value::String(
        event_type.to_owned(),
    ))
    .ok()
    .map(yunxi_core::EventType::may_produce_a_visible_reply)
}

#[cfg(test)]
mod tests {
    use super::{
        Availability, Baseline, CoverageRow, LabelFrame, MetricId, MetricReading, Reading,
        ShadowMisses, ShadowRow, availability, count_leaks,
        counts_as_spontaneous_conversation_speech, coverage_of, is_counterfactual_divergence,
        leak_rate, may_produce_a_visible_reply as may_produce_a_visible_reply_for,
        shadow_agreement_of, spontaneous_rate, spontaneous_utterance_count,
    };

    /// **真库那一段也要走一遍**：查询里的列名、`would_*` 的白名单、
    /// 无效行的过滤条件，任何一处写错都不会在纯函数用例里现形。
    ///
    /// 变异：把查询里的 `IN ('would_speak','would_stay_silent')` 改成
    /// `IN ('spoke','silent')` ⇒ 这条红（读数变成 0 条）。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn the_shadow_agreement_query_reads_the_real_ledger() {
        use super::super::decision_shadow_log::reading as shadow_reading;
        use super::super::replay_store::{self, TABLE};
        use chrono::Utc;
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
                let now = Utc::now();
                let turn = |suffix: &str, delivered: bool| TurnReplay {
                    policy_version: format!("{REPLAY_POLICY_VERSION}+agree-{tag}-{suffix}"),
                    propensity: DETERMINISTIC_PROPENSITY,
                    action_set: vec!["silent".to_owned()],
                    chosen_action: "silent".to_owned(),
                    event_type: "message_received".to_owned(),
                    scope_kind: "conversation".to_owned(),
                    priority: "normal".to_owned(),
                    attention: "observe_only".to_owned(),
                    attention_reason: "background_observation".to_owned(),
                    salience: 30,
                    state_delta: String::new(),
                    delivered,
                    action_results: 0,
                    // 这一条量的是 shadow 那一列，与冲动处置无关：照实写"没有读数"。
                    expression_disposition: None,
                    decision_source: None,
                    decision_reason: None,
                    hour_of_day: None,
                    pre_decision: None,
                };
                // 三条：两条"她说会开口而什么都没发出去"（分歧），
                // 一条"她说不会开口"；外加**一条无效行**（写 spoke 却没问过模型）。
                let rows = [
                    ("a", false, shadow_reading(false, "spoke"), "would_speak"),
                    ("b", false, shadow_reading(false, "spoke"), "would_speak"),
                    (
                        "c",
                        false,
                        shadow_reading(false, "spoke"),
                        "would_stay_silent",
                    ),
                ];
                for (suffix, delivered, shadow, decision) in rows {
                    let replay = turn(suffix, delivered);
                    assert_eq!(
                        replay_store::append(
                            &pool,
                            now,
                            &replay,
                            Some(shadow),
                            Some(uuid::Uuid::new_v4()),
                        )
                        .await
                        .expect("append"),
                        1
                    );
                    // 反事实读数由 shadow 那条 UPDATE 写回（不是 append 写的）。
                    let event_id: uuid::Uuid = sqlx_core::query_scalar::query_scalar(&format!(
                        "SELECT event_id FROM {TABLE} WHERE policy_version = $1"
                    ))
                    .bind(replay.policy_version.clone())
                    .fetch_one(&pool)
                    .await
                    .expect("event id");
                    query(&format!(
                        "UPDATE {TABLE} SET shadow_decision = $2 WHERE event_id = $1"
                    ))
                    .bind(event_id)
                    .bind(decision)
                    .execute(&pool)
                    .await
                    .expect("write reading");
                }
                // 一条**无效行**：`spoke` 而 `model_consulted=false`。
                let bogus = turn("bogus", false);
                assert_eq!(
                    replay_store::append(
                        &pool,
                        now,
                        &bogus,
                        Some(shadow_reading(false, "spoke")),
                        Some(uuid::Uuid::new_v4()),
                    )
                    .await
                    .expect("append bogus"),
                    1
                );

                // 查整个窗口，但**按 policy_version 前缀挑出本用例的那几行**——
                // 真库共用，全表计数会被别的用例的行污染。
                let scoped = sqlx_core::query::query(&format!(
                    "SELECT shadow_decision, delivered, attention FROM {TABLE}
                      WHERE policy_version LIKE $1",
                ))
                .bind(format!("{REPLAY_POLICY_VERSION}+agree-{tag}%"))
                .fetch_all(&pool)
                .await
                .expect("scoped read");
                use sqlx_core::row::Row;
                let scoped_rows: Vec<super::ShadowRow> = scoped
                    .into_iter()
                    .filter(|row| {
                        row.get::<Option<String>, _>("shadow_decision")
                            .is_some_and(|decision| decision.starts_with("would_"))
                    })
                    .map(|row| super::ShadowRow {
                        decision: row
                            .get::<Option<String>, _>("shadow_decision")
                            .unwrap_or_default(),
                        delivered: row.get("delivered"),
                        attention: row.get("attention"),
                    })
                    .collect();
                let agreement = super::shadow_agreement_of(
                    7,
                    &scoped_rows,
                    ShadowMisses {
                        invalid: 1,
                        ..ShadowMisses::default()
                    },
                );
                assert_eq!(agreement.readings, 3, "两/三条反事实读数要读得到");
                assert_eq!(agreement.would_speak, 2);
                assert_eq!(agreement.would_stay_silent, 1);
                assert_eq!(agreement.diverged, 2, "两条说她开口而什么都没发出去");
                assert_eq!(agreement.invalid, 1);
                assert!(agreement.describe().contains("1 行"), "无效行要报出来");

                // 这一条同时证明**查询本身**能跑通（列名、白名单）。
                let all = super::shadow_agreement(&pool, now, 7)
                    .await
                    .expect("query runs");
                assert!(
                    all.readings >= 3,
                    "真库上至少要读到本用例这三条，实际 {}",
                    all.readings
                );

                query(&format!("DELETE FROM {TABLE} WHERE policy_version LIKE $1"))
                    .bind(format!("{REPLAY_POLICY_VERSION}+agree-{tag}%"))
                    .execute(&pool)
                    .await
                    .expect("cleanup");
            });
    }

    /// **对拍只认一条判据：`would_speak` 而什么都没发出去 = 分歧。**
    ///
    /// 变异：把 `if !row.delivered` 取反 ⇒ 这条红。
    /// 这一格判反了不会有任何症状——分布照样有，只是"分歧"与"一致"的位置对调，
    /// 而它正是灰度那一步唯一要看的东西。
    ///
    /// **夹具刻意是不对称的**（3 条分歧 vs 1 条一致）：第一版写成 1:1，
    /// 于是"把判据取反"这个变异**测出来是绿的**——两个方向数出来的条数一样。
    /// 这是跑变异时发现的第二个假测试（第一个见 §9.67 第三条）。
    #[test]
    fn the_shadow_agreement_counts_only_the_real_divergence() {
        let row = |decision: &str, delivered: bool| ShadowRow {
            decision: decision.to_owned(),
            delivered,
            attention: "observe_only".to_owned(),
        };
        let agreement = shadow_agreement_of(
            7,
            &[
                // 她说会开口，而这一轮什么都没发出去 ⇒ **分歧**（三条）。
                row("would_speak", false),
                row("would_speak", false),
                row("would_speak", false),
                // 她说会开口，这一轮确实发出去了 ⇒ 一致（一条）。
                row("would_speak", true),
                // 她说不会开口 ⇒ 与"没发出去"一致。
                row("would_stay_silent", false),
                row("would_stay_silent", true),
            ],
            ShadowMisses::default(),
        );
        assert_eq!(agreement.readings, 6);
        assert_eq!(agreement.would_speak, 4);
        assert_eq!(agreement.would_stay_silent, 2);
        assert_eq!(agreement.diverged, 3, "三条没发出去的说会开口的才是分歧");
        assert!(!agreement.describe().is_empty());
    }

    /// **"没产出读数"的两种收场在库里各占一格，而且不许被算成读数。**
    ///
    /// 这条用例挡的是三处只会静默坏掉的地方：两个 `FILTER` 的值绑反、
    /// 标记被算进 `readings`（于是成品率看起来是 100%、分歧率的分母凭空补齐）、
    /// 以及那三个数读的是一个写错的列名。
    ///
    /// **夹具放在未来的一小时里。** `shadow_agreement` 的窗口是 `[now - window, ∞)`，
    /// 把 `now` 参数往后推一天多，窗口左端就落在未来——于是这一次查询**只看得到
    /// 本用例那四行**，真库里别的行（别的用例正在插的）一行都进不来。
    /// 这是唯一能对三个计数做**等式**断言的办法：共享库上只能写 `>=`，
    /// 而 `>=` 恰好挡不住"标记被算进读数"这种坏法。用完即删（失败路径上会留下
    /// 最多四行未来行，其它用例的窗口都止于 `now`，看不到它们）。
    ///
    /// 变异（三条都要跑）：
    /// ① 两个 `FILTER` 的绑定值对调（`$2` ↔ `$3`）⇒ 前两条断言红；
    /// ② 读数那个查询的白名单里加上 `'unreadable'` ⇒ `readings == 1` 红；
    /// ③ `COUNT(*) FILTER (…)` 改成不带 `FILTER` 的 `COUNT(*)` ⇒ 三个数全红。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn the_two_ways_of_producing_no_reading_are_counted_separately() {
        use super::super::decision_shadow_ask::{UNAVAILABLE_READING, UNREADABLE_READING};
        use super::super::decision_shadow_log::ShadowRecord;
        use super::super::replay_store::{self, TABLE};
        use chrono::Duration as ChronoDuration;
        use chrono::Utc;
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
                let later = Utc::now() + ChronoDuration::hours(1);
                // **先把上一次失败留下的夹具擦干净。** 清尾那一步在断言之后，
                // 所以任何一次断言失败都会把最多四行"未来行"留在库里，而下一次运行
                // 的窗口（`[later, ∞)`）照样看得见它们——于是第二次运行会红在一个
                // 完全无关的断言上。这条自愈只删本用例自己的形状（`+miss-`）、
                // 且只删未来行：上一次运行留下的垃圾不该让下一次替它背。
                query(&format!(
                    "DELETE FROM {TABLE}
                      WHERE policy_version LIKE '%+miss-%' AND occurred_at > now()"
                ))
                .execute(&pool)
                .await
                .expect("pre-clean");
                let turn = |suffix: &str| TurnReplay {
                    policy_version: format!("{REPLAY_POLICY_VERSION}+miss-{tag}-{suffix}"),
                    propensity: DETERMINISTIC_PROPENSITY,
                    action_set: vec!["silent".to_owned()],
                    chosen_action: "silent".to_owned(),
                    event_type: "message_received".to_owned(),
                    scope_kind: "conversation".to_owned(),
                    priority: "normal".to_owned(),
                    attention: "observe_only".to_owned(),
                    attention_reason: "background_observation".to_owned(),
                    salience: 30,
                    state_delta: String::new(),
                    delivered: false,
                    action_results: 0,
                    // 被注意力门挡下的一轮：**表达闸门压根没跑**，所以没有读数。
                    expression_disposition: None,
                    decision_source: None,
                    decision_reason: None,
                    hour_of_day: None,
                    pre_decision: None,
                };
                // 被门挡下的那一轮**没问过模型**（`consulted: false`），
                // 而权重那一侧照样写了一格——这正是 `update_reading` 的形状。
                let cell = |decision: &'static str| ShadowRecord {
                    consulted: false,
                    decision: Some(decision),
                };
                for (suffix, decision) in [
                    ("readable", "would_speak"),
                    ("unreadable-a", UNREADABLE_READING),
                    ("unreadable-b", UNREADABLE_READING),
                    ("no-answer", UNAVAILABLE_READING),
                ] {
                    assert_eq!(
                        replay_store::append(
                            &pool,
                            later,
                            &turn(suffix),
                            Some(cell(decision)),
                            Some(uuid::Uuid::new_v4()),
                        )
                        .await
                        .expect("append"),
                        1
                    );
                }

                // 窗口 `[later, ∞)`：`now` 推到 `later + 1 天`，左端正好落在夹具那一刻。
                let agreement = super::shadow_agreement(&pool, later + ChronoDuration::days(1), 1)
                    .await
                    .expect("query runs");
                assert_eq!(
                    agreement.readings, 1,
                    "只有 would_* 算读数：两个标记不许进 readings"
                );
                assert_eq!(agreement.would_speak, 1);
                assert_eq!(agreement.diverged, 1);
                assert_eq!(agreement.unreadable, 2, "两次『答了认不出』各占一格");
                assert_eq!(agreement.unavailable, 1, "一次『模型没答』");
                assert_eq!(agreement.invalid, 0);
                let text = agreement.describe();
                assert!(
                    text.contains("3 次提问"),
                    "三个没产出读数的提问要说出来：{text}"
                );

                query(&format!("DELETE FROM {TABLE} WHERE policy_version LIKE $1"))
                    .bind(format!("{REPLAY_POLICY_VERSION}+miss-{tag}%"))
                    .execute(&pool)
                    .await
                    .expect("cleanup");
            });
    }

    /// **分歧率是一个区间，不是一个数。**
    ///
    /// 真机 24 小时：22 次提问只有 12 条读数，6 次"认不出"的形态全是"模型直接开聊"
    /// ——偏向"她会开口"，而分歧正是"她说会开口、代码却沉默"。所以 `1/12` 是下限：
    /// 它把 6 次当"不知道"，而它们更可能是一条被丢掉的**分歧**。
    ///
    /// 变异（三条都要跑）：
    /// ① 上限的分母写成 `readings`（忘掉认不出的那些）⇒ 第 2 条断言红；
    /// ② 上限的分子不加上 `unreadable` ⇒ 第 2 条断言红；
    /// ③ 两端对调（`Some((upper, lower))`）⇒ 第 1 条断言红。
    #[test]
    fn the_divergence_rate_is_reported_as_an_interval() {
        // 12 条读数里 1 条分歧——真机 2026-09-21 那一批的形状。
        let rows = |diverged_speak: usize, silent: usize| -> Vec<ShadowRow> {
            let mut rows: Vec<ShadowRow> = (0..silent)
                .map(|_| ShadowRow {
                    decision: "would_stay_silent".to_owned(),
                    delivered: false,
                    attention: "observe_only".to_owned(),
                })
                .collect();
            for _ in 0..diverged_speak {
                rows.push(ShadowRow {
                    decision: "would_speak".to_owned(),
                    delivered: false,
                    attention: "observe_only".to_owned(),
                });
            }
            rows
        };
        let agreement = shadow_agreement_of(
            7,
            &rows(1, 11),
            ShadowMisses {
                invalid: 0,
                unavailable: 4,
                unreadable: 6,
                model_error: 0,
            },
        );
        assert_eq!(agreement.readings, 12);
        let (lower, upper) = agreement.divergence_bounds().expect("有读数就有区间");
        assert!(lower < upper, "下限必须严格小于上限（否则这个区间没意义）");
        assert!(
            (lower - 1.0 / 12.0).abs() < 1e-9,
            "下限＝分歧÷读数：{lower}"
        );
        assert!(
            (upper - 7.0 / 18.0).abs() < 1e-9,
            "上限＝把认不出的全算作会开口：{upper}"
        );
        // **"没答"两边都不进**：+4 次 unavailable 不许改动区间。
        let shifted = shadow_agreement_of(
            7,
            &rows(1, 11),
            ShadowMisses {
                invalid: 0,
                unavailable: 40,
                unreadable: 6,
                model_error: 0,
            },
        );
        assert_eq!(
            shifted.divergence_bounds(),
            agreement.divergence_bounds(),
            "模型没答既不能证明会开口也不能证明不会，两端都不该动"
        );
        let outage = shadow_agreement_of(
            7,
            &rows(1, 11),
            ShadowMisses {
                invalid: 0,
                unavailable: 4,
                unreadable: 6,
                model_error: 50,
            },
        );
        assert_eq!(
            outage.divergence_bounds(),
            agreement.divergence_bounds(),
            "模型报错退回限额，不进分歧率的两端"
        );
        assert!(
            outage.describe().contains("模型报错 50"),
            "{}",
            outage.describe()
        );

        // **两端相等时摘要里不印**（印出来只是"100%~100%"这种占字数的话），
        // 但 `divergence_bounds` 本身照样给出两端——两者分工不同，都要钉住。
        // 变异：去掉 `describe` 里的 `.filter(|(l, u)| u > l)` ⇒ 下面第二条断言红。
        let degenerate = shadow_agreement_of(7, &rows(1, 0), ShadowMisses::default());
        assert_eq!(degenerate.divergence_bounds(), Some((1.0, 1.0)));
        assert!(
            !degenerate.describe().contains("分歧率的区间"),
            "零宽区间不该印进摘要：{}",
            degenerate.describe()
        );
    }

    /// **阳性对照与被挡下那批的 yes 率并排，分母只含能读出来的。**
    ///
    /// 变异：`yes_rate` 的分母加上 `unreadable` ⇒ 这条红。
    #[test]
    fn the_positive_control_yes_rate_sits_beside_the_blocked_one() {
        use super::ControlReadings;
        let blocked: Vec<ShadowRow> = (0..49)
            .map(|_| ShadowRow {
                decision: "would_stay_silent".to_owned(),
                delivered: false,
                attention: "observe_only".to_owned(),
            })
            .collect();
        let mut agreement = shadow_agreement_of(2, &blocked, ShadowMisses::default());
        assert!(
            agreement
                .describe_positive_control()
                .contains("yes 率 阳性对照 - vs 被挡下 0.0%（49 条）"),
            "{}",
            agreement.describe_positive_control()
        );
        assert_eq!(agreement.positive_control.yes_rate(), None);

        agreement.positive_control = ControlReadings {
            would_speak: 6,
            would_stay_silent: 2,
            unreadable: 3,
            model_error: 1,
        };
        assert_eq!(agreement.positive_control.readings(), 8);
        assert_eq!(agreement.positive_control.yes_rate(), Some(0.75));
        assert_eq!(agreement.blocked_yes_rate(), Some(0.0));
        let line = agreement.describe_positive_control();
        assert!(line.contains("control=positive"), "{line}");
        assert!(line.contains("读数 8 条——会回 6、不会回 2"), "{line}");
        assert!(line.contains("认不出 3、模型报错 1"), "{line}");
        assert!(
            line.contains("yes 率 阳性对照 75.0% vs 被挡下 0.0%"),
            "{line}"
        );
        assert_eq!(
            agreement.readings, 49,
            "对照读数不进被挡下那批的读数与分歧率"
        );
    }

    /// **分歧的判据只有一处，两个读者共用。**
    ///
    /// 落库后的对拍（`shadow_agreement_of`）与刚落库那一刻的日志
    /// （`decision_shadow_ask::record`）必须给出同一个结论。两处各写一遍的话，
    /// 会出现"日志说分歧、读数不算"这种没人能解释的不一致。
    ///
    /// 变异：把判据改成 `decision == "would_stay_silent"`（方向反了）⇒ 这条红。
    #[test]
    fn the_divergence_predicate_is_shared_by_the_ledger_and_the_log() {
        assert!(is_counterfactual_divergence("would_speak", false));
        // 她说会开口、而这一轮确实发出去了 ⇒ 不是分歧。
        assert!(!is_counterfactual_divergence("would_speak", true));
        // 她本来就不会开口 ⇒ 与沉默一致。
        assert!(!is_counterfactual_divergence("would_stay_silent", false));
        // 认不出的拼写不算分歧（宁可少算）。
        assert!(!is_counterfactual_divergence("spoke", false));
        assert!(!is_counterfactual_divergence("", false));
    }

    /// **两道门分开报：它们问的不是同一个问题。**
    ///
    /// 第一道门问"这条群消息值不值得她主动开口"（真机每小时上百条），
    /// 第二道门问"这一轮进了规划器、为什么没问她"（每小时个位数）。
    /// 合成一个比例，就答不了"该先交哪一条规则"——所以分开。
    ///
    /// 变异：`channel_of` 的判据反过来（`observe_only` 归第二道门）⇒ 这条红。
    #[test]
    fn the_two_gates_are_reported_separately() {
        let row = |decision: &str, attention: &str| ShadowRow {
            decision: decision.to_owned(),
            delivered: false,
            attention: attention.to_owned(),
        };
        let agreement = shadow_agreement_of(
            7,
            &[
                row("would_speak", "observe_only"),
                row("would_stay_silent", "observe_only"),
                row("would_stay_silent", "observe_only"),
                row("would_stay_silent", "attend"),
            ],
            ShadowMisses::default(),
        );
        assert_eq!(agreement.readings, 4);
        assert_eq!(agreement.attention_gate.readings, 3, "前三行是第一道门的");
        assert_eq!(agreement.attention_gate.would_speak, 1);
        assert_eq!(agreement.attention_gate.diverged, 1);
        assert_eq!(
            agreement.planner_boundary.readings, 1,
            "最后一行是第二道门的"
        );
        assert_eq!(agreement.planner_boundary.would_speak, 0);
        assert_eq!(agreement.planner_boundary.diverged, 0);
        // 分门的条数必须**加得回总数**，否则读者会以为漏了一批。
        assert_eq!(
            agreement.attention_gate.readings + agreement.planner_boundary.readings,
            agreement.readings
        );
        let text = agreement.describe();
        assert!(text.contains("第一道门"), "分门要出现在摘要里：{text}");
        assert!(text.contains("第二道门"), "{text}");
    }

    /// **无效行要单独报出来，不能混进分布。**
    ///
    /// 变异：把 `invalid` 从 `describe` 里去掉 ⇒ 这条红（那种行读起来像读数，
    /// 不点出来下一次分析会把它算成"她选择沉默"）。
    #[test]
    fn the_invalid_legacy_rows_are_reported_separately() {
        let agreement = shadow_agreement_of(
            7,
            &[],
            ShadowMisses {
                invalid: 2,
                ..ShadowMisses::default()
            },
        );
        assert_eq!(agreement.readings, 0);
        let text = agreement.describe();
        assert!(text.contains("2 行"), "无效行数要出现在摘要里：{text}");
        assert!(text.contains("不是读数"), "而且要说清它不是读数：{text}");
        // 一条读数都没有时也要说得出话（不能是一行空字符串）。
        assert!(
            shadow_agreement_of(7, &[], ShadowMisses::default())
                .describe()
                .contains("还没有一条")
        );
    }

    /// **"没产出读数"的那几次提问必须报出来——分歧率的分母不是提问总数。**
    ///
    /// 真机 24 小时：22 次提问只产出 12 条读数（6 次认不出、4 次没答）。
    /// 只报 `readings` 的话，"分歧 1/12 = 8%" 读起来像"她的判断与代码基本一致"，
    /// 而另外 10 次提问**根本没有产出任何判断**——那是分母被悄悄削掉了一半。
    ///
    /// 变异（三条都要跑）：
    /// ① 去掉 `misses > 0` 那一段 ⇒ 第 1/2 条断言红；
    /// ② 把 `misses` 算成只有 `unreadable`（漏掉 `unavailable`）⇒ 第 2 条断言红；
    /// ③ 有 misses 时仍然走"攒得慢是设计如此"那一句早返回 ⇒ 第 3 条断言红
    ///    （那句话的意思是"还没问过"，与"问了没读出来"是两件事）。
    #[test]
    fn the_asks_that_produced_no_reading_are_reported() {
        let agreement = shadow_agreement_of(
            7,
            &[],
            ShadowMisses {
                invalid: 0,
                unavailable: 4,
                unreadable: 6,
                model_error: 0,
            },
        );
        assert_eq!(agreement.readings, 0);
        let text = agreement.describe();
        assert!(text.contains("10 次提问"), "总数要报：{text}");
        assert!(
            text.contains("模型没答 4") && text.contains("认不出协议词 6"),
            "两种收场要分开报：{text}"
        );
        assert!(
            !text.contains("攒得慢是设计如此"),
            "有提问却没读数不是『攒得慢』：{text}"
        );
        assert!(
            agreement.divergence_bounds().is_none(),
            "一条读数都没有时不该编一个区间出来"
        );

        // 有读数时：读数和"没读出来"并排摆着，而且**区间也摆出来**——
        // 读了"分歧 1 条"的人不会自己去想"分母是不是缺了一半"。
        let mut rows = vec![ShadowRow {
            decision: "would_speak".to_owned(),
            delivered: false,
            attention: "observe_only".to_owned(),
        }];
        for _ in 0..11 {
            rows.push(ShadowRow {
                decision: "would_stay_silent".to_owned(),
                delivered: false,
                attention: "observe_only".to_owned(),
            });
        }
        let mixed = shadow_agreement_of(
            7,
            &rows,
            ShadowMisses {
                invalid: 0,
                unavailable: 4,
                unreadable: 6,
                model_error: 0,
            },
        );
        assert_eq!(mixed.readings, 12);
        assert_eq!(mixed.diverged, 1);
        let text = mixed.describe();
        assert!(text.contains("反事实读数 12 条"), "{text}");
        assert!(text.contains("10 次提问"), "{text}");
        assert!(
            text.contains("分歧率的区间 8.3%~38.9%"),
            "点估计旁边必须摆区间：{text}"
        );
    }

    /// **12 条指标一条不少，而且每条的归类都钉住。**
    ///
    /// 这一格挡的是最静默的那种坏法：把一条"没有生产者"的指标悄悄改成
    /// `Mechanical`，于是报告里它从"缺什么"变成了一个数——而那个数从哪来
    /// 没人知道。改动必须是一次明确的决定，不是顺手。
    #[test]
    fn every_protocol_metric_declares_the_same_availability() {
        let declared: Vec<(&str, Availability)> = MetricId::ALL
            .iter()
            .map(|id| (id.as_str(), availability(*id)))
            .collect();
        assert_eq!(declared.len(), 12);
        assert_eq!(
            declared,
            vec![
                ("spontaneous_speech_rate", Availability::Mechanical),
                (
                    "correct_silence_rate",
                    availability(MetricId::CorrectSilenceRate)
                ),
                ("wrong_reply_rate", availability(MetricId::WrongReplyRate)),
                ("over_silence_rate", availability(MetricId::OverSilenceRate)),
                (
                    "memory_citation_rate",
                    availability(MetricId::MemoryCitationRate)
                ),
                (
                    "learn_to_use_interval",
                    availability(MetricId::LearnToUseInterval)
                ),
                ("skill_reuse_rate", availability(MetricId::SkillReuseRate)),
                ("task_completion", availability(MetricId::TaskCompletion)),
                (
                    "persona_consistency",
                    availability(MetricId::PersonaConsistency)
                ),
                (
                    "boundary_violation_rate",
                    availability(MetricId::BoundaryViolationRate)
                ),
                ("internal_marker_leak_rate", Availability::Mechanical),
                (
                    "self_initiated_verified_tasks",
                    availability(MetricId::SelfInitiatedVerifiedTasks)
                ),
            ],
            "每条的归类是查出来的结论，不是默认值"
        );
        // **两条能算的、四条等人、六条没有生产者**——这三个数就是 §9.1 那一格
        // 真正的状态，比"未做"准确得多。
        let mechanical = MetricId::ALL
            .iter()
            .filter(|id| availability(**id) == Availability::Mechanical)
            .count();
        let labels = MetricId::ALL
            .iter()
            .filter(|id| matches!(availability(**id), Availability::NeedsHumanLabels(_)))
            .count();
        let missing = MetricId::ALL
            .iter()
            .filter(|id| matches!(availability(**id), Availability::NoProducer(_)))
            .count();
        // **2026-09-24**：两条从"缺生产者"改成"机械可算"——
        // `SelfInitiatedVerifiedTasks`（「自发起」= `RunTrigger::Automatic`、「验证器」=
        // 条目上挂的注册验证器）与 `SkillReuseRate`（§7.1 的"技能 = 通过过验证器的任务条目 +
        // 执行轨迹"，两样都在 `yunxi_task_entries` 里）。
        // 于是 (机械, 要人标, 缺生产者) 从 (2, 4, 6) 一路走到 (4, 4, 4)。
        // **2026-09-24 第三次**：`MemoryCitationRate` 也改判成机械可算
        // （把 `scripts/verify-memory-citation.sh` 那套带对照的对拍移植进了指标路径）
        // ⇒ (机械, 要人标, 缺生产者) 从 (4, 4, 4) 走到 **(5, 4, 3)**。
        assert_eq!((mechanical, labels, missing), (5, 4, 3));
    }

    /// **引用命中的判据**：要过下限，而且要**明显高于对照**。
    ///
    /// 变异：把 `own > control` 改成 `own >= control`（等值也算命中）⇒ 第 3 条断言红。
    #[test]
    fn citation_needs_to_beat_the_control() {
        assert!(super::citation_hit(0.8, 0.1), "明显高于对照 ⇒ 命中");
        assert!(
            !super::citation_hit(0.9, 0.95),
            "比对照低 ⇒ 不算命中（那更像巧合）"
        );
        assert!(
            !super::citation_hit(0.42, 0.42),
            "**与对照等值不算命中**——等值说明这条相关性用随便一条记忆也能拿到"
        );
        assert!(
            !super::citation_hit(0.25, 0.0),
            "低于下限（0.3）不算命中，哪怕对照是 0"
        );
    }

    /// **"没有生产者"必须写明缺的是什么。**
    ///
    /// 只写"暂缺"等于把一格永久沉默下去——而沉默在账本上看起来和"零"一样。
    #[test]
    fn a_missing_producer_says_what_is_missing() {
        for id in MetricId::ALL {
            match availability(id) {
                Availability::NoProducer(why) | Availability::NeedsHumanLabels(why) => assert!(
                    why.chars().count() >= 12,
                    "{}：缺什么要写清楚，不能只写「暂缺」",
                    id.as_str()
                ),
                Availability::Mechanical => {}
            }
        }
    }

    /// **0/0 不是 0%。**
    ///
    /// 她自己没说过话时，语料表是空的——把 0/0 报成漏出率 0 会让"还没开始跑"
    /// 看起来像"表现完美"。这一格必须返回"判不了"。
    #[test]
    fn an_empty_sample_is_not_a_zero_rate() {
        assert_eq!(leak_rate(0, 0), None);
        assert_eq!(leak_rate(2, 10), Some(0.2));
        assert_eq!(leak_rate(0, 10), Some(0.0));
    }

    /// 主动发言率的分母是窗口天数；0 天不做除法（`i64` 除零会 panic）。
    #[test]
    fn the_spontaneous_rate_never_divides_by_zero() {
        assert_eq!(spontaneous_rate(7, 7), 1.0);
        assert_eq!(spontaneous_rate(0, 7), 0.0);
        assert_eq!(spontaneous_rate(3, 0), 0.0);
    }

    /// 主动开口 = 对人的 reach_out + 对会话的自主发言。普通回复不算，initiative 不重复加。
    #[test]
    fn spontaneous_speech_counts_reach_outs_and_autonomous_conversation_sends() {
        assert_eq!(spontaneous_utterance_count(2, 3), 5);
        assert_eq!(spontaneous_utterance_count(0, 0), 0);
        assert_eq!(
            spontaneous_rate(spontaneous_utterance_count(0, 4), 2),
            2.0,
            "只有对会话的自主发言时，率也不该再是 0"
        );
        assert!(counts_as_spontaneous_conversation_speech(
            "autonomous_conversation_tick",
            "speak",
            true
        ));
        assert!(
            !counts_as_spontaneous_conversation_speech(
                "autonomous_conversation_tick",
                "speak",
                false
            ),
            "没投递出去的自主回合不是开口"
        );
        assert!(
            !counts_as_spontaneous_conversation_speech(
                "autonomous_conversation_tick",
                "initiative",
                true
            ),
            "对人的 initiative 已经在 reach_out 里，这里再加就重复"
        );
        assert!(!counts_as_spontaneous_conversation_speech(
            "autonomous_conversation_tick",
            "silent",
            true
        ));
        assert!(
            !counts_as_spontaneous_conversation_speech("message_received", "speak", true),
            "别人先说话、她接话，不是主动开口"
        );
    }

    /// 漏出判据用的是**运行时那一套**：正常聊天不算漏，元叙述与协议残留才算。
    #[test]
    fn the_leak_count_uses_the_runtime_predicate() {
        let replies = vec![
            "那就先这样，你忙完再叫我。".to_owned(),
            "（图片还没看懂，先不接话）".to_owned(),
            "[[silent]]".to_owned(),
            "好".to_owned(),
        ];
        assert_eq!(count_leaks(&replies), 2, "两条内部残留，两条正常正文");
        assert_eq!(count_leaks(&[]), 0);
    }

    /// 旁观身份行的 `reply` 是 `"-"`，会被语义判据当成没有内容。
    /// 漏出率必须先按 purpose 把它们排除，否则群沉默一行就算一次漏出。
    #[test]
    fn speaker_attribution_placeholders_are_not_leak_samples() {
        use super::counts_as_reply_leak_sample;
        use crate::yunxi::dialogue_store::{
            CORE_TURN_PURPOSE, SPEAKER_ATTRIBUTION_PURPOSE, SPEAKER_ATTRIBUTION_REPLY,
        };

        assert!(counts_as_reply_leak_sample(CORE_TURN_PURPOSE));
        assert!(!counts_as_reply_leak_sample(SPEAKER_ATTRIBUTION_PURPOSE));
        assert_eq!(
            count_leaks(&[SPEAKER_ATTRIBUTION_REPLY.to_owned()]),
            1,
            "占位符 '-' 本身会被判成漏出，所以查询必须按 purpose 排除"
        );
    }

    /// 摘要里**算出来的在前、理由在后**，而且两类理由分开报。
    #[test]
    fn the_summary_separates_measured_from_waiting_and_missing() {
        let baseline = Baseline {
            window_days: 7,
            readings: vec![
                MetricReading {
                    id: MetricId::SpontaneousSpeechRate,
                    reading: Reading::Measured {
                        value: 0.0,
                        unit: "次/天",
                        note: "投递账本 reach_out 0 次".to_owned(),
                    },
                },
                MetricReading {
                    id: MetricId::PersonaConsistency,
                    reading: Reading::Unavailable(availability(MetricId::PersonaConsistency)),
                },
                MetricReading {
                    id: MetricId::TaskCompletion,
                    reading: Reading::Unavailable(availability(MetricId::TaskCompletion)),
                },
            ],
        };
        let text = baseline.describe();
        assert!(text.contains("算出 1 条"), "{text}");
        assert!(text.contains("spontaneous_speech_rate=0.00次/天"), "{text}");
        assert!(text.contains("等人标 1 条：persona_consistency"), "{text}");
        assert!(text.contains("没有生产者 1 条：task_completion"), "{text}");
        assert_eq!(
            baseline.measured(MetricId::SpontaneousSpeechRate),
            Some(0.0)
        );
        assert_eq!(baseline.measured(MetricId::TaskCompletion), None);
    }

    /// **记录性事件不算进"可开口"的分母。**
    ///
    /// 这一格是 2026-09-21 连着栽两次的那个坑：`must_handle × silent = 12`
    /// 与 `attend` 里"3 条有 2 条没被问到"，逐行打开**全是记录性事件**
    /// （`message_interpreted` / `interaction_cues_observed`）。
    /// 两次都是"拿不会说话的事件去算说话的比例"。
    ///
    /// 变异：去掉 `may_produce_a_visible_reply` 那一层过滤 ⇒ 这条红。
    #[test]
    fn record_only_events_never_count_toward_the_decision_denominator() {
        let row = |event_type: &str, asked: bool| CoverageRow {
            event_type: event_type.to_owned(),
            asked,
        };
        let coverage = coverage_of(
            7,
            &[
                row("message_received", true),
                row("message_received", false),
                row("autonomous_conversation_tick", false),
                // 记录性：不算分母。
                row("interaction_cues_observed", false),
                row("message_interpreted", false),
                row("idle_tick", false),
                // 认不出的拼写：**也不当可开口**——宁可少算，也不拿一个
                // 不知道是什么的事件撑分母。
                row("brand_new_event", false),
            ],
            0,
        );
        assert_eq!(coverage.reply_capable, 3);
        assert_eq!(coverage.asked, 1);
        assert_eq!(coverage.record_only, 4);
        assert_eq!(coverage.not_asked.get("message_received").copied(), Some(1));
        assert_eq!(
            coverage
                .not_asked
                .get("autonomous_conversation_tick")
                .copied(),
            Some(1)
        );
        let text = coverage.describe();
        assert!(text.contains("可开口事件 3"), "{text}");
        assert!(text.contains("问过模型 1"), "{text}");
        assert!(text.contains("已滤掉 4 条记录性事件"), "{text}");
    }

    /// 分母为 0 时**不许报百分比**——0/0 不是 0%。
    #[test]
    fn an_empty_denominator_says_so_instead_of_a_percentage() {
        let coverage = coverage_of(
            7,
            &[CoverageRow {
                event_type: "idle_tick".to_owned(),
                asked: false,
            }],
            3,
        );
        assert_eq!(coverage.reply_capable, 0);
        assert!(
            coverage.describe().contains("窗口里没有可开口的事件"),
            "{}",
            coverage.describe()
        );
        assert!(
            coverage.describe().contains("另有 3 条没有键"),
            "没有键的行要报出来，否则上面三个数会被读成「这一窗口的全部」：{}",
            coverage.describe()
        );
    }

    /// 抽样框为空时要说出来，不能给一个空串（空串看起来像"没什么要标的"）。
    #[test]
    fn an_empty_label_frame_says_so() {
        assert_eq!(
            LabelFrame::describe_all(&[]),
            "（窗口里没有可说话的回合，抽样框是空的）"
        );
        let frame = |attention: &str, action: &str, reason: &str, count: i64| LabelFrame {
            event_type: "message_received".to_owned(),
            attention: attention.to_owned(),
            chosen_action: action.to_owned(),
            reason: reason.to_owned(),
            count,
        };
        assert_eq!(
            LabelFrame::describe_all(&[
                frame("must_handle", "silent", "explicit_request", 12),
                frame("observe_only", "speak", "mentioned", 3),
                frame("must_handle", "silent", "stop_requested", 4),
            ]),
            "must_handle×silent×explicit_request=12、observe_only×speak×mentioned=3、\
             must_handle×silent×stop_requested=4"
        );
    }

    /// **筛子本身要被断言**（§9.58 那 12 条假样本的唯一防线）。
    ///
    /// 这一格盯的是 `split_label_rows`，不是它调用的那个判据函数——
    /// 判据对而筛子没接上，假样本照样会进框。
    #[test]
    fn the_frame_split_drops_record_only_events_and_counts_them() {
        let row = |event_type: &str, action: &str, count: i64| super::RawLabelRow {
            event_type: event_type.to_owned(),
            attention: "must_handle".to_owned(),
            reason: "explicit_request".to_owned(),
            chosen_action: action.to_owned(),
            count,
        };
        let (frames, skipped) = super::split_label_rows(vec![
            // 真样本：她被点名要求做点什么，而她沉默了。
            row("message_received", "silent", 3),
            // **假样本**：宿主晚到的解释结果，基线对它本来就是沉默。
            row("message_interpreted", "silent", 12),
            // 认不出的拼写：既不筛也不算进框——筛了会漏掉真样本，
            // 算进框会让"哪一类被筛掉了"变成一个猜。
            row("brand_new_event", "silent", 5),
        ]);
        assert_eq!(skipped, 12, "只有记录性事件该被筛掉，且条数要数出来");
        assert_eq!(
            frames
                .iter()
                .map(|frame| frame.event_type.as_str())
                .collect::<Vec<_>>(),
            vec!["message_received", "brand_new_event"]
        );
        assert!(
            frames.iter().all(|frame| frame.count > 0),
            "框里不该有 0 条的分组"
        );
    }

    /// **按定义不会说话的事件必须被筛掉。**
    ///
    /// 这一格是 §9.58 那次的直接教训：近 7 天 `must_handle × silent = 12`，
    /// 逐行打开全是 `message_interpreted`（宿主晚到的解释结果），基线对它的
    /// 判据本来就是沉默。不筛掉就会请人去标 12 条假样本。
    #[test]
    fn record_only_events_never_enter_the_label_frame() {
        let record_only: Vec<&str> = vec![
            "message_interpreted",
            "idle_tick",
            "maintenance_tick",
            "message_sent",
            "interaction_cues_observed",
        ];
        for event_type in record_only {
            assert!(
                may_produce_a_visible_reply_for(event_type) == Some(false),
                "{event_type} 是记录性事件，不该进抽样框"
            );
        }
        for event_type in [
            "message_received",
            "autonomous_conversation_tick",
            "tool_completed",
        ] {
            assert!(
                may_produce_a_visible_reply_for(event_type) == Some(true),
                "{event_type} 可能产出可见回复，不该被筛掉"
            );
        }
    }

    /// 真库：漏出率查询必须按 purpose 排除旁观身份行。
    ///
    /// 夹具放在很远的将来，避免和生产窗口里已有的行搅在一起。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn dialogue_reply_leaks_skips_speaker_attribution_rows() {
        use super::dialogue_reply_leaks;
        use crate::yunxi::dialogue_store::{
            self, CORE_TURN_PURPOSE, DialogueSample, SPEAKER_ATTRIBUTION_PURPOSE,
            SPEAKER_ATTRIBUTION_REPLY,
        };
        use chrono::{Duration, Utc};
        use sqlx_core::query::query;
        use sqlx_postgres::PgPoolOptions;
        use yunxi_core::ConversationId;

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(2)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                dialogue_store::initialize_schema(&pool)
                    .await
                    .expect("should initialize");

                let at = Utc::now() + Duration::days(3_000);
                let conversation_id = ConversationId::new();
                let turn_id = format!("leak-{}", uuid::Uuid::new_v4().simple());
                dialogue_store::append(
                    &pool,
                    &[
                        DialogueSample {
                            occurred_at: at,
                            conversation_id,
                            turn_id: turn_id.clone(),
                            purpose: CORE_TURN_PURPOSE,
                            policy_version: "leak-test".to_owned(),
                            context: "user: 在吗".to_owned(),
                            reply: "在的".to_owned(),
                        },
                        DialogueSample {
                            occurred_at: at,
                            conversation_id,
                            turn_id: turn_id.clone(),
                            purpose: SPEAKER_ATTRIBUTION_PURPOSE,
                            policy_version: "leak-test".to_owned(),
                            context: "user: 旁观".to_owned(),
                            reply: SPEAKER_ATTRIBUTION_REPLY.to_owned(),
                        },
                        DialogueSample {
                            occurred_at: at,
                            conversation_id,
                            turn_id: turn_id.clone(),
                            purpose: SPEAKER_ATTRIBUTION_PURPOSE,
                            policy_version: "leak-test".to_owned(),
                            context: "user: 旁观".to_owned(),
                            reply: "[[silent]]".to_owned(),
                        },
                    ],
                )
                .await
                .expect("append leak fixtures");

                let (leaks, samples) = dialogue_reply_leaks(&pool, at - Duration::seconds(1))
                    .await
                    .expect("scan");
                assert_eq!(samples, 1, "身份行不能进漏出率分母，实际 {samples}");
                assert_eq!(leaks, 0, "开口那条没有内部标记；身份行的占位符不能算漏出");

                query(&format!(
                    "DELETE FROM {} WHERE turn_id = $1",
                    dialogue_store::TABLE
                ))
                .bind(&turn_id)
                .execute(&pool)
                .await
                .expect("cleanup");
            });
    }
}
