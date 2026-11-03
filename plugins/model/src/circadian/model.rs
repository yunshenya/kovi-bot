//! 双过程睡眠模型（Borbély 1982；Daan、Beersma & Borbély 1984）的纯逻辑部分。
//!
//! 这里不碰 QQ、配置文件、Redis，也不读系统时钟：输入是参数与时刻，输出是状态与
//! 状态转换。运行时（`super`）负责把它接到入站、主动开口与持久化上。
//!
//! # 两个过程
//!
//! - **过程 S（稳态睡眠压力）**：醒着时向上饱和地涨
//!   `S ← 1 − (1 − S)·e^(−Δt/τᵣ)`，睡着时指数回落 `S ← S·e^(−Δt/τ_d)`。
//!   社交 / 认知负荷（她处理的消息）额外把 S 往上推：`S ← S + k·(1 − S)`。
//! - **过程 C（昼夜节律）**：以本地时间为自变量、周期 24 小时的余弦
//!   `C(t) = cos(2π(t − φ)/24)`，φ 由"睡眠中点"（时型）推出，再叠加一个
//!   **每天抽一次、跨重启保留**的小相位抖动。
//!
//! # 阈值与滞回
//!
//! 上下两条阈值都随 C 摆动：`H(t) = H₀ + a·C(t)`、`L(t) = L₀ + a·C(t)`。
//! 醒着时 S 越过 `H(t) + 唤醒度` 就入睡，睡着时 S 跌破 `L(t)` 就醒来——两条线
//! 之间的距离就是滞回，所以不会在边界上来回抖。
//!
//! "唤醒度"（arousal）是一个半衰期很短的连续量：聊得正起劲时它被一条条消息
//! 推高，把入睡线往上抬，于是熬夜是自然出现的；而熬夜同时让 S 积得更高，
//! 睡着后回落到 L 需要更久，于是晚起也是自然出现的。被吵醒同样落在这个量上：
//! 被叫醒后唤醒度拉满，S 仍高，它衰减完她会再次睡去。
//!
//! # 警觉度
//!
//! 醒着时 `alertness = (H + arousal − S) / (H + arousal − L)`，截在 [0, 1]：刚睡醒
//! 接近 1，越接近入睡线越低；睡着时为 0。"困"不是另一套规则，而是警觉度低于
//! 某条线的读法（[`CircadianParams::drowsy_alertness`]）。
//!
//! # 默认参数从哪来
//!
//! τ 与阈值取自 Daan 1984 的经典拟合（τᵣ≈18.2h、τ_d≈4.2h，即半衰期约 12.6h /
//! 2.9h），H₀、a 略作下调，使无负荷时的周期落在"约 1:00 睡、9:00 醒"（年轻人
//! 常见作息）。[`PHASE_LEAD_HOURS`] 是数值标定出来的：节律峰值比睡眠中点早
//! 约 14.2 小时时，模拟出的睡眠段以中点为中心。

use chrono::{DateTime, Duration, FixedOffset, NaiveDate, Timelike, Utc};
use serde::{Deserialize, Serialize};
use std::f64::consts::{LN_2, PI};

/// 节律峰值相对睡眠中点的提前量（小时）。由数值模拟标定，见模块文档。
pub(crate) const PHASE_LEAD_HOURS: f64 = 14.2;

/// 被叫醒后唤醒度退到这以下，没睡完的那一觉就接着睡。
const RESUME_SLEEP_AROUSAL: f64 = 0.03;

/// 积分步长：一分钟。阈值穿越的误差因此不超过一分钟。
const STEP: Duration = Duration::minutes(1);

/// 停机太久时只模拟最后这么长：两天足以让 S 收敛到当天该有的位置。
const MAX_SIMULATED_GAP: Duration = Duration::hours(48);

/// 新状态的冷启动：从这么早开始模拟到现在，得到"这个钟点该有的样子"。
const COLD_START_WARMUP: Duration = Duration::hours(72);

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CircadianParams {
    /// 睡眠中点（本地小时，0..24）。时型：越大越"夜猫子"。
    pub(crate) sleep_midpoint_hour: f64,
    /// 本地时区相对 UTC 的偏移（小时）。中国无夏令时，固定偏移足够。
    pub(crate) utc_offset_hours: i32,
    /// 每日相位抖动的幅度（分钟），在 [−j, +j] 均匀抽取。
    pub(crate) daily_jitter_minutes: f64,
    pub(crate) upper_threshold: f64,
    pub(crate) lower_threshold: f64,
    pub(crate) circadian_amplitude: f64,
    /// 醒着时 S 向 1 逼近的半衰期（小时）。
    pub(crate) wake_rise_half_life_hours: f64,
    /// 睡着时 S 回落的半衰期（小时）。
    pub(crate) sleep_decay_half_life_hours: f64,
    /// 每单位负荷（一条点名/私聊消息）把 S 推向 1 的比例。
    pub(crate) load_per_message: f64,
    pub(crate) arousal_per_message: f64,
    pub(crate) arousal_cap: f64,
    pub(crate) arousal_half_life_minutes: f64,
    /// 警觉度低于它读作"困"。
    pub(crate) drowsy_alertness: f64,
}

impl Default for CircadianParams {
    fn default() -> Self {
        Self {
            sleep_midpoint_hour: 5.0,
            utc_offset_hours: 8,
            daily_jitter_minutes: 30.0,
            upper_threshold: 0.60,
            lower_threshold: 0.17,
            circadian_amplitude: 0.10,
            wake_rise_half_life_hours: 12.6,
            sleep_decay_half_life_hours: 2.9,
            load_per_message: 0.0015,
            arousal_per_message: 0.01,
            arousal_cap: 0.30,
            arousal_half_life_minutes: 20.0,
            drowsy_alertness: 0.25,
        }
    }
}

impl CircadianParams {
    fn offset(&self) -> FixedOffset {
        FixedOffset::east_opt(self.utc_offset_hours.clamp(-14, 14) * 3600)
            .unwrap_or_else(|| FixedOffset::east_opt(8 * 3600).expect("valid offset"))
    }

    /// 本地钟点（小时，含小数）。
    #[must_use]
    pub(crate) fn local_hour(&self, at: DateTime<Utc>) -> f64 {
        let local = at.with_timezone(&self.offset());
        f64::from(local.hour())
            + f64::from(local.minute()) / 60.0
            + f64::from(local.second()) / 3600.0
    }

    /// 抖动按"节律日"抽：本地时间减 12 小时后的日期，于是换日发生在中午——
    /// 她醒着的时候，而不是睡到一半相位突然跳一下。
    #[must_use]
    pub(crate) fn circadian_day(&self, at: DateTime<Utc>) -> NaiveDate {
        (at.with_timezone(&self.offset()) - Duration::hours(12)).date_naive()
    }

    /// 过程 C ∈ [−1, 1]。
    #[must_use]
    pub(crate) fn process_c(
        &self,
        at: DateTime<Utc>,
        midpoint_hour: f64,
        jitter_minutes: f64,
    ) -> f64 {
        let peak = midpoint_hour + PHASE_LEAD_HOURS + jitter_minutes / 60.0;
        (2.0 * PI * (self.local_hour(at) - peak) / 24.0).cos()
    }

    #[must_use]
    pub(crate) fn upper(&self, c: f64) -> f64 {
        self.upper_threshold + self.circadian_amplitude * c
    }

    #[must_use]
    pub(crate) fn lower(&self, c: f64) -> f64 {
        self.lower_threshold + self.circadian_amplitude * c
    }

    /// 唤醒度能把入睡线抬多高。
    ///
    /// 唤醒度（和亲近的人聊得正起劲、答应过的事、被需要）可以让她越过入睡线
    /// 继续醒着——熬夜、偶尔通宵都由它自然产生。但它的效力随睡眠压力递减：
    /// `arousal × (1 − S)/(1 − H)`，S 越接近 1 越撑不住，最后一定会睡过去。
    /// 代价完全来自动力学：S 继续涨（睡眠债带到第二天）、警觉度持续下降。
    #[must_use]
    pub(crate) fn effective_arousal(&self, arousal: f64, pressure: f64, upper: f64) -> f64 {
        arousal * ((1.0 - pressure) / (1.0 - upper).max(1e-6)).clamp(0.0, 1.0)
    }
}

/// 为什么醒来。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WakeCause {
    /// S 自然跌破下阈值。
    Rested,
    /// 被反复叫醒（结构判据，见运行时）。
    Woken,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Transition {
    FellAsleep {
        at: DateTime<Utc>,
    },
    WokeUp {
        at: DateTime<Utc>,
        cause: WakeCause,
    },
    /// 节律日结束时的相位校准（见 [`Entrainment`]）。
    PhaseUpdated {
        day: NaiveDate,
        from_midpoint: f64,
        to_midpoint: f64,
        target_midpoint: Option<f64>,
        plasticity: f64,
        evidence: f64,
    },
}

/// 相位校准的边界与可塑性。
///
/// # 机制（授时因子 / zeitgeber）
///
/// 配置里的睡眠中点只是**先验**（像小时候父母定的就寝时间），只在第一次建状态时
/// 写进 [`SleepState::midpoint_hour`]；之后它由状态自己演化：
///
/// - 白天累计"社交世界在什么时候活跃"：每条消息按她和对方的亲疏、是否被接住加权，
///   记成 24 小时圆上的一个向量（圆均值，避免 23 点与 1 点平均成 12 点）；
/// - 睡着时被叫醒的时刻同样记进去，而且权重更高——世界在那个钟点需要她醒着，
///   睡眠段于是被推离那里；
/// - 每个节律日结束时，目标中点 = 活动圆均值 + 12 小时（睡在世界最安静的那一侧），
///   中点以 `plasticity × 置信度` 的比例向目标靠拢，单日步长有上限，总偏移不超过
///   先验 ±[`Entrainment::max_shift_hours`]。
/// - 可塑性随"活过的天数"下降：`η = η₀ / (1 + days / maturation_days)`，像成长。
///
/// 没有任何自由文本或模型输出能改作息：它只从这些状态量里长出来。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Entrainment {
    pub(crate) max_shift_hours: f64,
    pub(crate) max_daily_step_minutes: f64,
    pub(crate) initial_plasticity: f64,
    pub(crate) maturation_days: f64,
    /// 一天的证据权重达到它时置信度为 1。
    pub(crate) full_confidence_weight: f64,
    /// 多日平均每天保留的比例（0.85 ⇒ 约一周的记忆）。
    pub(crate) average_retention: f64,
}

impl Default for Entrainment {
    fn default() -> Self {
        Self {
            max_shift_hours: 3.0,
            max_daily_step_minutes: 20.0,
            initial_plasticity: 0.15,
            maturation_days: 30.0,
            full_confidence_weight: 30.0,
            average_retention: 0.85,
        }
    }
}

/// 把小时差折到 (−12, 12]。
fn wrap_hours(delta: f64) -> f64 {
    let mut d = delta.rem_euclid(24.0);
    if d > 12.0 {
        d -= 24.0;
    }
    d
}

/// 需要跨重启保留的全部状态。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct SleepState {
    pub(crate) pressure: f64,
    pub(crate) asleep: bool,
    pub(crate) arousal: f64,
    pub(crate) jitter_day: NaiveDate,
    pub(crate) jitter_minutes: f64,
    pub(crate) updated_at: DateTime<Utc>,
    #[serde(default)]
    pub(crate) last_transition_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub(crate) last_wake_cause: Option<WakeCause>,
    /// 当前（学到的）睡眠中点，本地小时。
    pub(crate) midpoint_hour: f64,
    /// 先验中点：第一次建状态时的配置值，只作为偏移边界的锚。
    pub(crate) prior_midpoint_hour: f64,
    /// 已经历的节律日数（决定可塑性）。
    #[serde(default)]
    pub(crate) days_lived: u32,
    /// 当天授时因子的圆向量与总权重。
    #[serde(default)]
    pub(crate) zeitgeber_cos: f64,
    #[serde(default)]
    pub(crate) zeitgeber_sin: f64,
    #[serde(default)]
    pub(crate) zeitgeber_weight: f64,
    /// 多日滑动平均（每天衰减），相位只跟着它走：一晚通宵不该把作息带歪。
    #[serde(default)]
    pub(crate) zeitgeber_avg_cos: f64,
    #[serde(default)]
    pub(crate) zeitgeber_avg_sin: f64,
    #[serde(default)]
    pub(crate) zeitgeber_avg_weight: f64,
    /// 入睡那一刻的 S：越高说明睡前欠得越多，醒来越迷糊（睡眠惯性）。
    #[serde(default)]
    pub(crate) onset_pressure: f64,
    /// 被叫醒时这一觉还没睡完（S 仍在下阈值之上）：唤醒度退下去她就会再睡过去，
    /// 不必等 S 重新涨过入睡线——半夜被吵醒的人通常很快又睡着。
    #[serde(default)]
    pub(crate) sleep_unfinished: bool,
}

/// 某一刻的读数。
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub(crate) struct Reading {
    pub(crate) pressure: f64,
    pub(crate) circadian: f64,
    pub(crate) upper: f64,
    pub(crate) lower: f64,
    pub(crate) arousal: f64,
    pub(crate) alertness: f64,
    pub(crate) asleep: bool,
    pub(crate) drowsy: bool,
}

impl SleepState {
    /// 冷启动：从一个中性值往回模拟几天，得到"这个钟点的人该是什么状态"。
    pub(crate) fn cold_start(
        params: &CircadianParams,
        now: DateTime<Utc>,
        jitter: &mut impl FnMut() -> f64,
    ) -> Self {
        let start = now - COLD_START_WARMUP;
        let mut state = Self {
            pressure: 0.3,
            asleep: false,
            arousal: 0.0,
            jitter_day: params.circadian_day(start),
            jitter_minutes: jitter(),
            updated_at: start,
            last_transition_at: None,
            last_wake_cause: None,
            midpoint_hour: params.sleep_midpoint_hour,
            prior_midpoint_hour: params.sleep_midpoint_hour,
            days_lived: 0,
            zeitgeber_cos: 0.0,
            zeitgeber_sin: 0.0,
            zeitgeber_weight: 0.0,
            zeitgeber_avg_cos: 0.0,
            zeitgeber_avg_sin: 0.0,
            zeitgeber_avg_weight: 0.0,
            onset_pressure: 0.0,
            sleep_unfinished: false,
        };
        let _ = state.advance_unbounded(params, now, jitter);
        // 预热那几天不算"活过"：可塑性从第一天的真实经历开始降。
        state.days_lived = 0;
        state
    }

    /// 积分到 `now`，返回途中发生的转换（按时间顺序）。
    ///
    /// `jitter` 在每个新的节律日被调一次，返回当天的抖动（分钟）。
    pub(crate) fn advance(
        &mut self,
        params: &CircadianParams,
        now: DateTime<Utc>,
        jitter: &mut impl FnMut() -> f64,
    ) -> Vec<Transition> {
        if now - self.updated_at > MAX_SIMULATED_GAP {
            self.updated_at = now - MAX_SIMULATED_GAP;
        }
        self.advance_unbounded(params, now, jitter)
    }

    fn advance_unbounded(
        &mut self,
        params: &CircadianParams,
        now: DateTime<Utc>,
        jitter: &mut impl FnMut() -> f64,
    ) -> Vec<Transition> {
        let mut transitions = Vec::new();
        let tau_rise = params.wake_rise_half_life_hours.max(0.1) / LN_2;
        let tau_decay = params.sleep_decay_half_life_hours.max(0.1) / LN_2;
        let arousal_tau = params.arousal_half_life_minutes.max(0.1) / 60.0 / LN_2;
        while self.updated_at < now {
            let step = STEP.min(now - self.updated_at);
            let dt = step.num_milliseconds() as f64 / 3_600_000.0;
            let at = self.updated_at + step;
            let day = params.circadian_day(at);
            if day != self.jitter_day {
                if let Some(update) = self.entrain(self.jitter_day, &Entrainment::default()) {
                    transitions.push(update);
                }
                self.jitter_day = day;
                self.jitter_minutes = jitter();
            }
            self.arousal *= (-dt / arousal_tau).exp();
            if self.asleep {
                self.pressure *= (-dt / tau_decay).exp();
            } else {
                self.pressure = 1.0 - (1.0 - self.pressure) * (-dt / tau_rise).exp();
            }
            self.updated_at = at;
            let c = params.process_c(at, self.midpoint_hour, self.jitter_minutes);
            let upper = params.upper(c);
            let resumes = self.sleep_unfinished
                && self.arousal < RESUME_SLEEP_AROUSAL
                && self.pressure > params.lower(c);
            if !self.asleep
                && (resumes
                    || self.pressure
                        >= upper + params.effective_arousal(self.arousal, self.pressure, upper))
            {
                self.asleep = true;
                self.sleep_unfinished = false;
                self.onset_pressure = self.pressure;
                self.last_transition_at = Some(at);
                transitions.push(Transition::FellAsleep { at });
            } else if self.asleep && self.pressure <= params.lower(c) {
                self.asleep = false;
                self.last_transition_at = Some(at);
                self.last_wake_cause = Some(WakeCause::Rested);
                transitions.push(Transition::WokeUp {
                    at,
                    cause: WakeCause::Rested,
                });
            }
        }
        transitions
    }

    /// 记一个授时因子：`at` 这一刻社交世界在找她，权重 `weight`（亲疏 / 被接住 / 被叫醒）。
    pub(crate) fn record_zeitgeber(
        &mut self,
        params: &CircadianParams,
        at: DateTime<Utc>,
        weight: f64,
    ) {
        if !(weight.is_finite() && weight > 0.0) {
            return;
        }
        let angle = 2.0 * PI * params.local_hour(at) / 24.0;
        self.zeitgeber_cos += weight * angle.cos();
        self.zeitgeber_sin += weight * angle.sin();
        self.zeitgeber_weight += weight;
    }

    /// 一个节律日结束：按当天的授时因子校准相位，清空累计。
    pub(crate) fn entrain(&mut self, day: NaiveDate, rules: &Entrainment) -> Option<Transition> {
        let from = self.midpoint_hour;
        let plasticity = rules.initial_plasticity
            / (1.0 + f64::from(self.days_lived) / rules.maturation_days.max(1.0));
        let keep = rules.average_retention.clamp(0.0, 0.99);
        self.zeitgeber_avg_cos = keep * self.zeitgeber_avg_cos + self.zeitgeber_cos;
        self.zeitgeber_avg_sin = keep * self.zeitgeber_avg_sin + self.zeitgeber_sin;
        self.zeitgeber_avg_weight = keep * self.zeitgeber_avg_weight + self.zeitgeber_weight;
        // 滑动平均的有效天数约 1/(1−keep)；置信度按"平均每天"的证据算。
        let evidence = self.zeitgeber_avg_weight * (1.0 - keep);
        let resultant = self.zeitgeber_avg_cos.hypot(self.zeitgeber_avg_sin) * (1.0 - keep);
        self.days_lived = self.days_lived.saturating_add(1);
        let (cos, sin) = (self.zeitgeber_avg_cos, self.zeitgeber_avg_sin);
        self.zeitgeber_cos = 0.0;
        self.zeitgeber_sin = 0.0;
        self.zeitgeber_weight = 0.0;
        // 活动均匀铺满一天（结果向量很短）时没有方向可学。
        if evidence <= 0.0 || resultant / evidence < 0.05 {
            return Some(Transition::PhaseUpdated {
                day,
                from_midpoint: from,
                to_midpoint: from,
                target_midpoint: None,
                plasticity,
                evidence,
            });
        }
        let activity_center = (sin.atan2(cos) * 24.0 / (2.0 * PI)).rem_euclid(24.0);
        let target = (activity_center + 12.0).rem_euclid(24.0);
        let confidence = (evidence / rules.full_confidence_weight.max(1e-6)).min(1.0);
        let max_step = rules.max_daily_step_minutes / 60.0;
        let step = (plasticity * confidence * wrap_hours(target - from)).clamp(-max_step, max_step);
        let shift = wrap_hours(from + step - self.prior_midpoint_hour)
            .clamp(-rules.max_shift_hours, rules.max_shift_hours);
        self.midpoint_hour = (self.prior_midpoint_hour + shift).rem_euclid(24.0);
        Some(Transition::PhaseUpdated {
            day,
            from_midpoint: from,
            to_midpoint: self.midpoint_hour,
            target_midpoint: Some(target),
            plasticity,
            evidence,
        })
    }

    /// 醒着时处理了 `units` 单位的社交负荷。睡着时不计（那些消息她没看）。
    pub(crate) fn record_load(&mut self, params: &CircadianParams, units: f64) {
        if self.asleep || units <= 0.0 {
            return;
        }
        let keep = (1.0 - params.load_per_message.clamp(0.0, 1.0)).powf(units);
        self.pressure = 1.0 - (1.0 - self.pressure) * keep;
        self.arousal = (self.arousal + params.arousal_per_message * units).min(params.arousal_cap);
    }

    /// 被叫醒：S 不变，唤醒度拉满。它衰减完、S 仍高的话她会再睡过去。
    pub(crate) fn force_wake(
        &mut self,
        params: &CircadianParams,
        at: DateTime<Utc>,
    ) -> Option<Transition> {
        if !self.asleep {
            return None;
        }
        self.asleep = false;
        self.arousal = params.arousal_cap;
        let c = params.process_c(at, self.midpoint_hour, self.jitter_minutes);
        self.sleep_unfinished = self.pressure > params.lower(c);
        self.last_transition_at = Some(at);
        self.last_wake_cause = Some(WakeCause::Woken);
        Some(Transition::WokeUp {
            at,
            cause: WakeCause::Woken,
        })
    }

    /// 睡眠惯性：刚醒的迷糊，约 30 分钟时间常数。欠得越多（入睡时 S 越高）越重；
    /// 被叫醒时 S 本来就高，迷糊直接体现在原始警觉度里，这里不重复加。
    #[must_use]
    fn sleep_inertia(&self) -> f64 {
        let (Some(at), Some(WakeCause::Rested)) = (self.last_transition_at, self.last_wake_cause)
        else {
            return 0.0;
        };
        if self.asleep {
            return 0.0;
        }
        let minutes = (self.updated_at - at).num_seconds().max(0) as f64 / 60.0;
        let depth = ((self.onset_pressure - 0.6) * 2.0).clamp(0.1, 0.6);
        depth * (-minutes / 30.0).exp()
    }

    #[must_use]
    pub(crate) fn reading(&self, params: &CircadianParams) -> Reading {
        let c = params.process_c(self.updated_at, self.midpoint_hour, self.jitter_minutes);
        let upper = params.upper(c);
        let lower = params.lower(c);
        let alertness = if self.asleep {
            0.0
        } else {
            let top = upper + params.effective_arousal(self.arousal, self.pressure, upper);
            let raw = (top - self.pressure) / (top - lower).max(1e-6);
            (raw - self.sleep_inertia()).clamp(0.0, 1.0)
        };
        Reading {
            pressure: self.pressure,
            circadian: c,
            upper,
            lower,
            arousal: self.arousal,
            alertness,
            asleep: self.asleep,
            drowsy: !self.asleep && alertness < params.drowsy_alertness,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn params() -> CircadianParams {
        CircadianParams::default()
    }

    fn local(day: u32, hour: u32, minute: u32) -> DateTime<Utc> {
        FixedOffset::east_opt(8 * 3600)
            .unwrap()
            .with_ymd_and_hms(2026, 10, day, hour, minute, 0)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn no_jitter() -> impl FnMut() -> f64 {
        || 0.0
    }

    /// 本地小时数，0..24 之外的回绕成"凌晨 = 24+"，便于比较。
    fn night_hour(params: &CircadianParams, at: DateTime<Utc>) -> f64 {
        let h = params.local_hour(at);
        if h < 12.0 { h + 24.0 } else { h }
    }

    fn settled(params: &CircadianParams, at: DateTime<Utc>) -> SleepState {
        SleepState::cold_start(params, at, &mut no_jitter())
    }

    fn first_sleep_and_wake(
        params: &CircadianParams,
        state: &mut SleepState,
        until: DateTime<Utc>,
        mut load: impl FnMut(DateTime<Utc>) -> f64,
    ) -> (Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
        let mut slept = None;
        let mut woke = None;
        let mut at = state.updated_at;
        while at < until {
            at += Duration::minutes(1);
            for t in state.advance(params, at, &mut no_jitter()) {
                match t {
                    Transition::FellAsleep { at } if slept.is_none() => slept = Some(at),
                    Transition::WokeUp { at, .. } if slept.is_some() && woke.is_none() => {
                        woke = Some(at)
                    }
                    _ => {}
                }
            }
            let units = load(at);
            state.record_load(params, units);
        }
        (slept, woke)
    }

    #[test]
    fn falls_asleep_around_one_and_wakes_around_nine_under_normal_load() {
        let p = params();
        let mut state = settled(&p, local(20, 18, 0));
        assert!(!state.asleep, "18:00 应当醒着");
        let (slept, woke) = first_sleep_and_wake(&p, &mut state, local(21, 14, 0), |_| 0.0);
        let slept = night_hour(&p, slept.expect("夜里应当睡着"));
        let woke = p.local_hour(woke.expect("早上应当醒来"));
        assert!((24.0..=26.0).contains(&slept), "入睡 {slept}");
        assert!((8.0..=10.5).contains(&woke), "醒来 {woke}");
    }

    #[test]
    fn heavy_late_engagement_delays_sleep_and_wake() {
        let p = params();
        let mut calm = settled(&p, local(20, 18, 0));
        let mut busy = calm.clone();
        let (calm_sleep, calm_wake) =
            first_sleep_and_wake(&p, &mut calm, local(21, 16, 0), |_| 0.0);
        // 22:00 起每分钟一条点名，持续到 03:00。
        let (busy_sleep, busy_wake) = first_sleep_and_wake(&p, &mut busy, local(21, 16, 0), |at| {
            let h = night_hour(&p, at);
            if (22.0..27.0).contains(&h) { 1.0 } else { 0.0 }
        });
        assert!(busy_sleep.unwrap() > calm_sleep.unwrap() + Duration::minutes(30));
        assert!(busy_wake.unwrap() > calm_wake.unwrap() + Duration::minutes(15));
    }

    #[test]
    fn alertness_is_high_in_the_morning_and_low_before_sleep() {
        let p = params();
        let morning = settled(&p, local(21, 11, 0)).reading(&p);
        let late = settled(&p, local(21, 0, 30)).reading(&p);
        assert!(morning.alertness > 0.6, "{morning:?}");
        assert!(late.alertness < morning.alertness);
        assert!(late.drowsy || late.alertness < 0.4, "{late:?}");
        let night = settled(&p, local(21, 4, 0)).reading(&p);
        assert!(night.asleep && night.alertness == 0.0);
    }

    #[test]
    fn forced_wake_falls_back_asleep_once_arousal_fades() {
        let p = params();
        let mut state = settled(&p, local(21, 3, 0));
        assert!(state.asleep);
        assert!(state.force_wake(&p, local(21, 3, 0)).is_some());
        assert!(!state.asleep);
        let transitions = state.advance(&p, local(21, 5, 0), &mut no_jitter());
        assert!(matches!(
            transitions.first(),
            Some(Transition::FellAsleep { .. })
        ));
    }

    #[test]
    fn state_round_trips_through_json_and_continues_identically() {
        let p = params();
        let mut a = settled(&p, local(21, 2, 0));
        let mut b: SleepState = serde_json::from_str(&serde_json::to_string(&a).unwrap()).unwrap();
        a.advance(&p, local(21, 12, 0), &mut no_jitter());
        b.advance(&p, local(21, 12, 0), &mut no_jitter());
        assert_eq!(a, b);
    }

    #[test]
    fn jitter_is_drawn_once_per_circadian_day() {
        let p = params();
        let draws = std::cell::Cell::new(0);
        let mut jitter = || {
            draws.set(draws.get() + 1);
            7.0
        };
        let mut state = SleepState::cold_start(&p, local(20, 13, 0), &mut jitter);
        let before = draws.get();
        state.advance(&p, local(21, 11, 0), &mut jitter);
        assert_eq!(draws.get(), before, "中午之前不换日");
        state.advance(&p, local(21, 13, 0), &mut jitter);
        assert_eq!(draws.get(), before + 1);
        assert_eq!(state.jitter_minutes, 7.0);
    }

    #[test]
    fn later_chronotype_shifts_the_window() {
        let early = params();
        let late = CircadianParams {
            sleep_midpoint_hour: 7.0,
            ..params()
        };
        let mut a = settled(&early, local(20, 18, 0));
        let mut b = settled(&late, local(20, 18, 0));
        let (sa, _) = first_sleep_and_wake(&early, &mut a, local(21, 14, 0), |_| 0.0);
        let (sb, _) = first_sleep_and_wake(&late, &mut b, local(21, 14, 0), |_| 0.0);
        let shift = (sb.unwrap() - sa.unwrap()).num_minutes();
        assert!((90..=150).contains(&shift), "{shift}");
    }

    fn feed_day(p: &CircadianParams, state: &mut SleepState, day: u32, hours: &[u32]) {
        for &h in hours {
            for m in 0..10 {
                state.record_zeitgeber(p, local(day, h, m * 5), 1.0);
            }
        }
    }

    #[test]
    fn later_social_world_drifts_the_phase_later_slowly() {
        let p = params();
        let mut state = settled(&p, local(1, 13, 0));
        // 她的社交世界集中在 14:00–02:00（中心 20 点）⇒ 目标中点 8 点。
        let evening: Vec<u32> = (14..24).chain(0..3).collect();
        let mut after_week = 0.0;
        for day in 1..=28 {
            feed_day(&p, &mut state, day, &evening);
            state.entrain(
                NaiveDate::from_ymd_opt(2026, 10, day).unwrap(),
                &Entrainment::default(),
            );
            if day == 7 {
                after_week = state.midpoint_hour;
            }
        }
        assert!(
            after_week > 5.3 && after_week < 7.5,
            "一周只挪一点：{after_week}"
        );
        assert!(state.midpoint_hour > after_week, "{}", state.midpoint_hour);
        assert!(state.midpoint_hour <= 8.0 + 1e-9);
    }

    #[test]
    fn drift_is_bounded_by_three_hours_from_the_prior() {
        let p = params();
        let mut state = settled(&p, local(1, 13, 0));
        // 社交世界全在早上 6 点前后 ⇒ 目标中点 18 点，远超边界。
        for day in 1..=400u32 {
            for m in 0..40 {
                state.record_zeitgeber(&p, local(1, 6, 0) + Duration::minutes(m), 1.0);
            }
            state.entrain(
                NaiveDate::from_ymd_opt(2026, 1, 1).unwrap() + Duration::days(i64::from(day)),
                &Entrainment::default(),
            );
        }
        let shift = wrap_hours(state.midpoint_hour - state.prior_midpoint_hour);
        assert!((shift.abs() - 3.0).abs() < 1e-9, "{shift}");
    }

    #[test]
    fn plasticity_decreases_as_she_matures() {
        let p = params();
        let step_on = |days: u32| {
            let mut state = settled(&p, local(1, 13, 0));
            state.days_lived = days;
            feed_day(&p, &mut state, 2, &[16, 17, 18, 19, 20, 21, 22, 23]);
            state.entrain(
                NaiveDate::from_ymd_opt(2026, 10, 2).unwrap(),
                &Entrainment::default(),
            );
            wrap_hours(state.midpoint_hour - 5.0).abs()
        };
        assert!(step_on(0) > step_on(120) * 2.0);
        assert!(step_on(0) <= 20.0 / 60.0 + 1e-9);
    }

    #[test]
    fn being_woken_early_pushes_sleep_away_from_that_hour() {
        let p = params();
        let mut state = settled(&p, local(1, 13, 0));
        // 平时 10–24 点活跃，另外天天在 7 点被重重地叫醒。
        let base: Vec<u32> = (10..24).collect();
        let mut plain = state.clone();
        for day in 1..=10 {
            feed_day(&p, &mut state, day, &base);
            feed_day(&p, &mut plain, day, &base);
            state.record_zeitgeber(&p, local(day, 7, 0), 40.0);
            let d = NaiveDate::from_ymd_opt(2026, 10, day).unwrap();
            state.entrain(d, &Entrainment::default());
            plain.entrain(d, &Entrainment::default());
        }
        assert!(
            state.midpoint_hour < plain.midpoint_hour,
            "{} vs {}",
            state.midpoint_hour,
            plain.midpoint_hour
        );
    }

    #[test]
    fn learned_phase_survives_config_prior_change() {
        let p = params();
        let mut state = settled(&p, local(1, 13, 0));
        state.midpoint_hour = 6.5;
        let other = CircadianParams {
            sleep_midpoint_hour: 2.0,
            ..p
        };
        state.advance(&other, local(2, 13, 0), &mut no_jitter());
        assert!(
            (state.midpoint_hour - 6.5).abs() < 0.4,
            "配置先验不覆盖已学到的相位"
        );
    }

    /// 22:00 起每分钟一条和亲近的人的消息，直到 `until_hour`（凌晨记作 24+）。
    fn late_chat(p: &CircadianParams, until_hour: f64) -> impl FnMut(DateTime<Utc>) -> f64 + '_ {
        move |at| {
            let h = night_hour(p, at);
            if (22.0..until_hour).contains(&h) {
                1.0
            } else {
                0.0
            }
        }
    }

    #[test]
    fn engaging_chat_at_two_am_keeps_her_awake() {
        let p = params();
        let mut calm = settled(&p, local(20, 18, 0));
        let mut busy = calm.clone();
        first_sleep_and_wake(&p, &mut calm, local(21, 2, 0), |_| 0.0);
        first_sleep_and_wake(&p, &mut busy, local(21, 2, 0), late_chat(&p, 27.0));
        assert!(calm.asleep, "不聊的话两点早睡了");
        assert!(!busy.asleep, "两点还在热聊就还醒着");
        let r = busy.reading(&p);
        assert!(r.pressure > r.upper, "已经越过入睡线，是唤醒度在撑：{r:?}");
        assert!(r.alertness < 0.5, "撑着但很困：{r:?}");
    }

    #[test]
    fn after_a_late_night_she_wakes_later_and_groggier() {
        let p = params();
        let mut calm = settled(&p, local(20, 18, 0));
        let mut busy = calm.clone();
        let (_, calm_wake) = first_sleep_and_wake(&p, &mut calm, local(21, 16, 0), |_| 0.0);
        let (_, busy_wake) =
            first_sleep_and_wake(&p, &mut busy, local(21, 16, 0), late_chat(&p, 28.0));
        let (calm_wake, busy_wake) = (calm_wake.unwrap(), busy_wake.unwrap());
        assert!(
            busy_wake > calm_wake + Duration::minutes(30),
            "睡懒觉：{calm_wake} vs {busy_wake}"
        );
        let mut a = settled(&p, local(20, 18, 0));
        first_sleep_and_wake(&p, &mut a, calm_wake + Duration::minutes(10), |_| 0.0);
        let mut b = settled(&p, local(20, 18, 0));
        first_sleep_and_wake(
            &p,
            &mut b,
            busy_wake + Duration::minutes(10),
            late_chat(&p, 28.0),
        );
        assert!(
            b.reading(&p).alertness < a.reading(&p).alertness,
            "{:?} vs {:?}",
            b.reading(&p),
            a.reading(&p)
        );
    }

    #[test]
    fn she_eventually_crashes_even_if_chat_never_stops() {
        let p = params();
        let mut state = settled(&p, local(20, 18, 0));
        let (slept, _) = first_sleep_and_wake(&p, &mut state, local(21, 18, 0), |_| 1.0);
        assert!(slept.is_some(), "通宵也有尽头");
    }

    #[test]
    fn repeated_late_nights_accumulate_debt() {
        let p = params();
        let mut state = settled(&p, local(20, 18, 0));
        let mut onset = Vec::new();
        for day in 20..24 {
            first_sleep_and_wake(&p, &mut state, local(day + 1, 18, 0), late_chat(&p, 28.5));
            onset.push(state.onset_pressure);
        }
        let mut c = settled(&p, local(24, 18, 0));
        first_sleep_and_wake(&p, &mut c, local(25, 18, 0), |_| 0.0);
        assert!(
            onset.iter().all(|s| *s > c.onset_pressure),
            "{onset:?} vs {}",
            c.onset_pressure
        );
    }

    #[test]
    fn a_single_all_nighter_barely_moves_the_learned_phase() {
        let p = params();
        let mut state = settled(&p, local(1, 13, 0));
        let usual: Vec<u32> = (10..24).collect();
        for day in 1..=14 {
            feed_day(&p, &mut state, day, &usual);
            state.entrain(
                NaiveDate::from_ymd_opt(2026, 10, day).unwrap(),
                &Entrainment::default(),
            );
        }
        let before = state.midpoint_hour;
        let all_night: Vec<u32> = (10..24).chain(0..8).collect();
        for _ in 0..3 {
            feed_day(&p, &mut state, 15, &all_night);
        }
        state.entrain(
            NaiveDate::from_ymd_opt(2026, 10, 15).unwrap(),
            &Entrainment::default(),
        );
        assert!(
            wrap_hours(state.midpoint_hour - before).abs() < 10.0 / 60.0,
            "{before} -> {}",
            state.midpoint_hour
        );
    }

    #[test]
    fn long_downtime_is_bounded_and_lands_on_the_right_phase() {
        let p = params();
        let mut state = settled(&p, local(1, 12, 0));
        state.advance(&p, local(20, 4, 0), &mut no_jitter());
        assert!(state.asleep);
    }
}
