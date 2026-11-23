// SPDX-License-Identifier: GPL-3.0-only
//! Minimal runtime entry for `engine = "surf"` (skeleton).
//!
//! Mirrors the reserved2 inbound decision order of surfcore
//! `src/bridge.js:14502-14790` (`handleIncoming`) far enough to *log* what
//! surfcore would do with a message: drop / ingest only / blocked by a gate /
//! wake with a reason. It never sends, never calls an LLM and keeps all state
//! in memory. Full M1–M21 wiring (allowlist tables, owner commands, unread
//! store, batching timers, token/rate gates) is P4.

use std::collections::HashMap;

use crate::closure;
use crate::constants;
use crate::fish_guard::{self, FishGuardConfig};
use crate::js::Val;
use crate::pacing;
use crate::persona::RolePack;
use crate::rng::Rng;
use crate::wake_trigger::AddressMatcher;

/// Conversation kind (`group:<id>` / `private:<id>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Group,
    Private,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Group => "group",
            Kind::Private => "private",
        }
    }
}

/// Platform-neutral inbound message, built by the kovi adapter.
#[derive(Clone, Debug)]
pub struct InboundMessage {
    pub kind: Kind,
    /// Group id or private peer id.
    pub conversation_id: i64,
    pub user_id: i64,
    pub self_id: i64,
    /// OneBot message id. `0` means the adapter did not supply one.
    pub message_id: i64,
    pub display_name: String,
    /// Text without quoted content (`plainContent`).
    pub plain: String,
    /// The OneBot `message` segment array (for `at` detection).
    pub segments: Val,
    pub is_owner: bool,
    pub quote_target_is_self: bool,
    /// `senderBlocked(user_id, cfg.deny.users)` result from the host.
    pub sender_blocked: bool,
}

impl InboundMessage {
    pub fn key(&self) -> String {
        format!("{}:{}", self.kind.as_str(), self.conversation_id)
    }
}

/// What surfcore would do with the message.
#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    /// Returned before any side effect (`senderBlocked`, own message, empty text).
    Drop { reason: &'static str },
    /// Stored as unread but no wake (no trigger matched).
    Ingest,
    /// A gate stopped the wake.
    Blocked { gate: &'static str, detail: String },
    /// Would schedule a wake (`scheduleWakeV2(key, reason)`).
    Wake { reason: String },
    /// A command or role-control line surfcore would answer directly. P4 logs
    /// the reply and does not send it (sending is P6).
    Held { gate: &'static str, detail: String },
}

impl Decision {
    /// 这条决定该不该按 debug 记。
    ///
    /// `Ingest` 是「群里有人说了一句、没轮到她」的常态：热闹的群一天上千条，
    /// 每条写一行 info 会把真正的动作（唤醒 / 被拦 / 丢弃）淹掉。复盘「她为什么
    /// 没醒」时用 `RUST_LOG=debug` 打开即可。其余几种都是动作，留在 info。
    #[must_use]
    pub fn is_chatter(&self) -> bool {
        matches!(self, Decision::Ingest)
    }
}

#[derive(Clone, Debug, Default)]
struct ConvState {
    bootstrap_sent: bool,
    fish_window: Vec<Val>,
    closure: Val,
}

/// In-memory surf runtime (one per process).
pub struct SurfRuntime {
    matcher: AddressMatcher,
    self_nickname: String,
    triggers: Val,
    fish: FishGuardConfig,
    conversations: HashMap<String, ConvState>,
    rng: Box<dyn Rng + Send>,
}

/// `recordFishWindow` ring cap — surfcore `src/bridge.js:10555`.
const FISH_WINDOW_CAP: usize = 500;

impl SurfRuntime {
    pub fn new(pack: &RolePack, rng: Box<dyn Rng + Send>) -> SurfRuntime {
        // `defaultWakeConfigV2().triggers` — surfcore `src/bridge.js:10016`,
        // with the persona's recommended keywords.
        let triggers = Val::obj()
            .with("atMention", true)
            .with("nameMention", true)
            .with("speakerIds", Val::Arr(vec![]))
            .with(
                "keywords",
                Val::Arr(
                    pack.wake
                        .recommended_keywords
                        .iter()
                        .map(|k| Val::str(k.as_str()))
                        .collect(),
                ),
            )
            .with("question", true)
            .with("poke", true)
            .with("anyMessage", constants::WAKE_DEFAULT_MODE == "active")
            .with("probability", constants::RECOMMENDED_PROBABILITY);
        SurfRuntime {
            matcher: pack.address_matcher(),
            self_nickname: pack.name.to_lowercase(),
            triggers,
            fish: fish_guard::normalize_qq_fish_guard(&Val::Undefined),
            conversations: HashMap::new(),
            rng,
        }
    }

    /// Decide what to do with one inbound message at virtual time `now` (ms).
    pub fn on_message(&mut self, m: &InboundMessage, now: f64) -> Decision {
        // M2.2: blocked sender returns before every side effect.
        if m.sender_blocked {
            return Decision::Drop {
                reason: "senderBlocked",
            };
        }
        if m.user_id == m.self_id {
            return Decision::Drop { reason: "self" };
        }
        // M3: empty text and not quoting us.
        if m.plain.trim().is_empty() && !m.quote_target_is_self {
            return Decision::Drop { reason: "empty" };
        }
        let key = m.key();
        let kind = m.kind.as_str();
        let st = self.conversations.entry(key.clone()).or_default();
        // M6: fish window (groups only).
        let sender_is_fish = !m.is_owner && fish_guard::is_fish_name(&m.display_name, &self.fish);
        if m.kind == Kind::Group && self.fish.enabled {
            st.fish_window.push(
                Val::obj()
                    .with("sender", m.display_name.as_str())
                    .with("userId", m.user_id.to_string())
                    .with("time", now)
                    .with("isSelf", false)
                    .with("isOwner", m.is_owner)
                    .with("fish", sender_is_fish),
            );
            if st.fish_window.len() > FISH_WINDOW_CAP {
                let drop = st.fish_window.len() - FISH_WINDOW_CAP;
                st.fish_window.drain(..drop);
            }
        }
        // M13: directed.
        let plain = Val::str(m.plain.as_str());
        let self_id = Val::str(m.self_id.to_string());
        let directed = !sender_is_fish
            && (m.quote_target_is_self
                || self
                    .matcher
                    .is_direct_address(&plain, &self_id, kind, &self.self_nickname));
        // M14: fish guard (density only; cooldown persistence is P4).
        if m.kind == Kind::Group && self.fish.enabled {
            let a = fish_guard::assess_fish_density(
                &Val::Arr(st.fish_window.clone()),
                now,
                &self.fish,
                "",
                &Val::str(m.conversation_id.to_string()),
            );
            let bypass = m.is_owner || (self.fish.bypass_direct_address && directed);
            if a.blocked && !bypass {
                return Decision::Blocked {
                    gate: "fishGuard",
                    detail: fish_guard::fish_guard_reason_text(&a.to_val(), now),
                };
            }
        }
        // M15: reopen after a closure.
        if let Some(r) = closure::reopen_closure(&st.closure, &Val::Undefined, now) {
            st.closure = r;
        }
        // First addressed line bootstraps. Cold group traffic does not.
        let at_self = pacing::segment_mentions_self(&m.segments, &m.self_id.to_string());
        let addressed = m.kind != Kind::Group || directed || at_self;
        if !st.bootstrap_sent && addressed {
            st.bootstrap_sent = true;
            return Decision::Wake {
                reason: "bootstrap".into(),
            };
        }
        let event = Val::obj()
            .with("self_id", m.self_id.to_string())
            .with("user_id", m.user_id.to_string())
            .with("message", m.segments.clone())
            .with(
                "sender",
                Val::obj().with("nickname", m.display_name.as_str()),
            );
        let reason = self.matcher.evaluate_wake_trigger_v2(
            &self.triggers,
            &event,
            kind,
            &plain,
            m.quote_target_is_self,
            false,
            &self.self_nickname,
            self.rng.as_mut(),
        );
        match reason {
            None => Decision::Ingest,
            Some(reason) if !st.bootstrap_sent && pacing::cold_bootstrap_skips(&reason) => {
                Decision::Ingest
            }
            Some(reason) if closure::closure_suppresses_wake(&st.closure, Some(&reason), now) => {
                Decision::Blocked {
                    gate: "closureCooldown",
                    detail: reason,
                }
            }
            Some(_reason) if !st.bootstrap_sent => {
                st.bootstrap_sent = true;
                Decision::Wake {
                    reason: "bootstrap".into(),
                }
            }
            Some(reason) => Decision::Wake { reason },
        }
    }
}

/// One log line for a decision (the skeleton's only output).
pub fn describe(key: &str, d: &Decision) -> String {
    match d {
        Decision::Drop { reason } => format!("[surf] {key} drop ({reason})"),
        Decision::Ingest => format!("[surf] {key} ingest (no wake)"),
        Decision::Blocked { gate, detail } => format!("[surf] {key} blocked by {gate}: {detail}"),
        Decision::Wake { reason } => {
            format!(
                "[surf] {key} wake ({reason}) — decided; agent loop runs after the batch window"
            )
        }
        Decision::Held { gate, detail } => format!("[surf] {key} held by {gate}: {detail}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::SeqRng;

    fn msg(kind: Kind, uid: i64, name: &str, text: &str) -> InboundMessage {
        InboundMessage {
            kind,
            conversation_id: 42,
            user_id: uid,
            self_id: 1,
            message_id: 0,
            display_name: name.into(),
            plain: text.into(),
            segments: Val::Arr(vec![]),
            is_owner: false,
            quote_target_is_self: false,
            sender_blocked: false,
        }
    }

    /// 只有 `Ingest` 是常态噪音，其余几种都是要看的动作。
    /// 变异：`is_chatter` 改成恒 `true`（或恒 `false`），本条红。
    #[test]
    fn only_ingest_is_chatter() {
        assert!(Decision::Ingest.is_chatter());
        for decision in [
            Decision::Drop { reason: "self" },
            Decision::Blocked {
                gate: "fishGuard",
                detail: "冷却".into(),
            },
            Decision::Wake {
                reason: "probability".into(),
            },
            Decision::Held {
                gate: "roleMode",
                detail: "命令".into(),
            },
        ] {
            assert!(!decision.is_chatter(), "{decision:?} 不该按 debug 记");
        }
    }

    #[test]
    fn decision_sequence() {
        let mut rt = SurfRuntime::new(
            &RolePack::yunxi(),
            Box::new(SeqRng::new(vec![0.9, 0.9, 0.01])),
        );
        let now = 1_793_000_000_000.0;
        let mut blocked = msg(Kind::Group, 10001, "甲", "hi");
        blocked.sender_blocked = true;
        assert_eq!(
            rt.on_message(&blocked, now),
            Decision::Drop {
                reason: "senderBlocked"
            }
        );
        assert_eq!(
            rt.on_message(&msg(Kind::Group, 1, "我", "x"), now),
            Decision::Drop { reason: "self" }
        );
        assert_eq!(
            rt.on_message(&msg(Kind::Group, 10001, "甲", "  "), now),
            Decision::Drop { reason: "empty" }
        );
        let first = rt.on_message(&msg(Kind::Group, 10001, "甲", "今天好热"), now);
        assert_eq!(first, Decision::Ingest);
        assert!(!rt.conversations.get("group:42").unwrap().bootstrap_sent);
        // probability draw 0.9 ≥ 0.05 → no wake, and it must not introduce her
        assert_eq!(
            rt.on_message(&msg(Kind::Group, 10002, "乙", "嗯嗯"), now),
            Decision::Ingest
        );
        assert_eq!(
            rt.on_message(&msg(Kind::Group, 10002, "乙", "芸汐在吗"), now),
            Decision::Wake {
                reason: "bootstrap".into()
            }
        );
        // probability draw 0.01 < 0.05 → probability wake
        assert_eq!(
            rt.on_message(&msg(Kind::Group, 10003, "丙", "随便聊聊"), now),
            Decision::Wake {
                reason: "probability".into()
            }
        );
        let mut p = msg(Kind::Private, 10001, "甲", "在干嘛");
        p.conversation_id = 10001;
        assert_eq!(
            rt.on_message(&p, now),
            Decision::Wake {
                reason: "bootstrap".into()
            }
        );
        assert_eq!(
            rt.on_message(&p, now),
            Decision::Wake {
                reason: "private".into()
            }
        );
    }

    #[test]
    fn closure_cooldown_suppresses_probability_only() {
        let mut rt = SurfRuntime::new(&RolePack::yunxi(), Box::new(SeqRng::new(vec![0.0])));
        let now = 1_793_000_000_000.0;
        assert!(matches!(
            rt.on_message(&msg(Kind::Group, 10001, "甲", "芸汐在吗"), now),
            Decision::Wake { .. }
        ));
        rt.conversations.get_mut("group:42").unwrap().closure = Val::obj()
            .with("at", now - 1000.0)
            .with("cooldownUntil", now + 600_000.0);
        assert_eq!(
            rt.on_message(&msg(Kind::Group, 10002, "乙", "随便"), now),
            Decision::Blocked {
                gate: "closureCooldown",
                detail: "probability".into()
            }
        );
    }

    #[test]
    fn fish_swarm_blocks_until_directed() {
        let mut rt = SurfRuntime::new(&RolePack::yunxi(), Box::new(SeqRng::new(vec![0.99; 32])));
        let now = 1_793_000_000_000.0;
        let names = ["咸鱼", "摸鱼", "鱿鱼", "肥鱼a", "小fish", "金鱼"];
        let mut last = Decision::Ingest;
        for (i, n) in names.iter().enumerate() {
            last = rt.on_message(
                &msg(Kind::Group, 20000 + i as i64, n, "水一条"),
                now + i as f64,
            );
        }
        assert!(
            matches!(
                last,
                Decision::Blocked {
                    gate: "fishGuard",
                    ..
                }
            ),
            "{last:?}"
        );
        let mut owner = msg(Kind::Group, 9, "主人", "芸汐在吗");
        owner.is_owner = true;
        assert!(matches!(
            rt.on_message(&owner, now + 10.0),
            Decision::Wake { .. }
        ));
    }
}
