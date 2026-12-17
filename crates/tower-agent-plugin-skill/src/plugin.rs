//! skill 静态插件：注册管理工具与动态上下文注入层。

use std::sync::Arc;

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use semver::Version;
use serde::Deserialize;
use serde_json::{Value, json};
use tower::{Service, ServiceExt as _};
use tower_agent_plugin_sdk::{
    CapabilityId, PluginContext, PluginError, PluginKind, PluginManifest, StaticPlugin,
    ToolNamespace, vfs::Workspace,
};
use tower_agent_runtime::{
    AgentError, AgentRequest, AgentResponse, AgentServiceExt as _, AgentTool, AgentToolResult,
    BoxAgentService, ToolRegistration,
};

use crate::manager::{
    SkillBackend, SkillDocument, SkillManager, SkillScope, SkillSummary,
};

/// 插件名。
pub const PLUGIN_NAME: &str = "skill";
/// `skill_list` 工具名。
pub const SKILL_LIST_TOOL: &str = "skill_list";
/// `skill_read` 工具名。
pub const SKILL_READ_TOOL: &str = "skill_read";
/// `skill_write` 工具名。
pub const SKILL_WRITE_TOOL: &str = "skill_write";
/// `skill_edit` 工具名。
pub const SKILL_EDIT_TOOL: &str = "skill_edit";
/// `skill_delete` 工具名。
pub const SKILL_DELETE_TOOL: &str = "skill_delete";
/// `skill_load` 工具名。
pub const SKILL_LOAD_TOOL: &str = "skill_load";
/// `skill_unload` 工具名。
pub const SKILL_UNLOAD_TOOL: &str = "skill_unload";
/// `agent_md_read` 工具名。
pub const AGENT_MD_READ_TOOL: &str = "agent_md_read";
/// `agent_md_write` 工具名。
pub const AGENT_MD_WRITE_TOOL: &str = "agent_md_write";

/// 插件暴露的全部工具名。
pub const TOOL_NAMES: [&str; 9] = [
    SKILL_LIST_TOOL,
    SKILL_READ_TOOL,
    SKILL_WRITE_TOOL,
    SKILL_EDIT_TOOL,
    SKILL_DELETE_TOOL,
    SKILL_LOAD_TOOL,
    SKILL_UNLOAD_TOOL,
    AGENT_MD_READ_TOOL,
    AGENT_MD_WRITE_TOOL,
];

const VERSION: Version = Version::new(1, 0, 0);

/// skill 与 `AGENT.md` 静态插件。
#[derive(Clone)]
pub struct SkillPlugin {
    manager: SkillManager,
}

impl std::fmt::Debug for SkillPlugin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SkillPlugin")
            .field("manager", &self.manager)
            .finish()
    }
}

impl SkillPlugin {
    /// 用工作区构造（全局根默认为 `~/.config/tower-agent`，不配置 storage）。
    #[must_use]
    pub fn new(workspace: Workspace) -> Self {
        Self {
            manager: SkillManager::new(workspace),
        }
    }

    /// 用已有的管理器构造。
    #[must_use]
    pub fn from_manager(manager: SkillManager) -> Self {
        Self { manager }
    }

    /// 配置 storage 后端（用于 `backend="storage"`）。
    #[must_use]
    pub fn with_storage(mut self, storage: Arc<dyn tower_agent_plugin_sdk::storage::Storage>) -> Self {
        self.manager = self.manager.with_storage(storage);
        self
    }

    /// 覆盖全局本地根目录（测试或自定义布局用）。
    #[must_use]
    pub fn with_global_root(self, root: impl Into<std::path::PathBuf>) -> Self {
        Self {
            manager: self.manager.with_global_root(root),
        }
    }

    /// 覆盖项目作用域。
    #[must_use]
    pub fn with_project(mut self, project: tower_agent_plugin_sdk::storage::ConfigScope) -> Self {
        self.manager = self.manager.with_project(project);
        self
    }

    /// 底层管理器。
    #[must_use]
    pub fn manager(&self) -> &SkillManager {
        &self.manager
    }
}

impl StaticPlugin for SkillPlugin {
    fn manifest(&self) -> PluginManifest {
        let mut manifest = PluginManifest::new(PLUGIN_NAME, VERSION.clone(), PluginKind::Static);
        for name in TOOL_NAMES {
            manifest = manifest.providing(CapabilityId::new("tool", name), VERSION.clone());
        }
        manifest
    }

    fn install(&self, context: &mut PluginContext) -> Result<(), PluginError> {
        for tool in self.tools() {
            context.register_tool(tool);
        }
        Ok(())
    }

    fn agent_layers(&self) -> Vec<Box<dyn tower_agent_plugin_sdk::AgentLayer>> {
        vec![Box::new(SkillAgentLayer {
            manager: self.manager.clone(),
        })]
    }
}

impl SkillPlugin {
    /// 构造全部工具（宿主/测试直接构造时用）。
    #[must_use]
    pub fn tools(&self) -> Vec<AgentTool> {
        let manager = self.manager.clone();
        let namespace = ToolNamespace::new("skill");
        let with_namespace = |tool: AgentTool| tool.namespace(namespace.clone());

        vec![
            with_namespace(tool_list(manager.clone())),
            with_namespace(tool_read(manager.clone())),
            with_namespace(tool_write(manager.clone())),
            with_namespace(tool_edit(manager.clone())),
            with_namespace(tool_delete(manager.clone())),
            with_namespace(tool_load(manager.clone())),
            with_namespace(tool_unload(manager.clone())),
            with_namespace(tool_agent_md_read(manager.clone())),
            with_namespace(tool_agent_md_write(manager)),
        ]
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ListParams {
    /// Scope filter: `global` / `workspace` / `all` (default `all`).
    #[serde(default)]
    scope: Option<String>,
    /// Backend filter: `local` / `storage` / `all` (default `all`).
    #[serde(default)]
    backend: Option<String>,
    /// Only return currently loaded skills.
    #[serde(default)]
    loaded_only: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SkillParams {
    /// Skill name.
    name: String,
    /// Scope: `global` or `workspace` (default `workspace`).
    #[serde(default)]
    scope: Option<String>,
    /// Backend: `local` or `storage` (default `local`).
    #[serde(default)]
    backend: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct WriteParams {
    /// Skill name.
    name: String,
    /// Short description used when the content has no frontmatter description.
    #[serde(default)]
    description: Option<String>,
    /// Markdown body, or a full SKILL.md including YAML frontmatter.
    content: String,
    /// Scope: `global` or `workspace` (default `workspace`).
    #[serde(default)]
    scope: Option<String>,
    /// Backend: `local` or `storage` (default `local`).
    #[serde(default)]
    backend: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct EditParams {
    /// Skill name.
    name: String,
    /// Exact text to replace.
    old_text: String,
    /// Replacement text.
    new_text: String,
    /// Replace every occurrence instead of requiring a unique match.
    #[serde(default)]
    replace_all: Option<bool>,
    /// Scope: `global` or `workspace` (default `workspace`).
    #[serde(default)]
    scope: Option<String>,
    /// Backend: `local` or `storage` (default `local`).
    #[serde(default)]
    backend: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct UnloadParams {
    /// Skill name; omit to unload every matching loaded skill.
    #[serde(default)]
    name: Option<String>,
    /// Optional scope filter.
    #[serde(default)]
    scope: Option<String>,
    /// Optional backend filter.
    #[serde(default)]
    backend: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct AgentMdReadParams {
    /// Scope: `global` or `workspace` (default `workspace`).
    #[serde(default)]
    scope: Option<String>,
    /// Backend: `local` or `storage` (default `local`).
    #[serde(default)]
    backend: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct AgentMdWriteParams {
    /// New AGENT.md contents.
    content: String,
    /// Scope: `global` or `workspace` (default `workspace`).
    #[serde(default)]
    scope: Option<String>,
    /// Backend: `local` or `storage` (default `local`).
    #[serde(default)]
    backend: Option<String>,
}

fn tool_error(message: impl Into<String>) -> AgentToolResult {
    AgentToolResult::error(message)
}

fn result_with_json(text: impl Into<String>, value: Value) -> AgentToolResult {
    AgentToolResult {
        structured_content: Some(value),
        ..AgentToolResult::text(text)
    }
}

fn parse_scope(value: Option<&str>, default: SkillScope) -> Result<SkillScope, String> {
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok(default),
        Some(value) => SkillScope::parse(value)
            .ok_or_else(|| format!("invalid scope `{value}` (expected `global` or `workspace`)")),
    }
}

fn parse_backend(value: Option<&str>, default: SkillBackend) -> Result<SkillBackend, String> {
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok(default),
        Some(value) => SkillBackend::parse(value)
            .ok_or_else(|| format!("invalid backend `{value}` (expected `local` or `storage`)")),
    }
}

fn parse_filter_scope(value: Option<&str>) -> Result<Option<SkillScope>, String> {
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        None | Some("all") => Ok(None),
        Some(value) => SkillScope::parse(value)
            .map(Some)
            .ok_or_else(|| format!("invalid scope `{value}` (expected `global`, `workspace`, or `all`)")),
    }
}

fn parse_filter_backend(value: Option<&str>) -> Result<Option<SkillBackend>, String> {
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        None | Some("all") => Ok(None),
        Some(value) => SkillBackend::parse(value)
            .map(Some)
            .ok_or_else(|| format!("invalid backend `{value}` (expected `local`, `storage`, or `all`)")),
    }
}

fn skill_json(document: &SkillDocument) -> Value {
    serde_json::to_value(document).unwrap_or(Value::Null)
}

fn summary_json(summary: &SkillSummary) -> Value {
    serde_json::to_value(summary).unwrap_or(Value::Null)
}

fn format_summaries(summaries: &[SkillSummary]) -> String {
    if summaries.is_empty() {
        return "No skills found.".to_owned();
    }
    summaries
        .iter()
        .map(|summary| {
            let description = if summary.description.trim().is_empty() {
                "(no description)".to_owned()
            } else {
                summary.description.trim().to_owned()
            };
            let loaded = if summary.loaded { " [loaded]" } else { "" };
            format!(
                "- [{}/{}] {}{}: {}",
                summary.scope.as_str(),
                summary.backend.as_str(),
                summary.name,
                loaded,
                description
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn run_list(manager: SkillManager, params: ListParams) -> Result<AgentToolResult, String> {
    let scope = parse_filter_scope(params.scope.as_deref())?;
    let backend = parse_filter_backend(params.backend.as_deref())?;
    let loaded_only = params.loaded_only.unwrap_or(false);
    let summaries = if loaded_only {
        manager
            .loaded_skills()
            .into_iter()
            .filter(|document| {
                scope.is_none_or(|scope| document.scope == scope)
                    && backend.is_none_or(|backend| document.backend == backend)
            })
            .map(|document| SkillSummary {
                loaded: true,
                name: document.name,
                description: document.description,
                scope: document.scope,
                backend: document.backend,
                updated_at: document.updated_at,
            })
            .collect::<Vec<_>>()
    } else {
        manager
            .summaries(scope, backend)
            .await
            .map_err(|error| error.to_string())?
    };
    let text = format_summaries(&summaries);
    let value = Value::Array(summaries.iter().map(summary_json).collect());
    Ok(result_with_json(text, value))
}

async fn run_read(manager: SkillManager, params: SkillParams) -> Result<AgentToolResult, String> {
    let scope = parse_scope(params.scope.as_deref(), SkillScope::Workspace)?;
    let backend = parse_backend(params.backend.as_deref(), SkillBackend::Local)?;
    let document = manager
        .read(&params.name, scope, backend)
        .await
        .map_err(|error| error.to_string())?;
    Ok(result_with_json(document.content.clone(), skill_json(&document)))
}

async fn run_write(manager: SkillManager, params: WriteParams) -> Result<AgentToolResult, String> {
    let scope = parse_scope(params.scope.as_deref(), SkillScope::Workspace)?;
    let backend = parse_backend(params.backend.as_deref(), SkillBackend::Local)?;
    let description = params.description.unwrap_or_default();
    let document = manager
        .write(
            &params.name,
            &description,
            &params.content,
            scope,
            backend,
        )
        .await
        .map_err(|error| error.to_string())?;
    Ok(result_with_json(
        format!(
            "Wrote skill `{}` ({}/{}).",
            document.name,
            document.scope.as_str(),
            document.backend.as_str()
        ),
        skill_json(&document),
    ))
}

async fn run_edit(manager: SkillManager, params: EditParams) -> Result<AgentToolResult, String> {
    let scope = parse_scope(params.scope.as_deref(), SkillScope::Workspace)?;
    let backend = parse_backend(params.backend.as_deref(), SkillBackend::Local)?;
    let document = manager
        .edit(
            &params.name,
            &params.old_text,
            &params.new_text,
            params.replace_all.unwrap_or(false),
            scope,
            backend,
        )
        .await
        .map_err(|error| error.to_string())?;
    Ok(result_with_json(
        format!(
            "Updated skill `{}` ({}/{}).",
            document.name,
            document.scope.as_str(),
            document.backend.as_str()
        ),
        skill_json(&document),
    ))
}

async fn run_delete(manager: SkillManager, params: SkillParams) -> Result<AgentToolResult, String> {
    let scope = parse_scope(params.scope.as_deref(), SkillScope::Workspace)?;
    let backend = parse_backend(params.backend.as_deref(), SkillBackend::Local)?;
    let deleted = manager
        .delete(&params.name, scope, backend)
        .await
        .map_err(|error| error.to_string())?;
    Ok(result_with_json(
        if deleted {
            format!(
                "Deleted skill `{}` ({}/{}).",
                params.name,
                scope.as_str(),
                backend.as_str()
            )
        } else {
            format!(
                "Skill `{}` not found ({}/{}).",
                params.name,
                scope.as_str(),
                backend.as_str()
            )
        },
        json!({
            "name": params.name,
            "scope": scope,
            "backend": backend,
            "deleted": deleted,
        }),
    ))
}

async fn run_load(manager: SkillManager, params: SkillParams) -> Result<AgentToolResult, String> {
    let scope = parse_scope(params.scope.as_deref(), SkillScope::Workspace)?;
    let backend = parse_backend(params.backend.as_deref(), SkillBackend::Local)?;
    let document = manager
        .load_skill(&params.name, scope, backend)
        .await
        .map_err(|error| error.to_string())?;
    let text = format!(
        "Loaded skill `{}` ({}/{}). Full instructions will be active in subsequent model requests.\n\n{}",
        document.name,
        document.scope.as_str(),
        document.backend.as_str(),
        document.content
    );
    Ok(result_with_json(text, skill_json(&document)))
}

async fn run_unload(manager: SkillManager, params: UnloadParams) -> Result<AgentToolResult, String> {
    let scope = parse_filter_scope(params.scope.as_deref())?;
    let backend = parse_filter_backend(params.backend.as_deref())?;
    let removed = manager.unload_skills(params.name.as_deref(), scope, backend);
    let text = if removed.is_empty() {
        "No loaded skills matched.".to_owned()
    } else {
        removed
            .iter()
            .map(|key| {
                format!(
                    "- {}/{}/{}",
                    key.scope.as_str(),
                    key.backend.as_str(),
                    key.name
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let value = serde_json::to_value(&removed).unwrap_or_else(|_| Value::Array(Vec::new()));
    Ok(result_with_json(
        if removed.is_empty() {
            text
        } else {
            format!("Unloaded skills:\n{text}")
        },
        value,
    ))
}

async fn run_agent_md_read(
    manager: SkillManager,
    params: AgentMdReadParams,
) -> Result<AgentToolResult, String> {
    let scope = parse_scope(params.scope.as_deref(), SkillScope::Workspace)?;
    let backend = parse_backend(params.backend.as_deref(), SkillBackend::Local)?;
    let document = manager
        .read_agent_md(scope, backend)
        .await
        .map_err(|error| error.to_string())?;
    Ok(match document {
        Some(document) => {
            let value = serde_json::to_value(&document).unwrap_or(Value::Null);
            result_with_json(document.content.clone(), json!({ "exists": true, "document": value }))
        }
        None => result_with_json(
            format!(
                "No AGENT.md found ({}/{}).",
                scope.as_str(),
                backend.as_str()
            ),
            json!({
                "exists": false,
                "scope": scope,
                "backend": backend,
            }),
        ),
    })
}

async fn run_agent_md_write(
    manager: SkillManager,
    params: AgentMdWriteParams,
) -> Result<AgentToolResult, String> {
    let scope = parse_scope(params.scope.as_deref(), SkillScope::Workspace)?;
    let backend = parse_backend(params.backend.as_deref(), SkillBackend::Local)?;
    let document = manager
        .write_agent_md(&params.content, scope, backend)
        .await
        .map_err(|error| error.to_string())?;
    Ok(result_with_json(
        format!(
            "Wrote AGENT.md ({}/{}).",
            document.scope.as_str(),
            document.backend.as_str()
        ),
        serde_json::to_value(&document).unwrap_or(Value::Null),
    ))
}

fn tool_list(manager: SkillManager) -> AgentTool {
    ToolRegistration::new::<ListParams, _, _>(
        SKILL_LIST_TOOL,
        "List available skills across global/workspace scopes and local/storage backends. Returns name, description, source, and loaded state. Use `skill_load` to activate a skill.",
        move |params, _request| {
            let manager = manager.clone();
            async move {
                Ok(match run_list(manager, params).await {
                    Ok(result) => result,
                    Err(message) => tool_error(message),
                })
            }
        },
    )
}

fn tool_read(manager: SkillManager) -> AgentTool {
    ToolRegistration::new::<SkillParams, _, _>(
        SKILL_READ_TOOL,
        "Read a skill's full SKILL.md content. Defaults: scope=workspace, backend=local (`<workspace>/.tower-agent/config/skills/<name>/SKILL.md`). Use scope=global for `~/.config/tower-agent/skills`, or backend=storage for storage-backed skills.",
        move |params, _request| {
            let manager = manager.clone();
            async move {
                Ok(match run_read(manager, params).await {
                    Ok(result) => result,
                    Err(message) => tool_error(message),
                })
            }
        },
    )
}

fn tool_write(manager: SkillManager) -> AgentTool {
    ToolRegistration::new::<WriteParams, _, _>(
        SKILL_WRITE_TOOL,
        "Create or overwrite a skill. `content` may be a Markdown body (name/description frontmatter is generated) or a full SKILL.md. Defaults: scope=workspace, backend=local. Use scope=global for global skills, or backend=storage to persist in storage.",
        move |params, _request| {
            let manager = manager.clone();
            async move {
                Ok(match run_write(manager, params).await {
                    Ok(result) => result,
                    Err(message) => tool_error(message),
                })
            }
        },
    )
}

fn tool_edit(manager: SkillManager) -> AgentTool {
    ToolRegistration::new::<EditParams, _, _>(
        SKILL_EDIT_TOOL,
        "Edit a skill by replacing exact text in its SKILL.md. Defaults: scope=workspace, backend=local. By default `old_text` must match exactly once; set replace_all=true to replace every occurrence.",
        move |params, _request| {
            let manager = manager.clone();
            async move {
                Ok(match run_edit(manager, params).await {
                    Ok(result) => result,
                    Err(message) => tool_error(message),
                })
            }
        },
    )
}

fn tool_delete(manager: SkillManager) -> AgentTool {
    ToolRegistration::new::<SkillParams, _, _>(
        SKILL_DELETE_TOOL,
        "Delete a skill from the selected scope/backend. Defaults: scope=workspace, backend=local. A loaded skill is unloaded as well.",
        move |params, _request| {
            let manager = manager.clone();
            async move {
                Ok(match run_delete(manager, params).await {
                    Ok(result) => result,
                    Err(message) => tool_error(message),
                })
            }
        },
    )
}

fn tool_load(manager: SkillManager) -> AgentTool {
    ToolRegistration::new::<SkillParams, _, _>(
        SKILL_LOAD_TOOL,
        "Load a skill into the active agent context. Its SKILL.md instructions are injected into system prompt sections on subsequent model requests and its content is returned now. Defaults: scope=workspace, backend=local.",
        move |params, _request| {
            let manager = manager.clone();
            async move {
                Ok(match run_load(manager, params).await {
                    Ok(result) => result,
                    Err(message) => tool_error(message),
                })
            }
        },
    )
}

fn tool_unload(manager: SkillManager) -> AgentTool {
    ToolRegistration::new::<UnloadParams, _, _>(
        SKILL_UNLOAD_TOOL,
        "Unload loaded skill(s) from the active agent context. Optionally filter by name, scope (global/workspace), and/or backend (local/storage); with no filters unloads every loaded skill.",
        move |params, _request| {
            let manager = manager.clone();
            async move {
                Ok(match run_unload(manager, params).await {
                    Ok(result) => result,
                    Err(message) => tool_error(message),
                })
            }
        },
    )
}

fn tool_agent_md_read(manager: SkillManager) -> AgentTool {
    ToolRegistration::new::<AgentMdReadParams, _, _>(
        AGENT_MD_READ_TOOL,
        "Read AGENT.md instructions. Defaults: scope=workspace, backend=local (`<workspace>/AGENT.md`). Use scope=global for `~/.config/tower-agent/AGENT.md`, or backend=storage for storage-backed instructions.",
        move |params, _request| {
            let manager = manager.clone();
            async move {
                Ok(match run_agent_md_read(manager, params).await {
                    Ok(result) => result,
                    Err(message) => tool_error(message),
                })
            }
        },
    )
}

fn tool_agent_md_write(manager: SkillManager) -> AgentTool {
    ToolRegistration::new::<AgentMdWriteParams, _, _>(
        AGENT_MD_WRITE_TOOL,
        "Write or overwrite AGENT.md instructions. Defaults: scope=workspace, backend=local (`<workspace>/AGENT.md`). Use scope=global for `~/.config/tower-agent/AGENT.md`, or backend=storage to persist in storage.",
        move |params, _request| {
            let manager = manager.clone();
            async move {
                Ok(match run_agent_md_write(manager, params).await {
                    Ok(result) => result,
                    Err(message) => tool_error(message),
                })
            }
        },
    )
}

#[derive(Clone)]
struct SkillAgentLayer {
    manager: SkillManager,
}

impl tower_agent_plugin_sdk::AgentLayer for SkillAgentLayer {
    fn apply(&self, inner: BoxAgentService) -> BoxAgentService {
        SkillService {
            inner,
            manager: self.manager.clone(),
        }
        .boxed_agent()
    }
}

#[derive(Clone)]
struct SkillService {
    inner: BoxAgentService,
    manager: SkillManager,
}

impl Service<AgentRequest> for SkillService {
    type Response = AgentResponse;
    type Error = AgentError;
    type Future = BoxFuture<'static, Result<AgentResponse, AgentError>>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: AgentRequest) -> Self::Future {
        let manager = self.manager.clone();
        let inner = self.inner.clone();
        Box::pin(async move {
            match manager.prompt_context().await {
                Ok(context) => {
                    let value = (!context.trim().is_empty()).then_some(context);
                    request
                        .system_prompt_sections
                        .insert("skills".to_owned(), value);
                }
                Err(error) => {
                    tracing::warn!(%error, "skill: failed to build prompt context");
                }
            }
            inner.oneshot(request).await
        })
    }
}
