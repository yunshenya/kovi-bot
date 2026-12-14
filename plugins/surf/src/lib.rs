// SPDX-License-Identifier: GPL-3.0-only
//! `surf`: a 1:1 port of surfcore's QQ social mechanisms (reserved2 engine,
//! closed-agent mode). P4 wires the inbound path. P5 runs the agent loop.
//! P6 drains held sends on the caller's OneBot port and parks
//! `qq_wait_for_messages` instead of sleeping inside the session lock.
//! P7 runs the background passes (purpose, reminders, slang candidates,
//! memory maintenance, history catch-up) only when the caller sets
//! `HostCfg::background`. P8 adds the gray-rollout stage and config stamps.
//! The legacy engine was retired on 2026-11-03; surf is the only engine.
//!
//! Portions derived from surfcore (MIT); see `NOTICE`.

pub mod admin_identity;
pub mod agent;
pub mod allowlist;
pub mod blog;
pub mod chat_turns;
pub mod closure;
pub mod config_stamps;
pub mod constants;
pub mod debounce;
pub mod deep_memory;
mod experiences;
pub mod export;
pub mod fish_guard;
pub mod forward_view;
pub mod greeting;
pub mod group_policy;
pub mod history;
pub mod inbound;
pub mod journal;
pub mod js;
pub mod loops;
pub mod mc;
pub mod md_to_plain;
pub mod memory_card;
pub mod memory_fold;
pub mod model_view;
pub mod outbound;
pub mod outreach;
pub mod pacing;
pub mod persona;
pub mod persona_layers;
pub mod pg;
pub mod plan;
pub mod pricing;
pub mod purpose_engine;
pub mod qq_port;
pub mod reply_budget;
pub mod rng;
pub mod role_card;
pub mod rollout;
pub mod runtime;
pub mod schedule;
pub mod search;
pub mod send;
pub mod sensitive;
pub mod slang;
pub mod social;
mod social_state;
pub mod spark;
pub mod sticker;
pub mod store;
pub mod threat_intel;
pub mod token_guard;
pub mod tools;
pub mod turn_guard;
mod turn_policy;
pub mod typing;
mod typo;
pub mod v2_wait;
pub mod wake_policy;
pub mod wake_prompt;
pub mod wake_trigger;
pub(crate) mod workshop_chat;
