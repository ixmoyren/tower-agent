//! 把 JIT 脚本记录保存到工作区 VFS 的 `config/scripts` 下。
//!
//! 这是一个最小的 `Storage` 实现：namespace 作为目录，key 用十六进制编码成
//! 文件名，值是 JSON。JIT 的 `ScriptStore` 因此直接落在 VFS，而不是宿主路径
//! 或外部数据库。

use serde_json::Value;
use tower_agent::plugin_sdk::storage::{
    Namespace, Storage, StorageEntry, StorageError, StorageFuture, StorageResult,
};
use tower_agent::vfs::{ScopedWorkspace, VfsError, VfsKind, VfsPath};

/// VFS 上的脚本存储。
#[derive(Clone)]
pub struct VfsScriptStore {
    scope: ScopedWorkspace,
    root: VfsPath,
}

impl std::fmt::Debug for VfsScriptStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VfsScriptStore")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl VfsScriptStore {
    /// 在 `scope.config_path()/scripts` 下创建脚本存储。
    pub fn new(scope: ScopedWorkspace) -> StorageResult<Self> {
        let root = scope
            .config_path()
            .join("scripts")
            .map_err(|error| StorageError::Backend(error.to_string()))?;
        Ok(Self { scope, root })
    }

    fn namespace_path(&self, namespace: &Namespace) -> StorageResult<VfsPath> {
        self.root
            .join(namespace.as_str())
            .map_err(|error| StorageError::Backend(error.to_string()))
    }

    fn entry_path(&self, namespace: &Namespace, key: &str) -> StorageResult<VfsPath> {
        self.namespace_path(namespace)?
            .join(&format!("{}.json", hex_encode(key)))
            .map_err(|error| StorageError::Backend(error.to_string()))
    }

    async fn ensure_namespace(&self, namespace: &Namespace) -> StorageResult<()> {
        let path = self.namespace_path(namespace)?;
        self.scope
            .create_dir(path.as_str())
            .await
            .map_err(backend)
    }
}

impl Storage for VfsScriptStore {
    fn get(&self, namespace: &Namespace, key: &str) -> StorageFuture<'_, Option<StorageEntry>> {
        let this = self.clone();
        let namespace = namespace.clone();
        let key = key.to_owned();
        Box::pin(async move {
            let path = this.entry_path(&namespace, &key)?;
            let data = match this.scope.read(path.as_str()).await {
                Ok(data) => data,
                Err(VfsError::NotFound(_)) => return Ok(None),
                Err(error) => return Err(backend(error)),
            };
            let value: Value = serde_json::from_slice(&data)
                .map_err(|error| StorageError::Serialization(error.to_string()))?;
            Ok(Some(StorageEntry { key, value }))
        })
    }

    fn put(&self, namespace: &Namespace, key: &str, value: Value) -> StorageFuture<'_, ()> {
        let this = self.clone();
        let namespace = namespace.clone();
        let key = key.to_owned();
        Box::pin(async move {
            this.ensure_namespace(&namespace).await?;
            let path = this.entry_path(&namespace, &key)?;
            let data = serde_json::to_vec(&value)
                .map_err(|error| StorageError::Serialization(error.to_string()))?;
            this.scope
                .write_atomic(path.as_str(), &data)
                .await
                .map_err(backend)
        })
    }

    fn delete(&self, namespace: &Namespace, key: &str) -> StorageFuture<'_, ()> {
        let this = self.clone();
        let namespace = namespace.clone();
        let key = key.to_owned();
        Box::pin(async move {
            let path = this.entry_path(&namespace, &key)?;
            match this.scope.remove(path.as_str(), false).await {
                Ok(()) | Err(VfsError::NotFound(_)) => Ok(()),
                Err(error) => Err(backend(error)),
            }
        })
    }

    fn list(
        &self,
        namespace: &Namespace,
        prefix: Option<&str>,
    ) -> StorageFuture<'_, Vec<StorageEntry>> {
        let this = self.clone();
        let namespace = namespace.clone();
        let prefix = prefix.map(str::to_owned);
        Box::pin(async move {
            let path = this.namespace_path(&namespace)?;
            let entries = match this.scope.read_dir(path.as_str()).await {
                Ok(entries) => entries,
                Err(VfsError::NotFound(_)) => return Ok(Vec::new()),
                Err(error) => return Err(backend(error)),
            };
            let mut result = Vec::new();
            for entry in entries {
                if entry.kind != VfsKind::File {
                    continue;
                }
                let Some(name) = entry.path.file_name() else {
                    continue;
                };
                let Some(encoded) = name.strip_suffix(".json") else {
                    continue;
                };
                let Some(key) = hex_decode(encoded) else {
                    continue;
                };
                if prefix.as_deref().is_some_and(|prefix| !key.starts_with(prefix)) {
                    continue;
                }
                let data = match this.scope.read(entry.path.as_str()).await {
                    Ok(data) => data,
                    Err(VfsError::NotFound(_)) => continue,
                    Err(error) => return Err(backend(error)),
                };
                let value: Value = serde_json::from_slice(&data)
                    .map_err(|error| StorageError::Serialization(error.to_string()))?;
                result.push(StorageEntry { key, value });
            }
            result.sort_by(|left, right| left.key.cmp(&right.key));
            Ok(result)
        })
    }

    fn list_namespaces(&self) -> StorageFuture<'_, Vec<Namespace>> {
        let this = self.clone();
        Box::pin(async move {
            let entries = match this.scope.read_dir(this.root.as_str()).await {
                Ok(entries) => entries,
                Err(VfsError::NotFound(_)) => return Ok(Vec::new()),
                Err(error) => return Err(backend(error)),
            };
            let mut namespaces = Vec::new();
            for entry in entries {
                if entry.kind != VfsKind::Directory {
                    continue;
                }
                let Some(name) = entry.path.file_name() else {
                    continue;
                };
                if let Ok(namespace) = Namespace::new(name) {
                    namespaces.push(namespace);
                }
            }
            namespaces.sort();
            Ok(namespaces)
        })
    }

    fn flush(&self) -> StorageFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

fn backend(error: VfsError) -> StorageError {
    StorageError::Backend(error.to_string())
}

fn hex_encode(key: &str) -> String {
    use std::fmt::Write as _;
    key.as_bytes().iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

fn hex_decode(encoded: &str) -> Option<String> {
    if !encoded.len().is_multiple_of(2) {
        return None;
    }
    let bytes = (0..encoded.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&encoded[index..index + 2], 16).ok())
        .collect::<Option<Vec<_>>>()?;
    String::from_utf8(bytes).ok()
}
