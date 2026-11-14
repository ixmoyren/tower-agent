//! 插件侧的 storage 能力。
//!
//! 核心类型（`Storage`/`Namespace`/适配器/`StorageManager`）已拆分到
//! [`tower_agent_storage`]；这里保留插件集成层 [`StoragePlugin`]，并
//! 重新导出核心 API，旧路径 `tower_agent_plugin_sdk::storage::*` 继续可用。

use std::sync::Arc;

use semver::Version;
use tower_agent_plugin::{
    CapabilityId, PluginContext, PluginError, PluginKind, PluginManifest, StaticPlugin,
};
use tower_agent_storage::{
    Storage as CoreStorage, StorageBackendRegistration as CoreStorageBackendRegistration,
};

pub use tower_agent_storage::*;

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
    backend: Arc<dyn CoreStorage>,
}

impl StoragePlugin {
    /// 用后端名、版本与实现构造。
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        version: Version,
        backend: Arc<dyn CoreStorage>,
    ) -> Self {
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
    pub fn storage(&self) -> Arc<dyn CoreStorage> {
        Arc::clone(&self.backend)
    }

    /// 注册到宿主上下文的后端描述。
    #[must_use]
    pub fn registration(&self) -> CoreStorageBackendRegistration {
        CoreStorageBackendRegistration {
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
