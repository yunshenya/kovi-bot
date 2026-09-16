//! **她自己的人格状态**：mood / 心情强度 / 精力 / 社交信心 / 好奇心。
//!
//! 为什么是 Core 自己的一张单行表，而不是配置、也不是 `yunxi_affect_states`：
//!
//! - **不是配置**：这几个数不是静态人格。`mood_system` 每次情绪变化都会 ±1/±2 地调
//!   它们（`adjust_personality_traits`），线上那行 playful 就是这么累加到 9/9/6 的。
//!   写进配置等于把动态性冻住。
//! - **不是 `yunxi_affect_states`**：那张表是 **per-person** 的（主键 `person_id`），
//!   而"她自己此刻什么状态"是全局的——主动模块问不出"读谁的"。
//! - **不是 `yunxi_self_model`**：那是 Mind 的 traits/values 领域对象，语义不同。
//!
//! 静态人格（她是谁、怎么说话）不在这里：那是配置的 `prompt.persona`，Core 回复链路
//! 已经在读了（`core_model::insert_persona_context`）。这张表只放**会变的**那一半。
//!
//! 单行约束用 `singleton BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (singleton)` 表达：
//! 与 `yunxi_executive_meta` 同一套写法，数据库自己保证"只能有一行"。

use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};
use sqlx_core::query::query;
use sqlx_core::row::Row;
use sqlx_postgres::PgPool;

/// 她自己此刻的人格状态。字段与 `mood_system` 维护的那几个一一对应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BotPersonality {
    /// 当前情绪状态（`mood_system::Mood` 的字符串形式）。
    pub current_mood: String,
    /// 情绪强度 0..=10。
    pub mood_intensity: u8,
    /// 精力 0..=10，影响回复的积极性与主动消息的门槛。
    pub energy_level: u8,
    /// 社交信心 0..=10，影响主动聊天的频率。
    pub social_confidence: u8,
    /// 好奇心 0..=10，影响话题探索的积极性。
    pub curiosity_level: u8,
    /// 最近一次情绪变化时间。
    pub last_mood_change: DateTime<Local>,
    /// 情绪衍生的人格特征标签。
    ///
    /// 每个字段都照搬 legacy 那行，是为了让迁移**无损**：这几个标签不参与任何判据，
    /// 但它们是她此刻状态的记录，退役时没有理由把它们丢掉。
    pub personality_traits: Vec<String>,
}

impl Default for BotPersonality {
    fn default() -> Self {
        Self {
            current_mood: "neutral".to_string(),
            mood_intensity: 5,
            energy_level: 7,
            social_confidence: 6,
            curiosity_level: 8,
            last_mood_change: Local::now(),
            personality_traits: vec![
                "curious".to_string(),
                "playful".to_string(),
                "empathetic".to_string(),
                "gentle".to_string(),
            ],
        }
    }
}

impl BotPersonality {
    /// 收口到表的 CHECK 约束范围内。
    ///
    /// 情绪强度与三个水位都来自模型或漂移计算，越界会让整条写库失败（CHECK 违反），
    /// 那比夹到边界糟糕得多——她的人格状态不该因为一次越界计算就再也存不进去。
    #[must_use]
    pub fn bounded(mut self) -> Self {
        self.mood_intensity = self.mood_intensity.min(10);
        self.energy_level = self.energy_level.min(10);
        self.social_confidence = self.social_confidence.min(10);
        self.curiosity_level = self.curiosity_level.min(10);
        self.personality_traits.truncate(32);
        self
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PostgresBotStateStore {
    pool: PgPool,
}

impl PostgresBotStateStore {
    pub(crate) const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub(crate) async fn initialize_schema(&self) -> anyhow::Result<()> {
        let mut transaction = self.pool.begin().await?;
        super::schema::lock(&mut transaction).await?;
        query(
            r#"CREATE TABLE IF NOT EXISTS yunxi_bot_state (
                singleton BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (singleton),
                payload JSONB NOT NULL,
                updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            )"#,
        )
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(())
    }

    /// 用 legacy 的状态行做一次**只在表为空时生效**的初值迁移，返回是否写入。
    ///
    /// 只在空表时写：这张表一旦有值，就是 Core 自己演化的结果，旧的初值不该把它盖回去。
    /// 幂等，可重复跑。
    pub(crate) async fn seed_if_absent(&self, state: &BotPersonality) -> anyhow::Result<bool> {
        let payload = serde_json::to_value(state.clone().bounded())?;
        let affected = query(
            "INSERT INTO yunxi_bot_state (singleton, payload) VALUES (TRUE, $1)
             ON CONFLICT (singleton) DO NOTHING",
        )
        .bind(payload)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(affected > 0)
    }

    pub(crate) async fn load(&self) -> anyhow::Result<Option<BotPersonality>> {
        let Some(row) = query("SELECT payload FROM yunxi_bot_state WHERE singleton")
            .fetch_optional(&self.pool)
            .await?
        else {
            return Ok(None);
        };
        let payload: serde_json::Value = row.try_get("payload")?;
        Ok(serde_json::from_value(payload).ok())
    }

    /// 读改写一行，用行锁串行化。
    ///
    /// 为什么用 `SELECT ... FOR UPDATE` 而不是进程内锁：legacy 那套是 `Mutex` +
    /// 内存快照，多进程（多账号/多实例）下会互相覆盖；行锁把"读当前值 → 改 → 写回"
    /// 放进一个事务，谁来都串行。`Ok(None)`＝表里还没有行，调用方先 `seed_if_absent`。
    pub(crate) async fn mutate<F>(&self, mutate: F) -> anyhow::Result<Option<BotPersonality>>
    where
        F: FnOnce(BotPersonality) -> BotPersonality,
    {
        let mut transaction = self.pool.begin().await?;
        let payload: Option<serde_json::Value> = sqlx_core::query_scalar::query_scalar(
            "SELECT payload FROM yunxi_bot_state WHERE singleton FOR UPDATE",
        )
        .fetch_optional(&mut *transaction)
        .await?;
        let Some(payload) = payload else {
            transaction.rollback().await?;
            return Ok(None);
        };
        let current: BotPersonality = serde_json::from_value(payload)?;
        let next = mutate(current).bounded();
        // 时间戳由**写入方**给：`mood_system` 的漂移判定要的是"她什么时候变的"，
        // 不是"这行什么时候被写的"，两者在回填/补写时会分叉。
        query("UPDATE yunxi_bot_state SET payload = $1, updated_at = NOW() WHERE singleton")
            .bind(serde_json::to_value(&next)?)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(Some(next))
    }

    /// 迁移用：把 legacy 那行**原值**写进 Core（含 `updated_at`）。
    ///
    /// 与 `seed_if_absent` 的区别就在于"表里已经有行时怎么办"：初值只在空表时生效，
    /// 而一次性迁移必须把 legacy 的状态**搬过来**——它才是当时真实的状态。
    /// 冲突按 `updated_at` 取新者，所以重跑不会把 Core 里更新的状态推回去。
    #[allow(dead_code)] // 由离线迁移子命令调用；二进制与 lib 分开编译时 lib 侧看不到
    pub(crate) async fn upsert_from_legacy(
        &self,
        state: &BotPersonality,
        legacy_updated_at: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let payload = serde_json::to_value(state.clone().bounded())?;
        let affected = query(
            "INSERT INTO yunxi_bot_state (singleton, payload, updated_at)
             VALUES (TRUE, $1, $2)
             ON CONFLICT (singleton) DO UPDATE SET
                payload = EXCLUDED.payload,
                updated_at = EXCLUDED.updated_at
             WHERE yunxi_bot_state.updated_at < EXCLUDED.updated_at",
        )
        .bind(payload)
        .bind(legacy_updated_at)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(affected > 0)
    }

    pub(crate) async fn save(&self, state: &BotPersonality) -> anyhow::Result<()> {
        let payload = serde_json::to_value(state.clone().bounded())?;
        query(
            "INSERT INTO yunxi_bot_state (singleton, payload) VALUES (TRUE, $1)
             ON CONFLICT (singleton) DO UPDATE SET payload = EXCLUDED.payload, updated_at = NOW()",
        )
        .bind(payload)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

/// 测试注入的 store。
///
/// 生产路径永远走 `super::bot_state_store()`（进程级注册）；留这个接缝是为了让
/// "情绪更新确实落进 Core 的表"能在真库上被断言，而不必为了一个测试把整条
/// `yunxi::initialize` 拉起来。
#[cfg(test)]
static TEST_BOT_STATE_STORE: std::sync::OnceLock<PostgresBotStateStore> =
    std::sync::OnceLock::new();

/// 注入一个 store 供本进程的测试使用（重复调用只有第一次生效）。
#[cfg(test)]
pub fn install_test_store(store: PostgresBotStateStore) {
    let _ = TEST_BOT_STATE_STORE.set(store);
}

fn resolve_store() -> Option<PostgresBotStateStore> {
    #[cfg(test)]
    if let Some(store) = TEST_BOT_STATE_STORE.get() {
        return Some(store.clone());
    }
    super::bot_state_store().map(|store| (*store).clone())
}

/// 读当前的她。
///
/// 读不到就回落到 [`BotPersonality::default`]：人格状态缺失时她该"是一个状态正常的
/// 人"，而不是让每一条主动判据都失败。store 未初始化（数据库不可用）时同样回落。
pub(crate) async fn bot_state() -> BotPersonality {
    let Some(store) = resolve_store() else {
        return BotPersonality::default();
    };
    match store.load().await {
        Ok(Some(state)) => state,
        Ok(None) => BotPersonality::default(),
        Err(error) => {
            kovi::log::warn!("读取 Yunxi bot state 失败，本轮按默认人格处理: {error}");
            BotPersonality::default()
        }
    }
}

/// 读改写她的人格状态；表里还没有行时先落默认值再改。
///
/// 与 [`bot_state`] 的区别：这是**写路径**，失败必须往上抛（情绪变了却没保存，
/// 比"这次读不到"严重得多）。所以这里不用默认值掩盖错误。
pub(crate) async fn mutate_bot_state<F>(mutate: F) -> anyhow::Result<BotPersonality>
where
    F: FnOnce(BotPersonality) -> BotPersonality,
{
    let store =
        resolve_store().ok_or_else(|| anyhow::anyhow!("Yunxi bot state store 尚未初始化"))?;
    // 先确认行存在，再把 `mutate` 交给它——`mutate` 是一次性闭包，不能既试"有行"的
    // 路径、又拿它去造初值。
    if store.load().await?.is_none() {
        store.save(&BotPersonality::default()).await?;
    }
    match store.mutate(mutate).await? {
        Some(next) => Ok(next),
        // 行在这一瞬间被删掉了（只有本模块写它，理论上不会）。如实报错，
        // 不用默认值掩盖"情绪变了却没落库"。
        None => anyhow::bail!("Yunxi bot state 行不存在或已被删除"),
    }
}

/// 把 legacy 的 `BotPersonality` 投影成本表的类型。
///
/// 两套类型在 `MemoryManager` 退役前并存：`memory::BotPersonality` 参与旧表的
/// JSON 投影，这里是 Core 的权威表示。用 `From` 而不是手工搬字段，是为了让
/// "新增一个字段却忘了搬"变成编译错误。
impl From<crate::memory::BotPersonality> for BotPersonality {
    fn from(value: crate::memory::BotPersonality) -> Self {
        let crate::memory::BotPersonality {
            current_mood,
            mood_intensity,
            energy_level,
            social_confidence,
            curiosity_level,
            last_mood_change,
            personality_traits,
        } = value;
        Self {
            current_mood,
            mood_intensity,
            energy_level,
            social_confidence,
            curiosity_level,
            last_mood_change,
            personality_traits,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::BotPersonality;
    use chrono::Local;

    #[test]
    fn bounded_clamps_every_level_and_keeps_valid_values() {
        let state = BotPersonality {
            mood_intensity: 200,
            energy_level: 42,
            social_confidence: 11,
            curiosity_level: 10,
            ..BotPersonality::default()
        }
        .bounded();
        assert_eq!(state.mood_intensity, 10);
        assert_eq!(state.energy_level, 10);
        assert_eq!(state.social_confidence, 10);
        assert_eq!(state.curiosity_level, 10);
    }

    /// 默认值必须与 legacy 那套一致：迁移只搬真实数据，但"表还没建/行还没迁"时
    /// 行为也不该突然变一个人。
    #[test]
    fn defaults_match_the_legacy_baseline() {
        let state = BotPersonality::default();
        assert_eq!(state.current_mood, "neutral");
        assert_eq!(state.mood_intensity, 5);
        assert_eq!(state.energy_level, 7);
        assert_eq!(state.social_confidence, 6);
        assert_eq!(state.curiosity_level, 8);
        assert!(state.last_mood_change <= Local::now());
    }

    /// 两套类型并存期间，"新增字段忘了搬"必须是编译错误而不是静默丢字段。
    #[test]
    fn legacy_projection_carries_every_field() {
        let legacy = crate::memory::BotPersonality {
            current_mood: "playful".to_string(),
            mood_intensity: 4,
            energy_level: 9,
            social_confidence: 9,
            curiosity_level: 6,
            last_mood_change: Local::now(),
            personality_traits: vec!["curious".to_string()],
        };
        let core = BotPersonality::from(legacy);
        assert_eq!(core.current_mood, "playful");
        assert_eq!(core.mood_intensity, 4);
        assert_eq!(core.energy_level, 9);
        assert_eq!(core.social_confidence, 9);
        assert_eq!(core.curiosity_level, 6);
        assert_eq!(core.personality_traits, ["curious"]);
    }
}
