//! 心情注入纪律：四道闸，以及基线每次最多走判断差值的三分之一。
//!
//! 想法来自「先判断、再决定要不要把心情说进提示词」，这里是按芸汐现有的
//! 心情基线 / 人格水位重写的，不是任何外部插件的移植。
//!
//! 闸门只决定**句子进不进提示词**。基线怎么慢走是另一条纯函数。
//! 情绪维度（精力、社交、好奇，以及已经分开的效价/唤醒）可以一次跨过
//! 「明显变化」；心情强度本身仍被三分之一卡住。

use serde::{Deserialize, Serialize};

/// 这一轮是谁开的头。调用方按回合来源传入，不从正文里猜。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum MoodOrigin {
    /// 对方在说话。
    #[default]
    User,
    /// 她自己要开口，不是被人派活。
    SpeakUp,
    /// 她自己到点的兴趣，不是用户交办的任务。
    ///
    /// 现在没有兴趣日程会自动走到这里。调用方已经知道这一轮是她自己的定时兴趣时，
    /// 用 [`super::with_origin`] 传入。提醒和用户交办的任务不要用这个。
    #[allow(dead_code)] // 没有兴趣日程调用方；误接到提醒上会把交办读成她自己的兴致。
    ScheduledHobby,
}

/// 判断模型该按哪种口径看这一轮。
#[must_use]
pub(crate) fn judge_framing(origin: MoodOrigin) -> &'static str {
    match origin {
        MoodOrigin::User => {
            "这一轮是对方在说话。心情只反映这句话怎样影响她自己，不要理解成有人派她去干活。"
        }
        MoodOrigin::SpeakUp => {
            "这一轮是她自己想开口，不是被叫醒，也不是被派去干活。心情只反映她想说、惦记或轻松的那一点。"
        }
        MoodOrigin::ScheduledHobby => {
            "这一轮是她自己到点的兴趣，不是用户交办的任务。心情只反映她做这件事时的兴致，不要写成被分配了工作。"
        }
    }
}

/// 心情句子进提示词时附上的一句口径，避免主动开口被读成「被分配了工作」。
#[must_use]
pub(crate) fn injection_clause(origin: MoodOrigin) -> &'static str {
    match origin {
        MoodOrigin::User => "这只影响语气，不是要完成的任务",
        MoodOrigin::SpeakUp => "这是她自己想开口，不是被人派了活",
        MoodOrigin::ScheduledHobby => "这是她自己的定时兴趣，不是交办的任务",
    }
}

/// 有符号差值里，最多留下三分之一，向零截断。
///
/// `|delta| < 3` 时这一轮基线不动。下一次判断仍可以再走。
#[must_use]
pub(crate) fn third_of_delta(delta: i32) -> i32 {
    delta / 3
}

/// 心情强度从 `current` 走向 `judged`，一步不超过差值的三分之一。
#[must_use]
pub(crate) fn step_baseline(current: u8, judged: u8) -> u8 {
    let current = i32::from(current.min(10));
    let judged = i32::from(judged.min(10));
    let next = current + third_of_delta(judged - current);
    next.clamp(0, 10) as u8
}

/// 注入闸的旋钮。数值含义见 `[mood]` 配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GatePolicy {
    pub enabled: bool,
    pub min_confidence: u8,
    pub min_intensity_delta: u8,
    pub min_dimension_delta: u8,
    pub daily_cap: u32,
}

impl Default for GatePolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            min_confidence: 60,
            min_intensity_delta: 2,
            min_dimension_delta: 1,
            daily_cap: 6,
        }
    }
}

/// 拿来比「变没变」的一份读数。心情是基线，其余是可以走得更快的维度。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MoodAxes {
    pub mood: String,
    pub intensity: u8,
    pub energy: u8,
    pub social: u8,
    pub curiosity: u8,
    pub valence_centi: i16,
    pub arousal_centi: i16,
    pub social_energy_centi: i16,
    pub affect_known: bool,
}

impl Default for MoodAxes {
    fn default() -> Self {
        Self::resting()
    }
}

impl MoodAxes {
    /// 与 [`crate::yunxi::bot_state::BotPersonality`] 的默认水位对齐。
    /// 没有历史观察时，就拿这份当比较起点，避免一开机就把出厂状态说一遍。
    #[must_use]
    pub(crate) fn resting() -> Self {
        Self {
            mood: "neutral".to_owned(),
            intensity: 5,
            energy: 7,
            social: 6,
            curiosity: 8,
            valence_centi: 0,
            arousal_centi: 0,
            social_energy_centi: 100,
            affect_known: false,
        }
    }

    #[must_use]
    pub(crate) fn signature(&self) -> String {
        format!(
            "{}|i{}|e{}|s{}|c{}|v{}|a{}|g{}|k{}",
            self.mood,
            self.intensity,
            self.energy,
            self.social,
            self.curiosity,
            self.valence_centi,
            self.arousal_centi,
            self.social_energy_centi,
            u8::from(self.affect_known),
        )
    }
}

/// 注入账的形状。宿主把它放在进程内存里，重启后当日次数和「说过一次」会清零。
/// 进程内的回合记号不在这里。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub(crate) struct MoodInjectionLedger {
    #[serde(default)]
    pub day: String,
    #[serde(default)]
    pub count: u32,
    #[serde(default)]
    pub spoken_signature: String,
    /// 上次已经「入账」的读数。空表示还没说过，比较起点用静息值。
    #[serde(default)]
    pub observed: Option<MoodAxes>,
}

/// 闸门加上同一回合可以重复带上同一句的记号。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct InjectionState {
    pub ledger: MoodInjectionLedger,
    pub spoken_nonce: u64,
}

/// 这一次要不要把心情/情绪句子放进提示词。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GateDecision {
    /// 放进提示词。
    Speak,
    /// 不放。
    Quiet,
}

/// 四道闸：把握、明显变化、每日上限、同一变化只说一次。
///
/// `nonce` 相同且非 0 时，同一变化可以在这一回合的另一段提示里再出现一次，
/// 但每日计数只加一。
#[must_use]
pub(crate) fn decide(
    state: &InjectionState,
    axes: &MoodAxes,
    confidence: u8,
    today: &str,
    nonce: u64,
    policy: &GatePolicy,
) -> (GateDecision, InjectionState) {
    if !policy.enabled {
        return (GateDecision::Speak, state.clone());
    }

    let mut next = state.clone();
    if next.ledger.day != today {
        next.ledger.day = today.to_owned();
        next.ledger.count = 0;
    }

    let signature = axes.signature();
    if nonce != 0
        && nonce == next.spoken_nonce
        && !next.ledger.spoken_signature.is_empty()
        && signature == next.ledger.spoken_signature
    {
        return (GateDecision::Speak, next);
    }

    if confidence < policy.min_confidence {
        return (GateDecision::Quiet, next);
    }

    let before = next
        .ledger
        .observed
        .clone()
        .unwrap_or_else(MoodAxes::resting);
    if !is_significant(&before, axes, policy) {
        return (GateDecision::Quiet, next);
    }
    if !next.ledger.spoken_signature.is_empty() && signature == next.ledger.spoken_signature {
        return (GateDecision::Quiet, next);
    }
    if next.ledger.count >= policy.daily_cap {
        return (GateDecision::Quiet, next);
    }

    next.ledger.count = next.ledger.count.saturating_add(1);
    next.ledger.spoken_signature = signature;
    next.spoken_nonce = nonce;
    next.ledger.observed = Some(axes.clone());
    (GateDecision::Speak, next)
}

/// 心情标签变了，或强度 / 任一维度跨过门槛，才算明显变化。
#[must_use]
pub(crate) fn is_significant(before: &MoodAxes, after: &MoodAxes, policy: &GatePolicy) -> bool {
    if before.mood != after.mood {
        return true;
    }
    if abs_u8(before.intensity, after.intensity) >= policy.min_intensity_delta {
        return true;
    }
    if abs_u8(before.energy, after.energy) >= policy.min_dimension_delta
        || abs_u8(before.social, after.social) >= policy.min_dimension_delta
        || abs_u8(before.curiosity, after.curiosity) >= policy.min_dimension_delta
    {
        return true;
    }
    affect_moved(before, after, policy)
}

fn affect_moved(before: &MoodAxes, after: &MoodAxes, policy: &GatePolicy) -> bool {
    if !after.affect_known {
        return false;
    }
    let limit = i16::from(policy.min_dimension_delta.max(1)).saturating_mul(10);
    let (before_valence, before_arousal, before_social) = if before.affect_known {
        (
            before.valence_centi,
            before.arousal_centi,
            before.social_energy_centi,
        )
    } else {
        (0, 0, 100)
    };
    (before_valence - after.valence_centi).abs() >= limit
        || (before_arousal - after.arousal_centi).abs() >= limit
        || (before_social - after.social_energy_centi).abs() >= limit
}

fn abs_u8(left: u8, right: u8) -> u8 {
    left.abs_diff(right)
}

/// 把 0..=1 或 -1..=1 的小数收成百分刻度，非法值当 0。
#[must_use]
pub(crate) fn to_centi(value: f32) -> i16 {
    if !value.is_finite() {
        return 0;
    }
    let scaled = (value.clamp(-1.0, 1.0) * 100.0).round();
    scaled.clamp(i16::MIN as f32, i16::MAX as f32) as i16
}

#[cfg(test)]
mod tests {
    use super::{
        GateDecision, GatePolicy, InjectionState, MoodAxes, MoodOrigin, decide, injection_clause,
        is_significant, judge_framing, step_baseline, third_of_delta,
    };

    fn policy() -> GatePolicy {
        GatePolicy::default()
    }

    fn axes(mood: &str, intensity: u8) -> MoodAxes {
        MoodAxes {
            mood: mood.to_owned(),
            intensity,
            ..MoodAxes::resting()
        }
    }

    fn confident_shift(
        state: &InjectionState,
        mood: &str,
        intensity: u8,
    ) -> (GateDecision, InjectionState) {
        decide(
            state,
            &axes(mood, intensity),
            80,
            "2026-10-23",
            1,
            &policy(),
        )
    }

    #[test]
    fn baseline_steps_at_most_one_third_of_the_judged_delta() {
        assert_eq!(third_of_delta(0), 0);
        assert_eq!(third_of_delta(1), 0);
        assert_eq!(third_of_delta(2), 0);
        assert_eq!(third_of_delta(3), 1);
        assert_eq!(third_of_delta(5), 1);
        assert_eq!(third_of_delta(8), 2);
        assert_eq!(third_of_delta(9), 3);
        assert_eq!(third_of_delta(-1), 0);
        assert_eq!(third_of_delta(-2), 0);
        assert_eq!(third_of_delta(-8), -2);
        assert_eq!(third_of_delta(-9), -3);

        assert_eq!(step_baseline(5, 5), 5);
        assert_eq!(step_baseline(5, 8), 6, "差值 3，只走 1");
        assert_eq!(step_baseline(5, 10), 6, "差值 5，只走 1");
        assert_eq!(step_baseline(2, 10), 4, "差值 8，只走 2");
        assert_eq!(step_baseline(0, 9), 3, "差值 9，只走 3");
        assert_eq!(step_baseline(10, 1), 7, "差值 -9，只退 3");
        assert_eq!(step_baseline(4, 6), 4, "差值 2，这一轮不动");
        assert_eq!(step_baseline(4, 5), 4, "差值 1，这一轮不动");
        assert_eq!(
            step_baseline(30, 0),
            7,
            "越界的当前值先夹到 10，再退三分之一"
        );
    }

    #[test]
    fn gates_require_confidence_change_cap_and_a_single_telling() {
        let resting = InjectionState::default();
        let (same, ledger) = confident_shift(&resting, "neutral", 5);
        assert_eq!(same, GateDecision::Quiet, "和静息值一样，不算变化");
        assert_eq!(ledger.ledger.count, 0);

        let (low, ledger) = decide(&resting, &axes("sad", 9), 59, "2026-10-23", 1, &policy());
        assert_eq!(low, GateDecision::Quiet, "把握不够不进提示词");
        assert!(ledger.ledger.observed.is_none());
        assert_eq!(ledger.ledger.count, 0);

        let (spoken, ledger) = confident_shift(&resting, "sad", 9);
        assert_eq!(spoken, GateDecision::Speak);
        assert_eq!(ledger.ledger.count, 1);
        assert_eq!(
            ledger.ledger.observed.as_ref().map(|item| item.intensity),
            Some(9)
        );

        let (again, ledger) = decide(&ledger, &axes("sad", 9), 90, "2026-10-23", 2, &policy());
        assert_eq!(again, GateDecision::Quiet, "同一次变化不再说");
        assert_eq!(ledger.ledger.count, 1);

        let (same_turn, ledger) = decide(&ledger, &axes("sad", 9), 90, "2026-10-23", 1, &policy());
        assert_eq!(same_turn, GateDecision::Speak, "同一回合的另一段可以再带上");
        assert_eq!(ledger.ledger.count, 1, "同一回合不重复计数");

        let mut capped = ledger.clone();
        capped.ledger.count = policy().daily_cap;
        capped.spoken_nonce = 0;
        let (capped_decision, capped) = confident_shift(&capped, "happy", 9);
        assert_eq!(capped_decision, GateDecision::Quiet, "当日额度用尽");
        assert_eq!(capped.ledger.count, policy().daily_cap);
        assert_eq!(
            capped
                .ledger
                .observed
                .as_ref()
                .map(|item| item.mood.as_str()),
            Some("sad"),
            "没说出口的变化仍留在原观察点，第二天还能说"
        );

        let (next_day, next_day_state) =
            decide(&capped, &axes("happy", 9), 80, "2026-10-24", 3, &policy());
        assert_eq!(next_day, GateDecision::Speak);
        assert_eq!(next_day_state.ledger.count, 1);
        assert_eq!(next_day_state.ledger.day, "2026-10-24");
    }

    #[test]
    fn dimensions_can_open_the_gate_without_a_mood_baseline_jump() {
        let mut seen = MoodAxes::resting();
        seen.mood = "calm".to_owned();
        seen.intensity = 5;
        let mut state = InjectionState::default();
        state.ledger.observed = Some(seen.clone());

        let mut nudged = seen.clone();
        nudged.intensity = 6;
        assert!(
            !is_significant(&seen, &nudged, &policy()),
            "强度只动 1，未过门槛"
        );
        let (quiet, _) = decide(&state, &nudged, 90, "2026-10-23", 1, &policy());
        assert_eq!(quiet, GateDecision::Quiet);

        let mut energetic = seen.clone();
        energetic.energy = seen.energy + 1;
        assert!(is_significant(&seen, &energetic, &policy()));
        let (spoken, ledger) = decide(&state, &energetic, 90, "2026-10-23", 4, &policy());
        assert_eq!(
            spoken,
            GateDecision::Speak,
            "维度跨 1 就可以说，不必等基线走完"
        );
        assert_eq!(ledger.ledger.count, 1);

        let mut affect = seen.clone();
        affect.affect_known = true;
        affect.valence_centi = -40;
        assert!(is_significant(&seen, &affect, &policy()));
    }

    #[test]
    fn disabled_gates_keep_the_legacy_always_include_behavior() {
        let mut policy = policy();
        policy.enabled = false;
        let (decision, ledger) = decide(
            &InjectionState::default(),
            &axes("angry", 10),
            0,
            "2026-10-23",
            1,
            &policy,
        );
        assert_eq!(decision, GateDecision::Speak);
        assert_eq!(ledger.ledger.count, 0, "关掉闸门不记账");
    }

    #[test]
    fn framing_depends_on_who_started_the_turn() {
        let user = judge_framing(MoodOrigin::User);
        let speak_up = judge_framing(MoodOrigin::SpeakUp);
        let hobby = judge_framing(MoodOrigin::ScheduledHobby);
        assert!(user.contains("对方在说话"));
        assert!(speak_up.contains("自己想开口"));
        assert!(speak_up.contains("不是被派去干活"));
        assert!(hobby.contains("到点的兴趣"));
        assert!(hobby.contains("不是用户交办"));
        assert_ne!(user, speak_up);
        assert_ne!(speak_up, hobby);

        assert!(injection_clause(MoodOrigin::SpeakUp).contains("自己想开口"));
        assert!(injection_clause(MoodOrigin::ScheduledHobby).contains("定时兴趣"));
        assert!(!injection_clause(MoodOrigin::SpeakUp).contains('\n'));
    }
}
