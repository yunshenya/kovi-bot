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

/// Core 存储是否可用（连接池能应答即可）。
pub(crate) async fn probe_core_storage() -> Result<(), String> {
    let Some(pool) = crate::yunxi::database::pool_ref() else {
        return Err("PostgreSQL 连接池尚未初始化".to_string());
    };
    sqlx_core::query::query("SELECT 1")
        .execute(pool)
        .await
        .map(|_| ())
        .map_err(|error| format!("PostgreSQL 存储不可用: {error}"))
}

/// 档案类记忆的条数：`person` 作用域算"用户档案"，`conversation` 作用域算"群档案"。
async fn profile_counts() -> (usize, usize) {
    let Some(pool) = crate::yunxi::database::pool_ref() else {
        return (0, 0);
    };
    let rows: Result<Vec<(String, i64)>, _> = sqlx_core::query::query(
        "SELECT scope_kind, COUNT(*) AS count FROM yunxi_memories
         WHERE kind = 'profile' GROUP BY scope_kind",
    )
    .fetch_all(pool)
    .await
    .map(|rows| {
        use sqlx_core::row::Row;
        rows.iter()
            .filter_map(|row| {
                Some((
                    row.try_get::<String, _>("scope_kind").ok()?,
                    row.try_get::<i64, _>("count").ok()?,
                ))
            })
            .collect()
    });
    let mut user = 0_usize;
    let mut group = 0_usize;
    for (kind, count) in rows.unwrap_or_default() {
        let count = usize::try_from(count.max(0)).unwrap_or(0);
        match kind.as_str() {
            "person" => user += count,
            "conversation" => group += count,
            _ => {}
        }
    }
    (user, group)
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
        }

        // 检查记忆管理器
        let memory_usage = self.check_memory_usage().await;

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

    async fn check_memory_usage(&self) -> MemoryUsage {
        let Some(store) = crate::yunxi::memory_store() else {
            return MemoryUsage::default();
        };
        let total_memories = store.memory_count().await.unwrap_or(0) as usize;
        // 档案与群档案现在是 Core 记忆的两类（`kind = 'profile'`），不再各占一张表：
        // 以前那两个数字数的是 legacy 表，Core 接管后它们会恒为 0。
        let (user_profiles, group_profiles) = profile_counts().await;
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
