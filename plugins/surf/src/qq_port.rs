// SPDX-License-Identifier: GPL-3.0-only
//! Read-only OneBot queries the agent tools need (`get_msg`, group size,
//! member list). The live adapter is kovi's existing `RuntimeBot`; tests pass
//! a scripted port. Nothing here opens a socket.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;

use crate::js::Val;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Image bytes that already fit the caller's media cap. `base64` is raw
/// (no `data:` prefix, no `base64://` prefix).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageBytes {
    pub mime: String,
    pub base64: String,
}

/// The live OneBot port returns this once the configured per-turn image cap
/// is spent. Wake attachment stops; it does not keep asking.
pub const IMAGE_BUDGET_ERROR: &str = "超过当前模型的单轮图片张数上限，其余图片只保留元数据";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum QqQuery {
    GetMsg {
        message_id: i64,
    },
    GroupMemberCount {
        group_id: i64,
    },
    GroupMembers {
        group_id: i64,
    },
    GroupList,
    LoginInfo,
    Forward {
        id: String,
    },
    /// `get_group_msg_history`. `count` is the adapter's page size.
    GroupHistory {
        group_id: i64,
        count: u32,
    },
    /// `get_friend_msg_history`. Same page size as the group history call.
    FriendHistory {
        user_id: i64,
        count: u32,
    },
    /// One image, already bounded by the caller. `file` is an OneBot cache id.
    Image {
        file: Option<String>,
        url: Option<String>,
    },
    /// 一个 QQ 的资料：`group_id` 给了就先问群名片（`get_group_member_info`），
    /// 再退回昵称（`get_stranger_info`）。她靠它认出群里哪个是主人。
    UserProfile {
        user_id: i64,
        group_id: Option<i64>,
    },
}

/// One outbound OneBot action. The live adapter is `RuntimeBot`'s existing
/// `send_msg` / poke actions; tests answer with [`DeliverResult`].
#[derive(Clone, Debug)]
pub enum Outbound {
    Text {
        key: String,
        text: String,
        reply_to: Option<String>,
        at_user: Option<String>,
    },
    Poke {
        key: String,
        target_user_id: String,
    },
    Sticker {
        key: String,
        sticker_id: String,
        /// Raw base64, no `base64://` prefix.
        image_base64: Option<String>,
        image_url: Option<String>,
        /// 引用回复哪条消息。表情本身就是一种回复，能引用才叫「回复」。
        reply_to: Option<String>,
    },
    /// 转发一条图片消息的原图（不是表情库里的图）。`message_id` 只用于审计：
    /// 字节由端口按 base64/URL 投递，回执确定后调用方再写历史。
    Image {
        key: String,
        message_id: String,
        /// Raw base64, no `base64://` prefix.
        image_base64: Option<String>,
        image_url: Option<String>,
        reply_to: Option<String>,
    },
}

/// Result of one [`Outbound`]. `Unsupported` means this port does not send
/// (P5 hold-only). A failure is not a receipt: callers must not mark it sent.
#[derive(Clone, Debug)]
pub enum DeliverResult {
    Unsupported,
    Sent { message_id: Option<i64> },
    Failed { error: String },
}

/// 仅用于群聊错字更正。只有确认撤回后才能补发原文。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecallOutcome {
    Recalled,
    Rejected,
    Unknown,
}

/// QQ 空间一条操作的结果。
///
/// 和 [`DeliverResult`] 分开：说说的回执是 `tid`（字符串）而不是消息号；
/// 而且它跟会话消息队列无关——不走发送闸门、不占会话的发送额度。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QzoneResult {
    /// 端口不支持（没开 `[qzone]`，或 NapCat 版本没有这个扩展接口）。
    Unsupported,
    Sent {
        tid: String,
    },
    Failed {
        error: String,
    },
}

impl QzoneResult {
    pub fn sent(tid: impl Into<String>) -> Self {
        Self::Sent { tid: tid.into() }
    }

    pub fn failed(error: impl Into<String>) -> Self {
        Self::Failed {
            error: error.into(),
        }
    }
}

#[derive(Clone, Debug)]
pub enum QqAnswer {
    /// The adapter has no answer (timeout, unsupported action, empty).
    Missing,
    Json(serde_json::Value),
    Count(u64),
    /// `user_id` list from `get_group_member_list`.
    MemberIds(Vec<i64>),
    /// Image bytes that already fit the caller's media cap. `base64` is raw.
    Image {
        mime: String,
        base64: String,
    },
    Error(String),
}

/// 一条工具调用的读结果。恢复时重新校验会话令牌，已完成的查询（含失败）不重复出网。
#[derive(Default)]
pub struct ToolReads {
    answers: HashMap<QqQuery, QqAnswer>,
}

impl ToolReads {
    pub fn insert(&mut self, query: QqQuery, answer: QqAnswer) {
        self.answers.insert(query, answer);
    }

    pub(crate) fn get(&self, query: &QqQuery) -> Option<QqAnswer> {
        self.answers.get(query).cloned()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.answers.is_empty()
    }

    pub(crate) fn clear(&mut self) {
        self.answers.clear();
    }
}

pub trait QqPort: Send {
    fn query<'a>(&'a mut self, query: QqQuery) -> BoxFuture<'a, QqAnswer>;

    /// 提供缓存的端口由宿主在会话锁外执行工具查询，其余端口直接查询。
    fn tool_reads(&mut self) -> Option<&mut ToolReads> {
        None
    }

    /// Send one queued item. The default does not touch OneBot.
    fn deliver<'a>(&'a mut self, item: &'a Outbound) -> BoxFuture<'a, DeliverResult> {
        let _ = item;
        Box::pin(async { DeliverResult::Unsupported })
    }

    /// 端口未明确支持撤回时，直接发送正确文本。
    fn supports_typo_recall(&self) -> bool {
        false
    }

    /// 只接受本次错字投递的消息号，不能从模型参数或历史消息中取号。
    fn recall_typo<'a>(&'a mut self, _message_id: i32) -> BoxFuture<'a, RecallOutcome> {
        Box::pin(async { RecallOutcome::Unknown })
    }

    /// 挂断当前语音电话。默认端口不在通话中，返回 `Unsupported`。
    fn hangup_call<'a>(&'a mut self) -> BoxFuture<'a, DeliverResult> {
        Box::pin(async { DeliverResult::Unsupported })
    }

    /// 主动拨出语音电话。默认端口没有通话能力，返回 `Unsupported`。
    fn dial_call<'a>(&'a mut self, target: i64) -> BoxFuture<'a, DeliverResult> {
        let _ = target;
        Box::pin(async { DeliverResult::Unsupported })
    }

    /// 以语音消息的形式说一句话。合成由宿主完成（端口只负责投递），所以这里
    /// 传的是文本而不是音频字节；默认端口不支持语音。
    fn deliver_voice<'a>(
        &'a mut self,
        _key: &'a str,
        _text: &'a str,
        _reply_to: Option<&'a str>,
    ) -> BoxFuture<'a, DeliverResult> {
        Box::pin(async { DeliverResult::Unsupported })
    }

    /// 私聊里点亮 QQ 原生的"对方正在输入…"。
    ///
    /// 纯装饰：端口不支持（测试端口、没有 OneBot 的环境）时什么都不做；
    /// 失败也不影响后面的发送。群聊没有这个状态——NapCat 的 `set_input_status`
    /// 实现写死了一对一（`KCHATTYPEC2C`），别对它抱希望。
    fn show_typing<'a>(&'a mut self, _user_id: i64) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    /// 发一条 QQ 空间说说。
    ///
    /// 图片用 [`ImageBytes`] 传字节；端口负责加 `base64://` 前缀——NapCat 的
    /// `send_qzone_msg` 认这个 scheme，会自己上传到空间相册并拼 richval。
    /// 默认端口没有这个能力，返回 [`QzoneResult::Unsupported`]。
    fn post_qzone<'a>(
        &'a mut self,
        _content: &'a str,
        _images: Vec<ImageBytes>,
    ) -> BoxFuture<'a, QzoneResult> {
        Box::pin(async { QzoneResult::Unsupported })
    }

    /// 删一条 QQ 空间说说（按 `tid`）。默认端口不支持。
    fn delete_qzone<'a>(&'a mut self, _tid: &'a str) -> BoxFuture<'a, QzoneResult> {
        Box::pin(async { QzoneResult::Unsupported })
    }

    /// Spend later [`QqQuery::Image`] fetches from the on-demand tool pool
    /// instead of the wake-preload pool. Default is a no-op (test ports and
    /// ports without a split budget ignore it).
    fn prefer_tool_image_budget(&mut self) {}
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
    pub forwards: HashMap<String, serde_json::Value>,
    pub history: HashMap<i64, serde_json::Value>,
    pub friend_history: HashMap<i64, serde_json::Value>,
    /// Keyed by OneBot file id, else by URL.
    pub images: HashMap<String, (String, String)>,
    /// `get_stranger_info` / `get_group_member_info` payload, keyed by QQ.
    pub profiles: HashMap<i64, serde_json::Value>,
    /// `get_group_list` payload: `[{group_id, group_name}]`.
    pub group_list: Option<serde_json::Value>,
    /// When false, [`QqPort::deliver`] is `Unsupported` and sends stay held.
    pub deliver: bool,
    pub receipts: VecDeque<DeliverResult>,
    pub sent: Vec<Outbound>,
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
            QqQuery::GroupList => self
                .group_list
                .clone()
                .map(QqAnswer::Json)
                .unwrap_or(QqAnswer::Missing),
            QqQuery::LoginInfo => QqAnswer::Missing,
            QqQuery::Forward { id } => self
                .forwards
                .get(&id)
                .cloned()
                .map(QqAnswer::Json)
                .unwrap_or(QqAnswer::Missing),
            QqQuery::GroupHistory { group_id, .. } => self
                .history
                .get(&group_id)
                .cloned()
                .map(QqAnswer::Json)
                .unwrap_or(QqAnswer::Missing),
            QqQuery::FriendHistory { user_id, .. } => self
                .friend_history
                .get(&user_id)
                .cloned()
                .map(QqAnswer::Json)
                .unwrap_or(QqAnswer::Missing),
            QqQuery::UserProfile { user_id, .. } => self
                .profiles
                .get(&user_id)
                .cloned()
                .map(QqAnswer::Json)
                .unwrap_or(QqAnswer::Missing),
            QqQuery::Image { file, url } => {
                let hit = file
                    .as_ref()
                    .and_then(|file| self.images.get(file))
                    .or_else(|| url.as_ref().and_then(|url| self.images.get(url)));
                match hit {
                    Some((mime, base64)) => QqAnswer::Image {
                        mime: mime.clone(),
                        base64: base64.clone(),
                    },
                    None => QqAnswer::Missing,
                }
            }
        };
        Box::pin(async move { answer })
    }

    fn deliver<'a>(&'a mut self, item: &'a Outbound) -> BoxFuture<'a, DeliverResult> {
        if !self.deliver {
            return Box::pin(async { DeliverResult::Unsupported });
        }
        self.sent.push(item.clone());
        let result = self.receipts.pop_front().unwrap_or(DeliverResult::Sent {
            message_id: Some(1),
        });
        Box::pin(async move { result })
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
