//! `edit` 工具（对应 pi `coding-agent` 的 `core/tools/edit.ts`）。

use std::{
    path::Path,
    task::{Context, Poll},
};
use tokio_util::sync::CancellationToken;
use tower::{Layer, Service};
use tower_agent_provider::{Arguments, JsonObject, JsonValue};
use tower_agent_runtime::{AgentError, ToolCallRequest, ToolResultStream};
use tower_agent_plugin_sdk::vfs::{VfsError, Workspace};

use super::{
    edit_diff::{
        Edit, apply_edits_to_normalized_content, detect_line_ending, generate_diff_string,
        generate_unified_patch, normalize_to_lf, restore_line_endings, split_bom,
    },
    layer::ToolNotFound,
    queue::FileMutationQueue,
    support::{ToolFuture, error_result, once, text_result},
};

/// `edit` 工具的选项。
#[derive(Debug, Clone, Default)]
pub struct EditToolOptions {
    /// 覆盖文件修改队列。
    pub queue: Option<FileMutationQueue>,
}

/// 精确文本替换工具。
#[derive(Clone)]
pub struct EditTool {
    workspace: Workspace,
    queue: FileMutationQueue,
}

impl EditTool {
    /// 用工作目录构造。
    pub fn new(cwd: impl AsRef<Path>) -> Self {
        Self::from_workspace(
            Workspace::local(cwd).expect("edit tool: local workspace must be constructible"),
        )
    }

    /// 用已有工作区构造。
    #[must_use]
    pub fn from_workspace(workspace: Workspace) -> Self {
        Self::with_options(workspace, EditToolOptions::default())
    }

    /// 用已有工作区与选项构造。
    pub fn with_options(workspace: Workspace, options: EditToolOptions) -> Self {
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

    /// 工具名。
    pub const NAME: &'static str = "edit";

    /// 发给模型的工具描述。
    pub const DESCRIPTION: &'static str = "Edit a single file using exact text replacement. Every edits[].oldText must match a unique, \
         non-overlapping region of the original file. If two changes affect the same block or nearby \
         lines, merge them into one edit instead of emitting overlapping edits. Do not include large \
         unchanged regions just to connect distant changes.";

    /// 参数的 JSON Schema。
    pub fn parameters() -> JsonValue {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path to the file to edit (relative or absolute)" },
                "edits": {
                    "type": "array",
                    "description": "One or more targeted replacements. Each edit is matched against the original file, not incrementally. Do not include overlapping or nested edits. If two changes touch the same block or nearby lines, merge them into one edit instead.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "oldText": {
                                "type": "string",
                                "description": "Exact text for one targeted replacement. It must be unique in the original file and must not overlap with any other edits[].oldText in the same call."
                            },
                            "newText": { "type": "string", "description": "Replacement text for this targeted edit." }
                        },
                        "required": ["oldText", "newText"]
                    }
                }
            },
            "required": ["path", "edits"]
        })
    }

    async fn execute(
        &self,
        args: &Arguments,
        signal: &Option<CancellationToken>,
    ) -> tower_agent_runtime::AgentToolResult {
        let path = match args.arg_str("path") {
            Ok(path) => path,
            Err(message) => return error_result(message),
        };
        let edits = match parse_edits(args) {
            Ok(edits) => edits,
            Err(message) => return error_result(message),
        };
        if edits.is_empty() {
            return error_result(
                "Edit tool input is invalid. edits must contain at least one replacement.",
            );
        }

        let absolute = match self.workspace.resolve(&path) {
            Ok(path) => path,
            Err(error) => return error_result(format!("Could not edit file: {path}. {error}")),
        };
        let signal = signal.clone();
        self.queue
            .run_vfs(&absolute, || async {
                if cancelled(&signal) {
                    return error_result("Operation aborted");
                }
                // 读-改-写走 `Workspace::modify`：同进程内按路径互斥，后端
                // 支持条件写时还会带 ETag 重试，避免覆盖并发修改。
                // 用 `Mutex` 而不是 `RefCell`：`modify` 的 future 必须 `Send`。
                let captured: std::sync::Mutex<Option<(String, String)>> =
                    std::sync::Mutex::new(None);
                let failure: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
                let outcome = self
                    .workspace
                    .modify(&absolute, 3, |bytes| {
                        let raw = String::from_utf8_lossy(bytes).into_owned();
                        let (bom, content) = split_bom(&raw);
                        let original_ending = detect_line_ending(content);
                        let normalized = normalize_to_lf(content);
                        let (base, new_content) =
                            match apply_edits_to_normalized_content(&normalized, &edits, &path) {
                                Ok(result) => result,
                                Err(message) => {
                                    *failure.lock().expect("edit failure slot") = Some(message);
                                    return None;
                                }
                            };
                        let final_content = format!(
                            "{bom}{}",
                            restore_line_endings(&new_content, original_ending)
                        );
                        *captured.lock().expect("edit capture slot") =
                            Some((base, new_content));
                        Some(final_content.into_bytes())
                    })
                    .await;
                if let Some(message) = failure
                    .lock()
                    .expect("edit failure slot")
                    .take()
                {
                    return error_result(message);
                }
                let outcome = match outcome {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        return error_result(format!(
                            "Could not edit file: {path}. Error code: {}.",
                            error_code(&error)
                        ));
                    }
                };
                let Some((base, new_content)) = captured.into_inner().ok().flatten() else {
                    return error_result(format!("Could not edit file: {path}."));
                };
                if cancelled(&signal) {
                    return error_result("Operation aborted");
                }
                let changed = outcome.changed;

                let (diff, first_changed_line) = generate_diff_string(&base, &new_content);
                let patch = generate_unified_patch(&path, &base, &new_content);
                let mut result = text_result(if changed {
                    format!("Successfully replaced {} block(s) in {path}.", edits.len())
                } else {
                    format!("No changes were needed in {path}.")
                });
                result.details = Some(serde_json::json!({
                    "diff": diff,
                    "patch": patch,
                    "firstChangedLine": first_changed_line,
                }));
                result
            })
            .await
    }
}

impl Service<ToolCallRequest> for EditTool {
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

fn error_code(error: &VfsError) -> String {
    match error {
        VfsError::NotFound(_) => "ENOENT".to_owned(),
        VfsError::PermissionDenied(_) | VfsError::ReadOnly(_) => "EACCES".to_owned(),
        VfsError::InvalidPath(_) => "EINVAL".to_owned(),
        VfsError::Unsupported { .. } => "ENOTSUP".to_owned(),
        VfsError::QuotaExceeded => "EDQUOT".to_owned(),
        VfsError::DirectoryNotEmpty(_) => "ENOTEMPTY".to_owned(),
        VfsError::ConditionNotMatch(_) => "EAGAIN".to_owned(),
        VfsError::NotADirectory(_) => "ENOTDIR".to_owned(),
        VfsError::IsADirectory(_) => "EISDIR".to_owned(),
        VfsError::LockTimeout(_) => "EBUSY".to_owned(),
        VfsError::MountHasChildren(_) => "EBUSY".to_owned(),
        VfsError::Backend(_) | VfsError::InvalidMount(_) => "EIO".to_owned(),
    }
}

/// 从入参读取 `edits`（pi `validateEditInput`）。
fn parse_edits(args: &JsonObject) -> Result<Vec<Edit>, String> {
    let Some(JsonValue::Array(entries)) = args.get("edits") else {
        return Err(
            "Edit tool input is invalid. edits must contain at least one replacement.".into(),
        );
    };
    let mut edits = Vec::with_capacity(entries.len());
    for entry in entries {
        let JsonValue::Object(entry) = entry else {
            return Err("Each edit must be an object with oldText and newText.".into());
        };
        let old_text = match entry.get("oldText") {
            Some(JsonValue::String(value)) => value.clone(),
            _ => return Err("Each edit must have a string oldText.".into()),
        };
        let new_text = match entry.get("newText") {
            Some(JsonValue::String(value)) => value.clone(),
            _ => return Err("Each edit must have a string newText.".into()),
        };
        edits.push(Edit { old_text, new_text });
    }
    Ok(edits)
}

/// 兼容模型发来的非标准 `edits` 形状（pi `prepareEditArguments`）。
///
/// - `edits` 是 JSON 字符串（数组或单个对象）
/// - `edits` 是单个对象而不是数组
/// - 旧式顶层 `oldText` / `newText`
#[must_use]
pub fn prepare_edit_arguments(mut args: JsonObject) -> JsonObject {
    if let Some(value) = args.get_mut("edits") {
        if let JsonValue::String(raw) = value {
            if let Ok(parsed) = serde_json::from_str::<JsonValue>(raw) {
                *value = match parsed {
                    JsonValue::Array(_) => parsed,
                    JsonValue::Object(_) => JsonValue::Array(vec![parsed]),
                    other => other,
                };
            }
        } else if matches!(value, JsonValue::Object(_)) {
            let taken = value.clone();
            *value = JsonValue::Array(vec![taken]);
        }
    }

    let legacy_old = args.remove("oldText");
    let legacy_new = args.remove("newText");
    if let (Some(JsonValue::String(old_text)), Some(JsonValue::String(new_text))) =
        (legacy_old, legacy_new)
    {
        let mut edits = match args.remove("edits") {
            Some(JsonValue::Array(entries)) => entries,
            _ => Vec::new(),
        };
        edits.push(serde_json::json!({ "oldText": old_text, "newText": new_text }));
        args.insert("edits".into(), JsonValue::Array(edits));
    }
    args
}

/// 构造 `edit` 工具。
pub fn create_edit_tool(cwd: impl AsRef<Path>) -> tower_agent_runtime::AgentTool {
    create_edit_tool_with_workspace(
        Workspace::local(cwd).expect("edit tool: local workspace must be constructible"),
    )
}

/// 用已有工作区构造 `edit` 工具。
pub fn create_edit_tool_with_workspace(workspace: Workspace) -> tower_agent_runtime::AgentTool {
    let tool = EditTool::from_workspace(workspace);
    tower_agent_runtime::AgentTool::new(EditTool::NAME, tool.layer(ToolNotFound))
        .label(EditTool::NAME)
        .description(EditTool::DESCRIPTION)
        .parameters(EditTool::parameters())
        .prepare_arguments(std::sync::Arc::new(prepare_edit_arguments))
}

/// 用已有工作区与共享修改队列构造 `edit` 工具。
///
/// 让 `edit` 与 `write` 串行化到同一文件上，避免 read-modify-write 丢更新。
pub fn create_edit_tool_with_queue(
    workspace: Workspace,
    queue: crate::FileMutationQueue,
) -> tower_agent_runtime::AgentTool {
    let tool = EditTool::with_options(
        workspace,
        EditToolOptions {
            queue: Some(queue),
        },
    );
    tower_agent_runtime::AgentTool::new(EditTool::NAME, tool.layer(ToolNotFound))
        .label(EditTool::NAME)
        .description(EditTool::DESCRIPTION)
        .parameters(EditTool::parameters())
        .prepare_arguments(std::sync::Arc::new(prepare_edit_arguments))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn prepare_arguments_normalizes_single_object_edits() {
        let prepared = prepare_edit_arguments(
            match json!({ "path": "a", "edits": { "oldText": "x", "newText": "y" } }) {
                JsonValue::Object(map) => map,
                _ => unreachable!(),
            },
        );
        assert!(
            matches!(prepared.get("edits"), Some(JsonValue::Array(entries)) if entries.len() == 1)
        );
    }

    #[test]
    fn prepare_arguments_parses_stringified_edits() {
        let prepared = prepare_edit_arguments(
            match json!({ "path": "a", "edits": "[{\"oldText\":\"x\",\"newText\":\"y\"}]" }) {
                JsonValue::Object(map) => map,
                _ => unreachable!(),
            },
        );
        let edits = parse_edits(&prepared).expect("edits parse");
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "y");
    }

    #[test]
    fn prepare_arguments_merges_legacy_fields() {
        let prepared = prepare_edit_arguments(
            match json!({ "path": "a", "oldText": "x", "newText": "y" }) {
                JsonValue::Object(map) => map,
                _ => unreachable!(),
            },
        );
        assert!(!prepared.contains_key("oldText"));
        let edits = parse_edits(&prepared).expect("edits parse");
        assert_eq!(edits.len(), 1);
    }
}
