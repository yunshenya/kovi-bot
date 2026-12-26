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
