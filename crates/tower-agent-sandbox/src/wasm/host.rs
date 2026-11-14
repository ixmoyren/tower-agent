//! `Store` 的宿主状态：WASI 上下文、资源表与 wasm 内存上限。

use wasmtime::{StoreLimits, StoreLimitsBuilder};
use wasmtime_wasi::{ResourceTable, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

#[cfg(feature = "wasi")]
use tower_agent_vfs::Workspace;

#[cfg(feature = "wasi")]
use crate::wasi::{VfsCtx, VfsState, VfsView, WorkspaceStorage, vfs_ctx};

/// 沙箱实例的宿主状态。
///
/// WASI 上下文**不挂任何 preopen**，因此 wasm 侧没有宿主文件系统直通；想要文件访问由
/// 上层（如 monty 的挂载表）自己为具体能力实现。
pub struct HostState {
    /// WASI 上下文。
    pub ctx: WasiCtx,
    /// WASI 资源表。
    pub table: ResourceTable,
    /// wasm 线性内存上限（由 `Store::limiter` 应用）。
    pub limits: StoreLimits,
    /// 可选的工作区 VFS；`Some` 时 linker 的 `wasi:filesystem` 被替换。
    #[cfg(feature = "wasi")]
    pub vfs: Option<VfsCtx<WorkspaceStorage>>,
}

impl HostState {
    /// 按内存上限构造。
    #[must_use]
    pub fn new(memory_limit: usize) -> Self {
        Self {
            ctx: WasiCtxBuilder::new().build(),
            table: ResourceTable::new(),
            limits: StoreLimitsBuilder::new().memory_size(memory_limit).build(),
            #[cfg(feature = "wasi")]
            vfs: None,
        }
    }

    /// 用已有的 [`WasiCtx`] 构造（调用方自己配置 args/stdio）。
    #[must_use]
    pub fn with_ctx(memory_limit: usize, ctx: WasiCtx) -> Self {
        Self {
            ctx,
            table: ResourceTable::new(),
            limits: StoreLimitsBuilder::new().memory_size(memory_limit).build(),
            #[cfg(feature = "wasi")]
            vfs: None,
        }
    }

    /// 给实例挂上工作区 VFS；挂载表非法时返回错误。
    #[cfg(feature = "wasi")]
    pub fn with_vfs(mut self, workspace: &Workspace) -> Result<Self, crate::wasi::VfsError> {
        self.vfs = Some(vfs_ctx(workspace)?);
        Ok(self)
    }
}

impl WasiView for HostState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.ctx,
            table: &mut self.table,
        }
    }
}

#[cfg(feature = "wasi")]
impl VfsView for HostState {
    type Storage = WorkspaceStorage;

    fn vfs(&mut self) -> VfsState<'_, Self::Storage> {
        VfsState {
            ctx: self
                .vfs
                .as_mut()
                .expect("VFS linker installed without a VFS context"),
            table: &mut self.table,
        }
    }
}
