use serde::{Deserialize, Serialize};

/// 心情基线怎么慢走，以及心情句子什么时候才进提示词。
///
/// 注入账记在进程里：重启后当日次数和「这句说过了」会清零。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct MoodConfig {
    /// 同一句话的心情判断缓存多久（秒）。这段时间内相同文本不再重新判断。
    cache_ttl_secs: u64,
    /// 过期缓存最多再留多久（秒），之后从内存里清掉。不能小于 cache_ttl_secs。
    cache_retention_secs: u64,
    /// 多久没有新的心情判断（秒），才允许按钟点慢慢漂一次。
    natural_drift_after_secs: u64,
    /// 隔多久检查一次是不是已经闲置到该漂（秒）。
    natural_drift_check_secs: u64,
    /// 把握低于此值（0..=100）时，不改心情基线。
    baseline_min_confidence: u8,
    /// 关掉后每轮都带心情句子，也不再计注入次数。
    injection_gates_enabled: bool,
    /// 把握低于此值（0..=100）时，心情句子不进提示词。可以高于基线门槛。
    injection_min_confidence: u8,
    /// 相对上次入账的读数，心情强度至少变这么多才算明显变化。标签变了也算。
    injection_min_intensity_delta: u8,
    /// 精力、社交、好奇，或效价/唤醒/社交电量（按 10 分一刻）至少变这么多才算明显变化。
    injection_min_dimension_delta: u8,
    /// 每个本地日最多把心情句子放进提示词多少次。
    injection_daily_cap: u32,
}

impl MoodConfig {
    pub fn cache_ttl_secs(&self) -> u64 {
        self.cache_ttl_secs
    }

    pub fn cache_retention_secs(&self) -> u64 {
        self.cache_retention_secs
    }

    pub fn natural_drift_after_secs(&self) -> u64 {
        self.natural_drift_after_secs
    }

    pub fn natural_drift_check_secs(&self) -> u64 {
        self.natural_drift_check_secs
    }

    #[must_use]
    pub fn baseline_min_confidence(&self) -> u8 {
        self.baseline_min_confidence
    }

    #[must_use]
    pub fn injection_gates_enabled(&self) -> bool {
        self.injection_gates_enabled
    }

    #[must_use]
    pub fn injection_min_confidence(&self) -> u8 {
        self.injection_min_confidence
    }

    #[must_use]
    pub fn injection_min_intensity_delta(&self) -> u8 {
        self.injection_min_intensity_delta
    }

    #[must_use]
    pub fn injection_min_dimension_delta(&self) -> u8 {
        self.injection_min_dimension_delta
    }

    #[must_use]
    pub fn injection_daily_cap(&self) -> u32 {
        self.injection_daily_cap
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if self.cache_ttl_secs == 0
            || self.cache_retention_secs == 0
            || self.natural_drift_after_secs == 0
            || self.natural_drift_check_secs == 0
        {
            return Err(anyhow::anyhow!("mood 配置中的时间必须大于 0"));
        }
        if self.cache_retention_secs < self.cache_ttl_secs {
            return Err(anyhow::anyhow!(
                "mood.cache_retention_secs 不能小于 cache_ttl_secs"
            ));
        }
        if self.baseline_min_confidence > 100 || self.injection_min_confidence > 100 {
            return Err(anyhow::anyhow!("mood 的把握门槛必须在 0 到 100 之间"));
        }
        if self.injection_min_intensity_delta == 0 || self.injection_min_dimension_delta == 0 {
            return Err(anyhow::anyhow!(
                "mood 的明显变化门槛必须大于 0；不想拦句子就关掉 injection_gates_enabled"
            ));
        }
        if self.injection_daily_cap == 0 {
            return Err(anyhow::anyhow!(
                "mood.injection_daily_cap 必须大于 0；不想限制就关掉 injection_gates_enabled"
            ));
        }
        Ok(())
    }
}

impl Default for MoodConfig {
    fn default() -> Self {
        Self {
            cache_ttl_secs: 300,
            cache_retention_secs: 3600,
            natural_drift_after_secs: 7200,
            natural_drift_check_secs: 1800,
            baseline_min_confidence: 35,
            injection_gates_enabled: true,
            injection_min_confidence: 60,
            injection_min_intensity_delta: 2,
            injection_min_dimension_delta: 1,
            injection_daily_cap: 6,
        }
    }
}
