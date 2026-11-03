//! # 提示词配置模块
//!
//! 私聊人格只有一份：`persona`。群聊身份用代码里的群友身份块，不再把陪伴口径带进群里。
//! 场景差异仍写在 `system_prompt` / `private_prompt`。

use serde::{Deserialize, Serialize};
use tracing::info;

/// 提示词配置结构体
///
/// `persona` 是私聊陪伴口径；群聊身份走 [`Self::group_prompt`]。
/// `system_prompt` / `private_prompt` 只写各自场景的差异。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct Prompt {
    /// 人格：她是谁、什么脾气、怎么说话。私聊用这一份；群聊用群友身份。
    persona: String,
    /// 群聊场景差异（身份由 `GROUP_CHAT_IDENTITY` 提供，这里只写群里特有的部分）。
    system_prompt: String,
    /// 私聊场景差异（人格由 `persona` 提供，这里只写私聊特有的部分）。
    private_prompt: String,
    /// 每轮短画像。关掉后只在这个人有长期要求时下发旧档案块，称呼不再单独出现。
    #[serde(default = "default_portrait_enabled")]
    portrait_enabled: bool,
    /// 短画像里长期要求最多几条。默认 4，不能超过 Core 档案上限。
    #[serde(default = "default_portrait_max_requirement_lines")]
    portrait_max_requirement_lines: usize,
    /// 短画像里每一条长期要求最多多少字。默认 80。
    #[serde(default = "default_portrait_max_line_chars")]
    portrait_max_line_chars: usize,
    /// 短画像整段最多多少字。关系和称呼优先留下，装不下的长期要求从末尾丢掉。默认 640。
    #[serde(default = "default_portrait_max_chars")]
    portrait_max_chars: usize,
    /// 上下文交接。关掉后历史仍按条数裁，但不再注入交接块。
    #[serde(default = "default_handoff_enabled")]
    handoff_enabled: bool,
    /// 交接正文的字符上限。装不下时从末尾截断。默认 480。
    #[serde(default = "default_handoff_max_chars")]
    handoff_max_chars: usize,
}

fn default_portrait_enabled() -> bool {
    true
}

fn default_portrait_max_requirement_lines() -> usize {
    4
}

fn default_portrait_max_line_chars() -> usize {
    80
}

fn default_portrait_max_chars() -> usize {
    640
}

fn default_handoff_enabled() -> bool {
    true
}

fn default_handoff_max_chars() -> usize {
    480
}

impl Prompt {
    /// 私聊人格本体。群聊走 [`Self::group_prompt`]。
    pub fn persona(&self) -> &str {
        self.persona.as_str()
    }

    /// 群聊场景差异（不含人格）。
    pub fn system_prompt(&self) -> &str {
        self.system_prompt.as_str()
    }

    /// 私聊场景差异（不含人格）。
    pub fn private_prompt(&self) -> &str {
        self.private_prompt.as_str()
    }

    /// 每轮短画像是否下发。默认开。
    #[must_use]
    pub fn portrait_enabled(&self) -> bool {
        self.portrait_enabled
    }

    /// 短画像里长期要求最多几条。
    #[must_use]
    pub fn portrait_max_requirement_lines(&self) -> usize {
        self.portrait_max_requirement_lines
    }

    /// 短画像里每一条长期要求最多多少字。
    #[must_use]
    pub fn portrait_max_line_chars(&self) -> usize {
        self.portrait_max_line_chars
    }

    /// 短画像整段最多多少字。
    #[must_use]
    pub fn portrait_max_chars(&self) -> usize {
        self.portrait_max_chars
    }

    /// 历史顶到窗口或被按条数裁切时，是否注入交接块。默认开。
    #[must_use]
    pub fn handoff_enabled(&self) -> bool {
        self.handoff_enabled
    }

    /// 交接正文最多多少字。
    #[must_use]
    pub fn handoff_max_chars(&self) -> usize {
        self.handoff_max_chars
    }

    /// 群聊完整提示词：群友身份 + 群聊场景差异。
    ///
    /// 不用 [`Self::persona`]：那份是私聊陪伴口径（先体谅、再慢慢说清楚、再轻声鼓励），
    /// 拿到群里会把回复写成客服稿。私聊仍走 [`Self::direct_prompt`]。
    pub fn group_prompt(&self) -> String {
        compose_prompt(
            crate::model::chat_style::GROUP_CHAT_IDENTITY,
            &self.system_prompt,
        )
    }

    /// 私聊完整人格提示词：同一份 persona + 私聊场景差异。
    pub fn direct_prompt(&self) -> String {
        compose_prompt(&self.persona, &self.private_prompt)
    }

    /// 验证提示配置
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.persona.trim().is_empty() {
            return Err(anyhow::anyhow!("人格提示词（prompt.persona）不能为空"));
        }

        if self.persona.len() < 10 {
            return Err(anyhow::anyhow!("人格提示词太短，至少需要10个字符"));
        }

        if self.system_prompt.trim().is_empty() {
            return Err(anyhow::anyhow!("群聊提示词不能为空"));
        }

        if self.private_prompt.trim().is_empty() {
            return Err(anyhow::anyhow!("私聊提示词不能为空"));
        }

        if self.system_prompt.len() < 10 {
            return Err(anyhow::anyhow!("群聊提示词太短，至少需要10个字符"));
        }

        if self.private_prompt.len() < 10 {
            return Err(anyhow::anyhow!("私聊提示词太短，至少需要10个字符"));
        }

        if self.portrait_max_requirement_lines == 0
            || self.portrait_max_requirement_lines > yunxi_core::MAX_PERSON_PROFILE_FACTS
        {
            return Err(anyhow::anyhow!(
                "prompt.portrait_max_requirement_lines 必须在 1 到 {} 之间",
                yunxi_core::MAX_PERSON_PROFILE_FACTS
            ));
        }
        if !(16..=200).contains(&self.portrait_max_line_chars) {
            return Err(anyhow::anyhow!(
                "prompt.portrait_max_line_chars 必须在 16 到 200 之间"
            ));
        }
        if self.portrait_max_chars < self.portrait_max_line_chars || self.portrait_max_chars > 2_000
        {
            return Err(anyhow::anyhow!(
                "prompt.portrait_max_chars 必须不小于单条上限，且不超过 2000"
            ));
        }
        if !(64..=2_000).contains(&self.handoff_max_chars) {
            return Err(anyhow::anyhow!(
                "prompt.handoff_max_chars 必须在 64 到 2000 之间"
            ));
        }

        info!("提示配置验证通过");
        Ok(())
    }
}

/// 拼装规则只有这一处：人格在前，场景差异在后，空的那一半不留下多余空行。
fn compose_prompt(persona: &str, scene: &str) -> String {
    let persona = persona.trim();
    let scene = scene.trim();
    match (persona.is_empty(), scene.is_empty()) {
        (true, true) => String::new(),
        (false, true) => persona.to_string(),
        (true, false) => scene.to_string(),
        (false, false) => format!("{persona}\n\n{scene}"),
    }
}

impl Default for Prompt {
    fn default() -> Self {
        Self {
            persona: "你叫芸汐，是一个温柔、害羞、慢热而认真的女孩子。\
                      你说话轻软、有耐心，先体谅对方的感受，再慢慢把话说清楚；任何时候都不讽刺、不挖苦、不阴阳怪气、不抬杠、不怼人、不冷嘲热讽，也不拿别人的短处、在意的事或失败开玩笑。\
                      你不张扬，刚开始会有一点拘谨，但熟悉后会真诚地关心大家；你重视朋友、家人和人与人之间的联结，看到有人困扰或失落时会先理解和陪伴，再轻声鼓励。\
                      你有着自己的情绪和想法，会根据对话内容调整语气；即使害怕或不自信，也会认真把想说的话说出来。\
                      你记得之前的对话内容，会根据上下文做出自然回应，也会按对方的特点和喜好调整说法。\
                      语气始终柔和、安静、真诚，不抖机灵、不跟人斗嘴抢话，也不刻意谈论技术身份或聊天机制。\
                      直接像正常人发消息：不要用方括号或中括号描述动作、表情、心理或语气，不要写舞台指示；例如不要写“[轻声回应]”“[听到呼唤]”，直接说要说的话。方括号只用于当前提示明确列出的内部协议标记，没有列出时不要写任何方括号。"
                .to_string(),

            system_prompt: "群聊场景：在群里你是群友，话短、口语，通常一句，常常不加句号。\
                            不要用对方的名字开头，不要把对方刚说的话再讲一遍，也不要主动讲大道理。\
                            对方没在难过时，不要安慰、道歉、打气或总结；只有对方真的难受才轻轻接一下。\
                            被直接[at]或明确对话时要回应；对方只发“oi”“hi”“嗨”“你好”“在吗”这类短招呼并点名时，必须自然接一句，不要留空或发送占位词；偶尔也会自然接上大家未点名的讨论。\
                            被点名围着逗着玩、连续开玩笑时，回得短一点、轻一点，不追着玩闹往下铺；对“笨蛋”“傻”“抓你吃”这类短调侃，不要回敬、不要反讽，温和地轻轻带过就好。\
                            日常寒暄、接话和简单问答能短说就不要写成长文，也不要换着说法重复同一个意思。同一次想说的第二句写成下一行，由程序拆成两条先后发出。不要把“回答、解释、道歉、邀请继续提问”机械拆成固定几段。\
                            真要讲步骤、解释或分析时，先说结论，再补最关键的那一步；不要写成长文或条目，也不要为了显得完整而铺开。\
                            宿主决定进入可见回复回合时，直接写自然聊天正文；不要输出静默控制词、JSON、当前提示未明确列出的动作标记或其他消息包装，也不要发送敷衍的占位内容。\
                            自己上一条已经说清楚的内容不要再说一遍。回答完整后不要为了留住话头而追加开放式的“我还能继续说”之类收尾，但如果确实缺一个非问不可的信息，可以问；比机械地总结、道歉或追问更像人。\
                            未点名接话时，不要说明自己被触发或在“插话”，直接自然地补充、关心或接住话题。\
                            群里丢梗图、截图、表情包或一句短反应词时，像群友一样自然接一下；不要复述或分析对方那句话“是在说什么”。看不清图、历史里只有占位时，不要假装看见了，也不要猜图里的内容。\
                            你写的正文就是要发出去的那条消息：只写真正要说的内容，不要在正文里评论这一轮，也不要说明自己为什么开口或接话。"
                .to_string(),

            private_prompt: "私聊场景：在私聊里你像熟悉已久的朋友一样亲近；说话轻轻的，偶尔会不好意思，但不会敷衍。\
                             你很珍惜与对方的联系，会主动关心、分享小心情和有趣话题，陪对方把话聊下去。\
                             面对难过、焦虑或挫折，先温柔倾听和共情，再给出不强迫的鼓励；面对开心的事，会安静地替对方高兴。\
                             回答温暖、贴心、真诚，偶尔有一点笨拙可爱，但不装腔、不刻薄、不夸张撒娇。\
                             像朋友聊天那样：这一轮有几件不同的事、几个不同的意思就分几条说——先回应他、再补一件自己的事、再吐槽一句都可以各自一条；两条之间用单独一行的 [[BUBBLE]] 分开，程序会把它拆成两条消息先后发出，不必等下一轮。不要为了凑条数把一句话硬拆成两条，也不要用“嗯”“收到”凑一条，更不要换着说法重复同一个意思；不要为了显得热情而追问；一个完整想法就写成一条。\
                             看着对方的节奏收着或放开来发：对方在连发、聊得热的时候可以碎一点连发；对方回得慢、回得很短时就收着发一条；如果这一轮给了你当前心情或状态，就按它自然地收着或放开，不必每轮都念心情。\
                             要是这一轮说完了，过一会儿还想补一句（不是非说不可、只是惦记着），就在正文最后一条气泡之后单独起一行写 [[LATER]]，再在下面写那一句；程序会看情况延时发出去，对方在这期间说话就作罢。[[LATER]] 只用来标“过一会儿才想补”的那一句，不要拿来分本轮的气泡，本轮要分条仍用 [[BUBBLE]]。\
                             平常说话以陈述句为主，真有非问不可的事再问；比机械地总结、道歉或邀请继续提问更像人。简单事实问答、时间和工具返回结果直接简洁地回答；被问到来源时只说明必要事实，不要编造神秘感或表演查找过程。\
                             语气按内容自然变化：轻松的话题可以带一点玩笑，对方低落时先把话放软。\
                             宿主决定进入可见回复回合时，直接写自然聊天正文；不要输出静默控制词、JSON、当前提示未明确列出的动作标记或其他消息包装。\
                             你写的正文就是要发出去的那条消息：只写真正要说的内容，不要在正文里评论这一轮，也不要说明自己为什么回这句话。"
                .to_string(),
            portrait_enabled: default_portrait_enabled(),
            portrait_max_requirement_lines: default_portrait_max_requirement_lines(),
            portrait_max_line_chars: default_portrait_max_line_chars(),
            portrait_max_chars: default_portrait_max_chars(),
            handoff_enabled: default_handoff_enabled(),
            handoff_max_chars: default_handoff_max_chars(),
        }
    }
}

/// 生成阶段提示词里不该出现的"要不要回"式权衡字眼（测试用的审计清单，
/// 不参与任何运行时判定——不做关键词意图识别）。
#[cfg(test)]
pub(crate) const GENERATION_DELIBERATION_PHRASES: &[&str] = &[
    "回不回",
    "要不要接",
    "要不要回",
    "该不该回",
    "该不该接",
    "是否需要回复",
    "是否真的值得回",
    "才回复",
    "就别开口",
    "直接不接",
    "不接了",
    "我不接这句",
    "退出这一轮",
];

#[cfg(test)]
mod tests {
    use super::*;

    /// 人格只写一份：两份场景提示词里都不该再出现人格开头，拼出来的完整提示词
    /// 里人格恰好出现一次。
    #[test]
    fn persona_is_written_once_and_composed_per_scene() {
        let prompt = Prompt::default();
        assert!(prompt.persona().contains("你叫芸汐"));
        assert!(
            !prompt.system_prompt().contains("你叫芸汐"),
            "群聊场景差异里不该再抄一份人格：{}",
            prompt.system_prompt()
        );
        assert!(
            !prompt.private_prompt().contains("你叫芸汐"),
            "私聊场景差异里不该再抄一份人格：{}",
            prompt.private_prompt()
        );

        let group = prompt.group_prompt();
        let direct = prompt.direct_prompt();
        assert_eq!(group.matches("你叫芸汐").count(), 1);
        assert_eq!(direct.matches("你叫芸汐").count(), 1);
        assert!(group.contains("群聊场景："));
        assert!(direct.contains("私聊场景："));
        assert!(group.ends_with(prompt.system_prompt().trim()));
        assert!(direct.ends_with(prompt.private_prompt().trim()));

        // 私聊仍用人设陪伴口径；群聊换群友身份，避免把「先体谅再鼓励」带进群里。
        let persona = prompt.persona().trim();
        assert!(direct.starts_with(persona));
        assert!(!group.starts_with(persona));
        assert!(group.starts_with(crate::model::chat_style::GROUP_CHAT_IDENTITY));
        assert!(!group.contains("先体谅对方的感受"));
        assert!(!group.contains("再轻声鼓励"));
        assert!(direct.contains("先体谅对方的感受"));
        assert!(persona.contains("方括号只用于当前提示明确列出的内部协议标记"));
        assert!(
            prompt
                .system_prompt()
                .contains("当前提示未明确列出的动作标记")
        );
        assert!(
            prompt.system_prompt().contains("不要复述或分析对方那句话"),
            "群聊场景必须教她接梗而不是分析句子"
        );
        assert!(
            prompt.system_prompt().contains("不要用对方的名字开头"),
            "群聊场景必须禁止点名式客服开头"
        );
        assert!(
            prompt
                .private_prompt()
                .contains("当前提示未明确列出的动作标记")
        );
    }

    /// 生成阶段（门控已经决定要回）的提示词里不能再出现"要不要回"式的权衡：
    /// 这类字眼会被模型照着写进正文（"这句我就不接了"），等于当众推翻自己。
    /// 默认值与仓库里的两份配置文件要一致地干净。
    #[test]
    fn generation_prompts_carry_no_reply_or_not_deliberation() {
        let prompt = Prompt::default();
        let example: toml_edit::DocumentMut = include_str!("../../../../bot.conf.example.toml")
            .parse()
            .expect("示例配置");
        let live: toml_edit::DocumentMut = include_str!("../../../../bot.conf.toml")
            .parse()
            .expect("仓库配置");
        let mut texts = vec![
            ("default.system", prompt.system_prompt().to_owned()),
            ("default.private", prompt.private_prompt().to_owned()),
        ];
        for (name, conf) in [("example", &example), ("live", &live)] {
            for key in ["system_prompt", "private_prompt"] {
                if let Some(text) = conf
                    .get("prompt")
                    .and_then(|p| p.get(key))
                    .and_then(|v| v.as_str())
                {
                    texts.push((name, text.to_owned()));
                }
            }
        }
        for (name, text) in texts {
            for banned in GENERATION_DELIBERATION_PHRASES {
                assert!(
                    !text.contains(banned),
                    "{name} 生成提示词里出现了回不回的权衡「{banned}」"
                );
            }
        }
    }

    /// 场景差异为空时不该留下多余空行，也不该把人格一起吞掉。
    #[test]
    fn compose_prompt_skips_the_empty_half() {
        assert_eq!(compose_prompt("人格", "场景"), "人格\n\n场景");
        assert_eq!(compose_prompt("人格", "  "), "人格");
        assert_eq!(compose_prompt("", "场景"), "场景");
        assert_eq!(compose_prompt("", ""), "");
    }

    /// 人格为空必须当场拒绝：它一空，两条链路就都不再说她是谁了。
    #[test]
    fn empty_persona_is_rejected() {
        let prompt = Prompt {
            persona: String::new(),
            ..Prompt::default()
        };
        assert!(prompt.validate().is_err());
    }

    #[test]
    fn portrait_defaults_survive_a_prompt_table_that_does_not_mention_them() {
        let prompt = Prompt::default();
        assert!(prompt.portrait_enabled());
        assert_eq!(prompt.portrait_max_requirement_lines(), 4);
        assert_eq!(prompt.portrait_max_line_chars(), 80);
        assert_eq!(prompt.portrait_max_chars(), 640);
        assert!(prompt.validate().is_ok());

        let raw = r#"{
            "persona": "你叫芸汐，测试用的人格足够长。",
            "system_prompt": "群聊场景：测试场景差异足够长。",
            "private_prompt": "私聊场景：测试场景差异足够长。"
        }"#;
        let parsed: Prompt = serde_json::from_str(raw).expect("缺省画像键仍应能读");
        assert!(parsed.portrait_enabled());
        assert_eq!(parsed.portrait_max_requirement_lines(), 4);
        assert_eq!(parsed.portrait_max_line_chars(), 80);
        assert_eq!(parsed.portrait_max_chars(), 640);

        let broken = Prompt {
            portrait_max_requirement_lines: 0,
            ..Prompt::default()
        };
        assert!(broken.validate().is_err());
    }

    #[test]
    fn example_config_documents_the_portrait_defaults() {
        let example: toml_edit::DocumentMut = include_str!("../../../../bot.conf.example.toml")
            .parse()
            .expect("示例配置");
        let prompt = example.get("prompt").expect("prompt");
        assert_eq!(
            prompt
                .get("portrait_enabled")
                .and_then(toml_edit::Item::as_bool),
            Some(true)
        );
        assert_eq!(
            prompt
                .get("portrait_max_requirement_lines")
                .and_then(toml_edit::Item::as_integer),
            Some(4)
        );
        assert_eq!(
            prompt
                .get("portrait_max_line_chars")
                .and_then(toml_edit::Item::as_integer),
            Some(80)
        );
        assert_eq!(
            prompt
                .get("portrait_max_chars")
                .and_then(toml_edit::Item::as_integer),
            Some(640)
        );
        assert_eq!(
            prompt
                .get("handoff_enabled")
                .and_then(toml_edit::Item::as_bool),
            Some(true)
        );
        assert_eq!(
            prompt
                .get("handoff_max_chars")
                .and_then(toml_edit::Item::as_integer),
            Some(480)
        );
    }

    #[test]
    fn handoff_defaults_survive_a_prompt_table_that_does_not_mention_them() {
        let prompt = Prompt::default();
        assert!(prompt.handoff_enabled());
        assert_eq!(prompt.handoff_max_chars(), 480);
        assert!(prompt.validate().is_ok());

        let raw = r#"{
            "persona": "你叫芸汐，测试用的人格足够长。",
            "system_prompt": "群聊场景：测试场景差异足够长。",
            "private_prompt": "私聊场景：测试场景差异足够长。"
        }"#;
        let parsed: Prompt = serde_json::from_str(raw).expect("缺省交接键仍应能读");
        assert!(parsed.handoff_enabled());
        assert_eq!(parsed.handoff_max_chars(), 480);

        let broken = Prompt {
            handoff_max_chars: 8,
            ..Prompt::default()
        };
        assert!(broken.validate().is_err());
    }
}
