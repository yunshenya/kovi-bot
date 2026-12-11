// SPDX-License-Identifier: GPL-3.0-only
//! surf 与宿主之间唯一的接缝。
//!
//! surf 只允许从这里取宿主的 LLM 客户端、发送通道、视觉类型和黑名单判定。
//! 这条规则让"删掉 legacy 引擎"变成机械操作：surf 不再直接
//! `use crate::model::…` / `use crate::yunxi::…`，删 `model/` 与 `yunxi/`
//! 时只需要改这个目录里的实现，不必再翻 surf 的调用点。
//!
//! 现在多数条目还是转发；每搬走一块，转发就少一条。

pub(crate) mod blog;
pub(crate) mod browser;
pub(crate) mod douyin_spark;
pub(crate) mod llm;
pub(crate) mod mc;
pub(crate) mod qzone;
pub(crate) mod search;
pub(crate) mod threat_intel;
pub(crate) mod transport;
pub(crate) mod vision;
