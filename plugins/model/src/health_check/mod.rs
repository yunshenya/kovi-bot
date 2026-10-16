//! # 健康检查模块
//!
//! 提供系统健康监控功能，包括：
//! - 记忆使用情况监控
//! - PostgreSQL 存储检查
//! - 系统状态报告
//! - 警告和错误检测

use chrono::Local;
use kovi::tokio::time::sleep;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Core 存储是否可用（连接池能应答**且那几张表真的在**）。
///
/// 为什么不是 `SELECT 1`：`SELECT 1` 只证明"连接池能应答"，证明不了表还在。
/// 表被改名、迁移写坏、或指向了一个没建过表的库时，它照样通过，而**下面每一个
/// 读数都会静默归零**（`memory_count().unwrap_or(0)`、`profile_counts` 的
/// `unwrap_or_default`），于是三条阈值判据（快照大小、记忆上限、档案数量）
/// 一条都不可能触发 —— `[HEALTH]` 会说"系统运行正常"，`#health` 会说
/// "PostgreSQL：正常 / 记忆 0 条"。一次 schema 失配就这样被展示成
/// "一个零记忆的健康系统"。
///
/// 所以这里问的是**那几张表本身**：把"表在不在"并进同一个探针，
/// 而不是留给三个读数的 `unwrap_or(0)` 去静默。
pub(crate) async fn probe_core_storage() -> Result<(), String> {
    let Some(pool) = crate::yunxi::database::pool_ref() else {
        return Err("PostgreSQL 连接池尚未初始化".to_string());
    };
    let missing: Option<String> = sqlx_core::query_scalar::query_scalar(
        "SELECT name FROM (VALUES ('yunxi_memories'), ('yunxi_memory_embeddings')) AS required(name)
          WHERE to_regclass(name) IS NULL
          LIMIT 1",
    )
    .fetch_optional(pool)
    .await
    .map_err(|error| format!("PostgreSQL 存储不可用: {error}"))?;
    match missing {
        Some(name) => Err(format!(
            "Core 记忆表缺失: {name}（读数会全部为 0，别当成空库）"
        )),
        None => Ok(()),
    }
}

/// 档案类记忆的条数：`person` 作用域算"用户档案"，`conversation` 作用域算"群档案"。
///
/// 返回 `Err` 而不是静默的 `(0, 0)`：读不到与"一条都没有"是两件事，
/// 而后者会让 `user_profiles > 1000` 这条判据永远不成立。
async fn profile_counts() -> Result<(usize, usize), String> {
    let Some(pool) = crate::yunxi::database::pool_ref() else {
        return Err("PostgreSQL 连接池尚未初始化，档案条数读不到".to_string());
    };
    let rows: Vec<(String, i64)> = sqlx_core::query::query(
        "SELECT scope_kind, COUNT(*) AS count FROM yunxi_memories
         WHERE kind = 'profile' GROUP BY scope_kind",
    )
    .fetch_all(pool)
    .await
    .map_err(|error| format!("档案条数读取失败: {error}"))?
    .iter()
    .map(|row| {
        use sqlx_core::row::Row;
        (
            row.try_get::<String, _>("scope_kind").unwrap_or_default(),
            row.try_get::<i64, _>("count").unwrap_or_default(),
        )
    })
    .collect();
    let mut user = 0_usize;
    let mut group = 0_usize;
    for (kind, count) in rows {
        let count = usize::try_from(count.max(0)).unwrap_or(0);
        match kind.as_str() {
            "person" => user += count,
            "conversation" => group += count,
            _ => {}
        }
    }
    Ok((user, group))
}

/// 「她选择了开口，但一条语料都没落下来」——`DIALOGUE_CORPUS_FRESH` 的**便宜代理**。
///
/// 那条门禁只在**维护轮**里跑，而维护轮是 `maintenance_interval_secs = 86400`
/// （一天一次）；`[HEALTH]` 是五分钟一次。同样是"她不说话了"，
/// 一个三天响 2~3 次、一个一天响 1440 次——**信号密度差三个数量级，故障就被淹掉了**。
///
/// 完整门禁要扫两万行语料窗口才分得清"安静期"与"写入停掉"；这里只要两个 COUNT：
/// 窗口内 `chosen_action = 'speak'` 的回合数（她**决定**要说话）与语料行数
/// （真的写下来了）。**判据是两者的差**——只有她本来该说话却一条都没落下来时才响，
/// 所以凌晨没人聊天不会误报。
///
/// 它**不替代**那条门禁：完整判据仍在维护轮里，账本仍是权威。这一条只为把
/// "写入停了"这件事从"一天一次"提前到"五分钟一次"。
const SILENT_WHILE_SPEAKING_WINDOW_MINUTES: i64 = 30;
/// 窗口内至少这么多轮"她选择开口"，才够说"本该有语料"。2 而不是 1：
/// 单一一轮落空可能是去重、并发或一次失败的发送，不值得报错。
const SILENT_WHILE_SPEAKING_MIN_TURNS: i64 = 2;

/// 判据本身（纯函数，便于变异验证）：她决定了开口，语料却一条都没有。
fn silent_while_speaking(speak_turns: i64, corpus_rows: i64) -> Option<String> {
    if speak_turns < SILENT_WHILE_SPEAKING_MIN_TURNS || corpus_rows > 0 {
        return None;
    }
    Some(format!(
        "最近 {} 分钟里有 {} 轮她选择了开口，但对话语料一条都没写下来——\
         写入很可能已经停掉（完整判据见维护轮的门禁 hygiene.dialogue_corpus_fresh）",
        SILENT_WHILE_SPEAKING_WINDOW_MINUTES, speak_turns
    ))
}

/// 两个计数共用的窗口表达式。
///
/// **抽成常量是为了让回归用例跑与生产逐字相同的那段 SQL**，而不是在用例里抄一遍
/// ——抄一遍的话，将来有人把生产改回 `$1`，用例照样绿。
///
/// `$1::int` 这个 cast 不能省：sqlx 把 `i64` 绑成 `bigint`，而
/// `make_interval(mins => …)` **没有 bigint 重载**。2026-09-25 这一格真的漏出去过，
/// 真机上每 5 分钟一条 `function make_interval(mins => bigint) does not exist`；
/// 而本机当时用**字面量** `30`（int）验过，所以没复现——
/// **字面量能过，不代表绑参能过。**
const HEALTH_WINDOW_CUTOFF: &str = "now() - make_interval(mins => $1::int)";

/// 两个便宜的计数。任一失败都返回 `Err`（判不了 ≠ 通过）。
async fn speaking_but_silent_counts() -> Result<(i64, i64), String> {
    let Some(pool) = crate::yunxi::database::pool_ref() else {
        return Err("PostgreSQL 连接池尚未初始化，说话与语料的计数读不到".to_string());
    };
    let speak_turns: i64 = sqlx_core::query_scalar::query_scalar(&format!(
        "SELECT COUNT(*) FROM yunxi_turn_replays
          WHERE chosen_action = 'speak' AND occurred_at > {HEALTH_WINDOW_CUTOFF}"
    ))
    .bind(SILENT_WHILE_SPEAKING_WINDOW_MINUTES)
    .fetch_one(pool)
    .await
    .map_err(|error| format!("「她选择开口」的轮次计数失败: {error}"))?;
    let corpus_rows: i64 = sqlx_core::query_scalar::query_scalar(&format!(
        "SELECT COUNT(*) FROM yunxi_dialogue_samples
          WHERE purpose = '{}' AND occurred_at > {HEALTH_WINDOW_CUTOFF}",
        crate::yunxi::dialogue_store::CORE_TURN_PURPOSE,
    ))
    .bind(SILENT_WHILE_SPEAKING_WINDOW_MINUTES)
    .fetch_one(pool)
    .await
    .map_err(|error| format!("对话语料计数失败: {error}"))?;
    Ok((speak_turns, corpus_rows))
}

/// 健康状态结构体
///
/// 包含系统的整体健康状态信息
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct HealthStatus {
    /// 系统是否健康
    pub is_healthy: bool,
    /// 内存使用情况
    pub memory_usage: MemoryUsage,
    /// 最后检查时间
    pub last_check: chrono::DateTime<Local>,
    /// 错误列表
    pub errors: Vec<String>,
    /// 警告列表
    pub warnings: Vec<String>,
}

/// 内存使用情况结构体
///
/// 记录各种类型记忆的使用情况
#[derive(Debug, Default, Serialize, Deserialize, Clone)]
pub struct MemoryUsage {
    /// 总记忆数量
    pub total_memories: usize,
    /// 用户档案数量
    pub user_profiles: usize,
    /// 群组档案数量
    pub group_profiles: usize,
    /// 当前记忆快照大小（字节）
    pub storage_size_bytes: u64,
}

/// 健康检查器。
///
/// 没有依赖注入：读数全部来自 Core（`yunxi::memory_store` / 连接池）。
/// 它原先持有 `MemoryManager` 只为拿"内存快照有多少条"——而真相在库里。
#[derive(Default)]
pub struct HealthChecker {
    last_health_status: Option<HealthStatus>,
}

impl HealthChecker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn check_health(&mut self) -> HealthStatus {
        let mut errors = Vec::new();
        let mut warnings = Vec::new();
        if let Err(error) = probe_core_storage().await {
            errors.push(error);
        }

        let server_config = crate::config::get().server_config().clone();
        if !server_config.enabled() {
            warnings.push("外部对话模型已禁用，当前依赖本地 Intrinsic/确定性能力".to_string());
        } else if server_config.requires_auth() && server_config.resolved_api_key().is_none() {
            errors.push(server_config.missing_api_key_message());
        } else if let Some(outage) = crate::model::provider_health::outage() {
            // **「密钥字符串在不在」和「密钥还能不能用」是两件事。**
            //
            // 2026-09-23 起生产上模型账户余额转负，上游对每一次调用回 HTTP 402；
            // 而上面那一支只检查环境变量里有没有字符串——它有，于是这里每 5 分钟
            // 照旧报「系统运行正常」，连报了近两天。判据因此换成**观测到的结果**：
            // 只要网关那边连续三次终态失败且此后没有一次成功，这里就报不可用。
            //
            // 用观测而不是主动探一次网络：一是零额外开销，二是探测成功≠对话可用
            //（限额、模型下线、请求体被拒都探不出来），三是不把健康循环绑在网络状态上。
            errors.push(outage.summary());
        }

        // 检查记忆管理器
        let memory_usage = self.check_memory_usage(&mut errors).await;

        // 检查记忆快照大小（`yunxi_memories` + `yunxi_memory_embeddings` 两张表）。
        //
        // **阈值 64 MB 是量出来的，不是拍的**（2026-09-24）：
        // 生产上 30 天保留期（`memory.retention_days = 30`）下的稳态大约是
        // 2988 条记忆 → 记忆表 1.7 MB + 向量表 9.1 MB ≈ **11 MB**。
        // 原先的 10 MB 阈值**低于这个稳态** ⇒ 它每 6 分钟报一次（实测 6 小时 74 次），
        // 而"建议清理"还是错的建议——保留期已经在管这件事了。
        // 长期红着的告警会让人习惯性忽略它（§7.2 担心的正是这个），所以按稳态定阈值：
        // 64 MB ≈ 稳态的 6 倍，真出现异常增长时它照样会响，而那才是它该响的时候。
        const MEMORY_SNAPSHOT_WARN_BYTES: u64 = 64 * 1024 * 1024;
        if memory_usage.storage_size_bytes > MEMORY_SNAPSHOT_WARN_BYTES {
            warnings.push(format!(
                "记忆快照 {} MB 超过 {} MB（稳态约 11 MB；先看保留期与增长曲线，再决定要不要清理）",
                memory_usage.storage_size_bytes / (1024 * 1024),
                MEMORY_SNAPSHOT_WARN_BYTES / (1024 * 1024),
            ));
        }

        // 「她选择了开口，语料却没落下来」——五分钟一次的便宜代理（理由见函数文档）。
        match speaking_but_silent_counts().await {
            Ok((speak_turns, corpus_rows)) => {
                if let Some(message) = silent_while_speaking(speak_turns, corpus_rows) {
                    errors.push(message);
                }
            }
            // 判不了就报出来，不当作通过——与那三条记忆读数同一条口径。
            Err(error) => errors.push(error),
        }

        // 检查记忆数量
        let max_entries = crate::config::get().memory().max_entries();
        if memory_usage.total_memories > max_entries {
            errors.push(format!(
                "记忆数量 {} 超过配置上限 {}",
                memory_usage.total_memories, max_entries
            ));
        }

        // 检查用户档案数量
        if memory_usage.user_profiles > 1000 {
            warnings.push("用户档案数量过多".to_string());
        }

        let is_healthy = errors.is_empty();

        let status = HealthStatus {
            is_healthy,
            memory_usage,
            last_check: Local::now(),
            errors,
            warnings,
        };

        self.last_health_status = Some(status.clone());
        status
    }

    /// 记忆读数。**读不到就报错，不要报 0**。
    ///
    /// 三个读数原先全都在失败时静默归零（`unwrap_or(0)` / `unwrap_or_default()`），
    /// 于是"读不到"与"一条都没有"在健康检查里长得一模一样：三条阈值判据一条都不可能
    /// 触发，`[HEALTH]` 照旧说"系统运行正常"。这与"密钥字符串在不在"那一支是同一个病
    /// ——把"我查得到一个值"当成了"这个子系统是好的"。
    async fn check_memory_usage(&self, errors: &mut Vec<String>) -> MemoryUsage {
        let Some(store) = crate::yunxi::memory_store() else {
            errors.push("Core 记忆存储未初始化，记忆读数为空".to_string());
            return MemoryUsage::default();
        };
        let total_memories = match store.memory_count().await {
            Ok(count) => usize::try_from(count).unwrap_or(usize::MAX),
            Err(error) => {
                errors.push(format!("记忆条数读取失败: {error}"));
                0
            }
        };
        // 档案与群档案现在是 Core 记忆的两类（`kind = 'profile'`），不再各占一张表：
        // 以前那两个数字数的是 legacy 表，Core 接管后它们会恒为 0。
        let (user_profiles, group_profiles) = match profile_counts().await {
            Ok(counts) => counts,
            Err(error) => {
                errors.push(error);
                (0, 0)
            }
        };
        MemoryUsage {
            total_memories,
            user_profiles,
            group_profiles,
            storage_size_bytes: store.storage_size_bytes().await,
        }
    }

    pub async fn start_health_monitoring(&mut self) {
        loop {
            let health_status = self.check_health().await;

            if !health_status.is_healthy {
                eprintln!("[HEALTH] 系统健康检查发现问题:");
                for error in &health_status.errors {
                    eprintln!("[HEALTH] 错误: {}", error);
                }
            }

            if !health_status.warnings.is_empty() {
                println!("[HEALTH] 系统警告:");
                for warning in &health_status.warnings {
                    println!("[HEALTH] 警告: {}", warning);
                }
            }

            if health_status.is_healthy && health_status.warnings.is_empty() {
                println!("[HEALTH] 系统运行正常");
            }

            // 每5分钟检查一次
            sleep(Duration::from_secs(300)).await;
        }
    }

    pub fn get_last_health_status(&self) -> Option<&HealthStatus> {
        self.last_health_status.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **「她选择了开口、语料却没落下来」这条判据的边界。**
    ///
    /// 它是一天一次那条门禁的**便宜代理**，所以两边都得钉住：
    /// 该响的时候响（写入停了），不该响的时候不响（凌晨没人聊天、
    /// 只有一两轮落空）。误报的代价不是"多一行日志"——`is_healthy=false` 会一路
    /// 传到 `#health` 与后台概览页，长期误报会让人习惯性忽略它。
    ///
    /// 变异对照（三处，各对应一段）：
    /// ① `corpus_rows > 0` 那一支删掉 ⇒ 第二段红；
    /// ② 阈值改成 `<= 0`（一轮落空就报）⇒ 第三段红；
    /// ③ 判据取反（`corpus_rows == 0` 当成正常）⇒ 第一段红。
    #[test]
    fn speaking_but_writing_nothing_is_the_only_case_that_reports() {
        // 一段：她开口了、语料却在掉——这正是"写入停掉"的形状，必须报。
        let reported = silent_while_speaking(3, 0).expect("她开口了却一条语料都没有，必须报出来");
        assert!(
            reported.contains("3 轮"),
            "报告里要带上有多少轮，否则没法判断严重程度：{reported}"
        );
        assert!(
            reported.contains("dialogue_corpus_fresh"),
            "要指向那条权威判据，读的人才知道去哪看完整的：{reported}"
        );

        // 二段：只要有语料落下来，就不该报（哪怕她一开口就写）。
        assert_eq!(silent_while_speaking(9, 1), None);

        // 三段：**安静期不报。** 窗口里只有一两轮"她选择开口"时，
        // 落空可能是去重、并发或一次失败的发送——那是噪声，不是故障。
        assert_eq!(silent_while_speaking(0, 0), None, "没人说话时不该报");
        // **阈值用字面量钉，不要拿 `MIN_TURNS - 1` 去比。**
        // 第一版就是这么写的，于是把阈值从 2 改成 1 时，`MIN_TURNS - 1` 跟着变成 0，
        // 断言照样通过——**自指的断言等于没断言**（变异 M2 当场抓住）。
        assert_eq!(
            silent_while_speaking(1, 0),
            None,
            "窗口里只有一轮落空是噪声，不是故障"
        );
        assert!(
            silent_while_speaking(2, 0).is_some(),
            "两轮都落空就该报；否则这条代理永远不会响"
        );
    }

    /// **真库回归：那段窗口表达式必须能在「绑参」通道上解析。**
    ///
    /// 2026-09-25 这一格真的漏出去过：`make_interval(mins => $1)` 里的 `$1` 被 sqlx
    /// 绑成 **bigint**，而 `make_interval` 没有那个重载 ⇒ 真机每 5 分钟一条
    /// `function make_interval(mins => bigint) does not exist`。
    /// 本机当时用**字面量** `30`（int）验过，所以没复现——**字面量能过不代表绑参能过**。
    ///
    /// 跑的是**生产那个常量本身**（不是在这里抄一遍 SQL）：谁把它改回 `$1`，
    /// 这条就红。刻意不碰任何表——`now() - …` 不需要 schema，
    /// 所以在 CI 的干净库上也能跑（§1.0：本地开发库建满了表，CI 是干净库）。
    ///
    /// 变异对照：把 `HEALTH_WINDOW_CUTOFF` 里的 `$1::int` 改回 `$1` ⇒ 这条红。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn the_health_window_expression_resolves_with_a_bound_parameter() {
        use sqlx_core::query_scalar::query_scalar;
        use sqlx_postgres::PgPoolOptions;
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(2)
                    .connect(&database_url)
                    .await
                    .expect("应能连上 PostgreSQL");
                // 用**与生产同形的比较式**（生产是 `occurred_at > 这段表达式`），
                // 而且刻意选 bool 作返回类型：第一版写的是 `SELECT now() - …`
                // 配 `DateTime<Utc>`，Postgres 报的是 INTERVAL 不匹配——
                // 那是**我写错了断言的类型**，不是表达式的问题。
                let sql = format!("SELECT now() > {HEALTH_WINDOW_CUTOFF}");
                let within_window: bool = query_scalar::<_, bool>(&sql)
                    .bind(SILENT_WHILE_SPEAKING_WINDOW_MINUTES)
                    .fetch_one(&pool)
                    .await
                    .expect(
                        "绑参通道必须能解析这段窗口表达式；\
                         报 `function make_interval(mins => bigint) does not exist` \
                         就说明那个 `::int` 被改回没了",
                    );
                assert!(
                    within_window,
                    "`now()` 当然落在「{} 分钟窗口」之内",
                    SILENT_WHILE_SPEAKING_WINDOW_MINUTES
                );
            });
    }
}
