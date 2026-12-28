// SPDX-License-Identifier: GPL-3.0-only
//! 发言是一个计划。通过整批检查之前，不让首句、后续气泡、节拍或学习样本进入提交路径。
use super::*;
use crate::jarvis::llm::SocialReplyPlan;
use yunxi_runtime::continuous::{
    ExpressionGateResult, NeuralNaturalnessCritic, ThoughtProposal, detects_ai_self_disclosure,
};

use yunxi_runtime::continuous::neural_expression::NaturalnessVerdict;

/// 按在役版本统计已确认的发言首条。只在当前进程保存数量与最近一次分类。
#[derive(Default, Serialize)]
pub(super) struct ComparisonStats {
    version: u64,
    confirmed: u64,
    serving_decided: u64,
    comparison_decided: u64,
    last: Option<NaturalnessVerdict>,
}

impl ComparisonStats {
    pub(super) fn record(
        &mut self,
        version: u64,
        serving_abstained: bool,
        verdict: NaturalnessVerdict,
    ) {
        if version != self.version {
            *self = Self {
                version,
                ..Self::default()
            };
        }
        self.confirmed += 1;
        self.serving_decided += u64::from(!serving_abstained);
        self.comparison_decided += u64::from(verdict.label().is_some());
        self.last = Some(verdict);
    }
}

#[derive(Clone, Copy)]
enum Block {
    Disclosure,
    Empty,
}

type Accepted = (SocialReplyPlan, Option<ExpressionGateResult>);

fn screen(
    critic: &NeuralNaturalnessCritic,
    mut plan: SocialReplyPlan,
    vision: bool,
) -> Result<Accepted, Block> {
    let ExternalAction::Say { text, .. } = &mut plan.proposal.external else {
        return Ok((plan, None));
    };
    let mut raw = String::new();
    let mut cleaned = String::new();
    let mut first = None;
    for bubble in std::iter::once(&mut *text).chain(&mut plan.extra_bubbles) {
        if detects_ai_self_disclosure(bubble) {
            return Err(Block::Disclosure);
        }
        let gate = critic.gate_and_denoise(bubble);
        if gate.output.is_empty() {
            return Err(Block::Empty);
        }
        if gate.was_denoised && detects_ai_self_disclosure(&gate.output) {
            return Err(Block::Disclosure);
        }
        raw.push_str(bubble);
        cleaned.push_str(&gate.output);
        *bubble = gate.output.clone();
        first.get_or_insert(gate);
    }
    if !plan.extra_bubbles.is_empty()
        && (detects_ai_self_disclosure(&raw)
            || (cleaned != raw && detects_ai_self_disclosure(&cleaned)))
    {
        return Err(Block::Disclosure);
    }
    // 新输入可取消未发的后续气泡。图像列表的引子必须和答案一起发出。
    // 先逐条复查，再合并，避免原本空白或被拦截的尾句混入首条。
    if vision && !plan.extra_bubbles.is_empty() && visual::is_intro(text) {
        for line in plan.extra_bubbles.drain(..) {
            text.push('\n');
            text.push_str(&line);
        }
        let merged = critic.gate_and_denoise(text);
        if merged.output.is_empty() {
            return Err(Block::Empty);
        }
        if detects_ai_self_disclosure(&merged.output) {
            return Err(Block::Disclosure);
        }
        *text = merged.output.clone();
        first = Some(merged);
    }
    Ok((plan, first))
}

fn fallback(ctx: &ReplyContext<'_>, block: Block, tools_used: bool) -> SocialReplyPlan {
    let directed = ctx.space_kind == SpaceKind::DirectMessage || ctx.reason.is_direct_reflex();
    let text = if !directed || matches!(ctx.reason, TriggerReason::GoalDue(_)) {
        None
    } else if ctx
        .recent_dialogue
        .iter()
        .any(|d| d.image_data_url.is_some())
    {
        Some("这张图里的细节我还没看清，能发一张局部放大图吗？")
    } else if tools_used {
        Some("刚才的处理结果我没能说清，请先核对一下记录。")
    } else if ctx.user_or_event_text.contains("[图片]") {
        Some("我这边只收到了图片标记，能再发一次原图吗？")
    } else if matches!(block, Block::Disclosure) {
        Some("刚才这句我没答好，你想了解的是哪一点？")
    } else {
        None
    };
    SocialReplyPlan {
        proposal: ThoughtProposal {
            internal: vec![],
            external: text.map_or(ExternalAction::Silent, |text| ExternalAction::Say {
                space_id: ctx.space_id.clone(),
                text: text.into(),
                reply_to: None,
            }),
        },
        extra_bubbles: Vec::new(),
        paced_interval_ms: None,
        rationale: "整批发言未通过复查，已丢弃原候选".into(),
    }
}

impl JarvisAppState {
    async fn screen_turn(
        &self,
        fence: &TurnFence,
        plan: SocialReplyPlan,
        vision: bool,
    ) -> Option<Result<Accepted, Block>> {
        let critic = {
            let guard = self.lock_turn(fence).await?;
            if !matches!(plan.proposal.external, ExternalAction::Say { .. }) {
                return Some(Ok((plan, None)));
            }
            guard.activity.observe(Observed::Naturalness);
            guard.neural_suite.naturalness.clone()
        };
        // 推理不占用房间锁。出箱前仍须通过本轮的最终围栏。
        Some(screen(&critic, plan, vision))
    }

    pub(super) async fn guard_reply(
        &self,
        fence: &TurnFence,
        plan: SocialReplyPlan,
        mut ctx: ReplyContext<'_>,
        rounds: &[ToolRoundFeedback],
    ) -> Option<Accepted> {
        let has_vision = ctx.vision_cfg.is_some()
            && ctx
                .recent_dialogue
                .iter()
                .any(|d| d.image_data_url.is_some());
        let block = match self.screen_turn(fence, plan, has_vision).await? {
            Ok(accepted) => return Some(accepted),
            Err(block) => block,
        };
        // 重试沿用图文和已完成的工具回执，不开放新工具，不接受被拦截方案的任何片段。
        if (self.llm_cfg.is_live_enabled() || has_vision)
            && (ctx.space_kind != SpaceKind::Group || ctx.reason.is_direct_reflex())
        {
            drop(self.lock_turn(fence).await?);
            ctx.tool_tier = ToolAccessTier::None;
            ctx.prosody.temperature = match block {
                Block::Disclosure => 0.95,
                Block::Empty => 0.88,
            };
            ctx.prosody.max_tokens = ctx.prosody.max_tokens.max(240);
            ctx.prosody.speak_willingness = 1.0;
            if let LlmTurnOutcome::Final(retry) =
                decide_jarvis_turn(&self.http_client, &self.llm_cfg, &ctx, rounds).await
                && let Ok((mut accepted, Some(gate))) =
                    self.screen_turn(fence, retry, has_vision).await?
            {
                accepted.rationale = format!("整批重采样通过，{}", accepted.rationale);
                return Some((accepted, Some(gate)));
            }
        }
        Some((fallback(&ctx, block, !rounds.is_empty()), None))
    }
}
