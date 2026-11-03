//! 零提示词闸门（计划 §6 / §9 第 2 步）：**线上请求里到底还剩几条人写的指令**。
//!
//! # 它判什么
//!
//! §6 定死了运行时只允许出现五类：① 结构 token、② 工具/动作 schema、
//! ③ 类型化状态投影、④ 用户自己的话、⑤ 一条 ≤80 token 的身份锚点。
//! 其余一律视为缺陷——而"其余"在今天**全是宿主指令正文**（§4 的"丢弃"清单点名的
//! 就是 `core_model.rs` 那批常驻承载点）。
//!
//! 判据不是读源码数常量，而是**读线上账本**：`yunxi_wire_audits` 是唯一知道
//! "某一天某一次请求里到底出现了哪几条"的地方（见 `wire_audit`）。
//!
//! # 两道门，分工不同
//!
//! | 门禁 | 判据 | 今天的状态 |
//! |---|---|---|
//! | [`NO_UNREGISTERED_SYSTEM_TEXT`] | 窗口内**没有**未登记的 system 正文 | 应为绿（漏登记就是缺陷） |
//! | [`NO_NEW_CARRIER`] | 窗口内出现的承载点**全在允许清单里** | 应为绿；新增一条即红 |
//!
//! **"退役到零"不做成门禁**：那会让这道门长期红着，而长期红着的门等于没人看的门。
//! 退役是**进度**，由 [`super::prompt_retirement_progress`] 报数，
//! 每退役一项就允许清单**减一行**——门禁随之收紧，这才是有意义的信号。
//!
//! # 允许清单只减不增
//!
//! [`CARRIER_ALLOWLIST`] 是"今天还允许出现的承载点"。退役一项就从这里删一行；
//! **往里加行是倒退**，需要一次明确的决定，而不是顺手。
//! `the_allowlist_matches_the_catalogue` 保证它与账本不漂开。
//!
//! # 范围（如实说明）
//!
//! 账本只覆盖 **Core 回合**这条链路（`record_wire_audit` 的唯一调用点，
//! `purpose = "core_turn"`）。记忆抽取、语义解析等旁路调用不进这张表，
//! 所以这道门说的是"Core 回合的请求里还剩什么"，不是"整个进程的所有请求"。

use super::wire_audit;
use chrono::{DateTime, Duration, Utc};
use sqlx_core::query_scalar::query_scalar;
use sqlx_postgres::PgPool;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;
use yunxi_core::verifier::{
    RegisterError, Verdict, VerifierKind, VerifierRegistry, VerifierSpec, allowlist_covers,
    pending_verdicts,
};

/// 窗口内没有未登记的 system 正文。
pub(super) const NO_UNREGISTERED_SYSTEM_TEXT: &str = "prompt.no_unregistered_system_text";
/// 窗口内出现的承载点全在允许清单里。
pub(super) const NO_NEW_CARRIER: &str = "prompt.no_new_carrier";

/// 看多少天的账本。够短才跟得上改动，够长才有样本。
pub(super) const WINDOW_DAYS: i64 = 7;

/// 允许出现在 wire 上的指令承载点。**只减不增**——退役一项删一行。
///
/// 这就是"提示词还在不在"的清单本身：它从 33 条开始，目标是 0 条
/// （人格那条不算承载点：它是 §6 的 ⑤ 身份锚点，走自己两个字段）。
const CARRIER_ALLOWLIST: [&str; 54] = [
    "intrinsic_semantic_content",
    "core_direct_history",
    "core_direct_tone",
    "core_direct_continuation",
    "core_group_continuation",
    "core_group_history",
    "core_group_members",
    "core_expression_proposal",
    "core_person_profile",
    "core_memory_identity",
    "core_host_history",
    "core_goal_context",
    "core_pending_outgoing",
    "core_pending_outgoing_plain",
    "core_plain_turn",
    "core_mind_candidates",
    "core_continuation_turn",
    "core_ambient_turn",
    "core_sing",
    "core_voice",
    "core_autonomous_plain_turn",
    "core_tool_turn",
    "core_addressed_relation",
    "core_tool_follow_up",
    "core_working_memory",
    "core_reply_repair",
    "mind_context",
    "mind_decision",
    "plain_reply_repair",
    "plain_text_batch_repair",
    "world_context",
    "sing_templates",
    "affect_tone",
    "relation_values",
    "plain_batch_message",
    "sticker",
    "human_chat_style",
    "group_chat_style",
    "tool_registry_unavailable",
    // 2026-09-20：`instruction_for_native` 那 13 段正文。**这不是"新增了 13 条常驻指令"，
    // 是"发现了 13 条一直没有被数进去的"**——它们本来就在每一条真实请求里，
    // 而账本只登记了工具不可用时的退路那一条，所以零提示词闸门上线后
    // 在真实请求上一直是红的（实测每条约 1.7 KB 没人认领）。
    // 数字从 35 涨到 48 是**如实**，不是退步：看不见的债不是没欠。
    // 退役的目标不变，仍是 0。
    "tool_round_read_only",
    "tool_round_user_scoped",
    "tool_round_scheduled",
    "tool_round_full",
    "tool_gate_reminder_create",
    "tool_gate_agent_run_create",
    "tool_gate_sticker_teaching",
    "tool_gate_group_paused",
    "tool_gate_builtin_help",
    "tool_gate_group_mention",
    "tool_gate_cross_conversation",
    "tool_gate_private_message",
    "tool_gate_continuous_task",
    // 2026-09-20：她"此刻想到的几件事"那一段。同样是**一直没被数进去的**，
    // 不是新加的常驻指令（见 §9.15）。
    "core_thoughts",
    // 上下文交接。这是一次明确加上的承载点：历史顶到窗口时宿主要写一段 system，
    // 不登记就会变成未登记正文。退役目标仍是 0；关掉 `prompt.handoff_enabled` 它就不出现。
    "core_persona_handoff",
];

/// **这一版路径词表的标记**（写在每一行里）。
///
/// 换词表时**跟着改**（`paths_v4`），旧的那一串留在 `wire_audit::TURN_PATHS`
/// 的注释里：对拍只认当前这一版的行，见 `classify_carriers` 的说明。
///
/// 不另做一份"历次版本"的表——它没有读者，而**没有读者的机制在这个仓库里
/// 是要被门禁抓的**（`ci-check-wired.sh` 的由来）。
pub(super) const PATHS_VERSION: &str = "paths_v3";

/// 承载点的"所属路径"声明：一条承载点要出现，**哪一轮得先跑过**。
///
/// # 这张表存在的唯一理由
///
/// "某条承载点这一窗口没出现"有两种原因：**退役了**，或者**那条路压根没走**。
/// §9.50 之前分不出这两种，于是真机上报过"已退役 25 项"而实际退役 0 项。
/// 这张表把第二种原因变成可判的：声明里那些条件**同时成立过一行请求**，
/// 它才"有机会出现"；一次机会都没有的，只能说"判不了"。
///
/// # 每条声明的证据在哪
///
/// `why` 写的是那条 `if`（函数名 / 常量），照着它读一遍就能核对。
/// **这台机器只能证伪一个方向**，如实写明：
///
/// - **声明写窄了**（漏了一条路）会被账本抓住：它出现在一行不满足声明的请求里
///   ⇒ 报告里进 `contradictions`。
/// - **声明写宽了**（多声了一条其实不成立的路）**没有任何东西能抓住**，
///   而它的后果正是 §9.50 那次的形状：把"没机会"读成"退役了"。
///   所以每条声明的 `why` 必须指到一个具体的条件，而不是"大概是这样"。
pub(super) struct CarrierPath {
    pub label: &'static str,
    pub gate: CarrierGate,
    pub why: &'static str,
}

/// 一条承载点出现的条件。
pub(super) enum CarrierGate {
    /// 每个元素是一组**必须同时成立**的路径标记；任何一组成立，它就有机会出现。
    ///
    /// 外层的"或"是必要的：`human_chat_style` 跟着普通回合、旁听候选、自主回合、
    /// 接续四种形状里的任意一种走，写成一组就必然漏。
    Needs(&'static [&'static [&'static str]]),
    /// **这一条是数据条件，而这一格今天不判。**
    ///
    /// 原来这里叫 `AnyRequest`，语义是"只要窗口里有请求就有可能"——**而它从来不是**。
    /// 2026-09-21 真机第一次给出退役判定时，五条"可判退役"**全是这一类**：
    /// 这个人没有档案、这个作用域没有目标、那一轮没有冻住的候选……
    /// 于是 `core_person_profile` 被判成"退役"，而它只是**那一轮没有那份数据**。
    ///
    /// 所以语义改成：**它是不是退役，这一格答不了**，缺的那份数据写在里面。
    /// 想让它可判，就得先让账本记下"这一轮有没有那份数据"——那七条
    /// （`profile_present` 等）就是这么来的，剩下这两条还没接。
    DataConditional(&'static str),
    /// **它不在账本里**：要么在取证点之后才拼进去（Intrinsic 档的提示词是渲染时
    /// 生成的），要么它所在的那次调用根本不进账本（修复轮是本回合的第二次调用）。
    /// 这些条目的"不在场"不是证据。
    OutsideLedger(&'static str),
}

const fn needs(
    label: &'static str,
    alternatives: &'static [&'static [&'static str]],
    why: &'static str,
) -> CarrierPath {
    CarrierPath {
        label,
        gate: CarrierGate::Needs(alternatives),
        why,
    }
}

const fn data_conditional(label: &'static str, why: &'static str) -> CarrierPath {
    CarrierPath {
        label,
        gate: CarrierGate::DataConditional(why),
        why,
    }
}

const fn outside(label: &'static str, why: &'static str) -> CarrierPath {
    CarrierPath {
        label,
        gate: CarrierGate::OutsideLedger(why),
        why,
    }
}

/// 54 条承载点逐条的所属路径。**顺序与 [`CARRIER_ALLOWLIST`] 一致**，
/// 由 `every_carrier_has_exactly_one_declaration` 钉住（多一条、少一条、重一条都红）。
pub(super) const CARRIER_PATHS: [CarrierPath; 54] = [
    outside(
        "intrinsic_semantic_content",
        "`intrinsic_prompt` 在**取证点之后**才把它拼进提示词，账本里永远看不到它",
    ),
    needs(
        "core_direct_history",
        &[&["direct"]],
        "`recent_direct_conversation_messages`（私聊消息回合 / 私聊自主回合 / 私聊工具回执）",
    ),
    needs(
        "core_direct_tone",
        &[&["direct"]],
        "私聊可见回合的语气条款（`CORE_DIRECT_TONE_INSTRUCTION`；2026-09-26 从内联字面量提出来并登记）",
    ),
    needs(
        "core_direct_continuation",
        &[&["autonomous", "direct"]],
        "私聊自主续聊那一轮（`CORE_DIRECT_CONTINUATION_INSTRUCTION`；2026-09-27 提取并登记）",
    ),
    needs(
        "core_group_continuation",
        &[&["autonomous", "group"]],
        "群聊自主续聊那一轮（`CORE_GROUP_CONTINUATION_INSTRUCTION`；2026-09-27 提取并登记）",
    ),
    needs(
        "core_group_history",
        &[&["group"]],
        "`recent_group_conversation_messages`（群聊消息回合 / 群聊自主回合 / 群聊工具回执）",
    ),
    needs(
        "core_group_members",
        &[&["group"]],
        "`recent_group_conversation_messages` 里 `!input.participants.is_empty()` 那一段",
    ),
    data_conditional(
        "core_expression_proposal",
        "`input.expression_proposal` 非空才插进 messages（那一格还没进账本）",
    ),
    needs(
        "core_person_profile",
        &[&["portrait_present"], &["profile_present"]],
        "`person_portrait_messages`：短画像开着且关系/称呼/长期要求至少有一段才下发；关掉后只在 `profile_present`（有长期要求）时走旧档案块",
    ),
    data_conditional(
        "core_memory_identity",
        "`!input.memory_identity.is_empty()`（那一格还没进账本）",
    ),
    needs(
        "core_host_history",
        &[&["host_history_present"]],
        "`host_history_lines(input)` 有内容才下发",
    ),
    needs(
        "core_goal_context",
        &[&["goals_present"]],
        "`goal_context_messages`：这个作用域里有非终态目标才下发",
    ),
    needs(
        "core_pending_outgoing",
        &[&["pending_outgoing_present"]],
        "`frozen_prepared_context` 非空（有一份冻住的候选）才下发",
    ),
    outside(
        "core_pending_outgoing_plain",
        "`plain_text_batch_repair_context` 把上一条换成它，而那一次是修复调用，不进账本",
    ),
    needs(
        "core_plain_turn",
        &[&["plain_round"]],
        "`if message.is_some() && !requested_tool_turn && !tool_follow_up`",
    ),
    needs(
        "core_mind_candidates",
        &[&["plain_round", "mind_active"]],
        "`core_plain_turn_instruction(.., mind_candidates_enabled)` 里那个参数",
    ),
    needs(
        "core_continuation_turn",
        &[&["continuation"]],
        "`message.continuation_to_agent` 且是群聊那一段",
    ),
    needs(
        "core_ambient_turn",
        &[&["ambient"]],
        "`if ambient_group_turn`（`is_ambient_group_message`）",
    ),
    needs(
        "core_sing",
        &[&["sing_ready"]],
        "`core_plain_turn_instruction` 里 `!sing_templates.is_empty()` 那一段",
    ),
    needs(
        "core_voice",
        &[&["voice_ready"]],
        "`core_plain_turn_instruction` 里 `if voice_enabled`",
    ),
    needs(
        "core_autonomous_plain_turn",
        &[&["autonomous"]],
        "`if is_autonomous_conversation_tick(input)`",
    ),
    needs(
        "core_tool_turn",
        &[&["tool"]],
        "`if route == Strong && tool_protocol_authorized` 的第一段",
    ),
    needs(
        "core_addressed_relation",
        &[&["addressed"]],
        "`if relation_addressed_turn`（`addressed_turn`）",
    ),
    needs(
        "core_tool_follow_up",
        &[&["tool_follow_up"]],
        "`if tool_follow_up`（ToolCompleted/ToolFailed 且 requires_follow_up）",
    ),
    needs(
        "core_working_memory",
        &[&["tool_follow_up"]],
        "同一个 `if tool_follow_up` 里的 `core_working_memory_instruction`",
    ),
    outside(
        "core_reply_repair",
        "`reply_context_messages` 的修复版只在**第二次**模型调用里用，那一次不进账本",
    ),
    needs(
        "mind_context",
        &[&["mind_context_present"]],
        "`mind_context_messages` 真的产出了那两段才叫出现过",
    ),
    needs(
        "mind_decision",
        &[&["mind_context_present"]],
        "`mind_context_messages` 里 `mind_decision_payload` 出一段才跟着下发；\
         它跟着 Mind 那一段一起出现，所以判据与 `mind_context` 同一条",
    ),
    outside(
        "plain_reply_repair",
        "`plain_reply_repair_context`，同 `core_reply_repair`：修复轮不进账本",
    ),
    outside(
        "plain_text_batch_repair",
        "`plain_text_batch_repair_context`，同上",
    ),
    needs(
        "world_context",
        &[&["world_context_ready"]],
        "`world_context_messages`：底噪开着且有内容",
    ),
    needs(
        "sing_templates",
        &[&["sing_ready"]],
        "与 `core_sing` 同一段：模板表跟着它一起拼进去",
    ),
    needs(
        "affect_tone",
        &[&["affect_tone_present"]],
        "`affect_tone_messages`：有可说的状态才下发",
    ),
    needs(
        "relation_values",
        &[&["relation_present"]],
        "`relation_values_messages`：`input.relation` 有值才下发",
    ),
    needs(
        "plain_batch_message",
        &[&["explicit_batch"]],
        "`plain_text_batch_message_prompt`：用户明确要 N 条那一条路",
    ),
    needs(
        "sticker",
        &[&["plain_round", "sticker_ready"]],
        "`core_plain_turn_instruction(.., sticker_library::prompt_instruction())`",
    ),
    needs(
        "human_chat_style",
        &[&["plain_round", "direct"], &["autonomous", "direct"]],
        "私聊可见回合 / 私聊自主回合走 HUMAN_CHAT_STYLE（`with_chat_style(.., false)`）",
    ),
    needs(
        "group_chat_style",
        &[
            &["plain_round", "group"],
            &["ambient"],
            &["autonomous", "group"],
            &["continuation"],
        ],
        "群聊可见回合 / 旁听 / 群自主 / 接续走 GROUP_CHAT_STYLE（`with_chat_style(.., true)`）",
    ),
    needs(
        "tool_registry_unavailable",
        &[&["tool"]],
        "`if route == Strong && tool_protocol_authorized` 里 `tool_registry()` 为空那一支",
    ),
    needs(
        "tool_round_read_only",
        &[&["tool"]],
        "`ToolRegistry::instruction_for_native` 的档位正文",
    ),
    needs("tool_round_user_scoped", &[&["tool"]], "同上"),
    needs("tool_round_scheduled", &[&["tool"]], "同上"),
    needs("tool_round_full", &[&["tool"]], "同上"),
    needs("tool_gate_reminder_create", &[&["tool"]], "同上"),
    needs("tool_gate_agent_run_create", &[&["tool"]], "同上"),
    needs("tool_gate_sticker_teaching", &[&["tool"]], "同上"),
    needs("tool_gate_group_paused", &[&["tool"]], "同上"),
    needs("tool_gate_builtin_help", &[&["tool"]], "同上"),
    needs("tool_gate_group_mention", &[&["tool"]], "同上"),
    needs("tool_gate_cross_conversation", &[&["tool"]], "同上"),
    needs("tool_gate_private_message", &[&["tool"]], "同上"),
    needs("tool_gate_continuous_task", &[&["tool"]], "同上"),
    needs(
        "core_thoughts",
        &[&["plain_round"], &["tool_follow_up"]],
        "`core_thoughts_instruction` 的两个调用点：普通回合那一段、工具回执那一段",
    ),
    needs(
        "core_persona_handoff",
        &[&["handoff_present"]],
        "`recent_direct_conversation_messages` / `recent_group_conversation_messages`：历史条数顶到软窗口或发生机械裁切，且 `prompt.handoff_enabled` 时才下发",
    ),
];

fn build() -> Result<VerifierRegistry, RegisterError> {
    let mut registry = VerifierRegistry::new();
    registry.register(VerifierSpec::new(
        NO_UNREGISTERED_SYSTEM_TEXT,
        VerifierKind::Invariant,
        "窗口内没有未登记的 system 正文（漏登记时它会红，而那正是这套审计唯一的告警信号）",
    )?)?;
    registry.register(VerifierSpec::new(
        NO_NEW_CARRIER,
        VerifierKind::SetEquality,
        "窗口内出现的指令承载点全在允许清单里（新增一条常驻指令就会红）",
    )?)?;
    Ok(registry)
}

/// 注册表。同 `hygiene_verifiers`：spec 是常量，构造失败属编程错误，
/// 由 `the_registry_is_valid` 兜着。
pub(super) fn registry() -> &'static VerifierRegistry {
    static REGISTRY: OnceLock<VerifierRegistry> = OnceLock::new();
    REGISTRY.get_or_init(|| build().expect("提示词门禁的 spec 是常量，构造失败属编程错误"))
}

/// 窗口内未登记正文的**总量与时间范围**。
///
/// # 为什么要带上时间
///
/// 这个数是**写入那一刻**的分类结果，是一条历史事实：把账本补登记之后，
/// 新请求就是 0，但**旧行会在窗口里留到过期**（7 天）。只报一个总数的话，
/// 一次已经修好的旧漏，和"现在还在漏"长得一模一样——
/// 实测就这么发生过：2026-09-20 补登记 13 段工具轮正文之后，
/// 闸门还会红 7 天，而那 5155 字节全是补登记**之前**那三条请求留下的。
struct UnregisteredBytes {
    bytes: i64,
    first: Option<DateTime<Utc>>,
    last: Option<DateTime<Utc>>,
}

async fn unregistered_system_bytes(
    pool: &PgPool,
    since: DateTime<Utc>,
) -> Result<UnregisteredBytes, sqlx_core::error::Error> {
    use sqlx_core::row::Row;
    let row = sqlx_core::query::query(&format!(
        "SELECT COALESCE(SUM(unknown_system_bytes), 0)::BIGINT AS bytes,
                MIN(occurred_at) FILTER (WHERE unknown_system_bytes > 0) AS first_at,
                MAX(occurred_at) FILTER (WHERE unknown_system_bytes > 0) AS last_at
           FROM {} WHERE occurred_at >= $1",
        wire_audit::TABLE
    ))
    .bind(since)
    .fetch_one(pool)
    .await?;
    Ok(UnregisteredBytes {
        bytes: row.get("bytes"),
        first: row.get("first_at"),
        last: row.get("last_at"),
    })
}

/// 判据是**必须为 0**。理由里带上时间范围：它是判断"还在漏"还是"已经修好"的唯一线索。
///
/// 取 `Result` 而不是 `&UnregisteredBytes`：**查询失败是"判不了"，不是"不干净"**，
/// 而这条性质要能在没有库的情况下验证（写成 `&UnregisteredBytes` 就只能靠真库用例，
/// 而常规那一轮根本不跑真库用例）。
fn unregistered_bytes_verdict(
    found: Result<UnregisteredBytes, sqlx_core::error::Error>,
) -> Verdict {
    let found = match found {
        Ok(found) => found,
        Err(error) => {
            return Verdict::unavailable(format!(
                "窗口内未登记的 system 正文字节这一轮判不了：{error}"
            ));
        }
    };
    let found = &found;
    if found.bytes <= 0 {
        return Verdict::Pass;
    }
    // **时间写 UTC 并标出来**，不写本地时间：库里存的是 UTC，日志与 `psql` 显示的是
    // 服务器本地时间，两边差 8 小时。写本地时间会让断言依赖跑测试那台机器的时区
    // （CI 是 UTC，服务器是 CST），而"哪台机器上跑"不该改变一条判定的文案。
    let when = match (found.first, found.last) {
        (Some(first), Some(last)) if first == last => {
            format!("，只有一条，{} UTC", first.format("%m-%d %H:%M"))
        }
        (Some(first), Some(last)) => format!(
            "，最早 {} UTC、最近 {} UTC",
            first.format("%m-%d %H:%M"),
            last.format("%m-%d %H:%M")
        ),
        _ => "（读不到发生时间）".to_owned(),
    };
    Verdict::Fail {
        reason: format!(
            "窗口内未登记的 system 正文字节应为 0，实际 {}{when}。\
             这是**写入当时**的分类结果：补登记之后新请求是 0，但旧行会在窗口里\
             留到过期——先看时间范围，再判断是不是还在漏",
            found.bytes
        ),
    }
}

/// 窗口内出现过的承载点标签。
async fn observed_carriers(
    pool: &PgPool,
    since: DateTime<Utc>,
) -> Result<BTreeSet<String>, sqlx_core::error::Error> {
    let labels: Vec<String> = query_scalar(&format!(
        "SELECT DISTINCT unnest(known_instructions) FROM {} WHERE occurred_at >= $1",
        wire_audit::TABLE
    ))
    .bind(since)
    .fetch_all(pool)
    .await?;
    Ok(labels.into_iter().collect())
}

/// 跑一轮：窗口内的两个判定。
pub(super) async fn verdicts(pool: &PgPool, now: DateTime<Utc>) -> Vec<(VerifierSpec, Verdict)> {
    let since = now - Duration::days(WINDOW_DAYS);
    let mut outcomes: BTreeMap<String, Verdict> = BTreeMap::new();
    outcomes.insert(
        NO_UNREGISTERED_SYSTEM_TEXT.to_owned(),
        unregistered_bytes_verdict(unregistered_system_bytes(pool, since).await),
    );
    outcomes.insert(
        NO_NEW_CARRIER.to_owned(),
        match observed_carriers(pool, since).await {
            Ok(observed) => allowlist_covers(&allowlist(), &observed),
            Err(error) => Verdict::unavailable(format!("这一轮读不到承载点账本：{error}")),
        },
    );
    pending_verdicts(registry(), &outcomes)
        .into_iter()
        .map(|(spec, verdict)| (spec.clone(), verdict))
        .collect()
}

/// 允许清单（集合形式）。
fn allowlist() -> BTreeSet<String> {
    CARRIER_ALLOWLIST
        .iter()
        .map(|label| (*label).to_owned())
        .collect()
}

/// 一行请求的读数：这一轮走了哪几条路、出现了哪些承载点。
///
/// **老行没有 `turn_paths`**（那一列是 2026-09-21 才有的），它们读回来是空数组。
/// 空数组的含义是"这一格没有读数"，**不是"什么都没走过"**：把它们当成
/// "什么都没走"，窗口里就会凭空多出一批"判不了"；当成"什么都走过"，就会把
/// 没机会出现的承载点报成退役。所以单独数出来，并在报告里说清楚。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ObservedRequest {
    pub paths: Vec<String>,
    pub labels: Vec<String>,
}

/// 一行请求（或一条承载点）**够不够格**判"退役"。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CarrierState {
    /// 这一窗口出现过。
    Present,
    /// 出现了机会、它没出现 ⇒ **可以判成退役**。
    Retired,
    /// 这一窗口它没有机会出现：**缺的条件**写在里面（路径标记的名字）⇒ 判不了。
    NoChance(&'static str),
    /// **它是不是退役，这一格答不了**：它的出现取决于那一轮有没有那份数据，
    /// 而账本还没记下"有没有"（或者本来就不该由形状判）。
    DataConditional(&'static str),
    /// 窗口里一条请求都没有。
    NoRequests,
    /// 有请求，但**一行路径读数都没有**（`turn_paths` 是后来才加的列，老行是空数组）。
    ///
    /// 与 [`Self::NoRequests`] 分开是为了给人读：真机第一次跑出来时两者被报成
    /// 同一句话（"窗口里没有请求"），而那一窗口其实有 39 条请求——
    /// 读的人会去查"这一周没人跟她说话？"，真相却是"这一格还没有读数"。
    NoReading,
    /// 它不在账本里，怎么数都不算证据。
    OutsideLedger(&'static str),
}

/// 窗口判据的结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CarrierProgress {
    pub states: Vec<(&'static str, CarrierState)>,
    /// **声明与账本对不上**：它出现在一行不满足声明的请求里 ⇒ 声明写窄了。
    /// 这一格是这张表唯一能自己抓住自己的地方。
    pub contradictions: Vec<(&'static str, String)>,
    pub requests: usize,
    /// 没有路径读数的请求行数（`turn_paths` 为空的老行）。
    pub unreadable_requests: usize,
}

impl CarrierProgress {
    pub(crate) fn retired(&self) -> Vec<&'static str> {
        self.states
            .iter()
            .filter(|(_, state)| *state == CarrierState::Retired)
            .map(|(label, _)| *label)
            .collect()
    }

    /// 缺**某条路**而判不了的（缺哪条写在第二个分量里）。
    pub(crate) fn no_chance(&self) -> Vec<(&'static str, &'static str)> {
        self.states
            .iter()
            .filter_map(|(label, state)| match state {
                CarrierState::NoChance(missing) => Some((*label, *missing)),
                _ => None,
            })
            .collect()
    }

    /// 因为**它是数据条件**而判不了的（缺哪份数据写在里面）。
    pub(crate) fn data_conditional(&self) -> Vec<(&'static str, &'static str)> {
        self.states
            .iter()
            .filter_map(|(label, state)| match state {
                CarrierState::DataConditional(why) => Some((*label, *why)),
                _ => None,
            })
            .collect()
    }

    /// 因为**没有读数**而判不了的：窗口里没有请求，或者请求全都没有路径读数。
    ///
    /// 与 [`Self::no_chance`] 分开数：前者要去看"那条路为什么没跑"，
    /// 后者只要等新行进窗口——两件事的行动完全不同。
    pub(crate) fn no_reading(&self) -> usize {
        self.states
            .iter()
            .filter(|(_, state)| {
                matches!(state, CarrierState::NoReading | CarrierState::NoRequests)
            })
            .count()
    }

    /// 窗口里到底有没有请求（两者在日志里要说成不同的话）。
    pub(crate) fn had_requests(&self) -> bool {
        self.requests > 0
    }

    /// 一行人读摘要。**"判不了"与"退役"分开报**：把两者合成"没出现"正是
    /// §9.50 那次假进度的来路。
    pub(crate) fn describe(&self) -> String {
        let retired = self.retired();
        let no_chance = self.no_chance();
        let outside: Vec<&str> = self
            .states
            .iter()
            .filter_map(|(label, state)| match state {
                CarrierState::OutsideLedger(_) => Some(*label),
                _ => None,
            })
            .collect();
        let data_conditional = self.data_conditional().len();
        let mut text = format!(
            "承载点退役判定（窗口 {} 条请求，其中 {} 条没有路径读数）：可判退役 {} 项、\
             判不了 {} 项、**数据条件不判 {} 项**、不在账本 {} 项",
            self.requests,
            self.unreadable_requests,
            retired.len(),
            no_chance.len(),
            data_conditional,
            outside.len(),
        );
        if !retired.is_empty() {
            text.push_str(&format!("；可判退役：{}", retired.join("、")));
        }
        if !no_chance.is_empty() {
            // **按缺的条件分组**：真机上第一次跑出来是 20 项平铺，其中 12 项缺的是
            // 同一个 `tool`——那样一行日志既读不完，也看不出"哪条路没跑"这个唯一
            // 有用的信息。分组之后它变成"缺 tool 12 项"。
            let mut by_missing: BTreeMap<&str, usize> = BTreeMap::new();
            for (_, missing) in &no_chance {
                *by_missing.entry(missing).or_default() += 1;
            }
            let detail: Vec<String> = by_missing
                .iter()
                .map(|(missing, count)| format!("缺 {missing} {count} 项"))
                .collect();
            text.push_str(&format!("；判不了：{}", detail.join("、")));
        }
        // **"没有请求"与"请求都没有读数"必须说成两句不同的话**：前者要等人来跟她
        // 说话，后者只要等新行进窗口。真机第一次把后者报成了前者。
        let no_reading = self.no_reading();
        if no_reading > 0 {
            text.push_str(&format!(
                "；另 {no_reading} 项{}",
                if self.had_requests() {
                    "因为窗口里的请求都没有路径读数"
                } else {
                    "因为窗口里没有请求"
                }
            ));
        }
        if !self.contradictions.is_empty() {
            let detail: Vec<String> = self
                .contradictions
                .iter()
                .map(|(label, row)| format!("{label}（出现在 {row}）"))
                .collect();
            text.push_str(&format!(
                "；**声明与账本不符**（声明写窄了，要去改表）：{}",
                detail.join("、")
            ));
            // 报出"表里原来写的是什么"——不然拿到这条日志的人还得自己去翻那张表。
            for (label, _) in &self.contradictions {
                if let Some(declaration) = CARRIER_PATHS
                    .iter()
                    .find(|declaration| declaration.label == *label)
                {
                    text.push_str(&format!("\n  · {label} 的声明依据：{}", declaration.why));
                }
            }
        }
        text
    }
}

/// 逐条判：**退役 / 判不了 / 出现过 / 不在账本**。
///
/// # 为什么"有机会"是逐行判的
///
/// 不能把窗口里的路径标记并成一个集合："私聊"与"普通回合"分别出现在两行里，
/// 并起来看像"有一条私聊的普通回合"，而实际可能一次都没有。判据必须是
/// **存在一行同时满足**。
///
/// # 声明写窄了会被抓住
///
/// 若某条承载点出现在一行、而那一行不满足它声明的任何一组条件，那声明显然漏了
/// 一条路——它进 `contradictions`。这是这张表唯一能自我证伪的方向（见
/// [`CarrierPath`] 的说明：写宽了没人抓得住）。
pub(super) fn classify_carriers(
    declarations: &[CarrierPath],
    observed: &[ObservedRequest],
) -> CarrierProgress {
    let requested: Vec<&ObservedRequest> = observed
        .iter()
        .filter(|row| !row.paths.is_empty())
        .collect();
    let mut states = Vec::with_capacity(declarations.len());
    let mut contradictions = Vec::new();
    for declaration in declarations {
        let appeared = observed
            .iter()
            .any(|row| row.labels.iter().any(|label| label == declaration.label));
        let state = if appeared {
            CarrierState::Present
        } else {
            match &declaration.gate {
                CarrierGate::OutsideLedger(why) => CarrierState::OutsideLedger(why),
                // **数据条件：这一格答不了"它退役没有"。**
                //
                // 原来这里把它当成"只要窗口里有请求就可能出现"，于是
                // "这一轮没有那份数据"被读成"这条指令退役了"——2026-09-21 真机
                // 第一次给出退役判定，五条全是这样来的。宁可判不了，也不许判错。
                CarrierGate::DataConditional(why) => CarrierState::DataConditional(why),
                CarrierGate::Needs(alternatives) => {
                    match alternatives.iter().find(|alternative| {
                        requested.iter().any(|row| {
                            alternative
                                .iter()
                                .all(|path| row.paths.iter().any(|seen| seen == path))
                        })
                    }) {
                        Some(_) => CarrierState::Retired,
                        // 一条读数都没有时，"缺某个路径"是一种误导性的说法：
                        // 缺的不是那条路，是整个读数。
                        None if requested.is_empty() && !observed.is_empty() => {
                            CarrierState::NoReading
                        }
                        None if observed.is_empty() => CarrierState::NoRequests,
                        None => CarrierState::NoChance(
                            alternatives
                                .first()
                                .copied()
                                .unwrap_or(&[])
                                .join("+")
                                .leak(),
                        ),
                    }
                }
            }
        };
        states.push((declaration.label, state));
    }
    // 声明写窄了：出现的那些**有读数**的行里，没有一行满足它的任何一组条件。
    for declaration in declarations {
        let CarrierGate::Needs(alternatives) = &declaration.gate else {
            continue;
        };
        let with_it: Vec<&ObservedRequest> = observed
            .iter()
            .filter(|row| row.labels.iter().any(|label| label == declaration.label))
            .collect();
        // **没有路径读数的行说明不了声明对不对**：那是"这一格没有读数"，
        // 不是"条件不成立"。只有有读数的行才能证伪一条声明。
        // 用**当前词表**写的行才能证伪声明：旧词表的行里没有后来加的标记，
        // 拿它去比会把"声明比老行的读法窄"误判成"声明写窄了"——
        // 2026-09-21 加数据条件那七条时出了三条这样的假警报。
        let readable: Vec<&&ObservedRequest> = with_it
            .iter()
            .filter(|row| row.paths.iter().any(|path| path == PATHS_VERSION))
            .collect();
        if readable.is_empty() {
            continue;
        }
        let satisfied = readable.iter().any(|row| {
            alternatives.iter().any(|alternative| {
                alternative
                    .iter()
                    .all(|path| row.paths.iter().any(|seen| seen == path))
            })
        });
        if !satisfied {
            let row = readable[0];
            contradictions.push((declaration.label, row.paths.join("+")));
        }
    }
    CarrierProgress {
        states,
        contradictions,
        requests: observed.len(),
        unreadable_requests: observed.iter().filter(|row| row.paths.is_empty()).count(),
    }
}

/// 窗口里的请求行（路径 + 承载点）。老行的 `turn_paths` 是空数组。
async fn observed_requests(
    pool: &PgPool,
    since: DateTime<Utc>,
) -> Result<Vec<ObservedRequest>, sqlx_core::error::Error> {
    use sqlx_core::row::Row;
    let rows = sqlx_core::query::query(&format!(
        "SELECT turn_paths, known_instructions FROM {} WHERE occurred_at >= $1",
        wire_audit::TABLE
    ))
    .bind(since)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| ObservedRequest {
            paths: row.get("turn_paths"),
            labels: row.get("known_instructions"),
        })
        .collect())
}

/// 这一窗口的退役判定。`None` = 窗口里没有请求，什么都别报。
pub(super) async fn carrier_progress(
    pool: &PgPool,
    now: DateTime<Utc>,
) -> Result<Option<CarrierProgress>, sqlx_core::error::Error> {
    let since = now - Duration::days(WINDOW_DAYS);
    if requests_in_window(pool, since).await? == 0 {
        return Ok(None);
    }
    let observed = observed_requests(pool, since).await?;
    Ok(Some(classify_carriers(&CARRIER_PATHS, &observed)))
}

/// 窗口内的请求数。**退役进度要以它为底**。
async fn requests_in_window(
    pool: &PgPool,
    since: DateTime<Utc>,
) -> Result<i64, sqlx_core::error::Error> {
    query_scalar(&format!(
        "SELECT COUNT(*) FROM {} WHERE occurred_at >= $1",
        wire_audit::TABLE
    ))
    .bind(since)
    .fetch_one(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::{
        CARRIER_ALLOWLIST, CARRIER_PATHS, CarrierGate, CarrierProgress, CarrierState,
        ObservedRequest, classify_carriers,
    };
    use crate::yunxi::wire_audit::TURN_PATHS;

    fn row(paths: &[&str], labels: &[&str]) -> ObservedRequest {
        ObservedRequest {
            paths: paths.iter().map(|path| (*path).to_owned()).collect(),
            labels: labels.iter().map(|label| (*label).to_owned()).collect(),
        }
    }

    fn state_of(progress: &CarrierProgress, label: &str) -> CarrierState {
        progress
            .states
            .iter()
            .find(|(seen, _)| *seen == label)
            .map(|(_, state)| state.clone())
            .unwrap_or_else(|| panic!("结论里没有 {label}"))
    }

    /// **这张表与允许清单必须一一对应**：少一条、多一条、重一条都红。
    ///
    /// 它挡的是最静默的那种坏法：新登记一条常驻指令（允许清单加一行）而忘了
    /// 声明它属于哪条路——于是它永远"判不了"，而"判不了"在日志里与"一切正常"
    /// 长得一模一样。
    #[test]
    fn every_carrier_has_exactly_one_declaration() {
        let declared: Vec<&str> = CARRIER_PATHS.iter().map(|entry| entry.label).collect();
        let allowed: Vec<&str> = CARRIER_ALLOWLIST.to_vec();
        let mut sorted_declared = declared.clone();
        sorted_declared.sort_unstable();
        let mut sorted_allowed = allowed.clone();
        sorted_allowed.sort_unstable();
        assert_eq!(
            sorted_declared, sorted_allowed,
            "声明表与允许清单必须逐条对齐（顺序也要一致）"
        );
        assert_eq!(declared, allowed, "顺序也要一致——两份清单对着读才快");
        for entry in &CARRIER_PATHS {
            assert!(
                !entry.why.trim().is_empty(),
                "{}：每条声明都要指到具体的条件，否则写宽了没人抓得住",
                entry.label
            );
        }
    }

    /// **不在账本里的那五条必须逐条点名。**
    ///
    /// 这一格挡的是"数量悄悄变了"：往 `OutsideLedger` 里加一条很容易
    /// （看起来只是补个理由），而每加一条就少一条被真正盯着的承载点——
    /// 那是把监管面缩小，必须是一次明确的决定。
    #[test]
    fn the_carriers_outside_the_ledger_are_named_one_by_one() {
        let outside: Vec<&str> = CARRIER_PATHS
            .iter()
            .filter(|entry| matches!(entry.gate, CarrierGate::OutsideLedger(_)))
            .map(|entry| entry.label)
            .collect();
        assert_eq!(
            outside,
            vec![
                "intrinsic_semantic_content",
                "core_pending_outgoing_plain",
                "core_reply_repair",
                "plain_reply_repair",
                "plain_text_batch_repair",
            ],
            "不在账本里的那几条是查出来的事实，不是省事的出口"
        );
    }

    /// 声明里写的路径标记**必须都在词表里**。
    ///
    /// 打错一个字母（`plain_turn` 写成 `plain_round` 之外的什么）不会编译失败，
    /// 只会让那条承载点永远"判不了"——而这正是这张表要消灭的那种静默。
    #[test]
    fn every_declared_path_is_a_real_one() {
        for entry in &CARRIER_PATHS {
            let CarrierGate::Needs(alternatives) = &entry.gate else {
                continue;
            };
            assert!(
                !alternatives.is_empty(),
                "{}：Needs 至少要给一组条件",
                entry.label
            );
            for alternative in alternatives.iter() {
                assert!(
                    !alternative.is_empty(),
                    "{}：一组条件不能是空的（空组等于「随便哪一轮」，那该写 AnyRequest）",
                    entry.label
                );
                for path in *alternative {
                    assert!(
                        TURN_PATHS.contains(path),
                        "{}：声明的路径 {path} 不在 TURN_PATHS 词表里",
                        entry.label
                    );
                }
            }
        }
    }

    /// **判据本身**：可判退役 / 判不了 / 不在账本，三种必须分得开。
    #[test]
    fn a_carrier_is_only_retired_when_its_path_actually_ran() {
        let declarations = &CARRIER_PATHS;

        // ① 群聊那一轮跑过、而只有工具轮才会出现的承载点一次没出现 ⇒ 判不了。
        let group_only = vec![row(&["group", "plain_round"], &["core_plain_turn"])];
        let progress = classify_carriers(declarations, &group_only);
        assert_eq!(
            state_of(&progress, "core_plain_turn"),
            CarrierState::Present
        );
        assert_eq!(
            state_of(&progress, "core_tool_turn"),
            CarrierState::NoChance("tool"),
            "工具那一轮没跑过，就不许说它退役了"
        );

        // ② 工具那一轮跑过、工具轮正文仍然一次没出现 ⇒ 可判退役。
        let tool_round = vec![row(&["tool", "group"], &["core_tool_turn"])];
        let progress = classify_carriers(declarations, &tool_round);
        assert_eq!(
            state_of(&progress, "tool_round_read_only"),
            CarrierState::Retired,
            "同一条路跑过而它没出现，才是退役"
        );

        // ③ 不在账本里的那三条：**怎么数都不算证据**，哪怕窗口里请求很多。
        let busy = vec![row(&["direct", "plain_round"], &["core_plain_turn"])];
        let progress = classify_carriers(declarations, &busy);
        assert!(
            matches!(
                state_of(&progress, "core_reply_repair"),
                CarrierState::OutsideLedger(_)
            ),
            "修复轮不进账本，它的不在场不是证据"
        );
        assert!(
            !progress.retired().contains(&"core_reply_repair"),
            "不在账本的条目绝不许混进退役名单"
        );

        // ④ 没有任何请求：连 AnyRequest 那几条也判不了。
        let progress = classify_carriers(declarations, &[]);
        assert!(progress.retired().is_empty());
        assert_eq!(state_of(&progress, "affect_tone"), CarrierState::NoRequests);
        assert!(!progress.had_requests());
    }

    /// **数据条件的承载点绝不许被判成退役。**
    ///
    /// 这一条是 2026-09-21 真机第一次给出退役判定时抓到的：五条"可判退役"
    /// （`core_person_profile` / `core_host_history` / `core_goal_context` /
    /// `core_pending_outgoing` / `mind_decision`）**全是这一类**——
    /// 这个人没有档案、那个作用域没有目标、那一轮没有冻住的候选。
    /// 它们不是退役，是**那一轮没有那份数据**。
    ///
    /// 变异：把 `DataConditional` 那一支改回"窗口里有请求就算退役" ⇒ 这条红。
    #[test]
    fn a_data_conditional_carrier_is_never_reported_as_retired() {
        // 窗口里有一堆正常请求，而那五条一条都没出现。
        let busy = vec![
            row(&["group", "plain_round"], &["core_plain_turn"]),
            row(&["group", "addressed", "plain_round"], &["core_plain_turn"]),
        ];
        let progress = classify_carriers(&CARRIER_PATHS, &busy);
        for label in [
            "core_person_profile",
            "core_host_history",
            "core_goal_context",
            "core_pending_outgoing",
            "mind_decision",
            "affect_tone",
            "relation_values",
        ] {
            assert!(
                !progress.retired().contains(&label),
                "{label} 是数据条件，不许因为这一轮没那份数据就判它退役"
            );
            assert!(
                matches!(state_of(&progress, label), CarrierState::NoChance(_)),
                "{label} 该报「缺哪个标记」"
            );
        }
        // 而真正属于"这一格答不了"的两条，进的是另一个桶。
        for label in ["core_expression_proposal", "core_memory_identity"] {
            assert!(
                matches!(state_of(&progress, label), CarrierState::DataConditional(_)),
                "{label} 还没进账本，只能说「这一格答不了」"
            );
            assert!(!progress.retired().contains(&label));
        }
        assert_eq!(progress.data_conditional().len(), 2);
        // 摘要里要把这一桶**单独数出来**——它与"缺某条路"是两个不同的行动。
        assert!(
            progress.describe().contains("数据条件不判 2 项"),
            "摘要要单列这一桶：{}",
            progress.describe()
        );
    }

    /// **旧词表写的行不许产出"声明写窄了"的假警报。**
    ///
    /// 这一条是 2026-09-21 真机上抓到的：加了数据条件那七条标记之后，
    /// 39 条**老行**（词表里没有那七条）里出现的 `mind_context` / `affect_tone` /
    /// `relation_values` 全被判成"声明与账本不符"——**三条假警报**。
    /// 判据本身没错（声明确实比老行的读法窄），错的是拿两个词表下的行去比。
    ///
    /// 变异：对拍不看版本标记 ⇒ 这条红。
    #[test]
    fn rows_written_with_an_older_vocabulary_never_raise_a_contradiction() {
        // 老行：有 `mind_context` 这个标签，但路径里**没有版本标记**。
        let old_row = vec![row(&["group", "plain_round"], &["mind_context"])];
        let progress = classify_carriers(&CARRIER_PATHS, &old_row);
        assert!(
            progress.contradictions.is_empty(),
            "旧词表的行说明不了声明对不对：{:?}",
            progress.contradictions
        );

        // 新行：同样的标签、同样缺 `mind_context_present` ⇒ 这才是真的写窄了。
        let new_row = vec![row(
            &["group", "plain_round", PATHS_VERSION],
            &["mind_context"],
        )];
        let progress = classify_carriers(&CARRIER_PATHS, &new_row);
        assert_eq!(progress.contradictions.len(), 1, "{progress:?}");
        assert_eq!(progress.contradictions[0].0, "mind_context");
    }

    /// **数据条件进了账本之后，那一条就判得了了。**
    ///
    /// 这是上一条的对照：`profile_present` 出现过而 `core_person_profile`
    /// 没出现 ⇒ 那才是真的退役（下发它的那段代码不见了）。
    #[test]
    fn a_data_conditional_carrier_is_judged_once_its_flag_is_wired() {
        let with_profile = vec![row(
            &["group", "plain_round", "profile_present"],
            &["core_plain_turn"],
        )];
        let progress = classify_carriers(&CARRIER_PATHS, &with_profile);
        assert_eq!(
            state_of(&progress, "core_person_profile"),
            CarrierState::Retired,
            "长期要求在、指令不在 ⇒ 这才是退役"
        );
        let with_portrait = vec![row(
            &["group", "plain_round", "portrait_present"],
            &["core_plain_turn"],
        )];
        let progress = classify_carriers(&CARRIER_PATHS, &with_portrait);
        assert_eq!(
            state_of(&progress, "core_person_profile"),
            CarrierState::Retired,
            "短画像标记在、指令不在 ⇒ 同样是退役"
        );
        // 同一行里没有 flags 的那几条仍然判不了。
        assert!(matches!(
            state_of(&progress, "core_goal_context"),
            CarrierState::NoChance(_)
        ));
    }

    /// **"一圈条件"要同时成立，不能把窗口里的路径并起来看。**
    ///
    /// 两行请求分别带上 `plain_round` 与 `sticker_ready`，看起来"两样都跑过"，
    /// 但没有一行同时有——`sticker` 一次机会都没有。并起来判会把它报成退役。
    #[test]
    fn opportunities_are_judged_per_request_not_by_union() {
        let split = vec![
            row(&["direct", "plain_round"], &["core_plain_turn"]),
            row(&["group", "sticker_ready"], &["core_group_history"]),
        ];
        let progress = classify_carriers(&CARRIER_PATHS, &split);
        assert_eq!(
            state_of(&progress, "sticker"),
            CarrierState::NoChance("plain_round+sticker_ready"),
            "没有一行同时满足，就没有机会——并起来看会误判成退役"
        );

        // 对照组：真有一行同时满足时，它就该可判退役。
        let together = vec![row(
            &["direct", "plain_round", "sticker_ready"],
            &["core_plain_turn"],
        )];
        let progress = classify_carriers(&CARRIER_PATHS, &together);
        assert_eq!(state_of(&progress, "sticker"), CarrierState::Retired);
    }

    /// **声明写窄了会被账本抓住**（反过来写宽了抓不住，这一点写在 `CarrierPath` 上）。
    #[test]
    fn a_narrow_declaration_shows_up_as_a_contradiction() {
        // `core_tool_turn` 声明的是 `["tool"]`，而这一行里它出现了却没有 `tool`
        // ⇒ 声明漏了一条路。
        let rows = vec![row(
            &["group", "plain_round", PATHS_VERSION],
            &["core_tool_turn"],
        )];
        let progress = classify_carriers(&CARRIER_PATHS, &rows);
        assert_eq!(progress.contradictions.len(), 1, "{progress:?}");
        assert_eq!(progress.contradictions[0].0, "core_tool_turn");
        assert!(
            progress.describe().contains("声明依据"),
            "报不符时要把表里原来写的依据一起带出来，人才改得动"
        );

        // 对得上的一行不该报不符。
        let ok = vec![row(&["group", "tool", PATHS_VERSION], &["core_tool_turn"])];
        assert!(
            classify_carriers(&CARRIER_PATHS, &ok)
                .contradictions
                .is_empty()
        );
    }

    /// **老行（没有路径读数）不许被当成"什么都没走过"。**
    ///
    /// `turn_paths` 是 2026-09-21 才有的列，之前的行读回来是空数组。把它们当成
    /// "走过"会把没机会出现的承载点报成退役；当成"没走过"会让整窗口判不了。
    /// 两种都不对——它们是**没有读数**，单独数出来。
    #[test]
    fn rows_without_a_path_reading_are_counted_separately() {
        let rows = vec![
            row(&[], &["core_plain_turn"]),
            row(&["group", "plain_round"], &["core_plain_turn"]),
        ];
        let progress = classify_carriers(&CARRIER_PATHS, &rows);
        assert_eq!(progress.requests, 2);
        assert_eq!(progress.unreadable_requests, 1);
        // 有读数的那一行满足 `group`，所以群聊那几条仍然可判。
        assert_eq!(
            state_of(&progress, "core_group_history"),
            CarrierState::Retired
        );
        // 而老行里出现的标签不算"出现过"吗？算——它确实出现过，只是没有路径读数。
        assert_eq!(
            state_of(&progress, "core_plain_turn"),
            CarrierState::Present
        );

        // **整窗口全是老行**：一句"退役"都不许说。老行没有读数，不是"什么都没走"，
        // 也不是"什么都走过"——它什么都说明不了。
        let only_unreadable = vec![
            row(&[], &["core_plain_turn"]),
            row(&[], &["core_group_history"]),
        ];
        let progress = classify_carriers(&CARRIER_PATHS, &only_unreadable);
        assert_eq!(progress.unreadable_requests, 2);
        assert!(
            progress.retired().is_empty(),
            "全是老行时不许判任何一条退役：{:?}",
            progress.retired()
        );
        assert_eq!(
            state_of(&progress, "affect_tone"),
            CarrierState::NoReading,
            "有请求但一行读数都没有——这**不是**「这一周没人跟她说话」，\
             报成后者会让人去查错方向"
        );
        assert!(progress.had_requests());
        assert!(
            progress.no_chance().is_empty(),
            "一行读数都没有时不许说「缺某条路」——缺的是读数本身：{:?}",
            progress.no_chance()
        );
        assert!(progress.no_reading() > 0);
    }

    /// 一条承载点**只在老行里出现过**时，不许因为"那行没有读数"就报成不符。
    #[test]
    fn a_carrier_seen_only_in_unreadable_rows_is_not_a_contradiction() {
        let rows = vec![row(&[], &["core_tool_turn"])];
        let progress = classify_carriers(&CARRIER_PATHS, &rows);
        assert!(
            progress.contradictions.is_empty(),
            "没有路径读数的行说明不了声明对不对：{:?}",
            progress.contradictions
        );
        assert_eq!(state_of(&progress, "core_tool_turn"), CarrierState::Present);
    }

    /// **一次已经修好的旧漏，和"现在还在漏"必须分得开。**
    ///
    /// 判据落在时间范围上：补登记之后闸门还会红 7 天（旧行没出窗口），
    /// 而只报一个总数时，那 7 天看起来就像还在漏。
    #[test]
    fn the_reason_says_when_the_unregistered_text_happened() {
        assert_eq!(
            unregistered_bytes_verdict(Ok(UnregisteredBytes {
                bytes: 0,
                first: None,
                last: None
            })),
            Verdict::Pass
        );
        let span = unregistered_bytes_verdict(Ok(UnregisteredBytes {
            bytes: 5155,
            first: Some(
                DateTime::parse_from_rfc3339("2026-09-20T11:50:54Z")
                    .expect("固定时间")
                    .to_utc(),
            ),
            last: Some(
                DateTime::parse_from_rfc3339("2026-09-20T11:51:33Z")
                    .expect("固定时间")
                    .to_utc(),
            ),
        }));
        match span {
            Verdict::Fail { reason } => {
                assert!(reason.contains("5155"), "总数要在：{reason}");
                assert!(
                    reason.contains("09-20 11:50 UTC") && reason.contains("09-20 11:51 UTC"),
                    "两头的时间都要在（UTC 并标明），否则分不出是不是还在漏：{reason}"
                );
                assert!(
                    reason.contains("旧行会在窗口里留到过期"),
                    "要说清这个数是历史事实：{reason}"
                );
            }
            other => panic!("有未登记正文必须红，实际 {other:?}"),
        }
        // 只有一条时用单数说法，不要写出"最早…最近…"这种看着像多点漏的话。
        match unregistered_bytes_verdict(Ok(UnregisteredBytes {
            bytes: 42,
            first: Some(
                DateTime::parse_from_rfc3339("2026-09-20T11:50:54Z")
                    .expect("固定时间")
                    .to_utc(),
            ),
            last: Some(
                DateTime::parse_from_rfc3339("2026-09-20T11:50:54Z")
                    .expect("固定时间")
                    .to_utc(),
            ),
        })) {
            Verdict::Fail { reason } => {
                assert!(reason.contains("只有一条"), "一条就别说成一段：{reason}")
            }
            other => panic!("必须红，实际 {other:?}"),
        }
    }

    /// **接续那条指令后面带数字的补充，也要算作它的数据。**
    ///
    /// 带数字的模板没法登记成字面量——账本按精确子串匹配——所以判据落在
    /// "整段算作这条承载点的数据"上。它以前没人认领，线上每条真实请求都因此背着
    /// 一段"没人认领的正文"。
    /// （她"此刻想到的几件事"那一段同属这一类，用例在 `core_model` 里——
    /// 那一条要调**真生产者**，而生产者是那边的私有函数。）
    #[test]
    fn the_continuation_suffix_counts_as_its_carriers_data() {
        let catalogue = crate::yunxi::core_model::host_instruction_catalogue();
        let continuation = format!(
            "{}（这段对话里你已经回了 3 句——这只是事实，不是限制：想继续就继续，觉得没什么可说就停。）\n\n{}",
            crate::yunxi::core_model::CORE_CONTINUATION_TURN_INSTRUCTION,
            crate::model::chat_style::GROUP_CHAT_STYLE
        );
        let (labels, uncovered, unclaimed) =
            crate::yunxi::wire_audit::classify(&continuation, catalogue, &[]);
        assert!(
            labels.contains(&"core_continuation_turn"),
            "这条承载点没被认出来（认到的是 {labels:?}）"
        );
        assert_eq!(
            uncovered, 0,
            "还有 {uncovered} 字节没人认领（摘录：{unclaimed:?}）"
        );
    }

    /// **账本与允许清单必须覆盖工具轮那 13 段正文。**
    ///
    /// 这是本轮补的那道网：那 13 段原先写在 `instruction_for_native` 的函数体里，
    /// 账本没登记、CI 脚本也扫不到，于是零提示词闸门在**每一条真实请求**上都是红的
    /// （实测 1690 / 1667 / 1798 字节没人认领，而排查的人只能靠字节数猜）。
    ///
    /// 三个断言各挡一件事：
    /// 1. 表里每一段都被账本**完整覆盖**（不是"包含"，是按区间并集算下来 0 未识别字节）；
    /// 2. 账本里每个承载点都在允许清单里（登记了却忘了加清单，`no_new_carrier` 会红）；
    /// 3. 允许清单里每一条都在账本里（清单里留着已经删掉的标签，会让退役进度说谎）。
    #[test]
    fn every_native_tool_instruction_is_registered_and_allowed() {
        let catalogue = crate::yunxi::core_model::host_instruction_catalogue();
        let allowlist = allowlist();
        for text in crate::model::tool_access::NATIVE_TOOL_INSTRUCTIONS {
            let (labels, uncovered, _) = crate::yunxi::wire_audit::classify(text, catalogue, &[]);
            assert!(
                !labels.is_empty(),
                "这段正文没有任何承载点认领：{}…",
                text.chars().take(30).collect::<String>()
            );
            assert_eq!(
                uncovered,
                0,
                "这段正文有 {uncovered} 字节没人认领（认到的标签：{labels:?}）：{}…",
                text.chars().take(30).collect::<String>()
            );
            for label in labels {
                assert!(
                    allowlist.contains(label),
                    "账本登记了 {label}，允许清单里没有它"
                );
            }
        }
        // 账本与允许清单的**一一对应**由既有的 `the_allowlist_matches_the_catalogue`
        // 与 `the_allowlist_starts_full_and_only_shrinks` 守着（实测：删掉账本里
        // 任意一条，那两条会红），这里不重复断言。
    }

    use super::super::core_model;
    use super::*;

    fn catalogue_labels() -> BTreeSet<String> {
        core_model::host_instruction_catalogue()
            .iter()
            .map(|(label, _)| (*label).to_owned())
            .collect()
    }

    /// 允许清单与账本不许漂开：**清单里每一项都必须是账本里真有的标签**。
    ///
    /// 两边各写一份是有意的——清单是"还允许什么"的决定，账本是"有哪些登记"的
    /// 事实，合起来会让"新增一条承载点"自动变成允许的。但两边**必须对得上**，
    /// 否则清单里会出现永远匹配不上的死条目（退役时删错行也看不出来）。
    #[test]
    fn the_allowlist_matches_the_catalogue() {
        let catalogue = catalogue_labels();
        for label in CARRIER_ALLOWLIST {
            assert!(
                catalogue.contains(label),
                "允许清单里的 {label} 在账本里没有对应条目（写错了，或账本里已删除）"
            );
        }
        assert_eq!(
            CARRIER_ALLOWLIST.len(),
            catalogue.len(),
            "允许清单应当覆盖账本的全部标签：差了 {:?}",
            catalogue.difference(&allowlist()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn the_registry_is_valid() {
        let registry = build().expect("提示词门禁的 spec 都是合法的");
        assert_eq!(
            registry.names(),
            vec![NO_NEW_CARRIER, NO_UNREGISTERED_SYSTEM_TEXT],
            "名字按字典序"
        );
    }

    #[test]
    fn a_failed_read_is_inconclusive_not_fail() {
        let verdict =
            unregistered_bytes_verdict(Err(sqlx_core::error::Error::Protocol("boom".to_owned())));
        assert_eq!(verdict.as_str(), "inconclusive");
        assert!(!verdict.passed());
    }

    /// **允许清单只减不增**：今天它必须是满的（一项都还没退役）。
    ///
    /// 这条不是形式主义——它是"退役动作确实发生过"的记账点：真退役掉一项时，
    /// 这里会红，提醒把那项从 [`CARRIER_ALLOWLIST`] 删掉（顺带收紧门禁）。
    /// 反过来，顺手往里加行也会红。
    #[test]
    fn the_allowlist_starts_full_and_only_shrinks() {
        assert_eq!(
            CARRIER_ALLOWLIST.len(),
            catalogue_labels().len(),
            "允许清单与账本条目数不等：要么退役了没删清单行，要么加了承载点没登记"
        );
    }

    /// **真库：零提示词闸门跟着线上账本走。**
    ///
    /// 1. 账本里只有允许清单内的承载点 → 绿，且退役进度为 0；
    /// 2. 出现一个清单外的承载点（= 有人新增了常驻指令）→ 红，并点名；
    /// 3. 出现未登记的 system 正文（= 有人加了指令但忘了登记）→ 另一道门红；
    /// 4. 清掉之后两道门都转回绿——红不是粘住的。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn the_prompt_gates_follow_the_wire_ledger() {
        use super::super::wire_audit;
        use crate::model::{BotMemory, Roles};
        use crate::yunxi::wire_audit as audit;
        use chrono::Utc;
        use sqlx_core::query::query;
        use sqlx_postgres::PgPoolOptions;

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(2)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                audit::initialize_schema(&pool).await.expect("audit schema");

                // 这个门禁看的是**窗口内的全表**，所以先清空它自己的表：
                // 同库并行的其它用例会往里写行。CI 逐条 `--exact` 跑，这里只为本机隔离。
                query(&format!("DELETE FROM {}", wire_audit::TABLE))
                    .execute(&pool)
                    .await
                    .expect("should clear the audit table");

                let now = Utc::now();
                let marker = format!("prompt-gate-{}", uuid::Uuid::new_v4().simple());

                fn gate(verdicts: &[(VerifierSpec, Verdict)], wanted: &str) -> Verdict {
                    verdicts
                        .iter()
                        .find(|(spec, _)| spec.name() == wanted)
                        .map(|(_, verdict)| verdict.clone())
                        .unwrap_or_else(|| panic!("注册表里有 {wanted}"))
                }

                // 1. 账本干净（空表）→ 两道门都绿。
                let clean = verdicts(&pool, now).await;
                assert_eq!(gate(&clean, NO_UNREGISTERED_SYSTEM_TEXT), Verdict::Pass);
                assert_eq!(gate(&clean, NO_NEW_CARRIER), Verdict::Pass);
                assert!(
                    carrier_progress(&pool, now)
                        .await
                        .expect("progress")
                        .is_none(),
                    "窗口内没有请求时进度必须是**未知**，不是'全部已退役'"
                );

                // 2. 一个清单内的承载点 + 一份人格（人格不算承载点）→ 仍然全绿。
                //    用**账本里的真正文**建夹具，不要拿标签冒充内容。
                let persona = "你叫芸汐。";
                let (known_label, known_text) = core_model::host_instruction_catalogue()[0];
                // 这一行的路径读数也要给：空读数意味着"这一格没有读数"，
                // 那样后面关于退役的断言就什么都证明不了。
                let shape = audit::TurnShape {
                    direct: Some(true),
                    has_message: true,
                    ..audit::TurnShape::default()
                };
                let in_list = audit::inspect(
                    &[
                        BotMemory {
                            role: Roles::System,
                            content: persona.to_owned(),
                        },
                        BotMemory {
                            role: Roles::System,
                            content: known_text.to_owned(),
                        },
                    ],
                    persona,
                    core_model::host_instruction_catalogue(),
                    &shape,
                );
                // **词表里的版本标记也要算进去**：`96b5ec7` 之后路径读数自带
                // `PATHS_VERSION`（`paths_v2`），而"只对拍带这个标记的行"正是那一版
                // 修掉三条假警报的判据——所以它出现在清单里是设计，不是脏数据。
                // 这条断言原本没跟上那次改动（CI 一直没跑到这一步，先红在别处）。
                assert_eq!(
                    in_list.turn_paths,
                    vec![
                        "direct".to_owned(),
                        super::PATHS_VERSION.to_owned(),
                        "plain_round".to_owned()
                    ],
                    "夹具要先自证：路径读数真的写进去了"
                );
                assert!(
                    in_list
                        .known_instructions
                        .iter()
                        .any(|label| label == known_label),
                    "夹具应当认出 {known_label}：{:?}",
                    in_list.known_instructions
                );
                assert_eq!(in_list.unknown_system_bytes, 0, "人格那条不算未识别");
                audit::append(&pool, now, &marker, &in_list, None)
                    .await
                    .expect("should append an in-list audit row");
                let in_list_verdicts = verdicts(&pool, now).await;
                assert_eq!(gate(&in_list_verdicts, NO_NEW_CARRIER), Verdict::Pass);
                assert_eq!(
                    gate(&in_list_verdicts, NO_UNREGISTERED_SYSTEM_TEXT),
                    Verdict::Pass,
                    "人格那条不算未识别"
                );
                // **三态判定要接上真库**：出现的进 Present，没出现而不在账本里的
                // 不许进退役名单，而"这一行只走过 direct/plain_round"这件事要
                // 真的把工具轮那几条挡在"判不了"里。
                let progress = carrier_progress(&pool, now)
                    .await
                    .expect("progress")
                    .expect("窗口内有请求，进度必须给得出来");
                assert_eq!(progress.requests, 1, "窗口里只有刚才那一行");
                assert_eq!(progress.unreadable_requests, 0, "这一行有路径读数");
                assert_eq!(progress.states.len(), CARRIER_ALLOWLIST.len());
                assert!(
                    progress.states.iter().any(|(label, state)| {
                        label == &known_label && *state == CarrierState::Present
                    }),
                    "这一行里真的出现过的承载点必须记成 Present"
                );
                assert!(
                    !progress.retired().contains(&"core_tool_turn"),
                    "这一行没走工具那条路，工具轮正文不许被判成退役"
                );
                assert!(
                    progress
                        .no_chance()
                        .iter()
                        .any(|(label, missing)| *label == "core_tool_turn" && *missing == "tool"),
                    "它应当带着缺哪个条件进'判不了'：{:?}",
                    progress.no_chance()
                );
                assert!(
                    progress.contradictions.is_empty(),
                    "这一行的读数与声明对得上：{:?}",
                    progress.contradictions
                );

                // 3. 清单外的承载点 → 红，并点名。
                let mut outside = in_list.clone();
                outside.known_instructions = vec!["brand_new_instruction".to_owned()];
                audit::append(&pool, now, &marker, &outside, None)
                    .await
                    .expect("should append an out-of-list audit row");
                match gate(&verdicts(&pool, now).await, NO_NEW_CARRIER) {
                    Verdict::Fail { reason } => assert!(
                        reason.contains("brand_new_instruction"),
                        "要点名清单外的那一项：{reason}"
                    ),
                    other => panic!("清单外的承载点必须红，实际 {other:?}"),
                }

                // 4. 清掉清单外那行 → 转回绿（红不是粘住的）。
                query(&format!(
                    "DELETE FROM {} WHERE purpose = $1 AND known_instructions = $2",
                    wire_audit::TABLE
                ))
                .bind(&marker)
                .bind(vec!["brand_new_instruction".to_owned()])
                .execute(&pool)
                .await
                .expect("should delete the out-of-list row");
                assert_eq!(
                    gate(&verdicts(&pool, now).await, NO_NEW_CARRIER),
                    Verdict::Pass
                );

                // 5. 未登记的 system 正文 → 另一道门红。
                let stranger = "一段没人登记的系统正文";
                let unregistered = audit::inspect(
                    &[BotMemory {
                        role: Roles::System,
                        content: stranger.to_owned(),
                    }],
                    "",
                    core_model::host_instruction_catalogue(),
                    &audit::TurnShape::default(),
                );
                assert_eq!(
                    unregistered.unknown_system_bytes as usize,
                    stranger.len(),
                    "夹具要先自证：这段确实没人登记"
                );
                audit::append(&pool, now, &marker, &unregistered, None)
                    .await
                    .expect("should append an unregistered row");
                match gate(&verdicts(&pool, now).await, NO_UNREGISTERED_SYSTEM_TEXT) {
                    Verdict::Fail { reason } => {
                        assert!(
                            reason.contains(&stranger.len().to_string()),
                            "要报出字节数：{reason}"
                        );
                    }
                    other => panic!("未登记正文必须红，实际 {other:?}"),
                }

                // 收尾：不留残留行。
                query(&format!(
                    "DELETE FROM {} WHERE purpose = $1",
                    wire_audit::TABLE
                ))
                .bind(&marker)
                .execute(&pool)
                .await
                .expect("should clean up");
            });
    }
}
