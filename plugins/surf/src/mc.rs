// SPDX-License-Identifier: GPL-3.0-only
//! 宿主的 Minecraft 具身后端（Node + mineflayer sidecar）。
//!
//! surf 只定义契约：HTTP、token、超时都在宿主
//! （`plugins/model/src/host/mc.rs`）。和 `search` 一样，宿主启动时
//! [`install`] 一次；没装时工具返回可读错误，而不是假装做过。
//!
//! 权限分两层：
//! - [`MC_STATUS_TOOL`] 只读，任何允许会话都能问「她在哪、几个人在线」；
//! - 其余工具会改变游戏世界或在游戏里说话，只允许主人私聊
//!   （`Host::owner_private`），见 `tools::mc_tool`。

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use serde_json::Value;

/// 只读：位置、血量、背包、在线玩家、附近实体。
pub const MC_STATUS_TOOL: &str = "mc_bot_status";
/// 让她在游戏里说一句话。
pub const MC_CHAT_TOOL: &str = "mc_bot_chat";
/// 走到指定坐标。
pub const MC_GOTO_TOOL: &str = "mc_bot_goto";
/// 跟随一名玩家。
pub const MC_FOLLOW_TOOL: &str = "mc_bot_follow";
/// 采集指定方块。
pub const MC_MINE_TOOL: &str = "mc_bot_mine";
/// 停止当前动作（清空寻路与控制状态）。
pub const MC_STOP_TOOL: &str = "mc_bot_stop";
/// 下长期目标（写进自主执行器）。
pub const MC_GOAL_TOOL: &str = "mc_bot_goal";
/// 合成物品（需要材料；3×3 配方还要附近有工作台）。
pub const MC_CRAFT_TOOL: &str = "mc_bot_craft";
/// 熔炼（需要附近有熔炉与燃料）。
pub const MC_SMELT_TOOL: &str = "mc_bot_smelt";
/// 在指定坐标放一块方块。
pub const MC_PLACE_TOOL: &str = "mc_bot_place";
/// 挖掉指定坐标的那一块（不区分是谁放的）。
pub const MC_DIG_TOOL: &str = "mc_bot_dig";
/// 挖一条通道走到目标点（会刨开挡路的方块）。
pub const MC_TUNNEL_TOOL: &str = "mc_bot_tunnel";
/// 开箱子/木桶：列清单、取、存。
pub const MC_CONTAINER_TOOL: &str = "mc_bot_container";
/// 把背包里的东西丢给某个玩家。
pub const MC_GIVE_TOOL: &str = "mc_bot_give";
/// 找张床睡下。
pub const MC_SLEEP_TOOL: &str = "mc_bot_sleep";
/// 起床。
pub const MC_WAKE_TOOL: &str = "mc_bot_wake";
/// 钓鱼（要钓竿与水）。
pub const MC_FISH_TOOL: &str = "mc_bot_fish";
/// 骑上附近的船/马/矿车。
pub const MC_MOUNT_TOOL: &str = "mc_bot_mount";
/// 下坐骑。
pub const MC_DISMOUNT_TOOL: &str = "mc_bot_dismount";
/// 种地（需要锄头与种子）。
pub const MC_PLANT_TOOL: &str = "mc_bot_plant";
/// 垫方块往上爬。
pub const MC_PILLAR_TOOL: &str = "mc_bot_pillar";
/// 往前铺桥。
pub const MC_BRIDGE_TOOL: &str = "mc_bot_bridge";
/// 攻击指定目标（含玩家）。
pub const MC_ATTACK_TOOL: &str = "mc_bot_attack";
/// 拍一张她身边的俯视图并发到当前会话（主人问「你在干嘛」时用）。
pub const MC_SCREENSHOT_TOOL: &str = "mc_bot_screenshot";
/// 传送：服务器侧给她 `minecraft.command.tp` 权限，这里走 /tp 命令。
pub const MC_TP_TOOL: &str = "mc_bot_tp";
/// 多步计划：把「造个房子」拆成 3–6 步交给执行器逐步推进。
pub const MC_PLAN_TOOL: &str = "mc_bot_plan";

pub const MC_TOOLS: &[&str] = &[
    MC_STATUS_TOOL,
    MC_CHAT_TOOL,
    MC_GOTO_TOOL,
    MC_FOLLOW_TOOL,
    MC_MINE_TOOL,
    MC_STOP_TOOL,
    MC_GOAL_TOOL,
    MC_CRAFT_TOOL,
    MC_SMELT_TOOL,
    MC_PLACE_TOOL,
    MC_DIG_TOOL,
    MC_TUNNEL_TOOL,
    MC_CONTAINER_TOOL,
    MC_GIVE_TOOL,
    MC_SLEEP_TOOL,
    MC_WAKE_TOOL,
    MC_FISH_TOOL,
    MC_MOUNT_TOOL,
    MC_DISMOUNT_TOOL,
    MC_PLANT_TOOL,
    MC_PILLAR_TOOL,
    MC_BRIDGE_TOOL,
    MC_ATTACK_TOOL,
    MC_SCREENSHOT_TOOL,
    MC_TP_TOOL,
    MC_PLAN_TOOL,
];

/// 会改变游戏世界（或在游戏里说话）的工具。
///
/// `mc_bot_stop` 也在这里：它本身无害，但和移动类工具成对使用，
/// 放进只读面会让模型在群聊里误停她的动作。
/// tick 回合可用的动作。`mc_bot_status` / `mc_bot_screenshot` / `mc_bot_tp` 刻意不在
/// 这里：状态查询、发图、传送都是"主人当面要"的能力，不该由自主循环自己发起
/// （传送尤其——自主回合里她要是能 tp，就等于能跳过走路这件事）。
pub const MC_WRITE_TOOLS: &[&str] = &[
    MC_CHAT_TOOL,
    MC_GOTO_TOOL,
    MC_FOLLOW_TOOL,
    MC_MINE_TOOL,
    MC_STOP_TOOL,
    MC_GOAL_TOOL,
    MC_CRAFT_TOOL,
    MC_SMELT_TOOL,
    MC_PLACE_TOOL,
    MC_DIG_TOOL,
    MC_TUNNEL_TOOL,
    MC_CONTAINER_TOOL,
    MC_GIVE_TOOL,
    MC_SLEEP_TOOL,
    MC_WAKE_TOOL,
    MC_FISH_TOOL,
    MC_MOUNT_TOOL,
    MC_DISMOUNT_TOOL,
    MC_PLANT_TOOL,
    MC_PILLAR_TOOL,
    MC_BRIDGE_TOOL,
    MC_ATTACK_TOOL,
    MC_PLAN_TOOL,
];

/// 工具名 → sidecar 的 action 名。`mc_bot_status` 不走 action。
pub fn action_of(name: &str) -> Option<&'static str> {
    match name {
        MC_CHAT_TOOL => Some("say"),
        MC_GOTO_TOOL => Some("goto"),
        MC_FOLLOW_TOOL => Some("follow"),
        MC_MINE_TOOL => Some("mine"),
        MC_STOP_TOOL => Some("stop"),
        MC_GOAL_TOOL => Some("goal"),
        MC_CRAFT_TOOL => Some("craft"),
        MC_SMELT_TOOL => Some("smelt"),
        MC_PLACE_TOOL => Some("place"),
        MC_DIG_TOOL => Some("dig"),
        MC_TUNNEL_TOOL => Some("tunnel"),
        MC_CONTAINER_TOOL => Some("container"),
        MC_GIVE_TOOL => Some("give"),
        MC_SLEEP_TOOL => Some("sleep"),
        MC_WAKE_TOOL => Some("wake"),
        MC_FISH_TOOL => Some("fish"),
        MC_MOUNT_TOOL => Some("mount"),
        MC_DISMOUNT_TOOL => Some("dismount"),
        MC_TP_TOOL => Some("teleport"),
        MC_PLAN_TOOL => Some("plan"),
        MC_PLANT_TOOL => Some("plant"),
        MC_PILLAR_TOOL => Some("pillar"),
        MC_BRIDGE_TOOL => Some("bridge"),
        MC_ATTACK_TOOL => Some("attack"),
        MC_SCREENSHOT_TOOL => Some("screenshot"),
        _ => None,
    }
}

/// 实体名（生物 id 或玩家名）：字母数字下划线，允许 `minecraft:` 前缀。
pub fn valid_entity_name(name: &str) -> bool {
    let name = name.trim();
    !name.is_empty()
        && name.chars().count() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':' || c == '.')
}

pub fn is_mc_tool(name: &str) -> bool {
    MC_TOOLS.contains(&name)
}

pub fn is_write_tool(name: &str) -> bool {
    MC_WRITE_TOOLS.contains(&name)
}

/// 进程内事件令牌：专给「游戏事件注入」用。
///
/// 会话 token 会在唤醒时轮换，注入侧来不及读到当前值；这个令牌在进程生命周期
/// 内不变，只在 `owner_private` 且 engine live 时被 `auth` 接受。
pub fn event_token() -> &'static str {
    static TOKEN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TOKEN.get_or_init(|| uuid::Uuid::new_v4().simple().to_string())
}

/// 游戏内聊天的字符上限（含空格）。超过就截断，不报错。
pub const MAX_CHAT_CHARS: usize = 200;
/// Minecraft 用户名上限是 16，这里留出余地给未来的 Bedrock 名字。
pub const MAX_PLAYER_NAME_CHARS: usize = 32;
pub const MAX_BLOCK_NAME_CHARS: usize = 64;
pub const MAX_MINE_COUNT: u32 = 64;
/// 长期目标的数量上限：一组 64，留出余量到 4 组。
pub const MAX_GOAL_COUNT: u32 = 256;
/// 目标备注的字符上限（写进状态、回给模型时会截断）。
pub const MAX_GOAL_NOTE_CHARS: usize = 120;
/// 原版世界边界。
pub const MAX_COORD: f64 = 30_000_000.0;

/// 清洗游戏内聊天：去掉 `§` 颜色码（连同它后面的格式字符）、把换行换成
/// 空格、去掉首尾空白，按字符截断到 [`MAX_CHAT_CHARS`]。
///
/// 返回 `None` 表示清洗后为空，调用方应当拒绝这次调用——空字符串发出去
/// 没有意义，而且容易被当成「说了但没显示」。
pub fn sanitize_chat(text: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{00a7}' {
            // `§` 后面紧跟格式码；一起丢掉。
            chars.next();
            continue;
        }
        out.push(if c == '\n' || c == '\r' { ' ' } else { c });
    }
    let trimmed = out.trim();
    if trimmed.is_empty() || trimmed.starts_with('/') {
        return None;
    }
    Some(trimmed.chars().take(MAX_CHAT_CHARS).collect())
}

/// 只接受字母、数字、下划线；Minecraft 用户名就是这个字符集。
pub fn valid_player_name(name: &str) -> bool {
    let name = name.trim();
    !name.is_empty()
        && name.chars().count() <= MAX_PLAYER_NAME_CHARS
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// 方块 id：`oak_log` 或 `minecraft:oak_log`。拒绝空格和大小写混写，
/// 让模型必须给出注册表里的写法，而不是「Oak Log」这种自然语言。
pub fn valid_block_name(name: &str) -> bool {
    let name = name.trim();
    !name.is_empty()
        && name.chars().count() <= MAX_BLOCK_NAME_CHARS
        && name.chars().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == ':' || c == '.'
        })
}

pub fn valid_coord(v: f64) -> bool {
    v.is_finite() && (-MAX_COORD..=MAX_COORD).contains(&v)
}

/// 目标备注：去掉控制字符（换行、制表符等）、首尾空白，按字符截断到
/// [`MAX_GOAL_NOTE_CHARS`]。备注只用于展示和回给模型，不参与执行。
pub fn sanitize_note(text: &str) -> String {
    let cleaned: String = text.chars().filter(|c| !c.is_control()).collect();
    let trimmed = cleaned.trim();
    trimmed.chars().take(MAX_GOAL_NOTE_CHARS).collect()
}

pub type McFuture<'a> = Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>>;

/// 宿主实现的 sidecar 客户端。
///
/// `state` 对应 `GET /state`；`act` 对应 `POST /action`，`action` 是
/// [`action_of`] 的返回值。
pub trait McProvider: Send + Sync {
    fn state<'a>(&'a self) -> McFuture<'a>;
    fn act<'a>(&'a self, action: &'a str, args: &'a Value) -> McFuture<'a>;
}

static PROVIDER: OnceLock<Arc<dyn McProvider>> = OnceLock::new();

/// 安装宿主后端。进程内只装一次；第二次返回 `false`。
pub fn install(provider: Arc<dyn McProvider>) -> bool {
    PROVIDER.set(provider).is_ok()
}

pub fn provider() -> Option<&'static Arc<dyn McProvider>> {
    PROVIDER.get()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_chat_strips_color_codes_and_newlines() {
        assert_eq!(
            sanitize_chat("§6你好§r\n世界").as_deref(),
            Some("你好 世界")
        );
        assert_eq!(sanitize_chat("  hello  ").as_deref(), Some("hello"));
        // 只有格式码或空白时没有可发的内容。
        assert_eq!(sanitize_chat("§a§l"), None);
        assert_eq!(sanitize_chat(" §a /help"), None);
        assert_eq!(sanitize_chat("   "), None);
    }

    #[test]
    fn sanitize_chat_truncates_by_chars() {
        let long = "字".repeat(MAX_CHAT_CHARS + 30);
        let out = sanitize_chat(&long).expect("non-empty");
        assert_eq!(out.chars().count(), MAX_CHAT_CHARS);
    }

    #[test]
    fn status_is_read_only_and_moves_are_writes() {
        assert!(!is_write_tool(MC_STATUS_TOOL), "status 必须只读");
        for name in [
            MC_CHAT_TOOL,
            MC_GOTO_TOOL,
            MC_FOLLOW_TOOL,
            MC_MINE_TOOL,
            MC_STOP_TOOL,
            MC_GOAL_TOOL,
        ] {
            assert!(is_write_tool(name), "{name} 必须算写操作");
        }
        assert!(!is_write_tool("qq_send_message"));
    }

    #[test]
    fn action_mapping_covers_every_write_tool() {
        for name in MC_WRITE_TOOLS {
            assert!(action_of(name).is_some(), "{name} 缺少 action 映射");
        }
        assert_eq!(action_of(MC_STATUS_TOOL), None);
    }

    #[test]
    fn player_and_block_names_are_strict() {
        assert!(valid_player_name("Steve_123"));
        assert!(!valid_player_name("Steve 123"));
        assert!(!valid_player_name(""));
        assert!(!valid_player_name(&"a".repeat(MAX_PLAYER_NAME_CHARS + 1)));

        assert!(valid_block_name("oak_log"));
        assert!(valid_block_name("minecraft:oak_log"));
        assert!(!valid_block_name("Oak Log"));
        assert!(!valid_block_name(""));
    }

    #[test]
    fn coordinates_must_be_finite_and_inside_world_border() {
        assert!(valid_coord(0.0));
        assert!(valid_coord(-64.0));
        assert!(!valid_coord(f64::NAN));
        assert!(!valid_coord(f64::INFINITY));
        assert!(!valid_coord(MAX_COORD + 1.0));
        assert!(!valid_coord(-MAX_COORD - 1.0));
    }

    #[test]
    fn goal_note_is_cleaned_and_truncated() {
        assert_eq!(sanitize_note("  攒一组铁\n"), "攒一组铁");
        assert_eq!(sanitize_note("a\tb"), "ab");
        let long = "字".repeat(MAX_GOAL_NOTE_CHARS + 10);
        assert_eq!(sanitize_note(&long).chars().count(), MAX_GOAL_NOTE_CHARS);
    }
}
