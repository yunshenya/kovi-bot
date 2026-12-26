// SPDX-License-Identifier: GPL-3.0-only
//! 投递协议中的确认指平台接收，不代表已读。一个尝试只能结算一次。
use serde::{Deserialize, Serialize};

pub const DELIVERY_PROTOCOL: u16 = 2;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    Planned,
    Submitted,
    Confirmed,
    Failed,
    Unknown,
    Cancelled,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Delivery {
    pub id: String,
    pub attempt: u64,
    pub room_id: String,
    pub kind: String,
    pub text: String,
    pub signal_kind: String,
    pub target_message_id: Option<i32>,
    pub account: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeliveryReport {
    pub id: String,
    pub attempt: u64,
    pub status: DeliveryState,
    pub platform_message_id: Option<i32>,
    pub detail: String,
}

/// 已鉴权的无副作用回环。只有从同一次 SSE 连接读到自己的探针才证明下行畅通。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BridgeProbe {
    pub protocol: u16,
    pub revision: String,
    pub nonce: String,
}

/// 启动时由两个进程从各自二进制旁读取版本，避免 current 切换后旧进程冒充新版本。
pub fn deployment_revision() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|path| std::fs::read_to_string(path.parent()?.join("REVISION")).ok())
        .or_else(|| std::env::var("KOVI_DEPLOY_REVISION").ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "local".into())
}
