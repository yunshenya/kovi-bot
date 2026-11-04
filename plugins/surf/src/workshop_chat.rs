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
