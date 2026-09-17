use super::common::{
    MindSource, MindValidationError, SCHEMA_VERSION, normalized_key, validate_mind_text,
    validate_signed_unit, validate_unit,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::time::Duration;

mind_id!(InterestId);

/// **兴趣的两条时间尺度。**
///
/// 它们以前散在调用点里：激活度按 `6h` 衰减（`consolidation.rs` 里一个字面量），
/// 而长期好感**根本不衰减**——于是"她一直喜欢这个"只会被一次次提起顶得越来越高，
/// 再也不会回落。两条尺度分开是有道理的，各自有名字与口径：
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct InterestTuning {
    /// 激活度（"她现在多想聊这个"）的半衰期。6 小时：一次提起的热情到当天就淡了。
    pub activation_half_life: Duration,
    /// 长期好感（"她一直喜欢这个"）的半衰期。30 天：一阵子没提不等于她不再喜欢，
    /// 但半年不提也确实该回落到中性。
    pub affinity_half_life: Duration,
}

impl Default for InterestTuning {
    fn default() -> Self {
        Self {
            activation_half_life: Duration::from_secs(6 * 60 * 60),
            affinity_half_life: Duration::from_secs(30 * 24 * 60 * 60),
        }
    }
}

impl InterestTuning {
    pub fn validate(self) -> Result<(), MindValidationError> {
        for (field, value) in [
            ("activation_half_life", self.activation_half_life),
            ("affinity_half_life", self.affinity_half_life),
        ] {
            if value.is_zero() {
                return Err(MindValidationError::InvalidProposal {
                    reason: match field {
                        "activation_half_life" => "interest activation half-life must be positive",
                        _ => "interest affinity half-life must be positive",
                    },
                });
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Interest {
    id: InterestId,
    topic: String,
    topic_key: String,
    activation: f32,
    long_term_affinity: f32,
    novelty: f32,
    source: MindSource,
    last_triggered_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    version: u64,
    schema_version: u16,
}

impl Interest {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: InterestId,
        topic: impl Into<String>,
        activation: f32,
        long_term_affinity: f32,
        novelty: f32,
        source: MindSource,
        now: DateTime<Utc>,
    ) -> Result<Self, MindValidationError> {
        let topic = validate_mind_text(topic, "interest topic")?;
        let interest = Self {
            id,
            topic_key: normalized_key(&topic),
            topic,
            activation: validate_unit(activation, "interest activation")?,
            long_term_affinity: validate_unit(long_term_affinity, "interest long-term affinity")?,
            novelty: validate_unit(novelty, "interest novelty")?,
            source,
            last_triggered_at: now,
            updated_at: now,
            version: 1,
            schema_version: SCHEMA_VERSION,
        };
        interest.validate()?;
        Ok(interest)
    }

    pub fn validate(&self) -> Result<(), MindValidationError> {
        let topic = validate_mind_text(self.topic.clone(), "interest topic")?;
        if normalized_key(&topic) != self.topic_key {
            return Err(MindValidationError::InvalidProposal {
                reason: "interest topic key does not match its topic",
            });
        }
        validate_unit(self.activation, "interest activation")?;
        validate_unit(self.long_term_affinity, "interest long-term affinity")?;
        validate_unit(self.novelty, "interest novelty")?;
        if self.version == 0 {
            return Err(MindValidationError::ZeroVersion);
        }
        if self.schema_version != SCHEMA_VERSION {
            return Err(MindValidationError::InvalidProposal {
                reason: "unsupported interest schema version",
            });
        }
        if self.updated_at < self.last_triggered_at {
            return Err(MindValidationError::InvalidTimestamp {
                reason: "interest update predates its trigger",
            });
        }
        Ok(())
    }

    /// 一次激活：激活度与长期好感按证据给的量走，**novelty 朝这一次的读数移动**。
    ///
    /// `novelty_gain` 是"这一步能走多远"（`0..=1`，由证据质量决定）。它存在的理由
    /// 与另外两个增量一样：novelty 以前是**直接赋值**的——模型说"这很新"，这个兴趣
    /// 就变成全新的，一条没出处的提议能把"她早就熟得不能再熟的事"重置成刚听说。
    /// 现在它朝证据指的方向走一步，走了多远由证据定。
    pub fn activate(
        &self,
        activation_delta: f32,
        affinity_delta: f32,
        novelty: f32,
        novelty_gain: f32,
        now: DateTime<Utc>,
    ) -> Result<Self, MindValidationError> {
        validate_signed_unit(activation_delta, "interest activation delta")?;
        validate_signed_unit(affinity_delta, "interest affinity delta")?;
        validate_unit(novelty, "interest novelty")?;
        validate_unit(novelty_gain, "interest novelty gain")?;
        if now < self.updated_at {
            return Err(MindValidationError::InvalidTimestamp {
                reason: "interest activation predates stored state",
            });
        }
        let mut updated = self.clone();
        updated.activation = (updated.activation + activation_delta).clamp(0.0, 1.0);
        updated.long_term_affinity = (updated.long_term_affinity + affinity_delta).clamp(0.0, 1.0);
        updated.novelty =
            (updated.novelty + (novelty - updated.novelty) * novelty_gain).clamp(0.0, 1.0);
        updated.last_triggered_at = now;
        updated.updated_at = now;
        updated.version = updated.version.saturating_add(1);
        updated.validate()?;
        Ok(updated)
    }

    /// **随时间的衰减：激活度与 novelty 按快尺度，长期好感按慢尺度。**
    ///
    /// 长期好感以前完全不衰减，于是一个被反复提起的兴趣只会单向升高——那不是
    /// "她喜欢什么"，那是"她被提过多少次"。两档半衰期由 [`InterestTuning`] 给出。
    pub fn decay(
        &self,
        now: DateTime<Utc>,
        tuning: InterestTuning,
    ) -> Result<Self, MindValidationError> {
        tuning.validate()?;
        if now < self.updated_at {
            return Err(MindValidationError::InvalidTimestamp {
                reason: "interest decay predates stored state",
            });
        }
        let elapsed = (now - self.updated_at)
            .to_std()
            .unwrap_or_default()
            .as_secs_f64();
        let retention = |half_life: Duration| {
            (-std::f64::consts::LN_2 * elapsed / half_life.as_secs_f64()).exp() as f32
        };
        let fast = retention(tuning.activation_half_life);
        let slow = retention(tuning.affinity_half_life);
        let mut updated = self.clone();
        updated.activation *= fast;
        updated.novelty *= fast;
        updated.long_term_affinity *= slow;
        updated.updated_at = now;
        updated.version = updated.version.saturating_add(1);
        updated.validate()?;
        Ok(updated)
    }

    #[must_use]
    pub const fn id(&self) -> InterestId {
        self.id
    }

    #[must_use]
    pub fn topic(&self) -> &str {
        &self.topic
    }

    #[must_use]
    pub fn topic_key(&self) -> &str {
        &self.topic_key
    }

    #[must_use]
    pub const fn activation(&self) -> f32 {
        self.activation
    }

    #[must_use]
    pub const fn long_term_affinity(&self) -> f32 {
        self.long_term_affinity
    }

    #[must_use]
    pub const fn novelty(&self) -> f32 {
        self.novelty
    }

    #[must_use]
    pub const fn source(&self) -> MindSource {
        self.source
    }

    /// 衰减/激活该用的时间：不允许早于已存状态。
    ///
    /// 反思批次带的时间戳是"批内最后一个事件发生的时间"，可能早于这条兴趣上次被
    /// 更新的时间（之后又发生过一次激活）；而 `decay`/`activate` 都要求时间不倒流，
    /// 直接用批次时间会让整批反思因为一条兴趣而失败。
    #[must_use]
    pub fn operation_time(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        now.max(self.updated_at)
    }

    #[must_use]
    pub const fn updated_at(&self) -> DateTime<Utc> {
        self.updated_at
    }

    #[must_use]
    pub const fn version(&self) -> u64 {
        self.version
    }
}
