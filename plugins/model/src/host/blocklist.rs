// SPDX-License-Identifier: GPL-3.0-only
//! 黑名单查询。surf 只需要这一个判定，不需要整个 CoreBridge。

pub(crate) use crate::yunxi::bridge::CoreBridge;

/// 这个 QQ 是否被主人拉黑。
pub(crate) fn is_blocked(bridge: &CoreBridge, user_id: i64) -> bool {
    bridge.is_user_blocked(user_id)
}
