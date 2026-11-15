//! `ls` 工具（对应 pi `coding-agent` 的 `core/tools/ls.ts`）。

use std::{
    path::Path,
    task::{Context, Poll},
};

use tokio_util::sync::CancellationToken;
use tower::{Layer, Service};
use tower_agent_provider::Arguments;
use tower_agent_runtime::{AgentError, AgentToolResult, ToolCallRequest, ToolResultStream};
use tower_agent_plugin_sdk::vfs::{VfsKind, Workspace};

use super::{
    layer::ToolNotFound,
    support::{ToolFuture, error_result, once, text_result},
    truncate::{DEFAULT_MAX_BYTES, TruncationOptions, format_size, truncate_head},
};

/// 默认最大条目数（pi `DEFAULT_LIMIT`）。
const DEFAULT_LIMIT: u64 = 500;

/// 列目录工具。
#[derive(Clone)]
pub struct LsTool {
    workspace: Workspace,
}

impl LsTool {
    /// 用工作目录构造。
    pub fn new(cwd: impl AsRef<Path>) -> Self {
        Self::from_workspace(
            Workspace::local(cwd).expect("ls tool: local workspace must be constructible"),
        )
    }

    /// 用已有工作区构造。
    #[must_use]
    pub fn from_workspace(workspace: Workspace) -> Self {
        Self { workspace }
    }

    /// 工具名。
    pub const NAME: &'static str = "ls";

    /// 发给模型的工具描述（与 pi 一致）。
    pub fn description() -> String {
        format!(
            "List directory contents. Returns entries sorted alphabetically, with '/' suffix for \
             directories. Includes dotfiles. Output is truncated to {DEFAULT_LIMIT} entries or {}KB \
             (whichever is hit first).",
            DEFAULT_MAX_BYTES / 1024
        )
    }

    /// 参数的 JSON Schema。
    pub fn parameters() -> tower_agent_provider::JsonValue {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Directory to list (default: current directory)" },
                "limit": { "type": "number", "description": "Maximum number of entries to return (default: 500)" }
            }
        })
    }

    async fn execute(
        &self,
        args: &Arguments,
        signal: &Option<CancellationToken>,
    ) -> AgentToolResult {
        let path = match args.opt_str("path") {
            Ok(path) => path.unwrap_or_else(|| ".".into()),
            Err(message) => return error_result(message),
        };
        let limit = match args.opt_u64("limit") {
            Ok(limit) => limit.unwrap_or(DEFAULT_LIMIT),
            Err(message) => return error_result(message),
        };

        if cancelled(signal) {
            return error_result("Operation aborted");
        }

        let dir_path = match self.workspace.resolve(&path) {
            Ok(path) => path,
            Err(error) => return error_result(format!("Path not found: {path}. {error}")),
        };
        match self.workspace.stat(&dir_path).await {
            Ok(metadata) if metadata.kind == VfsKind::Directory => {}
            Ok(_) => return error_result(format!("Not a directory: {path}")),
            Err(_) if dir_path.is_root() => {}
            Err(_) => return error_result(format!("Path not found: {path}")),
        }

        let entries = match self.workspace.list(&dir_path, false).await {
            Ok(entries) => entries,
            Err(error) => return error_result(format!("Cannot read directory: {error}")),
        };
        if cancelled(signal) {
            return error_result("Operation aborted");
        }

        let mut names: Vec<(String, bool)> = entries
            .into_iter()
            .filter_map(|entry| {
                let name = entry.path.file_name()?.to_owned();
                Some((name, entry.kind == VfsKind::Directory))
            })
            .collect();
        // 与 pi 一致：大小写不敏感排序。
        names.sort_by_key(|(name, _)| name.to_lowercase());

        let mut results: Vec<String> = Vec::new();
        let mut entry_limit_reached = false;
        for (name, is_dir) in names {
            if results.len() as u64 >= limit {
                entry_limit_reached = true;
                break;
            }
            results.push(format!("{name}{}", if is_dir { "/" } else { "" }));
        }

        if results.is_empty() {
            return text_result("(empty directory)");
        }

        let raw_output = results.join("\n");
        // 条目数已经单独设限，这里只做字节截断。
        let truncation = truncate_head(
            &raw_output,
            TruncationOptions {
                max_lines: Some(usize::MAX),
                max_bytes: None,
            },
        );
        let mut output = truncation.content.clone();

        let mut notices: Vec<String> = Vec::new();
        if entry_limit_reached {
            notices.push(format!(
                "{limit} entries limit reached. Use limit={} for more",
                limit * 2
            ));
        }
        if truncation.truncated {
            notices.push(format!("{} limit reached", format_size(DEFAULT_MAX_BYTES)));
        }
        if !notices.is_empty() {
            output.push_str(&format!("\n\n[{}]", notices.join(". ")));
        }

        let mut result = text_result(output);
        if entry_limit_reached || truncation.truncated {
            result.details = Some(serde_json::json!({
                "entryLimitReached": entry_limit_reached.then_some(limit),
                "truncation": truncation.truncated.then(|| super::support::truncation_json(&truncation)),
            }));
        }
        result
    }
}

impl Service<ToolCallRequest> for LsTool {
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

fn cancelled(signal: &Option<CancellationToken>) -> bool {
    signal.as_ref().is_some_and(CancellationToken::is_cancelled)
}

/// 构造 `ls` 工具。
pub fn create_ls_tool(cwd: impl AsRef<Path>) -> tower_agent_runtime::AgentTool {
    create_ls_tool_with_workspace(
        Workspace::local(cwd).expect("ls tool: local workspace must be constructible"),
    )
}

/// 用已有工作区构造 `ls` 工具。
pub fn create_ls_tool_with_workspace(workspace: Workspace) -> tower_agent_runtime::AgentTool {
    let tool = LsTool::from_workspace(workspace);
    tower_agent_runtime::AgentTool::new(LsTool::NAME, tool.layer(ToolNotFound))
        .label(LsTool::NAME)
        .description(LsTool::description())
        .parameters(LsTool::parameters())
}
