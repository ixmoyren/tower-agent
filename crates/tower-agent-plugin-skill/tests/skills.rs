//! Skill plugin integration tests.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use futures_util::future::BoxFuture;
use futures_util::StreamExt as _;
use serde_json::{Value, json};
use tower::{Service, ServiceExt as _};
use tower_agent_plugin_sdk::{
    StaticPlugin,
    storage::{
        Namespace, Storage, StorageEntry, StorageFuture,
    },
    vfs::Workspace,
};
use tower_agent_plugin_skill::{
    AGENT_MD_WRITE_TOOL, SKILL_EDIT_TOOL, SKILL_LIST_TOOL, SKILL_LOAD_TOOL, SKILL_READ_TOOL,
    SKILL_UNLOAD_TOOL, SKILL_WRITE_TOOL, SkillBackend, SkillManager, SkillPlugin, SkillScope,
};
use tower_agent_provider::{Arguments, ToolCall};
use tower_agent_runtime::{
    AgentError, AgentRequest, AgentResponse, AgentServiceExt as _, AgentTool, ToolCallRequest,
};

#[derive(Clone, Default)]
struct MemoryStorage {
    entries: Arc<Mutex<BTreeMap<(Namespace, String), Value>>>,
}

impl Storage for MemoryStorage {
    fn get(&self, namespace: &Namespace, key: &str) -> StorageFuture<'_, Option<StorageEntry>> {
        let namespace = namespace.clone();
        let key = key.to_owned();
        Box::pin(async move {
            Ok(self
                .entries
                .lock()
                .expect("memory storage poisoned")
                .get(&(namespace, key.clone()))
                .cloned()
                .map(|value| StorageEntry { key, value }))
        })
    }

    fn put(&self, namespace: &Namespace, key: &str, value: Value) -> StorageFuture<'_, ()> {
        let namespace = namespace.clone();
        let key = key.to_owned();
        Box::pin(async move {
            self.entries
                .lock()
                .expect("memory storage poisoned")
                .insert((namespace, key), value);
            Ok(())
        })
    }

    fn delete(&self, namespace: &Namespace, key: &str) -> StorageFuture<'_, ()> {
        let namespace = namespace.clone();
        let key = key.to_owned();
        Box::pin(async move {
            self.entries
                .lock()
                .expect("memory storage poisoned")
                .remove(&(namespace, key));
            Ok(())
        })
    }

    fn list(
        &self,
        namespace: &Namespace,
        prefix: Option<&str>,
    ) -> StorageFuture<'_, Vec<StorageEntry>> {
        let namespace = namespace.clone();
        let prefix = prefix.map(str::to_owned);
        Box::pin(async move {
            let mut entries: Vec<StorageEntry> = self
                .entries
                .lock()
                .expect("memory storage poisoned")
                .iter()
                .filter(|((candidate, key), _)| {
                    candidate == &namespace
                        && prefix
                            .as_deref()
                            .is_none_or(|prefix| key.starts_with(prefix))
                })
                .map(|((_, key), value)| StorageEntry {
                    key: key.clone(),
                    value: value.clone(),
                })
                .collect();
            entries.sort_by(|left, right| left.key.cmp(&right.key));
            Ok(entries)
        })
    }

    fn list_namespaces(&self) -> StorageFuture<'_, Vec<Namespace>> {
        Box::pin(async move {
            let mut namespaces: Vec<Namespace> = self
                .entries
                .lock()
                .expect("memory storage poisoned")
                .keys()
                .map(|(namespace, _)| namespace.clone())
                .collect();
            namespaces.sort();
            namespaces.dedup();
            Ok(namespaces)
        })
    }

    fn flush(&self) -> StorageFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

fn manager(workspace: &std::path::Path, global: &std::path::Path) -> SkillManager {
    SkillManager::new(Workspace::local(workspace).expect("workspace")).with_global_root(global)
}

fn request(name: &str, arguments: Value) -> ToolCallRequest {
    ToolCallRequest::new(ToolCall {
        id: format!("skill:{name}"),
        name: name.to_owned(),
        arguments: Arguments::from(arguments.as_object().cloned().unwrap_or_default()),
        thought_signature: None,
        namespace: None,
    })
}

fn tool(tools: &[AgentTool], name: &str) -> AgentTool {
    tools
        .iter()
        .find(|tool| tool.name() == name)
        .unwrap_or_else(|| panic!("missing tool `{name}`"))
        .clone()
}

async fn call_tool(
    tools: &[AgentTool],
    name: &str,
    arguments: Value,
) -> tower_agent_runtime::AgentToolResult {
    let tool = tool(tools, name);
    let stream = tool
        .service()
        .clone()
        .oneshot(request(name, arguments))
        .await
        .expect("tool call");
    let results: Vec<_> = stream.collect().await;
    results.into_iter().next().expect("result")
}

fn text_of(result: &tower_agent_runtime::AgentToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            tower_agent_provider::ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn local_workspace_skill_crud_round_trip() {
    let workspace = tempfile::tempdir().expect("workspace");
    let global = tempfile::tempdir().expect("global");
    let manager = manager(workspace.path(), global.path());

    let written = manager
        .write(
            "demo-skill",
            "Demo description",
            "# Instructions\n\nDo the thing.\n",
            SkillScope::Workspace,
            SkillBackend::Local,
        )
        .await
        .expect("write");
    assert_eq!(written.name, "demo-skill");
    assert_eq!(written.description, "Demo description");
    assert_eq!(written.scope, SkillScope::Workspace);
    assert!(
        written
            .content
            .starts_with("---\nname: demo-skill\ndescription: Demo description\n---")
    );
    assert!(
        workspace
            .path()
            .join(".tower-agent/config/skills/demo-skill/SKILL.md")
            .is_file()
    );

    let listed = manager
        .list(Some(SkillScope::Workspace), Some(SkillBackend::Local))
        .await
        .expect("list");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].description, "Demo description");

    let edited = manager
        .edit(
            "demo-skill",
            "Do the thing.",
            "Do the new thing.",
            false,
            SkillScope::Workspace,
            SkillBackend::Local,
        )
        .await
        .expect("edit");
    assert!(edited.content.contains("Do the new thing."));

    assert!(
        manager
            .delete("demo-skill", SkillScope::Workspace, SkillBackend::Local)
            .await
            .expect("delete")
    );
    assert!(
        manager
            .read("demo-skill", SkillScope::Workspace, SkillBackend::Local)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn global_and_workspace_local_skills_are_isolated() {
    let workspace = tempfile::tempdir().expect("workspace");
    let global = tempfile::tempdir().expect("global");
    let manager = manager(workspace.path(), global.path());

    manager
        .write(
            "shared-name",
            "global",
            "global body",
            SkillScope::Global,
            SkillBackend::Local,
        )
        .await
        .expect("write global");
    manager
        .write(
            "shared-name",
            "workspace",
            "workspace body",
            SkillScope::Workspace,
            SkillBackend::Local,
        )
        .await
        .expect("write workspace");

    assert_eq!(
        manager
            .read("shared-name", SkillScope::Global, SkillBackend::Local)
            .await
            .unwrap()
            .description,
        "global"
    );
    assert_eq!(
        manager
            .read("shared-name", SkillScope::Workspace, SkillBackend::Local)
            .await
            .unwrap()
            .description,
        "workspace"
    );
    assert!(global.path().join("skills/shared-name/SKILL.md").is_file());
}

#[tokio::test]
async fn storage_skills_support_global_and_workspace_scopes() {
    let workspace = tempfile::tempdir().expect("workspace");
    let global = tempfile::tempdir().expect("global");
    let storage = Arc::new(MemoryStorage::default());
    let manager = manager(workspace.path(), global.path()).with_storage(storage);

    manager
        .write(
            "demo",
            "global storage",
            "global body",
            SkillScope::Global,
            SkillBackend::Storage,
        )
        .await
        .expect("write global storage");
    manager
        .write(
            "demo",
            "workspace storage",
            "workspace body",
            SkillScope::Workspace,
            SkillBackend::Storage,
        )
        .await
        .expect("write workspace storage");

    let global_doc = manager
        .read("demo", SkillScope::Global, SkillBackend::Storage)
        .await
        .unwrap();
    assert_eq!(global_doc.description, "global storage");
    assert!(global_doc.content.contains("global body"));
    let workspace_doc = manager
        .read("demo", SkillScope::Workspace, SkillBackend::Storage)
        .await
        .unwrap();
    assert_eq!(workspace_doc.description, "workspace storage");

    let listed = manager
        .list(Some(SkillScope::Workspace), Some(SkillBackend::Storage))
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);

    manager
        .edit(
            "demo",
            "global body",
            "updated",
            false,
            SkillScope::Global,
            SkillBackend::Storage,
        )
        .await
        .expect("edit storage");
    assert!(
        manager
            .read("demo", SkillScope::Global, SkillBackend::Storage)
            .await
            .unwrap()
            .content
            .contains("updated")
    );

    manager
        .write_agent_md(
            "Use storage instructions",
            SkillScope::Workspace,
            SkillBackend::Storage,
        )
        .await
        .unwrap();
    let agent = manager
        .read_agent_md(SkillScope::Workspace, SkillBackend::Storage)
        .await
        .unwrap()
        .expect("agent md");
    assert_eq!(agent.content, "Use storage instructions");
}

#[tokio::test]
async fn tools_manage_skills_and_agent_md_with_dynamic_load_unload() {
    let workspace = tempfile::tempdir().expect("workspace");
    let global = tempfile::tempdir().expect("global");
    let storage = Arc::new(MemoryStorage::default());
    let manager = manager(workspace.path(), global.path()).with_storage(storage);
    let plugin = SkillPlugin::from_manager(manager.clone());
    let tools = plugin.tools();
    assert_eq!(tools.len(), 9);

    let result = call_tool(
        &tools,
        SKILL_WRITE_TOOL,
        json!({
            "name": "tool-skill",
            "description": "via tool",
            "content": "# Body\n\ninstruction",
        }),
    )
    .await;
    assert!(!result.is_error, "{}", text_of(&result));

    let read = call_tool(&tools, SKILL_READ_TOOL, json!({ "name": "tool-skill" })).await;
    assert!(text_of(&read).contains("instruction"));

    let list = call_tool(&tools, SKILL_LIST_TOOL, json!({})).await;
    assert!(text_of(&list).contains("tool-skill"));
    assert!(text_of(&list).contains("via tool"));

    let edit = call_tool(
        &tools,
        SKILL_EDIT_TOOL,
        json!({ "name": "tool-skill", "old_text": "instruction", "new_text": "new instruction" }),
    )
    .await;
    assert!(!edit.is_error, "{}", text_of(&edit));

    let load = call_tool(&tools, SKILL_LOAD_TOOL, json!({ "name": "tool-skill" })).await;
    assert!(!load.is_error, "{}", text_of(&load));
    assert!(text_of(&load).contains("new instruction"));
    assert!(manager.is_loaded("tool-skill", SkillScope::Workspace, SkillBackend::Local));

    let context = manager.prompt_context().await.expect("context");
    assert!(context.contains("tool-skill"));
    assert!(context.contains("new instruction"));

    let agent = call_tool(
        &tools,
        AGENT_MD_WRITE_TOOL,
        json!({ "content": "Workspace-specific instructions" }),
    )
    .await;
    assert!(!agent.is_error, "{}", text_of(&agent));
    let context = manager.prompt_context().await.expect("context");
    assert!(context.contains("Workspace-specific instructions"));

    let unload = call_tool(&tools, SKILL_UNLOAD_TOOL, json!({ "name": "tool-skill" })).await;
    assert!(!unload.is_error, "{}", text_of(&unload));
    assert!(!manager.is_loaded("tool-skill", SkillScope::Workspace, SkillBackend::Local));
    let context = manager.prompt_context().await.expect("context");
    assert!(!context.contains("new instruction"));
}

#[derive(Clone)]
struct Capture {
    seen: Arc<Mutex<Vec<AgentRequest>>>,
}

impl Service<AgentRequest> for Capture {
    type Response = AgentResponse;
    type Error = AgentError;
    type Future = BoxFuture<'static, Result<AgentResponse, AgentError>>;

    fn poll_ready(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: AgentRequest) -> Self::Future {
        self.seen.lock().expect("seen poisoned").push(request);
        Box::pin(async {
            Ok(AgentResponse {
                messages: Vec::new(),
                text: String::new(),
                usage: Default::default(),
                stop_reason: None,
            })
        })
    }
}

#[tokio::test]
async fn agent_layer_injects_loaded_skills_into_request_sections() {
    let workspace = tempfile::tempdir().expect("workspace");
    let global = tempfile::tempdir().expect("global");
    let manager = manager(workspace.path(), global.path());
    manager
        .write(
            "dynamic",
            "dynamic skill",
            "dynamic body",
            SkillScope::Workspace,
            SkillBackend::Local,
        )
        .await
        .expect("write");

    let plugin = SkillPlugin::from_manager(manager.clone());
    let layers = plugin.agent_layers();
    assert_eq!(layers.len(), 1);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let capture = Capture {
        seen: Arc::clone(&seen),
    };
    let service = layers[0].apply(capture.boxed_agent());

    let _ = service
        .clone()
        .oneshot(AgentRequest::default())
        .await
        .unwrap();
    let first = seen.lock().unwrap().pop().unwrap();
    let section = first
        .system_prompt_sections
        .get("skills")
        .cloned()
        .flatten()
        .unwrap_or_default();
    assert!(section.contains("Available skills"));
    assert!(section.contains("dynamic"));
    assert!(!section.contains("dynamic body"));

    manager
        .load_skill("dynamic", SkillScope::Workspace, SkillBackend::Local)
        .await
        .unwrap();
    let _ = service
        .clone()
        .oneshot(AgentRequest::default())
        .await
        .unwrap();
    let second = seen.lock().unwrap().pop().unwrap();
    let section = second
        .system_prompt_sections
        .get("skills")
        .cloned()
        .flatten()
        .unwrap_or_default();
    assert!(section.contains("Loaded skills"));
    assert!(section.contains("dynamic body"));

    let _ = manager.unload_skills(Some("dynamic"), None, None);
    let _ = service.oneshot(AgentRequest::default()).await.unwrap();
    let third = seen.lock().unwrap().pop().unwrap();
    let section = third
        .system_prompt_sections
        .get("skills")
        .cloned()
        .flatten()
        .unwrap_or_default();
    assert!(!section.contains("dynamic body"));
}
