//! 「这一轮请求有多少是上一轮的**原样前缀**」——只增读数，不做任何判定。
//!
//! # 为什么要有它
//!
//! 上游按**前缀**打折（DeepSeek 的上下文缓存、llama.cpp 的 KV 前缀复用）：命中只认
//! "与上一次请求逐字节相同的那段开头"，中间变一个字，它**后面全部**按未命中计价。
//! 所以真正决定花多少钱的只有一件事：这一轮的请求从开头起有多少是上一轮的原样前缀。
//!
//! # 覆盖到哪、没覆盖到哪（别把它读成"所有模型调用"）
//!
//! 两个调用点：**宿主那条路的主回复**（`memory_query::params_model_with_tool_access`）
//! 与 **Core 的装配点**。合起来就是**会话轮**——群聊/私聊的可见回复、精确条数批次、
//! 定时任务投递，以及 Core 的回合（含工具轮：Core 走同一个装配点）。
//!
//! **旁路调用**（影子提问、探针那类每轮重新拼提示词的）用另一个键也记一份：它们的
//! 绝对量比会话轮大得多（线上实测：13 分钟里 9 次旁路、会话轮个位数），能不能吃到
//! 前缀直接决定账单。`wire_prompt_conversation_*` 只数会话轮，`wire_prompt_*` 两者
//! 都数——**相减就是旁路那一份**，所以两边的复用率都能算出来，而不会互相稀释。
//!
//! **仍然不在**里面的是视觉描述那条非流式路径（它自己拼一份多模态报文），
//! 以及别的内部调用；不假装覆盖。
//!
//! # 为什么按键传进来，而不是在这里认路
//!
//! 两个调用点各有各的会话 id：宿主那条路是群号 / QQ 号，Core 那条路是会话 UUID。
//! 本模块只负责记账（切块、比对、落指标），**"哪个键算同一个会话"由调用方决定**——
//! 那是各自的 id 空间，抄到这里只会多一份要维护的映射。
//!
//! # 只留指纹，不留正文
//!
//! 这张表要在内存里活到下一轮，而它装的东西是整份请求（含用户原话、记忆、档案）。
//! 读数只需要回答"两块是不是同一段字节"，**哈希就够了**：正文一个字都不进这张表，
//! 也就没有多一份要按人删的东西（与 `yunxi_wire_audits` 只存指纹与形状同一条纪律）。
//!
//! # 粒度
//!
//! 按 64 **字节**切块。**短于一块的请求算不出共同前缀**（比对是块对齐的：一份 9 字节
//! 的请求与它自己的加长版没有"整块相同"的部分，读数就是 0）——写夹具时要记得让内容
//! 明显长于一块，否则测到的是粒度而不是逻辑（线上请求 24–44 KB，不受影响）。上游按 64 **token** 一块，字节到 token 的换算随语言变
//! （中文约 3 字节/token，英文约 4），所以这里量到的是"可命中前缀"的**近似上界**，
//! 真正的账在 `llm_cached_tokens` 那一格。两者一起看：差得多，说明除了装配顺序，
//! 还有别的东西在断前缀（上游缓存过期、报文里 `messages` 之外的变化）。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, LazyLock, Mutex};

use super::message_actions::MessageDestination;
use super::utils::{BotMemory, Roles};
use crate::metrics;

/// 一块的字节数（见模块文档的"粒度"）。
const BLOCK_BYTES: usize = 64;
/// 一份请求最多切多少块（4096 × 64 B = 256 KB）。真实请求 24–44 KB，留了两倍余量。
///
/// 超了就**不记**（返回 `None`）：截断会把"可命中前缀"系统性低估，而一个偏低的读数
/// 会让人去修一个不存在的问题——宁可不报这一轮。
const MAX_BLOCKS: usize = 4096;
/// 记着"上一轮请求指纹"的**会话数**上限。被挤掉的会话下一轮当成"没有上一轮"而不记账，
/// 只会让读数偏保守，不会记错。
const CAPACITY: usize = 16;

/// 会话键：`(类别, 会话 id)`。
///
/// 类别只是为了让**不同的 id 空间不互相串味**：群号、QQ 号、Core 的会话 UUID 各占一类。
/// 键必须按**会话**分，不能按"哪条装配链路"分——上游那份缓存是每个会话一份，
/// 按链路分键会把交替出现的回合当成"首次见到"，把读数压低。
pub(crate) type PromptKey = (u8, u128);

/// 宿主那条路：`destination` 里的群号 / QQ 号就是会话 id。
pub(crate) fn key_for_destination(destination: MessageDestination) -> PromptKey {
    match destination {
        MessageDestination::Group(group_id) => (0, group_id as u128),
        MessageDestination::Private(user_id) => (1, user_id as u128),
    }
}

/// **不是会话轮**的那些调用的键：影子提问、旁路探针这类"每轮重新拼提示词"的调用。
///
/// 用一个常量键（类别 3、id 0）：它们的"上一轮"就是上一次同类调用——这正是要量的东西
/// （这类调用占总调用数的大头，而它们的提示词每轮重拼，能不能吃到前缀直接决定账单）。
pub(crate) const AUXILIARY_PROMPT_KEY: PromptKey = (3, 0);

/// Core 那条路：键是 Core 的会话 UUID（与宿主的群号是两套 id 空间，所以类别不同）。
///
/// 同一个群的两条路因此各记各的——**保守方向**：不会把两次不同装配的请求当成同一段
/// 前缀去比（那会读出假的复用率）。
pub(crate) fn key_for_core_conversation(conversation_id: uuid::Uuid) -> PromptKey {
    (2, conversation_id.as_u128())
}

/// `context` 字符串是不是"某个人 / 某个群的一次对话轮"。
///
/// 影子提问、工具清单查找、面板探针这些**不是**：它们的提示词每轮都是新拼的，混进
/// 同一个比值里会把"对话前缀复用"读低，而那正是这条读数要回答的事。判据只能看这个
/// 名字（调用点唯一拿得到的路由信息），取值与宿主/Core 从 `destination` 推出来的
/// 那几个同源。**新加的 context 名不在这里就落进"其它"**，那是保守方向（不会把辅助
/// 调用算成对话）；但哪天给会话轮换了名字，这里要跟着改。
pub(crate) fn is_conversation_turn(context: &str) -> bool {
    matches!(
        context,
        "group_chat"
            | "private_chat"
            | "group"
            | "private"
            | "group_chat_batch"
            | "private_chat_batch"
    )
}

/// FNV-1a：定长、无依赖、跨进程稳定。不用带随机种子的哈希——随机化会让"跨重启对比"
/// 变成不可能，而重启后第一条读数本来就该是"没有上一轮"，不靠哈希随机来保证。
fn block_fingerprint(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// 把一份请求切成块指纹：按消息顺序把 `role` + 正文拼起来再切块。
///
/// # 与报文的关系（单调，不是复刻）
///
/// 拼法与报文**同序同料**（同样的消息顺序、同样的 role 与正文），但**不是**逐字节
/// 复刻：报文每个消息是个 JSON 对象（`json!({"role": …, "content": …})`），而
/// `serde_json::Map` 默认按字母序落盘（`content` 在 `role` 前），这里的拼接顺序与它
/// 不同也无所谓——只要两份请求的 (role, 正文) 逐条相同，报文前缀就相同。**单调**才是
/// 要的性质：这里相同 ⇒ 那里也相同。
///
/// 反过来不成立的地方（读数因此是**偏高的上界**，不是精确值）：带图回合的报文会在
/// 同一条消息里塞进图片分片（`content` 从字符串变成 parts 数组），而这里只看文本，
/// 于是"图片换了但文字没变"在读数里看不出来。真正算账的是 `llm_cached_tokens`。
fn prompt_fingerprints(messages: &[BotMemory]) -> Option<Arc<[u64]>> {
    let mut buffer: Vec<u8> = Vec::new();
    for message in messages {
        let role = match message.role {
            Roles::System => "system",
            Roles::User => "user",
            Roles::Data => "data",
            Roles::Assistant => "assistant",
        };
        buffer.extend_from_slice(role.as_bytes());
        buffer.push(0);
        buffer.extend_from_slice(message.content.as_bytes());
        buffer.push(0);
    }
    let blocks: Vec<u64> = buffer.chunks(BLOCK_BYTES).map(block_fingerprint).collect();
    (blocks.len() <= MAX_BLOCKS).then(|| blocks.into())
}

/// 一段消息切出来有多少块——**与 [`record_prompt_prefix`] 同一把尺子**（同样的拼接、
/// 同样的 64 字节切块），所以"头/原文/尾段各占多少块"可以直接与"复用了多少块"相减对照。
///
/// 为什么要有它：只量"复用了 99 块 / 总共 664 块"回答不了"15% 是不是这个 prompt 形状的
/// 上限"——得先把这份提示词按**装配的三段**拆开（稳定头 / 用户原文 / 逐轮尾段），
/// 才知道没吃到的那部分是"本该能吃到但断了"还是"本来就每轮都新"。
pub(crate) fn block_count(messages: &[BotMemory]) -> Option<u64> {
    prompt_fingerprints(messages).map(|blocks| blocks.len() as u64)
}

/// 两份指纹从开头起有多少块逐块相同——就是"上一轮那段前缀还在"的长度。
fn common_prefix_blocks(previous: &[u64], current: &[u64]) -> usize {
    previous
        .iter()
        .zip(current.iter())
        .take_while(|(previous, current)| previous == current)
        .count()
}

/// `会话 → 上一轮那份请求的分块指纹`。
///
/// 值不是 `Copy`（是一段块哈希），所以不复用 `core_model` 里那个 `BoundedCache`
/// ——那个类型要求 `V: Copy`，为它放宽约束会波及一串调用点。
#[derive(Debug, Default)]
struct PromptBlockCache {
    entries: HashMap<PromptKey, Arc<[u64]>>,
    order: VecDeque<PromptKey>,
    capacity: usize,
}

impl PromptBlockCache {
    fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::with_capacity(capacity),
            order: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    /// 记下这一轮的指纹，返回**同一个会话**上一轮的那份（没有就是 `None`）。
    ///
    /// 注意返回的是**这个键**的旧值，不是"被挤掉的那个"——`BoundedCache::insert`
    /// 的语义正好相反（它在容量满且键是新的时返回被挤掉的他人值）。照抄那个语义，
    /// 读数就会拿**另一个会话**的指纹去比，比出来是一堆巧合，而且看起来完全正常。
    fn remember(&mut self, key: PromptKey, blocks: Arc<[u64]>) -> Option<Arc<[u64]>> {
        let previous = self.entries.insert(key, blocks);
        if previous.is_none() {
            self.order.push_back(key);
            while self.entries.len() > self.capacity {
                let Some(oldest) = self.order.pop_front() else {
                    break;
                };
                self.entries.remove(&oldest);
            }
        }
        previous
    }
}

static CACHE: LazyLock<Mutex<PromptBlockCache>> =
    LazyLock::new(|| Mutex::new(PromptBlockCache::new(CAPACITY)));

/// 记读数：**全体**、**其中属于对话轮的**，以及**冷启动那部分**。
///
/// # 三组数怎么读
///
/// 每一轮都记 `total`，也记 `reused`；**没有上一轮可比的那一轮**（新会话 / 刚重启 /
/// 会话被挤出缓存）`reused = 0`，并把这轮的块数额外记进 `cold`。于是两种口径都能算：
///
/// | 想知道 | 算法 |
/// |---|---|
/// | **真实复用率**（含冷启动，也就是账单上真实发生的） | `reused / total` |
/// | **装配质量**（只算有上一轮可比的回合） | `reused / (total - cold)` |
///
/// # 为什么冷启动要记出来，而不是干脆不记
///
/// 第一版是"没有上一轮就返回、什么都不记"。那样读数**只在同一个会话连着说第二次
/// 时才出现**——线上流量稀疏时（今天下午三小时没人说话）它就一直是一排 0，而 0 既
/// 可能是"没数据"也可能是"真的一点没复用"，两种意思混在一起。把冷启动**显式记出来**
/// 之后：第一次调用就有数（`total` 有值、`cold == total`），一眼能分清"没数据"与
/// "没复用"。
///
/// 超上限的请求仍然不记（见 `MAX_BLOCKS`）：截断会把前缀系统性低估，宁可不报。
pub(crate) fn record_prompt_prefix(
    key: PromptKey,
    messages: &[BotMemory],
    conversation_turn: bool,
) {
    let Some(current) = prompt_fingerprints(messages) else {
        return;
    };
    let total = current.len() as u64;
    let previous = {
        let Ok(mut cache) = CACHE.lock() else {
            return;
        };
        cache.remember(key, Arc::clone(&current))
    };
    let reused = previous.as_ref().map_or(0, |previous| {
        common_prefix_blocks(previous, &current) as u64
    });
    metrics::record_named("wire_prompt_blocks_total", total);
    metrics::record_named("wire_prompt_prefix_blocks_reused", reused);
    // **轮数也要记**：只记块数的和，`reused / total` 只是"按块加权"的比值，而"平均每轮
    // 复用多少块、提示词多大"要拿轮数去除。少了它就只能靠估——本机排查时就因为把
    // `reused` 除以猜的轮数，得出过"断点在 1.4 KB"这种站不住的结论。
    metrics::record_named(
        if previous.is_none() {
            "wire_prompt_cold_turns"
        } else {
            "wire_prompt_comparable_turns"
        },
        1,
    );
    if previous.is_none() {
        metrics::record_named("wire_prompt_cold_blocks_total", total);
    }
    if conversation_turn {
        metrics::record_named("wire_prompt_conversation_blocks_total", total);
        metrics::record_named("wire_prompt_conversation_prefix_blocks_reused", reused);
        metrics::record_named(
            if previous.is_none() {
                "wire_prompt_conversation_cold_turns"
            } else {
                "wire_prompt_conversation_comparable_turns"
            },
            1,
        );
        if previous.is_none() {
            metrics::record_named("wire_prompt_conversation_cold_blocks_total", total);
        } else {
            // **分布**：只算有上一轮可比的回合。
            //
            // 为什么不能只看聚合比值：19% 既可能是"大多数回合保住了前缀、少数整段重来"，
            // 也可能是"几乎每个回合都从开头就断"——两者的修法完全不同（前者只要处理
            // 重锚/压缩那几个时刻，后者说明有块排在历史**之前**且每轮都在变）。
            metrics::record_named(reuse_bucket(reused, total), 1);
            // **断点在哪**：复用"到第几块为止"就断。这一格才是能定位问题的读数——
            // 复用比例低有两种可能，而它们的断点完全不同：断在开头（系统提示那一段就
            // 不一样了 ⇒ 有块排在它前面或在它内部逐轮变）与断在中段（前面的块一样，
            // 到历史某处才开始变 ⇒ 裁剪/压缩那类"队首动了"的事件）。
            metrics::record_named(break_bucket(reused), 1);
        }
    }
}

/// 断点落在哪一档（按"复用了几块"分）。
///
/// 分档口径来自本机实测的形状，不是拍的：宿主群聊的系统提示约占十几到一百多块
/// （`group_system_prompt()` = 配置 + 两个常量），所以
/// `_zero`（第 0 块就不同）说明**开头**就不一样了；
/// `_head`（前 16 块内断）多半还是提示词开头那一段；
/// `_mid` 与 `_deep` 则是"前面一样、后面某个事件（裁剪/压缩）把队首挪了"。
fn break_bucket(reused: u64) -> &'static str {
    match reused {
        0 => "wire_prompt_break_at_zero",
        1..=15 => "wire_prompt_break_in_head",
        16..=127 => "wire_prompt_break_in_middle",
        _ => "wire_prompt_break_deep",
    }
}

/// 这一轮的可复用比例落在哪一档：**一格没有 / 部分 / 基本整段**。
///
/// 分档的门限取"九成"：整段保住时 `reused` 与 `total` 只差"这一轮新增的那点"，
/// 而真实请求里新增部分（新用户消息 + 尾段）通常在一成上下；低于九成说明**中间**
/// 也断了，那是另一类问题（不是"每轮新增"能解释的）。
fn reuse_bucket(reused: u64, total: u64) -> &'static str {
    if reused == 0 {
        "wire_prompt_reuse_none"
    } else if reused * 10 >= total * 9 {
        "wire_prompt_reuse_full"
    } else {
        "wire_prompt_reuse_partial"
    }
}

/// **测试用的串行锁**：指标缓冲是进程级共享的，而这些用例断言的是"我这次调用让计数
/// 恰好涨了多少"。并行跑时别的用例（含别的模块里那条端到端生产者用例）会往同一个键上
/// 记，导致"恰好"不成立——本轮就因此红过一次。凡是碰这些计数的用例都先拿这把锁。
#[cfg(test)]
pub(crate) static COUNTER_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    fn counter_guard() -> std::sync::MutexGuard<'static, ()> {
        COUNTER_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn message(content: &str) -> BotMemory {
        BotMemory {
            role: Roles::System,
            content: content.to_owned(),
        }
    }

    /// 判据只有一句话：**从开头起逐块比到第一个不同的块为止**。两件容易写错的事
    /// 分别钉住：① 顺序算数（同样的块换个位置就不算前缀）；② 不许越界（上一轮更短时，
    /// 前缀最多等于它那么长）。"包含在别处就算命中"那种写法会在这两条上红——而它量到的
    /// 其实是"有多少块出现过"，不是前缀，正是这条读数最怕的错。
    #[test]
    fn common_prefix_blocks_counts_only_the_identical_leading_blocks() {
        assert_eq!(common_prefix_blocks(&[1, 2, 3], &[1, 2, 3]), 3);
        assert_eq!(common_prefix_blocks(&[1, 2, 3], &[1, 2, 9]), 2);
        // 顺序算数：同样的块换了位置，前缀就是 0。
        assert_eq!(common_prefix_blocks(&[1, 2], &[2, 1]), 0);
        // 不越界：上一轮只有两块时，前缀最多两块（"出现过就算"那种写法会给 4）。
        assert_eq!(common_prefix_blocks(&[1, 2], &[1, 2, 1, 2]), 2);
        assert_eq!(common_prefix_blocks(&[7], &[1, 2, 3]), 0);
        assert_eq!(common_prefix_blocks(&[], &[1, 2]), 0);
    }

    /// 切块粒度是**定长 64 字节**，而每条消息前面还会拼上 `role` 与一个分隔字节
    /// ——所以块边界与"消息边界"不对齐是正常的。这条把粒度本身钉住（换个块大小，
    /// 下面这些数就对不上）。
    #[test]
    fn prompt_fingerprints_split_the_request_into_fixed_size_blocks() {
        // "system" + 分隔字节 = 7 字节；正文 + 结尾分隔字节 = 正文 + 1。
        let blocks = |content_len: usize| {
            prompt_fingerprints(&[message(&"x".repeat(content_len))])
                .expect("blocks")
                .len()
        };
        assert_eq!(blocks(56), 1, "刚好一块");
        assert_eq!(blocks(57), 2, "多一个字节就要开新块");
        assert_eq!(blocks(120), 2, "缓冲刚好 128 字节 = 两块");
        assert_eq!(blocks(121), 3, "多一个字节就要开第三块");

        // 逐块哈希必须**只看内容**：同一个块出现在两份请求里就是同一个值。
        let one = prompt_fingerprints(&[message(&"y".repeat(64))]).expect("blocks");
        let two = prompt_fingerprints(&[message(&"y".repeat(64))]).expect("blocks");
        assert_eq!(one, two);
    }

    /// 这张表的语义：`remember` 返回的是**同一个会话**上一轮的指纹，不是被挤掉的那个。
    ///
    /// 为什么值得单独钉：`core_model` 里那个 `BoundedCache` 的 `insert` 在容量满且键是
    /// 新的时会返回**被挤掉的别人家的值**。照抄那个语义到这里，读数就会拿**另一个
    /// 会话**的指纹去比——比出来的"共同前缀"是一堆巧合，而且**看起来完全正常**。
    #[test]
    fn prompt_block_cache_only_returns_the_same_conversations_previous_blocks() {
        let blocks = |value: u64| Arc::from(vec![value].into_boxed_slice());
        let first = (0u8, 1u128);
        let second = (0u8, 2u128);
        let third = (1u8, 3u128);

        let mut cache = PromptBlockCache::new(2);
        assert!(cache.remember(first, blocks(1)).is_none(), "首次见到");
        assert_eq!(cache.remember(first, blocks(2)), Some(blocks(1)));
        assert!(
            cache.remember(second, blocks(9)).is_none(),
            "另一个会话不串味"
        );
        assert_eq!(cache.remember(first, blocks(3)), Some(blocks(2)));

        // **容量满时插入新会话**：返回的必须是 `None`，不是被挤掉的 `first`。
        assert!(
            cache.remember(third, blocks(7)).is_none(),
            "挤掉别人家的值不能当成\"这个会话的上一轮\""
        );
        assert!(
            cache.remember(first, blocks(4)).is_none(),
            "被挤掉的回来算首次"
        );
    }

    /// 键按会话分：同一个群的宿主路（群号）与 Core 路（会话 UUID）各记各的——
    /// 保守方向，不会把两次不同装配的请求当成同一段前缀去比。
    #[test]
    fn keys_separate_the_id_spaces() {
        let group = key_for_destination(MessageDestination::Group(777));
        let private = key_for_destination(MessageDestination::Private(777));
        let core = key_for_core_conversation(uuid::Uuid::from_u128(777));
        assert_ne!(group, private, "群号与 QQ 号撞上也不共用");
        assert_ne!(group, core, "两套 id 空间不共用");
        assert_eq!(
            key_for_destination(MessageDestination::Group(777)),
            key_for_destination(MessageDestination::Group(777)),
            "同一个群稳定映射到同一个键"
        );
    }

    /// **冷启动要显式记出来**，不能"没有上一轮就什么都不记"。
    ///
    /// 第一版就是那样，于是在稀疏流量下（没人连着说第二次）读数一直是一排 0，
    /// 而 0 既可能是"没数据"也可能是"真的一点没复用"——两种意思混在一起。现在
    /// 第一次调用就有数：`total` 有值、`reused = 0`、`cold = total`。
    ///
    /// 用**随机键**跑，和其他用例（以及真实流量）互不干扰：缓存是进程级的。
    #[test]
    fn a_cold_turn_is_recorded_as_cold_instead_of_being_silent() {
        let _guard = counter_guard();
        let key = (9u8, uuid::Uuid::new_v4().as_u128());
        let total_before = metrics::recorded_today_named("wire_prompt_blocks_total");
        let cold_before = metrics::recorded_today_named("wire_prompt_cold_blocks_total");
        let reused_before = metrics::recorded_today_named("wire_prompt_prefix_blocks_reused");

        // 第一次：没有上一轮 ⇒ 全算冷启动。
        let first = vec![message(&"x".repeat(200))];
        record_prompt_prefix(key, &first, true);
        let cold_after = metrics::recorded_today_named("wire_prompt_cold_blocks_total");
        let total_after = metrics::recorded_today_named("wire_prompt_blocks_total");
        assert!(
            total_after > total_before,
            "总块数必须记下来（否则分不清\"没数据\"）"
        );
        assert_eq!(
            cold_after - cold_before,
            total_after - total_before,
            "第一次调用整份都算冷启动"
        );
        assert_eq!(
            metrics::recorded_today_named("wire_prompt_prefix_blocks_reused") - reused_before,
            0,
            "冷启动没有可复用的前缀"
        );

        // 第二次（同一会话、内容更长）：有上一轮可比 ⇒ 不再是冷启动，且前缀有复用。
        let mut second = first.clone();
        second.push(message("又一句"));
        let cold_before = metrics::recorded_today_named("wire_prompt_cold_blocks_total");
        record_prompt_prefix(key, &second, true);
        assert_eq!(
            metrics::recorded_today_named("wire_prompt_cold_blocks_total"),
            cold_before,
            "有上一轮时不能再记冷启动"
        );
        assert!(
            metrics::recorded_today_named("wire_prompt_prefix_blocks_reused") > reused_before,
            "同一会话的第二轮必须有可复用的前缀"
        );
    }

    /// 分布三档的边界：**全断 / 部分 / 基本整段**。
    ///
    /// 门限是九成：整段保住时复用的就是"上一次整份"，少掉的只是这一轮新增的那点
    /// （新用户消息 + 尾段），真实请求里那点通常在一成上下。低于九成说明**中间**
    /// 也断了——那是另一类问题（不是"每轮新增"能解释的）。
    #[test]
    fn reuse_buckets_split_all_partial_and_mostly_whole() {
        assert_eq!(reuse_bucket(0, 100), "wire_prompt_reuse_none");
        assert_eq!(reuse_bucket(1, 100), "wire_prompt_reuse_partial");
        assert_eq!(reuse_bucket(89, 100), "wire_prompt_reuse_partial");
        assert_eq!(reuse_bucket(90, 100), "wire_prompt_reuse_full");
        assert_eq!(reuse_bucket(100, 100), "wire_prompt_reuse_full");
        // 边界按比例算，不按绝对值：小块请求也要落在对的档上。
        assert_eq!(reuse_bucket(9, 10), "wire_prompt_reuse_full");
        assert_eq!(reuse_bucket(8, 10), "wire_prompt_reuse_partial");
    }

    /// 断点分档的边界（见 `break_bucket`）：第 0 块就断 / 开头 / 中段 / 深处。
    #[test]
    fn break_buckets_localize_where_the_prefix_stops_matching() {
        assert_eq!(break_bucket(0), "wire_prompt_break_at_zero");
        assert_eq!(break_bucket(1), "wire_prompt_break_in_head");
        assert_eq!(break_bucket(15), "wire_prompt_break_in_head");
        assert_eq!(break_bucket(16), "wire_prompt_break_in_middle");
        assert_eq!(break_bucket(127), "wire_prompt_break_in_middle");
        assert_eq!(break_bucket(128), "wire_prompt_break_deep");
    }

    /// **旁路调用的键与"会不会被算进会话轮"是两件事**。
    ///
    /// 键是常量（类别 3）：它的"上一轮"就是上一次同类调用。而 `conversation_turn`
    /// 传 `false` ⇒ 它只进聚合那两对计数，不污染 `..._conversation_*`——两边的复用率
    /// 因此都能算出来（相减即旁路那一份），不会互相稀释。
    #[test]
    fn auxiliary_calls_have_their_own_key_and_do_not_pollute_the_conversation_reading() {
        let _guard = counter_guard();
        assert_eq!(AUXILIARY_PROMPT_KEY, (3, 0));
        // 与两条会话路的键都不同（id 空间不同，不会串味）。
        assert_ne!(
            AUXILIARY_PROMPT_KEY,
            key_for_core_conversation(uuid::Uuid::nil())
        );
        assert_ne!(
            AUXILIARY_PROMPT_KEY,
            key_for_destination(MessageDestination::Group(0))
        );
        assert!(
            !is_conversation_turn("decision_shadow"),
            "影子提问不是会话轮——它会进聚合计数，但不进会话轮那一对"
        );

        let key = (3u8, uuid::Uuid::new_v4().as_u128());
        let conversation_before =
            metrics::recorded_today_named("wire_prompt_conversation_blocks_total");
        let message = vec![message(&"x".repeat(200))];
        record_prompt_prefix(key, &message, false);
        assert_eq!(
            metrics::recorded_today_named("wire_prompt_conversation_blocks_total"),
            conversation_before,
            "旁路调用不许记进会话轮那一对"
        );
    }

    /// **轮数要记**：`reused / total` 是按块加权的比值，而"平均每轮复用多少"要拿轮数
    /// 去除。少了轮数就只能靠估——本机排查时就因为拿 `reused` 除以猜的轮数，得出过
    /// "断点在 1.4 KB"这种站不住的结论。
    #[test]
    fn turn_counts_are_recorded_for_both_cold_and_comparable() {
        let _guard = counter_guard();
        let key = (9u8, uuid::Uuid::new_v4().as_u128());
        let comparable_before = metrics::recorded_today_named("wire_prompt_comparable_turns");
        let cold_before = metrics::recorded_today_named("wire_prompt_cold_turns");
        let message = vec![message(&"x".repeat(200))];
        record_prompt_prefix(key, &message, false);
        assert_eq!(
            metrics::recorded_today_named("wire_prompt_cold_turns"),
            cold_before + 1,
            "第一轮记冷启动轮数"
        );
        record_prompt_prefix(key, &message, false);
        assert_eq!(
            metrics::recorded_today_named("wire_prompt_comparable_turns"),
            comparable_before + 1,
            "第二轮记可比轮数"
        );
        assert_eq!(
            metrics::recorded_today_named("wire_prompt_cold_turns"),
            cold_before + 1,
            "第二轮不许再记冷启动"
        );
    }

    /// `block_count` 必须与记账那把尺子一致：同样拼接、同样 64 字节切块。
    #[test]
    fn block_count_uses_the_same_ruler_as_the_readout() {
        assert_eq!(block_count(&[]), Some(0));
        // "system" + 分隔字节 = 7；正文 56 字节 ⇒ 64 ⇒ 1 块。
        assert_eq!(block_count(&[message(&"x".repeat(56))]), Some(1));
        assert_eq!(block_count(&[message(&"x".repeat(57))]), Some(2));
        // 与指纹长度同源：`prompt_fingerprints` 的块数就是它。
        let messages = vec![message(&"x".repeat(200)), message("y")];
        assert_eq!(
            block_count(&messages),
            prompt_fingerprints(&messages).map(|blocks| blocks.len() as u64)
        );
    }

    /// 会话轮的判据：宿主与 Core 那几个名字算，影子提问 / 探针不算。
    #[test]
    fn only_conversation_turns_count_towards_the_conversation_reading() {
        for name in ["group_chat", "private_chat", "group", "private"] {
            assert!(is_conversation_turn(name), "{name} 是会话轮");
        }
        for name in ["yunxi_core_tool", "tool_spec_lookup", "tool_prompt_test"] {
            assert!(!is_conversation_turn(name), "{name} 不是会话轮");
        }
    }
}
