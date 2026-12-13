//! `jit_*` 作者工具：与语言无关，调用 [`JitHost`] 的持久化与生命周期方法。
//!
//! 这些工具由 JIT 地基插件（protected）在 install 时装进工具目录；工具句柄用
//! `Weak<JitHost>`，避免「JitHost → 注册表 → 地基插件 → 工具 → JitHost」的环。

use std::sync::Weak;

use schemars::JsonSchema;
use serde::Deserialize;
use tower_agent_core::{AgentTool, AgentToolResult, ToolRegistration};

use crate::{
    codemode::{ScriptLanguage, ScriptPermissions},
    jit::{JitScriptOptions, JitSummary, ScriptSummary},
    jit_host::JitHost,
    storage::ConfigScope,
};

/// `jit_write`：创建/热重载 JIT 脚本。
pub const JIT_WRITE: &str = "jit_write";
/// `jit_reload`：热重载 JIT 脚本。
pub const JIT_RELOAD: &str = "jit_reload";
/// `jit_list`：列出 JIT 脚本。
pub const JIT_LIST: &str = "jit_list";
/// `jit_remove`：卸载 JIT 脚本。
pub const JIT_REMOVE: &str = "jit_remove";
/// `jit_persist`：确保脚本以启用状态保存到 `ScriptStore`。
pub const JIT_PERSIST: &str = "jit_persist";
/// `jit_discard`：从当前项目卸载并删除脚本记录。
pub const JIT_DISCARD: &str = "jit_discard";

/// JIT 运行时自带的作者工具名（保留，不允许被 JIT 插件遮蔽）。
pub const AUTHORING_TOOL_NAMES: [&str; 6] = [
    JIT_WRITE,
    JIT_RELOAD,
    JIT_LIST,
    JIT_REMOVE,
    JIT_PERSIST,
    JIT_DISCARD,
];

#[derive(Debug, Deserialize, JsonSchema)]
struct WriteParams {
    /// 脚本名（唯一）。
    name: String,
    /// 脚本源码（monty Python 或 JavaScript）。
    code: String,
    /// 可选脚本语言；缺省由唯一的运行时决定。
    #[serde(default)]
    language: Option<String>,
    /// 是否在启动时加载，缺省为 `true`。
    #[serde(default)]
    enabled: Option<bool>,
    /// 存储作用域：`project`（缺省）或 `user`。
    #[serde(default)]
    scope: Option<String>,
    /// 可选权限；缺省 = 默认权限。
    #[serde(default)]
    permissions: Option<ScriptPermissions>,
    /// 可选依赖的宿主能力，形如 `tool.read`。
    #[serde(default)]
    requires: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct NameParams {
    /// 脚本名。
    name: String,
    /// 删除作用域：`project`（缺省）或 `user`。
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
struct ListParams {}

/// `jit_write` 的工具描述：把脚本可用的能力（含命令清单）告诉模型。
///
/// 命令清单来自宿主实际分发能力（`tower_agent_command::builtin_names()`），
/// 脚本里 `exec(name, args, opts)` 能跑的命令与沙箱完全一致。
fn write_description() -> String {
    let mut description = String::from(
        "创建或热重载一个 JIT 脚本，并写入当前项目的 ScriptStore：脚本可调用宿主函数 \
         （exec/tool_call/log/state_*）、注册工具（tool_register）、贡献 UI（ui_status/ui_panel）。\
         可用 `requires` 声明依赖的宿主能力（如 `tool.read`），`permissions` 收窄权限；\
         `enabled=false` 只保存不加载，`scope=user` 可写用户级脚本。",
    );
    #[cfg(feature = "command")]
    {
        let names = tower_agent_command::builtin_names();
        description.push_str(&format!(
            "\n\n脚本内可用 `exec(name, args, opts)` 运行工作区命令，共 {} 个：{}。",
            names.len(),
            names.join(" ")
        ));
    }
    description
}

/// 构造一组作者工具（由 JIT 地基插件 install 调用）。
#[must_use]
pub fn authoring_tools(host: Weak<JitHost>) -> Vec<AgentTool> {
    let write = {
        let host = Weak::clone(&host);
        ToolRegistration::new::<WriteParams, _, _>(
            JIT_WRITE,
            write_description(),
            move |params, _request| {
                let host = Weak::clone(&host);
                async move {
                    let Some(host) = host.upgrade() else {
                        return Ok(host_gone());
                    };
                    let language = match parse_language(params.language.as_deref()) {
                        Ok(language) => language,
                        Err(error) => return Ok(AgentToolResult::error(error)),
                    };
                    let scope = match parse_scope(params.scope.as_deref()) {
                        Ok(scope) => scope,
                        Err(error) => return Ok(AgentToolResult::error(error)),
                    };
                    Ok(render(
                        host.write_script(
                            &params.name,
                            &params.code,
                            JitScriptOptions {
                                permissions: params.permissions,
                                requires: params.requires,
                                language,
                                enabled: params.enabled,
                                scope,
                            },
                        )
                        .await,
                    ))
                }
            },
        )
    };
    let reload = {
        let host = Weak::clone(&host);
        ToolRegistration::new::<WriteParams, _, _>(
            JIT_RELOAD,
            "热重载一个已存在的 JIT 脚本并更新 ScriptStore；新代码校验通过才替换，失败保留旧版本。",
            move |params, _request| {
                let host = Weak::clone(&host);
                async move {
                    let Some(host) = host.upgrade() else {
                        return Ok(host_gone());
                    };
                    let language = match parse_language(params.language.as_deref()) {
                        Ok(language) => language,
                        Err(error) => return Ok(AgentToolResult::error(error)),
                    };
                    let scope = match parse_scope(params.scope.as_deref()) {
                        Ok(scope) => scope,
                        Err(error) => return Ok(AgentToolResult::error(error)),
                    };
                    Ok(render(
                        host.write_script(
                            &params.name,
                            &params.code,
                            JitScriptOptions {
                                permissions: params.permissions,
                                requires: params.requires,
                                language,
                                enabled: Some(true),
                                scope,
                            },
                        )
                        .await,
                    ))
                }
            },
        )
    };
    let list = {
        let host = Weak::clone(&host);
        ToolRegistration::new::<ListParams, _, _>(
            JIT_LIST,
            "列出当前项目有效的 codemode 脚本；项目脚本覆盖用户同名脚本，并显示启用与加载状态。",
            move |_params, _request| {
                let host = Weak::clone(&host);
                async move {
                    let Some(host) = host.upgrade() else {
                        return Ok(host_gone());
                    };
                    match host.list_scripts().await {
                        Ok(summaries) => Ok(AgentToolResult::text(render_list(&summaries))),
                        Err(error) => Ok(AgentToolResult::error(error.to_string())),
                    }
                }
            },
        )
    };
    let remove = {
        let host = Weak::clone(&host);
        ToolRegistration::new::<NameParams, _, _>(
            JIT_REMOVE,
            "从指定作用域（缺省为当前项目）删除 codemode 脚本、卸载它并注销其工具。",
            move |params, _request| {
                let host = Weak::clone(&host);
                async move {
                    let Some(host) = host.upgrade() else {
                        return Ok(host_gone());
                    };
                    let scope = match parse_scope(params.scope.as_deref()) {
                        Ok(scope) => scope,
                        Err(error) => return Ok(AgentToolResult::error(error)),
                    };
                    match host.remove_script(&params.name, scope).await {
                        Ok(true) => Ok(AgentToolResult::text(format!(
                            "removed JIT plugin `{}`",
                            params.name
                        ))),
                        Ok(false) => Ok(AgentToolResult::error(format!(
                            "unknown JIT plugin `{}`",
                            params.name
                        ))),
                        Err(error) => Ok(AgentToolResult::error(error.to_string())),
                    }
                }
            },
        )
    };
    let persist = {
        let host = Weak::clone(&host);
        ToolRegistration::new::<NameParams, _, _>(
            JIT_PERSIST,
            "确保一个已加载的 JIT 脚本以启用状态写入当前项目的 ScriptStore。",
            move |params, _request| {
                let host = Weak::clone(&host);
                async move {
                    let Some(host) = host.upgrade() else {
                        return Ok(host_gone());
                    };
                    let scope = match parse_scope(params.scope.as_deref()) {
                        Ok(scope) => scope,
                        Err(error) => return Ok(AgentToolResult::error(error)),
                    };
                    match host.persist_script(&params.name, scope).await {
                        Ok(()) => Ok(AgentToolResult::text(format!(
                            "persisted JIT plugin `{}`",
                            params.name
                        ))),
                        Err(error) => Ok(AgentToolResult::error(error.to_string())),
                    }
                }
            },
        )
    };
    let discard = {
        let host = Weak::clone(&host);
        ToolRegistration::new::<NameParams, _, _>(
            JIT_DISCARD,
            "从当前项目丢弃一个 JIT 脚本：删除 ScriptStore 记录并卸载它。",
            move |params, _request| {
                let host = Weak::clone(&host);
                async move {
                    let Some(host) = host.upgrade() else {
                        return Ok(host_gone());
                    };
                    match host.discard_script(&params.name).await {
                        Ok(true) => Ok(AgentToolResult::text(format!(
                            "discarded JIT plugin `{}`",
                            params.name
                        ))),
                        Ok(false) => Ok(AgentToolResult::error(format!(
                            "unknown JIT plugin `{}`",
                            params.name
                        ))),
                        Err(error) => Ok(AgentToolResult::error(error.to_string())),
                    }
                }
            },
        )
    };
    vec![write, reload, list, remove, persist, discard]
}

fn host_gone() -> AgentToolResult {
    AgentToolResult::error("JIT host is gone")
}

fn parse_language(value: Option<&str>) -> Result<Option<ScriptLanguage>, String> {
    match value {
        None => Ok(None),
        Some(language) => ScriptLanguage::parse(language)
            .map(Some)
            .ok_or_else(|| format!("unknown codemode language `{language}`")),
    }
}

fn parse_scope(scope: Option<&str>) -> Result<Option<ConfigScope>, String> {
    match scope {
        None | Some("project") => Ok(None),
        Some("user") => Ok(Some(ConfigScope::User)),
        Some(other) => Err(format!(
            "unknown codemode scope `{other}` (expected `project` or `user`)"
        )),
    }
}

fn render(result: Result<JitSummary, crate::PluginError>) -> AgentToolResult {
    match result {
        Ok(summary) => AgentToolResult::text(render_summary(&summary)),
        Err(error) => AgentToolResult::error(error.to_string()),
    }
}

fn render_summary(summary: &JitSummary) -> String {
    if summary.tools.is_empty() {
        format!(
            "loaded JIT plugin `{}` (no tools registered yet)",
            summary.name
        )
    } else {
        format!(
            "loaded JIT plugin `{}` providing tools: {}",
            summary.name,
            summary.tools.join(", ")
        )
    }
}

fn render_list(summaries: &[ScriptSummary]) -> String {
    if summaries.is_empty() {
        return "no JIT plugins".to_string();
    }
    summaries
        .iter()
        .map(|summary| {
            let scope = match &summary.scope {
                ConfigScope::User => "user".to_string(),
                ConfigScope::Project(project) => format!("project:{project}"),
            };
            let state = match (summary.enabled, summary.loaded) {
                (true, true) => "enabled, loaded",
                (true, false) => "enabled, not loaded",
                (false, _) => "disabled",
            };
            let tools = if summary.tools.is_empty() {
                String::new()
            } else {
                format!(" → {}", summary.tools.join(", "))
            };
            format!(
                "- {} ({}, {}, {} bytes, {state}){tools}",
                summary.name, summary.language, scope, summary.code_len
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}
