// SPDX-License-Identifier: GPL-3.0-only
//! 主人私聊编码工具与沙箱外 `workshopd` 的 Unix socket 客户端。
//!
//! 模型在 QQ 对话里自己读/改/跑；daemon 只提供文件、命令、diff、部署这些
//! “手”，不再启动第二个 agent / 第二次模型调用。

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use serde_json::Value;

const SOCKET: &str = "/home/ubuntu/kovi-bot/runtime/workshop.sock";
const TIMEOUT: Duration = Duration::from_secs(320);

pub(crate) fn call(payload: Value) -> Result<Value, String> {
    let mut stream = UnixStream::connect(SOCKET)
        .map_err(|error| format!("workshopd 未运行或 socket 不可用: {error}"))?;
    stream
        .set_read_timeout(Some(TIMEOUT))
        .map_err(|error| format!("设置 socket 读超时失败: {error}"))?;
    stream
        .set_write_timeout(Some(TIMEOUT))
        .map_err(|error| format!("设置 socket 写超时失败: {error}"))?;
    let mut line =
        serde_json::to_string(&payload).map_err(|error| format!("序列化请求失败: {error}"))?;
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .map_err(|error| format!("写 workshopd 失败: {error}"))?;
    let mut response = String::new();
    BufReader::new(stream)
        .read_line(&mut response)
        .map_err(|error| format!("读 workshopd 失败: {error}"))?;
    let value: Value =
        serde_json::from_str(&response).map_err(|error| format!("workshopd 响应无效: {error}"))?;
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("workshopd 拒绝请求")
            .to_string());
    }
    Ok(value)
}

/// 一条验证命令的结果（`plans` 的 `verify`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyResult {
    pub ok: bool,
    pub exit_code: i64,
    pub output: String,
}

/// 跑一条验证命令：退出码 0 才算通过。
///
/// `session_id` 是上一次用过的 workshop 会话；workshopd 重启后它会失效，这时
/// 自动重新 `open` 一次（只重试一次，避免在 daemon 反复重启时打转）。
pub async fn run_verify(
    command: String,
    session_id: String,
    timeout_sec: u64,
) -> Result<(String, VerifyResult), String> {
    tokio::task::spawn_blocking(move || run_verify_blocking(&command, &session_id, timeout_sec))
        .await
        .map_err(|error| format!("验证任务没跑起来: {error}"))?
}

fn run_verify_blocking(
    command: &str,
    session_id: &str,
    timeout_sec: u64,
) -> Result<(String, VerifyResult), String> {
    let mut session = session_id.trim().to_string();
    for attempt in 0..2 {
        if session.is_empty() {
            session = open_self()?;
        }
        let payload = serde_json::json!({
            "op": "run",
            "sessionId": session,
            "command": command,
            "timeoutSec": timeout_sec,
        });
        match call(payload) {
            Ok(value) => {
                let exit_code = value.get("exitCode").and_then(Value::as_i64).unwrap_or(-1);
                let output = value
                    .get("output")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                return Ok((
                    session,
                    VerifyResult {
                        ok: exit_code == 0,
                        exit_code,
                        output,
                    },
                ));
            }
            Err(error) if attempt == 0 && error.contains("会话不存在") => {
                // workshopd 重启过：旧会话没了，重新开一个再试一次。
                session.clear();
            }
            Err(error) => return Err(error),
        }
    }
    Err("workshopd 会话反复失效".to_string())
}

fn open_self() -> Result<String, String> {
    let value = call(serde_json::json!({"op": "open", "project": "self"}))?;
    value
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "workshopd 没有返回会话 id".to_string())
}
