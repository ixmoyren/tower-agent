//! 宿主插件组装层：把「这台宿主提供哪些静态插件」收敛到一处。
//!
//! CLI、axum（以及任何依赖 `tower-agent` 的宿主）都从这里取插件集合，而不是各自在
//! 会话装配里硬编码。组装只认工作目录与能力开关，**不掺会话语义**——codemode 的会话根 /
//! 挂载由调用方作为参数传入。
//!
//! 产出的 [`PluginRegistry`] 固定包含：
//!
//! - 七个内置工具插件（`read` / `edit` / …，来自 [`tower_agent_plugin_tools::builtin_plugins`]）；
//!   `shell` 由独立的动态插件 `tower-agent-plugin-shell` 提供；
//! - 五个内置 provider 插件（Anthropic / OpenAI / OpenAI Responses / Google / DeepSeek）；
//! - `codemode`（feature `codemode`，需显式 [`HostPlugins::with_codemode`]）：受保护静态插件，
//!   提供 `tool.codemode`。
//!
//! 宿主可用 [`HostPlugins::with_provider`] 注入自定义 provider，并用
//! [`HostPlugins::assemble`] 同时取得工具与 provider 注册表。需要 JIT 的宿主用
//! [`HostPlugins::host_and_jit`] 取得 SDK 的 `JitHost`（monty 运行时在装配时注册）。

use std::{collections::BTreeSet, path::PathBuf, sync::Arc};

use tower_agent_core::{AgentTool, UiState};
use tower_agent_plugin::{PluginError, PluginKind, PluginRegistry, StaticPlugin};
use tower_agent_plugin_host::Host;
use tower_agent_plugin_sdk::ProviderPluginRegistration;
#[cfg(feature = "jit")]
use tower_agent_plugin_sdk::jit::ScriptRuntimeCatalog;
use tower_agent_provider::{ProviderPlugin, ProviderRegistry};
use tower_agent_vfs::Workspace;

#[cfg(feature = "codemode")]
pub use tower_agent_plugin_sdk::codemode::{Mount, SessionRoot};

/// 宿主静态插件集合的组装器。
pub struct HostPlugins {
    cwd: PathBuf,
    /// 交给 shell / codemode 的执行根（宿主目录或物化副本）；`None` 时用 `cwd`。
    exec_root: Option<PathBuf>,
    workspace: Workspace,
    extra: Vec<Arc<dyn StaticPlugin>>,
    excluded_plugins: BTreeSet<String>,
    #[cfg(feature = "skill")]
    skill_storage: Option<Arc<dyn tower_agent_plugin_sdk::storage::Storage>>,
    #[cfg(feature = "rquickjs")]
    codemode: Option<CodemodeSetup>,
}

/// 解析并安装宿主插件集合后的结果。
pub struct HostAssembly {
    /// 已安装工具。
    pub tools: Vec<AgentTool>,
    /// 已安装 Provider 插件。
    pub providers: ProviderRegistry,
    /// 已安装插件贡献的存储后端。
    #[cfg(feature = "storage-turso")]
    pub storage_backends: Vec<tower_agent_plugin_sdk::storage::StorageBackendRegistration>,
    /// 暴露给模型的 codemode/JIT 合并解释器目录。
    #[cfg(feature = "jit")]
    pub script_catalog: ScriptRuntimeCatalog,
}

#[cfg(feature = "rquickjs")]
struct CodemodeSetup {
    session: SessionRoot,
    mounts: Vec<Mount>,
}

impl HostPlugins {
    /// 以工作目录新建：默认只包含内置工具与 provider 插件。
    ///
    /// 工作目录会映射成一个本地 VFS（OpenDAL `services::Fs`，root = cwd）。
    #[must_use]
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        let cwd = cwd.into();
        let workspace = Workspace::local(&cwd)
            .expect("HostPlugins::new: local workspace must be constructible");
        Self {
            cwd,
            exec_root: None,
            workspace,
            extra: Vec::new(),
            excluded_plugins: BTreeSet::new(),
            #[cfg(feature = "skill")]
            skill_storage: None,
            #[cfg(feature = "rquickjs")]
            codemode: None,
        }
    }

    /// 用已有工作区新建。
    ///
    /// 当前 codemode 的 wasmtime 挂载仍需要一个宿主根，因此只接受本地 Fs 工作区；
    /// 纯 Memory / S3 工作区的 materializer 接通后再放开。
    pub fn with_workspace(workspace: Workspace) -> Result<Self, PluginError> {
        let cwd = workspace.host_root().ok_or_else(|| PluginError::Load {
            plugin: "workspace".to_owned(),
            message: "codemode materializer is not wired yet; pass a local workspace".to_owned(),
        })?;
        Ok(Self {
            cwd: cwd.to_path_buf(),
            exec_root: None,
            workspace,
            extra: Vec::new(),
            excluded_plugins: BTreeSet::new(),
            #[cfg(feature = "skill")]
            skill_storage: None,
            #[cfg(feature = "rquickjs")]
            codemode: None,
        })
    }

    /// 指定 shell / codemode 使用的执行根。
    ///
    /// 传 `ExecutionRoot::Direct` 的宿主目录或 `Materialized` 的临时副本；
    /// 没有 FUSE/WinFsp，所以这里只是一个真实目录路径。
    #[must_use]
    pub fn with_exec_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.exec_root = Some(root.into());
        self
    }

    /// 向模型声明的解释器目录。
    #[cfg(feature = "jit")]
    #[must_use]
    pub fn script_catalog(&self) -> ScriptRuntimeCatalog {
        #[cfg(all(feature = "rquickjs", feature = "monty"))]
        let interpreters = vec![
            tower_agent_plugin_rquickjs::RquickjsRuntime::interpreter_descriptor(),
            tower_agent_plugin_monty::MontyRuntime::interpreter_descriptor(),
        ];
        #[cfg(all(feature = "rquickjs", not(feature = "monty")))]
        let interpreters =
            vec![tower_agent_plugin_rquickjs::RquickjsRuntime::interpreter_descriptor()];
        #[cfg(all(not(feature = "rquickjs"), feature = "monty"))]
        let interpreters = vec![tower_agent_plugin_monty::MontyRuntime::interpreter_descriptor()];
        #[cfg(all(not(feature = "rquickjs"), not(feature = "monty")))]
        let interpreters: Vec<tower_agent_plugin_sdk::codemode::InterpreterDescriptor> = Vec::new();
        ScriptRuntimeCatalog::from_interpreters(interpreters)
    }

    /// 追加 codemode：JS + coreutils 沙箱工具，作为受保护静态插件（`tool.codemode`）。
    ///
    /// `session` 决定沙箱里 `/` 是临时目录（会话即焚）还是持久目录；`mounts` 是会话根之外
    /// 的额外挂载。构造本身很便宜——组件要到安装时才编译（由插件内部缓存）。
    #[cfg(feature = "rquickjs")]
    #[must_use]
    pub fn with_codemode(mut self, session: SessionRoot, mounts: Vec<Mount>) -> Self {
        self.codemode = Some(CodemodeSetup { session, mounts });
        self
    }

    /// 为内置 skill 插件配置 storage 后端（用于 `backend="storage"` 的 skill）。
    #[cfg(feature = "skill")]
    #[must_use]
    pub fn with_skill_storage(
        mut self,
        storage: Arc<dyn tower_agent_plugin_sdk::storage::Storage>,
    ) -> Self {
        self.skill_storage = Some(storage);
        self
    }

    /// 追加任意宿主静态插件（宿主自己的扩展）。
    #[must_use]
    pub fn with_plugin(mut self, plugin: Arc<dyn StaticPlugin>) -> Self {
        self.extra.push(plugin);
        self
    }

    /// 接入已连接的静态内置 MCP client 插件。
    #[cfg(feature = "mcp")]
    #[must_use]
    pub fn with_mcp(self, plugin: Arc<tower_agent_plugin_mcp::McpPlugin>) -> Self {
        self.with_plugin(plugin)
    }

    /// 通过通用插件宿主注册一个 Provider 插件。
    #[must_use]
    pub fn with_provider(self, plugin: Arc<dyn ProviderPlugin>) -> Self {
        self.with_provider_kind(plugin, PluginKind::Static)
    }

    /// 使用显式插件形态注册一个 Provider 插件。
    #[must_use]
    pub fn with_provider_kind(mut self, plugin: Arc<dyn ProviderPlugin>, kind: PluginKind) -> Self {
        let descriptor = plugin.descriptor();
        if kind == PluginKind::Static {
            self.excluded_plugins
                .insert(format!("provider.{}", descriptor.id));
        }
        self.extra.push(Arc::new(
            ProviderPluginRegistration::new(plugin).with_kind(kind),
        ));
        self
    }

    /// 组装成基础注册表（内置工具 + provider + 宿主扩展；不含 `codemode`）。
    ///
    /// 需要 codemode 时用 [`HostPlugins::host`]：它先建宿主中心，再注册 protected 的
    /// `codemode` 插件（插件需要拿到宿主句柄，因此不能在裸注册表阶段构造）。
    #[must_use]
    pub fn registry(mut self) -> PluginRegistry {
        let mut registry = PluginRegistry::new();
        for plugin in
            tower_agent_plugin_tools::builtin_plugins_with_workspace(self.workspace.clone())
        {
            registry
                .register_plugin(plugin)
                .expect("内置工具插件清单固定且自洽");
        }
        for plugin in tower_agent_plugin_providers::plugins() {
            if self.excluded_plugins.contains(&plugin.manifest().name) {
                continue;
            }
            registry
                .register_plugin(plugin)
                .expect("内置 provider 插件清单固定且自洽");
        }
        #[cfg(feature = "skill")]
        {
            let mut plugin = tower_agent_plugin_skill::SkillPlugin::new(self.workspace.clone());
            if let Some(storage) = self.skill_storage.take() {
                plugin = plugin.with_storage(storage);
            }
            registry
                .register_plugin(Arc::new(plugin))
                .expect("内置 skill 插件清单固定且自洽");
        }
        for plugin in self.extra {
            registry
                .register_plugin(plugin)
                .expect("宿主插件清单应当自洽");
        }
        registry
    }

    /// 构造共享宿主中心。
    ///
    /// 这是宿主侧的唯一装配入口：注册表、工具目录、UI、exec 路由、权限、Hook 与动态插件
    /// 都由返回的 [`Host`] 统一持有；CLI / axum 共用它，解释器只是它的租户。
    pub fn host(mut self, ui: UiState) -> Result<Arc<Host>, PluginError> {
        let cwd = self.cwd.clone();
        let workspace = self.workspace.clone();
        // 外部进程（shell / wasmtime）优先使用显式执行根（宿主目录或物化副本），
        // 这样它们看到的是该目录的内容，而不是进程 cwd。
        let exec_root = self.exec_root.clone().unwrap_or_else(|| cwd.clone());
        #[cfg(feature = "rquickjs")]
        let codemode = self.codemode.take();
        let registry = self.registry();
        let host = Host::new(ui, registry);
        host.set_workspace_root(exec_root.clone());
        // 动态插件默认只能只读访问整个工作区；写需宿主显式配置。
        host.set_vfs_workspace(workspace, true);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let gc_host = std::sync::Arc::clone(&host);
            handle.spawn(async move {
                let ttl = std::time::Duration::from_secs(24 * 60 * 60);
                let _ = gc_host.gc_vfs_temps(ttl).await;
                let _ = gc_host.gc_vfs_cache(ttl).await;
            });
        }
        #[cfg(feature = "rquickjs")]
        if let Some(setup) = codemode {
            let surface = tower_agent_plugin_rquickjs::ExecCapabilitySurface::new(
                setup.session.clone(),
                setup.mounts.clone(),
            )
            .map_err(|error| PluginError::Load {
                plugin: "codemode-exec".to_owned(),
                message: error.to_string(),
            })?;
            host.set_capability_surface(Arc::new(surface));
            let plugin = tower_agent_plugin_rquickjs::CodemodePlugin::new(
                exec_root,
                setup.session,
                Arc::clone(&host),
            )
            .with_mounts(setup.mounts);
            host.register_static_plugin(Arc::new(plugin))?;
        } else {
            host.resolve_and_apply()?;
        }
        #[cfg(not(feature = "rquickjs"))]
        {
            let _ = cwd;
            host.resolve_and_apply()?;
        }
        Ok(host)
    }

    /// 组装、解析并安装，直接得到工具目录（不需要 mods 的宿主用这个）。
    pub fn tools(self) -> Result<Vec<AgentTool>, PluginError> {
        Ok(self.host(UiState::new())?.tools())
    }

    /// 解析并安装宿主插件集合。
    pub fn assemble(self) -> Result<HostAssembly, PluginError> {
        #[cfg(feature = "jit")]
        let script_catalog = self.script_catalog();
        let host = self.host(UiState::new())?;
        let (tools, inspected) = host.resolve_inspect(|context| {
            let mut providers = ProviderRegistry::new();
            for extension in context.extensions::<Arc<dyn ProviderPlugin>>() {
                providers
                    .register(Arc::clone(extension.value))
                    .map_err(|error| PluginError::Install {
                        plugin: "provider".into(),
                        message: error.to_string(),
                    })?;
            }
            #[cfg(feature = "storage-turso")]
            let storage_backends = context
                .extensions::<tower_agent_plugin_sdk::storage::StorageBackendRegistration>()
                .map(|extension| extension.value.clone())
                .collect::<Vec<_>>();
            #[cfg(not(feature = "storage-turso"))]
            let storage_backends = ();
            Ok::<_, PluginError>((providers, storage_backends))
        })?;
        let (providers, storage_backends) = inspected?;
        #[cfg(not(feature = "storage-turso"))]
        let _: () = storage_backends;
        Ok(HostAssembly {
            tools,
            providers,
            #[cfg(feature = "storage-turso")]
            storage_backends,
            #[cfg(feature = "jit")]
            script_catalog,
        })
    }

    /// 装配并只返回 Provider 注册表。
    pub fn providers(self) -> Result<ProviderRegistry, PluginError> {
        Ok(self.assemble()?.providers)
    }

    /// 构造宿主中心 + SDK JIT 宿主，并注册 monty 运行时（feature `monty`）。
    ///
    /// CLI / axum 持有返回的 [`tower_agent_plugin_sdk::jit_host::JitHost`] 做持久化、
    /// `jit_*` 作者工具、预热与停机；不再直接持有 `ModManager`。
    #[cfg(feature = "monty")]
    pub fn host_and_jit(
        self,
        ui: UiState,
    ) -> Result<(Arc<Host>, Arc<tower_agent_plugin_sdk::jit_host::JitHost>), PluginError> {
        let workspace = self.workspace.clone();
        let host = self.host(ui)?;
        let services: Arc<dyn tower_agent_plugin_sdk::jit::JitHostServices> = host.clone();
        let jit = tower_agent_plugin_sdk::jit_host::JitHost::new(Arc::clone(&services));
        let manager = tower_agent_plugin_monty::ModManager::runtime(services, workspace.clone());
        manager.mount_workspace()?;
        let runtime = tower_agent_plugin_monty::MontyRuntime::new(Arc::clone(&manager));
        jit.register_runtime(runtime)
            .map_err(|error| PluginError::Load {
                plugin: "agent-jit".to_owned(),
                message: error.to_string(),
            })?;
        jit.register_authoring_plugin()?;
        manager.attach_jit(Arc::clone(&jit));
        host.resolve_and_apply()?;
        Ok((host, jit))
    }
}
