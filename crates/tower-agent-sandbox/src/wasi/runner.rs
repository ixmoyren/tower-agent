//! 在 wasmtime 里运行 wasip2 命令组件，文件系统走 [`Workspace`]。
//!
//! 与 `tower-agent-plugin-sdk/wasmtime` 的通用沙箱同构：组件编译一次、
//! 每次调用新建 `Store`；内存上限、epoch 超时、stdio 捕获都在这里。
//! 区别是 linker 里 `wasi:filesystem` 被替换成 [`WorkspaceStorage`]，
//! 因此 guest 看到的是工作区，而不是宿主目录。

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use super::{VfsCtx, VfsState, VfsView, add_vfs_to_linker};
use thiserror::Error;
use tracing::Instrument as _;
use wasmtime::{
    Config, Engine, Store, StoreLimits, StoreLimitsBuilder,
    component::{Component, Linker},
};
use wasmtime_wasi::{
    I32Exit, ResourceTable, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView,
    p2::{
        bindings::Command,
        pipe::{MemoryInputPipe, MemoryOutputPipe},
    },
};

use super::{WorkspaceStorage, vfs_ctx};

/// epoch 中断的检查间隔。
const EPOCH_TICK: Duration = Duration::from_millis(50);
/// 单次命令 stdout/stderr 上限。
const OUTPUT_CAPACITY: usize = 8 * 1024 * 1024;

/// 沙箱选项。
#[derive(Debug, Clone)]
pub struct VfsSandboxOptions {
    /// wasm 线性内存上限。
    pub memory_limit: usize,
    /// wasm 栈上限。
    pub max_wasm_stack: usize,
    /// 单次 `run` 的默认超时；`None` 表示不限。
    pub timeout: Option<Duration>,
}

impl Default for VfsSandboxOptions {
    fn default() -> Self {
        Self {
            memory_limit: 256 * 1024 * 1024,
            max_wasm_stack: 512 * 1024,
            timeout: None,
        }
    }
}

/// 沙箱错误。
#[derive(Debug, Error)]
pub enum SandboxError {
    /// 引擎/组件/链接配置失败。
    #[error("sandbox setup: {0}")]
    Setup(String),
    /// 运行期错误（trap、退出异常等）。
    #[error("sandbox run: {0}")]
    Run(String),
    /// 工作区错误。
    #[error(transparent)]
    Vfs(#[from] super::error::VfsError),
}

/// 一次命令的输出。
#[derive(Debug, Clone, Default)]
pub struct CommandResult {
    /// 退出码。
    pub code: i32,
    /// 标准输出。
    pub stdout: Vec<u8>,
    /// 标准错误。
    pub stderr: Vec<u8>,
}

struct State {
    ctx: WasiCtx,
    table: ResourceTable,
    vfs: VfsCtx<WorkspaceStorage>,
    limits: StoreLimits,
}

impl WasiView for State {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.ctx,
            table: &mut self.table,
        }
    }
}

impl VfsView for State {
    type Storage = WorkspaceStorage;

    fn vfs(&mut self) -> VfsState<'_, Self::Storage> {
        VfsState {
            ctx: &mut self.vfs,
            table: &mut self.table,
        }
    }
}

/// 以 [`tower_agent_vfs::Workspace`] 为文件系统的 wasip2 命令沙箱。
pub struct VfsCommandSandbox {
    engine: Engine,
    component: Component,
    linker: Linker<State>,
    options: VfsSandboxOptions,
    _epoch_ticker: Option<Arc<AtomicBool>>,
}

impl std::fmt::Debug for VfsCommandSandbox {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VfsCommandSandbox")
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl VfsCommandSandbox {
    /// 编译组件并配置 WASI + VFS linker。
    pub fn new(wasm: &[u8], options: VfsSandboxOptions) -> Result<Self, SandboxError> {
        let mut config = Config::new();
        config.wasm_component_model(true);
        config.epoch_interruption(true);
        config.max_wasm_stack(options.max_wasm_stack);
        let engine = Engine::new(&config)
            .map_err(|error| SandboxError::Setup(format!("engine: {error}")))?;

        let epoch_ticker = options.timeout.map(|_| {
            let alive = Arc::new(AtomicBool::new(true));
            let flag = Arc::clone(&alive);
            let ticker_engine = engine.clone();
            let _ = std::thread::Builder::new()
                .name("wasi-vfs-epoch".to_owned())
                .spawn(move || {
                    while flag.load(Ordering::Relaxed) {
                        std::thread::sleep(EPOCH_TICK);
                        ticker_engine.increment_epoch();
                    }
                });
            alive
        });

        let component = Component::new(&engine, wasm)
            .map_err(|error| SandboxError::Setup(format!("component: {error}")))?;
        let mut linker = Linker::new(&engine);
        wasmtime_wasi::p2::add_to_linker_async(&mut linker)
            .map_err(|error| SandboxError::Setup(format!("wasi linker: {error}")))?;
        // 在标准 WASI 之后覆盖 `wasi:filesystem`，其余接口（clocks/random/sockets…）
        // 保持 wasmtime-wasi 的实现。`allow_shadowing` 只在这段覆盖期间打开。
        linker.allow_shadowing(true);
        let linked = add_vfs_to_linker::<State>(&mut linker);
        linker.allow_shadowing(false);
        linked.map_err(|error| SandboxError::Setup(format!("vfs linker: {error}")))?;

        Ok(Self {
            engine,
            component,
            linker,
            options,
            _epoch_ticker: epoch_ticker,
        })
    }

    /// 配置。
    #[must_use]
    pub fn options(&self) -> &VfsSandboxOptions {
        &self.options
    }

    /// 运行一次命令；`args[0]` 是 guest 看到的程序名。
    ///
    /// 每次调用都会新建 `Store`；trap/超时只影响这一次，工作区里的文件变更
    /// 已经通过 `Workspace` 落盘。
    pub async fn run(
        &self,
        workspace: &tower_agent_vfs::Workspace,
        args: &[String],
        env: &[(String, String)],
        stdin: Vec<u8>,
        timeout: Option<Duration>,
    ) -> Result<CommandResult, SandboxError> {
        let program = args.first().cloned().unwrap_or_default();
        let span = tracing::info_span!(
            "sandbox.exec",
            "sandbox.runtime" = "wasi",
            "sandbox.program" = %program,
            "sandbox.argv_len" = args.len(),
            "sandbox.exit_code" = tracing::field::Empty,
        );
        let started = std::time::Instant::now();
        let result = async move { self.run_inner(workspace, args, env, stdin, timeout).await }
            .instrument(span.clone())
            .await;
        if let Ok(result) = &result {
            span.record("sandbox.exit_code", result.code);
        }
        tracing::event!(
                target: "tower_metrics",
                tracing::Level::INFO,
                {
                    histogram.agent_sandbox_duration = started.elapsed().as_secs_f64(),
                    runtime = "wasi",
                }
        );
        result
    }

    async fn run_inner(
        &self,
        workspace: &tower_agent_vfs::Workspace,
        args: &[String],
        env: &[(String, String)],
        stdin: Vec<u8>,
        timeout: Option<Duration>,
    ) -> Result<CommandResult, SandboxError> {
        let stdin_pipe = MemoryInputPipe::new(stdin);
        let stdout_pipe = MemoryOutputPipe::new(OUTPUT_CAPACITY);
        let stderr_pipe = MemoryOutputPipe::new(OUTPUT_CAPACITY);

        let mut builder = WasiCtxBuilder::new();
        if let Some(context) = tower_agent_core::observability::trace_context() {
            for (key, value) in context.envs() {
                builder.env(key, value);
            }
        }
        builder.args(args);
        for (key, value) in env {
            builder.env(key, value);
        }
        builder.stdin(stdin_pipe);
        builder.stdout(stdout_pipe.clone());
        builder.stderr(stderr_pipe.clone());

        let state = State {
            ctx: builder.build(),
            table: ResourceTable::new(),
            vfs: vfs_ctx(workspace)?,
            limits: StoreLimitsBuilder::new()
                .memory_size(self.options.memory_limit)
                .build(),
        };
        let mut store = Store::new(&self.engine, state);
        store.limiter(|state| &mut state.limits);

        let deadline = timeout.or(self.options.timeout);
        let ticks = deadline.map_or(u64::MAX, |timeout| {
            (timeout.as_millis() as u64)
                .div_ceil(EPOCH_TICK.as_millis() as u64)
                .max(1)
        });
        store.set_epoch_deadline(ticks);

        let command = Command::instantiate_async(&mut store, &self.component, &self.linker)
            .await
            .map_err(|error| SandboxError::Run(format!("instantiate: {error}")))?;

        let run = command.wasi_cli_run().call_run(&mut store);
        let outcome = match deadline {
            Some(deadline) => tokio::time::timeout(deadline, run)
                .await
                .map_err(|_| SandboxError::Run(format!("timed out after {deadline:?}")))?,
            None => run.await,
        };

        let code = match outcome {
            Ok(Ok(())) => 0,
            Ok(Err(())) => 1,
            Err(error) => match error.downcast_ref::<I32Exit>() {
                Some(exit) => exit.0,
                None => return Err(SandboxError::Run(error.to_string())),
            },
        };

        Ok(CommandResult {
            code,
            stdout: stdout_pipe.contents().to_vec(),
            stderr: stderr_pipe.contents().to_vec(),
        })
    }
}
