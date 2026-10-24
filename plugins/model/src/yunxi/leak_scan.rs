//! 可见正文的**内部标记漏出扫描**。
//!
//! # 为什么要有它
//!
//! 指标表里有一条判据是硬的：**内部标记漏出率必须为 0**
//! （见 [`docs/yunxi-eval-protocol.md`] §2），而且本仓库**有真实事故先例**。
//!
//! 但今天防这件事的全是**事前**手段：`clean_generated_text` 会剥、
//! `reply_text_leaks_internal_reasoning` 会挡、各处 sanitize 会清。
//! 事前手段的问题是**它只管自己那条路**：换一条路径、或者多出一个新的标记，
//! 就没有任何东西会注意到——发出去的字里带着 `[[BUBBLE]]`，而所有检查都是绿的。
//!
//! 所以这里补的是**事后**那一半：拿她**真正会发出去的那份正文**（对话语料
//! `yunxi_dialogue_samples.reply`）来扫。事前 = 不让它出门；事后 = 出了门要有人喊。
//! 两者缺一不可。
//!
//! # 词表只有一份
//!
//! 标记散落在好几个模块里，各自都是自己那个功能的权威拼写。这里**引用它们**，
//! 而不是抄一份字面量：抄一份的话，改了常量这里不会跟着变，
//! 而"扫不到真正的泄露"正是这个模块唯一要避免的失败。
//! 只有那些在源码里本来就只以字面量出现的（`<think>` 这类），才在这里落成字面量。
//!
//! # 不做什么
//!
//! 不在这里清洗、不改正文、不做拦截。**扫描器只看不碰**——它的产物是"有没有漏"，
//! 由调用方决定怎么办（今天是记一条门禁红）。

use super::core_model::{
    CORE_BUBBLE_MARKER, CORE_LATER_MARKER, CORE_SING_MARKER, CORE_STICKER_MARKER,
    CORE_VOICE_MARKER, reply_text_leaks_internal_reasoning,
};
use crate::model::{
    LEGACY_FOLLOW_UP_MARKER, LEGACY_SILENCE_MARKER, REPLY_OR_TOOL_PROTOCOL_MARKERS,
};

/// 内部标记全集。**引用常量，不抄字面量**（见模块文档）。
///
/// 那些在源码里本来就只以字面量存在的标记，在这里落成字面量并注明出处；
/// 将来把它们提成常量时，这里应当跟着改成引用。
pub(crate) const INTERNAL_MARKERS: &[&str] = &[
    // Core 的动作标记（core_model.rs 的常量）。
    CORE_BUBBLE_MARKER,
    CORE_VOICE_MARKER,
    CORE_SING_MARKER,
    CORE_STICKER_MARKER,
    CORE_LATER_MARKER,
    // 回复/工具协议标记（semantic.rs 的常量）。
    // 注意：这是一个**切片**，展开写会让"常量改了这里不跟着变"重新出现，
    // 所以下面单独用一个函数把它并进来。
    // 历史遗留标记。
    LEGACY_FOLLOW_UP_MARKER,
    LEGACY_SILENCE_MARKER,
    // 推理与传输标记：源码里只以字面量出现（`clean_generated_text`、
    // `core_model` 的剥离逻辑各自内联），所以这里也只能落字面量。
    "<think>",
    "</think>",
    "<|im_start|>",
    "<|im_end|>",
    "<|endoftext|>",
    // 正文包裹：模型偶尔会把正文套起来，两个方向都算漏出。
    "<消息正文>",
    "</消息正文>",
];

/// 一次命中。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Leak {
    /// 命中的那个标记本身（原样，便于直接写进门禁理由）。
    pub(super) marker: String,
    /// 它是不是"内部判断的说法"（而不是协议标记）。
    pub(super) kind: LeakKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum LeakKind {
    /// 协议/传输标记。
    Marker,
    /// 内部判断的口吻（"没有点到我"这类）。
    ReasoningPhrase,
}

impl LeakKind {
    #[must_use]
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Marker => "marker",
            Self::ReasoningPhrase => "reasoning",
        }
    }
}

/// 扫一段可见正文，返回命中的全部泄露。
///
/// 命中**不去重**：同一段里出现两次 `[[BUBBLE]]` 与出现一次都算事故，
/// 但计数本身对排查有用（一处漏出常常是同一处逻辑重复触发）。
#[must_use]
pub(super) fn scan(text: &str) -> Vec<Leak> {
    let mut leaks = Vec::new();
    for marker in markers() {
        if text.contains(marker) {
            leaks.push(Leak {
                marker: (*marker).to_owned(),
                kind: LeakKind::Marker,
            });
        }
    }
    // 事前那道判断（内部判断的口吻）在这里复用同一份实现：
    // 两处各写一份词表，迟早会出现"事前挡的和事后扫的不是同一批"。
    if reply_text_leaks_internal_reasoning(text) {
        leaks.push(Leak {
            marker: "<内部判断口吻>".to_owned(),
            kind: LeakKind::ReasoningPhrase,
        });
    }
    leaks
}

/// 标记全集：本文件的字面量 + 协议标记常量。
///
/// 单独一个函数是为了让"协议标记那份常量"真的被引用到——
/// 直接写进 `INTERNAL_MARKERS` 列表时，`&[&str]` 里没法展开一个切片。
fn markers() -> Vec<&'static str> {
    let mut all: Vec<&'static str> = INTERNAL_MARKERS.to_vec();
    all.extend(REPLY_OR_TOOL_PROTOCOL_MARKERS.iter().copied());
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **每一族标记都要能扫出来。** 少扫一族 = 那一族的漏出永远看不见。
    #[test]
    fn every_marker_family_is_detected() {
        for marker in markers() {
            let text = format!("她说了一句{marker}然后接着写");
            let leaks = scan(&text);
            assert!(
                leaks.iter().any(|leak| leak.marker == marker),
                "{marker} 没被扫出来：{leaks:?}"
            );
        }
    }

    /// **词表不许悄悄变短。**
    ///
    /// 上面那条逐族用例遍历的是 `markers()` **自己**——把一族标记从列表里删掉，
    /// 它只会少跑一次，**不会红**（写这条之前正好踩了一次：删掉推理标记，全绿）。
    /// 所以这里把必须覆盖的族**独立列一份**：这是一份契约，不是实现的镜像。
    ///
    /// 反过来不成立：**新增**标记不会让这条红（只查"少了没有"），
    /// 那是刻意的——加词表是好事，不该被测试拦着。
    #[test]
    fn the_marker_vocabulary_covers_the_required_families() {
        const REQUIRED: &[&str] = &[
            // Core 动作标记
            "[[BUBBLE]]",
            "[[VOICE]]",
            "[[SING",
            "[[STICKER",
            "[[LATER]]",
            // 历史遗留
            "[[NEXT_MESSAGE]]",
            "[sp]",
            // 回复/工具协议
            "[[REPLY_ACTION]]",
            "[[/REPLY_ACTION]]",
            "[[TOOL_CALL]]",
            "[[/TOOL_CALL]]",
            "[[INTERACTION_CUES]]",
            "[[/INTERACTION_CUES]]",
            // 推理与传输
            "<think>",
            "</think>",
            "<|im_start|>",
            "<|im_end|>",
            "<|endoftext|>",
            // 正文包裹
            "<消息正文>",
            "</消息正文>",
        ];
        let covered = markers();
        for required in REQUIRED {
            assert!(
                covered.contains(required),
                "词表少了一族：{required}——那一族的漏出会永远看不见"
            );
            assert!(
                !scan(&format!("x{required}y")).is_empty(),
                "{required} 躺在词表里但扫不出来"
            );
        }
    }

    /// **协议标记常量那份必须真的被扫到**（而不是只躺在列表里）。
    ///
    /// 这条单独写，是因为协议标记是通过 `extend` 并进来的，不是写在字面量列表里——
    /// 一旦有人把 `extend` 那行删掉，上面那条逐族用例仍会绿（它遍历的是 `markers()`）。
    #[test]
    fn the_protocol_marker_constant_is_reachable() {
        let leaks = scan("正常一句话[[TOOL_CALL]]{\"name\":\"x\"}");
        assert!(
            leaks.iter().any(|leak| leak.marker == "[[TOOL_CALL]]"),
            "协议标记没被扫到：{leaks:?}"
        );
    }

    /// **正常聊天不许被误判。** 假阳性会让这条门禁变成噪声，然后被忽略。
    #[test]
    fn ordinary_chat_is_not_flagged() {
        for text in [
            "在的，怎么啦",
            "我今天有点累，先睡了",
            "这个我不太确定，等我查一下",
            "嗯嗯好的",
            "晚安",
            // 单个方括号、单个尖括号都不该命中。
            "[图片] 这个好看",
            "a < b 而且 c > d",
        ] {
            let leaks = scan(text);
            assert!(leaks.is_empty(), "{text} 被误判成泄露：{leaks:?}");
        }
    }

    /// 空正文不算泄露（沉默是合法取值）。
    #[test]
    fn empty_text_has_nothing_to_leak() {
        assert!(scan("").is_empty());
        assert!(scan("   ").is_empty());
    }

    /// 同步扫描只认结构舞台指示；口吻类元叙述走 `plan()` 分类器。
    #[test]
    fn stage_direction_only_is_reported_as_internal_reasoning() {
        let leaks = scan("（先不接话）");
        assert!(
            leaks
                .iter()
                .any(|leak| leak.kind == LeakKind::ReasoningPhrase),
            "整段括号舞台指示应被扫到：{leaks:?}"
        );
        let phrases = scan("没有点到我，那我不接了");
        assert!(
            phrases
                .iter()
                .all(|leak| leak.kind != LeakKind::ReasoningPhrase),
            "不得再用词表扫口吻：{phrases:?}"
        );
    }
}
