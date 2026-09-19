//! 行为层：她决定做什么，以及动作如何被宿主落地。
//!
//! 这一层回答三件事：**动作是什么**（[`types`]）、**怎么落出去**（[`delivery`]）、
//! **她的动作意图用什么词说**（[`intent`]）。
//!
//! `intent` 这个模块以前叫感知层的 `intent`——与宿主那次语义理解同名两义。P8 之后：
//! 语义理解归 [`crate::perception::intent`]，动作意图词汇表归这里。

pub mod delivery;
pub mod intent;
pub mod types;

// Compatibility path for callers that used `action::action` before the canonical leaf was named.
pub use types as action;
