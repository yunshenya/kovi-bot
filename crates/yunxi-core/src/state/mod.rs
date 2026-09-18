//! 认知状态层：她此刻是什么状态。
//!
//! v2 把这一层画成一个聚合 `cognitive_state { affect · relation · attention · working_memory }`，
//! 本模块就是那个聚合的家：
//!
//! - [`cognitive`]——聚合本体：情绪、关系、注意、负载、按会话的工作状态、按任务的工作记忆；
//! - [`working`]——跨会话的工作状态（谁在说什么、话题、版本），聚合里的 `working` 字段就是它；
//! - [`working_memory`]——**任务内**试过什么、要做什么，任务终态即丢；
//! - [`tick`]——她自己的钟（一拍能花多少、什么时候该想）；
//! - [`transition`]——**唯一的状态写入口**：提案与预测误差都在那里折成状态差分。
//!
//! 两条边界写在这里，因为它们最容易被搞混：
//!
//! 1. **聚合是这一轮的工作副本，端口才是持久化的 owner。** 运行时每轮把端口里的当前值
//!    注水进来（`hydrate_affect` / `hydrate_relation`），让这一批变化经同一条主干落到副本上，
//!    再整份写回。所以"状态属于谁"不是靠一个复合键表达的，而是靠**注水的那一份是谁的**。
//! 2. **按会话与按人是两件事。** 工作状态内部按 `ConversationId` 分桶（群聊与私聊互不串味），
//!    关系是按人的（群聊里常常没有"当前对话对象"，所以它是 `Option`）。把两者压成一个键
//!    会同时丢掉这两句里的信息。

pub mod affect;
pub mod cognitive;
pub mod interaction;
pub mod relation;
pub mod tick;
pub mod transition;
pub mod working;
pub mod working_memory;
