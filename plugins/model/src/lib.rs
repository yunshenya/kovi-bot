// SPDX-License-Identifier: GPL-3.0-only
//! # Kovi Bot — Pure OneBot → `yunxi-jarvis` Bridge Shell
//!
//! 极简 QQ 收发躯壳：不再包含旧 Surf / Core 引擎，只负责将 OneBot 群聊/私聊事件转发给
//! `yunxi-jarvis` 统一大脑，并保留本地 `/healthz` 探活与 `/` → `/jarvis/` 跳转。

mod health;
mod jarvis_bridge;
mod qq_text;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use kovi::PluginBuilder;
use tracing::info;

const DEFAULT_HEALTH_BIND: &str = "127.0.0.1:6098";

#[kovi::plugin]
async fn main() {
    clear_ready_marker();
    info!("QQ 桥接壳启动: {}", jarvis_bridge::status_summary());
    let health = health::listen(false).await.expect("无法绑定桥接探活端口");
    let bot = PluginBuilder::get_runtime_bot();
    jarvis_bridge::spawn_dispatcher(Some(Arc::clone(&bot)), health);
    let group_bot = Arc::clone(&bot);
    let private_bot = Arc::clone(&bot);

    PluginBuilder::on_group_msg(move |event| {
        let bot = Arc::clone(&group_bot);
        async move {
            jarvis_bridge::on_group_message(&bot, &event).await;
        }
    });
    PluginBuilder::on_private_msg(move |event| {
        let bot = Arc::clone(&private_bot);
        async move {
            jarvis_bridge::on_private_message(&bot, &event).await;
        }
    });
    PluginBuilder::on_notice(|event| async move {
        jarvis_bridge::on_private_recall(&event).await;
    });

    info!("桥接监听已启动，等待鉴权、下行回环和 OneBot 在线确认");
}

/// 脱离 QQ / OneBot 的无头运行模式（`kovi-bot --headless` 或 `KOVI_NO_QQ=1`）：
/// 验证真实大脑协议和 SSE 回环，不领取消息、不连接 OneBot。
pub fn run_headless() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("创建 headless Tokio 运行时失败");
    rt.block_on(async {
        clear_ready_marker();
        let health = health::listen(true).await.expect("无法绑定无头探活端口");
        jarvis_bridge::spawn_dispatcher(None, health);
        eprintln!("[kovi-bot] 无头监听已启动，等待大脑鉴权与回环确认");
        let _ = tokio::signal::ctrl_c().await;
        clear_ready_marker();
    });
}

fn ready_file_path() -> Option<PathBuf> {
    std::env::var_os("KOVI_READY_FILE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn clear_ready_marker() {
    let Some(path) = ready_file_path() else {
        return;
    };
    if let Err(error) = std::fs::remove_file(&path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!(
            "[WARN] 清理旧 readiness 标记失败 ({}): {error}",
            path.display()
        );
    }
}

fn write_ready_marker_at(path: &Path, revision: &str) -> std::io::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    let temp_path = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&temp_path, format!("{revision}\n"))?;
    std::fs::rename(temp_path, path)
}

#[cfg(test)]
mod tests {
    use super::write_ready_marker_at;

    #[test]
    fn writes_readiness_marker_atomically() {
        let dir = std::env::temp_dir().join(format!("kovi-ready-test-{}", std::process::id()));
        let path = dir.join("ready");
        write_ready_marker_at(&path, "rev-1").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "rev-1\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
