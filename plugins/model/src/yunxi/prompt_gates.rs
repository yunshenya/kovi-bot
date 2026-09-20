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
const CARRIER_ALLOWLIST: [&str; 49] = [
    "intrinsic_semantic_content",
    "core_direct_history",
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

/// **允许清单里这一窗口没出现的承载点**。报数用，不是判据。
///
/// # 它算的**不是**"已退役"（2026-09-21 改名，原名 `retirement_progress`）
///
/// "不在场"有**两种**原因，而原实现只挡住了第一种：
///
/// 1. **没数据**——窗口里一个请求都没有。停一周生产会让全部承载点都"不在场"，
///    报成"全部已退役"是假进度，而且方向正好相反（真出事时看起来最像成功）。
///    这一条从一开始就挡住了：返回 `None`。
/// 2. **那条路径压根没跑**——只在工具轮出现的承载点，在没有工具轮的窗口里
///    当然"不在场"。**这一条没挡住**，真机上因此报过"已退役 25 项"而实际退役 0 项
///    （§9.50：名单里躺着 `core_autonomous_plain_turn`，而自主回合那次从没跑过）。
///
/// 要真判"退役"，得能区分"路径跑过而它没出现"与"路径没跑"，
/// 而那需要一张**承载点 ↔ 所属路径**的表——**现在不存在**。
/// 所以这个函数只报"不在场"，措辞上也只许叫"不在场"。
pub(super) async fn absent_carriers(
    pool: &PgPool,
    now: DateTime<Utc>,
) -> Result<Option<Vec<String>>, sqlx_core::error::Error> {
    let since = now - Duration::days(WINDOW_DAYS);
    if requests_in_window(pool, since).await? == 0 {
        return Ok(None);
    }
    let observed = observed_carriers(pool, since).await?;
    let allowlist = allowlist();
    let mut absent: Vec<String> = yunxi_core::verifier::retired_from(&allowlist, &observed)
        .into_iter()
        .map(str::to_owned)
        .collect();
    absent.sort();
    Ok(Some(absent))
}

#[cfg(test)]
mod tests {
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
            crate::model::chat_style::HUMAN_CHAT_STYLE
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
                assert_eq!(
                    absent_carriers(&pool, now).await.expect("progress"),
                    None,
                    "窗口内没有请求时进度必须是**未知**，不是'全部已退役'"
                );

                // 2. 一个清单内的承载点 + 一份人格（人格不算承载点）→ 仍然全绿。
                //    用**账本里的真正文**建夹具，不要拿标签冒充内容。
                let persona = "你叫芸汐。";
                let (known_label, known_text) = core_model::host_instruction_catalogue()[0];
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
                audit::append(&pool, now, &marker, &in_list)
                    .await
                    .expect("should append an in-list audit row");
                let in_list_verdicts = verdicts(&pool, now).await;
                assert_eq!(gate(&in_list_verdicts, NO_NEW_CARRIER), Verdict::Pass);
                assert_eq!(
                    gate(&in_list_verdicts, NO_UNREGISTERED_SYSTEM_TEXT),
                    Verdict::Pass,
                    "人格那条不算未识别"
                );
                // 不在场的集合与在场集合必须**互补**：清单 = 在场 ∪ 不在场，且两边不交。
                // （**别把"不在场"读成"已退役"**——见 `absent_carriers` 的文档。）
                let observed_now: BTreeSet<String> =
                    in_list.known_instructions.iter().cloned().collect();
                let progress = absent_carriers(&pool, now)
                    .await
                    .expect("progress")
                    .expect("窗口内有请求，进度必须是个集合");
                let progress_set: BTreeSet<String> = progress.iter().cloned().collect();
                assert!(
                    progress_set.is_disjoint(&observed_now),
                    "在产的承载点不能同时算作不在场"
                );
                assert_eq!(
                    progress_set.union(&observed_now).count(),
                    CARRIER_ALLOWLIST.len(),
                    "清单 = 在场 ∪ 已退役"
                );

                // 3. 清单外的承载点 → 红，并点名。
                let mut outside = in_list.clone();
                outside.known_instructions = vec!["brand_new_instruction".to_owned()];
                audit::append(&pool, now, &marker, &outside)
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
                );
                assert_eq!(
                    unregistered.unknown_system_bytes as usize,
                    stranger.len(),
                    "夹具要先自证：这段确实没人登记"
                );
                audit::append(&pool, now, &marker, &unregistered)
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
