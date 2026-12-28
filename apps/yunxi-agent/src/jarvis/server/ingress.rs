// SPDX-License-Identifier: GPL-3.0-only
//! 同房预处理按进入顺序执行。锁在排期后立即释放，不跨模型调用。
use super::*;
use std::sync::{Mutex as StdMutex, Weak};
use tokio::sync::OwnedMutexGuard;

mod journal;

const STABLE_TTL_MS: i64 = 24 * 60 * 60 * 1000;
const FALLBACK_TTL_MS: i64 = 5_000;
const MAX_KEYS: usize = 8_192;

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Origin {
    pub account: String,
    pub message_id: Option<String>,
}

fn id(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        n @ Value::Number(_) if n.is_i64() || n.is_u64() => Some(n.to_string()),
        _ => None,
    }
}

impl Origin {
    pub fn web(message_id: Option<&Value>) -> Self {
        Self {
            message_id: id(message_id),
            ..Default::default()
        }
    }
    pub(super) fn bind_sender(&self, inbound: &mut NormalizedInbound) {
        if !self.account.is_empty() {
            inbound.sender_id = format!(
                "{}:{}:{}",
                self.account.len(),
                self.account,
                inbound.sender_id
            );
        }
    }
    pub fn parse(payload: &Value) -> Self {
        let account = id(payload.get("self_id"))
            .or_else(|| id(payload.get("bot_id")))
            .unwrap_or_default();
        let message_id = [
            "/message_id",
            "/event/message/message_id",
            "/msgId",
            "/MsgId",
            "/id",
            "/event_id",
        ]
        .into_iter()
        .find_map(|path| id(payload.pointer(path)));
        Self {
            account,
            message_id,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Seen {
    hash: [u8; 32],
    until: i64,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct FeedbackTarget {
    pub id: String,
    pub preference: Option<String>,
    pub sample: Option<u64>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Inbox {
    #[serde(default)]
    pub media: BTreeMap<String, std::collections::BTreeSet<String>>,
    #[serde(default)]
    pub feedback: BTreeMap<String, FeedbackTarget>,
    sequence: u64,
    seen: VecDeque<Seen>,
    pub targets: BTreeMap<String, Origin>,
}

pub(super) struct Admission {
    // 先记入站时刻。等待同房次序、下载和归一化也占用图片的保留时间。
    pub(super) received_at_ms: i64,
    _position: OwnedMutexGuard<()>,
    epoch: u64,
    origin: Origin,
    hash: [u8; 32],
}

impl Inbox {
    pub(super) fn sequence(&self) -> u64 {
        self.sequence
    }

    pub fn next_id(&mut self) -> String {
        self.sequence = self.sequence.saturating_add(1);
        format!("event-{}", self.sequence)
    }

    fn contains(&self, key: &[u8; 32], now: i64) -> bool {
        self.seen
            .iter()
            .any(|entry| &entry.hash == key && entry.until > now)
    }

    fn accept(&mut self, room: &str, origin: Origin, hash: [u8; 32], now: i64) -> String {
        let ttl = if origin.message_id.is_some() {
            STABLE_TTL_MS
        } else {
            FALLBACK_TTL_MS
        };
        self.seen.retain(|entry| entry.until > now);
        if self.seen.len() >= MAX_KEYS {
            self.seen.pop_front();
        }
        self.seen.push_back(Seen {
            hash,
            until: now.saturating_add(ttl),
        });
        self.targets.insert(room.into(), origin);
        self.next_id()
    }
}

#[derive(Default)]
pub(super) struct IngressOrder {
    lanes: StdMutex<BTreeMap<String, Weak<Mutex<()>>>>,
}
impl IngressOrder {
    pub(super) async fn enter(&self, room: &str) -> OwnedMutexGuard<()> {
        let lane = {
            let mut lanes = self.lanes.lock().unwrap_or_else(|e| e.into_inner());
            lanes.retain(|_, v| v.strong_count() > 0);
            let entry = lanes.entry(room.into()).or_default();
            entry.upgrade().unwrap_or_else(|| {
                let lane = Arc::new(Mutex::new(()));
                *entry = Arc::downgrade(&lane);
                lane
            })
        };
        lane.lock_owned().await
    }
}
impl JarvisInner {
    pub fn ingress_epoch(&self, room: &str) -> u64 {
        self.ingress_epochs.get(room).copied().unwrap_or_default()
    }
    pub fn invalidate_ingress(&mut self, room: &str) {
        *self.ingress_epochs.entry(room.to_string()).or_default() += 1;
    }
    pub(super) fn accepting(&self, room: &str, admission: &Admission) -> bool {
        self.ingress_epoch(room) == admission.epoch
    }
    pub(super) fn admit(&mut self, room: &str, admission: Admission) -> Option<String> {
        if !self.accepting(room, &admission) {
            return None;
        }
        Some(
            self.inbox
                .accept(room, admission.origin, admission.hash, now_epoch_ms()),
        )
    }
}
impl JarvisAppState {
    pub(super) async fn reserve_input(
        &self,
        msg: &NormalizedInbound,
        origin: Origin,
        media_key: &str,
    ) -> Result<Admission, Value> {
        self.reserve_event(
            &msg.room_id,
            &msg.platform_tag,
            origin,
            (
                &msg.sender_id,
                &msg.text,
                msg.mentioned_self,
                msg.quoted_self,
                media_key,
            ),
        )
        .await
    }

    pub(super) async fn reserve_event(
        &self,
        room: &str,
        platform: &str,
        origin: Origin,
        fingerprint: impl Serialize,
    ) -> Result<Admission, Value> {
        let arrival = now_epoch_ms();
        let (epoch, received_at_ms) = {
            let guard = self.inner.lock().await;
            (guard.ingress_epoch(room), guard.clock(arrival))
        };
        let position = self.ingress_order.enter(room).await;
        let fallback = origin.message_id.is_none().then_some(fingerprint);
        let bytes = serde_json::to_vec(&(
            platform,
            &origin.account,
            room,
            &origin.message_id,
            fallback,
        ))
        .expect("string tuple");
        let hash = Sha256::digest(bytes).into();
        let mut guard = self.inner.lock().await;
        if epoch != guard.ingress_epoch(room) {
            return Err(json!({"ok":true, "room_id":room,"cancelled":true,"queued":false}));
        }
        if guard.inbox.contains(&hash, now_epoch_ms()) {
            guard.agent.metrics.dedup_dropped += 1;
            return Err(json!({"ok":true, "room_id":room,"duplicate":true,"queued":false}));
        }
        Ok(Admission {
            received_at_ms,
            _position: position,
            epoch,
            origin,
            hash,
        })
    }
}
