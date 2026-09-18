//! 作为与投递：她做了什么，以及它能不能真的出去。
//!
//! 这一层回答三件事：**动作是什么**（[`action`]）、**怎么落出去**（[`delivery`]）、
//! **她的动作意图用什么词说**（[`intent`]）。
//!
//! `intent` 这个模块以前叫感知层的 `intent`——与宿主那次语义理解同名两义。P8 之后：
//! 语义理解归 [`crate::perception::intent`]，动作意图词汇表归这里。

pub mod action;
pub mod delivery;
pub mod intent;
