//! `command` 工具：把 SDK 的 `command` 能力（coreutils 风格命令集）直接暴露给模型。
//!
//! 这是「插件直接使用 SDK 能力」的样板：工具本身**不实现**任何命令语义，只是把
//! [`tower_agent_plugin_sdk::command::Toolbox`] 包成一个 `AgentTool`——
//!
//! - 命令跑在宿主进程内、只经 `Workspace` 访问文件（挂载、只读、配额、审计、路径锁全部生效）；
//! - 不 spawn 进程、不经过 shell，因此没有引号/管道/重定向的注入面；
//! - 需要管道组合时用 `codemode` 的 `exec()`，或在脚本里多次调用本工具。

use std::{
    path::Path,
    task::{Context, Poll},
};

use tokio_util::sync::CancellationToken;
use tower::{Layer, Service};
use tower_agent_plugin_sdk::{
    command::{Toolbox, builtin_names},
    vfs::Workspace,
};
use tower_agent_provider::{Arguments, JsonValue};
use tower_agent_runtime::{AgentError, AgentToolResult, ToolCallRequest, ToolResultStream};

use super::{
    layer::ToolNotFound,
    support::{ToolFuture, error_result, once, text_result},
    truncate::{
        DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, TruncationOptions, format_size, truncate_head,
    },
};

/// 单条命令的默认超时（毫秒）。
const DEFAULT_TIMEOUT_MS: u64 = 30_000;

/// 执行一条命令的工具。
#[derive(Clone)]
pub struct CommandTool {
    workspace: Workspace,
}

impl CommandTool {
    /// 用工作目录构造。
    pub fn new(cwd: impl AsRef<Path>) -> Self {
        Self::from_workspace(
            Workspace::local(cwd).expect("command tool: local workspace must be constructible"),
        )
    }

    /// 用已有工作区构造。
    #[must_use]
    pub fn from_workspace(workspace: Workspace) -> Self {
        Self { workspace }
    }

    /// 工具名。
    pub const NAME: &'static str = "command";

    /// 发给模型的工具描述。
    pub fn description() -> String {
        let names = builtin_names();
        format!(
            "Run ONE coreutils-style command inside the workspace (no shell, no pipes). \
             Args are passed verbatim as argv. Commands ({}) : {}.\n\
             The command only sees the workspace VFS, so mounts, read-only mounts and quotas apply. \
             stdout/stderr are truncated to {DEFAULT_MAX_LINES} lines or {}KB (whichever is hit first). \
             A non-zero exit code is reported as a tool error with the command's stderr.",
            names.len(),
            names.join(" "),
            DEFAULT_MAX_BYTES / 1024
        )
    }

    /// 参数的 JSON Schema。
    pub fn parameters() -> JsonValue {
        serde_json::json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Command name, e.g. \"cat\", \"grep\", \"sed\", \"cp\"."
                },
                "args": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Command arguments (argv without the command name). Shell syntax is NOT interpreted."
                },
                "stdin": {
                    "type": "string",
                    "description": "Optional standard input fed to the command."
                },
                "cwd": {
                    "type": "string",
                    "description": "Working directory as a virtual path (default: workspace root)."
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Wall-clock timeout in milliseconds (default 30000)."
                }
            },
            "required": ["name"]
        })
    }

    async fn execute(
        &self,
        args: &Arguments,
        signal: &Option<CancellationToken>,
    ) -> AgentToolResult {
        let name = match args.opt_str("name") {
            Ok(Some(name)) if !name.trim().is_empty() => name,
            Ok(_) => return error_result("Missing required argument: name"),
            Err(message) => return error_result(message),
        };
        let argv: Vec<String> = match args.opt_str_array("args") {
            Ok(values) => values.unwrap_or_default(),
            Err(message) => return error_result(message),
        };
        let stdin = match args.opt_str("stdin") {
            Ok(value) => value.unwrap_or_default(),
            Err(message) => return error_result(message),
        };
        let cwd = match args.opt_str("cwd") {
            Ok(value) => value,
            Err(message) => return error_result(message),
        };
        let timeout_ms = match args.opt_u64("timeout_ms") {
            Ok(value) => value.unwrap_or(DEFAULT_TIMEOUT_MS),
            Err(message) => return error_result(message),
        };

        if signal.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return error_result("Operation aborted");
        }

        let toolbox = Toolbox::new(self.workspace.clone());
        let output = match toolbox
            .exec_with_timeout(
                &name,
                &argv,
                stdin.as_bytes(),
                cwd.as_deref(),
                Some(std::time::Duration::from_millis(timeout_ms)),
            )
            .await
        {
            Ok(output) => output,
            Err(error) => return error_result(format!("{name}: {error}")),
        };

        let stdout = truncate_head(
            &String::from_utf8_lossy(&output.stdout),
            TruncationOptions::default(),
        );
        let stderr = truncate_head(
            &String::from_utf8_lossy(&output.stderr),
            TruncationOptions::default(),
        );

        let mut text = stdout.content.clone();
        if !stderr.content.trim().is_empty() {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&stderr.content);
        }
        let truncated = stdout.truncated || stderr.truncated;
        if truncated {
            text.push_str(&format!(
                "\n\n[output truncated to {DEFAULT_MAX_LINES} lines / {}KB]",
                format_size(DEFAULT_MAX_BYTES)
            ));
        }
        if text.is_empty() {
            text.push_str("(no output)");
        }

        let mut result = text_result(text);
        result.details = Some(serde_json::json!({
            "code": output.code,
            "truncated": truncated,
            "stdout": stdout.truncated.then(|| super::support::truncation_json(&stdout)),
            "stderr": stderr.truncated.then(|| super::support::truncation_json(&stderr)),
        }));
        if output.code != 0 {
            result.is_error = true;
        }
        result
    }
}

impl Service<ToolCallRequest> for CommandTool {
    type Response = ToolResultStream;
    type Error = AgentError;
    type Future = ToolFuture;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: ToolCallRequest) -> Self::Future {
        let tool = self.clone();
        Box::pin(async move {
            Ok(once(
                tool.execute(&request.tool_call.arguments, &request.signal)
                    .await,
            ))
        })
    }
}

/// 构造 `command` 工具。
pub fn create_command_tool(cwd: impl AsRef<Path>) -> tower_agent_runtime::AgentTool {
    create_command_tool_with_workspace(
        Workspace::local(cwd).expect("command tool: local workspace must be constructible"),
    )
}

/// 用已有工作区构造 `command` 工具。
pub fn create_command_tool_with_workspace(workspace: Workspace) -> tower_agent_runtime::AgentTool {
    let tool = CommandTool::from_workspace(workspace);
    tower_agent_runtime::AgentTool::new(CommandTool::NAME, tool.layer(ToolNotFound))
        .label(CommandTool::NAME)
        .description(CommandTool::description())
        .parameters(CommandTool::parameters())
}
