//! 主动消息推送配置。

use serde::{Deserialize, Serialize};

/// 主动打分的判据表：每个动机的门限与权重。
///
/// 为什么搬进配置：它们决定"什么样的状态值得主动开口"，是产品判断。原来写在
/// `yunxi_core::proactive::score_candidate` 里当常量，改一次要发一次版，而且
/// **好奇那一支的 75 从来没被真正审视过**（生产 `curiosity_level × 10 = 60`，
/// 平时根本到不了 75，只有 mood=curious 把它抬到 80 才开门）。
///
/// 默认值 = 搬进配置之前的那些常量，所以这次搬家不改变行为。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct MotiveScoringConfig {
    /// 跟进：`prospective.salience` 到多少算"该跟进"。
    follow_up_salience: u8,
    /// 跟进信号分 = 这个基数 + 显著度 / `follow_up_divisor`。
    follow_up_base: u16,
    /// 跟进的**除数**（不是百分比）：分母越大，同样的显著度换来的分越少。
    follow_up_divisor: u16,
    /// 关怀（担心他最近怎么样）：`wellbeing_salience` 到多少算该关心一下。
    check_in_salience: u8,
    /// 关怀的**除数**：信号分 = `wellbeing_salience` / 它。
    check_in_divisor: u16,
    /// 回应最近发生的事：`recent_event_salience` 到多少算值得接一句。
    react_salience: u8,
    /// 回应的**除数**：信号分 = `recent_event_salience` / 它。
    react_divisor: u16,
    /// 分享一条值得说的记忆：`memory_salience` 到多少算值得开口。
    share_salience: u8,
    /// 分享的**除数**：信号分 = `memory_salience` / 它。
    share_divisor: u16,
    /// 好奇：到多少才算"有理由因好奇开口"。
    ///
    /// 注意它比的是 `ProactiveCandidate.curiosity`，而那个数**不再**是人格值本身
    /// （见 `yunxi::proactive`：情境好奇为主、人格只做小幅调制），所以"情绪一抖
    /// 门就翻面"那条路径已经断了。
    curiosity_salience: u8,
    /// 好奇的**除数**：信号分 = (`curiosity` + `memory_salience`) / 它。
    curiosity_divisor: u16,
}

impl MotiveScoringConfig {
    pub fn follow_up_salience(&self) -> u8 {
        self.follow_up_salience
    }

    pub fn follow_up_base(&self) -> u16 {
        self.follow_up_base
    }

    pub fn follow_up_divisor(&self) -> u16 {
        self.follow_up_divisor
    }

    pub fn check_in_salience(&self) -> u8 {
        self.check_in_salience
    }

    pub fn check_in_divisor(&self) -> u16 {
        self.check_in_divisor
    }

    pub fn react_salience(&self) -> u8 {
        self.react_salience
    }

    pub fn react_divisor(&self) -> u16 {
        self.react_divisor
    }

    pub fn share_salience(&self) -> u8 {
        self.share_salience
    }

    pub fn share_divisor(&self) -> u16 {
        self.share_divisor
    }

    pub fn curiosity_salience(&self) -> u8 {
        self.curiosity_salience
    }

    pub fn curiosity_divisor(&self) -> u16 {
        self.curiosity_divisor
    }

    /// 除零与越界都在加载时拒掉：它们让某一支"永远或从不成立"，而运行时看不出来
    /// （只会表现为"她从来不因为 X 开口"）。
    pub fn validate(&self) -> anyhow::Result<()> {
        for (name, salience) in [
            ("follow_up_salience", self.follow_up_salience),
            ("check_in_salience", self.check_in_salience),
            ("react_salience", self.react_salience),
            ("share_salience", self.share_salience),
            ("curiosity_salience", self.curiosity_salience),
        ] {
            if salience > 100 {
                return Err(anyhow::anyhow!(
                    "proactive.motive_scoring.{name} 必须在 0 到 100 之间（当前 {salience}）"
                ));
            }
        }
        for (name, divisor) in [
            ("follow_up_divisor", self.follow_up_divisor),
            ("check_in_divisor", self.check_in_divisor),
            ("react_divisor", self.react_divisor),
            ("share_divisor", self.share_divisor),
            ("curiosity_divisor", self.curiosity_divisor),
        ] {
            if divisor == 0 {
                return Err(anyhow::anyhow!(
                    "proactive.motive_scoring.{name} 必须大于 0（它会做除数）"
                ));
            }
        }
        if self.follow_up_base > 100 {
            return Err(anyhow::anyhow!(
                "proactive.motive_scoring.follow_up_base 必须在 0 到 100 之间（当前 {}）",
                self.follow_up_base
            ));
        }
        Ok(())
    }
}

impl Default for MotiveScoringConfig {
    fn default() -> Self {
        Self {
            follow_up_salience: 80,
            follow_up_base: 35,
            follow_up_divisor: 10,
            check_in_salience: 60,
            check_in_divisor: 3,
            react_salience: 75,
            react_divisor: 4,
            share_salience: 50,
            share_divisor: 4,
            curiosity_salience: 75,
            curiosity_divisor: 10,
        }
    }
}

fn default_weekdays_only() -> bool {
    true
}

/// 把 `HH:MM` 折成当天第几分钟。`24:00` 只作为窗口终点，表示一天结束。
pub(crate) fn speak_gate_clock_minute(text: &str) -> Option<u16> {
    let text = text.trim();
    let (hour_text, minute_text) = text.split_once(':')?;
    if minute_text.len() != 2 || hour_text.is_empty() || hour_text.len() > 2 {
        return None;
    }
    if !hour_text
        .chars()
        .all(|character| character.is_ascii_digit())
        || !minute_text
            .chars()
            .all(|character| character.is_ascii_digit())
    {
        return None;
    }
    let hour: u16 = hour_text.parse().ok()?;
    let minute: u16 = minute_text.parse().ok()?;
    if hour == 24 && minute == 0 {
        return Some(24 * 60);
    }
    if hour > 23 || minute > 59 {
        return None;
    }
    Some(hour * 60 + minute)
}

/// 一段已经校验过的峰时窗口，单位是当天分钟，含起点、不含终点。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ParsedSpeakWindow {
    pub(crate) start_minute: u16,
    pub(crate) end_minute: u16,
    pub(crate) weekdays_only: bool,
}

/// 峰谷闸门里的一段钟面窗口。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct SpeakGateWindow {
    /// 窗口起点，`HH:MM`，含这一分钟。
    start: String,
    /// 窗口终点，`HH:MM`，不含这一分钟。`24:00` 表示当天结束。
    ///
    /// 不支持跨午夜：要跨午夜就拆成两段，避免一段窗口被读成反的。
    end: String,
    /// 为真时只在周一到周五生效。周末全天算谷时就保持 true。
    #[serde(default = "default_weekdays_only")]
    weekdays_only: bool,
}

impl SpeakGateWindow {
    pub fn start(&self) -> &str {
        &self.start
    }

    pub fn end(&self) -> &str {
        &self.end
    }

    pub fn weekdays_only(&self) -> bool {
        self.weekdays_only
    }

    #[cfg(test)]
    pub(crate) fn at(start: &str, end: &str, weekdays_only: bool) -> Self {
        Self {
            start: start.to_owned(),
            end: end.to_owned(),
            weekdays_only,
        }
    }
}

/// 无依据主动开口之前的本地闸门。
///
/// 掷骰子、看钟、看她多久没说话，都不调用模型。没放行就不把回合交进 Core。
/// 有由头的跟进不读这份配置。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct SpeakGateConfig {
    /// 关掉之后，无依据主动回到 `push_probability_percent` 那枚固定骰子。
    enabled: bool,
    /// 试运行：掷中也只记账，不提交回合、不发出去。生产默认关。
    dry_run: bool,
    /// 峰谷窗口用这个 IANA 时区的钟面，不跟机器本地时区走。
    timezone: String,
    /// 峰时基础命中线（0–100）。越低越不容易开口。
    peak_percent: u8,
    /// 谷时基础命中线（0–100）。越高越容易开口。
    valley_percent: u8,
    /// 距她上一次可见回复少于此秒数时，命中线乘 `recent_chat_factor`。0 = 不看刚聊过。
    recent_chat_secs: u64,
    /// 刚聊过的乘数，(0, 1]。1 = 不压低。
    recent_chat_factor: f64,
    /// 距她上一次可见回复达到此秒数时，命中线乘 `long_silence_factor`。
    long_silence_secs: u64,
    /// 冷了很久的乘数，[1, 5]。1 = 不抬高。
    long_silence_factor: f64,
    /// 连着没掷中一次，命中线加这么多个百分点。0 = 关掉加成。
    miss_boost_points: u8,
    /// 上面那项加成的上限（百分点）。
    miss_boost_cap_points: u8,
    /// 峰时窗口。空数组 = 全天都是谷时。
    peak_windows: Vec<SpeakGateWindow>,
}

impl SpeakGateConfig {
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn dry_run(&self) -> bool {
        self.dry_run
    }

    pub fn timezone(&self) -> &str {
        &self.timezone
    }

    pub fn peak_percent(&self) -> u8 {
        self.peak_percent
    }

    pub fn valley_percent(&self) -> u8 {
        self.valley_percent
    }

    pub fn recent_chat_secs(&self) -> u64 {
        self.recent_chat_secs
    }

    pub fn recent_chat_factor(&self) -> f64 {
        self.recent_chat_factor
    }

    pub fn long_silence_secs(&self) -> u64 {
        self.long_silence_secs
    }

    pub fn long_silence_factor(&self) -> f64 {
        self.long_silence_factor
    }

    pub fn miss_boost_points(&self) -> u8 {
        self.miss_boost_points
    }

    pub fn miss_boost_cap_points(&self) -> u8 {
        self.miss_boost_cap_points
    }

    pub fn peak_windows(&self) -> &[SpeakGateWindow] {
        &self.peak_windows
    }

    pub(crate) fn resolved_timezone(&self) -> Option<chrono_tz::Tz> {
        self.timezone.parse().ok()
    }

    pub(crate) fn parsed_windows(&self) -> Option<Vec<ParsedSpeakWindow>> {
        let mut parsed = Vec::with_capacity(self.peak_windows.len());
        for window in &self.peak_windows {
            let start = speak_gate_clock_minute(&window.start)?;
            let end = speak_gate_clock_minute(&window.end)?;
            if start >= 24 * 60 || start >= end || end > 24 * 60 {
                return None;
            }
            parsed.push(ParsedSpeakWindow {
                start_minute: start,
                end_minute: end,
                weekdays_only: window.weekdays_only,
            });
        }
        Some(parsed)
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if self.resolved_timezone().is_none() {
            return Err(anyhow::anyhow!(
                "proactive.speak_gate.timezone 不是有效的 IANA 时区（当前 {:?}）",
                self.timezone
            ));
        }
        if self.peak_percent > 100 || self.valley_percent > 100 {
            return Err(anyhow::anyhow!(
                "proactive.speak_gate 的 peak_percent / valley_percent 必须在 0 到 100 之间（当前 {} / {}）",
                self.peak_percent,
                self.valley_percent
            ));
        }
        if !(self.recent_chat_factor > 0.0 && self.recent_chat_factor <= 1.0) {
            return Err(anyhow::anyhow!(
                "proactive.speak_gate.recent_chat_factor 必须在 (0, 1] 之间（当前 {}）",
                self.recent_chat_factor
            ));
        }
        if !(self.long_silence_factor >= 1.0 && self.long_silence_factor <= 5.0) {
            return Err(anyhow::anyhow!(
                "proactive.speak_gate.long_silence_factor 必须在 [1, 5] 之间（当前 {}）",
                self.long_silence_factor
            ));
        }
        if self.long_silence_secs == 0 || self.recent_chat_secs >= self.long_silence_secs {
            return Err(anyhow::anyhow!(
                "proactive.speak_gate.long_silence_secs 必须大于 recent_chat_secs，且大于 0（当前 recent={} long={}）",
                self.recent_chat_secs,
                self.long_silence_secs
            ));
        }
        if self.miss_boost_points > 100 || self.miss_boost_cap_points > 100 {
            return Err(anyhow::anyhow!(
                "proactive.speak_gate 的没中加成必须在 0 到 100 个百分点之间（当前 {} / {}）",
                self.miss_boost_points,
                self.miss_boost_cap_points
            ));
        }
        for (index, window) in self.peak_windows.iter().enumerate() {
            let start = speak_gate_clock_minute(&window.start);
            let end = speak_gate_clock_minute(&window.end);
            let valid = match (start, end) {
                (Some(start), Some(end)) => start < 24 * 60 && start < end && end <= 24 * 60,
                _ => false,
            };
            if !valid {
                return Err(anyhow::anyhow!(
                    "proactive.speak_gate.peak_windows[{index}] 必须是 HH:MM，含起点不含终点，且不能跨午夜（当前 {}–{}）",
                    window.start,
                    window.end
                ));
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_timezone(mut self, timezone: impl Into<String>) -> Self {
        self.timezone = timezone.into();
        self
    }

    #[cfg(test)]
    pub(crate) fn with_windows(mut self, windows: Vec<SpeakGateWindow>) -> Self {
        self.peak_windows = windows;
        self
    }

    #[cfg(test)]
    pub(crate) fn disabled(mut self) -> Self {
        self.enabled = false;
        self
    }
}

impl Default for SpeakGateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            dry_run: false,
            timezone: "Asia/Shanghai".to_owned(),
            peak_percent: 20,
            valley_percent: 60,
            recent_chat_secs: 1_200,
            recent_chat_factor: 0.15,
            long_silence_secs: 21_600,
            long_silence_factor: 1.5,
            miss_boost_points: 10,
            miss_boost_cap_points: 40,
            peak_windows: vec![
                SpeakGateWindow {
                    start: "09:00".to_owned(),
                    end: "12:00".to_owned(),
                    weekdays_only: true,
                },
                SpeakGateWindow {
                    start: "14:00".to_owned(),
                    end: "18:00".to_owned(),
                    weekdays_only: true,
                },
            ],
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct ProactiveConfig {
    /// 是否启用随机主动消息。
    enabled: bool,
    /// 两次检查之间的间隔（秒）。
    check_interval_secs: u64,
    /// 最近没有足够互动多久后，才考虑主动发送（秒）。
    inactivity_threshold_secs: u64,
    /// 两次主动消息之间的最短间隔（秒）。
    cooldown_secs: u64,
    /// 哪些主动理由可以用**电话**打出去（取值见 `ProactiveMotive`：`check_in`、
    /// `follow_up`、`share`、`react`、`curiosity`）。留空 = 从不主动打电话。
    ///
    /// 默认只放 `check_in`：那个动机是"担心他最近怎么样"，打电话是贴切的；其余
    /// （分享、好奇、回应、跟进）一条消息就够。
    ///
    /// 为什么按动机白名单、而不是让模型在生成话题时自己挑媒介：这条路是**定时器**
    /// 触发的，而人已经不在对话里了。让一个纯文本生成步决定"要不要响他手机"，判错
    /// 收不回来；动机则是 Core 已经算好、可审计的结构化输入。真要放开/收紧，改配置
    /// 即可，不必碰提示词。
    call_motives: Vec<String>,
    /// 无依据主动的固定命中概率（0-100）。
    ///
    /// `[proactive.speak_gate] enabled = true`（默认）时，无依据主动改走峰谷闸门，
    /// 这个数不参与那一次掷骰。关掉闸门才回到这里。到期承诺、未闭合线索、纪念日
    /// 和唤醒本来就不看这枚骰子。
    push_probability_percent: u8,
    /// 旧版最信任用户 QQ 号。配置 canonical `identity.owner_person_id`
    /// 后不再承担 owner 语义，仅作为未迁移部署的兼容回退。
    main_admin: Option<i64>,
    /// 两次“是否联系主人”的模型决策之间的最短间隔，避免每轮循环额外消耗 token。
    main_admin_decision_interval_secs: u64,
    /// 两次实际主动联系主人之间的最短间隔。
    main_admin_cooldown_secs: u64,
    /// 全部主动消息每天最多发送的条数。
    daily_limit: u8,
    /// 主人每天最多收到的主动私聊条数。
    main_admin_daily_limit: u8,
    /// 同一个群组或用户再次收到主动消息前的最短间隔。
    target_cooldown_secs: u64,
    /// 用户最近主动互动后，暂不追加主动私聊的时间。
    recent_interaction_cooldown_secs: u64,
    /// 她在某个会话里正常回过话之后，多少秒内不在那里主动开新话题（0 = 关闭）。
    post_reply_calm_secs: u64,
    /// 群聊随机主动消息的“在场”窗口（秒）。只有在这个窗口内确实有人
    /// 说过话时，芸汐才会挑一个话题插进去；冷清的群不会被冷不丁打扰。
    group_activity_window_secs: u64,
    /// 上述窗口内至少要有多少条真人消息，才算“群里现在有人在聊”。
    /// 芸汐自己的主动消息以 `proactive_` 开头，永远不计入这个数字。
    group_activity_min_messages: u32,
    /// 主动消息进入 Prepared 后的短竞争窗口；0 关闭，否则限 300-1000ms。
    prepared_grace_ms: u64,
    /// 是否启用 Neuro-sama 风格的自主会话续聊。
    autonomous_conversation_enabled: bool,
    /// 自主会话循环的检查间隔（秒）。
    autonomous_conversation_check_interval_secs: u64,
    /// 用户回复后，进入自主续聊前至少等待的时间（秒）。
    autonomous_conversation_idle_secs: u64,
    /// 自主会话选择继续时，两次模型回合之间的最短间隔（秒）。
    autonomous_conversation_cooldown_secs: u64,
    /// 群聊进入自主续聊前至少等待的时间（秒）。群聊默认比私聊更克制。
    autonomous_conversation_group_idle_secs: u64,
    /// 群聊自主续聊选择继续时，两次模型回合之间的最短间隔（秒）。
    autonomous_conversation_group_cooldown_secs: u64,
    /// 单条入站消息之后，最多允许连续多少次自主续聊会话。新的入站会把计数
    /// 归零，因此它约束的是"一次想接话的高潮"，不会在用户再次说话后禁用主动。
    /// 默认 6；设为 0 会被校验拒绝。群聊的续聊上限见
    /// `autonomous_conversation_group_max_turns`。
    autonomous_conversation_max_turns: u64,
    /// 群聊在一条入站之后最多连续多少次自主续聊。0 = 群里不跟自己的回复再补一句。
    /// 一波动静换来的那一次旁听开口仍由生命周期自己的 burst 旗标约束，不受这里影响。
    autonomous_conversation_group_max_turns: u8,
    /// 主动打分的判据表（每个动机的门限与权重）。
    motive_scoring: MotiveScoringConfig,
    /// "因好奇主动开口"的独立子配额：占当日主动总量的百分比（0 = 关掉这一支）。
    ///
    /// 为什么要有它：好奇在动机选择上是最后一位，不会挤掉 `check_in` / `follow_up`；
    /// 它挤占的是**当日总预算**——多发一条好奇，后面就少一条额度给真正要紧的关怀与
    /// 跟进。默认 50 就是"最多用掉一半"。
    curiosity_share_percent: u8,
    /// 主动开口的"反响"反馈（默认开）。
    ///
    /// 每个目标（群 / 人）一条连续状态 `reception ∈ [-1, 1]`，按半衰期回落到 0：
    /// 主动开口后 `reception_uptake_window_secs` 内有人接（私聊：对方回话；群聊：
    /// 有人点名 / 引用 / 明确对她说）就往正向拉，窗口过了没人接就往负向拉。
    /// 目标冷却乘上 `max_backoff^(-r)`（r<0）或 `min_multiplier^r`（r>0）——
    /// 没人接时下一次间隔变长，刚被接住时短暂变短。是连续调制，不是开关。
    reception_feedback_enabled: bool,
    /// 主动开口后，多久之内的回应算"接住了"（秒）。
    reception_uptake_window_secs: u64,
    /// `reception` 回落到一半所需时间（秒）。
    reception_half_life_secs: u64,
    /// 一直没人接时，目标冷却最多拉长到几倍（≥ 1）。
    reception_max_backoff: f64,
    /// 刚被热情接住时，目标冷却最多缩到几倍（0 < x ≤ 1）。
    reception_min_multiplier: f64,
    /// 无依据主动开口前的本地峰谷闸门。没过闸门就不把回合交进 Core。
    speak_gate: SpeakGateConfig,
}

impl ProactiveConfig {
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn check_interval_secs(&self) -> u64 {
        self.check_interval_secs
    }

    pub fn inactivity_threshold_secs(&self) -> u64 {
        self.inactivity_threshold_secs
    }

    pub fn cooldown_secs(&self) -> u64 {
        self.cooldown_secs
    }

    pub fn push_probability_percent(&self) -> u8 {
        self.push_probability_percent
    }

    pub fn main_admin(&self) -> Option<i64> {
        self.main_admin
    }

    pub fn main_admin_decision_interval_secs(&self) -> u64 {
        self.main_admin_decision_interval_secs
    }

    pub fn main_admin_cooldown_secs(&self) -> u64 {
        self.main_admin_cooldown_secs
    }

    /// 这个主动理由是否允许用电话接触。
    ///
    /// 判据只读配置：能不能拨出去（通道开没开、对方在不在通话名单）由
    /// `qq_call` 那边在执行前再判一次——这里管"该不该"，那里管"行不行"。
    pub fn may_call_for(&self, motive: yunxi_core::ProactiveMotive) -> bool {
        let name = motive.to_string();
        self.call_motives
            .iter()
            .any(|configured| configured == &name)
    }

    pub fn call_motives(&self) -> &[String] {
        &self.call_motives
    }

    pub fn daily_limit(&self) -> u8 {
        self.daily_limit
    }

    pub fn main_admin_daily_limit(&self) -> u8 {
        self.main_admin_daily_limit
    }

    pub fn target_cooldown_secs(&self) -> u64 {
        self.target_cooldown_secs
    }

    pub fn recent_interaction_cooldown_secs(&self) -> u64 {
        self.recent_interaction_cooldown_secs
    }

    pub fn post_reply_calm_secs(&self) -> u64 {
        self.post_reply_calm_secs
    }

    pub fn group_activity_window_secs(&self) -> u64 {
        self.group_activity_window_secs
    }

    pub fn group_activity_min_messages(&self) -> u32 {
        self.group_activity_min_messages
    }

    pub fn prepared_grace_ms(&self) -> u64 {
        self.prepared_grace_ms
    }

    pub fn autonomous_conversation_enabled(&self) -> bool {
        self.autonomous_conversation_enabled
    }

    pub fn autonomous_conversation_check_interval_secs(&self) -> u64 {
        self.autonomous_conversation_check_interval_secs
    }

    pub fn autonomous_conversation_idle_secs(&self) -> u64 {
        self.autonomous_conversation_idle_secs
    }

    pub fn autonomous_conversation_cooldown_secs(&self) -> u64 {
        self.autonomous_conversation_cooldown_secs
    }

    pub fn autonomous_conversation_group_idle_secs(&self) -> u64 {
        self.autonomous_conversation_group_idle_secs
    }

    pub fn autonomous_conversation_group_cooldown_secs(&self) -> u64 {
        self.autonomous_conversation_group_cooldown_secs
    }

    pub fn autonomous_conversation_max_turns(&self) -> u64 {
        self.autonomous_conversation_max_turns
    }

    /// Builder override used by tests and embedded hosts that need a specific
    /// autonomous-continuation ceiling without re-serialising config.
    #[must_use]
    pub fn with_autonomous_conversation_max_turns(mut self, value: u64) -> Self {
        self.autonomous_conversation_max_turns = value;
        self
    }

    pub fn autonomous_conversation_group_max_turns(&self) -> u8 {
        self.autonomous_conversation_group_max_turns
    }

    /// 测试里要观察「群里跟自己的回复再补一句」时用。结构体默认是 0：不补。
    #[must_use]
    pub fn with_autonomous_conversation_group_max_turns(mut self, value: u8) -> Self {
        self.autonomous_conversation_group_max_turns = value;
        self
    }

    /// 主动打分的判据表。宿主把它折成 `yunxi_core::ProactiveTuning` 后传给 Core。
    pub fn motive_scoring(&self) -> &MotiveScoringConfig {
        &self.motive_scoring
    }

    /// "因好奇主动开口"能占当日主动总量的百分比上限。
    pub(crate) fn reception_params(&self) -> Option<crate::proactive_reception::ReceptionParams> {
        self.reception_feedback_enabled
            .then_some(crate::proactive_reception::ReceptionParams {
                uptake_window_secs: self.reception_uptake_window_secs,
                half_life_secs: self.reception_half_life_secs,
                max_backoff: self.reception_max_backoff,
                min_multiplier: self.reception_min_multiplier,
            })
    }

    pub fn curiosity_share_percent(&self) -> u8 {
        self.curiosity_share_percent
    }

    /// 无依据主动开口前的本地峰谷闸门。
    pub fn speak_gate(&self) -> &SpeakGateConfig {
        &self.speak_gate
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if self.check_interval_secs == 0 {
            return Err(anyhow::anyhow!("主动消息检查间隔必须大于0秒"));
        }
        if self.inactivity_threshold_secs == 0 {
            return Err(anyhow::anyhow!("主动消息空闲阈值必须大于0秒"));
        }
        if self.cooldown_secs == 0 {
            return Err(anyhow::anyhow!("主动消息冷却时间必须大于0秒"));
        }
        if self.push_probability_percent > 100 {
            return Err(anyhow::anyhow!("主动消息发送概率必须在0到100之间"));
        }
        // 动机名拼错就当场报错：静默忽略会让"我明明配了打电话"变成一个不生效的开关，
        // 而这类问题在运行时看不出来（只会表现为"她从来不打电话"）。
        for motive in &self.call_motives {
            motive.parse::<yunxi_core::ProactiveMotive>().map_err(|_| {
                anyhow::anyhow!(
                    "proactive.call_motives 里有未知的主动理由：{motive}\
                         （可用：follow_up、check_in、share、react、curiosity）"
                )
            })?;
        }
        if self.main_admin_decision_interval_secs == 0 {
            return Err(anyhow::anyhow!("主人主动私聊决策间隔必须大于0秒"));
        }
        if self.main_admin_cooldown_secs == 0 {
            return Err(anyhow::anyhow!("主人主动私聊冷却时间必须大于0秒"));
        }
        if self.daily_limit == 0 {
            return Err(anyhow::anyhow!("主动消息每日上限必须大于0"));
        }
        if self.main_admin_daily_limit == 0 {
            return Err(anyhow::anyhow!("主人主动私聊每日上限必须大于0"));
        }
        if self.target_cooldown_secs == 0 {
            return Err(anyhow::anyhow!("主动消息目标冷却时间必须大于0秒"));
        }
        if self.recent_interaction_cooldown_secs == 0 {
            return Err(anyhow::anyhow!("主动消息互动抑制时间必须大于0秒"));
        }
        if self.post_reply_calm_secs > 86_400 {
            return Err(anyhow::anyhow!("回复后缓和窗口不能超过 86400 秒"));
        }
        if self.group_activity_window_secs == 0 {
            return Err(anyhow::anyhow!("群聊主动消息在场窗口必须大于0秒"));
        }
        if self.group_activity_min_messages == 0 || self.group_activity_min_messages > 50 {
            return Err(anyhow::anyhow!("群聊主动消息最少消息数必须在1到50之间"));
        }
        if self.prepared_grace_ms != 0 && !(300..=1_000).contains(&self.prepared_grace_ms) {
            return Err(anyhow::anyhow!(
                "主动消息 Prepared 竞争窗口必须为0或300到1000毫秒"
            ));
        }
        if self.autonomous_conversation_check_interval_secs == 0 {
            return Err(anyhow::anyhow!("自主会话循环检查间隔必须大于0秒"));
        }
        if self.autonomous_conversation_idle_secs == 0 {
            return Err(anyhow::anyhow!("自主会话空闲阈值必须大于0秒"));
        }
        if self.autonomous_conversation_cooldown_secs == 0 {
            return Err(anyhow::anyhow!("自主会话冷却时间必须大于0秒"));
        }
        if self.autonomous_conversation_group_idle_secs == 0 {
            return Err(anyhow::anyhow!("群聊自主会话空闲阈值必须大于0秒"));
        }
        if self.autonomous_conversation_group_cooldown_secs == 0 {
            return Err(anyhow::anyhow!("群聊自主会话冷却时间必须大于0秒"));
        }
        if self.autonomous_conversation_max_turns == 0 {
            return Err(anyhow::anyhow!("自主会话连续续聊上限必须大于0"));
        }
        self.motive_scoring.validate()?;
        if self.reception_uptake_window_secs == 0 || self.reception_half_life_secs == 0 {
            return Err(anyhow::anyhow!(
                "proactive.reception_uptake_window_secs 与 reception_half_life_secs 必须大于0秒"
            ));
        }
        if !(1.0..=10.0).contains(&self.reception_max_backoff) {
            return Err(anyhow::anyhow!(
                "proactive.reception_max_backoff 必须在 1 到 10 之间（当前 {}）",
                self.reception_max_backoff
            ));
        }
        if !(self.reception_min_multiplier > 0.0 && self.reception_min_multiplier <= 1.0) {
            return Err(anyhow::anyhow!(
                "proactive.reception_min_multiplier 必须在 (0, 1] 之间（当前 {}）",
                self.reception_min_multiplier
            ));
        }
        if self.curiosity_share_percent > 100 {
            return Err(anyhow::anyhow!(
                "proactive.curiosity_share_percent 必须在 0 到 100 之间（当前 {}）",
                self.curiosity_share_percent
            ));
        }
        self.speak_gate.validate()?;
        Ok(())
    }
}

impl Default for ProactiveConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            check_interval_secs: 300,
            inactivity_threshold_secs: 7200,
            cooldown_secs: 7200,
            call_motives: vec!["check_in".to_string()],
            push_probability_percent: 35,
            main_admin: None,
            main_admin_decision_interval_secs: 10_800,
            main_admin_cooldown_secs: 21_600,
            daily_limit: 4,
            main_admin_daily_limit: 2,
            target_cooldown_secs: 21_600,
            recent_interaction_cooldown_secs: 7_200,
            post_reply_calm_secs: 1_800,
            group_activity_window_secs: 300,
            group_activity_min_messages: 2,
            prepared_grace_ms: 500,
            autonomous_conversation_enabled: true,
            autonomous_conversation_check_interval_secs: 3,
            autonomous_conversation_idle_secs: 5,
            autonomous_conversation_cooldown_secs: 3,
            autonomous_conversation_group_idle_secs: 45,
            autonomous_conversation_group_cooldown_secs: 15,
            autonomous_conversation_max_turns: 6,
            autonomous_conversation_group_max_turns: 0,
            motive_scoring: MotiveScoringConfig::default(),
            curiosity_share_percent: 50,
            reception_feedback_enabled: true,
            reception_uptake_window_secs: 1_800,
            reception_half_life_secs: 21_600,
            reception_max_backoff: 3.0,
            reception_min_multiplier: 0.6,
            speak_gate: SpeakGateConfig::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MotiveScoringConfig, ProactiveConfig, SpeakGateConfig, SpeakGateWindow};

    #[test]
    fn defaults_are_valid() {
        assert!(ProactiveConfig::default().validate().is_ok());
    }

    /// 判据表配错了要当场拒：除零会让打分崩溃，门限越界会让某一支"永远或从不成立"
    /// ——两者运行时都看不出来（只会表现为"她从来不因为 X 开口"）。
    #[test]
    fn motive_scoring_rejects_zero_divisors_and_out_of_range_thresholds() {
        let zero_divisor = ProactiveConfig {
            motive_scoring: MotiveScoringConfig {
                curiosity_divisor: 0,
                ..MotiveScoringConfig::default()
            },
            ..ProactiveConfig::default()
        };
        let error = zero_divisor.validate().expect_err("除零必须在加载时被拒");
        assert!(error.to_string().contains("curiosity_divisor"), "{error}");

        let out_of_range = ProactiveConfig {
            motive_scoring: MotiveScoringConfig {
                react_salience: 101,
                ..MotiveScoringConfig::default()
            },
            ..ProactiveConfig::default()
        };
        let error = out_of_range
            .validate()
            .expect_err("门限越界必须在加载时被拒");
        assert!(error.to_string().contains("react_salience"), "{error}");

        let huge_base = ProactiveConfig {
            motive_scoring: MotiveScoringConfig {
                follow_up_base: 101,
                ..MotiveScoringConfig::default()
            },
            ..ProactiveConfig::default()
        };
        assert!(huge_base.validate().is_err());
    }

    /// 默认只让「担心他最近怎么样」用电话打出去。
    ///
    /// 这条是产品判断，不是技术细节：主动接触是**定时器**触发的，人已经不在对话里，
    /// 所以默认只放动机最贴切的那一种，其余一条消息就够。
    #[test]
    fn only_check_in_may_call_by_default() {
        use yunxi_core::ProactiveMotive;
        let config = ProactiveConfig::default();
        assert!(config.may_call_for(ProactiveMotive::CheckIn));
        for motive in [
            ProactiveMotive::FollowUp,
            ProactiveMotive::Share,
            ProactiveMotive::React,
            ProactiveMotive::Curiosity,
        ] {
            assert!(!config.may_call_for(motive), "{motive:?} 默认不该打电话");
        }

        // 留空 = 从不主动打电话。
        let never = ProactiveConfig {
            call_motives: Vec::new(),
            ..ProactiveConfig::default()
        };
        assert!(never.validate().is_ok());
        assert!(!never.may_call_for(ProactiveMotive::CheckIn));
    }

    /// 动机名拼错要当场报错。
    ///
    /// 静默忽略的话，"我明明配了打电话"会表现为"她从来不打电话"，而运行时不报任何东西。
    #[test]
    fn an_unknown_call_motive_is_rejected_at_load() {
        let config = ProactiveConfig {
            call_motives: vec!["checkin".to_string()],
            ..ProactiveConfig::default()
        };
        let error = config.validate().expect_err("拼错的动机名必须报错");
        assert!(error.to_string().contains("checkin"), "{error}");
        assert!(
            error.to_string().contains("check_in"),
            "错误里该给可用取值: {error}"
        );
    }

    #[test]
    fn probability_over_one_hundred_is_rejected() {
        let config = ProactiveConfig {
            push_probability_percent: 101,
            ..ProactiveConfig::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn main_admin_requires_a_positive_decision_interval() {
        let config = ProactiveConfig {
            main_admin: Some(1),
            main_admin_decision_interval_secs: 0,
            ..ProactiveConfig::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn defaults_include_conservative_send_limits() {
        let config = ProactiveConfig::default();
        assert_eq!(config.main_admin_cooldown_secs(), 21_600);
        assert_eq!(config.daily_limit(), 4);
        assert_eq!(config.main_admin_daily_limit(), 2);
        assert_eq!(config.target_cooldown_secs(), 21_600);
        assert_eq!(config.prepared_grace_ms(), 500);
        assert_eq!(config.group_activity_window_secs(), 300);
        assert_eq!(config.group_activity_min_messages(), 2);
        assert_eq!(config.autonomous_conversation_check_interval_secs(), 3);
        assert_eq!(config.autonomous_conversation_idle_secs(), 5);
        assert_eq!(config.autonomous_conversation_cooldown_secs(), 3);
        assert_eq!(config.autonomous_conversation_group_idle_secs(), 45);
        assert_eq!(config.autonomous_conversation_group_cooldown_secs(), 15);
        assert_eq!(config.autonomous_conversation_group_max_turns(), 0);
    }

    #[test]
    fn group_activity_gate_requires_a_positive_window_and_threshold() {
        let no_window = ProactiveConfig {
            group_activity_window_secs: 0,
            ..ProactiveConfig::default()
        };
        assert!(no_window.validate().is_err());
        let no_messages = ProactiveConfig {
            group_activity_min_messages: 0,
            ..ProactiveConfig::default()
        };
        assert!(no_messages.validate().is_err());
        let absurd = ProactiveConfig {
            group_activity_min_messages: 51,
            ..ProactiveConfig::default()
        };
        assert!(absurd.validate().is_err());
    }

    #[test]
    fn prepared_grace_can_be_disabled_but_rejects_long_typing_delays() {
        let disabled = ProactiveConfig {
            prepared_grace_ms: 0,
            ..ProactiveConfig::default()
        };
        assert!(disabled.validate().is_ok());
        let too_short = ProactiveConfig {
            prepared_grace_ms: 299,
            ..ProactiveConfig::default()
        };
        assert!(too_short.validate().is_err());
        let too_long = ProactiveConfig {
            prepared_grace_ms: 1_001,
            ..ProactiveConfig::default()
        };
        assert!(too_long.validate().is_err());
    }

    /// 默认按 DeepSeek 官方工作日峰时：09:00–12:00 与 14:00–18:00，北京时间。
    /// 试运行默认关，免得生产配置一升级就只记账不发。
    #[test]
    fn speak_gate_defaults_to_deepseek_weekday_peaks_and_live_sends() {
        let gate = SpeakGateConfig::default();
        assert!(gate.validate().is_ok());
        assert!(gate.enabled());
        assert!(!gate.dry_run());
        assert_eq!(gate.timezone(), "Asia/Shanghai");
        assert_eq!(gate.peak_percent(), 20);
        assert_eq!(gate.valley_percent(), 60);
        assert!(gate.valley_percent() > gate.peak_percent());
        assert_eq!(gate.recent_chat_secs(), 1_200);
        assert!((gate.recent_chat_factor() - 0.15).abs() < 1e-9);
        assert_eq!(gate.long_silence_secs(), 21_600);
        assert!((gate.long_silence_factor() - 1.5).abs() < 1e-9);
        assert_eq!(gate.miss_boost_points(), 10);
        assert_eq!(gate.miss_boost_cap_points(), 40);
        let windows = gate.parsed_windows().expect("默认窗口必须能解析");
        assert_eq!(
            windows,
            vec![
                super::ParsedSpeakWindow {
                    start_minute: 9 * 60,
                    end_minute: 12 * 60,
                    weekdays_only: true,
                },
                super::ParsedSpeakWindow {
                    start_minute: 14 * 60,
                    end_minute: 18 * 60,
                    weekdays_only: true,
                },
            ]
        );
    }

    /// 省略 `weekdays_only` 时按工作日窗口处理，试运行仍是关。
    #[test]
    fn speak_gate_toml_omitted_weekday_flag_defaults_on_and_dry_run_stays_off() {
        let config: ProactiveConfig = kovi::toml::from_str(
            r#"
            [speak_gate]
            dry_run = false
            peak_windows = [
              { start = "09:00", end = "12:00" },
              { start = "14:00", end = "18:00", weekdays_only = true },
            ]
            "#,
        )
        .expect("片段必须能反序列化");
        assert!(!config.speak_gate().dry_run());
        assert!(config.speak_gate().enabled());
        assert!(config.speak_gate().peak_windows()[0].weekdays_only());
        assert!(config.speak_gate().validate().is_ok());
    }

    #[test]
    fn speak_gate_rejects_a_bad_clock_a_wrapped_window_and_an_inverted_factor() {
        let bad_zone = ProactiveConfig {
            speak_gate: SpeakGateConfig::default().with_timezone("Not/AZone"),
            ..ProactiveConfig::default()
        };
        let error = bad_zone.validate().expect_err("非法时区必须拒绝");
        assert!(error.to_string().contains("timezone"), "{error}");

        let wrapped = ProactiveConfig {
            speak_gate: SpeakGateConfig::default()
                .with_windows(vec![SpeakGateWindow::at("22:00", "02:00", true)]),
            ..ProactiveConfig::default()
        };
        let error = wrapped.validate().expect_err("跨午夜必须拒绝");
        assert!(error.to_string().contains("peak_windows"), "{error}");

        let loud_recent = ProactiveConfig {
            speak_gate: SpeakGateConfig {
                recent_chat_factor: 1.5,
                ..SpeakGateConfig::default()
            },
            ..ProactiveConfig::default()
        };
        assert!(loud_recent.validate().is_err());

        let flat_long = ProactiveConfig {
            speak_gate: SpeakGateConfig {
                long_silence_factor: 0.5,
                ..SpeakGateConfig::default()
            },
            ..ProactiveConfig::default()
        };
        assert!(flat_long.validate().is_err());

        let overlap = ProactiveConfig {
            speak_gate: SpeakGateConfig {
                recent_chat_secs: 21_600,
                long_silence_secs: 21_600,
                ..SpeakGateConfig::default()
            },
            ..ProactiveConfig::default()
        };
        assert!(overlap.validate().is_err());

        let evening = SpeakGateConfig::default()
            .with_windows(vec![SpeakGateWindow::at("18:00", "24:00", false)]);
        assert!(evening.validate().is_ok(), "24:00 是合法的当天终点");
    }
}
