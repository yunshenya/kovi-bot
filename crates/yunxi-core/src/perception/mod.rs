//! 知觉与注意：这一轮发生了什么、有多扎眼、接哪一件。
//!
//! v2 的链是 `event → intent → attention → 上下文`。三格在代码里各是什么，写清在这里：
//!
//! - [`event`]：**事件与外部输入**。世界事件、宿主声明、节拍、工具结果——它们自带作用域与优先级。
//! - [`intent`]：**宿主那次语义理解的结果**（`InteractionCues`：语气、感谢、有没有在答她的话）。
//!   这是这一层唯一的"理解"来源，而它是**宿主产出的**——Core 不为此再调一次模型
//!   （代价与边界见方案文档 P8：Core 自己识别意图会新增一次模型调用，且要与"模型只决定
//!   如何表达"那条边界重新划界）。
//! - [`interpretation`]：**解释后事件**——`intent` 回答"什么语气"，它回答"这句话在做什么、
//!   对着谁、谁判的、多大把握"。主链因此是 `event → interpretation → attention → 上下文`，
//!   而"谁判的"与"多大把握"两格是散装布尔表达不出来的。
//! - [`attention`]：**注意判定**。只答"有多扎眼、用哪个档位处理"，不调模型。
//!
//! 三个"会话/频道"概念在这里一次分清：**平台频道**是 [`crate::ConversationKind`] 与平台
//! 适配器的 `PlatformId`（传输属性），**当前会话上下文**是 [`crate::ConversationSnapshot`]
//! （她自己的工作状态），**解释结果**是 [`interpretation`]（这条消息的语义）。
//!
//! 另有一个同名但不是这一层的东西：[`crate::action::intent`] 是**动作意图词汇表**
//! （`CognitiveIntent`，规划输出、被动作层校验）。两者以前同名两义，P8 把它们分开归位。

pub mod attention;
pub mod event;
pub mod intent;
pub mod interpretation;
