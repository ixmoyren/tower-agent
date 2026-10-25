//! 面向插件作者和宿主的 Provider 能力。
//!
//! Provider 不是特殊插件形态，而是把 [`ProviderPlugin`] 安装到通用
//! [`PluginContext`] 扩展槽中的普通静态、动态或 JIT 插件。本模块负责
//! Provider 专用适配，`tower-agent-plugin` 保持领域无关。

#[cfg(feature = "dynamic")]
pub mod dynamic;
pub mod wire;

use std::sync::Arc;

use crate::{CapabilityId, PluginContext, PluginError, PluginKind, PluginManifest, StaticPlugin};
use tower_agent_provider::ProviderPlugin;

#[cfg(feature = "dynamic")]
pub use dynamic::DynamicProviderPlugin;

/// 将 [`ProviderPlugin`] 注册为独立静态插件。
///
/// 插件名为 `provider.<id>`，并提供同名的 `provider.<id>` 能力。
pub struct ProviderPluginRegistration {
    plugin: Arc<dyn ProviderPlugin>,
    kind: PluginKind,
}

impl ProviderPluginRegistration {
    /// 将 Provider 插件包装为静态插件。
    #[must_use]
    pub fn new(plugin: Arc<dyn ProviderPlugin>) -> Self {
        Self {
            plugin,
            kind: PluginKind::Static,
        }
    }

    /// 设置注册表解析时使用的插件形态。
    #[must_use]
    pub fn with_kind(mut self, kind: PluginKind) -> Self {
        self.kind = kind;
        self
    }

    /// 访问被包装的 Provider 插件。
    #[must_use]
    pub fn plugin(&self) -> &Arc<dyn ProviderPlugin> {
        &self.plugin
    }
}

impl StaticPlugin for ProviderPluginRegistration {
    fn manifest(&self) -> PluginManifest {
        let descriptor = self.plugin.descriptor();
        let capability = CapabilityId::new("provider", descriptor.id.clone());
        PluginManifest::new(
            format!("provider.{}", descriptor.id),
            descriptor.version.clone(),
            self.kind,
        )
        .providing(capability, descriptor.version)
    }

    fn install(&self, context: &mut PluginContext) -> Result<(), PluginError> {
        context.register_extension(Arc::clone(&self.plugin));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use semver::Version;
    use tower_agent_provider::{
        CredentialDescriptor, ProviderBuild, ProviderConfig, ProviderDescriptor,
        ProviderPluginError,
    };

    use super::*;

    struct TestProvider;

    impl ProviderPlugin for TestProvider {
        fn descriptor(&self) -> ProviderDescriptor {
            ProviderDescriptor::new("test", "Test", Version::new(1, 2, 3))
                .api("test-api")
                .default_model("test-model")
                .credentials(CredentialDescriptor::None)
        }

        fn build(&self, _config: &ProviderConfig) -> Result<ProviderBuild, ProviderPluginError> {
            Err(ProviderPluginError::InvalidConfig {
                provider: "test".into(),
                message: "not used in this test".into(),
            })
        }
    }

    #[test]
    fn provider_plugin_manifest_and_extension_are_installed() {
        let plugin = ProviderPluginRegistration::new(Arc::new(TestProvider));
        let manifest = plugin.manifest();
        assert_eq!(manifest.name, "provider.test");
        assert_eq!(manifest.kind, PluginKind::Static);
        assert!(
            manifest
                .provides_capability(&CapabilityId::new("provider", "test"))
                .is_some()
        );

        let mut context = PluginContext::new();
        plugin.install(&mut context).expect("install provider");
        assert_eq!(context.extensions::<Arc<dyn ProviderPlugin>>().count(), 1);

        let dynamic =
            ProviderPluginRegistration::new(Arc::new(TestProvider)).with_kind(PluginKind::Dynamic);
        assert_eq!(dynamic.manifest().kind, PluginKind::Dynamic);
    }
}
