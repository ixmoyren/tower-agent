//! 与具体解释器无关的 codemode 契约。
//!
//! monty/Python 与 JavaScript 解释器向脚本暴露相同的能力面。本模块定义这套共享
//! 词汇，同时不依赖任一具体解释器或 Wasmtime。

use std::{fmt, str::FromStr};

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;

mod engine;
mod hook;
mod prompt;
mod runtime;
mod session;
pub mod storage;

pub use engine::{EngineSelection, ScriptMetadata};
pub use hook::{
    ScriptHookError, ScriptHookEvent, ScriptHookHandler, ScriptHookRegistry, ScriptHookResult,
};
pub use prompt::{
    PromptBuilder, PromptDocument, PromptLimits, PromptMount, PromptMountMode, PromptOptions,
};
pub use runtime::{
    CodemodeExecutor, CodemodeRegistry, CodemodeRequest, CodemodeResult, InterpreterDescriptor,
    ScriptInterpreter, ScriptMode, ScriptRuntimeError, describe_interpreters,
};
pub use session::{
    Mount, SessionRoot, clear_session_in, default_session_dir, list_sessions_in,
    session_name_is_valid, sessions_root, sessions_root_in,
};
pub use storage::{SCRIPT_NAMESPACE, ScriptRecord, ScriptStore, script_namespace};

/// 装箱的能力操作。
pub type CapabilityFuture<'a, T> = BoxFuture<'a, Result<T, CapabilityError>>;

/// 执行 codemode 脚本所使用的语言。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptLanguage {
    /// monty Python 子集解释器。
    Monty,
    /// JavaScript 解释器。
    #[default]
    #[serde(rename = "javascript", alias = "js")]
    JavaScript,
}

impl ScriptLanguage {
    /// 返回稳定的协议名称。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Monty => "monty",
            Self::JavaScript => "javascript",
        }
    }

    /// 解析配置和脚本元数据接受的语言名称。
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "monty" | "python" => Some(Self::Monty),
            "javascript" | "js" => Some(Self::JavaScript),
            _ => None,
        }
    }
}

impl fmt::Display for ScriptLanguage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for ScriptLanguage {
    type Err = ParseScriptLanguageError;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::parse(name).ok_or_else(|| ParseScriptLanguageError(name.to_owned()))
    }
}

/// 未知的脚本语言名称。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown script language `{0}`")]
pub struct ParseScriptLanguageError(String);

/// 脚本可以使用的能力。
///
/// 每项能力恰好对应一个权限开关。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// 运行 `tower-agent-command` 命令集。
    Exec,
    /// 访问已挂载的脚本文件系统。
    Fs,
    /// 通过 scoped vfs 能力访问插件工作区。
    Vfs,
    /// 调用或列出宿主工具。
    Tools,
    /// 注册或注销宿主工具。
    RegisterTools,
    /// 注册工具生命周期 Hook。
    Hooks,
    /// 注册斜杠命令（`register_command`）。与 `command`（coreutils 命令集）无关。
    SlashCommands,
    /// 贡献 UI 状态。
    Ui,
    /// 读写脚本私有状态并输出日志。
    State,
}

impl Capability {
    /// 按稳定顺序列出全部能力。
    pub const ALL: [Self; 9] = [
        Self::Exec,
        Self::Fs,
        Self::Vfs,
        Self::Tools,
        Self::RegisterTools,
        Self::Hooks,
        Self::SlashCommands,
        Self::Ui,
        Self::State,
    ];

    /// 返回稳定的协议名称。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Exec => "exec",
            Self::Fs => "fs",
            Self::Vfs => "vfs",
            Self::Tools => "tools",
            Self::RegisterTools => "register_tools",
            Self::Hooks => "hooks",
            Self::SlashCommands => "slash_commands",
            Self::Ui => "ui",
            Self::State => "state",
        }
    }

    /// 根据协议名称解析能力。
    pub fn from_name(name: &str) -> Result<Self, CapabilityError> {
        match name {
            "exec" => Ok(Self::Exec),
            "fs" => Ok(Self::Fs),
            "vfs" => Ok(Self::Vfs),
            "tools" => Ok(Self::Tools),
            "register_tools" => Ok(Self::RegisterTools),
            "hooks" => Ok(Self::Hooks),
            "slash_commands" => Ok(Self::SlashCommands),
            "ui" => Ok(Self::Ui),
            "state" => Ok(Self::State),
            _ => Err(CapabilityError::UnknownCapability {
                name: name.to_owned(),
            }),
        }
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for Capability {
    type Err = CapabilityError;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::from_name(name)
    }
}

/// 单个 codemode 脚本的权限开关。
///
/// 只有对应开关启用时，脚本才能使用某项能力。实际文件系统写入范围仍由挂载决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ScriptPermissions {
    /// 允许运行 `tower-agent-command` 命令集。
    pub exec: bool,
    /// 允许通过挂载能力面执行文件系统操作。
    pub fs: bool,
    /// 允许通过 scoped vfs 能力访问工作区。
    pub vfs: bool,
    /// 允许 `tool_call` 和 `tool_list`。
    pub tools: bool,
    /// 允许 `tool_register` 和 `tool_unregister`。
    pub register_tools: bool,
    /// 允许注册工具生命周期 Hook。
    pub hooks: bool,
    /// 允许注册 agent 命令。
    pub slash_commands: bool,
    /// 允许贡献 UI。
    pub ui: bool,
    /// 允许访问私有状态并输出日志。
    pub state: bool,
}

impl ScriptPermissions {
    /// 启用全部能力的权限配置，与历史 monty 默认值一致。
    #[must_use]
    pub const fn allow_all() -> Self {
        Self {
            exec: true,
            fs: true,
            vfs: true,
            tools: true,
            register_tools: true,
            hooks: true,
            slash_commands: true,
            ui: true,
            state: true,
        }
    }

    /// 拒绝全部能力的权限配置。
    #[must_use]
    pub const fn deny_all() -> Self {
        Self {
            exec: false,
            fs: false,
            vfs: false,
            tools: false,
            register_tools: false,
            hooks: false,
            slash_commands: false,
            ui: false,
            state: false,
        }
    }

    /// 返回 `capability` 是否已启用。
    #[must_use]
    pub const fn allows(self, capability: Capability) -> bool {
        match capability {
            Capability::Exec => self.exec,
            Capability::Fs => self.fs,
            Capability::Vfs => self.vfs,
            Capability::Tools => self.tools,
            Capability::RegisterTools => self.register_tools,
            Capability::Hooks => self.hooks,
            Capability::SlashCommands => self.slash_commands,
            Capability::Ui => self.ui,
            Capability::State => self.state,
        }
    }

    /// 设置一个权限开关，并返回值是否发生变化。
    pub fn set(&mut self, capability: Capability, enabled: bool) -> bool {
        let slot = match capability {
            Capability::Exec => &mut self.exec,
            Capability::Fs => &mut self.fs,
            Capability::Vfs => &mut self.vfs,
            Capability::Tools => &mut self.tools,
            Capability::RegisterTools => &mut self.register_tools,
            Capability::Hooks => &mut self.hooks,
            Capability::SlashCommands => &mut self.slash_commands,
            Capability::Ui => &mut self.ui,
            Capability::State => &mut self.state,
        };
        let changed = *slot != enabled;
        *slot = enabled;
        changed
    }

    /// 检查授权；被拒绝时返回脚本可见的结构化错误。
    pub fn authorize(self, capability: Capability) -> Result<(), CapabilityError> {
        if self.allows(capability) {
            Ok(())
        } else {
            Err(CapabilityError::Unauthorized { capability })
        }
    }

    /// 按稳定顺序返回全部已启用能力。
    #[must_use]
    pub fn enabled(self) -> Vec<Capability> {
        Capability::ALL
            .into_iter()
            .filter(|capability| self.allows(*capability))
            .collect()
    }
}

impl Default for ScriptPermissions {
    fn default() -> Self {
        Self::allow_all()
    }
}

/// 可序列化回脚本的结构化能力失败。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CapabilityError {
    /// 脚本没有所需权限。
    #[error("capability `{capability}` is not permitted")]
    Unauthorized {
        /// 被拒绝的能力。
        capability: Capability,
    },
    /// 请求的能力名不属于共享能力面。
    #[error("unknown capability `{name}`")]
    UnknownCapability {
        /// 脚本提供的未识别名称。
        name: String,
    },
    /// 解释器或宿主执行能力失败。
    #[error("engine error in `{capability}`: {message}")]
    Engine {
        /// 正在执行的能力。
        capability: Capability,
        /// 可返回给脚本的诊断信息。
        message: String,
    },
    /// 能力执行超过截止时间。
    #[error("capability `{capability}` timed out after {timeout_ms} ms")]
    Timeout {
        /// 正在执行的能力。
        capability: Capability,
        /// 已经超时的截止时间。
        timeout_ms: u64,
    },
    /// 能力执行已被取消。
    #[error("capability `{capability}` was cancelled")]
    Cancelled {
        /// 被取消的能力。
        capability: Capability,
    },
    /// 请求不符合能力契约。
    #[error("invalid request for `{capability}`: {message}")]
    InvalidRequest {
        /// 正在调用的能力。
        capability: Capability,
        /// 请求被拒绝的原因。
        message: String,
    },
}

/// 调用 `exec` 能力时的选项。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExecOptions {
    /// 传给命令的标准输入。
    pub stdin: Option<String>,
    /// 可选的单命令超时时间，单位为毫秒。
    pub timeout_ms: Option<u64>,
    /// 脚本文件系统内的工作目录。
    pub cwd: Option<String>,
}

/// `tower-agent-command` 命令的执行结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecResult {
    /// 进程退出码。
    pub code: i32,
    /// 按 UTF-8 解码的标准输出。
    pub stdout: String,
    /// 按 UTF-8 解码的标准错误。
    pub stderr: String,
}

/// `fs_read_dir` 返回条目的类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FsEntryKind {
    /// 普通文件。
    File,
    /// 目录。
    Directory,
    /// 符号链接。
    Symlink,
    /// 平台特定的条目类型。
    Other,
}

/// `fs_read_dir` 返回的一个目录条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsEntry {
    /// 相对于所列目录的条目名称。
    pub name: String,
    /// 条目类型。
    pub kind: FsEntryKind,
}

/// codemode 脚本可见的工具。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDescriptor {
    /// `tool_call` 使用的工具名。
    pub name: String,
    /// 面向用户的描述。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// 工具参数的 JSON Schema。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameters: Option<Value>,
    /// 工具结果的 JSON Schema。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
}

/// 脚本请求的工具注册。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolRegistration {
    /// 公开的工具元数据。
    pub tool: ToolDescriptor,
    /// 实现该工具的脚本回调在解释器内的标识。
    pub handler: String,
}

/// 脚本贡献的状态消息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiPanel {
    /// 稳定的面板标识。
    pub id: String,
    /// 面板标题。
    pub title: String,
    /// 与渲染器无关的面板内容。
    pub content: Value,
}

/// 共享 `log` 能力使用的日志级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    /// 诊断细节。
    Debug,
    /// 普通信息。
    Info,
    /// 可恢复的问题。
    Warn,
    /// 操作失败。
    Error,
}

/// 向两个脚本解释器暴露的宿主能力。
///
/// 实现必须是对象安全的，使解释器可以持有 `Arc<dyn CapabilitySurface>`。
/// 实现执行副作用前必须通过 [`CapabilitySurface::authorize`] 校验每项操作。
pub trait CapabilitySurface: Send + Sync + 'static {
    /// 返回附加到脚本的权限。
    fn permissions(&self) -> ScriptPermissions;

    /// 按稳定顺序返回已启用能力。
    fn capabilities(&self) -> Vec<Capability> {
        self.permissions().enabled()
    }

    /// 根据该能力面的权限集授权一项能力。
    fn authorize(&self, capability: Capability) -> Result<(), CapabilityError> {
        self.permissions().authorize(capability)
    }

    /// 运行 `tower-agent-command` 命令集。
    fn exec(
        &self,
        name: &str,
        args: Vec<String>,
        options: ExecOptions,
    ) -> CapabilityFuture<'_, ExecResult>;

    /// 以字节形式读取文件。
    fn fs_read(&self, path: &str) -> CapabilityFuture<'_, Vec<u8>>;

    /// 将字节写入文件。
    fn fs_write(&self, path: &str, contents: Vec<u8>) -> CapabilityFuture<'_, ()>;

    /// 列出目录内容。
    fn fs_read_dir(&self, path: &str) -> CapabilityFuture<'_, Vec<FsEntry>>;

    /// 检查路径是否存在。
    fn fs_exists(&self, path: &str) -> CapabilityFuture<'_, bool>;

    /// 创建目录。
    fn fs_mkdir(&self, path: &str, recursive: bool) -> CapabilityFuture<'_, ()>;

    /// 删除文件或目录。
    fn fs_remove(&self, path: &str, recursive: bool) -> CapabilityFuture<'_, ()>;

    /// 调用宿主工具并返回 JSON 结果。
    fn tool_call(&self, name: &str, args: Value) -> CapabilityFuture<'_, Value>;

    /// 列出脚本可见的宿主工具。
    fn tool_list(&self) -> CapabilityFuture<'_, Vec<ToolDescriptor>>;

    /// 注册脚本提供的宿主工具。
    fn tool_register(&self, registration: ToolRegistration) -> CapabilityFuture<'_, ()>;

    /// 注销脚本提供的宿主工具。
    fn tool_unregister(&self, name: &str) -> CapabilityFuture<'_, ()>;

    /// 读取脚本私有状态值。
    fn state_get(&self, key: &str) -> CapabilityFuture<'_, Option<Value>>;

    /// 写入脚本私有状态值。
    fn state_set(&self, key: &str, value: Value) -> CapabilityFuture<'_, ()>;

    /// 输出一条脚本日志。
    fn log(&self, level: LogLevel, message: &str) -> CapabilityFuture<'_, ()>;

    /// 更新简短状态行。
    fn ui_status(&self, message: &str) -> CapabilityFuture<'_, ()>;

    /// 设置或替换 UI 面板。
    fn ui_panel(&self, panel: UiPanel) -> CapabilityFuture<'_, ()>;

    /// 清除脚本贡献的 UI 状态。
    fn ui_clear(&self) -> CapabilityFuture<'_, ()>;

    /// 安装与渲染器无关的自定义工具渲染器。
    fn ui_tool_render(&self, tool: &str, renderer: Value) -> CapabilityFuture<'_, ()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_matrix_gates_each_capability_independently() {
        for granted in Capability::ALL {
            let mut permissions = ScriptPermissions::deny_all();
            assert!(permissions.set(granted, true));

            for capability in Capability::ALL {
                assert_eq!(
                    permissions.allows(capability),
                    capability == granted,
                    "unexpected gate for {capability}"
                );
            }
        }
    }

    #[test]
    fn denied_capability_returns_structured_error() {
        let error = ScriptPermissions::deny_all()
            .authorize(Capability::Exec)
            .expect_err("exec must be denied");

        assert_eq!(
            error,
            CapabilityError::Unauthorized {
                capability: Capability::Exec
            }
        );
    }

    #[test]
    fn unknown_capability_returns_structured_error() {
        let error = Capability::from_name("network").expect_err("network is not shared");

        assert_eq!(
            error,
            CapabilityError::UnknownCapability {
                name: "network".to_owned()
            }
        );
    }

    #[test]
    fn capability_errors_round_trip_through_script_json() {
        let errors = [
            CapabilityError::Unauthorized {
                capability: Capability::Fs,
            },
            CapabilityError::UnknownCapability {
                name: "network".to_owned(),
            },
            CapabilityError::Engine {
                capability: Capability::Tools,
                message: "tool failed".to_owned(),
            },
            CapabilityError::Timeout {
                capability: Capability::Exec,
                timeout_ms: 30_000,
            },
            CapabilityError::Cancelled {
                capability: Capability::Hooks,
            },
            CapabilityError::InvalidRequest {
                capability: Capability::Ui,
                message: "panel id is empty".to_owned(),
            },
        ];

        for error in errors {
            let json = serde_json::to_value(&error).expect("serialize capability error");
            let decoded =
                serde_json::from_value::<CapabilityError>(json).expect("deserialize error");
            assert_eq!(decoded, error);
        }
    }

    #[test]
    fn surface_is_object_safe() {
        fn accepts_surface(_: &dyn CapabilitySurface) {}

        let _ = accepts_surface;
    }

    #[test]
    fn language_wire_names_accept_js_alias() {
        assert_eq!(
            "js".parse::<ScriptLanguage>().expect("parse js"),
            ScriptLanguage::JavaScript
        );
        assert_eq!(
            serde_json::from_str::<ScriptLanguage>("\"js\"").expect("deserialize js"),
            ScriptLanguage::JavaScript
        );
        assert_eq!(ScriptLanguage::JavaScript.to_string(), "javascript");
    }
}
