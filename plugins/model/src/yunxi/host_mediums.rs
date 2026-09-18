//! 宿主自己声明的**媒介**（台账 §1.2 规则 A / §1.3 的对称形态）。
//!
//! Core 不认识"打电话"这件事：它没有通话的内容模型，也没有通话的投递语义，而且
//! **生产代码从不构造它**。所以媒介和事件种类一样由宿主声明——声明**名字**与 Core
//! 判这条动作需要的两个属性：
//!
//! | 属性 | Core 用它做什么 |
//! |---|---|
//! | `rings_peer` | 会响的媒介必须有**人**作为目标（会话不是可拨号对象） |
//! | `speech_only` | 只能出声的媒介不许带图 / 表情 / 唱歌 |
//!
//! **加一个新的媒介因此只动这个文件**：一个常量、一条声明。与 `host_perception.rs`
//! 同形——那边声明的知觉种类，这边声明的媒介；Core 两样都只拥有"属性意味着什么"。
//!
//! 为什么属性写在动作上而不是查能力快照：`SpeakAction::validate()` 与上下文无关，
//! 反序列化也会走到它（本仓的规矩是"反序列化不能比意图路径宽松"）。放快照就得把校验
//! 拆成两层，而反序列化那条路会漏掉"媒介与内容配不配"这条规则。宿主声明自己的媒介属性，
//! 与它声明工具 `effect` 是同一套信任模型。

use yunxi_core::{HostForm, HostMedium, MessageContent, SpeakMedium};

/// QQ 语音通话：**会响在对方手机上**，而且只能承载说话。
///
/// 名字按宿主声明的事件种类同规矩：稳定、小写、点分。Core 不解析它，只用它标识与展示。
pub(crate) const QQ_CALL_MEDIUM_NAME: &str = "qq.call";

/// 声明 QQ 语音通话这个媒介。
///
/// 返回 `Result` 是因为名字要过 Core 的形状校验（非空、有界、小写点分、不含 NUL）——
/// 那是 Core 的判据，不是这里的。调用方直接 `expect`：常量写错了应该在启动/首次使用时
/// 立刻炸，而不是静默退化成一个没名字的媒介。
///
/// **调用点变了**（2026-09-19）：以前是宿主在组织措辞之前选媒介，现在是投递层在
/// 决定"这次主动接触改走电话"时，用这个声明把**同一个动作**重建成通话动作
/// （见 `delivery::QqActionAdapter::should_place_reach_out_call`）。声明与 Core 的
/// 判据（`rings_peer` / `speech_only`）因此仍然作用在这条路上。
pub(crate) fn qq_call_medium() -> SpeakMedium {
    SpeakMedium::HostDeclared(
        HostMedium::new(QQ_CALL_MEDIUM_NAME, true, true).expect("常量媒介名必须是 Core 认得的形状"),
    )
}

/// 这个媒介是不是宿主声明的通话（供需要按具体媒介分派的地方用）。
///
/// 注意：**Core 侧没有对应物**——Core 只按属性判，不按名字判。这个名字只在本宿主内部
/// 有意义（比如日志与"这一通是电话"的分支）。
pub(crate) fn is_call(medium: &SpeakMedium) -> bool {
    medium.declared().map(HostMedium::name) == Some(QQ_CALL_MEDIUM_NAME)
}

// ------------------------------------------------------------- 内容形态
//
// 与媒介同形：宿主声明**名字与属性**，Core 只拥有"属性意味着什么"。
//
// Core 里没有任何一个具体内容形态的名字——`voice` / `sing` / `sticker` 是 QQ 这边的
// 词汇，它们**只住在这个文件里**。加一个新的形态因此只需要在这里加一个常量 + 一条
// 声明，Core 零改动（这正是 `docs/core-abstractions-ledger.md` §8 定的度量）。

/// 语音条：说得出来，所以能搭在只能出声的媒介（电话）上。
pub(crate) const QQ_VOICE_FORM: &str = "qq.voice";
/// 唱歌：要一个旋律模板，而电话那条通道承载不了。
pub(crate) const QQ_SING_FORM: &str = "qq.sing";
/// 表情包：素材库的键；只发一张表情本身就是一条完整回复。
pub(crate) const QQ_STICKER_FORM: &str = "qq.sticker";

/// 声明语音条。
pub(crate) fn voice_form() -> HostForm {
    HostForm::new(QQ_VOICE_FORM)
        .with_speech_compatible(true)
        .with_history_label("语音")
}

/// 声明唱歌，并带上宿主侧的旋律模板名。模板名是宿主的（`sing_reply::templates`
/// 从自建服务取），Core 只把它当不透明载荷透传。
pub(crate) fn sing_form(template: &str) -> HostForm {
    HostForm::new(QQ_SING_FORM)
        .with_detail(template)
        .with_history_label("唱歌")
}

/// 声明表情包，并带上素材库里的键。素材库归宿主所有，模型永远不能指定文件。
pub(crate) fn sticker_form(label: &str) -> HostForm {
    HostForm::new(QQ_STICKER_FORM)
        .with_detail(label)
        .with_history_label("表情包")
        .with_history_detail(true)
        .with_stands_alone(true)
}

fn form_name(content: &MessageContent) -> Option<&str> {
    content.form().map(HostForm::name)
}

/// 这条内容的形态是不是宿主声明的语音条。
pub(crate) fn is_voice(content: &MessageContent) -> bool {
    form_name(content) == Some(QQ_VOICE_FORM)
}

/// 这条内容的形态是不是宿主声明的唱歌。
pub(crate) fn is_sing(content: &MessageContent) -> bool {
    form_name(content) == Some(QQ_SING_FORM)
}

/// 唱歌用的旋律模板名；不是唱歌时为 `None`。
pub(crate) fn sing_template(content: &MessageContent) -> Option<&str> {
    is_sing(content)
        .then(|| content.form().and_then(HostForm::detail))
        .flatten()
}

/// 这一轮要附带的表情包素材键；不是表情包时为 `None`。
pub(crate) fn sticker_label(content: &MessageContent) -> Option<&str> {
    (form_name(content) == Some(QQ_STICKER_FORM))
        .then(|| content.form().and_then(HostForm::detail))
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 声明的属性必须与宿主实际的投递方式一致——这是**声明的诚实度**（台账 §1.2 规则 B）。
    ///
    /// 判错的具体代价：`rings_peer` 若写成 false，Core 就不会要求"目标必须是人"，
    /// 于是"给这个群打电话"能构造出来，而宿主根本拿不到被叫号；`speech_only` 若写成
    /// false，Core 会放行带图的通话，而那通电话只能沉默。
    #[test]
    fn the_call_medium_declares_what_the_host_actually_does() {
        let medium = qq_call_medium();
        assert!(medium.rings_peer(), "打电话会响在对方手机上");
        assert!(medium.is_speech_only(), "电话只能承载说得出来的内容");
        assert!(is_call(&medium));
        assert_eq!(medium.as_str(), QQ_CALL_MEDIUM_NAME);
        // 消息不是宿主声明的媒介：它是 Core 自己 typed 的那一个。
        assert!(!SpeakMedium::Message.rings_peer());
        assert!(!SpeakMedium::Message.is_speech_only());
        assert!(!is_call(&SpeakMedium::Message));
    }

    /// 宿主的声明必须**能过 Core 的规则**，而 Core 也必须按它挡住错的形状。
    ///
    /// 这条把"宿主声明"与"Core 判据"接起来——正是这次解耦最容易悄悄断掉的地方：
    /// 属性写对了但目标配错、或者 Core 改成按名字判，都会在这里响。
    #[test]
    fn the_declared_call_medium_agrees_with_core_rules() {
        use yunxi_core::{
            ActionMetadata, ActionValidationError, MessageContent, PersonId, ProactiveMotive,
            ProposedAction, SpeakAction, SpeakTarget,
        };

        // 打给人：合法（开场白是能说出来的内容）。
        let action = SpeakAction::proactive(
            PersonId::new(),
            MessageContent::text("喂，是我"),
            ProactiveMotive::CheckIn,
            qq_call_medium(),
        )
        .expect("打电话给人应该合法");
        assert!(is_call(&action.medium));

        // 打电话给**会话**：Core 必须挡住——会话不是可拨号对象，宿主拿不到被叫号。
        // 这条保证"宿主声明的 rings_peer"真的被 Core 用起来了。
        let conversation_target = SpeakAction::with_metadata(
            SpeakTarget::Conversation(yunxi_core::ConversationId::new()),
            qq_call_medium(),
            MessageContent::text("喂，是我"),
            false,
            None,
            Some(ProactiveMotive::CheckIn),
            ActionMetadata::new().expect("metadata"),
        )
        .expect_err("会话不是可拨号对象");
        assert!(
            matches!(
                conversation_target,
                ActionValidationError::RingingMediumRequiresAPersonTarget
            ),
            "{conversation_target:?}"
        );

        // 带表情打电话：Core 也要挡住（只能出声）。
        let with_sticker = SpeakAction::proactive(
            PersonId::new(),
            MessageContent::text("cat")
                .with_form(sticker_form("猫猫歪头"))
                .expect("form"),
            ProactiveMotive::CheckIn,
            qq_call_medium(),
        )
        .expect_err("电话承载不了表情");
        assert!(
            with_sticker.to_string().contains("speech-only"),
            "{with_sticker}"
        );

        // 序列化往返：媒介是动作的一部分，宿主声明的那两个属性必须原样回来。
        let encoded =
            serde_json::to_value(ProposedAction::Speak(action.clone())).expect("serialize");
        let decoded: ProposedAction = serde_json::from_value(encoded).expect("deserialize");
        match decoded {
            ProposedAction::Speak(decoded) => {
                assert!(is_call(&decoded.medium), "往返之后还是那个媒介");
                assert_eq!(decoded.medium, action.medium);
            }
            other => panic!("解出来不是 Speak: {other:?}"),
        }
    }
}
