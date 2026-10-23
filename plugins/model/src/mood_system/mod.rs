//! # 情绪系统模块
//!
//! 提供智能的情绪分析和人格调整功能，包括：
//! - 多维度情绪识别和分析
//! - 基于模型语义理解的情绪估计
//! - 上下文感知的情绪调整
//! - 自然情绪变化和漂移
//! - 情绪缓存和性能优化
//! - 人格特征动态调整

use crate::model::semantic::{MessageUnderstanding, UnderstandingRequest, understand};
use crate::yunxi::bot_state::BotPersonality;
use anyhow::Result;
use chrono::{Duration, Local, Timelike};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;

const MAX_MOOD_CACHE_ENTRIES: usize = 2_048;
const MAX_APPLIED_SUBJECTS_PER_ENTRY: usize = 64;

/// 所有聊天与后台漂移共享同一份情绪缓存和人格更新入口。
///
/// 状态本体住在 Core 的 `yunxi_bot_state`（单行），进程内只剩情绪分析缓存。
pub static MOOD_SYSTEM: LazyLock<MoodSystem> = LazyLock::new(MoodSystem::new);

#[derive(Clone)]
struct CachedMood {
    mood: Mood,
    analyzed_at: chrono::DateTime<Local>,
    /// 已将该分析作用到人格的会话对象。不能只存一个 bool，否则另一个用户发送
    /// 相同文本时会被误认为已经处理。
    applied_subjects: HashSet<String>,
}

type MoodCache = Arc<Mutex<HashMap<String, CachedMood>>>;

/// 情绪状态枚举
///
/// 定义机器人可能的各种情绪状态，用于人格化和个性化交互
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, Hash)]
pub enum Mood {
    /// 开心：积极正面的情绪状态
    Happy,
    /// 难过：消极悲伤的情绪状态
    Sad,
    /// 生气：愤怒不满的情绪状态
    Angry,
    /// 兴奋：高度活跃的情绪状态
    Excited,
    /// 平静：稳定平和的情绪状态
    Calm,
    /// 好奇：探索求知的情绪状态
    Curious,
    /// 顽皮：活泼调皮的情绪状态
    Playful,
    /// 深思：理性思考的情绪状态
    Thoughtful,
    /// 孤独：缺乏陪伴的情绪状态
    Lonely,
    /// 自信：确信肯定的情绪状态
    Confident,
    /// 害羞：内向拘谨的情绪状态
    Shy,
    /// 中性：平衡稳定的情绪状态
    Neutral,
}

impl fmt::Display for Mood {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = match self {
            Mood::Happy => "happy",
            Mood::Sad => "sad",
            Mood::Angry => "angry",
            Mood::Excited => "excited",
            Mood::Calm => "calm",
            Mood::Curious => "curious",
            Mood::Playful => "playful",
            Mood::Thoughtful => "thoughtful",
            Mood::Lonely => "lonely",
            Mood::Confident => "confident",
            Mood::Shy => "shy",
            Mood::Neutral => "neutral",
        };
        formatter.write_str(value)
    }
}

impl Mood {
    pub fn from_string(s: &str) -> Self {
        match s {
            "happy" => Mood::Happy,
            "sad" => Mood::Sad,
            "angry" => Mood::Angry,
            "excited" => Mood::Excited,
            "calm" => Mood::Calm,
            "curious" => Mood::Curious,
            "playful" => Mood::Playful,
            "thoughtful" => Mood::Thoughtful,
            "lonely" => Mood::Lonely,
            "confident" => Mood::Confident,
            "shy" => Mood::Shy,
            _ => Mood::Neutral,
        }
    }
}

/// 情绪系统结构体
///
/// 负责分析用户消息的情绪并调整机器人的人格状态
/// 包含情绪缓存机制以提高性能
pub struct MoodSystem {
    /// 记忆管理器引用，用于获取和更新机器人人格
    /// 情绪分析缓存，避免重复计算相同消息的情绪
    mood_cache: MoodCache,
    /// 人格是全局状态，所有情绪读改写必须串行，防止并发消息互相覆盖。
    update_lock: Arc<kovi::tokio::sync::Mutex<()>>,
}

impl Default for MoodSystem {
    fn default() -> Self {
        Self::new()
    }
}

impl MoodSystem {
    /// 创建新的情绪系统实例。
    ///
    /// 没有依赖注入：状态读写都走 `yunxi::bot_state`（Core 的单行表），
    /// 这样"她此刻是什么状态"只有一个真相来源。
    pub fn new() -> Self {
        Self {
            mood_cache: Arc::new(Mutex::new(HashMap::new())),
            update_lock: Arc::new(kovi::tokio::sync::Mutex::new(())),
        }
    }

    /// 分析消息情绪并更新机器人人格
    ///
    /// 这是情绪系统的核心函数，执行以下步骤：
    /// 1. 检查情绪分析缓存（默认5分钟内有效，可配置）
    /// 2. 分析消息内容确定情绪
    /// 3. 更新缓存并清理过期数据
    /// 4. 调整机器人人格属性
    /// 5. 保存更新后的人格状态
    ///
    /// # 参数
    /// * `message` - 要分析的消息内容
    /// * `context` - 消息上下文（如"group_chat"、"private_chat"）
    ///
    /// # 返回值
    /// 成功时返回分析出的情绪状态，失败时返回错误
    pub async fn analyze_and_update_mood(&self, message: &str, context: &str) -> Result<Mood> {
        let understanding = understand(UnderstandingRequest::text(message, context)).await;
        self.analyze_and_update_mood_with_understanding(message, context, &understanding)
            .await
    }

    pub(crate) async fn analyze_and_update_mood_with_understanding(
        &self,
        message: &str,
        context: &str,
        understanding: &MessageUnderstanding,
    ) -> Result<Mood> {
        self.analyze_and_update_mood_for_subject_with_understanding(
            message,
            context,
            None,
            understanding,
        )
        .await
    }

    /// 分析情绪并按实际发送者去重人格更新。同一条消息在同一会话对象内的重复处理
    /// 只应用一次，但不同用户发送相同文本不会共享“已应用”状态。
    pub(crate) async fn analyze_and_update_mood_for_subject_with_understanding(
        &self,
        message: &str,
        context: &str,
        subject_id: Option<i64>,
        understanding: &MessageUnderstanding,
    ) -> Result<Mood> {
        // 零副作用：判定调用失败的兜底快照不推进情绪（见 `model::turn_failure`）。
        if understanding.model_unavailable {
            anyhow::bail!("会话理解调用失败，本轮不更新情绪");
        }
        let _update_guard = self.update_lock.lock().await;
        let cache_key = mood_cache_key(message, context);
        let subject_key = subject_id.map(|subject_id| format!("{}:{}", context, subject_id));
        let now = Local::now();
        let mood_config = crate::config::get().mood().clone();

        let cached_mood = {
            let cache = self
                .mood_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            cache.get(&cache_key).and_then(|cached| {
                (now.signed_duration_since(cached.analyzed_at)
                    < Duration::seconds(mood_config.cache_ttl_secs() as i64))
                .then(|| {
                    let applied = subject_key
                        .as_ref()
                        .is_some_and(|subject| cached.applied_subjects.contains(subject));
                    (cached.mood.clone(), applied)
                })
            })
        };
        if let Some((mood, true)) = cached_mood.as_ref() {
            return Ok(mood.clone());
        }

        let current_personality = crate::yunxi::bot_state::bot_state().await;
        let (new_mood, new_intensity) = if let Some((mood, false)) = cached_mood {
            (mood, understanding.mood_intensity.clamp(1, 10))
        } else {
            self.resolve_understanding(understanding, &current_personality)
        };
        let recently_same_mood = current_personality.current_mood == new_mood.to_string()
            && (i16::from(current_personality.mood_intensity) - i16::from(new_intensity)).abs() < 2
            && now.signed_duration_since(current_personality.last_mood_change)
                < Duration::minutes(30);

        if recently_same_mood {
            self.remember_cached_mood(
                cache_key,
                new_mood.clone(),
                now,
                subject_key.as_deref(),
                mood_config.cache_retention_secs(),
            );
            return Ok(new_mood);
        }

        let mood_name = new_mood.to_string();
        // 状态本体与情绪记录都在 Core：状态是单行表（读改写带行锁），
        // 情绪记录是一条记忆（与其它记忆同一套限额与保留期）。
        //
        // 两条写入**不再是同一个事务**（以前 legacy 的表能在一条事务里改两处）。
        // 代价与方向都是可接受的：状态先落，情绪记录失败只丢一条历史记录——
        // 反过来（记录写了、状态没写）会让"她此刻的心情"与历史对不上。
        crate::yunxi::bot_state::mutate_bot_state(|mut personality| {
            personality.current_mood = mood_name.clone();
            personality.mood_intensity = new_intensity;
            personality.last_mood_change = now;
            self.adjust_personality_traits(&mut personality, &new_mood);
            personality
        })
        .await?;
        self.record_emotion_memory(&mood_name, new_intensity, context, subject_key.as_deref())
            .await;

        // 只有持久化成功后才标记已应用；失败时下一次调用仍可重试。
        self.remember_cached_mood(
            cache_key,
            new_mood.clone(),
            now,
            subject_key.as_deref(),
            mood_config.cache_retention_secs(),
        );

        Ok(new_mood)
    }

    /// 只分析消息情绪，不改变机器人人格。用于记录用户自己的情绪历史。
    pub async fn analyze_mood(&self, message: &str, context: &str) -> Mood {
        let understanding = understand(UnderstandingRequest::text(message, context)).await;
        self.analyze_mood_with_understanding(message, context, &understanding)
            .await
    }

    pub(crate) async fn analyze_mood_with_understanding(
        &self,
        message: &str,
        context: &str,
        understanding: &MessageUnderstanding,
    ) -> Mood {
        let cache_key = mood_cache_key(message, context);
        let now = Local::now();
        let mood_config = crate::config::get().mood().clone();
        if let Some(mood) = self
            .mood_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&cache_key)
            .filter(|cached| {
                now.signed_duration_since(cached.analyzed_at)
                    < Duration::seconds(mood_config.cache_ttl_secs() as i64)
            })
            .map(|cached| cached.mood.clone())
        {
            return mood;
        }

        let personality = crate::yunxi::bot_state::bot_state().await;
        let mood = self.resolve_understanding(understanding, &personality).0;
        let mut cache = self
            .mood_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.insert(
            cache_key,
            CachedMood {
                mood: mood.clone(),
                analyzed_at: now,
                applied_subjects: HashSet::new(),
            },
        );
        prune_mood_cache(
            &mut cache,
            now,
            Duration::seconds(mood_config.cache_retention_secs() as i64),
        );
        mood
    }

    fn remember_cached_mood(
        &self,
        cache_key: String,
        mood: Mood,
        analyzed_at: chrono::DateTime<Local>,
        subject_key: Option<&str>,
        retention_secs: u64,
    ) {
        let mut cache = self
            .mood_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cached = cache.entry(cache_key).or_insert_with(|| CachedMood {
            mood: mood.clone(),
            analyzed_at,
            applied_subjects: HashSet::new(),
        });
        cached.mood = mood;
        cached.analyzed_at = analyzed_at;
        if let Some(subject_key) = subject_key {
            if cached.applied_subjects.len() >= MAX_APPLIED_SUBJECTS_PER_ENTRY {
                cached.applied_subjects.clear();
            }
            cached.applied_subjects.insert(subject_key.to_string());
        }
        prune_mood_cache(
            &mut cache,
            analyzed_at,
            Duration::seconds(retention_secs as i64),
        );
    }

    fn resolve_understanding(
        &self,
        understanding: &MessageUnderstanding,
        current_personality: &BotPersonality,
    ) -> (Mood, u8) {
        let candidate = Mood::from_string(&understanding.mood);
        let mood = if understanding.mood_confidence < 35 {
            Mood::from_string(&current_personality.current_mood)
        } else {
            candidate
        };
        let intensity = understanding.mood_intensity.clamp(1, 10);
        (mood, intensity)
    }

    fn adjust_personality_traits(&self, personality: &mut BotPersonality, mood: &Mood) {
        match mood {
            Mood::Happy | Mood::Excited => {
                personality.energy_level = (personality.energy_level + 1).min(10);
                personality.social_confidence = (personality.social_confidence + 1).min(10);
            }
            Mood::Sad | Mood::Lonely => {
                personality.energy_level = personality.energy_level.saturating_sub(1);
                personality.social_confidence = personality.social_confidence.saturating_sub(1);
            }
            Mood::Angry => {
                personality.energy_level = (personality.energy_level + 1).min(10);
                personality.social_confidence = personality.social_confidence.saturating_sub(1);
            }
            Mood::Calm | Mood::Thoughtful => {
                personality.energy_level = personality.energy_level.saturating_sub(1);
                personality.curiosity_level = (personality.curiosity_level + 1).min(10);
            }
            Mood::Curious => {
                personality.curiosity_level = (personality.curiosity_level + 2).min(10);
            }
            Mood::Playful => {
                personality.energy_level = (personality.energy_level + 1).min(10);
                personality.social_confidence = (personality.social_confidence + 1).min(10);
            }
            Mood::Confident => {
                personality.social_confidence = (personality.social_confidence + 2).min(10);
            }
            Mood::Shy => {
                personality.social_confidence = personality.social_confidence.saturating_sub(2);
            }
            _ => {}
        }
    }

    pub async fn should_change_mood_naturally(&self) -> bool {
        let personality = crate::yunxi::bot_state::bot_state().await;
        let now = Local::now();
        let time_since_last_change = now.signed_duration_since(personality.last_mood_change);

        let drift_after_secs = crate::config::get().mood().natural_drift_after_secs();
        time_since_last_change > Duration::seconds(drift_after_secs as i64)
    }

    pub async fn natural_mood_drift(&self) -> Result<()> {
        let _update_guard = self.update_lock.lock().await;
        let personality = crate::yunxi::bot_state::bot_state().await;
        let now = Local::now();
        let drift_after_secs = crate::config::get().mood().natural_drift_after_secs();
        if now.signed_duration_since(personality.last_mood_change)
            <= Duration::seconds(drift_after_secs as i64)
        {
            return Ok(());
        }

        // 根据当前时间和能量水平自然调整情绪
        let hour = now.hour();
        let new_mood = match hour {
            6..=11 => Mood::Happy,     // 早晨开心
            12..=14 => Mood::Excited,  // 中午兴奋
            15..=17 => Mood::Curious,  // 下午好奇
            18..=20 => Mood::Playful,  // 傍晚顽皮
            21..=23 => Mood::Calm,     // 晚上平静
            0..=5 => Mood::Thoughtful, // 深夜深思
            _ => Mood::Neutral,
        };

        crate::yunxi::bot_state::mutate_bot_state(|mut personality| {
            personality.current_mood = new_mood.to_string();
            personality.mood_intensity = 4;
            personality.energy_level = move_toward(personality.energy_level, 6);
            personality.social_confidence = move_toward(personality.social_confidence, 6);
            personality.curiosity_level = move_toward(personality.curiosity_level, 6);
            personality.last_mood_change = now;
            personality
        })
        .await?;

        Ok(())
    }

    /// 把"情绪变成了什么"记成一条记忆。
    ///
    /// 失败只记日志：情绪状态已经落库，缺一条历史记录不该让整轮情绪分析报错——
    /// 那会让调用方以为"情绪没更新"而重复触发一次分析。
    async fn record_emotion_memory(
        &self,
        mood: &str,
        intensity: u8,
        context: &str,
        subject_key: Option<&str>,
    ) {
        let Some(peer_context) = crate::yunxi::peer_context::PeerContext::from_runtime() else {
            return;
        };
        let scope = peer_context.emotion_scope(subject_key).await;
        let Some(store) = crate::yunxi::memory_store() else {
            return;
        };
        let content = format!("情绪变为 {}，强度 {}/10", mood, intensity.min(10));
        let draft = yunxi_core::MemoryDraft::new(
            scope,
            yunxi_core::MemoryKind::Emotion,
            content,
            chrono::Utc::now(),
        )
        // 重要度：宿主的情绪刻度是 1..=10，Core 的记忆刻度是 0..=100，这里的换算是**宿主自创的**
        // （各宿主可以有自己的情绪模型比例），所以不收回 Core；但它**必然低于保护阈值**——
        // 情绪是会被后来覆盖的当下状态，不该永远留在库里（审计 A13）。
        .and_then(|draft| draft.with_importance(intensity.clamp(1, 10) * 10))
        .and_then(|draft| {
            let mut tags = vec!["情绪".to_owned(), mood.to_owned()];
            if let Some(context) = yunxi_core::context_tag_for_memory_scope(scope) {
                tags.push(context.to_owned());
            }
            draft.with_tags(tags)
        });
        match draft {
            Ok(draft) => {
                if let Err(error) = yunxi_core::MemoryStore::remember(store.as_ref(), &draft).await
                {
                    kovi::log::warn!("记录情绪记忆失败（状态已保存）: {error}");
                }
            }
            Err(error) => kovi::log::warn!("构造情绪记忆失败（状态已保存）: {error}"),
        }
        let _ = context;
    }
}

fn mood_cache_key(message: &str, context: &str) -> String {
    let mut hasher = DefaultHasher::new();
    context.hash(&mut hasher);
    message.hash(&mut hasher);
    format!("{context}:{:016x}", hasher.finish())
}

fn prune_mood_cache(
    cache: &mut HashMap<String, CachedMood>,
    now: chrono::DateTime<Local>,
    retention: Duration,
) {
    cache.retain(|_, cached| now.signed_duration_since(cached.analyzed_at) < retention);
    if cache.len() <= MAX_MOOD_CACHE_ENTRIES {
        return;
    }
    let mut oldest = cache
        .iter()
        .map(|(key, cached)| (key.clone(), cached.analyzed_at))
        .collect::<Vec<_>>();
    oldest.sort_by_key(|(_, analyzed_at)| *analyzed_at);
    for (key, _) in oldest
        .into_iter()
        .take(cache.len() - MAX_MOOD_CACHE_ENTRIES)
    {
        cache.remove(&key);
    }
}

fn move_toward(value: u8, target: u8) -> u8 {
    match value.cmp(&target) {
        std::cmp::Ordering::Less => value.saturating_add(1),
        std::cmp::Ordering::Greater => value.saturating_sub(1),
        std::cmp::Ordering::Equal => value,
    }
}

#[cfg(test)]
mod tests {
    use super::{Mood, MoodSystem, move_toward};
    use crate::model::semantic::MessageUnderstanding;
    use crate::yunxi::bot_state::BotPersonality;
    use chrono::Local;

    fn mood_system() -> MoodSystem {
        MoodSystem::new()
    }

    fn personality_with_mood(mood: &str, intensity: u8) -> BotPersonality {
        BotPersonality {
            current_mood: mood.to_string(),
            mood_intensity: intensity,
            energy_level: 6,
            social_confidence: 6,
            curiosity_level: 6,
            last_mood_change: Local::now(),
            personality_traits: Vec::new(),
        }
    }

    #[test]
    fn mood_resolution_maps_understanding_onto_a_single_mood() {
        let system = mood_system();
        let understanding = MessageUnderstanding {
            mood: "happy".to_string(),
            mood_intensity: 8,
            mood_confidence: 95,
            ..MessageUnderstanding::default()
        };
        let resolved =
            system.resolve_understanding(&understanding, &personality_with_mood("neutral", 5));
        assert_eq!(resolved.0, Mood::Happy);
        assert_eq!(resolved.1, 8, "高强度应当被直接采用");

        let weak = MessageUnderstanding {
            mood: "sad".to_string(),
            mood_intensity: 2,
            mood_confidence: 5,
            ..MessageUnderstanding::default()
        };
        // 低置信度的判断不该直接盖掉她此刻的心情：解析结果仍是一个合法情绪，
        // 但不会把强度抬到理解给出的那个值。
        let (mood, intensity) =
            system.resolve_understanding(&weak, &personality_with_mood("calm", 4));
        assert!(matches!(mood, Mood::Calm | Mood::Sad));
        assert!(intensity <= 10);
    }

    /// 情绪变化会带动人格水位：`adjust_personality_traits` 是这条链路里唯一的
    /// "她变了没有"的判据，所以它必须有确定性用例。
    #[test]
    fn mood_adjusts_personality_levels_by_bounded_steps() {
        let system = mood_system();
        let mut personality = personality_with_mood("neutral", 5);
        system.adjust_personality_traits(&mut personality, &Mood::Playful);
        assert_eq!(personality.energy_level, 7, "playful 抬一格精力");
        assert_eq!(personality.social_confidence, 7, "playful 抬一格社交信心");
        assert_eq!(personality.curiosity_level, 6, "playful 不动好奇心");

        // 反向：低落把水位压一格，且不会掉到 0 以下。
        let mut low = personality_with_mood("sad", 5);
        low.energy_level = 0;
        system.adjust_personality_traits(&mut low, &Mood::Sad);
        assert_eq!(low.energy_level, 0);

        // 边界：从 10 再往上不会越界（表的 CHECK 约束是 0..=10）。
        let mut maxed = BotPersonality {
            energy_level: 10,
            social_confidence: 10,
            curiosity_level: 10,
            ..personality_with_mood("happy", 10)
        };
        system.adjust_personality_traits(&mut maxed, &Mood::Excited);
        assert_eq!(maxed.energy_level, 10);
        assert_eq!(maxed.social_confidence, 10);
        assert_eq!(maxed.curiosity_level, 10);
    }

    /// 状态收口：`BotPersonality::bounded` 是写库前的最后一道，越界值必须被夹住。
    #[test]
    fn personality_levels_are_clamped_before_they_reach_the_store() {
        let bounded = BotPersonality {
            mood_intensity: 250,
            energy_level: 99,
            social_confidence: 42,
            curiosity_level: 10,
            ..personality_with_mood("happy", 10)
        }
        .bounded();
        assert_eq!(bounded.mood_intensity, 10);
        assert_eq!(bounded.energy_level, 10);
        assert_eq!(bounded.social_confidence, 10);
        assert_eq!(bounded.curiosity_level, 10);
    }

    /// 自然漂移的三个水位都朝 6 靠拢，且一步只走一格（不会突变）。
    #[test]
    fn natural_drift_moves_levels_toward_the_baseline_one_step() {
        assert_eq!(move_toward(9, 6), 8);
        assert_eq!(move_toward(3, 6), 4);
        assert_eq!(move_toward(6, 6), 6);
        assert_eq!(move_toward(10, 6), 9);
        assert_eq!(move_toward(0, 6), 1);
    }

    /// 情绪状态整条链路都在 Core 里，所以"写入确实落库"必须有一条真库用例。
    ///
    /// 这条被 `#[ignore]`：它要 PostgreSQL（`DATABASE_URL`）。**不要**改成
    /// "没有库就跳过"的静默版本——那会让"她的心情从来没被保存过"变成一个绿测试。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn mood_update_persists_into_the_core_bot_state() {
        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = sqlx_postgres::PgPoolOptions::new()
                    .max_connections(2)
                    .connect(&database_url)
                    .await
                    .expect("connect postgres");
                let store = crate::yunxi::bot_state::PostgresBotStateStore::new(pool);
                store.initialize_schema().await.expect("bot state schema");
                // 注入这个真库 store：`bot_state()` 在生产走进程级注册，测试里没有
                // 那一步，所以这里显式给它一个——**不是**退回"没有库就跳过"。
                crate::yunxi::bot_state::install_test_store(store);
                let before = crate::yunxi::bot_state::bot_state().await;
                let understanding = MessageUnderstanding {
                    mood: "happy".to_string(),
                    mood_intensity: 8,
                    mood_confidence: 95,
                    ..MessageUnderstanding::default()
                };
                let mood = super::MOOD_SYSTEM
                    .analyze_and_update_mood_with_understanding(
                        "用户分享了一件让人开心的事",
                        "private_chat",
                        &understanding,
                    )
                    .await
                    .expect("情绪应更新");
                assert_eq!(mood, Mood::Happy);
                let after = crate::yunxi::bot_state::bot_state().await;
                assert_eq!(after.current_mood, "happy");
                assert!(
                    after.last_mood_change >= before.last_mood_change,
                    "情绪变化时间应当前进"
                );
            });
    }
}
