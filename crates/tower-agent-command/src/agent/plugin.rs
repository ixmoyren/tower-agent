//! 内置工具的静态插件声明。
//!
//! 每个内置工具都是拥有稳定插件名和对应 `tool.<name>` 能力的独立插件。注册、解析
//! 和装配由宿主负责；本模块只提供插件实例。

use std::sync::Arc;

use semver::Version;
use tower_agent_plugin::{
    CapabilityId, PluginContext, PluginError, PluginKind, PluginManifest, StaticPlugin,
};
use tower_agent_vfs::Workspace;

/// 内置静态工具插件的版本。
const BUILTIN_VERSION: Version = Version::new(1, 0, 0);

/// 内置工具插件名称，按稳定的注册顺序排列。
pub const DEFAULT_TOOL_NAMES: [&str; 6] = [
    crate::agent::ReadTool::NAME,
    crate::agent::EditTool::NAME,
    crate::agent::WriteTool::NAME,
    crate::agent::GrepTool::NAME,
    crate::agent::FindTool::NAME,
    crate::agent::LsTool::NAME,
];

macro_rules! define_tool_plugin {
    ($plugin:ident, $name:expr, $build:path) => {
        #[doc = concat!("内置 `", $name, "` 工具的静态插件。")]
        #[derive(Debug, Clone)]
        pub struct $plugin {
            workspace: Workspace,
        }

        impl $plugin {
            #[doc = concat!("为指定工作区构造 `", $name, "` 插件。")]
            #[must_use]
            pub fn new(workspace: Workspace) -> Self {
                Self { workspace }
            }
        }

        impl StaticPlugin for $plugin {
            fn manifest(&self) -> PluginManifest {
                PluginManifest::new($name, BUILTIN_VERSION.clone(), PluginKind::Static)
                    .providing(CapabilityId::new("tool", $name), BUILTIN_VERSION.clone())
            }

            fn install(&self, context: &mut PluginContext) -> Result<(), PluginError> {
                context.register_tool($build(self.workspace.clone()));
                Ok(())
            }
        }
    };
}

define_tool_plugin!(
    ReadPlugin,
    "read",
    crate::agent::create_read_tool_with_workspace
);

/// 共享同一个 [`FileMutationQueue`] 的插件。
///
/// `edit` 是 read-modify-write，`write` 是整文件覆盖；两者必须串行化到同一
/// 文件的同一把锁上，否则并发执行会丢更新。
macro_rules! define_queued_tool_plugin {
    ($plugin:ident, $name:expr, $build:path) => {
        #[doc = concat!("内置 `", $name, "` 工具的静态插件。")]
        #[derive(Debug, Clone)]
        pub struct $plugin {
            workspace: Workspace,
            queue: crate::agent::FileMutationQueue,
        }

        impl $plugin {
            #[doc = concat!("为指定工作区构造 `", $name, "` 插件（自带队列）。")]
            #[must_use]
            pub fn new(workspace: Workspace) -> Self {
                Self {
                    workspace,
                    queue: crate::agent::FileMutationQueue::new(),
                }
            }

            /// 使用调用方提供的共享队列构造插件。
            #[must_use]
            pub fn with_queue(
                workspace: Workspace,
                queue: crate::agent::FileMutationQueue,
            ) -> Self {
                Self { workspace, queue }
            }
        }

        impl StaticPlugin for $plugin {
            fn manifest(&self) -> PluginManifest {
                PluginManifest::new($name, BUILTIN_VERSION.clone(), PluginKind::Static)
                    .providing(CapabilityId::new("tool", $name), BUILTIN_VERSION.clone())
            }

            fn install(&self, context: &mut PluginContext) -> Result<(), PluginError> {
                context.register_tool($build(self.workspace.clone(), self.queue.clone()));
                Ok(())
            }
        }
    };
}

define_queued_tool_plugin!(
    EditPlugin,
    "edit",
    crate::agent::create_edit_tool_with_queue
);
define_queued_tool_plugin!(
    WritePlugin,
    "write",
    crate::agent::create_write_tool_with_queue
);
define_tool_plugin!(
    GrepPlugin,
    "grep",
    crate::agent::create_grep_tool_with_workspace
);
define_tool_plugin!(
    FindPlugin,
    "find",
    crate::agent::create_find_tool_with_workspace
);
define_tool_plugin!(LsPlugin, "ls", crate::agent::create_ls_tool_with_workspace);

/// 构造内置插件实例，但不注册它们。
///
/// 宿主装配层负责将这些值注册到 [`tower_agent_plugin::PluginRegistry`]，
/// 解析并安装它们的工具。
#[must_use]
pub fn builtin_plugins(cwd: impl AsRef<std::path::Path>) -> Vec<Arc<dyn StaticPlugin>> {
    let workspace = Workspace::local(cwd.as_ref())
        .expect("builtin tool plugins: local workspace must be constructible");
    builtin_plugins_with_workspace(workspace)
}

/// 用已有工作区构造内置插件实例。
#[must_use]
pub fn builtin_plugins_with_workspace(workspace: Workspace) -> Vec<Arc<dyn StaticPlugin>> {
    // `edit` 与 `write` 必须共用一把按文件的锁：否则同一文件上的
    // read-modify-write 与整文件覆盖会互相覆盖。
    let queue = crate::agent::FileMutationQueue::new();
    vec![
        Arc::new(ReadPlugin::new(workspace.clone())),
        Arc::new(EditPlugin::with_queue(workspace.clone(), queue.clone())),
        Arc::new(WritePlugin::with_queue(workspace.clone(), queue)),
        Arc::new(GrepPlugin::new(workspace.clone())),
        Arc::new(FindPlugin::new(workspace.clone())),
        Arc::new(LsPlugin::new(workspace)),
    ]
}

#[cfg(test)]
mod tests {
    use tower_agent_plugin::PluginRegistry;

    use super::*;

    #[test]
    fn edit_and_write_share_one_mutation_queue() {
        let workspace = Workspace::local(".").expect("workspace");
        let queue = crate::agent::FileMutationQueue::new();
        let edit = crate::agent::EditTool::with_options(
            workspace.clone(),
            crate::agent::EditToolOptions {
                queue: Some(queue.clone()),
            },
        );
        let write = crate::agent::WriteTool::with_options(
            workspace,
            crate::agent::WriteToolOptions {
                queue: Some(queue.clone()),
            },
        );
        assert!(edit.queue().shares_state_with(write.queue()));
        assert!(edit.queue().shares_state_with(&queue));

        // 默认构造仍然各自独立（不共享全局状态）。
        let edit_default = crate::agent::EditTool::from_workspace(Workspace::local(".").unwrap());
        assert!(!edit_default.queue().shares_state_with(&queue));
    }

    #[test]
    fn builtin_tools_are_independent_static_plugins() {
        let plugins = builtin_plugins(".");
        let manifests: Vec<PluginManifest> =
            plugins.iter().map(|plugin| plugin.manifest()).collect();
        let names: Vec<&str> = manifests
            .iter()
            .map(|manifest| manifest.name.as_str())
            .collect();
        assert_eq!(names, DEFAULT_TOOL_NAMES);
        for manifest in manifests {
            assert_eq!(manifest.kind, PluginKind::Static);
            assert!(
                manifest
                    .provides_capability(&CapabilityId::new("tool", &manifest.name))
                    .is_some()
            );
        }
    }

    #[test]
    fn host_resolution_installs_one_tool_per_plugin() {
        let mut registry = PluginRegistry::new();
        for plugin in builtin_plugins(".") {
            registry.register_plugin(plugin).expect("register plugin");
        }
        let tools = registry
            .resolve()
            .expect("resolve plugins")
            .tools()
            .expect("install");
        let names: Vec<&str> = tools.iter().map(|tool| tool.name()).collect();
        assert_eq!(names, DEFAULT_TOOL_NAMES);
    }

    #[test]
    fn a_replacement_plugin_overrides_one_builtin_by_plugin_name() {
        let mut registry = PluginRegistry::new();
        for plugin in builtin_plugins(".") {
            registry.register_plugin(plugin).expect("register plugin");
        }
        registry
            .register_manifest(
                PluginManifest::new("read", Version::new(2, 0, 0), PluginKind::Dynamic)
                    .providing(CapabilityId::new("tool", "read"), Version::new(2, 0, 0)),
            )
            .expect("register replacement");

        let resolution = registry.resolve().expect("resolve plugins");
        let reads: Vec<_> = resolution
            .plugins()
            .iter()
            .filter(|plugin| plugin.id.name == "read")
            .collect();
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0].kind, PluginKind::Dynamic);
        assert!(
            resolution
                .shadows()
                .iter()
                .any(|shadow| shadow.id.name == "read"),
            "the static read plugin should be shadowed as one plugin"
        );
        assert_eq!(
            resolution
                .plugins()
                .iter()
                .filter(|plugin| plugin.id.name != "read")
                .count(),
            DEFAULT_TOOL_NAMES.len() - 1,
            "other built-in plugins remain active"
        );
    }
}
