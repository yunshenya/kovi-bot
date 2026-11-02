// SPDX-License-Identifier: GPL-3.0-only
//! `surf`: a 1:1 port of surfcore's QQ social mechanisms (reserved2 engine,
//! closed-agent mode). P4 wires the inbound path (gates, wake decision, wake
//! prompt) through the Postgres stores. P5 runs the agent loop and queues
//! sends; the outbound pipeline is later.
//!
//! Portions derived from surfcore (MIT); see `NOTICE`.

pub mod admin_identity;
pub mod agent;
pub mod allowlist;
pub mod closure;
pub mod constants;
pub mod context_snapshot;
pub mod export;
pub mod fish_guard;
pub mod group_policy;
pub mod inbound;
pub mod journal;
pub mod js;
pub mod legacy;
pub mod md_to_plain;
pub mod memory_card;
pub mod memory_fold;
pub mod model_view;
pub mod persona;
pub mod persona_layers;
pub mod pg;
pub mod pricing;
pub mod purpose_engine;
pub mod qq_port;
pub mod rng;
pub mod role_card;
pub mod runtime;
pub mod send;
pub mod sensitive;
pub mod slang;
pub mod social;
pub mod sticker;
pub mod store;
pub mod token_budget;
pub mod token_guard;
pub mod tools;
pub mod turn_guard;
pub mod v2_wait;
pub mod wake_policy;
pub mod wake_prompt;
pub mod wake_trigger;
