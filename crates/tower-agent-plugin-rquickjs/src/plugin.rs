//! codemode 的**静态插件**形态。
//!
//! 与 [`CodemodeTool`](crate::CodemodeTool) 的关系：工具是「能干什么」，插件是「怎么被宿主
//! 纳入统一解析」——名字与能力都标成 **protected**，于是动态（dylib）与 JIT（monty mods）
//! 插件拿同名来顶替能力时会被拒绝（JIT 与动态两条路都已按名字响亮报错）。

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use semver::Version;
use tower_agent_core::AgentTool;
use tower_agent_plugin_host::Host;
use tower_agent_plugin_sdk::codemode::ScriptPermissions;
use tower_agent_plugin_sdk::{
    CapabilityId, PluginContext, PluginError, PluginKind, PluginManifest, StaticPlugin,
};

use crate::{CodemodeError, CodemodeHost, CodemodeTool, Mount, SessionRoot};

/// 插件名（受保护，不可被遮蔽）。
pub const PLUGIN_NAME: &str = "codemode";

/// codemode 静态插件：安装时把 `codemode` 工具登记进上下文。
pub struct CodemodePlugin {
    cwd: PathBuf,
    session: SessionRoot,
    mounts: Vec<Mount>,
    permissions: ScriptPermissions,
    /// 共享宿主能力中心（工具表 / UI / Hook / 权限策略）。
    host: Arc<Host>,
    /// 编译好的工具（`CodemodeTool::new` 会同步编译两个 wasm 组件，很贵）。
    ///
    /// 注册表每次 `resolve` 都会调用 `install`，所以这里只编译一次、之后 clone；
    /// `AgentTool` 非 `Sync`，用 `Mutex` 包一层让它能进 `StaticPlugin`。
    tool: Mutex<Option<AgentTool>>,
    /// 与 JS JIT 共享的已编译 codemode 宿主；设置后不再自己编译组件。
    codemode: Option<Arc<CodemodeHost>>,
}

impl CodemodePlugin {
    /// 用工作目录、会话根形态与共享宿主构造。
    #[must_use]
    pub fn new(cwd: impl Into<PathBuf>, session: SessionRoot, host: Arc<Host>) -> Self {
        Self {
            cwd: cwd.into(),
            session,
            mounts: Vec::new(),
            permissions: ScriptPermissions::default(),
            host,
            tool: Mutex::new(None),
            codemode: None,
        }
    }

    /// 复用已编译的 codemode 宿主（JS JIT 与工具共享同一份 wasm 组件）。
    #[must_use]
    pub fn with_codemode_host(mut self, host: Arc<CodemodeHost>) -> Self {
        self.codemode = Some(host);
        self
    }

    /// 追加额外挂载。
    #[must_use]
    pub fn with_mounts(mut self, mounts: Vec<Mount>) -> Self {
        self.mounts = mounts;
        self
    }

    /// 设置脚本可使用的共享能力权限。
    #[must_use]
    pub fn with_permissions(mut self, permissions: ScriptPermissions) -> Self {
        self.permissions = permissions;
        self
    }
}

impl StaticPlugin for CodemodePlugin {
    fn manifest(&self) -> PluginManifest {
        let version = Version::new(1, 0, 0);
        PluginManifest::new(PLUGIN_NAME, version.clone(), PluginKind::Static)
            .providing(CapabilityId::new("tool", "codemode"), version)
            .protected()
    }

    fn install(&self, context: &mut PluginContext) -> Result<(), PluginError> {
        let mut cached = self.tool.lock().map_err(|_| PluginError::Install {
            plugin: PLUGIN_NAME.to_owned(),
            message: "codemode plugin mutex poisoned".to_owned(),
        })?;
        if cached.is_none() {
            let tool = match &self.codemode {
                Some(host) => CodemodeTool::from_host(Arc::clone(host)),
                None => CodemodeTool::for_workspace_with(
                    &self.cwd,
                    self.session.clone(),
                    &self.mounts,
                    Arc::clone(&self.host),
                    self.permissions,
                ),
            }
            .map_err(|error: CodemodeError| PluginError::Install {
                plugin: PLUGIN_NAME.to_owned(),
                message: error.to_string(),
            })?
            .into_agent_tool();
            *cached = Some(tool);
        }
        let tool = cached.as_ref().ok_or_else(|| PluginError::Install {
            plugin: PLUGIN_NAME.to_owned(),
            message: "codemode tool missing after build".to_owned(),
        })?;
        context.register_tool(tool.clone());
        Ok(())
    }
}
