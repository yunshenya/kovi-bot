// SPDX-License-Identifier: GPL-3.0-only
//! Read-only OneBot queries the agent tools need (`get_msg`, group size,
//! member list). The live adapter is kovi's existing `RuntimeBot`; tests pass
//! a scripted port. Nothing here opens a socket.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;

use crate::js::Val;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone, Debug)]
pub enum QqQuery {
    GetMsg { message_id: i64 },
    GroupMemberCount { group_id: i64 },
    GroupMembers { group_id: i64 },
    GroupList,
    LoginInfo,
    Forward { id: String },
}

#[derive(Clone, Debug)]
pub enum QqAnswer {
    /// The adapter has no answer (timeout, unsupported action, empty).
    Missing,
    Json(serde_json::Value),
    Count(u64),
    /// `user_id` list from `get_group_member_list`.
    MemberIds(Vec<i64>),
    Error(String),
}

pub trait QqPort: Send {
    fn query<'a>(&'a mut self, query: QqQuery) -> BoxFuture<'a, QqAnswer>;
}

/// Port that never reaches OneBot. Reply targets then resolve only from the
/// messages already stored on the conversation.
pub struct NoQq;

impl QqPort for NoQq {
    fn query<'a>(&'a mut self, query: QqQuery) -> BoxFuture<'a, QqAnswer> {
        let _ = query;
        Box::pin(async { QqAnswer::Missing })
    }
}

/// Canned OneBot answers for synthetic tests.
#[derive(Default)]
pub struct MapPort {
    pub messages: HashMap<i64, serde_json::Value>,
    pub member_counts: HashMap<i64, u64>,
    pub members: HashMap<i64, Vec<i64>>,
}

impl QqPort for MapPort {
    fn query<'a>(&'a mut self, query: QqQuery) -> BoxFuture<'a, QqAnswer> {
        let answer = match query {
            QqQuery::GetMsg { message_id } => self
                .messages
                .get(&message_id)
                .cloned()
                .map(QqAnswer::Json)
                .unwrap_or(QqAnswer::Missing),
            QqQuery::GroupMemberCount { group_id } => self
                .member_counts
                .get(&group_id)
                .copied()
                .map(QqAnswer::Count)
                .unwrap_or(QqAnswer::Missing),
            QqQuery::GroupMembers { group_id } => self
                .members
                .get(&group_id)
                .cloned()
                .map(QqAnswer::MemberIds)
                .unwrap_or(QqAnswer::Missing),
            QqQuery::GroupList | QqQuery::LoginInfo | QqQuery::Forward { .. } => QqAnswer::Missing,
        };
        Box::pin(async move { answer })
    }
}

/// Reply segment id (`message[].data.id`), when the segment does not already
/// carry the quoted sender.
pub fn reply_message_id(segments: &Val) -> Option<i64> {
    let segs = segments.as_array()?;
    for seg in segs {
        if seg.get("type").as_str() != Some("reply") {
            continue;
        }
        let id = seg.get("data").get("id");
        if let Val::Num(n) = id
            && n.is_finite()
        {
            return Some(*n as i64);
        }
        let text = id.to_string_or_empty();
        if let Ok(n) = text.parse::<i64>() {
            return Some(n);
        }
    }
    None
}

/// `get_msg` data belongs to this bot. OneBot puts the sender on `sender.user_id`
/// or, less often, the top-level `user_id`.
pub fn quoted_sender_is_self(data: &Val, self_id: i64) -> bool {
    let sid = self_id.to_string();
    let sender = data.get("sender").get("user_id").to_js_string();
    let top = data.get("user_id").to_js_string();
    sender == sid || top == sid
}

/// `get_group_info` → `member_count` for the large-group tier.
pub fn member_count_of(data: &Val) -> Option<f64> {
    let raw = if data.has("member_count") {
        data.get("member_count")
    } else {
        data.get("data").get("member_count")
    };
    let n = if let Some(s) = raw.as_str() {
        s.parse::<f64>().ok()?
    } else {
        raw.to_number()
    };
    (n.is_finite() && n >= 0.0).then_some(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_id_and_sender_and_member_count() {
        let segs = Val::Arr(vec![
            Val::obj()
                .with("type", "reply")
                .with("data", Val::obj().with("id", "88")),
        ]);
        assert_eq!(reply_message_id(&segs), Some(88));
        let data = Val::from_json(&serde_json::json!({"sender": {"user_id": 90000}}));
        assert!(quoted_sender_is_self(&data, 90000));
        assert!(!quoted_sender_is_self(&data, 1));
        let info = Val::from_json(&serde_json::json!({"member_count": 240}));
        assert_eq!(member_count_of(&info), Some(240.0));
    }
}
