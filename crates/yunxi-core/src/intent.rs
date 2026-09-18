//! `intent` 的旧路径转口。
//!
//! 这个模块以前装的是**动作意图词汇表**（`CognitiveIntent`）。P8 把两个"intent"分开：
//! 语义理解归 [`crate::perception::intent`]，动作意图词汇表归 [`crate::act::intent`]——
//! 也就是本转口指向的地方。旧路径 `crate::intent::*` 照旧可用。

pub use crate::act::intent::*;
