//! 类型化状态 → 本体模型输入的**唯一**投影。
//!
//! # 为什么单独一个模块
//!
//! 以前这一层只做一件事：把当前消息拼成 `"当前消息：{text}"`。于是 `PlannerInput`
//! 里的历史、记忆、关系、情绪、心智与表达提案**都在，却一条都没到模型面前**——
//! 改情绪、改可用工具，模型看到的输入一模一样。那不是"条件化能力还不够好"，
//! 是条件根本没接进去。
//!
//! 这里把"哪一栏进、按什么顺序、截断到多少"定义一次，并且有测试钉住
//! "状态变了，输入就变了"。
//!
//! # 它只投影状态，不写行为指令
//!
//! 每一行回答的是"她现在处于什么状态、看到了什么"，不是"你应该怎么做"。
//! 行为该由模型自己从状态里得出；把做法写进这里，就是在用提示词代替能力
//! （见 [`crate::model::intrinsic::completion`] 那条待迁移的老路）。
//!
//! # 边界
//!
//! - 所有进入上下文的**不可信文本**（消息正文、记忆、昵称、工具参数）都先过
//!   [`super::text::neutralize_chatml_markers`]：自带模型的提示词是手搓 ChatML，
//!   正文里写上 `<|im_start|>` 就能伪造一个 system 轮。
//! - 每一行有字符上限，每个分栏有条数上限，全篇有总条数上限。上限是构造性的，
//!   不依赖调用方记得截断。

use crate::executive::plan::{PersonStateRead, PlannerInput};
use crate::expression::{
    ExpressionAuthority, ExpressionDecision, expression_silence_reason_label,
    expression_wait_reason_label,
};
use crate::identity::ConversationKind;
use crate::perception::event::{AttachmentKind, EventType, WorldEventKind};
use crate::world_model::expectation::ExpectedEventPattern;

/// 整个上下文最多几条。
pub const MAX_CONTEXT_LINES: usize = 28;
/// 单个分栏最多几条。
pub const MAX_LINES_PER_SECTION: usize = 6;
/// 单行最多几个字符（按字符计，不按字节）。
pub const MAX_CONTEXT_LINE_CHARS: usize = 160;

/// 一个分栏：标题 + 若干行。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Section {
    title: &'static str,
    lines: Vec<String>,
}

/// 本体模型这一轮看得到的**类型化状态投影**。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IntrinsicTurnContext {
    sections: Vec<Section>,
}

impl IntrinsicTurnContext {
    /// 从这一轮的输入投影。**只读**，不改变任何状态。
    #[must_use]
    pub fn from_planner_input(input: &PlannerInput) -> Self {
        let mut builder = Builder::default();
        Self::push_current_turn(&mut builder, input);
        Self::push_person_state(&mut builder, input);
        Self::push_thoughts(&mut builder, input);
        Self::push_memories(&mut builder, input);
        Self::push_unfinished(&mut builder, input);
        Self::push_waiting(&mut builder, input);
        Self::push_last_round(&mut builder, input);
        Self::push_self_view(&mut builder, input);
        Self::push_capabilities(&mut builder, input);
        Self::push_expression_proposal(&mut builder, input);
        Self {
            sections: builder.sections,
        }
    }

    fn push_current_turn(builder: &mut Builder, input: &PlannerInput) {
        let WorldEventKind::MessageReceived(message) = input.event.kind() else {
            // 非消息事件也把"这一轮是什么"说清楚：模型至少要知道自己在对什么做反应。
            builder.section(
                "这一轮",
                [format!(
                    "事件：{}",
                    event_type_label(input.event.kind().event_type())
                )],
            );
            return;
        };
        let mut lines = vec![match message.conversation_kind {
            ConversationKind::Direct => "场合：私聊".to_owned(),
            ConversationKind::Group => "场合：群聊".to_owned(),
            ConversationKind::System => "场合：系统".to_owned(),
        }];
        let mut flags = Vec::new();
        if message.addressed_to_agent {
            flags.push("点了她");
        }
        if message.replies_to_agent {
            flags.push("在回她");
        }
        if message.continuation_to_agent {
            flags.push("接着她的话说");
        }
        if message.stop_requested {
            flags.push("要求她停下");
        }
        if !flags.is_empty() {
            lines.push(format!("这条：{}", flags.join("、")));
        }
        let text = message.content.as_text().trim();
        if !text.is_empty() {
            lines.push(format!("内容：{text}"));
        }
        let images = message
            .content
            .attachments()
            .iter()
            .filter(|attachment| attachment.kind() == AttachmentKind::Image)
            .count();
        if images > 0 {
            lines.push(format!("附了 {images} 张图"));
        }
        builder.section("这一轮", lines);
    }

    fn push_person_state(builder: &mut Builder, input: &PlannerInput) {
        let mut lines = Vec::new();
        // 读不到就说读不到。拿中性默认值冒充"她现在心情平静"，
        // 是让模型基于一个编出来的状态做判断。
        if input.affect_read == PersonStateRead::Unavailable {
            lines.push("情绪：读不到（不要据此推断她的心情）".to_owned());
        } else {
            lines.push(format!(
                "情绪：愉悦 {:.2}，唤醒 {:.2}，社交精力 {:.2}，好奇 {:.2}",
                input.affect.valence,
                input.affect.arousal,
                input.affect.social_energy,
                input.affect.curiosity
            ));
        }
        match (input.relation_read, input.relation.as_ref()) {
            (PersonStateRead::Unavailable, _) => lines.push("关系：读不到".to_owned()),
            (_, Some(relation)) => lines.push(format!(
                "关系：熟悉 {:.2}，好感 {:.2}，信任 {:.2}，自在 {:.2}，紧张 {:.2}",
                relation.familiarity,
                relation.affinity,
                relation.trust,
                relation.comfort,
                relation.tension
            )),
            (_, None) => lines.push("关系：还没有记录".to_owned()),
        }
        builder.section("她此刻的状态", lines);
    }

    fn push_thoughts(builder: &mut Builder, input: &PlannerInput) {
        builder.section(
            "她此刻想到的",
            input
                .thoughts
                .iter()
                .map(|thought| format!("{}（分量 {:.2}）", thought.subject(), thought.salience())),
        );
    }

    fn push_memories(builder: &mut Builder, input: &PlannerInput) {
        // 档案排在检索结果前面：它是每轮都在场的稳定事实，比"这一轮搜出来的
        // 背景"更不该被条数上限挤掉。
        let profile = input
            .person_profile
            .iter()
            .map(|memory| format!("档案：{}", memory.content()));
        let recalled = input
            .memories
            .iter()
            .map(|memory| memory.content().to_owned());
        builder.section("她记得的", profile.chain(recalled));
    }

    fn push_unfinished(builder: &mut Builder, input: &PlannerInput) {
        let goals = input
            .goals
            .iter()
            .map(|goal| format!("目标：{}", goal.title()));
        let loops = input
            .open_loops
            .iter()
            .map(|open_loop| format!("未了的事：{}", open_loop.summary()));
        builder.section("她手上没放下的事", goals.chain(loops));
    }

    fn push_waiting(builder: &mut Builder, input: &PlannerInput) {
        let pending = input
            .executive
            .pending_expectations
            .iter()
            .map(|expectation| {
                format!(
                    "在等：{}",
                    describe_expected_event(&expectation.expected_event)
                )
            });
        let resolved = input
            .expectation_notes
            .iter()
            .map(|note| format!("{}：{}", note.expected(), note.describe()));
        builder.section("她还在等什么", pending.chain(resolved));
    }

    fn push_last_round(builder: &mut Builder, input: &PlannerInput) {
        let mut lines = Vec::new();
        if let Some(goal) = input.working_memory.goal() {
            lines.push(format!("这一趟是为了：{goal}"));
        }
        for entry in input.working_memory.entries() {
            lines.push(match &entry.payload {
                crate::state::working_memory::WorkingEntryPayload::Attempt(attempt) => {
                    format!(
                        "试过：{} → {}",
                        attempt.tool(),
                        attempt.outcome().describe()
                    )
                }
                crate::state::working_memory::WorkingEntryPayload::Observation(observation) => {
                    format!(
                        "验过：{}：{}",
                        observation.expected(),
                        observation.describe()
                    )
                }
            });
        }
        builder.section("这一趟已经做过的", lines);
    }

    fn push_self_view(builder: &mut Builder, input: &PlannerInput) {
        let beliefs = input.mind.beliefs().iter().map(|belief| {
            format!(
                "她认为：{}（把握 {:.2}）",
                belief.proposition, belief.confidence
            )
        });
        let agenda = input
            .mind
            .agenda()
            .iter()
            .map(|item| format!("挂心：{}（{:.2}）", item.summary_key, item.salience));
        builder.section("她自己的看法", beliefs.chain(agenda));
    }

    fn push_capabilities(builder: &mut Builder, input: &PlannerInput) {
        builder.section(
            "她这一轮能做的事",
            input
                .capabilities
                .iter()
                .map(|descriptor| match &descriptor.tool {
                    Some(tool) => format!("{}（{}）", descriptor.capability.as_str(), tool),
                    None => descriptor.capability.as_str().to_owned(),
                }),
        );
    }

    fn push_expression_proposal(builder: &mut Builder, input: &PlannerInput) {
        let Some(proposal) = input.expression_proposal.as_ref() else {
            return;
        };
        let decision = match proposal.decision() {
            ExpressionDecision::Speak => "Core 的倾向：开口".to_owned(),
            ExpressionDecision::Wait(wait) => format!(
                "Core 的倾向：等一等（{}）",
                expression_wait_reason_label(wait.reason())
            ),
            ExpressionDecision::Silence(silence) => format!(
                "Core 的倾向：沉默（{}）",
                expression_silence_reason_label(silence.reason())
            ),
        };
        let authority = match proposal.authority() {
            ExpressionAuthority::Prohibited => "约束：禁止输出",
            ExpressionAuthority::Protected => "约束：必须处理",
            ExpressionAuthority::Ordinary => "约束：普通",
        };
        builder.section("Core 的候选", [decision, authority.to_owned()]);
    }

    /// 渲染成模型输入。空上下文渲染成空串。
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = String::new();
        for section in &self.sections {
            out.push('【');
            out.push_str(section.title);
            out.push_str("】\n");
            for line in &section.lines {
                out.push_str("- ");
                out.push_str(line);
                out.push('\n');
            }
        }
        out
    }
}

#[derive(Default)]
struct Builder {
    sections: Vec<Section>,
    lines: usize,
}

impl Builder {
    fn section(&mut self, title: &'static str, lines: impl IntoIterator<Item = String>) {
        let mut kept = Vec::new();
        for line in lines {
            if kept.len() >= MAX_LINES_PER_SECTION || self.lines >= MAX_CONTEXT_LINES {
                break;
            }
            let line = bound_line(&line);
            if line.is_empty() {
                continue;
            }
            kept.push(line);
            self.lines += 1;
        }
        if !kept.is_empty() {
            self.sections.push(Section { title, lines: kept });
        }
    }
}

/// 折成一行：先压掉换行（否则一行会变成好几行，条数上限就白设了），
/// 再中和 ChatML 标记，最后按字符截断。
fn bound_line(line: &str) -> String {
    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let neutralized = super::text::neutralize_chatml_markers(&collapsed);
    let mut bounded: String = neutralized.chars().take(MAX_CONTEXT_LINE_CHARS).collect();
    if neutralized.chars().count() > MAX_CONTEXT_LINE_CHARS {
        bounded.push('…');
    }
    bounded
}

fn describe_expected_event(pattern: &ExpectedEventPattern) -> String {
    match pattern {
        ExpectedEventPattern::EventType(event_type) => event_type_label(*event_type),
        ExpectedEventPattern::HostEvent { kind } => format!("宿主的 {kind}"),
        ExpectedEventPattern::MessageContains(needle) => format!("消息里出现「{needle}」"),
        ExpectedEventPattern::ToolCompleted { operation } => format!("{operation} 完成"),
        ExpectedEventPattern::ToolFailed { operation } => format!("{operation} 失败"),
        ExpectedEventPattern::ActionSucceeded { idempotency_key } => {
            format!("动作 {idempotency_key} 成功")
        }
        ExpectedEventPattern::Custom(label) => label.clone(),
    }
}

/// 事件类型的中性名字，取 serde 用的那一份拼写（与日志、落盘一致）。
fn event_type_label(event_type: EventType) -> String {
    serde_json::to_value(event_type)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{event_type:?}"))
}
