//! codemode / JIT 脚本的持久化命名空间。
//!
//! 脚本记录不属于通用存储契约：它是 codemode 与 JIT 两个模式共享的业务类型，
//! 因此由本模块声明自己的命名空间 `codemode.scripts.*`，并把它建模在通用
//! [`Storage`] 之上。写入后会 `flush`，保证紧接着的
//! `jit_list` 能读到刚写入/删除的记录。

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::storage::{ConfigScope, Namespace, Storage, StorageFuture, decode, encode};

/// codemode / JIT 脚本命名空间的根。
pub const SCRIPT_NAMESPACE: &str = "codemode.scripts";

/// 某个作用域对应的脚本命名空间。
#[must_use]
pub fn script_namespace(scope: &ConfigScope) -> Namespace {
    scope.namespace(SCRIPT_NAMESPACE)
}

/// 一个持久化的代码脚本。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptRecord {
    /// 脚本 id。
    pub id: String,
    /// 脚本名称，在其作用域中唯一。
    pub name: String,
    /// 解释器标识符（例如 `monty` 或 `javascript`）。
    pub language: String,
    /// 脚本范围。
    pub scope: ConfigScope,
    /// 脚本源码。
    pub source: String,
    /// 是否应该在启动时加载脚本。
    pub enabled: bool,
    /// 应用程序定义的功能权限与脚本保持一致。
    pub permissions: Value,
    /// 应用程序特定的元数据。
    #[serde(default)]
    pub metadata: Value,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 上次更新时间（Unix 毫秒）。
    pub updated_at: i64,
    /// 用于变更检测的源的散列。
    pub source_hash: String,
}

/// 脚本存储：codemode / JIT 脚本按作用域隔离，key 为脚本名。
///
/// 任何 [`Storage`] 自动实现它。
pub trait ScriptStore: Storage {
    /// 在其作用域中插入或替换脚本。
    fn upsert_script(&self, script: ScriptRecord) -> StorageFuture<'_, ()> {
        let namespace = script_namespace(&script.scope);
        Box::pin(async move {
            let key = script.name.clone();
            let value = encode(&script)?;
            self.put(&namespace, &key, value).await?;
            // 作者工具在写入后立刻会列出脚本；等写队列落盘，避免读到旧状态。
            self.flush().await
        })
    }

    /// 根据作用域和名称读取脚本。
    fn get_script(
        &self,
        scope: &ConfigScope,
        name: &str,
    ) -> StorageFuture<'_, Option<ScriptRecord>> {
        let namespace = script_namespace(scope);
        let name = name.to_owned();
        Box::pin(async move {
            let Some(entry) = self.get(&namespace, &name).await? else {
                return Ok(None);
            };
            decode(entry.value).map(Some)
        })
    }

    /// 列出一个作用域内的脚本，首先列出最新的 `updated_at`。
    fn list_scripts(&self, scope: &ConfigScope) -> StorageFuture<'_, Vec<ScriptRecord>> {
        let namespace = script_namespace(scope);
        Box::pin(async move {
            let mut scripts = self
                .list(&namespace, None)
                .await?
                .into_iter()
                .map(|entry| decode(entry.value))
                .collect::<Result<Vec<ScriptRecord>, _>>()?;
            scripts.sort_by(|left, right| {
                right
                    .updated_at
                    .cmp(&left.updated_at)
                    .then_with(|| left.name.cmp(&right.name))
            });
            Ok(scripts)
        })
    }

    /// 通过范围和名称删除脚本。
    fn delete_script(&self, scope: &ConfigScope, name: &str) -> StorageFuture<'_, ()> {
        let namespace = script_namespace(scope);
        let name = name.to_owned();
        Box::pin(async move {
            self.delete(&namespace, &name).await?;
            self.flush().await
        })
    }

    /// 列出包含脚本记录的全部作用域。
    fn list_script_scopes(&self) -> StorageFuture<'_, Vec<ConfigScope>> {
        Box::pin(async move {
            Ok(self
                .list_namespaces()
                .await?
                .iter()
                .filter_map(|namespace| ConfigScope::from_namespace(SCRIPT_NAMESPACE, namespace))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect())
        })
    }
}

impl<T> ScriptStore for T where T: Storage + ?Sized {}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Mutex};

    use serde_json::json;

    use super::*;
    use crate::storage::{StorageEntry, StorageError};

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

    fn script(name: &str, scope: ConfigScope, updated_at: i64) -> ScriptRecord {
        ScriptRecord {
            id: format!("id-{name}"),
            name: name.to_owned(),
            language: "monty".to_owned(),
            scope,
            source: format!("value = {updated_at}\n"),
            enabled: true,
            permissions: json!({ "state": true }),
            metadata: json!({}),
            created_at: 1,
            updated_at,
            source_hash: format!("hash-{name}"),
        }
    }

    #[tokio::test]
    async fn scripts_are_isolated_by_scope_and_sorted_by_update_time() {
        let storage = MemoryStorage::default();
        let user = ConfigScope::User;
        let project = ConfigScope::project("/work/a");
        storage
            .upsert_script(script("alpha", project.clone(), 10))
            .await
            .expect("alpha");
        storage
            .upsert_script(script("zeta", project.clone(), 40))
            .await
            .expect("zeta");
        storage
            .upsert_script(script("shared", user.clone(), 30))
            .await
            .expect("user shared");
        storage
            .upsert_script(script("shared", project.clone(), 20))
            .await
            .expect("project shared");

        assert_eq!(
            storage
                .list_scripts(&project)
                .await
                .expect("list")
                .iter()
                .map(|record| record.name.as_str())
                .collect::<Vec<_>>(),
            ["zeta", "shared", "alpha"]
        );
        assert_eq!(
            storage.get_script(&user, "shared").await.expect("user"),
            Some(script("shared", user.clone(), 30))
        );
        assert_eq!(
            storage.list_script_scopes().await.expect("scopes"),
            vec![user, project.clone()]
        );

        storage
            .delete_script(&project, "alpha")
            .await
            .expect("delete");
        assert!(
            storage
                .get_script(&project, "alpha")
                .await
                .expect("missing")
                .is_none()
        );
    }

    #[tokio::test]
    async fn malformed_records_are_reported_as_serialization_errors() {
        let storage = MemoryStorage::default();
        let namespace = script_namespace(&ConfigScope::User);
        storage
            .put(&namespace, "broken", json!({ "name": "broken" }))
            .await
            .expect("put malformed");
        assert!(matches!(
            storage
                .get_script(&ConfigScope::User, "broken")
                .await
                .expect_err("malformed record"),
            StorageError::Serialization(_)
        ));
    }

    #[test]
    fn generated_namespace_is_declared_and_valid() {
        let namespace = script_namespace(&ConfigScope::project("/work/a"));
        assert_eq!(namespace.as_str(), "codemode.scripts.project.%2Fwork%2Fa");
        assert!(Namespace::new(namespace.as_str()).is_ok());
    }
}
