//! 插件 SDK 的可选 `storage` feature 对外提供的**通用持久化能力**。
//!
//! 这里只定义与业务无关的「命名空间键值存储」：插件用 [`Namespace`] 声明自己的
//! 命名空间，然后在该命名空间里做单值 / 批量读写、查询、更新与删除。具体业务
//! （配置、凭据、会话、历史、记忆、脚本）都以各自的命名空间适配器的形式建立在
//! 这套通用能力之上：
//!
//! - `config`：`config.user` / `config.project.<项目 id>`；
//! - `provider`：`provider`；
//! - `session`：`session`；
//! - `history`：`history`；
//! - `memory`：`memory`；
//! - codemode / JIT 脚本：`codemode.scripts.*`（见 `codemode::storage`）。
//!
//! [`Storage::search`] 提供命名空间内的关键词检索；默认实现是子串匹配，Turso 对
//! `memory` 命名空间用中文分词 + FTS 覆盖它，保证中文记忆召回效率。
//!
//! 后端（如 `tower-agent-plugin-turso`）只需要实现 [`Storage`] 的六个基础操作
//! （`get` / `put` / `delete` / `list` / `list_namespaces` / `flush`）；批量、
//! 更新、快照与迁移都基于这些操作提供默认实现。
//!
//! 接口全部用 [`BoxFuture`] 表达 async（对象安全），宿主拿 `Arc<dyn Storage>` 即可使用。

use std::{collections::BTreeMap, fmt, ops::Deref, str::FromStr, sync::Arc};

use futures_util::future::BoxFuture;
use semver::Version;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use tower_agent_plugin::{
    CapabilityId, PluginContext, PluginError, PluginKind, PluginManifest, StaticPlugin,
};

mod config;
mod history;
mod memory;
mod provider;
mod scope;
mod session;

pub use config::{ConfigStore, effective_config, resolve_config};
pub use history::HistoryStore;
pub use memory::{MEMORY_NAMESPACE, MemoryRecord, MemoryStore, memory_namespace};
pub use provider::{ProviderCredential, ProviderStore};
pub use scope::ConfigScope;
pub use session::{SessionRecord, SessionStore};

/// 存储操作的结果。
pub type StorageResult<T> = Result<T, StorageError>;

/// 存储操作的 Future（对象安全的 async 形式）。
pub type StorageFuture<'a, T> = BoxFuture<'a, StorageResult<T>>;

/// 存储错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StorageError {
    /// 后端错误（连接 / 查询 / 写入失败）。
    #[error("storage backend error: {0}")]
    Backend(String),
    /// 序列化 / 反序列化失败。
    #[error("storage serialization error: {0}")]
    Serialization(String),
    /// 目标不存在。
    #[error("storage record not found: {0}")]
    NotFound(String),
    /// 后端不存在或未启用。
    #[error("storage backend unavailable: {0}")]
    Unavailable(String),
    /// 迁移失败。
    #[error("storage migration failed: {0}")]
    Migration(String),
    /// 宿主需要用户选择一个 backend。
    #[error("storage backend selection required: {0}")]
    Selection(String),
    /// 命名空间不合法。
    #[error("invalid storage namespace `{0}`")]
    InvalidNamespace(String),
}

impl StorageError {
    /// 便捷构造一个后端错误。
    pub fn backend(message: impl Into<String>) -> Self {
        Self::Backend(message.into())
    }
}

/// 插件声明的存储命名空间。
///
/// 命名空间是插件数据的隔离边界：同一个 key 在不同命名空间里互不影响。名称由
/// 点分隔的稳定标识组成（`[a-z0-9._~%-]`，通常使用 `插件名.数据域`），一旦写入
/// 持久化后就不应再改，否则旧数据会留在原命名空间里。
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Namespace(String);

impl Namespace {
    /// 声明 / 解析一个命名空间；名称非法时返回 [`StorageError::InvalidNamespace`]。
    pub fn new(name: impl Into<String>) -> StorageResult<Self> {
        let name = name.into();
        if is_valid_namespace(&name) {
            Ok(Self(name))
        } else {
            Err(StorageError::InvalidNamespace(name))
        }
    }

    /// 由适配器内部构造一个已经过合法性校验的名称。
    pub(crate) fn trusted(name: impl Into<String>) -> Self {
        let name = name.into();
        debug_assert!(is_valid_namespace(&name), "invalid namespace `{name}`");
        Self(name)
    }

    /// 命名空间名称。
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Namespace {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_tuple("Namespace").field(&self.0).finish()
    }
}

impl fmt::Display for Namespace {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Deref for Namespace {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<str> for Namespace {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for Namespace {
    type Err = StorageError;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::new(name)
    }
}

/// 命名空间是否合法：非空、长度受限，由点分隔的非空段组成。
fn is_valid_namespace(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && name.split('.').all(|segment| {
            !segment.is_empty()
                && segment.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'~' | b'%')
                })
        })
}

/// 命名空间中的一条键值记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageEntry {
    /// 命名空间内唯一的 key。
    pub key: String,
    /// JSON 值。
    pub value: Value,
}

impl StorageEntry {
    /// 构造一条记录。
    #[must_use]
    pub fn new(key: impl Into<String>, value: Value) -> Self {
        Self {
            key: key.into(),
            value,
        }
    }
}

/// 带命名空间的记录（快照 / 导入导出用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageRecord {
    /// 记录所在命名空间。
    pub namespace: Namespace,
    /// 命名空间内唯一的 key。
    pub key: String,
    /// JSON 值。
    pub value: Value,
}

/// 后端迁移用的完整存储快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageSnapshot {
    /// 格式版本，当前为 `2`（格式 1 是旧的六域快照，已不兼容）。
    /// 缺失版本时反序列化为 `0`，由 [`Storage::import_snapshot`] 拒绝，避免静默丢数据。
    #[serde(default)]
    pub format_version: u32,
    /// 全部命名空间条目。
    #[serde(default)]
    pub entries: Vec<StorageRecord>,
}

const fn snapshot_format_version() -> u32 {
    2
}

impl Default for StorageSnapshot {
    fn default() -> Self {
        Self {
            format_version: snapshot_format_version(),
            entries: Vec::new(),
        }
    }
}

impl StorageSnapshot {
    /// 快照是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 把条目排序为稳定顺序，以便进行相等性比较。
    pub fn normalize(&mut self) {
        self.entries.sort_by(|left, right| {
            (&left.namespace, &left.key).cmp(&(&right.namespace, &right.key))
        });
    }
}

/// 通用命名空间键值存储。
///
/// 插件先声明自己的 [`Namespace`]，然后通过 `get` / `put` / `list` 等操作读写。
/// 后端只需实现以下六个基础方法，其余操作（批量、更新、快照、清理）都有默认实现：
/// `get`、`put`、`delete`、`list`、`list_namespaces`、`flush`。
pub trait Storage: Send + Sync + 'static {
    /// 读取一个值；不存在返回 `None`。
    fn get(&self, namespace: &Namespace, key: &str) -> StorageFuture<'_, Option<StorageEntry>>;

    /// 写入一个值（不存在则创建，存在则覆盖）。
    fn put(&self, namespace: &Namespace, key: &str, value: Value) -> StorageFuture<'_, ()>;

    /// 删除一个值（不存在也视为成功）。
    fn delete(&self, namespace: &Namespace, key: &str) -> StorageFuture<'_, ()>;

    /// 列出一个命名空间下的值；`prefix` 为可选的 key 前缀过滤，结果按 key 排序。
    fn list(
        &self,
        namespace: &Namespace,
        prefix: Option<&str>,
    ) -> StorageFuture<'_, Vec<StorageEntry>>;

    /// 列出至少包含一条记录的全部命名空间（按名称排序）。
    fn list_namespaces(&self) -> StorageFuture<'_, Vec<Namespace>>;

    /// 等待当前已接受的写入全部持久化。
    fn flush(&self) -> StorageFuture<'_, ()>;

    /// 批量读取；返回顺序与 `keys` 一致，缺失项为 `None`。
    fn get_many(
        &self,
        namespace: &Namespace,
        keys: &[String],
    ) -> StorageFuture<'_, Vec<Option<StorageEntry>>> {
        let namespace = namespace.clone();
        let keys = keys.to_vec();
        Box::pin(async move {
            let mut entries = Vec::with_capacity(keys.len());
            for key in keys {
                entries.push(self.get(&namespace, &key).await?);
            }
            Ok(entries)
        })
    }

    /// 批量写入；要么由后端实现为原子批，要么按顺序逐条写入。
    fn put_many(&self, namespace: &Namespace, entries: Vec<StorageEntry>) -> StorageFuture<'_, ()> {
        let namespace = namespace.clone();
        Box::pin(async move {
            for entry in entries {
                self.put(&namespace, &entry.key, entry.value).await?;
            }
            Ok(())
        })
    }

    /// 批量删除。
    fn delete_many(&self, namespace: &Namespace, keys: &[String]) -> StorageFuture<'_, ()> {
        let namespace = namespace.clone();
        let keys = keys.to_vec();
        Box::pin(async move {
            for key in keys {
                self.delete(&namespace, &key).await?;
            }
            Ok(())
        })
    }

    /// 更新一个已存在的值：把 `patch` 作为 JSON Merge Patch 合并到旧值上。
    ///
    /// key 不存在时返回 [`StorageError::NotFound`]。默认实现是读-合并-写，
    /// 后端可以覆盖为原子实现。
    fn update(
        &self,
        namespace: &Namespace,
        key: &str,
        patch: Value,
    ) -> StorageFuture<'_, StorageEntry> {
        let namespace = namespace.clone();
        let key = key.to_owned();
        Box::pin(async move {
            let current = self
                .get(&namespace, &key)
                .await?
                .ok_or_else(|| StorageError::NotFound(format!("{namespace}/{key}")))?;
            let value = merge_patch(current.value, patch);
            self.put(&namespace, &key, value.clone()).await?;
            Ok(StorageEntry { key, value })
        })
    }

    /// 批量更新；对每个 key 应用 JSON Merge Patch。
    fn update_many(
        &self,
        namespace: &Namespace,
        updates: Vec<(String, Value)>,
    ) -> StorageFuture<'_, Vec<StorageEntry>> {
        let namespace = namespace.clone();
        Box::pin(async move {
            let mut entries = Vec::with_capacity(updates.len());
            for (key, patch) in updates {
                entries.push(self.update(&namespace, &key, patch).await?);
            }
            Ok(entries)
        })
    }

    /// 列出一个命名空间下的全部 key（按 key 排序）。
    fn list_keys(&self, namespace: &Namespace) -> StorageFuture<'_, Vec<String>> {
        let namespace = namespace.clone();
        Box::pin(async move {
            Ok(self
                .list(&namespace, None)
                .await?
                .into_iter()
                .map(|entry| entry.key)
                .collect())
        })
    }

    /// 在命名空间内做全文 / 关键词检索，最多返回 `limit` 条。
    ///
    /// 默认实现是 `list` + 大小写不敏感的子串匹配（对中文按字面匹配），后端可以
    /// 覆盖为真正的全文索引（Turso 对 `memory` 命名空间就使用中文分词 + FTS）。
    fn search(
        &self,
        namespace: &Namespace,
        query: &str,
        limit: usize,
    ) -> StorageFuture<'_, Vec<StorageEntry>> {
        let namespace = namespace.clone();
        let query = query.trim().to_lowercase();
        Box::pin(async move {
            if limit == 0 {
                return Ok(Vec::new());
            }
            let entries = self.list(&namespace, None).await?;
            if query.is_empty() {
                return Ok(entries.into_iter().take(limit).collect());
            }
            Ok(entries
                .into_iter()
                .filter(|entry| json_contains(&entry.value, &query))
                .take(limit)
                .collect())
        })
    }

    /// key 是否存在。
    fn contains(&self, namespace: &Namespace, key: &str) -> StorageFuture<'_, bool> {
        let namespace = namespace.clone();
        let key = key.to_owned();
        Box::pin(async move { Ok(self.get(&namespace, &key).await?.is_some()) })
    }

    /// 清空一个命名空间。
    fn clear_namespace(&self, namespace: &Namespace) -> StorageFuture<'_, ()> {
        let namespace = namespace.clone();
        Box::pin(async move {
            let keys = self.list_keys(&namespace).await?;
            self.delete_many(&namespace, &keys).await
        })
    }

    /// 清空全部命名空间。
    fn clear_all(&self) -> StorageFuture<'_, ()> {
        Box::pin(async move {
            for namespace in self.list_namespaces().await? {
                self.clear_namespace(&namespace).await?;
            }
            self.flush().await
        })
    }

    /// 导出一份完整且一致的快照。
    fn export_snapshot(&self) -> StorageFuture<'_, StorageSnapshot> {
        Box::pin(async move {
            let mut entries = Vec::new();
            for namespace in self.list_namespaces().await? {
                for entry in self.list(&namespace, None).await? {
                    entries.push(StorageRecord {
                        namespace: namespace.clone(),
                        key: entry.key,
                        value: entry.value,
                    });
                }
            }
            let mut snapshot = StorageSnapshot {
                format_version: snapshot_format_version(),
                entries,
            };
            snapshot.normalize();
            Ok(snapshot)
        })
    }

    /// 导入快照，并在返回前刷新目标后端。
    fn import_snapshot(&self, snapshot: StorageSnapshot) -> StorageFuture<'_, ()> {
        Box::pin(async move {
            if snapshot.format_version != snapshot_format_version() {
                return Err(StorageError::Migration(format!(
                    "unsupported storage snapshot version {}",
                    snapshot.format_version
                )));
            }
            let mut by_namespace: BTreeMap<Namespace, Vec<StorageEntry>> = BTreeMap::new();
            for record in snapshot.entries {
                by_namespace
                    .entry(record.namespace)
                    .or_default()
                    .push(StorageEntry {
                        key: record.key,
                        value: record.value,
                    });
            }
            for (namespace, entries) in by_namespace {
                self.put_many(&namespace, entries).await?;
            }
            self.flush().await
        })
    }
}

/// 把任意可序列化值编码成通用存储使用的 JSON。
pub(crate) fn encode<T>(value: &T) -> StorageResult<Value>
where
    T: Serialize + ?Sized,
{
    serde_json::to_value(value).map_err(|error| StorageError::Serialization(error.to_string()))
}

/// 把通用存储里的 JSON 解码成领域记录。
pub(crate) fn decode<T>(value: Value) -> StorageResult<T>
where
    T: DeserializeOwned,
{
    serde_json::from_value(value).map_err(|error| StorageError::Serialization(error.to_string()))
}

/// 递归判断 JSON 里的某个字符串值是否包含 `needle`（已小写）。
fn json_contains(value: &Value, needle: &str) -> bool {
    match value {
        Value::String(text) => text.to_lowercase().contains(needle),
        Value::Array(items) => items.iter().any(|item| json_contains(item, needle)),
        Value::Object(fields) => fields.values().any(|value| json_contains(value, needle)),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

/// 对 JSON 值应用 RFC 7386 JSON Merge Patch。
fn merge_patch(target: Value, patch: Value) -> Value {
    match patch {
        Value::Object(patch) => {
            let mut target = match target {
                Value::Object(target) => target,
                _ => serde_json::Map::new(),
            };
            for (key, patch) in patch {
                if patch.is_null() {
                    target.remove(&key);
                } else {
                    let previous = target.remove(&key).unwrap_or(Value::Null);
                    target.insert(key, merge_patch(previous, patch));
                }
            }
            Value::Object(target)
        }
        other => other,
    }
}

/// 把任意 [`Storage`] 后端包装成**静态存储插件**。
///
/// 清单提供 `storage.<name>` 能力，且**不标 `protected`**：
/// 同名动态插件 / JIT 插件按注册表的覆盖规则（`静态 < 动态 < JIT`）顶替它，
/// 这正是「Turso 只是默认实现、可被替换」的机制保证。
///
/// `install` 不做任何事——存储能力靠 [`StoragePlugin::storage`] 交给宿主，
/// 不通过工具注册表分发。
pub struct StoragePlugin {
    name: String,
    version: Version,
    backend: Arc<dyn Storage>,
}

impl StoragePlugin {
    /// 用后端名、版本与实现构造。
    #[must_use]
    pub fn new(name: impl Into<String>, version: Version, backend: Arc<dyn Storage>) -> Self {
        Self {
            name: name.into(),
            version,
            backend,
        }
    }

    /// 插件（后端）名。
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// 取出底层存储实现，交给宿主使用。
    #[must_use]
    pub fn storage(&self) -> Arc<dyn Storage> {
        Arc::clone(&self.backend)
    }

    /// 注册到宿主上下文的后端描述。
    #[must_use]
    pub fn registration(&self) -> StorageBackendRegistration {
        StorageBackendRegistration {
            name: self.name.clone(),
            version: self.version.clone(),
            storage: Arc::clone(&self.backend),
        }
    }
}

impl StaticPlugin for StoragePlugin {
    fn manifest(&self) -> PluginManifest {
        let version = self.version.clone();
        PluginManifest::new(self.name.clone(), version.clone(), PluginKind::Static).providing(
            CapabilityId::new("storage", self.name.clone()),
            version.clone(),
        )
    }

    fn install(&self, context: &mut PluginContext) -> Result<(), PluginError> {
        context.register_extension(self.registration());
        Ok(())
    }
}

/// 插件贡献的存储实现。
#[derive(Clone)]
pub struct StorageBackendRegistration {
    /// 稳定的后端与插件名称。
    pub name: String,
    /// 后端版本。
    pub version: Version,
    /// 存储实现。
    pub storage: Arc<dyn Storage>,
}

struct StorageManagerState {
    active: String,
    switching: Option<String>,
    enabled: std::collections::BTreeSet<String>,
}

/// 多个已注册存储后端的运行时管理者。
///
/// 同一时刻只有一个后端接收全部存储操作。切换时持有独占锁，复制快照期间没有操作
/// 可以读写；只有目标导入和校验都成功后才会切换活动指针，因此失败时会自动回滚。
pub struct StorageManager {
    backends: BTreeMap<String, StorageBackendRegistration>,
    state: tokio::sync::RwLock<StorageManagerState>,
}

impl StorageManager {
    /// 构建管理器并选择一个活动后端。
    pub fn new(
        backends: impl IntoIterator<Item = StorageBackendRegistration>,
        active: impl Into<String>,
    ) -> StorageResult<Self> {
        let mut map = BTreeMap::new();
        for backend in backends {
            if map.insert(backend.name.clone(), backend).is_some() {
                return Err(StorageError::Migration(
                    "duplicate storage backend name".to_owned(),
                ));
            }
        }
        let active = active.into();
        if !map.contains_key(&active) {
            return Err(StorageError::Unavailable(active));
        }
        let enabled = map.keys().cloned().collect();
        Ok(Self {
            backends: map,
            state: tokio::sync::RwLock::new(StorageManagerState {
                active,
                switching: None,
                enabled,
            }),
        })
    }

    /// 按稳定顺序返回已注册后端名称。
    pub async fn backend_names(&self) -> Vec<String> {
        let state = self.state.read().await;
        state.enabled.iter().cloned().collect()
    }

    /// 当前活动后端。
    pub async fn active_backend(&self) -> String {
        self.state.read().await.active.clone()
    }

    /// 导出活动后端的完整快照。
    pub async fn snapshot(&self) -> StorageResult<StorageSnapshot> {
        let state = self.state.read().await;
        let backend = self.backend(&state, &state.active)?;
        backend.export_snapshot().await
    }

    /// 启用或停用指定后端。
    pub async fn set_backend_enabled(&self, name: &str, enabled: bool) -> StorageResult<()> {
        let mut state = self.state.write().await;
        if !self.backends.contains_key(name) {
            return Err(StorageError::Unavailable(name.to_owned()));
        }
        if !enabled && state.active == name {
            return Err(StorageError::Unavailable(format!(
                "backend `{name}` is active; switch to another backend first"
            )));
        }
        if enabled {
            state.enabled.insert(name.to_owned());
        } else {
            state.enabled.remove(name);
        }
        Ok(())
    }

    /// 通过完整快照复制与校验切换到另一个后端。
    ///
    /// 只有目标写入并校验成功后才调用 `persist_selection`。该步骤失败时，活动后端
    /// 保持不变。
    pub async fn switch_to_with<F>(&self, target: &str, persist_selection: F) -> StorageResult<()>
    where
        F: FnOnce(&str) -> StorageResult<()> + Send,
    {
        let mut state = self.state.write().await;
        if state.active == target {
            return Ok(());
        }
        if !state.enabled.contains(target) {
            return Err(StorageError::Unavailable(target.to_owned()));
        }
        let source_name = state.active.clone();
        let source = self.backend(&state, &source_name)?.clone();
        let target_backend = self.backend(&state, target)?.clone();
        state.switching = Some(target.to_owned());

        let mut staging_started = false;
        let result = async {
            source.flush().await?;
            let existing = target_backend.export_snapshot().await?;
            if !existing.is_empty() {
                return Err(StorageError::Migration(format!(
                    "target backend `{target}` is not empty"
                )));
            }
            staging_started = true;
            let mut expected = source.export_snapshot().await?;
            expected.normalize();
            target_backend.import_snapshot(expected.clone()).await?;
            let mut actual = target_backend.export_snapshot().await?;
            actual.normalize();
            if actual != expected {
                return Err(StorageError::Migration(format!(
                    "target backend `{target}` failed verification"
                )));
            }
            persist_selection(target)?;
            Ok(())
        }
        .await;

        state.switching = None;
        if result.is_err() && staging_started {
            // 尽力清理：活动路由已经回滚；清理暂存数据可避免失败目标阻塞后续重试。
            let _ = target_backend.clear_all().await;
        }
        match result {
            Ok(()) => {
                state.active = target.to_owned();
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    /// 切换后端但不持久化外部选择文件。
    pub async fn switch_to(&self, target: &str) -> StorageResult<()> {
        self.switch_to_with(target, |_| Ok(())).await
    }

    fn backend<'a>(
        &'a self,
        state: &StorageManagerState,
        name: &str,
    ) -> StorageResult<&'a Arc<dyn Storage>> {
        if !state.enabled.contains(name) {
            return Err(StorageError::Unavailable(name.to_owned()));
        }
        self.backends
            .get(name)
            .map(|backend| &backend.storage)
            .ok_or_else(|| StorageError::Unavailable(name.to_owned()))
    }
}

macro_rules! manager_read {
    ($self:ident, $state:ident, |$backend:ident| $body:expr) => {{
        let $state = $self.state.read().await;
        let $backend = $self.backend(&$state, &$state.active)?.clone();
        $body
    }};
}

impl Storage for StorageManager {
    fn get(&self, namespace: &Namespace, key: &str) -> StorageFuture<'_, Option<StorageEntry>> {
        let namespace = namespace.clone();
        let key = key.to_owned();
        Box::pin(async move {
            manager_read!(self, state, |backend| backend.get(&namespace, &key).await)
        })
    }

    fn put(&self, namespace: &Namespace, key: &str, value: Value) -> StorageFuture<'_, ()> {
        let namespace = namespace.clone();
        let key = key.to_owned();
        Box::pin(async move {
            manager_read!(self, state, |backend| backend
                .put(&namespace, &key, value)
                .await)
        })
    }

    fn delete(&self, namespace: &Namespace, key: &str) -> StorageFuture<'_, ()> {
        let namespace = namespace.clone();
        let key = key.to_owned();
        Box::pin(async move {
            manager_read!(self, state, |backend| backend
                .delete(&namespace, &key)
                .await)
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
            manager_read!(self, state, |backend| backend
                .list(&namespace, prefix.as_deref())
                .await)
        })
    }

    fn list_namespaces(&self) -> StorageFuture<'_, Vec<Namespace>> {
        Box::pin(
            async move { manager_read!(self, state, |backend| backend.list_namespaces().await) },
        )
    }

    fn get_many(
        &self,
        namespace: &Namespace,
        keys: &[String],
    ) -> StorageFuture<'_, Vec<Option<StorageEntry>>> {
        let namespace = namespace.clone();
        let keys = keys.to_vec();
        Box::pin(async move {
            manager_read!(self, state, |backend| backend
                .get_many(&namespace, &keys)
                .await)
        })
    }

    fn put_many(&self, namespace: &Namespace, entries: Vec<StorageEntry>) -> StorageFuture<'_, ()> {
        let namespace = namespace.clone();
        Box::pin(async move {
            manager_read!(self, state, |backend| backend
                .put_many(&namespace, entries)
                .await)
        })
    }

    fn delete_many(&self, namespace: &Namespace, keys: &[String]) -> StorageFuture<'_, ()> {
        let namespace = namespace.clone();
        let keys = keys.to_vec();
        Box::pin(async move {
            manager_read!(self, state, |backend| backend
                .delete_many(&namespace, &keys)
                .await)
        })
    }

    fn update(
        &self,
        namespace: &Namespace,
        key: &str,
        patch: Value,
    ) -> StorageFuture<'_, StorageEntry> {
        let namespace = namespace.clone();
        let key = key.to_owned();
        Box::pin(async move {
            manager_read!(self, state, |backend| backend
                .update(&namespace, &key, patch)
                .await)
        })
    }

    fn update_many(
        &self,
        namespace: &Namespace,
        updates: Vec<(String, Value)>,
    ) -> StorageFuture<'_, Vec<StorageEntry>> {
        let namespace = namespace.clone();
        Box::pin(async move {
            manager_read!(self, state, |backend| backend
                .update_many(&namespace, updates)
                .await)
        })
    }

    fn search(
        &self,
        namespace: &Namespace,
        query: &str,
        limit: usize,
    ) -> StorageFuture<'_, Vec<StorageEntry>> {
        let namespace = namespace.clone();
        let query = query.to_owned();
        Box::pin(async move {
            manager_read!(self, state, |backend| backend
                .search(&namespace, &query, limit)
                .await)
        })
    }

    fn flush(&self) -> StorageFuture<'_, ()> {
        Box::pin(async move { manager_read!(self, state, |backend| backend.flush().await) })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;

    #[derive(Default)]
    struct MemoryStorage {
        entries: Mutex<BTreeMap<(Namespace, String), Value>>,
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
                let mut entries = self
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
                    .collect::<Vec<_>>();
                entries.sort_by(|left, right| left.key.cmp(&right.key));
                Ok(entries)
            })
        }

        fn list_namespaces(&self) -> StorageFuture<'_, Vec<Namespace>> {
            Box::pin(async move {
                let mut namespaces = self
                    .entries
                    .lock()
                    .expect("memory storage poisoned")
                    .keys()
                    .map(|(namespace, _)| namespace.clone())
                    .collect::<Vec<_>>();
                namespaces.sort();
                namespaces.dedup();
                Ok(namespaces)
            })
        }

        fn flush(&self) -> StorageFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
    }

    fn namespace(name: &str) -> Namespace {
        Namespace::new(name).expect("valid namespace")
    }

    #[tokio::test]
    async fn batch_reads_writes_and_updates_use_the_namespace() {
        let storage = MemoryStorage::default();
        let first = namespace("plugin.first");
        let second = namespace("plugin.second");

        storage
            .put_many(
                &first,
                vec![
                    StorageEntry::new("a", json!({ "n": 1 })),
                    StorageEntry::new("b", json!({ "n": 2 })),
                ],
            )
            .await
            .expect("batch put");
        assert_eq!(
            storage
                .get_many(&first, &["a".to_owned(), "b".to_owned(), "c".to_owned()])
                .await
                .expect("batch get")
                .into_iter()
                .map(|entry| entry.map(|entry| entry.value))
                .collect::<Vec<_>>(),
            vec![Some(json!({ "n": 1 })), Some(json!({ "n": 2 })), None]
        );
        assert!(
            storage.list(&second, None).await.expect("list").is_empty(),
            "namespaces must be isolated"
        );

        let updated = storage
            .update(&first, "a", json!({ "n": 3, "tag": "x" }))
            .await
            .expect("merge patch");
        assert_eq!(updated.value, json!({ "n": 3, "tag": "x" }));
        assert_eq!(
            storage
                .update(&first, "missing", json!({}))
                .await
                .expect_err("missing key"),
            StorageError::NotFound(format!("{first}/missing"))
        );

        assert_eq!(
            storage.list_keys(&first).await.expect("list keys"),
            ["a".to_owned(), "b".to_owned()]
        );
        storage
            .delete_many(&first, &["a".to_owned()])
            .await
            .expect("batch delete");
        assert_eq!(
            storage
                .list(&first, Some("b"))
                .await
                .expect("prefix list")
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn snapshots_round_trip_through_a_second_backend() {
        let source = MemoryStorage::default();
        let target = MemoryStorage::default();
        let first = namespace("plugin.first");
        let second = namespace("plugin.second");
        source.put(&first, "a", json!(1)).await.expect("put first");
        source
            .put(&second, "b", json!(2))
            .await
            .expect("put second");

        let mut expected = source.export_snapshot().await.expect("export");
        expected.normalize();
        target
            .import_snapshot(expected.clone())
            .await
            .expect("import");
        let mut actual = target.export_snapshot().await.expect("export target");
        actual.normalize();
        assert_eq!(actual, expected);

        target.clear_all().await.expect("clear");
        assert!(target.export_snapshot().await.expect("empty").is_empty());
    }

    #[tokio::test]
    async fn default_search_falls_back_to_string_matching() {
        let storage = MemoryStorage::default();
        storage
            .remember(MemoryRecord {
                id: "m1".to_owned(),
                content: "记得这次中文检索的结论".to_owned(),
                tags: vec!["检索".to_owned()],
                scope: Some("global".to_owned()),
                created_at: 1,
            })
            .await
            .expect("remember");
        assert_eq!(
            storage
                .recall("中文检索", 10)
                .await
                .expect("recall")
                .iter()
                .map(|record| record.id.as_str())
                .collect::<Vec<_>>(),
            ["m1"]
        );
    }

    #[tokio::test]
    async fn snapshots_without_a_supported_version_are_rejected() {
        let target = MemoryStorage::default();
        for source in [
            json!({ "entries": [] }),
            json!({ "format_version": 1, "entries": [] }),
        ] {
            let snapshot = serde_json::from_value::<StorageSnapshot>(source).expect("snapshot");
            assert!(matches!(
                target
                    .import_snapshot(snapshot)
                    .await
                    .expect_err("unsupported snapshot"),
                StorageError::Migration(_)
            ));
        }
    }

    #[test]
    fn namespace_names_are_validated() {
        assert!(Namespace::new("plugin.data").is_ok());
        assert!(Namespace::new("plugin.project.%2Fwork%2Fa").is_ok());
        assert!(Namespace::new("").is_err());
        assert!(Namespace::new("plugin..data").is_err());
        assert!(Namespace::new("plugin/data").is_err());
    }
}
