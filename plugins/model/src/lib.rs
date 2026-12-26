// SPDX-License-Identifier: GPL-3.0-only
//! # Kovi Bot — Pure OneBot → `yunxi-jarvis` Bridge Shell
//!
//! 极简 QQ 收发躯壳：不再包含旧 Surf / Core 引擎，只负责将 OneBot 群聊/私聊事件转发给
//! `yunxi-jarvis` 统一大脑，并保留本地 `/healthz` 探活与 `/` → `/jarvis/` 跳转。

mod jarvis_bridge;
mod qq_text;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::{Json, Router, response::Redirect, routing::get};
use kovi::PluginBuilder;
use serde_json::json;
use tracing::{info, warn};

const DEFAULT_HEALTH_BIND: &str = "127.0.0.1:6098";

#[kovi::plugin]
async fn main() {
    clear_ready_marker();
    info!("QQ 桥接壳启动: {}", jarvis_bridge::status_summary());
    spawn_health_redirect_server();

    let bot = PluginBuilder::get_runtime_bot();
    jarvis_bridge::spawn_sse_dispatcher(Arc::clone(&bot));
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

    if let Err(err) = write_ready_marker() {
        panic!("无法写入 readiness 标记: {err}");
    }
    info!("Kovi Bot 纯 OneBot→Jarvis 桥接壳已就绪");
}

/// 脱离 QQ / OneBot 的无头运行模式（`kovi-bot --headless` 或 `KOVI_NO_QQ=1`）：
/// 仅保活本地 `/healthz` 与 `/` → `/jarvis/` 跳转，不连接 NapCat/OneBot。
pub fn run_headless() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("创建 headless Tokio 运行时失败");
    rt.block_on(async {
        clear_ready_marker();
        eprintln!(
            "[kovi-bot] 无头模式就绪（纯 Jarvis 桥接壳，目标: {}）",
            jarvis_bridge::status_summary()
        );
        spawn_health_redirect_server();
        if let Err(err) = write_ready_marker() {
            panic!("headless 初始化完成但无法写入 readiness 标记: {err}");
        }
        let _ = tokio::signal::ctrl_c().await;
        eprintln!("[kovi-bot] 收到退出信号，正常停止");
    });
}

fn spawn_health_redirect_server() {
    let bind = std::env::var("KOVI_HEALTH_BIND")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_HEALTH_BIND.to_string());

    tokio::spawn(async move {
        let app = Router::new()
            .route(
                "/healthz",
                get(|| async { Json(json!({ "ok": true, "mode": "yunxi-jarvis-bridge" })) }),
            )
            .route("/", get(|| async { Redirect::temporary("/jarvis/") }))
            .fallback(|| async { Redirect::temporary("/jarvis/") });

        match tokio::net::TcpListener::bind(&bind).await {
            Ok(listener) => {
                if let Err(err) = axum::serve(listener, app).await {
                    warn!("[kovi-bot] 健康探活监听异常退出 ({bind}): {err}");
                }
            }
            Err(err) => {
                warn!("[kovi-bot] 绑定健康探活端口失败 ({bind}): {err}");
            }
        }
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

fn write_ready_marker() -> std::io::Result<()> {
    let Some(path) = ready_file_path() else {
        return Ok(());
    };
    let revision = std::env::var("KOVI_DEPLOY_REVISION").unwrap_or_else(|_| "ready".to_string());
    write_ready_marker_at(&path, revision.trim())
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
