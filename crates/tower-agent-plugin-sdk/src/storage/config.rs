//! 配置域：在 `config.user` / `config.project.<id>` 命名空间上按 key 存取 JSON。
//!
//! 读取有效值时项目级覆盖用户级；这段优先级只有 [`resolve_config`] /
//! [`effective_config`] 一处实现，所有前端（CLI / axum / webui）共用。

use std::collections::BTreeMap;

use serde_json::Value;

use super::{ConfigScope, Namespace, Storage, StorageFuture, StorageResult};

/// 配置命名空间的根。
const CONFIG_NAMESPACE: &str = "config";

/// 某个作用域对应的配置命名空间。
#[must_use]
pub fn config_namespace(scope: &ConfigScope) -> Namespace {
    scope.namespace(CONFIG_NAMESPACE)
}

/// 配置存储：按「作用域 + key」存取 JSON 值（默认模型、UI 偏好、上次会话等）。
///
/// 这是建立在通用 [`Storage`] 之上的领域适配器，任何 `Storage` 自动实现它。
pub trait ConfigStore: Storage {
    /// 读取一项配置；不存在返回 `None`。
    fn get_config(&self, scope: &ConfigScope, key: &str) -> StorageFuture<'_, Option<Value>> {
        let namespace = config_namespace(scope);
        let key = key.to_owned();
        Box::pin(async move { Ok(self.get(&namespace, &key).await?.map(|entry| entry.value)) })
    }

    /// 写入一项配置（覆盖旧值）。
    fn set_config(&self, scope: &ConfigScope, key: &str, value: Value) -> StorageFuture<'_, ()> {
        let namespace = config_namespace(scope);
        let key = key.to_owned();
        Box::pin(async move { self.put(&namespace, &key, value).await })
    }

    /// 删除一项配置。
    fn delete_config(&self, scope: &ConfigScope, key: &str) -> StorageFuture<'_, ()> {
        let namespace = config_namespace(scope);
        let key = key.to_owned();
        Box::pin(async move { self.delete(&namespace, &key).await })
    }

    /// 列出某个作用域下的所有配置 key。
    fn list_config(&self, scope: &ConfigScope) -> StorageFuture<'_, Vec<String>> {
        let namespace = config_namespace(scope);
        Box::pin(async move { self.list_keys(&namespace).await })
    }

    /// 列出包含配置记录的全部作用域。
    fn list_config_scopes(&self) -> StorageFuture<'_, Vec<ConfigScope>> {
        Box::pin(async move {
            let mut scopes = self
                .list_namespaces()
                .await?
                .iter()
                .filter_map(|namespace| ConfigScope::from_namespace(CONFIG_NAMESPACE, namespace))
                .collect::<Vec<_>>();
            scopes.sort();
            scopes.dedup();
            Ok(scopes)
        })
    }
}

impl<T> ConfigStore for T where T: Storage + ?Sized {}

/// 读取某个 key 的**有效值**：项目级覆盖用户级，都没有则返回 `None`。
///
/// 消费端（CLI / axum / webui）都走这个函数，保证作用域优先级只有一处实现。
pub async fn resolve_config<S>(
    store: &S,
    project: Option<&str>,
    key: &str,
) -> StorageResult<Option<Value>>
where
    S: ConfigStore + ?Sized,
{
    if let Some(project) = project
        && let Some(value) = store
            .get_config(&ConfigScope::Project(project.to_owned()), key)
            .await?
    {
        return Ok(Some(value));
    }
    store.get_config(&ConfigScope::User, key).await
}

/// 列出**合并后**的有效配置：用户级打底，项目级覆盖，按 key 排序。
pub async fn effective_config<S>(
    store: &S,
    project: Option<&str>,
) -> StorageResult<Vec<(String, Value)>>
where
    S: ConfigStore + ?Sized,
{
    let mut merged: BTreeMap<String, Value> = BTreeMap::new();
    for key in store.list_config(&ConfigScope::User).await? {
        if let Some(value) = store.get_config(&ConfigScope::User, &key).await? {
            merged.insert(key, value);
        }
    }
    if let Some(project) = project {
        let scope = ConfigScope::Project(project.to_owned());
        for key in store.list_config(&scope).await? {
            if let Some(value) = store.get_config(&scope, &key).await? {
                merged.insert(key, value);
            }
        }
    }
    Ok(merged.into_iter().collect())
}
