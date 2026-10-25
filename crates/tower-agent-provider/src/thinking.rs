//! 请求、assistant 消息与运行时状态共用的思考级别。

use serde::{Deserialize, Serialize};

/// pi 的 `ThinkingLevel`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ThinkingLevel {
    /// 最低思考预算。
    Minimal,
    /// 较低思考预算。
    Low,
    /// 中等思考预算。
    Medium,
    /// 较高思考预算。
    High,
    /// 很高思考预算。
    XHigh,
    /// 最高思考预算。
    Max,
}

/// pi 的 `ModelThinkingLevel`（`"off" | ThinkingLevel`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ModelThinkingLevel {
    /// 关闭思考。
    Off,
    /// 使用选定的思考级别。
    Level(ThinkingLevel),
}
