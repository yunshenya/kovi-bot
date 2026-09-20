//! 记忆卫生域（D1）的门禁：把"清理到底有没有生效"变成一个机械判定。
//!
//! # 为什么先做这个域
//!
//! 计划 §8.3 列了三个起步域，每个都要求**非模型验证器**；D1 是最先能落地的一个，
//! 因为它的判据是**不变量**，不需要新数据源。
//!
//! 它盯的是一个真实的失效形状：本仓库所有清理逻辑都是 **best-effort**
//! （写失败只 WARN，绝不影响回合）。这条纪律是对的——清理不该拖垮聊天——
//! 但它有个副作用：**清理静默失效时没有任何东西会变红**。日志里没有 ERROR，
//! 看板上没有异常，只有一张表在慢慢变大。等到发现时，保留期承诺已经违背了很久。
//!
//! 所以这里的判据不是"清理函数返回了什么"，而是**清理之后的库长什么样**：
//! 函数自报成功不算数，超期的行还在就是不变量不成立。
//!
//! # 三个门禁
//!
//! | 门禁 | 判据 |
//! |---|---|
//! | [`WIRE_AUDIT_RETENTION`] | 请求审计表里没有超出保留期的行 |
//! | [`TURN_REPLAY_RETENTION`] | 回合回放表里没有超出保留期的行 |
//! | [`MEMORY_RECALL_INTEGRITY`] | 召回账本里没有指向已删记忆的孤儿行 |
//!
//! # 两种"红"要分开
//!
//! 查询本身失败（库连不上、表不存在）记 [`Verdict::Inconclusive`]，不记 `Fail`：
//! 那不是"库不干净"，是"这一刻判不了"。混在一起会让一次数据库抖动看起来
//! 像一轮真的卫生事故。

use super::leak_scan::LeakKind;
use super::{
    WIRE_AUDIT_RETENTION_DAYS, memory_recall_log, replay_store, verifier_store, wire_audit,
};
use crate::yunxi::REPLAY_LOG_RETENTION_DAYS;
use chrono::{DateTime, Duration, Utc};
use sqlx_core::query_scalar::query_scalar;
use sqlx_postgres::PgPool;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::OnceLock;
use yunxi_core::verifier::{
    RegisterError, Verdict, VerifierKind, VerifierRegistry, VerifierSpec, invariant_count_is_zero,
    pending_verdicts, set_equality,
};

/// 请求审计的保留期不变量。
pub(super) const WIRE_AUDIT_RETENTION: &str = "hygiene.wire_audit_retention";
/// 回合回放的保留期不变量。
pub(super) const TURN_REPLAY_RETENTION: &str = "hygiene.turn_replay_retention";
/// 召回账本的外键完整性。
pub(super) const MEMORY_RECALL_INTEGRITY: &str = "hygiene.memory_recall_integrity";
/// P0 四张表**真的建出来了**（集合相等）。
pub(super) const P0_TABLES_PRESENT: &str = "hygiene.p0_tables_present";
/// 有 Core 回合在跑，语料就**不能一条都没有**。
pub(super) const DIALOGUE_CORPUS_FRESH: &str = "hygiene.dialogue_corpus_fresh";
/// 她发出去的正文里**不许出现内部标记**（判据必须为 0）。
pub(super) const NO_INTERNAL_MARKER_LEAK: &str = "hygiene.no_internal_marker_leak";
/// **门禁自己必须还在跑**：不许有门禁连着几轮都"判不了"。
pub(super) const GATE_LEDGER_HEALTHY: &str = "hygiene.gate_ledger_healthy";

/// 判定账本往回看多少天。
const LEDGER_WINDOW_DAYS: i64 = 7;

/// 连着这么多轮"判不了"才算"这个门禁其实已经不在跑了"。
///
/// 为什么不是 1：单轮判不了是正常的（库抖一下、表刚好在被建）。
/// 连着几轮都判不了，才是"它每次都进不去那条查询"。
const LEDGER_SILENT_RUNS: i64 = 3;

/// 一次扫描最多读多少条语料。
///
/// 有上限是因为门禁跑在维护轮里：语料正文可以到 64 KB，不设界就是拿维护轮的
/// 内存去赌语料表的大小。**超限会被如实报出来**，不会静默只扫一半。
const LEAK_SCAN_ROW_LIMIT: i64 = 20_000;

/// 看多少天。够长才有样本，够短才跟得上"写入是不是停了"。
const CORPUS_WINDOW_DAYS: i64 = 7;

/// P0 落地的四张表。**这是它们的唯一清单**：加一张 P0 表就在这里加一行。
///
/// 忘了加不会静默通过——期望集合与库里实际集合不等时，门禁直接红。
const P0_TABLES: [&str; 4] = [
    wire_audit::TABLE,
    replay_store::TABLE,
    memory_recall_log::TABLE,
    verifier_store::TABLE,
];

fn build() -> Result<VerifierRegistry, RegisterError> {
    let mut registry = VerifierRegistry::new();
    registry.register(VerifierSpec::new(
        WIRE_AUDIT_RETENTION,
        VerifierKind::Invariant,
        "请求审计表里没有超出保留期的行（清理静默失效时它会红）",
    )?)?;
    registry.register(VerifierSpec::new(
        TURN_REPLAY_RETENTION,
        VerifierKind::Invariant,
        "回合回放表里没有超出保留期的行",
    )?)?;
    registry.register(VerifierSpec::new(
        MEMORY_RECALL_INTEGRITY,
        VerifierKind::Invariant,
        "召回账本里没有指向已删记忆的孤儿行（外键被摘掉时它会红）",
    )?)?;
    registry.register(VerifierSpec::new(
        P0_TABLES_PRESENT,
        VerifierKind::SetEquality,
        "P0 四张日志/账本表都真的建出来了（建表全是 WARN 级，静默失败时它会红）",
    )?)?;
    registry.register(VerifierSpec::new(
        DIALOGUE_CORPUS_FRESH,
        VerifierKind::Invariant,
        "有 Core 回合在跑时，对话语料不能一条都没有（写入静默停掉时它会红）",
    )?)?;
    registry.register(VerifierSpec::new(
        NO_INTERNAL_MARKER_LEAK,
        VerifierKind::Invariant,
        "她发出去的正文里没有内部标记或内部判断的口吻（判据必须为 0，有事故先例）",
    )?)?;
    registry.register(VerifierSpec::new(
        GATE_LEDGER_HEALTHY,
        VerifierKind::Invariant,
        "没有哪个门禁连着多轮都判不了（门禁自己失效时它会红）",
    )?)?;
    Ok(registry)
}

/// 注册表。**spec 全是常量**，构造失败只可能是改代码时写错了名字或 checks，
/// 那由 [`tests::the_registry_is_valid`] 兜着（CI 里会红），所以这里的
/// `expect` 不是运行时风险，而是把"不可能"写死。
pub(super) fn registry() -> &'static VerifierRegistry {
    static REGISTRY: OnceLock<VerifierRegistry> = OnceLock::new();
    REGISTRY.get_or_init(|| build().expect("卫生验证器的 spec 是常量，构造失败属编程错误"))
}

/// 超出保留期的请求审计行数。
async fn stale_wire_audits(
    pool: &PgPool,
    now: DateTime<Utc>,
) -> Result<i64, sqlx_core::error::Error> {
    let cutoff = now - Duration::days(WIRE_AUDIT_RETENTION_DAYS);
    query_scalar(&format!(
        "SELECT COUNT(*) FROM {} WHERE occurred_at < $1",
        wire_audit::TABLE
    ))
    .bind(cutoff)
    .fetch_one(pool)
    .await
}

/// 超出保留期的回合回放行数。
async fn stale_turn_replays(
    pool: &PgPool,
    now: DateTime<Utc>,
) -> Result<i64, sqlx_core::error::Error> {
    let cutoff = now - Duration::days(REPLAY_LOG_RETENTION_DAYS);
    query_scalar(&format!(
        "SELECT COUNT(*) FROM {} WHERE occurred_at < $1",
        replay_store::TABLE
    ))
    .bind(cutoff)
    .fetch_one(pool)
    .await
}

/// 窗口内的 `(产出可见正文的回合数, 语料条数)`。
///
/// # 分母为什么不是请求审计
///
/// 第一版用的是 `yunxi_wire_audits`（"每一次 Core 回合都会在那张表里留一行"）。
/// **那句话是错的**，而且是上线之后看真机数据才发现的：审计只在**真的调了模型**
/// 时才写，而 `observe_only` 那些回合由瀑布直接判沉默、根本不调模型。
/// 上线后头 8 轮全是沉默（4 轮群消息观察 + 2 轮心跳 + 2 轮维护），
/// 于是审计 0 行、语料 0 行——**门禁这时既说不清"没人在说话"，
/// 也说不清"写入坏了"**，只能报"判不了"。
///
/// 正确的分母是**"产出了要发出去的正文"的回合**，而这件事回放账本记得很准
/// （`chosen_action = 'speak'`）。它与语料写入的条件是同一个：有可见正文才有样本。
/// 沉默回合两边都不计——那正是应该的。
async fn corpus_window(
    pool: &PgPool,
    since: DateTime<Utc>,
) -> Result<(i64, i64), sqlx_core::error::Error> {
    use sqlx_core::row::Row;
    let row = sqlx_core::query::query(&format!(
        "SELECT
            (SELECT COUNT(*) FROM {replays}
              WHERE occurred_at >= $1 AND chosen_action = 'speak') AS speak_turns,
            (SELECT COUNT(*) FROM {samples} WHERE occurred_at >= $1) AS samples",
        replays = replay_store::TABLE,
        samples = super::dialogue_store::TABLE,
    ))
    .bind(since)
    .fetch_one(pool)
    .await?;
    Ok((
        row.get::<i64, _>("speak_turns"),
        row.get::<i64, _>("samples"),
    ))
}

/// **有回合在跑，语料却一条都没有** → 写入静默停掉了。
///
/// 为什么这个门禁值得存在：语料是第 2 步训练人格 LoRA 的唯一输入，而它是
/// best-effort 写的（失败只 WARN）。也就是说它**可以一声不响地停掉**，
/// 而且停掉之后所有别的指标都正常——等到要训练时才发现库里是空的。
///
/// 三态用在这里：窗口里**一个回合都没有**时是 `Inconclusive`（判不了），
/// 不是 `Pass`。停了一周生产会让"没有语料"看起来像正常。
fn corpus_freshness_verdict(turns: i64, samples: i64) -> Verdict {
    if turns <= 0 {
        // **这里必须是 `NoData`**：安静期没有回合是正常的，不是故障。
        // 记成"问不出去"会让自监控门禁在安静期误报（线上真的报过一次）。
        return Verdict::no_data("窗口内没有产出可见正文的回合，语料是否在写无从判断");
    }
    if samples <= 0 {
        return Verdict::Fail {
            reason: format!(
                "窗口内有 {turns} 个产出了可见正文的回合，但对话语料一条都没有：\
                 写入很可能已经停掉"
            ),
        };
    }
    Verdict::Pass
}

/// 扫窗内的语料正文，返回**命中的泄露**（`(标记, 出现次数)`）。
///
/// 为什么扫在 Rust 里而不是写在 SQL 里：词表只有一份（[`super::leak_scan`]），
/// 在 SQL 里再写一遍 `LIKE ANY(...)` 就等于把词表抄成两份——
/// 而"扫不到真正的泄露"正是这个门禁唯一要避免的失败。
async fn corpus_marker_leaks(
    pool: &PgPool,
    since: DateTime<Utc>,
) -> Result<(Vec<(LeakKind, String, i64)>, i64), sqlx_core::error::Error> {
    let replies: Vec<String> = query_scalar(&format!(
        "SELECT reply FROM {samples}
         WHERE occurred_at >= $1
         ORDER BY occurred_at DESC
         LIMIT $2",
        samples = super::dialogue_store::TABLE,
    ))
    .bind(since)
    .bind(LEAK_SCAN_ROW_LIMIT)
    .fetch_all(pool)
    .await?;
    let mut hits: BTreeMap<(LeakKind, String), i64> = BTreeMap::new();
    for reply in &replies {
        for leak in super::leak_scan::scan(reply) {
            *hits.entry((leak.kind, leak.marker)).or_insert(0) += 1;
        }
    }
    Ok((
        hits.into_iter()
            .map(|((kind, marker), count)| (kind, marker, count))
            .collect(),
        replies.len() as i64,
    ))
}

/// **一条泄露就是红。** 判据是"必须为 0"，不是"不劣化"。
///
/// 与"有回合没语料"那条的区别：那条说的是"采集可能停了"（可能什么都没发生），
/// 这条说的是"已经有一个带内部标记的字发出去了"——本仓库有过真实事故，
/// 所以它没有容差。
fn marker_leak_verdict(hits: &[(LeakKind, String, i64)]) -> Verdict {
    if hits.is_empty() {
        return Verdict::Pass;
    }
    // 按类分组写进理由：**是哪一类漏了**决定去哪儿查
    // （协议标记 = 解析/清洗漏了；内部判断口吻 = 提示词或解码把思考写进了正文）。
    let mut by_kind: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (kind, marker, count) in hits {
        by_kind
            .entry(kind.as_str())
            .or_default()
            .push(format!("{marker}×{count}"));
    }
    let described: Vec<String> = by_kind
        .into_iter()
        .map(|(kind, markers)| format!("{kind}: {}", markers.join("、")))
        .collect();
    Verdict::Fail {
        reason: format!(
            "她发出去的正文里有 {} 处内部内容（{}）。判据是必须为 0——\
             事前清洗只管自己那条路，这里补的是事后那一半",
            hits.iter().map(|(_, _, count)| count).sum::<i64>(),
            described.join("；")
        ),
    }
}

/// **连着 [`LEDGER_SILENT_RUNS`] 轮以上"问不出去"的**门禁。
///
/// # 只看 `unavailable`，不看 `no_data`
///
/// 第一版只看"连着几轮 inconclusive"，上线后**误报了一次**：
/// `dialogue_corpus_fresh` 连续三轮判不了，原因不是它坏了，而是那几天
/// **她根本没回过话**——它诚实地说"没有可判的东西"，工作得好好的。
///
/// 所以判据收紧成：**只有"根本问不出去"（查询失败、表不在）连击才算失效**。
/// "没数据可判"是安静期的常态，不该报警。
///
/// 另外这一版数的是"窗口内有多少轮问不出去"，不是严格连续——
/// 严格连续要多一次窗口函数，而对"门禁是不是坏了"这个问题，
/// 窗口内的次数已经够回答。
///
/// 这条是给"门禁自己失效"准备的，而它值得单独存在的原因是：
/// **判定账本在此之前是只写的**——每个门禁每轮都往里写一行，却没有任何东西回头读它。
/// 于是"某个门禁其实已经不在跑了"在数据上完全看不见：它每轮都老老实实记一行
/// `inconclusive`，聚合指标里也看不出异常。
///
/// 这个坑我**自己踩过两次**：真库用例忘了建语料表，两条门禁报 `Inconclusive`，
/// 而我把 `failing` 列表（它把 Fail 与 Inconclusive 混在一起）读成了"门禁当场红了"。
/// 两次都是靠人事后看代码发现的——这正是这个门禁该自动发现的东西。
///
/// 自身被排除在外：它判不了的时候（查询失败）不该去指控自己。
async fn silently_stalled_gates(
    pool: &PgPool,
    since: DateTime<Utc>,
) -> Result<Vec<(String, i64)>, sqlx_core::error::Error> {
    use sqlx_core::row::Row;
    let rows = sqlx_core::query::query(&format!(
        "SELECT verifier, COUNT(*) AS runs
         FROM {table}
         WHERE occurred_at >= $1 AND verifier <> $2
           AND verdict = 'inconclusive'
           AND cause = 'unavailable'
         GROUP BY verifier
         HAVING COUNT(*) >= $3
         ORDER BY verifier",
        table = verifier_store::TABLE,
    ))
    .bind(since)
    .bind(GATE_LEDGER_HEALTHY)
    .bind(LEDGER_SILENT_RUNS)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.get::<String, _>("verifier"), row.get::<i64, _>("runs")))
        .collect())
}

/// 有门禁连着多轮判不了 → 红。
fn gate_ledger_verdict(stalled: &[(String, i64)]) -> Verdict {
    if stalled.is_empty() {
        return Verdict::Pass;
    }
    let described: Vec<String> = stalled
        .iter()
        .map(|(name, runs)| format!("{name}（{runs} 轮）"))
        .collect();
    Verdict::Fail {
        reason: format!(
            "这些门禁连着 {} 轮以上**问不出去**：{}。它们看着还在跑，其实每轮都进不去——\
             门禁失效与门禁从未存在过，在数据上必须能区分开。（\"没有数据可判\"不算，\
             那是安静期的常态。）",
            LEDGER_SILENT_RUNS,
            described.join("、")
        ),
    }
}

/// 这四张表里**实际存在**的那些。
///
/// 为什么用集合相等：期望清单在 [`P0_TABLES`]、实际在库里，两边各自是权威，
/// 不用再维护一份"应该有哪些表"的人工副本。
async fn present_p0_tables(pool: &PgPool) -> Result<BTreeSet<String>, sqlx_core::error::Error> {
    let names: Vec<String> = query_scalar(
        "SELECT table_name FROM information_schema.tables \
         WHERE table_schema = current_schema() AND table_name = ANY($1)",
    )
    .bind(P0_TABLES.map(str::to_owned).to_vec())
    .fetch_all(pool)
    .await?;
    Ok(names.into_iter().collect())
}

/// 指向已删记忆的召回行数。外键在时为 0；外键被摘掉或级联被改坏时它会涨。
async fn orphan_memory_recalls(pool: &PgPool) -> Result<i64, sqlx_core::error::Error> {
    query_scalar(&format!(
        "SELECT COUNT(*) FROM {recalls} r
         LEFT JOIN yunxi_memories m ON m.id = r.memory_id
         WHERE m.id IS NULL",
        recalls = memory_recall_log::TABLE
    ))
    .fetch_one(pool)
    .await
}

/// 把一次计数结果折成判定：**查询失败是"判不了"，不是"不干净"**。
fn from_count(result: Result<i64, sqlx_core::error::Error>, subject: &str) -> Verdict {
    match result {
        // 负数不可能是 COUNT 的结果；真出现说明接口被改错了，也不能当通过。
        Ok(count) if count < 0 => {
            Verdict::unavailable(format!("{subject}的计数是负数（{count}），计数接口不可信"))
        }
        Ok(count) => invariant_count_is_zero(subject, u64::try_from(count).unwrap_or(u64::MAX)),
        Err(error) => Verdict::unavailable(format!("{subject}这一轮判不了：{error}")),
    }
}

/// 跑一轮：每个**已注册**的门禁都拿到一条判定。
///
/// 注册表里有、这里没跑的，由 [`pending_verdicts`] 记成 `Inconclusive`——
/// 门禁被摘掉时账本里会留下一串"没跑"，而不是无声消失。
pub(super) async fn verdicts(pool: &PgPool, now: DateTime<Utc>) -> Vec<(VerifierSpec, Verdict)> {
    let mut outcomes: BTreeMap<String, Verdict> = BTreeMap::new();
    outcomes.insert(
        WIRE_AUDIT_RETENTION.to_owned(),
        from_count(stale_wire_audits(pool, now).await, "超出保留期的请求审计行"),
    );
    outcomes.insert(
        TURN_REPLAY_RETENTION.to_owned(),
        from_count(
            stale_turn_replays(pool, now).await,
            "超出保留期的回合回放行",
        ),
    );
    outcomes.insert(
        MEMORY_RECALL_INTEGRITY.to_owned(),
        from_count(orphan_memory_recalls(pool).await, "指向已删记忆的召回行"),
    );
    outcomes.insert(
        DIALOGUE_CORPUS_FRESH.to_owned(),
        match corpus_window(pool, now - Duration::days(CORPUS_WINDOW_DAYS)).await {
            Ok((turns, samples)) => corpus_freshness_verdict(turns, samples),
            Err(error) => Verdict::unavailable(format!("这一轮判不了语料是否在写：{error}")),
        },
    );
    outcomes.insert(
        NO_INTERNAL_MARKER_LEAK.to_owned(),
        match corpus_marker_leaks(pool, now - Duration::days(CORPUS_WINDOW_DAYS)).await {
            Ok((hits, _scanned)) => marker_leak_verdict(&hits),
            Err(error) => Verdict::unavailable(format!("这一轮扫不了内部标记泄露：{error}")),
        },
    );
    outcomes.insert(
        GATE_LEDGER_HEALTHY.to_owned(),
        match silently_stalled_gates(pool, now - Duration::days(LEDGER_WINDOW_DAYS)).await {
            Ok(stalled) => gate_ledger_verdict(&stalled),
            Err(error) => Verdict::unavailable(format!("这一轮读不了判定账本：{error}")),
        },
    );
    let expected: BTreeSet<String> = P0_TABLES.iter().map(|name| (*name).to_owned()).collect();
    outcomes.insert(
        P0_TABLES_PRESENT.to_owned(),
        match present_p0_tables(pool).await {
            Ok(observed) => set_equality(&expected, &observed),
            // 查不了 information_schema 是"判不了"，不是"表丢了"。
            Err(error) => Verdict::unavailable(format!("这一轮判不了 P0 表在不在：{error}")),
        },
    );
    pending_verdicts(registry(), &outcomes)
        .into_iter()
        .map(|(spec, verdict)| (spec.clone(), verdict))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx_core::query::query;
    use yunxi_core::verifier::{InconclusiveCause, NOT_RUN_REASON};

    /// 往判定账本塞一行。抽成函数而不是闭包：闭包配 `async move` 会把 `pool` 移进去，
    /// 只能调一次（这一轮又踩了一次，和前面那条注释是同一个坑）。
    async fn record_gate_verdict(
        pool: &PgPool,
        verifier: &str,
        verdict: &str,
        cause: Option<&str>,
    ) -> Result<(), sqlx_core::error::Error> {
        query(&format!(
            "INSERT INTO {table}
                (occurred_at, run_id, verifier, kind, verdict, cause, reason, checks)
             VALUES (NOW(), $1, $2, 'invariant', $3, $4, $5, 'c')",
            table = verifier_store::TABLE,
        ))
        .bind(uuid::Uuid::new_v4())
        .bind(verifier.to_owned())
        .bind(verdict.to_owned())
        .bind(cause.map(str::to_owned))
        // 非 pass 必须带理由（库上那条 CHECK 会拒收）。
        .bind((verdict != "pass").then(|| "fixture".to_owned()))
        .execute(pool)
        .await
        .map(|_| ())
    }

    /// 往语料表塞一条正文。同样抽成函数而不是闭包（理由见下）。
    ///
    /// `context` 用**编码器自己**产出的存储形态，不手拼字符串：手拼的夹具
    /// 会造出"库里根本不会出现的样子"，而门禁是拿库里的样子判定的。
    async fn insert_corpus_reply(
        pool: &PgPool,
        reply: &str,
    ) -> Result<(), sqlx_core::error::Error> {
        let context = super::super::corpus_export::context_turns(
            &[crate::model::BotMemory {
                role: crate::model::Roles::User,
                content: "在吗".to_owned(),
            }],
            65_536,
        )
        .expect("编码不会失败");
        query(&format!(
            "INSERT INTO {table}
                (id, occurred_at, scope_kind, scope_id, turn_id, purpose,
                 policy_version, context, reply)
             VALUES ($1, NOW(), 'conversation', $2, $3, 'core_turn',
                     'test-policy', $4, $5)",
            table = super::super::dialogue_store::TABLE,
        ))
        .bind(context)
        .bind(uuid::Uuid::new_v4())
        .bind(uuid::Uuid::new_v4())
        .bind(format!("turn-{}", uuid::Uuid::new_v4().simple()))
        .bind(reply.to_owned())
        .execute(pool)
        .await
        .map(|_| ())
    }

    /// **清空审计表**。抽成函数而不是闭包：闭包返回的 async 块会捕获引用，
    /// 借用检查过不去，而这里本来也不需要捕获。
    ///
    /// 为什么清**整张表**而不是只清超期行：这条用例断言的是**窗口里的内容**，
    /// 而同库的别的用例（请求审计的保留期用例）会留下一条"期内的"审计行。
    /// 只清超期行时，那条残留会让"窗口内没有回合"变成"窗口内有一个回合"——
    /// 于是"判不了"那一条断言在**整批顺序跑**时红、单独跑时绿。
    /// 用例要自己拥有它断言的那个窗口。
    async fn clear_audits(pool: &PgPool) -> Result<(), sqlx_core::error::Error> {
        query(&format!("DELETE FROM {}", wire_audit::TABLE))
            .execute(pool)
            .await
            .map(|_| ())
    }

    /// 注册表必须建得起来，且每个 spec 的名字与常量一致——
    /// `registry()` 里的 `expect` 靠这条测试保证不是运行时风险。
    #[test]
    fn the_registry_is_valid() {
        let registry = build().expect("卫生验证器的 spec 都是合法的");
        assert_eq!(
            registry.names(),
            vec![
                DIALOGUE_CORPUS_FRESH,
                GATE_LEDGER_HEALTHY,
                MEMORY_RECALL_INTEGRITY,
                NO_INTERNAL_MARKER_LEAK,
                P0_TABLES_PRESENT,
                TURN_REPLAY_RETENTION,
                WIRE_AUDIT_RETENTION
            ],
            "名字按字典序，且与常量一致"
        );
        for name in registry.names() {
            assert!(
                !registry.get(name).expect("刚取过").checks.trim().is_empty(),
                "每个门禁都要说明它判定什么"
            );
        }
    }

    #[test]
    fn a_failed_count_is_inconclusive_not_fail() {
        let verdict = from_count(
            Err(sqlx_core::error::Error::Protocol("boom".to_owned())),
            "超出保留期的审计行",
        );
        assert_eq!(verdict.as_str(), "inconclusive", "库抖动不是卫生事故");
        assert!(!verdict.passed());
    }

    #[test]
    fn a_negative_count_is_inconclusive_rather_than_pass() {
        let verdict = from_count(Ok(-1), "超出保留期的审计行");
        assert_eq!(verdict.as_str(), "inconclusive");
        assert!(!verdict.passed(), "接口坏了也不能当绿");
    }

    #[test]
    fn zero_is_the_only_green_count() {
        assert_eq!(from_count(Ok(0), "超出保留期的审计行"), Verdict::Pass);
        let dirty = from_count(Ok(7), "超出保留期的审计行");
        assert_eq!(dirty.as_str(), "fail");
        assert!(dirty.reason().expect("失败必须带理由").contains('7'));
    }

    /// **注册表里的门禁没跑时，账本上必须留下"没跑"而不是什么都不留。**
    #[test]
    fn an_unrun_gate_is_present_as_not_run() {
        let recorded = pending_verdicts(registry(), &BTreeMap::new());
        assert_eq!(
            recorded.len(),
            registry().len(),
            "每个已注册门禁都要有一行，哪怕一个都没跑"
        );
        for (_, verdict) in recorded {
            assert_eq!(verdict, Verdict::not_run());
            assert_eq!(verdict.reason(), Some(NOT_RUN_REASON));
        }
    }

    /// **连着几轮判不了的门禁必须被点名。**
    ///
    /// 这条判据盯的是"门禁自己失效"：它每轮都往账本里写一行 `inconclusive`，
    /// 看起来还在跑，实际每轮都进不去那条查询。判定账本在此之前是**只写的**——
    /// 没有任何东西回头读它，所以这种失效在数据上完全看不见。
    #[test]
    fn a_gate_that_never_concludes_is_named() {
        assert_eq!(gate_ledger_verdict(&[]), Verdict::Pass);
        match gate_ledger_verdict(&[("hygiene.wire_audit_retention".to_owned(), 12)]) {
            Verdict::Fail { reason } => {
                assert!(
                    reason.contains("hygiene.wire_audit_retention"),
                    "要点名是哪个门禁：{reason}"
                );
                assert!(reason.contains("12"), "要给出连着多少轮：{reason}");
            }
            other => panic!("连着判不了必须红，实际 {other:?}"),
        }
    }

    /// **"有回合在跑、语料一条都没有"必须红；没有回合时是"判不了"。**
    ///
    /// 这条门禁盯的是**写入静默停掉**：语料是 best-effort 写的，失败只 WARN，
    /// 所以它可以一声不响地停，而停掉之后别的指标全都正常——
    /// 等到要训练时才发现库里是空的。
    #[test]
    fn a_silently_stopped_corpus_writer_goes_red_not_green() {
        // 有回合、没语料：红。
        match corpus_freshness_verdict(120, 0) {
            Verdict::Fail { reason } => {
                assert!(reason.contains("120"), "理由要说清有多少回合：{reason}")
            }
            other => panic!("写入停掉必须红，实际 {other:?}"),
        }
        // 正常：绿。
        assert_eq!(corpus_freshness_verdict(120, 37), Verdict::Pass);
        // **窗口里没有产出正文的回合**：判不了，不是通过。停了一周生产会让"没有语料"
        // 看起来完全正常——这正是三态存在的理由。
        // 注意这里是"产出正文的回合"而不是"调用过模型的回合"：上线后头 8 轮全是
        // 沉默观察（模型压根没被调），拿模型调用当分母会把这种情况误判成"写入停了"。
        assert_eq!(
            corpus_freshness_verdict(0, 0),
            Verdict::no_data("窗口内没有产出可见正文的回合，语料是否在写无从判断")
        );
    }

    /// **安静期与故障在源头上就分得开。**
    ///
    /// 这条断言落在产生判定的地方（不是落库之后），所以分类错了会**当场**红，
    /// 不用等到自监控门禁在第 3 轮误报。
    #[test]
    fn quiet_periods_and_broken_gates_are_classified_at_the_source() {
        assert_eq!(
            corpus_freshness_verdict(0, 0).cause(),
            Some(InconclusiveCause::NoData),
            "没有产出正文的回合是安静期，不是故障"
        );
        assert_eq!(
            from_count(
                Err(sqlx_core::error::Error::Protocol("boom".to_owned())),
                "超出保留期的审计行"
            )
            .cause(),
            Some(InconclusiveCause::Unavailable),
            "查询失败是故障，不是安静期"
        );
        assert_eq!(
            from_count(Ok(-1), "超出保留期的审计行").cause(),
            Some(InconclusiveCause::Unavailable),
            "接口坏了也是故障"
        );
    }

    /// **一条泄露就是红，而且要分得清是哪一类。**
    ///
    /// 判据是"必须为 0"，不是"不劣化"：本仓库有过真实事故。
    /// 理由里分类是因为**去哪查取决于哪一类**：协议标记 = 解析或清洗漏了；
    /// 内部判断口吻 = 提示词或解码把思考写进了正文。
    #[test]
    fn a_single_marker_leak_is_red_and_names_its_kind() {
        assert_eq!(marker_leak_verdict(&[]), Verdict::Pass);
        let hits = vec![
            (LeakKind::Marker, "[[BUBBLE]]".to_owned(), 2),
            (LeakKind::ReasoningPhrase, "<内部判断口吻>".to_owned(), 1),
        ];
        match marker_leak_verdict(&hits) {
            Verdict::Fail { reason } => {
                assert!(reason.contains("[[BUBBLE]]×2"), "要点名并计数：{reason}");
                assert!(reason.contains("marker"), "要分类：{reason}");
                assert!(reason.contains("reasoning"), "要分类：{reason}");
                assert!(reason.contains('3'), "要给出总数：{reason}");
            }
            other => panic!("一条泄露必须红，实际 {other:?}"),
        }
    }

    /// **真库：门禁跟着数据走，红绿都能真的出现，判定也真的落库。**
    ///
    /// 这条用例盯的是整条生产者链路——"清理说了什么"不算数，"库里长什么样"才算数：
    ///
    /// 1. 清干净 → 门禁绿；
    /// 2. 塞一行超出保留期的请求审计 → 对应门禁转红，理由里带得上主题；
    /// 3. 判定落库，调用方拿得到红门禁的名字；
    /// 4. 非 `pass` 没有理由、以及未知判定拼写，都被库拒收；
    /// 5. 把超期行删掉 → 门禁自己转回绿（红不是粘住的）。
    ///
    /// 断言假设这个门禁只查超期行、且自己独占超期行——CI 是逐条 `--exact` 跑的，
    /// 这正是那个环境的前提。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn the_hygiene_gates_follow_the_data_and_record_their_verdicts() {
        use super::super::identity_store::PostgresIdentityStore;
        use super::super::memory_store::PostgresMemoryStore;
        use super::super::verifier_store;
        use chrono::Utc;
        use sqlx_postgres::PgPoolOptions;
        use std::sync::Arc;

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                // 门禁查的三张表都要真的在，否则只会拿到 Inconclusive，
                // 那样这条用例就测不到"红/绿"了。
                let identities = Arc::new(PostgresIdentityStore::new(pool.clone()));
                identities
                    .initialize_schema()
                    .await
                    .expect("identity schema");
                PostgresMemoryStore::new(Arc::clone(&identities), pool.clone())
                    .initialize_schema()
                    .await
                    .expect("memory schema");
                wire_audit::initialize_schema(&pool).await.expect("wire");
                replay_store::initialize_schema(&pool)
                    .await
                    .expect("replay");
                verifier_store::initialize_schema(&pool)
                    .await
                    .expect("verdicts");
                // 语料表也要建：缺表时那两条语料门禁会**报 Inconclusive**
                // （判不了），而 `failing` 把 Fail 与 Inconclusive 混在一起——
                // 少了这一句，用例会在"判不了"上以错误的理由变绿（踩过一次）。
                super::super::dialogue_store::initialize_schema(&pool)
                    .await
                    .expect("dialogue samples");

                let now = Utc::now();
                // 超期行的插入时刻（清表不看它，插入看）。
                let stale_at = now - Duration::days(WIRE_AUDIT_RETENTION_DAYS + 1);
                clear_audits(&pool)
                    .await
                    .expect("should clear the audit table");

                fn gate(verdicts: &[(VerifierSpec, Verdict)], wanted: &str) -> Verdict {
                    verdicts
                        .iter()
                        .find(|(spec, _)| spec.name() == wanted)
                        .map(|(_, verdict)| verdict.clone())
                        .unwrap_or_else(|| panic!("注册表里有 {wanted} 这个门禁"))
                }
                fn wire_gate(verdicts: &[(VerifierSpec, Verdict)]) -> Verdict {
                    gate(verdicts, WIRE_AUDIT_RETENTION)
                }

                assert_eq!(
                    wire_gate(&verdicts(&pool, now).await),
                    Verdict::Pass,
                    "清干净之后必须绿"
                );

                // 2. 塞一行超期数据——这正是"清理静默失效"之后库的样子。
                wire_audit::append(
                    &pool,
                    stale_at,
                    "hygiene-gate-test",
                    &wire_audit::inspect(&[], "", &[]),
                )
                .await
                .expect("should insert a stale row");

                let dirty = verdicts(&pool, now).await;
                match wire_gate(&dirty) {
                    Verdict::Fail { reason } => {
                        assert!(reason.contains("超出保留期"), "理由要能直接读懂：{reason}");
                    }
                    other => panic!("超期行还在，门禁必须红，实际 {other:?}"),
                }

                // 3. 判定落库：没通过的判定要能被调用方拿到、**带判定与理由**。
                let run_id = uuid::Uuid::new_v4();
                let (recorded, alerts) = verifier_store::append_run(&pool, now, run_id, &dirty)
                    .await
                    .expect("should record the run");
                assert_eq!(recorded as usize, dirty.len(), "注册表里每个门禁一行");
                // **判定要分开**：这一轮窗口里没有 Core 回合（那行是 31 天前的），
                // 所以语料那条是"判不了"；审计那条是真的超期行没清，是"未通过"。
                // 早先这里只比名字，两种状态混在一起——线上日志真的因此把
                // `inconclusive` 写成了"未通过"，而这个用例当时照样是绿的。
                let named: Vec<(&str, &str)> = alerts
                    .iter()
                    .map(|alert| (alert.name.as_str(), alert.verdict))
                    .collect();
                assert_eq!(
                    named,
                    vec![
                        (DIALOGUE_CORPUS_FRESH, "inconclusive"),
                        (WIRE_AUDIT_RETENTION, "fail"),
                    ],
                    "按名字有序，且『判不了』与『未通过』必须分得开"
                );
                assert!(
                    alerts.iter().all(|alert| alert.reason.is_some()),
                    "没通过的判定必须带理由：没有理由的一行在排查时等于不存在"
                );
                assert!(
                    alerts
                        .iter()
                        .find(|alert| alert.name == WIRE_AUDIT_RETENTION)
                        .is_some_and(verifier_store::GateAlert::is_failure),
                    "审计那条是真失败"
                );
                // **落库的分类要对**：语料门禁这一轮是"没数据可判"（安静的），
                // 不是"问不出去"。分错了，自监控门禁会在第 3 轮开始误报——
                // 那正是上线后真实发生过的事。断言直接读库，不看内存里的值。
                let recorded_cause: Option<String> = sqlx_core::query_scalar::query_scalar(&format!(
                    "SELECT cause FROM {} WHERE verifier = $1 ORDER BY occurred_at DESC LIMIT 1",
                    verifier_store::TABLE
                ))
                .bind(DIALOGUE_CORPUS_FRESH)
                .fetch_one(&pool)
                .await
                .expect("should read the recorded cause");
                assert_eq!(
                    recorded_cause.as_deref(),
                    Some("no_data"),
                    "语料门禁这一轮是安静期，落库必须是 no_data"
                );

                // 4. "缺字段的记录被拒收"：这两条都必须被 CHECK 挡住。
                let no_reason = query(&format!(
                    "INSERT INTO {} (occurred_at, run_id, verifier, kind, verdict, reason, checks)
                     VALUES ($1,$2,'x','invariant','fail',NULL,'c')",
                    verifier_store::TABLE
                ))
                .bind(now)
                .bind(run_id)
                .execute(&pool)
                .await;
                assert!(no_reason.is_err(), "fail 没有 reason 必须被 CHECK 拒收");

                let unknown_verdict = query(&format!(
                    "INSERT INTO {} (occurred_at, run_id, verifier, kind, verdict, reason, checks)
                     VALUES ($1,$2,'x','invariant','maybe','r','c')",
                    verifier_store::TABLE
                ))
                .bind(now)
                .bind(run_id)
                .execute(&pool)
                .await;
                assert!(unknown_verdict.is_err(), "未知判定拼写必须被 CHECK 拒收");

                // 5. P0 表清单：集合相等这条要真的认得出"少了哪几张"。
                let expected: BTreeSet<String> =
                    P0_TABLES.iter().map(|name| (*name).to_owned()).collect();
                assert_eq!(
                    present_p0_tables(&pool).await.expect("should read tables"),
                    expected,
                    "四张 P0 表都该在（建表由启动时的 initialize_schema 负责）"
                );
                assert_eq!(
                    gate(&verdicts(&pool, now).await, P0_TABLES_PRESENT),
                    Verdict::Pass
                );
                // **`failing` 分不清 Fail 与 Inconclusive**，所以这两条单独钉死：
                // 窗口里一个回合都没有 → "判不了"（不是"写入停了"，也不是"通过"）；
                // 没有语料可扫 → 泄露那条是**通过**（没有东西可漏）。
                let clean_verdicts = verdicts(&pool, now).await;
                assert!(
                    matches!(
                        gate(&clean_verdicts, DIALOGUE_CORPUS_FRESH),
                        Verdict::Inconclusive { .. }
                    ),
                    "窗口内没有回合时应当判不了，实际 {:?}",
                    gate(&clean_verdicts, DIALOGUE_CORPUS_FRESH)
                );
                assert_eq!(
                    gate(&clean_verdicts, NO_INTERNAL_MARKER_LEAK),
                    Verdict::Pass,
                    "没有语料可扫时不该报泄露"
                );
                // 换一个空 schema，同一套判据必须红，并点出缺了哪几张。
                // 用一个单连接池 + `SET search_path`：session 变量在 sqlx 的连接
                // 归还时不会被重置，而 `max_connections(1)` 保证两次查询同连接。
                // 这样不必真的 DROP 任何生产表就能验到"缺表会红"。
                let probe = PgPoolOptions::new()
                    .max_connections(1)
                    .connect(&database_url)
                    .await
                    .expect("should open the probe connection");
                query("CREATE SCHEMA IF NOT EXISTS hygiene_gate_probe")
                    .execute(&probe)
                    .await
                    .expect("should create the probe schema");
                query("SET search_path TO hygiene_gate_probe")
                    .execute(&probe)
                    .await
                    .expect("should switch schema");
                assert!(
                    present_p0_tables(&probe)
                        .await
                        .expect("should read tables")
                        .is_empty(),
                    "空 schema 里不该有 P0 表"
                );
                // 走**整条判定链**，而不是直接调 `set_equality`：
                // 直接调只能证明那个函数对，证明不了"门禁真的把观测集合接上了"。
                match gate(&verdicts(&probe, now).await, P0_TABLES_PRESENT) {
                    Verdict::Fail { reason } => {
                        assert!(
                            P0_TABLES.iter().all(|name| reason.contains(name)),
                            "缺了哪几张都要点名：{reason}"
                        );
                    }
                    other => panic!("少表必须红，实际 {other:?}"),
                }
                query("DROP SCHEMA hygiene_gate_probe")
                    .execute(&probe)
                    .await
                    .expect("should drop the probe schema");

                // 6. 把超期行拿掉 → 门禁转回绿，红不是粘住的。
                clear_audits(&pool)
                    .await
                    .expect("should clear the stale row");
                assert_eq!(
                    wire_gate(&verdicts(&pool, now).await),
                    Verdict::Pass,
                    "数据干净之后门禁要能自己转绿"
                );

                // 7. 内部标记泄露：语料里一条带标记的正文就够红。
                // 正常聊天不许被判成泄露——先把这条钉住，免得门禁变成恒红。
                insert_corpus_reply(&pool, "在的，怎么啦")
                    .await
                    .expect("should insert a clean reply");
                assert_eq!(
                    gate(&verdicts(&pool, now).await, NO_INTERNAL_MARKER_LEAK),
                    Verdict::Pass,
                    "正常聊天不该被判成泄露"
                );

                // 一条带标记的正文：必须红，并点名。
                insert_corpus_reply(&pool, "先这样[[BUBBLE]]再说")
                    .await
                    .expect("should insert a leaking reply");
                match gate(&verdicts(&pool, now).await, NO_INTERNAL_MARKER_LEAK) {
                    Verdict::Fail { reason } => {
                        assert!(reason.contains("[[BUBBLE]]"), "要点名是哪个标记：{reason}");
                    }
                    other => panic!("一条泄露必须红，实际 {other:?}"),
                }

                // 8. 门禁自己失效：**只有"问不出去"连击才算**。
                let stalled = "hygiene.this_gate_cannot_run";
                let quiet = "hygiene.this_gate_is_merely_quiet";

                // 单轮问不出去不算（库抖一下是正常的）。
                record_gate_verdict(&pool, stalled, "inconclusive", Some("unavailable"))
                    .await
                    .expect("should record one unavailable run");
                assert_eq!(
                    gate(&verdicts(&pool, now).await, GATE_LEDGER_HEALTHY),
                    Verdict::Pass,
                    "单轮判不了不该被当成失效"
                );

                // **安静期不算失效**：连着好几轮"没有数据可判"要照旧绿。
                // 这是上线后的真实误报——`dialogue_corpus_fresh` 连着三轮
                // inconclusive，原因是那几天她根本没回过话。
                for _ in 0..(LEDGER_SILENT_RUNS + 2) {
                    record_gate_verdict(&pool, quiet, "inconclusive", Some("no_data"))
                        .await
                        .expect("should record a no-data run");
                }
                assert_eq!(
                    gate(&verdicts(&pool, now).await, GATE_LEDGER_HEALTHY),
                    Verdict::Pass,
                    "连着一堆『没数据可判』不是失效，安静期本来就长这样"
                );

                // 问不出去攒到阈值 → 红，且**只点名那一个**。
                for _ in 1..LEDGER_SILENT_RUNS {
                    record_gate_verdict(&pool, stalled, "inconclusive", Some("unavailable"))
                        .await
                        .expect("should record another unavailable run");
                }
                match gate(&verdicts(&pool, now).await, GATE_LEDGER_HEALTHY) {
                    Verdict::Fail { reason } => {
                        assert!(reason.contains(stalled), "要点名问不出去的那个：{reason}");
                        assert!(!reason.contains(quiet), "安静期那个不该被连坐：{reason}");
                    }
                    other => panic!("连着问不出去必须红，实际 {other:?}"),
                }

                // 把问不出去的清掉，只剩安静期那个 → 转回绿。
                query(&format!(
                    "DELETE FROM {} WHERE verifier = $1",
                    verifier_store::TABLE
                ))
                .bind(stalled)
                .execute(&pool)
                .await
                .expect("should clear the stalled gate");
                assert_eq!(
                    gate(&verdicts(&pool, now).await, GATE_LEDGER_HEALTHY),
                    Verdict::Pass,
                    "只剩安静期那个门禁时必须是绿的"
                );

                // 9. 分母是"产出可见正文的回合"，不是"调用过模型的回合"。
                //    先清空语料：前面几步为了验泄露门禁往里塞过行，
                //    不清的话"没有语料"这个前提不成立（第一版就是这么写错的）。
                query(&format!(
                    "DELETE FROM {}",
                    super::super::dialogue_store::TABLE
                ))
                .execute(&pool)
                .await
                .expect("should clear the corpus before the denominator check");
                super::super::replay_store::insert_speak_turn_for_test(&pool, now)
                    .await
                    .expect("should record a speak turn");
                match gate(&verdicts(&pool, now).await, DIALOGUE_CORPUS_FRESH) {
                    Verdict::Fail { reason } => {
                        assert!(reason.contains("产出"), "理由要说清分母是什么：{reason}")
                    }
                    other => panic!("有正文产出却没语料必须红，实际 {other:?}"),
                }

                // 补一条语料 → 转回绿。
                insert_corpus_reply(&pool, "在的，怎么啦")
                    .await
                    .expect("should insert a corpus row");
                assert_eq!(
                    gate(&verdicts(&pool, now).await, DIALOGUE_CORPUS_FRESH),
                    Verdict::Pass,
                    "有回合也有语料就该绿"
                );
                query(&format!(
                    "DELETE FROM {}",
                    super::super::replay_store::TABLE
                ))
                .execute(&pool)
                .await
                .expect("should clear the replay fixtures");

                // 收尾：语料与那一条假门禁都不留（下一条用例看的是同一个窗口）。
                query(&format!(
                    "DELETE FROM {}",
                    super::super::dialogue_store::TABLE
                ))
                .execute(&pool)
                .await
                .expect("should clear the corpus fixtures");
                for fake in [stalled, quiet] {
                    query(&format!(
                        "DELETE FROM {} WHERE verifier = $1",
                        verifier_store::TABLE
                    ))
                    .bind(fake)
                    .execute(&pool)
                    .await
                    .expect("should clear the fixture gates");
                }
            });
    }
}
