//! 群聊未点名接话配置。

use serde::{Deserialize, Serialize};

/// 被点名时回复概率的硬下限。低于这个值连"偶尔开口"都没有了，用户看到的是
/// 掉线而不是生气；这条下限不参与配置，也不受权重影响。
const MIN_ADDRESSED_REPLY_CHANCE: f64 = 0.05;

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
    /// 连续点名后暂停处理该成员直接点名的时间（秒）。
    ///
    /// 计数只认**被点名概率闸门放行**的点名（2026-09-16）：被关系拦下的那些
    /// 她已经选择这一轮不回，再记一笔会把"这次没回"滚成"接下来这段时间 @ 她
    /// 都不理"，用户看到的就是故意不理人。因此这里管的是"同一个人反复叫她"，
    /// 不是"同一个人反复说话"。
    ///
    /// 取值从 600 收到 120（2026-09-16 用户口径"有点严了"）：10 分钟整段静默
    /// 对一次连发来说惩罚过重，两分钟足够让刷屏的人察觉，也不会让正常连问
    /// 几句的人觉得被拉黑。
    direct_spam_cooldown_secs: u64,
    /// 高频点名计数窗口（秒）。
    direct_rate_window_secs: u64,
    /// 计数窗口内允许同一成员直接触发的最大次数。
    ///
    /// 从 4 抬到 6：被点名回复概率本身已经按关系过滤过一遍，正常追问（"在吗"
    /// →"？"→"看到没"）不该在第 5 条就吃封锁；真正的刷屏还有上一条冷却与
    /// `[traffic]` 的按人上限兜着。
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
    /// 被点名（@ / 引用她 / 正文叫她的名字）时**回复概率的下限**（0..=1）。
    ///
    /// 中性关系（好感与张力都是 0）拿到的就是它：0.8 = 五分之四的点名会被回。
    /// 为什么是 0.8 而不是更低（2026-09-16 用户口径"有点严了，感觉像故意不回
    /// 一样"）：生产库里绝大多数群成员的好感与熟悉度都贴在 0 附近，概率公式
    /// 的其余各项几乎不动，于是下限**就是**他们的实际回复率。下限压到 0.35 时，
    /// 除张力外没有任何一维在区分人，闸门退化成一个固定的三分之一骰子——聊得
    /// 熟的、刚认识的、她喜欢的人在同一个概率上随机被静默，回不回看不出理由，
    /// "好感度"也就失去了区分度。抬高下限让**中性关系默认待得住**，再由好感
    /// （负的那半）与张力去决定谁被压下去。
    ///
    /// 为什么需要它：此前被点名是**无摩擦强制**的——`primary_reply_expected`
    /// 一置真就绕开全部关系数值，好感度对"回不回"毫无影响，只在语气上起作用。
    /// 用户 2026-09-16 要求"@ 她、叫她名字也不是必回，要看好感度，不然好感度
    /// 没有意义"。改成概率式之后，这个下限保证**再不想理也会偶尔开口**：
    /// 归零会让她像掉线，用户看到的不是"她在生气"而是"她坏了"。
    addressed_reply_probability_floor: f64,
    /// 好感（affinity ∈ -1..=1）对回复概率的权重。
    ///
    /// 权重高于熟悉度：用户说的"好感度"主要指这一维——熟悉是"见过多少次"，
    /// 好感是"她多喜欢这个人"。
    addressed_reply_affinity_weight: f64,
    /// 熟悉度（familiarity ∈ 0..=1）对回复概率的权重。
    ///
    /// 取值受 floor 约束：`floor` 抬到 0.8 之后，到上限只剩 0.2 的余量，权重
    /// 高于 0.2 会让"只有熟悉度"的关系被顶到必回——天天在群里说话不等于她喜欢
    /// 这个人，必回那一档该由好感挣（见同名字段 `addressed_reply_affinity_weight`
    /// 与 `tests::addressed_reply_chance_is_driven_by_the_relation_dimensions`）。
    /// 所以它是 0.15 而不是原来的 0.25。
    addressed_reply_familiarity_weight: f64,
    /// 关系张力（tension ∈ 0..=1）对回复概率的**减权**。
    ///
    /// 张力高 = 眼下正僵，这时"不想理"最该起作用，所以它减得比另两维加得更狠。
    addressed_reply_tension_weight: f64,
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
    /// 未点名的群聊回合要有可见输出，必须由 Mind 提出一个带由头的开口
    /// （open question / agenda / interest）；Mind 判定 silent 时直接保持
    /// 观察，不再把判定交给模型"自己看着办"。
    ///
    /// 关闭后回到旧行为（silent 只作为提示）。线上实测（2026-09-10~13）：
    /// 未点名回合里 Mind 判定 silent 却仍发出可见回复的有 271 条，占全部
    /// 群回复的 75%，是"没问她也要答"的主通道。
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

    /// 被点名时的回复概率：`floor + 好感权重·affinity + 熟悉权重·familiarity
    /// − 张力权重·tension`，收口到 `[0.05, 1.0]`。
    ///
    /// 为什么是**概率**而不是阈值：用户要的是"@ 她、叫她名字也不是必回，
    /// 要看好感度"。硬阈值会让行为在阈值附近跳变，而且"不想理"是一种程度，
    /// 不是开关——好感高的人仍然基本必回（1.0），中性关系的人在张力为零时
    /// 约等于下限（默认 0.8），正在闹别扭时落回 `MIN_ADDRESSED_REPLY_CHANCE`。
    ///
    /// 下限取 0.05 而不是 0：真的归零会让她看起来像掉线，而不是像在生气。
    /// 权限与命令不经过这里（调用方显式豁免），管理员也不会被这条拦住。
    #[must_use]
    pub fn addressed_reply_chance(&self, relation: Option<&yunxi_core::RelationState>) -> f64 {
        let (familiarity, affinity, tension) = relation.map_or((0.0, 0.0, 0.0), |state| {
            (
                f64::from(state.familiarity),
                f64::from(state.affinity),
                f64::from(state.tension),
            )
        });
        (self.addressed_reply_probability_floor
            + self.addressed_reply_affinity_weight * affinity
            + self.addressed_reply_familiarity_weight * familiarity
            - self.addressed_reply_tension_weight * tension)
            .clamp(MIN_ADDRESSED_REPLY_CHANCE, 1.0)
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
        // 概率公式的三个入口都要在 0..=1：下限本身就是概率，两个权重乘的是
        // 归一化到 0..=1（好感是 -1..=1，负的那半本来就该减，不在此处拒绝）
        // 的关系维度，超出这个范围会算出无意义的值。
        for (name, value) in [
            (
                "addressed_reply_probability_floor",
                self.addressed_reply_probability_floor,
            ),
            (
                "addressed_reply_affinity_weight",
                self.addressed_reply_affinity_weight,
            ),
            (
                "addressed_reply_familiarity_weight",
                self.addressed_reply_familiarity_weight,
            ),
            (
                "addressed_reply_tension_weight",
                self.addressed_reply_tension_weight,
            ),
        ] {
            if !(0.0..=1.0).contains(&value) {
                return Err(anyhow::anyhow!(
                    "group_interjection.{name} 必须在 0 到 1 之间（当前 {value}）"
                ));
            }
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
            response_probability_percent: 60,
            min_message_chars: 4,
            decision_cooldown_secs: 60,
            decision_rate_window_secs: 600,
            decision_rate_limit: 3,
            interjection_max_output_tokens: 240,
            direct_spam_cooldown_secs: 120,
            direct_rate_window_secs: 60,
            direct_rate_limit: 6,
            sticker_reaction_window_secs: 90,
            sticker_reaction_cooldown_secs: 30,
            sticker_reaction_rate_window_secs: 300,
            sticker_reaction_rate_limit: 3,
            familiar_admit_enabled: false,
            familiarity_threshold: 0.5,
            affinity_threshold: 0.5,
            familiar_rate_window_secs: 600,
            familiar_rate_limit: 6,
            addressed_reply_probability_floor: 0.8,
            addressed_reply_affinity_weight: 0.50,
            addressed_reply_familiarity_weight: 0.15,
            addressed_reply_tension_weight: 1.00,
            continuation_window_secs: 60,
            ambient_requires_mind_intent: true,
            continuation_enabled: true,
            continuation_focus_ttl_secs: 120,
            continuation_merge_dwell_ms: 2_500,
            continuation_merge_wait_ms: 6_000,
            continuation_reply_gap_secs: 0,
            reply_gap_secs: 90,
            addressed_reply_gap_secs: 20,
            reply_rate_window_secs: 600,
            reply_rate_limit: 4,
            addressed_reply_rate_limit: 12,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::GroupInterjectionConfig;

    /// 被点名的回复概率必须由**好感 / 熟悉 / 张力**三者真实决定，而不是恒定值。
    ///
    /// 这是"好感度有没有意义"的唯一判据：改动前被点名是无摩擦强制的，无论关系
    /// 如何都必回；现在陌生人在零张力下只该有 `floor`，好感拉满则基本必回，
    /// 张力把概率压回下限。任何一个维度不动，用户看到的就是"好感度还是没用"。
    #[test]
    fn addressed_reply_chance_is_driven_by_the_relation_dimensions() {
        let config = GroupInterjectionConfig::default();
        let relation = |familiarity: f32, affinity: f32, tension: f32| yunxi_core::RelationState {
            person_id: yunxi_core::PersonId::new(),
            familiarity,
            affinity,
            trust: 0.0,
            comfort: 0.0,
            tension,
        };

        // 读不到关系（陌生人 / 缓存未命中）：只拿到下限，不是必回。
        let stranger = config.addressed_reply_chance(None);
        assert!(
            (stranger - config.addressed_reply_probability_floor).abs() < 1e-9,
            "无关系信息时应落在下限，实际 {stranger}"
        );
        assert!(stranger < 1.0, "陌生人被点名不该是必回");

        // 好感拉满 + 中等熟悉、零张力：概率被顶到上限（必回的那一档）。
        assert!(
            config.addressed_reply_chance(Some(&relation(0.5, 1.0, 0.0))) >= 0.95,
            "好感拉满且有交情时应当基本必回"
        );
        // 只有熟悉度（好感与张力都为零）时**不该**顶满：天天在群里说话不等于
        // 她喜欢这个人，这正是"好感度要有意义"的那条线。阈值只看"有没有被顶到
        // 1.0"——具体数字随 floor 走（floor 0.35 时代是 < 0.7），不该再钉死。
        assert!(
            config.addressed_reply_chance(Some(&relation(1.0, 0.0, 0.0))) < 1.0,
            "只有熟悉度不该换来必回"
        );

        // 正在闹别扭（张力拉满）：张力是减权，拉满时把概率压到很低。
        //
        // 注意 floor 抬到 0.8 之后，"好感拉满 + 有交情"的人即使张力拉满也到不了
        // 硬下限——分母里垫着 0.8，减权最多减 1.0。这不是漏判：关系张力到 0.6
        // 以上有独立的硬静默门控（`[silence]`，见
        // docs/memory-driven-silence-2026-09-14.md），"闹到完全不回"由它负责；
        // 这个概率项负责的是那之前的"语气/频率变冷"。
        let tense = config.addressed_reply_chance(Some(&relation(0.5, 1.0, 1.0)));
        assert!(
            tense < 0.5,
            "张力拉满时即使好感也高，也该被压到 0.5 以下，实际 {tense}"
        );
        assert!(tense > 0.0, "下限不能归零：那看起来像掉线，不像在生气");
        // 中性关系（没有好感与熟悉度撑着）在张力拉满时确实落到硬下限。
        let tense_neutral = config.addressed_reply_chance(Some(&relation(0.0, 0.0, 1.0)));
        assert!(
            (tense_neutral - super::MIN_ADDRESSED_REPLY_CHANCE).abs() < 1e-9,
            "中性关系在张力拉满时应落到硬下限，实际 {tense_neutral}"
        );
        // 张力必须**压得过**好感：否则"闹别扭"这件事在行为上看不出来。
        assert!(
            config.addressed_reply_chance(Some(&relation(0.5, 0.8, 0.0)))
                > config.addressed_reply_chance(Some(&relation(0.5, 0.8, 0.5))),
            "同样好感下，张力更高的回复概率必须更低"
        );

        // 单看熟悉度：它确实抬高概率，但权重低于好感。
        let familiar = config.addressed_reply_chance(Some(&relation(1.0, 0.0, 0.0)));
        let liked = config.addressed_reply_chance(Some(&relation(0.0, 1.0, 0.0)));
        assert!(
            liked > familiar,
            "同一量级下好感应比熟悉度更有分量（{liked} vs {familiar}）"
        );

        // 概率永远在合法区间，权重配到极端也不会越界。
        let clamped_low = config.addressed_reply_chance(Some(&relation(-1.0, -1.0, 1.0)));
        assert!(clamped_low >= super::MIN_ADDRESSED_REPLY_CHANCE);
        let clamped_high = config.addressed_reply_chance(Some(&relation(1.0, 1.0, 0.0)));
        assert!(clamped_high <= 1.0);
    }

    /// 概率公式的四个配置项越界必须拒绝启动：它们直接乘关系维度，超范围会算出
    /// 无意义的值（例如负概率或必然回复），静默接受等于把旋钮做成了摆设。
    #[test]
    fn addressed_reply_probability_parameters_are_bounded() {
        for mutate in [
            |config: &mut GroupInterjectionConfig| {
                config.addressed_reply_probability_floor = 1.5;
            },
            |config: &mut GroupInterjectionConfig| {
                config.addressed_reply_affinity_weight = -0.1;
            },
            |config: &mut GroupInterjectionConfig| {
                config.addressed_reply_familiarity_weight = 2.0;
            },
            |config: &mut GroupInterjectionConfig| {
                config.addressed_reply_tension_weight = -0.5;
            },
        ] {
            let mut config = GroupInterjectionConfig::default();
            mutate(&mut config);
            assert!(
                config.validate().is_err(),
                "越界的概率参数必须被拒绝：{config:?}"
            );
        }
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
