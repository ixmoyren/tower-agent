//! `write` 工具（对应 pi `coding-agent` 的 `core/tools/write.ts`）。

use std::{
    path::Path,
    task::{Context, Poll},
};

use tokio_util::sync::CancellationToken;
use tower::{Layer, Service};
use tower_agent_provider::Arguments;
use tower_agent_runtime::{AgentError, ToolCallRequest, ToolResultStream};
use tower_agent_plugin_sdk::vfs::{Workspace, WriteOptions};

use super::{
    layer::ToolNotFound,
    queue::FileMutationQueue,
    support::{ToolFuture, error_result, once, text_result},
};

/// `write` 工具的选项。
#[derive(Debug, Clone, Default)]
pub struct WriteToolOptions {
    /// 覆盖写文件时使用的队列（默认每个工具实例一个）。
    pub queue: Option<FileMutationQueue>,
}

/// 创建/覆盖文件的工具。
#[derive(Clone)]
pub struct WriteTool {
    workspace: Workspace,
    queue: FileMutationQueue,
}

impl WriteTool {
    /// 用工作目录构造。
    pub fn new(cwd: impl AsRef<Path>) -> Self {
        Self::from_workspace(
            Workspace::local(cwd).expect("write tool: local workspace must be constructible"),
        )
    }

    /// 用已有工作区构造。
    #[must_use]
    pub fn from_workspace(workspace: Workspace) -> Self {
        Self::with_options(workspace, WriteToolOptions::default())
    }

    /// 用已有工作区与选项构造。
    pub fn with_options(workspace: Workspace, options: WriteToolOptions) -> Self {
        Self {
            workspace,
            queue: options.queue.unwrap_or_default(),
        }
    }

    /// 该工具使用的文件修改队列（用于跨工具共享的测试/诊断）。
    #[must_use]
    pub fn queue(&self) -> &FileMutationQueue {
        &self.queue
    }

    /// 工具名（pi `write`）。
    pub const NAME: &'static str = "write";

    /// 发给模型的工具描述。
    pub const DESCRIPTION: &'static str = "Write content to a file. Creates the file if it doesn't exist, \
         overwrites if it does. Automatically creates parent directories.";

    /// 参数的 JSON Schema。
    pub fn parameters() -> tower_agent_provider::JsonValue {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file to write (relative or absolute)"
                },
                "content": {
                    "type": "string",
                    "description": "Content to write to the file"
                }
            },
            "required": ["path", "content"]
        })
    }
}

impl Service<ToolCallRequest> for WriteTool {
    type Response = ToolResultStream;
    type Error = AgentError;
    type Future = ToolFuture;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: ToolCallRequest) -> Self::Future {
        let tool = self.clone();
        Box::pin(async move {
            let (path, content) = match parse_write_args(&request.tool_call.arguments) {
                Ok(parsed) => parsed,
                Err(message) => return Ok(once(error_result(message))),
            };
            let signal = request.signal.clone();
            let absolute = match tool.workspace.resolve(&path) {
                Ok(path) => path,
                Err(error) => {
                    return Ok(once(error_result(format!(
                        "Could not write to {path}: {error}."
                    ))));
                }
            };

            let result = tool
                .queue
                .run_vfs(&absolute, || async {
                    if cancelled(&signal) {
                        return error_result("Operation aborted");
                    }
                    if let Err(error) = tool
                        .workspace
                        .write_with(
                            &absolute,
                            content.as_bytes(),
                            WriteOptions {
                                create_parent: true,
                                overwrite: true,
                                atomic: true,
                                ..WriteOptions::default()
                            },
                        )
                        .await
                    {
                        return error_result(format!("Could not write to {path}: {error}."));
                    }
                    if cancelled(&signal) {
                        return error_result("Operation aborted");
                    }
                    text_result(format!("Successfully wrote to {path}"))
                })
                .await;
            Ok(once(result))
        })
    }
}

fn parse_write_args(args: &Arguments) -> Result<(String, String), String> {
    Ok((args.arg_str("path")?, args.arg_str("content")?))
}

fn cancelled(signal: &Option<CancellationToken>) -> bool {
    signal.as_ref().is_some_and(CancellationToken::is_cancelled)
}

/// 供测试与内部使用：直接构造一个 `write` 服务。
pub fn create_write_tool(cwd: impl AsRef<Path>) -> tower_agent_runtime::AgentTool {
    create_write_tool_with_workspace(
        Workspace::local(cwd).expect("write tool: local workspace must be constructible"),
    )
}

/// 用已有工作区构造 `write` 服务。
pub fn create_write_tool_with_workspace(workspace: Workspace) -> tower_agent_runtime::AgentTool {
    let tool = WriteTool::from_workspace(workspace);
    tower_agent_runtime::AgentTool::new(WriteTool::NAME, tool.layer(ToolNotFound))
        .label(WriteTool::NAME)
        .description(WriteTool::DESCRIPTION)
        .parameters(WriteTool::parameters())
}

/// 用已有工作区与共享修改队列构造 `write` 服务。
///
/// 让 `edit` 与 `write` 串行化到同一文件上，避免 read-modify-write 丢更新。
pub fn create_write_tool_with_queue(
    workspace: Workspace,
    queue: crate::FileMutationQueue,
) -> tower_agent_runtime::AgentTool {
    let tool = WriteTool::with_options(
        workspace,
        WriteToolOptions {
            queue: Some(queue),
        },
    );
    tower_agent_runtime::AgentTool::new(WriteTool::NAME, tool.layer(ToolNotFound))
        .label(WriteTool::NAME)
        .description(WriteTool::DESCRIPTION)
        .parameters(WriteTool::parameters())
}
