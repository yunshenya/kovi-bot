//! Outbound message envelope metadata shared by the host reply ticket.
//!
//! The host owns the concrete reply ticket, delivery, and any revalidation of a
//! prepared outgoing value. This module only describes the bounded, serializable
//! envelope that crosses the reply/coalesce path; it never sends a message or
//! invokes a model.
//!
//! 这里只有 [`OutgoingSource`]。"出站来源归 Core"这条判据要的是那一个枚举
//! ——`is_must_execute` 决定了某条出站能不能被顶替；宿主的回复票据
//! （`PendingOutgoing`）自己持有其余全部字段，Core 再存一份只会是第二个 owner。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutgoingSource {
    Reply,
    Proactive,
    Reminder,
    TaskDelivery,
    System,
}

impl OutgoingSource {
    #[must_use]
    pub const fn is_must_execute(self) -> bool {
        matches!(self, Self::Reminder | Self::TaskDelivery | Self::System)
    }
}
