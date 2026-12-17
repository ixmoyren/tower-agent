//! skill / AGENT.md 的模型、文件与 storage 读写实现。

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, RwLock},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use tower_agent_plugin_sdk::storage::{ConfigScope, Namespace, Storage, StorageError};
use tower_agent_plugin_sdk::vfs::{
    ScopedWorkspace, VfsError, VfsKind, VfsPath, Workspace,
};

/// skill 文件目录中的文件名。
pub const SKILL_FILE_NAME: &str = "SKILL.md";
/// 工作区上下文文件名。
pub const AGENT_MD_FILE_NAME: &str = "AGENT.md";
/// storage 中 skills 的命名空间根。
pub const SKILL_NAMESPACE: &str = "skill";
/// storage 中 `AGENT.md` 的命名空间根。
pub const AGENT_MD_NAMESPACE: &str = "skill.agent_md";
/// storage 中 `AGENT.md` 的 key。
pub const AGENT_MD_KEY: &str = "AGENT.md";
/// 全局本地 skills 目录名（位于 `~/.config/tower-agent/` 下）。
pub const GLOBAL_SKILLS_DIR_NAME: &str = "skills";

/// skill 作用域。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillScope {
    /// 全局（跨工作区）。
    Global,
    /// 当前工作区。
    Workspace,
}

impl SkillScope {
    /// 解析工具/配置中的 scope 字段。
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "global" | "user" => Some(Self::Global),
            "workspace" | "project" | "local" => Some(Self::Workspace),
            _ => None,
        }
    }

    /// 稳定的字符串表示。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Workspace => "workspace",
        }
    }
}

impl std::fmt::Display for SkillScope {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// skill 存储后端。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillBackend {
    /// 本地文件：工作区 VFS 或全局配置目录。
    Local,
    /// SDK 命名空间 storage。
    Storage,
}

impl SkillBackend {
    /// 解析工具/配置中的 backend 字段。
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "local" | "file" | "filesystem" => Some(Self::Local),
            "storage" => Some(Self::Storage),
            _ => None,
        }
    }

    /// 稳定的字符串表示。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Storage => "storage",
        }
    }
}

impl std::fmt::Display for SkillBackend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// skill 错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SkillError {
    /// skill 名称不合法。
    #[error("invalid skill name `{0}`: use 1-64 characters from [A-Za-z0-9._-], without path separators")]
    InvalidName(String),
    /// 找不到 skill。
    #[error("skill `{name}` not found (scope={scope}, backend={backend})")]
    NotFound {
        /// 名称。
        name: String,
        /// 作用域。
        scope: SkillScope,
        /// 后端。
        backend: SkillBackend,
    },
    /// 操作需要 storage，但插件未配置 storage。
    #[error("storage backend is not configured for the skill plugin")]
    StorageUnavailable,
    /// 编辑参数不合法或未匹配。
    #[error("edit failed: {0}")]
    Edit(String),
    /// VFS 错误。
    #[error("vfs error: {0}")]
    Vfs(String),
    /// storage 错误。
    #[error("storage error: {0}")]
    Storage(String),
}

impl From<VfsError> for SkillError {
    fn from(error: VfsError) -> Self {
        Self::Vfs(error.to_string())
    }
}

impl From<StorageError> for SkillError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error.to_string())
    }
}

/// 校验 skill 名称：1-64 个字符，只允许 ASCII 字母数字、`-`、`_`、`.`；
/// 不允许路径分隔符、`.`、`..` 以及以 `.` 开头/结尾。
pub fn validate_skill_name(name: &str) -> Result<(), SkillError> {
    if name.is_empty()
        || name.len() > 64
        || name == "."
        || name == ".."
        || name.starts_with('.')
        || name.ends_with('.')
        || !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return Err(SkillError::InvalidName(name.to_owned()));
    }
    Ok(())
}

/// 一个 skill 文档。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillDocument {
    /// skill 名（在作用域 + 后端内唯一）。
    pub name: String,
    /// 简短描述（来自 frontmatter 或写入参数）。
    pub description: String,
    /// 完整 `SKILL.md` 内容（含 frontmatter）。
    pub content: String,
    /// 作用域。
    pub scope: SkillScope,
    /// 后端。
    pub backend: SkillBackend,
    /// 最后更新时间（Unix 毫秒）；本地文件可能来自 mtime。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
}

/// `AGENT.md` 文档。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentDocument {
    /// 文件内容。
    pub content: String,
    /// 作用域。
    pub scope: SkillScope,
    /// 后端。
    pub backend: SkillBackend,
    /// 最后更新时间（Unix 毫秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
}

/// 列表中的 skill 摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillSummary {
    /// skill 名。
    pub name: String,
    /// 描述。
    pub description: String,
    /// 作用域。
    pub scope: SkillScope,
    /// 后端。
    pub backend: SkillBackend,
    /// 是否已加载到当前 agent 上下文。
    pub loaded: bool,
    /// 最后更新时间。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
}

/// 已加载 skill 的稳定键。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SkillKey {
    /// 作用域。
    pub scope: SkillScope,
    /// 后端。
    pub backend: SkillBackend,
    /// 名称。
    pub name: String,
}

impl SkillKey {
    /// 构造键。
    #[must_use]
    pub fn new(scope: SkillScope, backend: SkillBackend, name: impl Into<String>) -> Self {
        Self {
            scope,
            backend,
            name: name.into(),
        }
    }
}

/// 解析 `SKILL.md` 的 YAML 风格 frontmatter。
///
/// 只解析简单的单行 `key: value`（支持常见的单/双引号包裹），足以读取 `name` 与
/// `description`；其余字段原样保留在 `content` 中。
#[must_use]
pub fn parse_frontmatter(content: &str) -> BTreeMap<String, String> {
    let mut fields = BTreeMap::new();
    let Some(frontmatter) = frontmatter_body(content) else {
        return fields;
    };
    for line in frontmatter.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let mut value = value.trim().to_owned();
        if value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')))
        {
            value = value[1..value.len() - 1].to_owned();
        }
        fields.insert(key, value);
    }
    fields
}

fn frontmatter_body(content: &str) -> Option<&str> {
    let mut lines = content.split_inclusive('\n');
    let first = lines.next()?;
    if first.trim_end_matches(|ch| ch == '\r' || ch == '\n').trim() != "---" {
        return None;
    }
    let start = first.len();
    let mut end = start;
    for line in lines {
        let line_trimmed = line.trim_end_matches(|ch| ch == '\r' || ch == '\n').trim();
        if line_trimmed == "---" {
            return Some(&content[start..end]);
        }
        end += line.len();
    }
    None
}

/// 把 skill 内容规范化成 `SKILL.md`：没有 frontmatter 时自动加上 `name` / `description`。
///
/// 已经带 frontmatter 的内容保持原文；调用方传入的 `description` 只作为解析不到
/// frontmatter 描述时的回退值。
#[must_use]
pub fn format_skill_content(name: &str, description: &str, content: &str) -> String {
    if frontmatter_body(content).is_some() {
        return content.to_owned();
    }
    let clean_description = description.replace(['\r', '\n'], " ");
    let trimmed = clean_description.trim();
    if trimmed.is_empty() {
        format!("---\nname: {name}\n---\n\n{content}")
    } else {
        format!("---\nname: {name}\ndescription: {trimmed}\n---\n\n{content}")
    }
}

fn description_from_content(content: &str, fallback: &str) -> String {
    parse_frontmatter(content)
        .get("description")
        .cloned()
        .unwrap_or_else(|| fallback.to_owned())
}

/// 某个 storage 作用域下的 skill 命名空间。
#[must_use]
pub fn skill_namespace(scope: &ConfigScope) -> Namespace {
    scope.namespace(SKILL_NAMESPACE)
}

/// 某个 storage 作用域下的 `AGENT.md` 命名空间。
#[must_use]
pub fn agent_md_namespace(scope: &ConfigScope) -> Namespace {
    scope.namespace(AGENT_MD_NAMESPACE)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredSkill {
    name: String,
    description: String,
    content: String,
    #[serde(default)]
    updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredAgentMd {
    content: String,
    #[serde(default)]
    updated_at: i64,
}

#[derive(Clone)]
struct LocalRoot {
    scope: ScopedWorkspace,
    skills_dir: VfsPath,
    agent_md: VfsPath,
}

/// skill 与 AGENT.md 的读写、列举和动态加载状态管理器。
#[derive(Clone)]
pub struct SkillManager {
    workspace: Workspace,
    workspace_scope: ScopedWorkspace,
    global_root: PathBuf,
    storage: Option<Arc<dyn Storage>>,
    project: ConfigScope,
    loaded: Arc<RwLock<BTreeMap<SkillKey, SkillDocument>>>,
}

impl std::fmt::Debug for SkillManager {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SkillManager")
            .field("workspace", &self.workspace.host_root())
            .field("global_root", &self.global_root)
            .field("has_storage", &self.storage.is_some())
            .field("project", &self.project)
            .finish_non_exhaustive()
    }
}

impl SkillManager {
    /// 用工作区构造；全局本地根默认是 `~/.config/tower-agent`。
    ///
    /// 当前实现不自动创建全局目录，只有首次执行全局本地操作时才会创建。
    #[must_use]
    pub fn new(workspace: Workspace) -> Self {
        let global_root = dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("tower-agent");
        let project = workspace
            .host_root()
            .map(ConfigScope::from_working_dir)
            .unwrap_or_else(|| ConfigScope::project(workspace.id().as_str()));
        Self::with_roots(workspace, global_root, project, None)
    }

    /// 覆盖全局根目录（测试或自定义宿主布局用），保留 storage/project/已加载状态。
    #[must_use]
    pub fn with_global_root(mut self, global_root: impl Into<PathBuf>) -> Self {
        self.global_root = global_root.into();
        self
    }

    fn with_roots(
        workspace: Workspace,
        global_root: PathBuf,
        project: ConfigScope,
        storage: Option<Arc<dyn Storage>>,
    ) -> Self {
        let workspace_scope = ScopedWorkspace::read_write(workspace.clone());
        Self {
            workspace,
            workspace_scope,
            global_root,
            storage,
            project,
            loaded: Arc::new(RwLock::new(BTreeMap::new())),
        }
    }

    /// 配置 storage 后端与工作区项目作用域。
    #[must_use]
    pub fn with_storage(mut self, storage: Arc<dyn Storage>) -> Self {
        self.storage = Some(storage);
        self
    }

    /// 覆盖工作区项目作用域。
    #[must_use]
    pub fn with_project(mut self, project: ConfigScope) -> Self {
        self.project = project;
        self
    }

    /// 当前工作区。
    #[must_use]
    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    /// 当前项目作用域。
    #[must_use]
    pub fn project(&self) -> &ConfigScope {
        &self.project
    }

    /// 是否配置了 storage。
    #[must_use]
    pub fn has_storage(&self) -> bool {
        self.storage.is_some()
    }

    fn storage_scope(&self, scope: SkillScope) -> ConfigScope {
        match scope {
            SkillScope::Global => ConfigScope::User,
            SkillScope::Workspace => self.project.clone(),
        }
    }

    fn storage(&self) -> Result<&Arc<dyn Storage>, SkillError> {
        self.storage.as_ref().ok_or(SkillError::StorageUnavailable)
    }

    fn local_root(&self, scope: SkillScope) -> Result<LocalRoot, SkillError> {
        match scope {
            SkillScope::Global => {
                let workspace = Workspace::local(&self.global_root)?;
                let scope = ScopedWorkspace::read_write(workspace);
                Ok(LocalRoot {
                    scope,
                    skills_dir: VfsPath::parse("/skills")?,
                    agent_md: VfsPath::parse("/AGENT.md")?,
                })
            }
            SkillScope::Workspace => {
                let scope = self.workspace_scope.clone();
                let skills_dir = scope.config_path().join("skills")?;
                let agent_md = VfsPath::parse("/AGENT.md")?;
                Ok(LocalRoot {
                    scope,
                    skills_dir,
                    agent_md,
                })
            }
        }
    }

    fn skill_dir(root: &LocalRoot, name: &str) -> Result<VfsPath, SkillError> {
        Ok(root.skills_dir.join(name)?)
    }

    fn skill_file(root: &LocalRoot, name: &str) -> Result<VfsPath, SkillError> {
        Ok(Self::skill_dir(root, name)?.join(SKILL_FILE_NAME)?)
    }

    /// 列出 skills；`scope` / `backend` 为 `None` 时列出全部可用来源。
    pub async fn list(
        &self,
        scope: Option<SkillScope>,
        backend: Option<SkillBackend>,
    ) -> Result<Vec<SkillDocument>, SkillError> {
        let scopes: Vec<SkillScope> = scope
            .map(|scope| vec![scope])
            .unwrap_or_else(|| vec![SkillScope::Global, SkillScope::Workspace]);
        let backends: Vec<SkillBackend> = backend
            .map(|backend| vec![backend])
            .unwrap_or_else(|| vec![SkillBackend::Local, SkillBackend::Storage]);
        let mut documents = Vec::new();
        if backend == Some(SkillBackend::Storage) && self.storage.is_none() {
            return Err(SkillError::StorageUnavailable);
        }
        for scope in scopes {
            for backend in &backends {
                match backend {
                    SkillBackend::Local => documents.extend(self.list_local(scope).await?),
                    SkillBackend::Storage => {
                        if self.storage.is_some() {
                            documents.extend(self.list_storage(scope).await?);
                        }
                    }
                }
            }
        }
        documents.sort_by(|left, right| {
            (left.scope, left.backend, left.name.as_str()).cmp(&(
                right.scope,
                right.backend,
                right.name.as_str(),
            ))
        });
        Ok(documents)
    }

    async fn list_local(&self, scope: SkillScope) -> Result<Vec<SkillDocument>, SkillError> {
        let root = self.local_root(scope)?;
        let entries = match root.scope.read_dir(root.skills_dir.as_str()).await {
            Ok(entries) => entries,
            Err(VfsError::NotFound(_)) => return Ok(Vec::new()),
            Err(error) => return Err(SkillError::from(error)),
        };
        let mut documents = Vec::new();
        for entry in entries {
            if entry.kind != VfsKind::Directory {
                continue;
            }
            let Some(name) = entry.path.file_name() else {
                continue;
            };
            if validate_skill_name(name).is_err() {
                continue;
            }
            let file = Self::skill_file(&root, name)?;
            let bytes = match root.scope.read(file.as_str()).await {
                Ok(bytes) => bytes,
                Err(VfsError::NotFound(_)) => continue,
                Err(error) => return Err(SkillError::from(error)),
            };
            let content = String::from_utf8_lossy(&bytes).into_owned();
            let fields = parse_frontmatter(&content);
            let description = fields.get("description").cloned().unwrap_or_default();
            let updated_at = root
                .scope
                .stat(file.as_str())
                .await
                .ok()
                .and_then(|metadata| metadata.last_modified)
                .and_then(system_time_ms);
            documents.push(SkillDocument {
                name: name.to_owned(),
                description,
                content,
                scope,
                backend: SkillBackend::Local,
                updated_at,
            });
        }
        Ok(documents)
    }

    async fn list_storage(&self, scope: SkillScope) -> Result<Vec<SkillDocument>, SkillError> {
        let storage = self.storage()?;
        let namespace = skill_namespace(&self.storage_scope(scope));
        let entries = storage.list(&namespace, None).await?;
        let mut documents = Vec::with_capacity(entries.len());
        for entry in entries {
            let stored: StoredSkill = serde_json::from_value(entry.value)
                .map_err(|error| SkillError::Storage(error.to_string()))?;
            documents.push(SkillDocument {
                name: stored.name,
                description: stored.description,
                content: stored.content,
                scope,
                backend: SkillBackend::Storage,
                updated_at: Some(stored.updated_at),
            });
        }
        Ok(documents)
    }

    /// 读取一个 skill。
    pub async fn read(
        &self,
        name: &str,
        scope: SkillScope,
        backend: SkillBackend,
    ) -> Result<SkillDocument, SkillError> {
        validate_skill_name(name)?;
        match backend {
            SkillBackend::Local => {
                let root = self.local_root(scope)?;
                let file = Self::skill_file(&root, name)?;
                let bytes = match root.scope.read(file.as_str()).await {
                    Ok(bytes) => bytes,
                    Err(VfsError::NotFound(_)) => {
                        return Err(SkillError::NotFound {
                            name: name.to_owned(),
                            scope,
                            backend,
                        });
                    }
                    Err(error) => return Err(SkillError::from(error)),
                };
                let content = String::from_utf8_lossy(&bytes).into_owned();
                let fields = parse_frontmatter(&content);
                let updated_at = root
                    .scope
                    .stat(file.as_str())
                    .await
                    .ok()
                    .and_then(|metadata| metadata.last_modified)
                    .and_then(system_time_ms);
                Ok(SkillDocument {
                    name: name.to_owned(),
                    description: fields.get("description").cloned().unwrap_or_default(),
                    content,
                    scope,
                    backend,
                    updated_at,
                })
            }
            SkillBackend::Storage => {
                let storage = self.storage()?;
                let namespace = skill_namespace(&self.storage_scope(scope));
                let stored = storage
                    .get(&namespace, name)
                    .await?
                    .map(|entry| serde_json::from_value::<StoredSkill>(entry.value))
                    .transpose()
                    .map_err(|error| SkillError::Storage(error.to_string()))?;
                let stored = stored.ok_or_else(|| SkillError::NotFound {
                    name: name.to_owned(),
                    scope,
                    backend,
                })?;
                Ok(SkillDocument {
                    name: stored.name,
                    description: stored.description,
                    content: stored.content,
                    scope,
                    backend,
                    updated_at: Some(stored.updated_at),
                })
            }
        }
    }

    /// 创建或覆盖一个 skill。
    pub async fn write(
        &self,
        name: &str,
        description: &str,
        content: &str,
        scope: SkillScope,
        backend: SkillBackend,
    ) -> Result<SkillDocument, SkillError> {
        validate_skill_name(name)?;
        let content = format_skill_content(name, description, content);
        let description = description_from_content(&content, description);
        let document = match backend {
            SkillBackend::Local => {
                let root = self.local_root(scope)?;
                let file = Self::skill_file(&root, name)?;
                root.scope
                    .write_atomic(file.as_str(), content.as_bytes())
                    .await?;
                let updated_at = root
                    .scope
                    .stat(file.as_str())
                    .await
                    .ok()
                    .and_then(|metadata| metadata.last_modified)
                    .and_then(system_time_ms);
                SkillDocument {
                    name: name.to_owned(),
                    description,
                    content,
                    scope,
                    backend,
                    updated_at,
                }
            }
            SkillBackend::Storage => {
                let storage = self.storage()?;
                let updated_at = now_ms();
                let stored = StoredSkill {
                    name: name.to_owned(),
                    description: description.clone(),
                    content: content.clone(),
                    updated_at,
                };
                let namespace = skill_namespace(&self.storage_scope(scope));
                let value = serde_json::to_value(&stored)
                    .map_err(|error| SkillError::Storage(error.to_string()))?;
                storage.put(&namespace, name, value).await?;
                storage.flush().await?;
                SkillDocument {
                    name: name.to_owned(),
                    description,
                    content,
                    scope,
                    backend,
                    updated_at: Some(updated_at),
                }
            }
        };
        self.refresh_loaded(&document);
        Ok(document)
    }

    /// 编辑 skill 内容（精确文本替换）。
    pub async fn edit(
        &self,
        name: &str,
        old_text: &str,
        new_text: &str,
        replace_all: bool,
        scope: SkillScope,
        backend: SkillBackend,
    ) -> Result<SkillDocument, SkillError> {
        if old_text.is_empty() {
            return Err(SkillError::Edit("old_text must not be empty".to_owned()));
        }
        let current = self.read(name, scope, backend).await?;
        let matches = current.content.matches(old_text).count();
        if matches == 0 {
            return Err(SkillError::Edit(format!(
                "old_text not found in skill `{name}`"
            )));
        }
        if matches > 1 && !replace_all {
            return Err(SkillError::Edit(format!(
                "old_text occurs {matches} times in skill `{name}`; pass replace_all=true or provide more context"
            )));
        }
        let content = if replace_all {
            current.content.replace(old_text, new_text)
        } else {
            current.content.replacen(old_text, new_text, 1)
        };
        let description = description_from_content(&content, &current.description);
        let document = match backend {
            SkillBackend::Local => {
                let root = self.local_root(scope)?;
                let file = Self::skill_file(&root, name)?;
                root.scope
                    .write_atomic(file.as_str(), content.as_bytes())
                    .await?;
                let updated_at = root
                    .scope
                    .stat(file.as_str())
                    .await
                    .ok()
                    .and_then(|metadata| metadata.last_modified)
                    .and_then(system_time_ms);
                SkillDocument {
                    name: name.to_owned(),
                    description,
                    content,
                    scope,
                    backend,
                    updated_at,
                }
            }
            SkillBackend::Storage => {
                let storage = self.storage()?;
                let updated_at = now_ms();
                let stored = StoredSkill {
                    name: name.to_owned(),
                    description: description.clone(),
                    content: content.clone(),
                    updated_at,
                };
                let namespace = skill_namespace(&self.storage_scope(scope));
                let value = serde_json::to_value(&stored)
                    .map_err(|error| SkillError::Storage(error.to_string()))?;
                storage.put(&namespace, name, value).await?;
                storage.flush().await?;
                SkillDocument {
                    name: name.to_owned(),
                    description,
                    content,
                    scope,
                    backend,
                    updated_at: Some(updated_at),
                }
            }
        };
        self.refresh_loaded(&document);
        Ok(document)
    }

    /// 删除一个 skill；返回是否确实存在并删除。
    pub async fn delete(
        &self,
        name: &str,
        scope: SkillScope,
        backend: SkillBackend,
    ) -> Result<bool, SkillError> {
        validate_skill_name(name)?;
        let existed = match backend {
            SkillBackend::Local => {
                let root = self.local_root(scope)?;
                let dir = Self::skill_dir(&root, name)?;
                match root.scope.remove(dir.as_str(), true).await {
                    Ok(()) => true,
                    Err(VfsError::NotFound(_)) => false,
                    Err(error) => return Err(SkillError::from(error)),
                }
            }
            SkillBackend::Storage => {
                let storage = self.storage()?;
                let namespace = skill_namespace(&self.storage_scope(scope));
                let existed = storage.get(&namespace, name).await?.is_some();
                if existed {
                    storage.delete(&namespace, name).await?;
                    storage.flush().await?;
                }
                existed
            }
        };
        if existed {
            self.loaded
                .write()
                .expect("skill loaded map poisoned")
                .remove(&SkillKey::new(scope, backend, name));
        }
        Ok(existed)
    }

    /// 读取 `AGENT.md`；不存在返回 `None`。
    pub async fn read_agent_md(
        &self,
        scope: SkillScope,
        backend: SkillBackend,
    ) -> Result<Option<AgentDocument>, SkillError> {
        match backend {
            SkillBackend::Local => {
                let root = self.local_root(scope)?;
                let bytes = match root.scope.read(root.agent_md.as_str()).await {
                    Ok(bytes) => bytes,
                    Err(VfsError::NotFound(_)) => return Ok(None),
                    Err(error) => return Err(SkillError::from(error)),
                };
                let updated_at = root
                    .scope
                    .stat(root.agent_md.as_str())
                    .await
                    .ok()
                    .and_then(|metadata| metadata.last_modified)
                    .and_then(system_time_ms);
                Ok(Some(AgentDocument {
                    content: String::from_utf8_lossy(&bytes).into_owned(),
                    scope,
                    backend,
                    updated_at,
                }))
            }
            SkillBackend::Storage => {
                let storage = self.storage()?;
                let namespace = agent_md_namespace(&self.storage_scope(scope));
                let Some(entry) = storage.get(&namespace, AGENT_MD_KEY).await? else {
                    return Ok(None);
                };
                let stored: StoredAgentMd = serde_json::from_value(entry.value)
                    .map_err(|error| SkillError::Storage(error.to_string()))?;
                Ok(Some(AgentDocument {
                    content: stored.content,
                    scope,
                    backend,
                    updated_at: Some(stored.updated_at),
                }))
            }
        }
    }

    /// 写入或覆盖 `AGENT.md`。
    pub async fn write_agent_md(
        &self,
        content: &str,
        scope: SkillScope,
        backend: SkillBackend,
    ) -> Result<AgentDocument, SkillError> {
        match backend {
            SkillBackend::Local => {
                let root = self.local_root(scope)?;
                root.scope
                    .write_atomic(root.agent_md.as_str(), content.as_bytes())
                    .await?;
                let updated_at = root
                    .scope
                    .stat(root.agent_md.as_str())
                    .await
                    .ok()
                    .and_then(|metadata| metadata.last_modified)
                    .and_then(system_time_ms);
                Ok(AgentDocument {
                    content: content.to_owned(),
                    scope,
                    backend,
                    updated_at,
                })
            }
            SkillBackend::Storage => {
                let storage = self.storage()?;
                let updated_at = now_ms();
                let stored = StoredAgentMd {
                    content: content.to_owned(),
                    updated_at,
                };
                let namespace = agent_md_namespace(&self.storage_scope(scope));
                let value = serde_json::to_value(&stored)
                    .map_err(|error| SkillError::Storage(error.to_string()))?;
                storage.put(&namespace, AGENT_MD_KEY, value).await?;
                storage.flush().await?;
                Ok(AgentDocument {
                    content: content.to_owned(),
                    scope,
                    backend,
                    updated_at: Some(updated_at),
                })
            }
        }
    }

    /// 动态加载一个 skill 到当前 agent 上下文。
    pub async fn load_skill(
        &self,
        name: &str,
        scope: SkillScope,
        backend: SkillBackend,
    ) -> Result<SkillDocument, SkillError> {
        let document = self.read(name, scope, backend).await?;
        self.loaded
            .write()
            .expect("skill loaded map poisoned")
            .insert(SkillKey::new(scope, backend, name), document.clone());
        Ok(document)
    }

    /// 卸载已加载 skill；参数为空表示匹配全部。返回被卸载的键。
    #[must_use]
    pub fn unload_skills(
        &self,
        name: Option<&str>,
        scope: Option<SkillScope>,
        backend: Option<SkillBackend>,
    ) -> Vec<SkillKey> {
        let mut loaded = self.loaded.write().expect("skill loaded map poisoned");
        let keys: Vec<SkillKey> = loaded
            .keys()
            .filter(|key| {
                name.is_none_or(|name| key.name == name)
                    && scope.is_none_or(|scope| key.scope == scope)
                    && backend.is_none_or(|backend| key.backend == backend)
            })
            .cloned()
            .collect();
        for key in &keys {
            loaded.remove(key);
        }
        keys
    }

    /// 当前已加载的 skill 快照。
    #[must_use]
    pub fn loaded_skills(&self) -> Vec<SkillDocument> {
        self.loaded
            .read()
            .expect("skill loaded map poisoned")
            .values()
            .cloned()
            .collect()
    }

    /// 某个 skill 是否已加载。
    #[must_use]
    pub fn is_loaded(&self, name: &str, scope: SkillScope, backend: SkillBackend) -> bool {
        self.loaded
            .read()
            .expect("skill loaded map poisoned")
            .contains_key(&SkillKey::new(scope, backend, name))
    }

    /// 构造 skill 摘要列表（带 loaded 状态）。
    pub async fn summaries(
        &self,
        scope: Option<SkillScope>,
        backend: Option<SkillBackend>,
    ) -> Result<Vec<SkillSummary>, SkillError> {
        let documents = self.list(scope, backend).await?;
        Ok(documents
            .into_iter()
            .map(|document| SkillSummary {
                loaded: self.is_loaded(&document.name, document.scope, document.backend),
                name: document.name,
                description: document.description,
                scope: document.scope,
                backend: document.backend,
                updated_at: document.updated_at,
            })
            .collect())
    }

    fn refresh_loaded(&self, document: &SkillDocument) {
        let key = SkillKey::new(document.scope, document.backend, document.name.clone());
        let mut loaded = self.loaded.write().expect("skill loaded map poisoned");
        if loaded.contains_key(&key) {
            loaded.insert(key, document.clone());
        }
    }

    /// 生成注入 system prompt 的动态上下文：
    ///
    /// - 全局 / 工作区的 `AGENT.md`（local 以及配置了 storage 时的 storage 版本）；
    /// - 可用 skill 的索引（名称 + 描述）；
    /// - 已加载 skill 的完整内容。
    pub async fn prompt_context(&self) -> Result<String, SkillError> {
        let mut parts = Vec::new();
        let mut backends = vec![SkillBackend::Local];
        if self.storage.is_some() {
            backends.push(SkillBackend::Storage);
        }
        for scope in [SkillScope::Global, SkillScope::Workspace] {
            for backend in &backends {
                if let Some(document) = self.read_agent_md(scope, *backend).await?
                    && !document.content.trim().is_empty()
                {
                    parts.push(format!(
                        "## AGENT.md ({scope}/{backend})\n\n{}",
                        document.content.trim()
                    ));
                }
            }
        }

        let summaries = self.summaries(None, None).await?;
        if !summaries.is_empty() {
            let mut section = String::from(
                "## Available skills\n\nUse `skill_load` to load a skill's full instructions and `skill_unload` to remove them.",
            );
            for summary in summaries {
                let description = if summary.description.trim().is_empty() {
                    "(no description)"
                } else {
                    summary.description.trim()
                };
                let loaded = if summary.loaded { " [loaded]" } else { "" };
                section.push_str(&format!(
                    "\n- `{}` ({}/{}){loaded}: {description}",
                    summary.name, summary.scope, summary.backend
                ));
            }
            parts.push(section);
        }

        let loaded = self.loaded_skills();
        if !loaded.is_empty() {
            let mut section = String::from("## Loaded skills");
            for document in loaded {
                section.push_str(&format!(
                    "\n\n### {} ({}/{})\n\n{}",
                    document.name,
                    document.scope,
                    document.backend,
                    document.content.trim()
                ));
            }
            parts.push(section);
        }

        Ok(parts.join("\n\n"))
    }
}

fn now_ms() -> i64 {
    system_time_ms(SystemTime::now()).unwrap_or(0)
}

fn system_time_ms(time: SystemTime) -> Option<i64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
}
