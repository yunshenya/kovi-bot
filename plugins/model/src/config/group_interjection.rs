//! 群聊未点名接话配置。

use serde::{Deserialize, Serialize};

/// **延后晋升的档位**（见 `promote_shadow_candidates` 字段）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShadowPromotionScope {
    /// 只记录，不补交。
    Off,
    /// 只补"骰子没抽中"的那些。
    Dice,
    /// 判断类规则全交。
    All,
}

/// 控制机器人在未被点名的群聊中偶尔自然接话的频率。
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(default)]
pub struct GroupInterjectionConfig {
    /// 是否允许机器人偶尔接上未点名的群聊话题。
    enabled: bool,
    /// 两次本地抽样之间至少积累多少条有价值的消息，不会消耗模型 token。
    min_eligible_messages: u32,
    /// 同一群两次未点名接话的最短间隔（秒）。
    cooldown_secs: u64,
    /// 到达抽样时机后，实际调用模型接话的概率（0-100）。
    response_probability_percent: u8,
    /// 只有达到该长度的消息才会作为候选，减少过短消息触发语义判断。
    min_message_chars: usize,
    /// 两次未点名模型判断之间的最短间隔（秒）。
    decision_cooldown_secs: u64,
    /// 未点名模型判断额度的统计窗口（秒）。
    decision_rate_window_secs: u64,
    /// 统计窗口内最多允许多少次未点名模型判断。
    decision_rate_limit: usize,
    /// 未点名接话单次允许生成的最大 token 数。
    interjection_max_output_tokens: u32,
    /// 群聊可见回复（点名/接续/Core 群回合）单次允许生成的最大 token 数。
    ///
    /// 私聊仍用 `[server_config] max_output_tokens`。群聊真人中位大约几个字，
    /// 1200 会让她写成客服长句并在句中被掐断。
    group_max_output_tokens: u32,
    /// 连续点名后暂停处理该成员直接点名的时间（秒）。
    ///
    /// 计数只认 at / 正文叫名字的点名（纯引用她那一支由 Host 链路另判），
    /// 因此这里管的是"同一个人反复叫她"，不是"同一个人反复说话"。
    ///
    /// 取值从 600 收到 120（2026-09-16 用户口径"有点严了"）：10 分钟整段静默
    /// 对一次连发来说惩罚过重，两分钟足够让刷屏的人察觉，也不会让正常连问
    /// 几句的人觉得被拉黑。
    direct_spam_cooldown_secs: u64,
    /// 高频点名计数窗口（秒）。
    direct_rate_window_secs: u64,
    /// 计数窗口内允许同一成员直接触发的最大次数。
    ///
    /// 从 4 抬到 6：正常追问（"在吗"→"？"→"看到没"）不该在第 5 条就吃封锁；
    /// 真正的刷屏还有上一条冷却与 `[traffic]` 的按人上限兜着。
    direct_rate_limit: usize,
    /// 芸汐发言后，单独表情包可以被视为情绪回应的时间窗口（秒）。
    ///
    /// **这个值是生效的**：`private.rs` 用它决定"回看她多久之内的消息"来判断
    /// 这一张表情包是不是在回应她。它挂在本节名下只是因为历史归属，不是群聊专用。
    sticker_reaction_window_secs: u64,
    /// 同一成员表情回应的最短间隔（秒）。
    ///
    /// 仅保留解析兼容：表情回应的**频次**目前只由 Core 侧的会话节奏约束，
    /// 生产代码不读这一项与下面两项（只有 `validate()` 会检查它们非零）。
    sticker_reaction_cooldown_secs: u64,
    /// 表情回应限流统计窗口（秒）。仅保留解析兼容，见上。
    sticker_reaction_rate_window_secs: u64,
    /// 限流窗口内同一群最多回应多少次表情包。仅保留解析兼容，见上。
    sticker_reaction_rate_limit: usize,
    /// 熟人（熟悉度 ≥ familiarity_threshold）的未点名消息直接进入语义
    /// 评估，不等待抽样；是否真的回复仍由评估模型与 Core 决定。
    familiar_admit_enabled: bool,
    /// 视为"熟人"的熟悉度阈值（0..=1）。
    familiarity_threshold: f64,
    /// 视为"自己人"的好感阈值（0..=1）。
    ///
    /// 好感与熟悉度是两件事：熟悉是"见过多少次"，好感是"她多喜欢这个人"。
    /// 天天在群里抬杠的人可以很熟却没有好感，刚认识但一直照顾她的人则相反。
    /// 任一维过线都算"值得听他说完"，因此未点名消息直接进入语义评估。
    affinity_threshold: f64,
    /// 熟人确定性放行的限流统计窗口（秒）。
    familiar_rate_window_secs: u64,
    /// 限流窗口内同一群最多放行多少条熟人消息进入语义评估。
    familiar_rate_limit: usize,
    /// **延后晋升**：判断类规则挡下一条消息之后，反事实提问若回来说"她会开口"，
    /// 就把那条消息**补交给 Core** 当候选。
    ///
    /// 三档，默认 `"off"`：
    /// - `"off"`：只记录不补交（现状）；
    /// - `"dice"`：**只补骰子没抽中的那些**（§9.76 建议的第一步——那里本来就没有判据，
    ///   只有一枚按本群近况调制的硬币，换掉它不会削弱任何判据）；
    /// - `"all"`：判断类规则全交（骰子＋长度＋攒够没有）。量级最大（§9.80 估 ≈ 可见回复翻倍）。
    ///
    /// 无论哪一档都**不改变任何既有判定**——门该挡还是挡，挡下之后才有这次补交，
    /// 所以调回 `"off"` 就能回到现状，不必回滚判定。
    promote_shadow_candidates: String,
    /// 接续对话窗口：芸汐最近一次在本群发出可见消息后，未点名消息在
    /// 这个时长内走"接续对话"语义评估（由相关性判定是否回复），窗口外
    /// 回到低频插话抽样。窗口越长，群内每条消息请求模型的概率越高。
    ///
    /// 取值必须 ≤ `reply_gap_secs`：接续窗口比"她下次可以发言"的等待还长
    /// 时，窗口会变成常开状态——一次可见回复之后的整段时间里，群里每条
    /// 未点名消息都确定性进入语义评估，低频抽样与候选冷却全部作废。超限
    /// 时按 `reply_gap_secs` 收口并在启动时告警（与
    /// `effective_addressed_reply_gap_secs` 同一约定，但不拒绝启动）。
    continuation_window_secs: u64,
    /// 未点名群消息的硬否决开关。值为 true 时，没有表达提案的未点名回合
    /// 仍要求 Mind 提出带由头的开口，否则保持观察。
    ///
    /// **热路径上这道硬否决不生效。** 运行时对 `MessageReceived` 会先做出
    /// 表达提案，再交给规划；`ambient_group_interjection_veto`、
    /// `silence_gate_plan`、`active_mind_no_output_plan` 只要看见提案就直接
    /// 返回，不再把 Mind 的 silent 或关系张力翻译成硬静默。未点名插话实际
    /// 由采样器压着，张力通过 `interjection_chance_scale` 缩放采样概率。
    ///
    /// 这个开关保持 true，不把那道已经绕过的门重新接上，也不删掉
    /// “有提案就放行”的用例。关掉它只影响没有提案的旧路径。
    ///
    /// **它不管主动开口。** 一波动静换来的自主回合走宿主读数和
    /// `initiative_expression_gate`，不读这个开关。
    ambient_requires_mind_intent: bool,
    /// 对话焦点：她在群里可见回复某人之后，记下"正在跟这个人对话"。
    ///
    /// 焦点活着时，这个人的未点名后续消息按"接续"处理——可以产生可见回复，
    /// 用 `continuation_reply_gap_secs` 那一档间隔，而不是未点名的防刷屏档；
    /// 连发的几条还会走完成度合批，按"说完了没"合成一轮。
    ///
    /// 为什么需要它（2026-09-14 实测）："@ 一次再连发几条"的形态下，后几条
    /// 未点名消息里 89% 连语义评估都进不去，进了评估的也会被 90 秒未点名
    /// 间隔静默——而接续窗口只有 60 秒，在她能再次开口之前就关了。焦点把
    /// 判据从"过了几秒"换成"是谁在跟我说话、这段对话还在不在"。
    continuation_enabled: bool,
    /// 焦点存活时长（秒）：她最后一次可见回复之后，多久内仍算在对话中。
    continuation_focus_ttl_secs: u64,
    /// 接续回合成轮前的最短停留（毫秒）。
    ///
    /// 完成度判定回答的是"这句话说完了没"，不是"这条请求说完了没"：用户分三条
    /// 发一个请求时，前两条往往各自都是完整句子，没有停留就会一条一轮。这个
    /// 值给"判为说完"的接续消息留一个窗口，让紧接着的下一条并进来。0 = 判完
    /// 即成轮（Host 链路的默认行为），取值受 `[message_batch] max_wait_ms` 封顶。
    continuation_merge_dwell_ms: u64,
    /// 接续合批的等待上限（毫秒）：判"还没说完"时最多等她这么久，也是"对方
    /// 一口气连发几条"能并进同一轮的时间跨度（从这一批第一条算起）。
    ///
    /// 与 `[message_batch] max_wait_ms` 分开，是因为两者服务的东西不同：那条
    /// 管低频插话，这条管"她正在跟人对话"。窗口只在对方法意犹未尽时才会走满，
    /// 判为"说完了"的消息仍然只按 `continuation_merge_dwell_ms` 停留。
    continuation_merge_wait_ms: u64,
    /// 接续回答的最短间隔（秒）。默认 0：接续是在同一个对话里接着说，
    /// "不要每句都回"那条防刷屏间隔不适用；总量仍由 `reply_rate_limit`
    /// 和焦点本身（别人插话即结束、TTL 到期）约束。想留一个下限时填正数。
    /// 取值必须 ≤ `reply_gap_secs`，否则退回 `reply_gap_secs`。
    continuation_reply_gap_secs: u64,
    /// 同群两次群聊可见回复（点名或未点名）之间的最短间隔（秒）。
    /// 对"每句话都回"的刷屏波次做硬性控制。
    ///
    /// 点名与未点名**共用**这一份额度（`reserve_visible_reply_slot` 不看身份）。
    /// 管理员豁免的是**等待间隔**（调用方传 `gap=0`）：管理员的话是明确
    /// 指令，不该被"刚刚回过别人"挡在门外；`reply_rate_limit` 频率上限对
    /// 所有人一致，所以豁免的只是等待，不是额度。
    /// （注释原先写着"管理员豁免"却与实现对不上，2026-09-14 更正；当天
    /// 又按实测把间隔豁免补了回来——管理员指令被 20 秒间隔静默丢掉。）
    reply_gap_secs: u64,
    /// 被明确点名的消息（`@` 她本人或引用她）在两次可见回复之间的最短
    /// 间隔（秒）。它只放松"等一等"，不放松频率上限：直接提问不该被
    /// 静默丢掉，但预算耗尽时仍然按 `reply_rate_limit` 拒绝。
    /// 取值必须 ≤ `reply_gap_secs`，否则退回 `reply_gap_secs`。
    addressed_reply_gap_secs: u64,
    /// 群聊可见回复频率统计窗口（秒）。
    reply_rate_window_secs: u64,
    /// 统计窗口内同一群最多输出多少条可见回复（Admin/命令/识图等显式
    /// 请求不受限）。**只计未点名**的那些：点名是对她说的请求，另有更宽的一份
    /// 名额（见 `addressed_reply_rate_limit`）。
    reply_rate_limit: usize,
    /// 统计窗口内同一群最多输出多少条**点名**回复。
    ///
    /// 为什么分开记：2026-09-14 晚上一场热闹的来回里，她五分钟就把 10 条用光，
    /// 之后整段窗口（10 分钟）对谁都不说话——群里看到的是"她不理人"，而那些
    /// 被丢掉的恰恰是直接点名她的消息。点名本身已有 `should_suppress_direct_trigger`
    /// 防重复刷，这里给她更宽的一份额度，未点名接话仍按 `reply_rate_limit` 收着。
    /// 取值必须 ≥ `reply_rate_limit`。
    addressed_reply_rate_limit: usize,
    /// 群聊回合上下文里的"回合状态"数据段（默认开）。
    ///
    /// 开启后，Core 群聊回合在历史段之后多一条 `Core group turn state` 数据：
    /// - `seen_without_reply`：她上一次发言之后、本条之前，她看到过但没有接的消息；
    /// - `arrived_while_deciding`：本条消息之后、她还在决定时才到的消息，单独成段，
    ///   并标明发送者可能不是当前对话对象（不再混进历史段）；
    /// - `your_sent_messages`：她在 `self_density_window_secs` 内在本群发言了几次。
    ///
    /// 都是事实投影，不是硬门禁：要不要说、对谁说仍由模型判断。
    turn_state_context_enabled: bool,
    /// `your_sent_messages` 的统计窗口（秒）。只数 Core 工作记忆里可见的那些事件，
    /// 所以是下限而不是全量。
    self_density_window_secs: u64,
}

impl GroupInterjectionConfig {
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn min_eligible_messages(&self) -> u32 {
        self.min_eligible_messages
    }

    pub fn cooldown_secs(&self) -> u64 {
        self.cooldown_secs
    }

    pub fn response_probability_percent(&self) -> u8 {
        self.response_probability_percent
    }

    pub fn min_message_chars(&self) -> usize {
        self.min_message_chars
    }

    pub fn decision_cooldown_secs(&self) -> u64 {
        self.decision_cooldown_secs
    }

    pub fn decision_rate_window_secs(&self) -> u64 {
        self.decision_rate_window_secs
    }

    pub fn decision_rate_limit(&self) -> usize {
        self.decision_rate_limit
    }

    pub fn interjection_max_output_tokens(&self) -> u32 {
        self.interjection_max_output_tokens
    }

    pub fn group_max_output_tokens(&self) -> u32 {
        self.group_max_output_tokens
    }

    pub fn direct_spam_cooldown_secs(&self) -> u64 {
        self.direct_spam_cooldown_secs
    }

    pub fn direct_rate_window_secs(&self) -> u64 {
        self.direct_rate_window_secs
    }

    pub fn direct_rate_limit(&self) -> usize {
        self.direct_rate_limit
    }

    pub fn sticker_reaction_window_secs(&self) -> u64 {
        self.sticker_reaction_window_secs
    }

    pub fn sticker_reaction_cooldown_secs(&self) -> u64 {
        self.sticker_reaction_cooldown_secs
    }

    pub fn sticker_reaction_rate_window_secs(&self) -> u64 {
        self.sticker_reaction_rate_window_secs
    }

    pub fn sticker_reaction_rate_limit(&self) -> usize {
        self.sticker_reaction_rate_limit
    }

    pub fn turn_state_context_enabled(&self) -> bool {
        self.turn_state_context_enabled
    }

    pub fn self_density_window_secs(&self) -> u64 {
        self.self_density_window_secs.max(1)
    }

    pub fn familiar_admit_enabled(&self) -> bool {
        self.familiar_admit_enabled
    }

    pub fn familiarity_threshold(&self) -> f64 {
        self.familiarity_threshold
    }

    pub fn affinity_threshold(&self) -> f64 {
        self.affinity_threshold
    }

    pub fn familiar_rate_window_secs(&self) -> u64 {
        self.familiar_rate_window_secs
    }

    pub fn familiar_rate_limit(&self) -> usize {
        self.familiar_rate_limit
    }

    /// 延后晋升的档位。**认不出的值按 `Off` 处理**：这是行为开关，
    /// 读不懂就当没开——反过来（读不懂就当全开）会让一次配置笔误改变她的行为。
    /// **仅供测试**：把采样调成"下一条就出结论"（骰子钉成 0%，且各道闸门都放开）。
    ///
    /// 走这里而不是在用例里拼一份 TOML：拼出来的是一份**全新默认配置**
    /// （世界模型关、提示词空……），而 `install` 是进程级替换——并行跑的其他用例
    /// 在那几十微秒里读到的就是那份默认值（实测：世界模型那条用例会以约 20% 的
    /// 概率变红，基线 20 轮 0 次）。
    #[cfg(test)]
    pub(crate) fn apply_immediate_sampling_for_test(&mut self) {
        self.enabled = true;
        self.min_eligible_messages = 1;
        self.min_message_chars = 1;
        self.cooldown_secs = 1;
        self.decision_cooldown_secs = 1;
        self.decision_rate_window_secs = 3600;
        self.decision_rate_limit = 100;
        // 概率 0 是把骰子钉死的那一格：`sample >= 0` 恒真 ⇒ 结论必然是 `not_sampled`。
        self.response_probability_percent = 0;
    }

    /// **仅供测试**：设延后晋升的档位。
    #[cfg(test)]
    pub(crate) fn set_promotion_scope_for_test(&mut self, scope: &str) {
        self.promote_shadow_candidates = scope.to_owned();
    }

    /// **仅供测试**：改三档间隔和未点名频率上限，不重写整份配置。
    #[cfg(test)]
    pub(crate) fn set_reply_pacing_for_test(
        &mut self,
        reply_gap_secs: u64,
        addressed_reply_gap_secs: u64,
        continuation_reply_gap_secs: u64,
        reply_rate_limit: usize,
    ) {
        self.reply_gap_secs = reply_gap_secs;
        self.addressed_reply_gap_secs = addressed_reply_gap_secs;
        self.continuation_reply_gap_secs = continuation_reply_gap_secs;
        self.reply_rate_limit = reply_rate_limit;
    }

    pub fn promote_shadow_candidates(&self) -> ShadowPromotionScope {
        match self.promote_shadow_candidates.trim() {
            "dice" => ShadowPromotionScope::Dice,
            "all" => ShadowPromotionScope::All,
            _ => ShadowPromotionScope::Off,
        }
    }

    pub fn continuation_window_secs(&self) -> u64 {
        self.continuation_window_secs
    }

    /// 接续对话窗口的有效时长。窗口长于 `reply_gap_secs` 时它在她下一次
    /// 可以发言之前仍然敞开着，"低频接话"会退化成常开语义评估，因此超限
    /// 一律按 `reply_gap_secs` 处理。
    pub fn effective_continuation_window_secs(&self) -> u64 {
        self.continuation_window_secs.min(self.reply_gap_secs)
    }

    pub fn ambient_requires_mind_intent(&self) -> bool {
        self.ambient_requires_mind_intent
    }

    pub fn continuation_enabled(&self) -> bool {
        self.continuation_enabled
    }

    pub fn continuation_focus_ttl_secs(&self) -> u64 {
        self.continuation_focus_ttl_secs
    }

    pub fn continuation_merge_dwell_ms(&self) -> u64 {
        self.continuation_merge_dwell_ms
    }

    pub fn continuation_merge_wait_ms(&self) -> u64 {
        self.continuation_merge_wait_ms
    }

    /// 接续回答使用的回复间隔。配置值超过普通间隔时视为无效，退回普通间隔：
    /// 这条通道只允许比默认节奏更宽松的显式配置生效（与点名档同一约定）。
    pub fn effective_continuation_reply_gap_secs(&self) -> u64 {
        if self.continuation_reply_gap_secs > self.reply_gap_secs {
            return self.reply_gap_secs;
        }
        self.continuation_reply_gap_secs
    }

    pub fn reply_gap_secs(&self) -> u64 {
        self.reply_gap_secs
    }

    /// 被点名消息使用的回复间隔。配置值大于普通间隔（或为 0）时视为无效，
    /// 退回普通间隔——这条通道只允许比默认节奏更宽松的显式配置生效。
    pub fn effective_addressed_reply_gap_secs(&self) -> u64 {
        if self.addressed_reply_gap_secs == 0 || self.addressed_reply_gap_secs > self.reply_gap_secs
        {
            return self.reply_gap_secs;
        }
        self.addressed_reply_gap_secs
    }

    pub fn reply_rate_window_secs(&self) -> u64 {
        self.reply_rate_window_secs
    }

    pub fn reply_rate_limit(&self) -> usize {
        self.reply_rate_limit
    }

    /// 配置里写的点名额度（未做收口）；对外判断请用
    /// [`Self::effective_addressed_reply_rate_limit`]。
    pub fn addressed_reply_rate_limit(&self) -> usize {
        self.addressed_reply_rate_limit
    }

    /// 点名通道的窗口额度；配置写小了就退回普通额度（宁可严，不可松）。
    pub fn effective_addressed_reply_rate_limit(&self) -> usize {
        self.addressed_reply_rate_limit.max(self.reply_rate_limit)
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if self.min_eligible_messages == 0 {
            return Err(anyhow::anyhow!("群聊接话消息间隔必须大于0"));
        }
        if self.cooldown_secs == 0 {
            return Err(anyhow::anyhow!("群聊接话冷却时间必须大于0秒"));
        }
        if self.response_probability_percent > 100 {
            return Err(anyhow::anyhow!("群聊接话概率必须在0到100之间"));
        }
        if self.min_message_chars == 0 {
            return Err(anyhow::anyhow!("群聊接话最小消息长度必须大于0"));
        }
        if self.decision_cooldown_secs == 0
            || self.decision_rate_window_secs == 0
            || self.decision_rate_limit == 0
            || self.interjection_max_output_tokens == 0
            || self.group_max_output_tokens == 0
        {
            return Err(anyhow::anyhow!("群聊未点名判断额度必须大于0"));
        }
        if self.direct_spam_cooldown_secs == 0 || self.direct_rate_window_secs == 0 {
            return Err(anyhow::anyhow!("群聊防刷时间配置必须大于0秒"));
        }
        if self.direct_rate_limit < 2 {
            return Err(anyhow::anyhow!("群聊点名频率上限不能小于2"));
        }
        if self.continuation_focus_ttl_secs == 0 {
            return Err(anyhow::anyhow!("群聊对话焦点存活时间必须大于0秒"));
        }
        if self.sticker_reaction_window_secs == 0
            || self.sticker_reaction_cooldown_secs == 0
            || self.sticker_reaction_rate_window_secs == 0
            || self.sticker_reaction_rate_limit == 0
        {
            return Err(anyhow::anyhow!("群聊表情回应限流配置必须大于0"));
        }
        if self.familiarity_threshold < 0.0 || self.familiarity_threshold > 1.0 {
            return Err(anyhow::anyhow!("熟人熟悉度阈值必须在0到1之间"));
        }
        if self.affinity_threshold < 0.0 || self.affinity_threshold > 1.0 {
            return Err(anyhow::anyhow!("自己人好感阈值必须在0到1之间"));
        }
        if self.familiar_rate_window_secs == 0 || self.familiar_rate_limit == 0 {
            return Err(anyhow::anyhow!("熟人放行限流配置必须大于0"));
        }
        if self.continuation_window_secs == 0 {
            return Err(anyhow::anyhow!("接续对话窗口必须大于0秒"));
        }
        if !(self.reply_rate_limit..=256).contains(&self.addressed_reply_rate_limit) {
            return Err(anyhow::anyhow!(
                "group_interjection.addressed_reply_rate_limit 必须 ≥ reply_rate_limit 且 ≤ 256（当前 {} vs {}）",
                self.addressed_reply_rate_limit,
                self.reply_rate_limit
            ));
        }
        if self.reply_gap_secs == 0
            || self.reply_rate_window_secs == 0
            || self.reply_rate_limit == 0
        {
            return Err(anyhow::anyhow!("群聊回复节奏配置必须大于0"));
        }
        if self.addressed_reply_gap_secs > self.reply_gap_secs {
            return Err(anyhow::anyhow!(
                "被点名回复间隔不能大于普通回复间隔（{0} > {1}）",
                self.addressed_reply_gap_secs,
                self.reply_gap_secs
            ));
        }
        if self.continuation_window_secs > self.reply_gap_secs {
            // 只告警、不拒绝：读取侧一律按 `effective_continuation_window_secs`
            // 收口到回复间隔，行为仍然正确，这条不变量有安全的降级路径。
            // 而部署脚本会把服务端已有的 bot.conf.toml 原样带进新版本，硬失败
            // 会把一个陈旧的数值变成"起不来"的事故。
            eprintln!(
                "[WARN] 接续对话窗口大于群聊回复间隔，已按回复间隔收口（{0} > {1} 秒）：\
                 窗口比\"她下次可以发言\"的等待还长时，未点名消息会在整个窗口里逐条进入语义评估",
                self.continuation_window_secs, self.reply_gap_secs
            );
        }
        Ok(())
    }
}

impl Default for GroupInterjectionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            min_eligible_messages: 4,
            cooldown_secs: 180,
            response_probability_percent: 15,
            min_message_chars: 4,
            decision_cooldown_secs: 60,
            decision_rate_window_secs: 600,
            decision_rate_limit: 3,
            interjection_max_output_tokens: 60,
            group_max_output_tokens: 60,
            direct_spam_cooldown_secs: 120,
            direct_rate_window_secs: 60,
            direct_rate_limit: 6,
            sticker_reaction_window_secs: 90,
            sticker_reaction_cooldown_secs: 30,
            sticker_reaction_rate_window_secs: 300,
            sticker_reaction_rate_limit: 3,
            familiar_admit_enabled: false,
            // **默认关**：它是行为变更（她说话的量级会变），不是读数。见字段注释。
            promote_shadow_candidates: "off".to_owned(),
            familiarity_threshold: 0.5,
            affinity_threshold: 0.5,
            familiar_rate_window_secs: 600,
            familiar_rate_limit: 6,
            continuation_window_secs: 60,
            ambient_requires_mind_intent: true,
            continuation_enabled: true,
            continuation_focus_ttl_secs: 120,
            continuation_merge_dwell_ms: 2_500,
            continuation_merge_wait_ms: 6_000,
            continuation_reply_gap_secs: 0,
            reply_gap_secs: 90,
            addressed_reply_gap_secs: 60,
            reply_rate_window_secs: 600,
            reply_rate_limit: 4,
            addressed_reply_rate_limit: 12,
            turn_state_context_enabled: true,
            self_density_window_secs: 600,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::GroupInterjectionConfig;

    /// **延后晋升默认必须是关的，而且认不出的值也按关处理。**
    ///
    /// 它改的是"她说话的量级"（§9.80 估：判断类全交 ≈ 可见回复翻倍），
    /// 属于行为变更——**装上就开**会让任何一次发布都悄悄改变她的行为。
    /// 配置里不写这个键时也必须落到 `off`（`#[serde(default)]` 走 `Default`）。
    /// 反过来（读不懂就当全开）会让一次配置笔误改变她的行为，所以笔误也必须落到关。
    ///
    /// 变异：把默认值改成 `"all"` ⇒ 这条红。
    #[test]
    fn the_shadow_promotion_switch_is_off_by_default() {
        use super::ShadowPromotionScope;
        assert_eq!(
            GroupInterjectionConfig::default().promote_shadow_candidates(),
            ShadowPromotionScope::Off
        );
        // 只写别的键（真实部署里继承下来的那份配置就是这样）⇒ 仍然是关的。
        // 走的是管理后台同一条校验路径（`validate_candidate`），不是自己拼 TOML。
        let parsed = crate::config::validate_candidate(
            "[group_interjection]\nenabled = true\nmin_eligible_messages = 4\ncooldown_secs = 180\n\
             response_probability_percent = 45\nmin_message_chars = 4\n\
             decision_cooldown_secs = 60\ndecision_rate_window_secs = 600\n\
             decision_rate_limit = 3\n",
        )
        .expect("部分配置应能反序列化");
        assert_eq!(
            parsed.group_interjection().promote_shadow_candidates(),
            ShadowPromotionScope::Off
        );
        // 三档都认得出；写错的值按关处理（不改变行为）。
        for (written, expected) in [
            ("off", ShadowPromotionScope::Off),
            ("dice", ShadowPromotionScope::Dice),
            ("all", ShadowPromotionScope::All),
            ("DICE", ShadowPromotionScope::Off),
            ("", ShadowPromotionScope::Off),
        ] {
            let config = crate::config::validate_candidate(&format!(
                "[group_interjection]\npromote_shadow_candidates = \"{written}\"\n"
            ))
            .expect("候选配置应合法");
            assert_eq!(
                config.group_interjection().promote_shadow_candidates(),
                expected,
                "写的是 {written:?}"
            );
        }
        // `validate_candidate` 内部已经跑过 `validate()`：新键不该让既有配置变成非法。
    }

    /// 点名额度写小了要退回普通额度（宁可严不可松），写超上限直接拒绝启动。
    #[test]
    fn addressed_rate_limit_is_bounded_below_and_above() {
        let mut config = super::GroupInterjectionConfig::default();
        assert_eq!(
            config.effective_addressed_reply_rate_limit(),
            config
                .reply_rate_limit()
                .max(config.addressed_reply_rate_limit())
        );
        assert!(config.validate().is_ok());

        // 写成比普通额度还小：退回普通额度，不拒绝启动。
        config.addressed_reply_rate_limit = config.reply_rate_limit().saturating_sub(1);
        assert_eq!(
            config.effective_addressed_reply_rate_limit(),
            config.reply_rate_limit()
        );

        // 超出上限：拒绝启动（256 是防呆上限，不是推荐值）。
        config.addressed_reply_rate_limit = 257;
        assert!(config.validate().is_err());
    }

    #[test]
    fn defaults_are_valid() {
        assert!(GroupInterjectionConfig::default().validate().is_ok());
    }

    /// 群聊默认要比私聊短、少开口。改这些默认值等于改线上行为。
    #[test]
    fn group_chat_defaults_are_short_and_infrequent() {
        let config = GroupInterjectionConfig::default();
        assert_eq!(config.addressed_reply_gap_secs, 60);
        assert_eq!(config.response_probability_percent(), 15);
        assert_eq!(config.group_max_output_tokens(), 60);
        assert_eq!(config.interjection_max_output_tokens(), 60);
        assert_eq!(
            config.promote_shadow_candidates(),
            super::ShadowPromotionScope::Off
        );
        assert_eq!(config.effective_addressed_reply_gap_secs(), 60);
    }

    /// 线上配置是从上一版 release 继承的，**没有**接续那三个键——线上行为完全
    /// 由这里的默认值决定。改默认值等于改线上行为，所以钉住它。
    #[test]
    fn continuation_defaults_are_on_and_documented() {
        let config = GroupInterjectionConfig::default();
        assert!(config.continuation_enabled());
        assert_eq!(config.continuation_focus_ttl_secs(), 120);
        assert_eq!(config.continuation_merge_dwell_ms(), 2_500);
        assert_eq!(config.continuation_merge_wait_ms(), 6_000);
        assert_eq!(config.effective_continuation_reply_gap_secs(), 0);
    }

    #[test]
    fn probability_over_one_hundred_is_rejected() {
        let config = GroupInterjectionConfig {
            response_probability_percent: 101,
            ..GroupInterjectionConfig::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn addressed_reply_gap_must_not_exceed_the_normal_gap() {
        let config = GroupInterjectionConfig {
            reply_gap_secs: 90,
            addressed_reply_gap_secs: 120,
            ..GroupInterjectionConfig::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn invalid_addressed_reply_gap_falls_back_to_the_normal_gap() {
        let default_gap = GroupInterjectionConfig::default().reply_gap_secs();
        for invalid in [0, default_gap + 1] {
            let config = GroupInterjectionConfig {
                addressed_reply_gap_secs: invalid,
                ..GroupInterjectionConfig::default()
            };
            assert_eq!(config.effective_addressed_reply_gap_secs(), default_gap);
        }

        let configured = GroupInterjectionConfig {
            reply_gap_secs: 90,
            addressed_reply_gap_secs: 30,
            ..GroupInterjectionConfig::default()
        };
        assert_eq!(configured.effective_addressed_reply_gap_secs(), 30);
    }

    #[test]
    fn continuation_window_over_the_reply_gap_warns_instead_of_failing_startup() {
        // 部署脚本会把服务端已有的 bot.conf.toml 原样带进新版本：陈旧数值
        // 不该让服务起不来，读取侧的收口已经保证行为正确。
        let config = GroupInterjectionConfig {
            reply_gap_secs: 90,
            continuation_window_secs: 180,
            ..GroupInterjectionConfig::default()
        };
        assert!(config.validate().is_ok());
        assert_eq!(config.effective_continuation_window_secs(), 90);
    }

    #[test]
    fn continuation_window_clamps_to_the_reply_gap() {
        let config = GroupInterjectionConfig {
            reply_gap_secs: 90,
            continuation_window_secs: 600,
            ..GroupInterjectionConfig::default()
        };
        assert_eq!(config.effective_continuation_window_secs(), 90);

        let configured = GroupInterjectionConfig {
            reply_gap_secs: 90,
            continuation_window_secs: 60,
            ..GroupInterjectionConfig::default()
        };
        assert_eq!(configured.effective_continuation_window_secs(), 60);
    }

    #[test]
    fn ambient_mind_intent_gate_defaults_on() {
        assert!(
            GroupInterjectionConfig::default().ambient_requires_mind_intent(),
            "未点名回合默认必须由 Mind 提出由头才允许可见输出"
        );
    }
}
