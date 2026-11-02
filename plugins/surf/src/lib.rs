// SPDX-License-Identifier: GPL-3.0-only
//! `surf`: a 1:1 port of surfcore's QQ social mechanisms (reserved2 engine,
//! closed-agent mode). Pure logic only (P0/P1); not wired into the runtime.
//!
//! Portions derived from surfcore (MIT); see `NOTICE`.

pub mod closure;
pub mod constants;
pub mod context_snapshot;
pub mod fish_guard;
pub mod group_policy;
pub mod js;
pub mod legacy;
pub mod md_to_plain;
pub mod memory_card;
pub mod model_view;
pub mod persona;
pub mod persona_layers;
pub mod pg;
pub mod purpose_engine;
pub mod rng;
pub mod role_card;
pub mod runtime;
pub mod send;
pub mod sensitive;
pub mod store;
pub mod token_budget;
pub mod token_guard;
pub mod turn_guard;
pub mod v2_wait;
pub mod wake_policy;
pub mod wake_trigger;
