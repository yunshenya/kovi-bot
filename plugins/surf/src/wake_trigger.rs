// SPDX-License-Identifier: GPL-3.0-only
//! M13 + M16-M18 wake triggering for the reserved2 engine: which incoming message wakes
//! the agent and why, wake priority, batch window and the per-minute/per-hour
//! wake rate gate. Ported from surfcore `src/bridge.js` (59ec306).
//!
//! The persona-specific "is this about the AI" vocabulary is the only part
//! that is not hard-coded: surfcore bakes 小鲸鱼/DeepSeek words into
//! `isDirectedAtAi`; here that pattern is an [`AddressMatcher`] field. The
//! default reproduces surfcore exactly (used by the parity tests); the 芸汐
//! role pack supplies its own (`assets/characters/yunxi/character.json`).

use std::sync::LazyLock;

use fancy_regex::Regex;

use crate::js::{self, Val};
use crate::rng::Rng;

/// `WAKE_PRIORITY` — surfcore `src/bridge.js:13924`.
pub const WAKE_PRIORITY: [(&str, f64); 12] = [
    ("private", 100.0),
    ("atMention", 90.0),
    ("question", 80.0),
    ("speaker", 75.0),
    ("nameMention", 70.0),
    ("keyword", 60.0),
    ("anyMessage", 50.0),
    ("replyCheck", 40.0),
    ("timeout", 30.0),
    ("history", 25.0),
    ("backlog", 22.0),
    ("proactiveCheck", 20.0),
];

/// `wakePriorityV2` — surfcore `src/bridge.js:13942`. Sub-typed reasons such
/// as `keyword:芸汐` use their base name.
pub fn wake_priority_v2(reason: &Val) -> f64 {
    let s = reason.to_string_or_empty();
    let base = s.split(':').next().unwrap_or("");
    // 宿主层新加的「大群直呼」不在 surfcore 的优先级表里；它和提问同级，
    // 否则排进 pending 队列时会被已有唤醒压掉。
    if base == "directAddress" {
        return 78.0;
    }
    // 收尾后的接话是宿主层加的软唤醒：比 replyCheck 高一档，但低于提问，
    // 免得压过已经排队的正常唤醒。
    if base == "followUp" {
        return 45.0;
    }
    WAKE_PRIORITY
        .iter()
        .find(|(k, _)| *k == base)
        .map_or(0.0, |(_, p)| *p)
}

/// Default batch window. surfcore `src/bridge.js:13989`.
pub const BATCH_WINDOW_DEFAULT_MS: f64 = 8000.0;
/// Minimum batch window. surfcore `src/bridge.js:13989`.
pub const BATCH_WINDOW_MIN_MS: f64 = 1000.0;

/// `Math.max(1000, Number(st.wakeConfig?.batchWindowMs) || 8000)` —
/// surfcore `src/bridge.js:13989`.
pub fn batch_window_ms(configured: &Val) -> f64 {
    js::max(
        BATCH_WINDOW_MIN_MS,
        js::or_num(configured.to_number(), BATCH_WINDOW_DEFAULT_MS),
    )
}

/// surfcore's AI-mention pattern in `isDirectedAtAi` — `src/bridge.js:11190`.
/// Contains the 小鲸鱼 persona's names; kovi uses the 芸汐 pattern from the
/// role pack instead.
pub const SURFCORE_AI_MENTION_SOURCE: &str = r"deepseek|claude|chatgpt|gpt|肥鱼|小鲸鱼|鲸鱼|d指导|d老师|d师傅|深度求索|\bds\b|ai|人工智障|机器人|模型";

macro_rules! re {
    ($name:ident, $src:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| js::regex($src, ""));
    };
}

// surfcore `src/bridge.js:11191-11200`
re!(
    CHALLENGE_RE,
    "强|弱|行不行|能不能|会不会|是不是|一半|水平|垃圾|废物|白嫖|菜|不如|厉害|赢|输|比.*强|比.*弱"
);
re!(QUESTION_RE, r"[?？吗呢吧]|怎么|为什么|哪|谁");
re!(
    YOU_RE,
    r"(你|您).{0,10}(吗|呢|？|\?|怎么|是不是|能不能|行不行|有没有|有|没有|比|不如|强|弱|一半|厉害|垃圾|菜|赢|输)"
);
re!(
    YOU_START_RE,
    "^(你|您)(是不是|行不行|能不能|会不会|觉得|有|没有)"
);
re!(
    YOU_ARE_RE,
    r"(你|您)是[^？?。！!]{0,14}(还是|或者|吗|么|？|\?)"
);
re!(
    NUDGE_RE,
    "怎么不说话|人呢|回我|说话啊|理我|别装死|在不在|装死|说话"
);
// 大群直呼用的更窄版本：排除“你们…”（对一群人说的），也排除正文里
// 随便出现“说话”两个字（“说话那一节”不是叫她）。`NUDGE_RE` 太宽，只
// 在整句很短时才算直呼。
//
// 只认「你/您 + 紧贴的谓语」这一种说法（“你觉得呢”“你能不能上这个控制台”）。
// 旧判据是 `(你|您)(?!们).{0,10}(吗|呢|？|…)`：`你` 与后面任何一个疑问标记
// 之间允许隔 10 个字，于是「名词短语 + 吗」的提问也算直呼 —— 2026-11-12
// 09:01 群 751966140，大肥鱼喵在对别人说「你锅够大吗」（问锅够不够大），
// 她醒了并回「鲸鱼做剁椒鱼头，那得用浴缸当锅吧」。那种「你 + 名词」的提问
// 指向的是听话人而不是她。句首前 3 个字留给口语前缀（“那”“诶”）。
// 唯一保留的领属名词是「主人」：「你主人是谁/对你怎么样」问的肯定是她，
// 线上（2026-11-11 03:02 群 751966140）这类问题一天能问好几遍。
re!(
    DIRECT_YOU_RE,
    r"^(?:.{0,3})?(你|您)(?!们)(觉得|认为|知道|怎么看|怎么想|怎么说|说|讲|叫什么|主人|是不是|能不能|会不会|要不要|行不行|有没有)"
);
re!(SHORT_KW_RE, "^[a-z0-9]+$");

// 收尾接话的第二人称：排除“你们”（对一群人说的）。
re!(FOLLOW_UP_SECOND_PERSON_RE, r"(你|您)(?!们)");
// 收尾接话里的问句标记。只判断「这一句是不是在问她」，不做句法分析。
re!(
    FOLLOW_UP_QUESTION_RE,
    r"[?？]|吗|呢|怎么|为什么|为啥|哪|谁|多少|是不是|能不能|要不要|行不行|有没有|好不好"
);

/// 收尾接话的内容门槛：只认「这一句像是在跟她说话」。
///
/// 收尾后的 120 秒里，参与者说的**任何**一句都会唤醒她，于是「被我发现问题
/// 然后改了」「byd」「[图片]」这类自言自语也会把她叫起来（2026-11-12 09:19
/// 群 784469488：她收尾 10 秒后的一句「被我发现问题然后改了」，被限流拖到
/// 两分钟后才回）。这里只放行三类：叫她的名字、第二人称「你/您」（不含
/// 「你们」）、问句；其余当背景消息吞掉。
pub fn follow_up_reads_as_addressed(text: &str, self_nickname: &str) -> bool {
    let lower = text.to_lowercase();
    if !self_nickname.is_empty() && lower.contains(&self_nickname.to_lowercase()) {
        return true;
    }
    js::test(&FOLLOW_UP_SECOND_PERSON_RE, &lower) || js::test(&FOLLOW_UP_QUESTION_RE, &lower)
}

/// Persona-dependent address detection (`isDirectedAtAi`,
/// `isDirectAddress`, the keyword part of `evaluateWakeTriggerV2`).
#[derive(Debug)]
pub struct AddressMatcher {
    ai_mention: Regex,
    /// `cfg.social.mustReplyKeywords` — surfcore `src/bridge.js:11180`.
    pub must_reply_keywords: Vec<String>,
}

impl AddressMatcher {
    /// `ai_mention_source` is a JS regex source (no flags), tested against the
    /// lower-cased text.
    pub fn new(ai_mention_source: &str, must_reply_keywords: Vec<String>) -> AddressMatcher {
        AddressMatcher {
            ai_mention: js::regex(ai_mention_source, ""),
            must_reply_keywords,
        }
    }

    /// The matcher surfcore ships (parity reference).
    pub fn surfcore_default(must_reply_keywords: Vec<String>) -> AddressMatcher {
        AddressMatcher::new(SURFCORE_AI_MENTION_SOURCE, must_reply_keywords)
    }

    /// `isDirectedAtAi` — surfcore `src/bridge.js:11188`.
    pub fn is_directed_at_ai(&self, text: &Val) -> bool {
        let lower = text.to_string_or_empty().to_lowercase();
        let ai_mention = js::test(&self.ai_mention, &lower);
        let challenge = js::test(&CHALLENGE_RE, &lower);
        let question = js::test(&QUESTION_RE, &lower);
        if ai_mention && (question || challenge) {
            return true;
        }
        js::test(&YOU_RE, &lower)
            || js::test(&YOU_START_RE, &lower)
            || js::test(&YOU_ARE_RE, &lower)
            || js::test(&NUDGE_RE, &lower)
    }

    /// `isDirectAddress` — surfcore `src/bridge.js:11174`. `self_nickname` is
    /// compared as given (surfcore keeps it lower-cased at startup).
    pub fn is_direct_address(
        &self,
        text: &Val,
        self_id: &Val,
        kind: &str,
        self_nickname: &str,
    ) -> bool {
        if kind != "group" {
            return true;
        }
        let lower = text.to_string_or_empty().to_lowercase();
        let self_id = self_id.to_string_or_empty();
        if !self_id.is_empty() && lower.contains(&format!("@{self_id}")) {
            return true;
        }
        if !self_nickname.is_empty() && lower.contains(self_nickname) {
            return true;
        }
        if self
            .must_reply_keywords
            .iter()
            .any(|kw| lower.contains(&kw.to_lowercase()))
        {
            return true;
        }
        self.is_directed_at_ai(text)
    }

    /// 大群档位专用的「直呼」判定：只认明确对**单个人**说的「你/您」，
    /// 不把 `你们…`、正文里随便出现的「说话」当成叫她。
    ///
    /// 这是 [`AddressMatcher::is_direct_address`] 的窄子集，不参与 surfcore
    /// 的 `isDirectAddress` parity；小群仍走原来的宽判定。
    pub fn is_direct_you(&self, text: &Val) -> bool {
        let lower = text.to_string_or_empty().to_lowercase();
        if js::test(&DIRECT_YOU_RE, &lower) {
            return true;
        }
        // 纯 nudge（“人呢”“你说话啊”）只在整句很短时算；长句里的“说话”
        // 是普通词（线上踩过“说话那一节”被当成直呼）。
        if lower.chars().count() <= 12 && js::test(&NUDGE_RE, &lower) {
            return true;
        }
        self.must_reply_keywords
            .iter()
            .any(|kw| lower.contains(&kw.to_lowercase()))
    }

    /// 群聊里 `question` 用的判据：只认「你/您 + 紧贴的谓语」（“你觉得呢”
    /// “你能不能上这个控制台”）。
    ///
    /// 比 [`is_direct_you`] 还窄一档，故意不含 `must_reply_keywords`（“在吗”）
    /// 与短 nudge（“人呢”“说话啊”）：这两类在群里多半是在问别人，线上
    /// 2026-11-13 也见过「还在吗」把她叫醒、她接一句才发现不是在问她。
    /// 真要叫她，@ 与名字两条硬通道仍然在。
    pub fn is_question_for_her(&self, text: &Val) -> bool {
        js::test(&DIRECT_YOU_RE, &text.to_string_or_empty().to_lowercase())
    }

    /// `evaluateWakeTriggerV2` — surfcore `src/bridge.js:13280`. Returns the
    /// wake reason, or `None` when the message should not wake the agent.
    /// `triggers` is `st.wakeConfig.triggers`; `event` the OneBot event;
    /// `large` the group-tier verdict.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_wake_trigger_v2(
        &self,
        triggers: &Val,
        event: &Val,
        kind: &str,
        plain: &Val,
        quote_target_is_self: bool,
        large: bool,
        self_nickname: &str,
        rng: &mut dyn Rng,
    ) -> Option<String> {
        if kind == "private" {
            return Some("private".into());
        }
        let tr = triggers;
        if tr.get("anyMessage").truthy() && !large {
            return Some("anyMessage".into());
        }
        // @ 段一次扫完：`at_self` 是「叫她」，`at_other` 是「这条消息在 @ 别人」。
        // 后者对 question 很重要——2026-11-13 线上「Sir 哥 你那个店铺有推荐吗」
        // 就是在问另一个人，旧判据却当成在问她。
        let self_id = event.get("self_id").or(&Val::str("")).to_js_string();
        let at_segments = event.get("message").as_array();
        let at_mentioned = |wanted_self: bool| {
            at_segments.is_some_and(|segs| {
                segs.iter().any(|segment| {
                    segment.get("type").as_str() == Some("at")
                        && (segment.get("data").get("qq").to_js_string() == self_id) == wanted_self
                })
            })
        };
        let at_self = at_mentioned(true);
        let at_other = at_mentioned(false);
        if tr.get("atMention").truthy() && (at_self || quote_target_is_self) {
            return Some("atMention".into());
        }
        if tr.get("nameMention").truthy() && !self_nickname.is_empty() {
            let lower = plain.to_string_or_empty().to_lowercase();
            if lower.contains(&self_nickname.to_lowercase()) {
                return Some("nameMention".into());
            }
        }
        if !large && let Some(keywords) = tr.get("keywords").as_array().filter(|k| !k.is_empty()) {
            {
                let lower = plain.to_string_or_empty().to_lowercase();
                for kw in keywords {
                    let kw_str = kw.to_string_or_empty().to_lowercase();
                    if kw_str.is_empty() {
                        continue;
                    }
                    let hit = if js::test(&SHORT_KW_RE, &kw_str) && kw_str.len() <= 4 {
                        js::test(&js::regex(&format!(r"\b{kw_str}\b"), "i"), &lower)
                    } else {
                        lower.contains(&kw_str)
                    };
                    if hit {
                        return Some(format!("keyword:{}", kw.to_js_string()));
                    }
                }
            }
        }
        // 小群也不再拿「你…吗」当叫她。线上 2026-11-13 群 641996763 一天里
        // 5 次 question 唤醒全是误判（「你有懂的大佬吗」「气的不会被查吗」
        // 「Sir 哥 你那个店铺有推荐吗」「你怎么喜欢上这玩意了」「你直接去搜
        // 库拜来就有了」），群友当场说「咋老插话呢」。判据换成只认「你/您 +
        // 紧贴谓语」（见 [`AddressMatcher::is_question_for_her`]），并且这条
        // 消息 @ 了别人时一律不算。只是被「提到」（AI/机器人/模型）而没叫她
        // 的句子，也不再叫醒她。
        if !large && tr.get("question").truthy() && !at_other && self.is_question_for_her(plain) {
            return Some("question".into());
        }
        if let Some(ids) = tr.get("speakerIds").as_array().filter(|i| !i.is_empty()) {
            let speaker = event
                .get("user_id")
                .or(event.get("sender").get("user_id"))
                .or(&Val::str(""))
                .to_js_string();
            if !speaker.is_empty() && ids.iter().any(|id| id.to_js_string() == speaker) {
                let sender = event.get("sender");
                let label = if sender.get("card").truthy() {
                    sender.get("card").to_js_string()
                } else if sender.get("nickname").truthy() {
                    sender.get("nickname").to_js_string()
                } else {
                    speaker
                };
                return Some(format!("speaker:{label}"));
            }
        }
        let p = tr.get("probability").to_number();
        if !large && p > 0.0 && rng.random() < p {
            return Some("probability".into());
        }
        None
    }
}

/// Outcome of the wake rate gate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RateGate {
    Pass,
    /// Over the limit: retry after this many ms (never dropped).
    Deferred {
        retry_in_ms: f64,
    },
}

/// One-minute window. surfcore `src/bridge.js:13756`.
pub const RATE_MINUTE_MS: f64 = 60_000.0;
/// One-hour window. surfcore `src/bridge.js:13757`.
pub const RATE_HOUR_MS: f64 = 3_600_000.0;
/// Retry slop after the oldest wake leaves the window. surfcore `src/bridge.js:13765`.
pub const RATE_RETRY_SLOP_MS: f64 = 500.0;
/// Retry wait clamp. surfcore `src/bridge.js:13772`.
pub const RATE_RETRY_MIN_MS: f64 = 1000.0;
pub const RATE_RETRY_MAX_MS: f64 = 60_000.0;
pub const RATE_RETRY_FALLBACK_MS: f64 = 5000.0;

/// Rate-limit gate of `sendWakePromptV2` — surfcore `src/bridge.js:13753-13792`.
/// `token_guard` is the merged raw token-guard config (`enabled`,
/// `directBypassGap` checked with `!== false`).
pub fn rate_limit_gate_v2(
    wake_times: &[f64],
    now: f64,
    max_per_minute: &Val,
    max_per_hour: &Val,
    direct_wake: bool,
    token_guard: &Val,
) -> RateGate {
    let max_min = js::or_num(max_per_minute.to_number(), 0.0);
    let max_hour = js::or_num(max_per_hour.to_number(), 0.0);
    let within = |w: f64| -> Vec<f64> {
        let mut v: Vec<f64> = wake_times.iter().copied().filter(|t| now - t < w).collect();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        v
    };
    let recent_min = within(RATE_MINUTE_MS);
    let recent_hour = within(RATE_HOUR_MS);
    let direct_bypass = direct_wake
        && !token_guard.get("enabled").is_false()
        && !token_guard.get("directBypassGap").is_false();
    let min_hit = max_min > 0.0 && recent_min.len() as f64 >= max_min;
    let hour_hit = max_hour > 0.0 && recent_hour.len() as f64 >= max_hour;
    if direct_bypass || !(min_hit || hour_hit) {
        return RateGate::Pass;
    }
    let mut retry = 0.0_f64;
    if min_hit && let Some(first) = recent_min.first() {
        retry = js::max(retry, RATE_MINUTE_MS - (now - first) + RATE_RETRY_SLOP_MS);
    }
    if hour_hit && let Some(first) = recent_hour.first() {
        retry = js::max(retry, RATE_HOUR_MS - (now - first) + RATE_RETRY_SLOP_MS);
    }
    let wait = js::min(
        RATE_RETRY_MAX_MS,
        js::max(
            RATE_RETRY_MIN_MS,
            js::or_num(js::round(retry), RATE_RETRY_FALLBACK_MS),
        ),
    );
    RateGate::Deferred { retry_in_ms: wait }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::SeqRng;

    #[test]
    fn priorities() {
        assert_eq!(wake_priority_v2(&Val::str("keyword:芸汐")), 60.0);
        assert_eq!(wake_priority_v2(&Val::Null), 0.0);
        assert_eq!(batch_window_ms(&Val::Num(10.0)), 1000.0);
        assert_eq!(batch_window_ms(&Val::Undefined), 8000.0);
    }

    #[test]
    fn yunxi_matcher() {
        let m = AddressMatcher::new("芸汐|云汐|ai", vec!["在吗".into()]);
        assert!(m.is_directed_at_ai(&Val::str("芸汐你怎么看")));
        assert!(m.is_direct_address(&Val::str("在吗"), &Val::Undefined, "group", ""));
        assert!(!m.is_direct_address(&Val::str("今天天气不错"), &Val::Undefined, "group", ""));
    }

    /// 大群直呼必须比 `is_direct_address` 窄：排除“你们…”和长句里的
    /// “说话”，也排除「你 + 名词」的提问（问的是听话人，不是她）。
    /// 变异：把 `DIRECT_YOU_RE` 换回旧版 `(你|您)(?!们).{0,10}(吗|呢|？…)`
    /// 或把 `is_direct_you` 换回 `is_direct_address`，下面的反例立刻红。
    #[test]
    fn direct_you_excludes_plural_and_incidental_speech() {
        let m = AddressMatcher::new("芸汐|云汐|ai", vec!["在吗".into()]);
        for text in [
            "你能不能上这个控制台",
            "你觉得呢",
            "在吗",
            "你说话啊",
            // 「你主人…」问的肯定是她，收紧时不能一起丢掉。
            "你主人平时对你怎么样啊",
            "你主人是谁",
        ] {
            assert!(m.is_direct_you(&Val::str(text)), "{text}");
        }
        for text in [
            "那就这么定 等这轮聊完 我把那几条落到卡里说话那一节 改之前先给你看现在不动手",
            "你们有想过我这种普通网民的感受吗？",
            "今天天气不错",
            // 2026-11-12 09:01 群 751966140：「你锅够大吗」是在问另一个
            // 人的锅，旧判据把它算成大群直呼，她就插了一句剁椒鱼头。
            "你锅够大吗",
            // 同一类：名词短语 + 吗，指向听话人，不是在问她。
            "你这表情包哪来的",
            "诶你是在自己实现肥鱼吗",
        ] {
            assert!(!m.is_direct_you(&Val::str(text)), "{text}");
        }
    }

    /// 收尾接话只认「像在跟她说话」的一句。变异：把 `follow_up_reads_as_addressed`
    /// 改成恒 `true`，下面三条反例立刻红。
    #[test]
    fn follow_up_gate_reads_addressing() {
        for text in [
            "那你发一下",
            "你觉得呢",
            "在吗",
            "芸汐你刚才说的那个",
            "为啥",
        ] {
            assert!(follow_up_reads_as_addressed(text, "芸汐"), "{text}");
        }
        for text in [
            // 2026-11-12 09:19 群 784469488：收尾 10 秒后的一句自言自语。
            "被我发现问题然后改了",
            "因为被改过了",
            "byd",
            "所以蚂蚁起义的时候记得先管梵蒂冈",
            "你们俩聊",
        ] {
            assert!(!follow_up_reads_as_addressed(text, "芸汐"), "{text}");
        }
    }

    #[test]
    fn rate_gate_defers() {
        let now = 1_000_000.0;
        let g = rate_limit_gate_v2(
            &[now - 10_000.0],
            now,
            &Val::Num(1.0),
            &Val::Undefined,
            false,
            &Val::obj(),
        );
        assert_eq!(
            g,
            RateGate::Deferred {
                retry_in_ms: 50_500.0
            }
        );
        let mut rng = SeqRng::default();
        let m = AddressMatcher::surfcore_default(vec![]);
        let r = m.evaluate_wake_trigger_v2(
            &Val::obj(),
            &Val::obj(),
            "group",
            &Val::str("x"),
            false,
            false,
            "",
            &mut rng,
        );
        assert_eq!(r, None);
    }
}
