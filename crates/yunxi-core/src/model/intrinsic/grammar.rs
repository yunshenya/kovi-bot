//! Intrinsic 推理引擎与后端映射共享的决策、工具契约。

use crate::executive::arbiter::ToolParameter;
use crate::executive::plan::DecisionDisposition;

/// 宿主这一轮声明的工具，以及它的参数契约。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrammarTool {
    pub name: String,
    pub params: Vec<ToolParameter>,
}

impl GrammarTool {
    /// 从能力清单里挑出**声明了参数契约**的工具。
    ///
    /// 没声明参数契约的工具不进入模型可用的参数清单。
    #[must_use]
    pub fn declared(descriptors: &[crate::ActionDescriptor]) -> Vec<Self> {
        descriptors
            .iter()
            .filter(|descriptor| !descriptor.params.is_empty())
            .filter_map(|descriptor| {
                let name = descriptor.tool.clone()?;
                Some(Self {
                    name,
                    params: descriptor.params.clone(),
                })
            })
            .collect()
    }
}

/// 推理引擎返回的类型化决策草稿。
///
/// 它还不是 [`crate::DecisionPlan`]：正文、工具、目标和参数的语义由后端映射时校验。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DecisionDraft {
    pub disposition: Option<DecisionDisposition>,
    pub text: Option<String>,
    pub reason: Option<String>,
    pub tool: Option<String>,
    pub goal: Option<String>,
    /// 选定工具的参数，按声明顺序在映射时重排。
    pub arguments: Vec<(String, String)>,
}
