// SPDX-License-Identifier: GPL-3.0-only
//! 宿主侧的 Minecraft 具身后端（surf `mc_bot_*` 的执行端）。
//!
//! surf 只定义契约（`surf::mc::McProvider`）；HTTP、token 与超时留在这里。
//! sidecar（`~/mc-agent`，Node + mineflayer）只监听回环地址，token 从环境变量
//! 或文件读取；所有错误信息都不回显 token。

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};
use surf::mc::{McFuture, McProvider};

/// 安装给 surf 的 MC 后端。配置没开或客户端建不起来时保持未安装，
/// 工具会返回「未配置」而不是假装调用过。
pub(crate) fn install() {
    let cfg = crate::config::get().minecraft().clone();
    if !cfg.enabled() {
        return;
    }
    let base = cfg.agent_url().trim_end_matches('/').to_string();
    if base.is_empty() {
        tracing::warn!("MC 具身后端未安装：[minecraft].agent_url 为空");
        return;
    }
    let client = match reqwest::Client::builder()
        .timeout(cfg.request_timeout())
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            tracing::warn!("MC 具身后端未安装：HTTP 客户端创建失败: {error}");
            return;
        }
    };
    let token = resolve_token(cfg.token_env(), cfg.token_file());
    if token.is_none() {
        tracing::warn!(
            "MC 具身后端已安装，但没有读到 token（{} / {}）：mc_bot_* 调用会失败",
            cfg.token_env(),
            cfg.token_file()
        );
    }
    if surf::mc::install(Arc::new(HostMc {
        base,
        token,
        client,
    })) {
        tracing::info!("MC 具身后端已安装");
    }
}

/// token 解析：环境变量优先，其次文件；文件路径为空时回退到
/// `$HOME/.mc-agent/api-token`。
fn resolve_token(env_name: &str, file: &str) -> Option<String> {
    if !env_name.trim().is_empty()
        && let Ok(value) = std::env::var(env_name.trim())
    {
        let value = value.trim().to_string();
        if !value.is_empty() {
            return Some(value);
        }
    }
    let path = if file.trim().is_empty() {
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".mc-agent/api-token"))
    } else {
        Some(PathBuf::from(file.trim()))
    }?;
    std::fs::read_to_string(path)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

struct HostMc {
    base: String,
    token: Option<String>,
    client: reqwest::Client,
}

impl HostMc {
    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, String> {
        let token = self.token.as_deref().ok_or_else(|| {
            "MC agent token 未配置（[minecraft].token_env / token_file）".to_string()
        })?;
        let url = format!("{}{}", self.base, path);
        let mut request = self.client.request(method, &url).bearer_auth(token);
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request
            .send()
            .await
            .map_err(|error| format!("请求 {url} 失败：{error}"))?;
        let status = response.status();
        let value: Value = response
            .json()
            .await
            .map_err(|error| format!("解析 {url} 响应失败：{error}"))?;
        if !status.is_success() {
            let detail = value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("sidecar 返回非 2xx");
            return Err(format!("MC agent 返回 {status}：{detail}"));
        }
        Ok(value)
    }
}

impl McProvider for HostMc {
    fn state<'a>(&'a self) -> McFuture<'a> {
        Box::pin(async move {
            let value = self.request(reqwest::Method::GET, "/state", None).await?;
            Ok(strip_status(value))
        })
    }

    fn act<'a>(&'a self, action: &'a str, args: &'a Value) -> McFuture<'a> {
        Box::pin(async move {
            let body = json!({ "action": action, "args": args });
            let value = self
                .request(reqwest::Method::POST, "/action", Some(&body))
                .await?;
            Ok(strip_status(value))
        })
    }
}

/// sidecar 的 `/action` 响应里带一份完整的 `state`；只把 `result` 交给模型，
/// 避免每轮把整份状态重复塞进上下文（token 预算）。`/state` 没有 `result`
/// 包装，原样返回。
fn strip_status(value: Value) -> Value {
    value.get("result").cloned().unwrap_or(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_status_prefers_result_and_keeps_plain_state() {
        assert_eq!(
            strip_status(json!({"ok": true, "result": {"said": "hi"}, "state": {"x": 1}})),
            json!({"said": "hi"})
        );
        assert_eq!(
            strip_status(json!({"ok": true, "position": {"x": 1}})),
            json!({"ok": true, "position": {"x": 1}})
        );
    }
}
