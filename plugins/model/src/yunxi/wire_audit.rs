//! 上线请求审计：把**真正要发出去的那份请求**留成可核对的证据（P0 的第三件）。
//!
//! # 为什么不能只看源码
//!
//! "生产路径里没有提示词"是一个**关于运行时的事实**，不是关于仓库的事实：
//! 请求正文由配置、宿主常量、类型化投影、记忆、工具 schema 在运行时拼出来，
//! 源码 grep 干净不等于某一次请求干净。所以这里做两件事：
//!
//! 1. **指纹**：对最终消息序列（角色 + 内容，按顺序）取 SHA-256。同一份输入永远同一个值，
//!    所以"这条请求变了吗、从哪天开始变的"是可回答的，而不是靠回忆。
//! 2. **形状**：条数、总字节、各角色条数、人格是否在场及其字节数。
//!
//! 这是"零提示词"三段式验收里第 ② 段的取证基础（见 `docs/yunxi-eval-protocol.md` §4）：
//! 那段要求抓取并哈希真实 payload、逐字段对照允许清单。**本模块只负责取证，不负责判定**——
//! 判定在验收时对着允许清单做，写死在代码里就成了会漂的第二份真理。
//!
//! # 三条纪律
//!
//! - **不存正文**：只存指纹与计数。正文含用户内容，落库就欠一份按人删除的能力。
//! - **best-effort**：写失败只 WARN，绝不影响这一轮请求。
//! - **有保留期**：审计数据不是事实来源，按天老去。

use crate::model::{BotMemory, Roles};
use chrono::{DateTime, Duration, Utc};
use sha2::{Digest, Sha256};
use sqlx_core::query::query;
use sqlx_postgres::PgPool;
use uuid::Uuid;

/// 表名。
pub(super) const TABLE: &str = "yunxi_wire_audits";

/// **生成式承载点**：标签 → 固定开头。开头之后跟的是拼出来的数据
/// （唱歌模板表、语气提示、关系数值投影、批量正文序号），那部分没有常量可登记，
/// 所以识别时整段算作该承载点。
///
/// 与 `host_instruction_catalogue` 分开，是因为两者语义不同：
/// 账本里的条目是"这段字节就是这条指令"，这里是"从这里开始，后面是它的数据"。
pub(super) const GENERATED_CARRIER_PREFIXES: [(&str, &str); 7] = [
    (
        "sing_templates",
        crate::yunxi::core_model::SING_TEMPLATES_PREFIX,
    ),
    ("affect_tone", crate::yunxi::core_model::AFFECT_TONE_PREFIX),
    (
        "relation_values",
        crate::yunxi::core_model::RELATION_VALUES_PREFIX,
    ),
    (
        "plain_batch_message",
        crate::yunxi::core_model::PLAIN_BATCH_MESSAGE_PREFIX,
    ),
    (
        "core_working_memory",
        crate::yunxi::core_model::CORE_WORKING_MEMORY_PREFIX,
    ),
    (
        "core_thoughts",
        crate::yunxi::core_model::CORE_THOUGHTS_INSTRUCTION,
    ),
    (
        // 接续那条指令后面跟的是一句**带数字的**补充（"你已经回了 N 句"）。
        // 带数字的模板没法登记成字面量——账本按**精确子串**匹配，
        // 所以它天然属于"承载点 + 拼出来的数据"这一类。
        "core_continuation_turn",
        crate::yunxi::core_model::CORE_CONTINUATION_TURN_INSTRUCTION,
    ),
];

/// 建表语句。`purpose` 说明这是哪条链路的请求（普通回合 / 工具回合 / 反思……）。
pub(super) fn ddl() -> String {
    format!(
        r#"CREATE TABLE IF NOT EXISTS {TABLE} (
            id             BIGSERIAL PRIMARY KEY,
            occurred_at    TIMESTAMPTZ NOT NULL,
            purpose        TEXT NOT NULL,
            fingerprint    TEXT NOT NULL,
            message_count  INTEGER NOT NULL,
            total_bytes    INTEGER NOT NULL,
            system_count   INTEGER NOT NULL,
            user_count     INTEGER NOT NULL,
            data_count     INTEGER NOT NULL,
            assistant_count INTEGER NOT NULL,
            persona_present BOOLEAN NOT NULL,
            persona_bytes  INTEGER NOT NULL,
            created_at     TIMESTAMPTZ NOT NULL DEFAULT now()
        )"#
    )
}

/// 附加式迁移：老库补三列。与记忆表的 `subject`/`tags` 同一做法——
/// `ADD COLUMN IF NOT EXISTS` + 可空/默认值，对已有行无破坏，部署顺序不敏感。
/// 未识别正文摘录的字符上限。
///
/// 摘录只为**指出是哪一段**，不是留档：够认出"哦，是那句"就行。
/// 太长会把日志刷成一片正文，而那是另一种没人看。
pub(super) const UNKNOWN_SAMPLE_CHARS: usize = 120;

pub(super) const COLUMN_MIGRATIONS: [&str; 8] = [
    "ALTER TABLE yunxi_wire_audits ADD COLUMN IF NOT EXISTS known_instructions TEXT[] NOT NULL DEFAULT '{}'",
    // 老行没有这一列的内容，而**这是对的**：那些行写下的那一刻没人问过
    // "这一轮走的是哪条路"，事后也补不出来。空数组的含义是"这一格没有读数"，
    // 判据那边按"不知道"处理，不许当成"什么都没走过"。
    "ALTER TABLE yunxi_wire_audits ADD COLUMN IF NOT EXISTS turn_paths TEXT[] NOT NULL DEFAULT '{}'",
    "ALTER TABLE yunxi_wire_audits ADD COLUMN IF NOT EXISTS unknown_system_count INTEGER NOT NULL DEFAULT 0",
    "ALTER TABLE yunxi_wire_audits ADD COLUMN IF NOT EXISTS unknown_system_bytes INTEGER NOT NULL DEFAULT 0",
    // **与回放账共用的那个键**：有了它才能问"这一轮真的调了模型吗"——
    // 2026-09-21 想量"每个事件问过模型没有"时，两本账各自都不知道对方说的是哪一轮，
    // 只能靠时间戳猜。老行是 NULL（那时没记过），**不许当成"没调过"**。
    "ALTER TABLE yunxi_wire_audits ADD COLUMN IF NOT EXISTS event_id UUID",
    // **第 4 步"主动回忆率"的两格**（协议 §2 的验收数）。
    //
    // 分母 = 这次请求声明了哪些工具（含不含 `memory.search`）；
    // 分子 = 这次响应真的调了哪些。此前分子只有日志里的**条数**、
    // 分母压根没有——于是"她本来可以查记忆的回合有多少、其中几次真的查了"
    // 两件事都数不出来（§9.107 量到：一天 4 个带工具的回复回合、主动回忆 0 次）。
    //
    // **空数组 = 这一格没有读数，不是"一个工具都没声明"**：老行（加列之前写的）
    // 就是这样，判据那边按"不知道"处理。这一点与 `turn_paths` 同一口径。
    "ALTER TABLE yunxi_wire_audits ADD COLUMN IF NOT EXISTS tools_offered TEXT[] NOT NULL DEFAULT '{}'",
    "ALTER TABLE yunxi_wire_audits ADD COLUMN IF NOT EXISTS tool_calls TEXT[] NOT NULL DEFAULT '{}'",
    // **这一轮注入了哪几条记忆**（第 4 步验收的另一半："引用可训练"）。
    //
    // 存**键**不存正文：正文落库就欠一份按人删的能力（这张表的既有约束）。
    // 有了键，"她的回复引用了记忆吗"才能在没有正文的账本上被离线量出来
    //（把键 join 回记忆库取内容，再与语料里的回复对拍）。
    //
    // 空数组 = 这一轮没有注入（或老行）——两件事在这一列上同形，
    // 所以判据要配合 `turn_paths` 里的 `memory_injected` 一起读。
    "ALTER TABLE yunxi_wire_audits ADD COLUMN IF NOT EXISTS memory_ids UUID[] NOT NULL DEFAULT '{}'",
];

/// 保留期清理用的时间索引，以及"按用途看变化"的索引。
pub(super) const INDEXES: [&str; 3] = [
    "CREATE INDEX IF NOT EXISTS yunxi_wire_audits_retention_idx
     ON yunxi_wire_audits (occurred_at)",
    "CREATE INDEX IF NOT EXISTS yunxi_wire_audits_purpose_idx
     ON yunxi_wire_audits (purpose, occurred_at DESC)",
    // 按事件 id 反查：`yunxi_turn_replays` 靠它 join 过来。
    "CREATE INDEX IF NOT EXISTS yunxi_wire_audits_event_idx
     ON yunxi_wire_audits (event_id)",
];

/// **这一轮走过了哪几条路**——提示词退役唯一缺的那半张表。
///
/// # 为什么需要它
///
/// "某条承载点这一窗口没出现"有两种原因：**退役了**，或者**那条路压根没走**。
/// 2026-09-21 之前的分不出这两种，于是真机上报过"已退役 25 项"而实际退役 0 项
/// （§9.50：名单里躺着自主回合专用的承载点，而自主回合那次从没跑过）。
/// 要从"不在场"里得出"退役"，就得先知道**那条路这一窗口跑过没有**。
///
/// # 为什么记在账本里，而不是事后从别处推
///
/// 这些条件在 `plan()` 里都是现成的局部量，**别的地方推不出来**：
/// 账本里的 `purpose` 只能说"这是 Core 回合"，形状三个计数也说不出
/// "这一轮她被点名了没有""是不是自主唤醒的"。所以记在写入的那一刻——
/// 那也正是唯一还知道答案的时刻。
///
/// # 词表
///
/// 前九条是"这一轮的形状"，后四条是"这条路今天开着吗"。放在同一张词表里，
/// 是因为判据要问的是同一件事：**这条承载点这一窗口有没有机会出现**。
/// 唱歌关掉的那一周，`core_sing` 不在场与"退役"无关。
pub(super) const TURN_PATHS: [&str; 27] = [
    // **词表版本标记**：每一行都带它。它的用途只有一个——**判断这一行的路径
    // 是用哪一版词表写的**。
    //
    // 2026-09-21 加数据条件那七条标记时踩到的：老行里没有那七条，于是"老行里
    // 出现了某条承载点、而声明要求一个新标记"被判成"声明写窄了"——
    // **三条假警报**。判据本身没错（声明确实比老行的读法窄），错的是拿两个
    // 词表下的行去比。加这一条之后，那个对拍只在新词表的行上做。
    //
    // 词表再变就再加一条（`paths_v4`），并把 `prompt_gates::PATHS_VERSION` 一起改过去；
    // **不要改已发布那几条的拼写**（历史行里写的就是它们）。
    //
    // 2026-09-22：加了 `memory_injected` ⇒ 词表从 `paths_v2` 升到 `paths_v3`。
    // 代价照写：**旧行（v2）从此不能用来证伪声明**，退役判定会安静一阵，
    // 直到新词表的行攒够——这正是版本标记存在的意义（§9.50 那三条假警报）。
    //
    // `portrait_present` 是在 v3 上**加的或条件**，不是把已有声明收窄成一个
    // 旧行没有的必填标记：短画像这条承载点仍然可以由 `profile_present` 满足。
    // 所以这里不加 `paths_v4`。旧行里「有长期要求且下发了档案」照旧对得上。
    "paths_v3",
    "direct",
    "group",
    "plain_round",
    "addressed",
    "ambient",
    "continuation",
    "tool",
    "tool_follow_up",
    "autonomous",
    "explicit_batch",
    "intrinsic_route",
    "sing_ready",
    "voice_ready",
    "sticker_ready",
    "mind_active",
    "world_context_ready",
    // **数据条件**：这几条承载点不是"回合形状"决定的，而是"这一轮有没有那份
    // 数据"决定的。2026-09-21 真机第一次给出退役判定时，五条"可判退役"**全是
    // 这一类**——不是退役，是那一轮没有那份数据。声明里把"只要窗口里有请求"
    // 当成充分条件，而它从来不是。
    "mind_context_present",
    "affect_tone_present",
    "relation_present",
    "goals_present",
    "profile_present",
    "portrait_present",
    // 交接块是否真下发了。只服务新承载点 `core_persona_handoff`，
    // 不收窄任何旧声明，所以词表仍是 `paths_v3`。
    "handoff_present",
    "host_history_present",
    "pending_outgoing_present",
    // **她面前有没有记忆**（第 4 步的验收数用得着，§9.110）：
    // 与上面那七条"数据条件"同一族——它说的是"这一轮真的有那份数据"，
    // 不是"这个开关开着"。
    "memory_injected",
];

/// 算 [`TURN_PATHS`] 要看的输入。
///
/// **故意是一个只装布尔的纯结构体**：这些量在 `plan()` 里都是现成的，
/// 抽出来之后"哪种回合带哪几个路径标记"可以在没有模型、没有库的情况下断言。
///
/// `direct` / `group` 说的是**这一轮的会话是私聊还是群聊**，与形状无关：
/// 工具回执与自主回合也要能说清自己在哪个会话里，否则"私聊历史那一段"
/// （它在这三种形状下都会下发）永远只能声明成"随便哪一轮"。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct TurnShape {
    /// 会话是私聊（`Some(false)` = 群聊，`None` = 这一轮认不出会话）。
    pub direct: Option<bool>,
    /// 这一轮带一条入站消息。
    pub has_message: bool,
    /// 她被点名了（`addressed_turn` 的结论）。
    pub addressed: bool,
    /// 群聊里没点名她的那一次候选接话。
    pub ambient: bool,
    /// 群聊里"接着往下说"的那一条。
    pub continuation: bool,
    /// 这一轮要求用受控工具（所以不带普通正文口径）。
    pub tool_requested: bool,
    /// 这一轮进了"受控工具"那一段（Strong 档 + 工具协议获准）。
    ///
    /// 注意它**不等于**"工具真的下发了"：素材库里没有可用工具时这一段仍会走，
    /// 只是改成下发"工具注册表不可用"那句话。十三条工具档位正文都在这一段里，
    /// 所以判据要的是这一段进没进，不是工具成没成。
    pub tool_block: bool,
    /// 上一轮的工具结果回来了。
    pub tool_follow_up: bool,
    /// 宿主唤醒的自主回合。
    pub autonomous: bool,
    /// 用户明确要 N 条消息。
    pub explicit_batch: bool,
    /// 走的是 Intrinsic 档。
    pub intrinsic_route: bool,
    /// 唱歌开着、且这一轮会取旋律模板。
    pub sing_ready: bool,
    /// 语音开着。
    pub voice_ready: bool,
    /// 贴纸库可用（开关开着且库不为空）。
    pub sticker_ready: bool,
    /// Mind 是 Active 且有内容（念头/候选那两段的前提）。
    pub mind_active: bool,
    /// 世界底噪这一段开着（`reply_context_active`）。
    pub world_context_ready: bool,
    /// 这一轮真的带上了 Mind 快照（`core_expression_proposal` 之外的那两段）。
    pub mind_context_present: bool,
    /// 这一轮真的带上了语气档。
    pub affect_tone_present: bool,
    /// 这一轮真的带上了关系数值。
    pub relation_present: bool,
    /// 这一轮真的有非终态目标。
    pub goals_present: bool,
    /// 这一轮真的有这个人自己的长期要求。
    pub profile_present: bool,
    /// 这一轮真的下发了短画像（关系 / 称呼 / 长期要求至少有一段；关掉画像时
    /// 与 `profile_present` 重合）。
    pub portrait_present: bool,
    /// 这一轮的历史窗口顶满或被按条数裁过，并且交接块真下发了。
    pub handoff_present: bool,
    /// 这一轮真的有"最近发生过的事"。
    pub host_history_present: bool,
    /// 这一轮真的有一份冻住的旧候选。
    pub pending_outgoing_present: bool,
    /// **这一轮把召回的记忆摆在她面前了**（`input.memories` 非空）。
    ///
    /// 为什么它必须是一格：第 4 步的验收数是"主动回忆率 > 0"，而"她不调
    /// `memory.search`"有两种完全不同的解释——**她面前已经有记忆了**（宿主注入过，
    /// 没必要再查），或者**她面前什么都没有却也没去查**（那才是行为问题）。
    /// 在这之前这两者分不开，而那正是"读数没有分母"的另一种形态（§9.107）。
    ///
    /// 判据与注入点**逐字相同**（`core_model.rs` 里 `if !input.memories.is_empty()`
    /// 那一段决定要不要下发"可用记忆"那块），不在取证点重推一遍。
    ///
    /// # 这一格已经被用来否掉一个方案（2026-09-22，见 §9.119）
    ///
    /// 第 4 步原本的依赖里写着"`recall_head` 的调用者"——即"在门之前再加一个
    /// 回忆决策点"。真机数据（n=36）给出的是：**进入规划器的回合里 100% 都有注入、
    /// 一次空召回都没有**。所以"她面前没有记忆"不是瓶颈，在门之前再加决策点
    /// 解决的不是这个问题——**那个方案被数据否了，别再重开**。
    ///
    /// 真正缺的是"面前有记忆却不主动查"（那是 §9.111 量到的工具下发问题），
    /// 以及"查出来的她有没有用上"（§9.128 的对拍）。两条都不在门的这一侧。
    pub memory_injected: bool,
}

/// 这一轮的路径标记，**去重后按字典序**（顺序稳定，方便逐窗口对账）。
///
/// 两条判据都不是"看起来对"，而是照 `core_model.rs` 里那几段 `if` 抄的：
///
/// - `plain_round` = 带消息**且**不要求工具：普通正文口径那一整段
///   （`core_plain_turn` 及其附带的唱歌/语音/贴纸/候选）正是这个条件。
/// - `sing_ready` / `voice_ready` / `sticker_ready` / `mind_active` 四个布尔
///   **由调用点判**：它们的含义是"这一轮真的会走到那条路"，不是"开关开着"。
///   唱歌模板只在普通回合取，这一层由 `core_model.rs` 那几行负责（它那里才有
///   `message.is_some()`），本函数不再推导第二遍——两处判据漂开时，
///   账本记的会是其中一个、声明读的是另一个。
pub(super) fn turn_paths(shape: &TurnShape) -> Vec<&'static str> {
    let mut paths = Vec::new();
    match shape.direct {
        Some(true) => paths.push("direct"),
        Some(false) => paths.push("group"),
        // 认不出会话就不记：记成"群聊"会把一个假的事实写进账本，
        // 而判据会拿它当"那条路跑过"。
        None => {}
    }
    if shape.has_message && !shape.tool_requested && !shape.tool_follow_up {
        paths.push("plain_round");
    }
    if shape.addressed {
        paths.push("addressed");
    }
    if shape.ambient {
        paths.push("ambient");
    }
    if shape.continuation {
        paths.push("continuation");
    }
    if shape.tool_block {
        paths.push("tool");
    }
    if shape.tool_follow_up {
        paths.push("tool_follow_up");
    }
    if shape.autonomous {
        paths.push("autonomous");
    }
    if shape.explicit_batch {
        paths.push("explicit_batch");
    }
    if shape.intrinsic_route {
        paths.push("intrinsic_route");
    }
    if shape.sing_ready {
        paths.push("sing_ready");
    }
    if shape.voice_ready {
        paths.push("voice_ready");
    }
    if shape.sticker_ready {
        paths.push("sticker_ready");
    }
    if shape.mind_active {
        paths.push("mind_active");
    }
    if shape.world_context_ready {
        paths.push("world_context_ready");
    }
    if shape.mind_context_present {
        paths.push("mind_context_present");
    }
    if shape.affect_tone_present {
        paths.push("affect_tone_present");
    }
    if shape.relation_present {
        paths.push("relation_present");
    }
    if shape.goals_present {
        paths.push("goals_present");
    }
    if shape.profile_present {
        paths.push("profile_present");
    }
    if shape.portrait_present {
        paths.push("portrait_present");
    }
    if shape.handoff_present {
        paths.push("handoff_present");
    }
    if shape.host_history_present {
        paths.push("host_history_present");
    }
    if shape.pending_outgoing_present {
        paths.push("pending_outgoing_present");
    }
    // **她面前有没有记忆**：第 4 步"主动回忆率"的分母里那一半（§9.110）。
    if shape.memory_injected {
        paths.push("memory_injected");
    }
    // 版本标记**每一行都带**：它是"这一行的路径是拿哪一版词表写的"唯一凭据。
    //
    // **引用常量，不写字面量**：这里原来写死 `crate::yunxi::prompt_gates::PATHS_VERSION`，升到 v3 时漏改了一处，
    // 而下面的 `debug_assert` 当场把它拦下了（守卫是有效的——但它能拦下是因为
    // 词表里已经没有 v2 了）。引用常量之后，升版本只有一处要改。
    paths.push(crate::yunxi::prompt_gates::PATHS_VERSION);
    paths.sort_unstable();
    // 词表与发出点必须一致：打错一个字母（`plain_round` 写成 `plain_turn`）
    // 不会编译失败，只会让那条承载点永远"判不了"——而那在日志里与"一切正常"
    // 长得一模一样。所以这里当场拦下，测试里跑得到。
    debug_assert!(
        paths.iter().all(|path| TURN_PATHS.contains(path)),
        "路径标记必须来自 TURN_PATHS 词表：{paths:?}"
    );
    paths
}

/// 一次请求的形状（不含正文）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WireAudit {
    /// 这次请求里出现了哪些**已知的宿主指令承载点**（标签，不是正文）。
    ///
    /// 这是"提示词退役"唯一的进度量尺：标签在减少就是真的在退役；
    /// 而"未识别的 system 正文"是它的反面证据——要么漏登记，要么真有一份
    /// 没人管的指令。
    pub known_instructions: Vec<String>,
    /// 这一轮走了哪几条路（见 [`TURN_PATHS`]）。
    ///
    /// 它与 `known_instructions` 是一对：那一列说"这一轮出现了哪些承载点"，
    /// 这一列说"这一轮**本该有机会**出现哪些"。缺了后者，
    /// "某条承载点没出现"就分不出是退役还是那条路没走（§9.50）。
    pub turn_paths: Vec<String>,
    /// 未识别的 system 消息条数与字节数。
    pub unknown_system_count: u16,
    pub unknown_system_bytes: u32,
    /// **那段没人认领的 system 正文的开头**（有上限，见 [`UNKNOWN_SAMPLE_CHARS`]）。
    ///
    /// 为什么不落库、只在日志里用：这张表的纪律是"只存指纹与计数"，这里不破例。
    /// 但它必须存在——否则门禁红了只会说"有 47 字节没人认领"，
    /// 而**排查的人拿不到任何线索**，只能把整条链路重新读一遍。
    ///
    /// 摘录 system 正文不涉及用户内容：system 那一段全是宿主自己写的，
    /// 用户的话在 `user`/`data` 角色里，而这里只取判定为"没人认领"的 system。
    pub unknown_system_sample: Option<String>,
    pub fingerprint: String,
    pub message_count: u16,
    pub total_bytes: u32,
    pub system_count: u16,
    pub user_count: u16,
    pub data_count: u16,
    pub assistant_count: u16,
    pub persona_present: bool,
    pub persona_bytes: u32,
}

/// 摘录一段正文的开头：按**字符**截（不是字节——中文按字节切会切出半个字），
/// 并把换行压成空格，免得日志里一段正文占好几行。
fn bounded_sample(content: &str) -> String {
    let flattened = content.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut sample: String = flattened.chars().take(UNKNOWN_SAMPLE_CHARS).collect();
    if flattened.chars().count() > UNKNOWN_SAMPLE_CHARS {
        sample.push('…');
    }
    sample
}

/// 账本识别：这条 system 消息里**出现了哪些承载点** + **多少字节没人认领**。
///
/// 两条语义都是被真实 wire 逼出来的，不是口味问题：
///
/// 1. **包含匹配，不是前缀匹配。** 线上 system 消息是拼出来的：
///    `core_plain_turn_instruction` 把正文契约、语音、唱歌、贴纸、状态候选接成一条，
///    `with_chat_style` 又把口语化契约接在后面。按前缀只能认出排第一的那个，
///    后面几个再活跃也永远不会出现在账上——审计会持续少报，而少报看起来像"在退役"。
/// 2. **未识别字节按区间并集算。** 若用"整条命中就算已知"，往一条已登记的指令后面
///    续一段没人管的正文，审计会一声不响地把它算成已知。逐条覆盖再取并集，
///    剩下的才是真正没人认领的字节。
///
/// 返回的标签未排序去重，调用方负责。
///
/// 第三个返回值是**第一段没人认领的正文本身**（`None` = 全被认领）。为什么要返回它：
/// 2026-09-20 第一版摘录取的是**整条消息的开头**，于是线上报出来的是一段
/// **已经登记过**的指令的开头——"未登记的是哪一段"这个问题反而更难答了。
/// 摘录要指向真正没人认领的那几个字节，不是这条消息长什么样。
///
/// `also_covered` 是**除了账本之外还要算作"有主"的文本**。目前只有一样：人格
/// （它有自己的 `persona_present` / `persona_bytes` 两个字段，既不是承载点、
/// 也不该算成"没人认领的正文"）。为什么不能像以前那样按**整条消息**跳过：
/// 打开 `server.merge_system_messages` 之后人格和所有指令被合成一条，
/// 那时"这条消息就是人格"不再成立，人格的 1117 字节会直接变成一笔假未知——
/// **零提示词闸门会因此变红，而红的原因是记法变了，不是真的漏登记。**
pub(super) fn classify<'a>(
    content: &'a str,
    catalogue: &[(&'static str, &'static str)],
    also_covered: &[&str],
) -> (Vec<&'static str>, u32, Option<&'a str>) {
    let mut labels: Vec<&'static str> = Vec::new();
    let mut covered = vec![false; content.len()];
    for text in also_covered {
        if text.is_empty() {
            continue;
        }
        let mut cursor = 0usize;
        while cursor < content.len() {
            let Some(offset) = content[cursor..].find(text) else {
                break;
            };
            let start = cursor + offset;
            let end = start + text.len();
            covered[start..end].fill(true);
            cursor = end;
        }
    }
    for (label, text) in catalogue {
        if text.is_empty() {
            continue;
        }
        let mut cursor = 0usize;
        let mut appeared = false;
        while cursor < content.len() {
            // `find` 返回的一定是字符边界，所以下面的切片不会在 UTF-8 中间断字。
            let Some(offset) = content[cursor..].find(text) else {
                break;
            };
            let start = cursor + offset;
            let end = start + text.len();
            covered[start..end].fill(true);
            appeared = true;
            cursor = end;
        }
        if appeared {
            labels.push(label);
        }
    }
    // 生成式段落（唱歌模板表）后面接的是拼出来的数据，而数据没有常量可以登记。
    // 把它后面直到**下一个承载点之前**的字节也算作它的一部分；否则每次下发模板
    // 都会报一笔"没人认领的正文"，那是假信号，会把真信号淹掉。
    for (_, prefix) in GENERATED_CARRIER_PREFIXES {
        if prefix.is_empty() {
            continue;
        }
        let mut cursor = 0usize;
        while cursor < content.len() {
            let Some(offset) = content[cursor..].find(prefix) else {
                break;
            };
            let start = cursor + offset;
            let after_prefix = start + prefix.len();
            // 从**前缀之后**开始找下一个承载点的开头——前缀自己就是被覆盖的，
            // 从 start 开始找会立刻命中它自己，于是这段数据永远吸收不进来。
            let end = (after_prefix..content.len())
                .find(|index| covered[*index])
                .unwrap_or(content.len());
            if end > start {
                covered[start..end].fill(true);
            }
            cursor = after_prefix;
        }
    }
    // 只算**整字**都没被覆盖、且不是空白的字符：拼接处会有 `\n\n` 这类分隔符
    // （`with_chat_style` 就插了两个换行），把它们算成"没人认领的正文"会让每一次
    // 请求都背上一笔假未知，把真信号淹掉。
    // 求和的是 `len_utf8()` 不是字符个数：这一列叫 `unknown_system_bytes`，
    // 中文一个字三字节，按个数记会小两倍，跟 `total_bytes` 没法对账。
    // 判据与下面那段摘录共用同一个谓词，免得"算出来的字节数"与"摘出来的那段"
    // 指着两个不同的东西。
    let is_unclaimed = |offset: usize, character: char| {
        let end = offset + character.len_utf8();
        !character.is_whitespace() && covered[offset..end].iter().all(|byte| !*byte)
    };
    let uncovered: usize = content
        .char_indices()
        .filter(|(offset, character)| is_unclaimed(*offset, *character))
        .map(|(_, character)| character.len_utf8())
        .sum();
    // 第一段没人认领的正文：从第一个"整字都没被覆盖"的字符起，一直取到**碰回
    // 已被认领的字节**为止。空白留在这一段里面——它在正文中间，摘出来才读得通。
    let first_unclaimed = content
        .char_indices()
        .find(|(offset, character)| is_unclaimed(*offset, *character))
        .map(|(start, _)| {
            let end = content[start..]
                .char_indices()
                .find(|(offset, _)| covered[start + offset])
                .map_or(content.len(), |(offset, _)| start + offset);
            &content[start..end]
        });
    (
        labels,
        u32::try_from(uncovered).unwrap_or(u32::MAX),
        first_unclaimed,
    )
}

/// 对最终消息序列取证。
///
/// `persona` 传当前配置里的那一份：模块只回答"它在不在、多少字节"，
/// **不判断该不该在**——那是验收的事。
///
/// `catalogue` 是宿主指令承载点账本（标签 → 文本）。识别按**包含**匹配，
/// 未识别字节按**区间并集**算——两者的理由见 [`classify`]。
pub(super) fn inspect(
    messages: &[BotMemory],
    persona: &str,
    catalogue: &[(&'static str, &'static str)],
    shape: &TurnShape,
) -> WireAudit {
    let mut hasher = Sha256::new();
    let mut total_bytes: u64 = 0;
    let (mut system, mut user, mut data, mut assistant) = (0u16, 0u16, 0u16, 0u16);
    let mut persona_present = false;
    let mut known_instructions: Vec<String> = Vec::new();
    let mut unknown_system_count: u16 = 0;
    let mut unknown_system_bytes: u32 = 0;
    let mut unknown_system_sample: Option<String> = None;
    // 与 `insert_persona_context` 对齐：它落进 wire 的是 trim 过的人格，
    // 这里不 trim 的话 `contains` 会因为首尾空白而漏判。
    let persona = persona.trim();
    for message in messages {
        // 角色与内容一起进哈希：同一段文字换个角色是另一份请求。
        hasher.update(role_label(&message.role).as_bytes());
        hasher.update([0x1f]);
        hasher.update(message.content.as_bytes());
        hasher.update([0x1e]);
        total_bytes += message.content.len() as u64;
        match &message.role {
            Roles::System => {
                system = system.saturating_add(1);
                // 人格**不算未知**：它自己有 `persona_present` / `persona_bytes`
                // 两个专门字段（`insert_persona_context` 落进 wire 的就是配置原文）。
                // 若也算进未知，每次请求都会背上一条假未知，真正该盯的数
                // （漏登记的指令）就被淹掉了。
                let (labels, uncovered, unclaimed) =
                    classify(&message.content, catalogue, &[persona]);
                for label in labels {
                    if !known_instructions.iter().any(|known| known == label) {
                        known_instructions.push(label.to_owned());
                    }
                }
                // 只有**真的存在没人认领的字节**才算一条未知消息：
                // 一条已登记指令后面被续了一段没登记的正文，也要能看见。
                if uncovered > 0 {
                    unknown_system_count = unknown_system_count.saturating_add(1);
                    unknown_system_bytes = unknown_system_bytes.saturating_add(uncovered);
                    // 只留**第一条**：一次请求里出现多段未识别正文时，
                    // 第一条通常就是漏登记的那条；全列出来反而看不清。
                    if unknown_system_sample.is_none()
                        && let Some(unclaimed) = unclaimed
                    {
                        unknown_system_sample = Some(bounded_sample(unclaimed));
                    }
                }
            }
            Roles::User => user = user.saturating_add(1),
            Roles::Data => data = data.saturating_add(1),
            Roles::Assistant => assistant = assistant.saturating_add(1),
        }
        if !persona.is_empty() && message.content.contains(persona) {
            persona_present = true;
        }
    }
    let fingerprint: [u8; 32] = hasher.finalize().into();
    known_instructions.sort();
    WireAudit {
        known_instructions,
        turn_paths: turn_paths(shape).into_iter().map(str::to_owned).collect(),
        unknown_system_count,
        unknown_system_bytes,
        unknown_system_sample,
        fingerprint: fingerprint
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
        message_count: u16::try_from(messages.len()).unwrap_or(u16::MAX),
        total_bytes: u32::try_from(total_bytes).unwrap_or(u32::MAX),
        system_count: system,
        user_count: user,
        data_count: data,
        assistant_count: assistant,
        persona_present,
        persona_bytes: u32::try_from(persona.len()).unwrap_or(u32::MAX),
    }
}

/// 角色的稳定拼写（进哈希用）。
///
/// 用穷举 `match` 而不是 Debug：Debug 的拼写不是契约，改名会**静默**改掉所有历史指纹，
/// 而指纹的全部意义就是"同样的输入给同样的值"。
pub(super) fn role_label(role: &Roles) -> &'static str {
    match role {
        Roles::System => "system",
        Roles::User => "user",
        Roles::Data => "data",
        Roles::Assistant => "assistant",
    }
}

/// 建表（幂等）。
pub(super) async fn initialize_schema(pool: &PgPool) -> Result<(), sqlx_core::error::Error> {
    query(&ddl()).execute(pool).await?;
    for statement in COLUMN_MIGRATIONS {
        query(statement).execute(pool).await?;
    }
    for statement in INDEXES {
        query(statement).execute(pool).await?;
    }
    Ok(())
}

/// 落一条审计。调用方负责 best-effort。
/// **把"这一轮声明了哪些工具、真的调了哪些"回填到那一行审计上**（第 4 步的验收数）。
///
/// 为什么是回填而不是写在 `append` 里：`append` 跑在**请求发出之前**
/// （那时才取得到报文），而"调了哪些"要等响应回来。两格合起来才是那个比例的分子分母，
/// 所以由调用方在拿到响应之后一次写回——与 shadow 读数回填 `shadow_decision`
/// 是同一个形状。
///
/// 写 0 行不是错误：没有审计行（老版本、或审计 best-effort 失败过）时如实返回 0，
/// 调用方只记一条 warn。**不许把它变成"这一轮没声明工具"**——空数组的含义是没有读数。
pub(super) async fn record_tool_usage(
    pool: &PgPool,
    event_id: Uuid,
    offered: &[String],
    called: &[String],
) -> Result<u64, sqlx_core::error::Error> {
    let outcome = query(&format!(
        "UPDATE {TABLE} SET tools_offered = $2, tool_calls = $3 WHERE event_id = $1"
    ))
    .bind(event_id)
    .bind(offered.to_vec())
    .bind(called.to_vec())
    .execute(pool)
    .await?;
    Ok(outcome.rows_affected())
}

/// **这一轮注入了哪几条记忆**（第 4 步的"引用可训练"那一半）。
///
/// 与 `record_tool_usage` 同形：请求那一刻才知道注入了什么，而写审计行也在那一刻，
/// 所以由调用方紧接着回填——**不塞进 `TurnShape`**：那个结构体的注释写着
/// "故意是一个只装布尔的纯结构体"，往里塞一个数组会破坏它存在的理由
/// （"哪种回合带哪几个路径标记"要能在没有库、没有模型时断言）。
///
/// 写 0 行不是错误（审计 best-effort 失败过就没有那一行），如实返回 0。
pub(super) async fn record_injected_memories(
    pool: &PgPool,
    event_id: Uuid,
    memory_ids: &[Uuid],
) -> Result<u64, sqlx_core::error::Error> {
    let outcome = query(&format!(
        "UPDATE {TABLE} SET memory_ids = $2 WHERE event_id = $1"
    ))
    .bind(event_id)
    .bind(memory_ids.to_vec())
    .execute(pool)
    .await?;
    Ok(outcome.rows_affected())
}

pub(super) async fn append(
    pool: &PgPool,
    occurred_at: DateTime<Utc>,
    purpose: &str,
    audit: &WireAudit,
    event_id: Option<Uuid>,
) -> Result<u64, sqlx_core::error::Error> {
    let outcome = query(&format!(
        "INSERT INTO {TABLE} (
            occurred_at, purpose, fingerprint, message_count, total_bytes,
            system_count, user_count, data_count, assistant_count,
            persona_present, persona_bytes,
            known_instructions, unknown_system_count, unknown_system_bytes, turn_paths,
            event_id
         ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16)"
    ))
    .bind(occurred_at)
    .bind(purpose.to_owned())
    .bind(audit.fingerprint.clone())
    .bind(i32::from(audit.message_count))
    .bind(i32::try_from(audit.total_bytes).unwrap_or(i32::MAX))
    .bind(i32::from(audit.system_count))
    .bind(i32::from(audit.user_count))
    .bind(i32::from(audit.data_count))
    .bind(i32::from(audit.assistant_count))
    .bind(audit.persona_present)
    .bind(i32::try_from(audit.persona_bytes).unwrap_or(i32::MAX))
    .bind(audit.known_instructions.clone())
    .bind(i32::from(audit.unknown_system_count))
    .bind(i32::try_from(audit.unknown_system_bytes).unwrap_or(i32::MAX))
    .bind(audit.turn_paths.clone())
    .bind(event_id)
    .execute(pool)
    .await?;
    Ok(outcome.rows_affected())
}

/// 按保留期清理。`retention_days <= 0` 表示"不清理"。
pub(super) async fn prune(
    pool: &PgPool,
    now: DateTime<Utc>,
    retention_days: i64,
) -> Result<u64, sqlx_core::error::Error> {
    if retention_days <= 0 {
        return Ok(0);
    }
    let cutoff = now - Duration::days(retention_days);
    let outcome = query(&format!("DELETE FROM {TABLE} WHERE occurred_at < $1"))
        .bind(cutoff)
        .execute(pool)
        .await?;
    Ok(outcome.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::{TurnShape, WireAudit, inspect, turn_paths};
    use crate::model::{BotMemory, Roles};
    use uuid::Uuid;

    fn message(role: Roles, content: &str) -> BotMemory {
        BotMemory {
            role,
            content: content.to_owned(),
        }
    }

    /// **指纹跟着内容走，不跟着条数走。**
    ///
    /// 这是它存在的唯一理由：同一份请求永远同一个值，改一个字就变——
    /// 于是"这条请求从哪天开始不一样了"是可回答的。
    /// **路径标记照条件抄，不是想当然。**
    ///
    /// 这一格的判据来自 `core_model.rs` 里那几段 `if`：普通正文口径要
    /// "带消息且不要求工具"，自主回合与工具回执**都不带**消息，所以它们
    /// 不许被算进普通回合——算进去，"那条路跑过"就成了假的事实。
    #[test]
    fn turn_paths_follow_the_conditions_in_the_planner() {
        // 私聊普通回合：direct + plain_round + 各开关。
        let plain = TurnShape {
            direct: Some(true),
            has_message: true,
            sing_ready: true,
            voice_ready: true,
            sticker_ready: true,
            mind_active: true,
            world_context_ready: true,
            ..TurnShape::default()
        };
        assert_eq!(
            turn_paths(&plain),
            vec![
                "direct",
                "mind_active",
                crate::yunxi::prompt_gates::PATHS_VERSION,
                "plain_round",
                "sing_ready",
                "sticker_ready",
                "voice_ready",
                "world_context_ready",
            ]
        );

        // **记忆在不在她面前**（第 4 步的分母，§9.110）：这一格与上面那七条
        // 数据条件同一族——它说的是"这一轮真的有那份数据"。
        let with_memory = TurnShape {
            memory_injected: true,
            ..TurnShape::default()
        };
        assert_eq!(
            turn_paths(&with_memory),
            vec!["memory_injected", crate::yunxi::prompt_gates::PATHS_VERSION],
            "有记忆就要出现这一条（没有它，'她不查记忆'与'她面前本来就有记忆'分不开）"
        );
        let with_handoff = TurnShape {
            handoff_present: true,
            ..TurnShape::default()
        };
        assert!(
            turn_paths(&with_handoff).contains(&"handoff_present"),
            "交接块真下发时路径里要有这一条，否则退役判定分不出「没裁到」和「指令没了」"
        );

        // 工具轮：带消息、但要求工具 ⇒ **不是**普通回合。
        let tool_round = TurnShape {
            direct: Some(false),
            has_message: true,
            tool_requested: true,
            tool_block: true,
            ..TurnShape::default()
        };
        let paths = turn_paths(&tool_round);
        assert!(paths.contains(&"tool"), "{paths:?}");
        assert!(
            !paths.contains(&"plain_round"),
            "要求工具的那一轮不走普通正文口径：{paths:?}"
        );

        // 自主回合：没有消息，所以既不是普通回合，也不带普通回合那几条开关。
        // 自主回合：没有消息，所以不是普通回合。`sing_ready` / `voice_ready`
        // 由**调用点**按"这一轮真的会去取模板"给（那里才有 `message.is_some()`），
        // 所以这里给 false 才是自洽的——本轮这一格没有额外的推导。
        let autonomous = TurnShape {
            direct: Some(true),
            autonomous: true,
            mind_active: true,
            ..TurnShape::default()
        };
        let paths = turn_paths(&autonomous);
        assert_eq!(
            paths,
            vec![
                "autonomous",
                "direct",
                "mind_active",
                crate::yunxi::prompt_gates::PATHS_VERSION
            ]
        );

        // 认不出会话：**不记**，不许默认成群聊。
        let unknown = TurnShape {
            has_message: true,
            ..TurnShape::default()
        };
        assert_eq!(
            turn_paths(&unknown),
            vec![crate::yunxi::prompt_gates::PATHS_VERSION, "plain_round"]
        );
    }

    #[test]
    fn fingerprint_changes_with_content_and_role_but_not_with_noise() {
        let persona = "你叫芸汐。";
        let base = vec![
            message(Roles::System, persona),
            message(Roles::User, "在吗"),
        ];
        let first = inspect(&base, persona, &[], &TurnShape::default());
        let again = inspect(&base, persona, &[], &TurnShape::default());
        assert_eq!(first.fingerprint, again.fingerprint, "同样的输入必须同值");

        let mut with_extra = base.clone();
        with_extra.push(message(Roles::System, "新增的一条指令"));
        assert_ne!(
            first.fingerprint,
            inspect(&with_extra, persona, &[], &TurnShape::default()).fingerprint,
            "多一条消息必须换指纹"
        );

        let edited = vec![
            message(Roles::System, persona),
            message(Roles::User, "在吗？"),
        ];
        assert_ne!(
            first.fingerprint,
            inspect(&edited, persona, &[], &TurnShape::default()).fingerprint,
            "改一个字必须换指纹"
        );

        let role_flipped = vec![message(Roles::User, persona), message(Roles::User, "在吗")];
        assert_ne!(
            first.fingerprint,
            inspect(&role_flipped, persona, &[], &TurnShape::default()).fingerprint,
            "同一段文字换个角色是另一份请求"
        );
    }

    /// 形状计数与人格在场判定。
    #[test]
    fn shape_counts_roles_and_spots_the_persona() {
        let persona = "你叫芸汐。";
        let messages = vec![
            message(Roles::System, persona),
            message(Roles::System, "工具说明"),
            message(Roles::User, "在吗"),
            message(Roles::Data, "外部资料"),
            message(Roles::Assistant, "在的"),
        ];
        let audit = inspect(&messages, persona, &[], &TurnShape::default());
        assert_eq!(audit.message_count, 5);
        assert_eq!(audit.system_count, 2);
        assert_eq!(audit.user_count, 1);
        assert_eq!(audit.data_count, 1);
        assert_eq!(audit.assistant_count, 1);
        assert!(audit.persona_present);
        assert_eq!(audit.persona_bytes as usize, persona.len());
        assert_eq!(
            audit.total_bytes as usize,
            messages.iter().map(|m| m.content.len()).sum::<usize>()
        );

        // 人格不在场时如实记 false——这一格正是"提示词退役"要看的那个数。
        let without = vec![message(Roles::User, "在吗")];
        let audit = inspect(&without, persona, &[], &TurnShape::default());
        assert!(!audit.persona_present);
        assert_eq!(
            audit.persona_bytes as usize,
            persona.len(),
            "字节数记的是配置值"
        );
    }

    /// **落库 → 读回 → 保留期清理，整条路走一遍。**
    ///
    /// 指纹是"零提示词"验收的取证基础，所以它必须真的进得了库、读得回来、
    /// 且按天老去——只在内存里算得对，等于没取证。
    #[test]
    #[ignore = "requires PostgreSQL via DATABASE_URL"]
    fn wire_audit_rows_round_trip_and_age_out() {
        use super::{append, initialize_schema, inspect, prune};
        use chrono::{Duration, Utc};
        use sqlx_core::query::query;
        use sqlx_core::row::Row;
        use sqlx_postgres::PgPoolOptions;

        kovi::tokio::runtime::Runtime::new()
            .expect("应创建测试运行时")
            .block_on(async {
                let database_url = std::env::var("DATABASE_URL").expect("requires DATABASE_URL");
                let pool = PgPoolOptions::new()
                    .max_connections(2)
                    .connect(&database_url)
                    .await
                    .expect("should connect to PostgreSQL");
                initialize_schema(&pool).await.expect("should initialize");

                let persona = "你叫芸汐。";
                // 三条 system：人格（走自己的字段）、一条登记过的、一条没登记的。
                // 三列新字段（标签 / 未识别条数 / 未识别字节）都必须真的进得了库。
                let registered = "登记过的指令";
                let unregistered = "一段没人登记的系统指令";
                let catalogue: &[(&'static str, &'static str)] = &[("marker", registered)];
                let purpose = format!("test-{}", uuid::Uuid::new_v4().simple());
                let event_id = Uuid::new_v4();
                let messages = vec![
                    message(Roles::System, persona),
                    message(Roles::System, registered),
                    message(Roles::System, unregistered),
                    message(Roles::User, "在吗"),
                ];
                let audit = inspect(&messages, persona, catalogue, &TurnShape::default());
                assert_eq!(audit.known_instructions, vec!["marker".to_owned()]);
                assert_eq!(audit.unknown_system_count, 1, "只有那条没登记的算未知");
                assert_eq!(
                    audit.unknown_system_bytes as usize,
                    unregistered.len(),
                    "未识别字节要按字节算，不是按字数"
                );
                let now = Utc::now();
                assert_eq!(
                    append(&pool, now, &purpose, &audit, Some(event_id))
                        .await
                        .expect("append"),
                    1
                );

                let row = query(
                    "SELECT fingerprint, message_count, system_count, user_count, \
                     persona_present, persona_bytes, known_instructions, \
                     unknown_system_count, unknown_system_bytes, event_id, \
                     tools_offered, tool_calls \
                     FROM yunxi_wire_audits WHERE purpose = $1",
                )
                .bind(purpose.clone())
                .fetch_one(&pool)
                .await
                .expect("should read the audit row");
                // **那个键真的进库了**：回放账与这张表靠它 join，
                // "这一轮到底调没调模型"要按它去查。
                assert_eq!(row.get::<Option<Uuid>, _>("event_id"), Some(event_id));
                assert_eq!(row.get::<String, _>("fingerprint"), audit.fingerprint);
                assert_eq!(row.get::<i32, _>("message_count"), 4);
                assert_eq!(row.get::<i32, _>("system_count"), 3);
                assert_eq!(row.get::<i32, _>("user_count"), 1);
                assert!(row.get::<bool, _>("persona_present"), "人格在场要如实记");
                assert_eq!(row.get::<i32, _>("persona_bytes") as usize, persona.len());
                // 新增三列：TEXT[] 的绑定与读回最容易在类型上出错（INTEGER vs BIGINT、
                // 数组元素类型），所以这三条断言就是这一格的网。
                assert_eq!(
                    row.get::<Vec<String>, _>("known_instructions"),
                    audit.known_instructions,
                    "已识别标签要按数组原样读回"
                );
                assert_eq!(
                    row.get::<i32, _>("unknown_system_count") as u16,
                    audit.unknown_system_count
                );
                assert_eq!(
                    row.get::<i32, _>("unknown_system_bytes") as u32,
                    audit.unknown_system_bytes
                );
                assert_eq!(
                    row.get::<i32, _>("unknown_system_bytes") as usize,
                    unregistered.len(),
                    "未识别字节要如实落库"
                );

                // **第 4 步的另一半：引用可训练**。注入过哪几条记忆要留下**键**，
                // 否则"她的回复引用了记忆吗"在只有布尔的账本上量不出来。
                // 变异：把 `WHERE event_id = $1` 去掉 ⇒ 第 2 条断言红。
                assert!(
                    query("SELECT memory_ids FROM yunxi_wire_audits WHERE purpose = $1")
                        .bind(purpose.clone())
                        .fetch_one(&pool)
                        .await
                        .expect("读回注入键（起点）")
                        .get::<Vec<uuid::Uuid>, _>("memory_ids")
                        .is_empty(),
                    "起点：没回填过 ⇒ 空数组"
                );
                let injected = vec![Uuid::new_v4(), Uuid::new_v4()];
                assert_eq!(
                    super::record_injected_memories(&pool, event_id, &injected)
                        .await
                        .expect("回填注入过的记忆键"),
                    1,
                    "这一轮那一行要被更新"
                );
                assert_eq!(
                    query("SELECT memory_ids FROM yunxi_wire_audits WHERE purpose = $1")
                        .bind(purpose.clone())
                        .fetch_one(&pool)
                        .await
                        .expect("读回注入键")
                        .get::<Vec<uuid::Uuid>, _>("memory_ids"),
                    injected,
                    "注入过的记忆键要按顺序原样落库"
                );

                // **第 4 步的验收数要落库**（`主动回忆率`）：请求声明了哪些工具、
                // 响应真的调了哪些。写入发生在响应回来之后（`record_tool_usage` 回填），
                // 所以这里先断言"还没回填时是空数组"（= 没有读数，不是"没声明工具"），
                // 再回填、再读回来。
                //
                // 变异（两条都要跑）：
                // ① `record_tool_usage` 里把 `$2`/`$3` 绑反 ⇒ 第 2/3 条断言红；
                // ② `append` 里把这两列的默认值写成 `'{"none"}'` ⇒ 第 1 条断言红。
                assert!(
                    row.get::<Vec<String>, _>("tools_offered").is_empty(),
                    "还没回填时是空数组 = 这一格没有读数，不许写成『一个工具都没声明』"
                );
                assert_eq!(
                    super::record_tool_usage(
                        &pool,
                        event_id,
                        &["memory.search".to_owned(), "sticker.list".to_owned()],
                        &["sticker.list".to_owned()],
                    )
                    .await
                    .expect("回填工具用量"),
                    1,
                    "这一轮那一行要被更新"
                );
                let usage = query(
                    "SELECT tools_offered, tool_calls, memory_ids FROM yunxi_wire_audits WHERE purpose = $1",
                )
                .bind(purpose.clone())
                .fetch_one(&pool)
                .await
                .expect("读回工具用量");
                assert_eq!(
                    usage.get::<Vec<String>, _>("tools_offered"),
                    vec!["memory.search".to_owned(), "sticker.list".to_owned()],
                    "分母：声明了哪些工具，按顺序原样落库"
                );
                assert_eq!(
                    usage.get::<Vec<String>, _>("tool_calls"),
                    vec!["sticker.list".to_owned()],
                    "分子：真的调了哪些（这一轮没调记忆检索）"
                );
                assert_eq!(
                    super::record_tool_usage(&pool, Uuid::new_v4(), &[], &[])
                        .await
                        .expect("回填一个不存在的 event_id"),
                    0,
                    "没有那一行就老实返回 0，不许当成『这一轮没声明工具』"
                );

                // 保留期 0 = 不清理。
                assert_eq!(prune(&pool, now, 0).await.expect("noop"), 0);

                // 过期的行按保留期走掉，期内的留下。
                let stale = now - Duration::days(40);
                assert_eq!(
                    append(&pool, stale, &purpose, &audit, None)
                        .await
                        .expect("stale"),
                    1
                );
                assert!(prune(&pool, now, 30).await.expect("prune") >= 1);
                let remaining: i64 = sqlx_core::query_scalar::query_scalar(
                    "SELECT COUNT(*) FROM yunxi_wire_audits WHERE purpose = $1",
                )
                .bind(purpose.clone())
                .fetch_one(&pool)
                .await
                .expect("count");
                assert_eq!(remaining, 1, "保留期内那一行要留下");
            });
    }

    /// **识别是"包含"，不是"前缀"**：线上 system 消息是拼出来的。
    ///
    /// `core_plain_turn_instruction` 把正文契约、语音、唱歌、贴纸、状态候选接成一条，
    /// `with_chat_style` 又把口语化契约接在后面。前缀匹配只能认出排第一的那个，
    /// 其余几个再活跃也永远不上账——而**少报看起来正好像"已经退役"**。
    #[test]
    fn classify_reports_every_carrier_inside_a_composed_message() {
        let catalogue: &[(&'static str, &'static str)] =
            &[("alpha", "甲指令"), ("beta", "乙指令"), ("gamma", "丙指令")];
        // 真实形状：常量直接接常量，`with_chat_style` 会在中间插两个换行。
        let composed = "甲指令\n\n乙指令";
        let (labels, uncovered, unclaimed) = super::classify(composed, catalogue, &[]);
        assert_eq!(unclaimed, None, "全被认领时没有摘录可说");
        assert!(labels.contains(&"alpha"), "排第一的要在场");
        assert!(
            labels.contains(&"beta"),
            "被拼在后面的也要在场，否则审计会持续少报"
        );
        assert!(!labels.contains(&"gamma"), "没出现的不能凭空记上");
        assert_eq!(uncovered, 0, "拼接处那两个换行不算没人认领的正文");
    }

    /// **往已登记指令后面续一段没登记的正文，必须被算出来。**
    ///
    /// 若按"整条命中就算已知"，这段尾巴会被静默吞掉——而它恰恰是最该看见的东西
    /// （有人往提示词里加了新指令却忘了登记）。所以未识别字节按**区间并集**算。
    #[test]
    fn unregistered_prose_appended_to_a_known_instruction_is_not_masked() {
        let catalogue: &[(&'static str, &'static str)] = &[("alpha", "甲指令")];
        let tail = "这段没人登记";
        let composed = format!("甲指令{tail}");
        let (labels, uncovered, unclaimed) = super::classify(&composed, catalogue, &[]);
        assert_eq!(labels, vec!["alpha"]);
        assert_eq!(uncovered as usize, tail.len(), "只该算没人认领的那一段");
        assert_eq!(
            unclaimed,
            Some(tail),
            "摘录要指向**没人认领的那一段**，不是这条消息的开头"
        );
    }

    /// **摘录指向的是没人认领的那一段，不是消息开头。**
    ///
    /// 这条是线上真实踩过的：第一版摘录取"整条消息的开头"，于是报出来的是
    /// 一段**已经登记过**的指令开头——"未登记的是哪一段"反而更难答了。
    /// 所以夹具特意把未登记的那段放在**中间**（前面一段已登记、后面一段也登记过），
    /// 只有真的按区间并集找缺口才摘得对。
    #[test]
    fn the_excerpt_points_at_the_unclaimed_run_not_the_head_of_the_message() {
        let catalogue: &[(&'static str, &'static str)] =
            &[("alpha", "甲指令"), ("omega", "丁指令")];
        let orphan = "这段没人登记";
        let content = format!("甲指令{orphan}丁指令");
        let (labels, uncovered, unclaimed) = super::classify(&content, catalogue, &[]);
        assert_eq!(labels, vec!["alpha", "omega"]);
        assert_eq!(uncovered as usize, orphan.len());
        assert_eq!(
            unclaimed,
            Some(orphan),
            "缺口在中间时，摘录不能退回消息开头（{content}）"
        );
        // 缺口后面接着的是已登记正文时，摘录必须在那里停住。
        assert!(
            !unclaimed.expect("有缺口").contains("丁指令"),
            "摘录越过了缺口、把已登记正文也带上了"
        );
    }

    /// **审计落到库里的摘录也要指向缺口，不是消息开头。**
    ///
    /// 与上一条的区别：上一条测的是 `classify` 的返回值，这一条测的是 `inspect`
    /// **把哪个切片写进了 `unknown_system_sample`**。两者是两处代码：
    /// 只测前者的话，把 `inspect` 改回"取整条消息开头"（线上第一版就是这样）
    /// 照样全绿——实测这个变异第一次跑就是绿的，所以补了这一条。
    #[test]
    fn the_audit_excerpt_names_the_unclaimed_run_inside_a_longer_message() {
        let catalogue: &[(&'static str, &'static str)] = &[("greeting", "你好，我是芸汐。")];
        let orphan = "这段没人登记";
        let messages = vec![message(Roles::System, &format!("你好，我是芸汐。{orphan}"))];
        let audit = inspect(&messages, "你叫芸汐。", catalogue, &TurnShape::default());
        assert_eq!(audit.unknown_system_count, 1);
        assert_eq!(audit.unknown_system_bytes as usize, orphan.len());
        assert_eq!(
            audit.unknown_system_sample.as_deref(),
            Some(orphan),
            "摘录必须指向缺口；退化成消息开头就等于没指出是哪一段"
        );
    }

    /// **人格那条 system 不算未知，且未识别只按"真没人认领"记。**
    ///
    /// 人格有自己两个字段；若把它也算进未知，每次请求都会背一条假未知，
    /// 真正该盯的数（漏登记的指令）就被淹掉了。
    #[test]
    fn inspect_skips_the_persona_and_counts_only_uncovered_bytes() {
        let persona = "你叫芸汐。";
        // 线上 system 消息装的是**完整的指令常量**，数据走 `Roles::Data`。
        // 夹具用半截文本会凭空造出"未识别字节"，那等于把测试变成自证。
        let greeting = "你好，我是芸汐。";
        let rules = "规则如下：只答被问到的，不额外展开。";
        let catalogue: &[(&'static str, &'static str)] =
            &[("greeting", greeting), ("rules", rules)];
        let tail = "一段没人登记的系统指令";
        let messages = vec![
            message(Roles::System, persona), // 人格：不算未知
            message(Roles::System, greeting),
            message(Roles::System, rules),
            message(Roles::System, rules), // 同一条出现两次只记一次标签
            message(Roles::System, tail),  // 完全没登记
            message(Roles::User, "你好，我是用户"), // user 不参与识别
        ];
        let audit = inspect(&messages, persona, catalogue, &TurnShape::default());
        assert_eq!(
            audit.known_instructions,
            vec!["greeting".to_owned(), "rules".to_owned()],
            "命中的标签去重且有序"
        );
        assert_eq!(audit.unknown_system_count, 1, "只有真没人认领的那条算未知");
        assert_eq!(audit.unknown_system_bytes as usize, tail.len());
        // 光有"1 段 / 47 字节"排查不了任何事：必须看得出**是哪一段**。
        assert_eq!(
            audit.unknown_system_sample.as_deref(),
            Some(tail),
            "摘录要指向真没人认领的那条，不能是人格、也不能是登记过的"
        );
        assert!(
            !audit
                .unknown_system_sample
                .as_deref()
                .unwrap_or_default()
                .contains("你好，我是芸汐"),
            "摘录不能退化成这条消息的开头"
        );
        assert!(audit.persona_present, "人格在场要如实记");
        // 未识别的字节**不计入**已知标签；两个数一起看才说明问题。
        assert_eq!(audit.system_count, 5);
    }

    /// **摘录是有上限的，且不按字节切。**
    ///
    /// 两个理由各有一条断言：上限是"别把日志刷成一片正文"，
    /// 按字符是"别把中文字切成半个"——后者只会在中文上现形，
    /// 而线上那一段全是中文。
    #[test]
    fn the_sample_is_bounded_and_never_splits_a_character() {
        let limit = super::UNKNOWN_SAMPLE_CHARS;
        let long: String = "字".repeat(limit + 50);
        let sample = super::bounded_sample(&long);
        assert_eq!(
            sample.chars().count(),
            limit + 1,
            "超长只能留 {} 个字，末尾那个是省略号",
            limit
        );
        assert!(sample.ends_with('…'), "截断了就要看得出来被截断了");
        assert_eq!(
            sample.chars().take(limit).collect::<String>(),
            "字".repeat(limit),
            "留下的必须是开头那几个字"
        );

        let exact = "字".repeat(limit);
        assert_eq!(
            super::bounded_sample(&exact),
            exact,
            "刚好到上限不算被截断，不该多一个省略号"
        );

        // 换行会被压成空格：一段正文横在日志里就没法看了。
        assert_eq!(
            super::bounded_sample("第一行\n\n第二行\t第三行"),
            "第一行 第二行 第三行"
        );
    }

    /// 四个角色各有拼写（穷举 `match`：加一个角色会编译不过，而不是静默换掉历史指纹）。
    #[test]
    fn every_role_has_a_stable_label() {
        assert_eq!(super::role_label(&Roles::System), "system");
        assert_eq!(super::role_label(&Roles::User), "user");
        assert_eq!(super::role_label(&Roles::Data), "data");
        assert_eq!(super::role_label(&Roles::Assistant), "assistant");
        // 空消息序列也要给出一个确定的指纹，而不是 panic。
        let empty: WireAudit = inspect(&[], "x", &[], &TurnShape::default());
        assert_eq!(empty.message_count, 0);
        assert_eq!(empty.fingerprint.len(), 64, "SHA-256 十六进制是 64 个字符");
    }
}
