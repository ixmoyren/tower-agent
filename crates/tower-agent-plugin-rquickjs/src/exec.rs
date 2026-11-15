//! 命令层：把 guest 的 `exec(name, args, opts)` 落成「起一份 coreutils 组件实例、内存 stdio、
//! 拿回 code/stdout/stderr」。
//!
//! 命令的 stdout/stderr 通过 WASI 内存管道；文件系统走
//! [`tower_agent_sandbox::wasi::VfsCommandSandbox`]，guest 的 `/` 映射到会话根，
//! 额外挂载按 `Mount` 表投影；不再 preopen 宿主目录。
//!
//! 三条硬约束（都踩过，见 `docs/codemode.md` §6）：
//! 1. **`argv[0]` 是裸命令名**（`cat`），组件靠它分发，`uucore::util_name()` 也读它；
//! 2. **argv 必须包含 `argv[0]`**，否则 clap 会把第一个真实参数当程序名吃掉；
//! 3. **会话根要映射成 guest 的 `/`**：uucore 的 `canonicalize` 会逐级 `stat` 前缀，
//!    只挂子目录时 `mv` 会直接 `ENOENT`（`cp` 却正常）。

use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use tower_agent_sandbox::wasi::{VfsCommandSandbox, VfsSandboxOptions};
use tower_agent_plugin_sdk::vfs::{MountMode, VfsPath, Workspace};
use tower_agent_sandbox::wasm::SandboxOptions;

use crate::{
    CodemodeError, Mount,
    component::tower_agent::codemode::host::{ExecOpts, ExecResult},
};

/// 「命令即将开始」的回调类型（给 [`crate::CodemodeTool`] 推进度用）。
pub(crate) type ProgressSink = Box<dyn FnMut(&str, &[String])>;

thread_local! {
    /// 当前线程的进度回调。
    ///
    /// `exec` 是同步 host import，跑在调用 `run` 的线程上，所以 `thread_local` 足够，
    /// 也不需要在 `ExecService` 里放共享状态。
    static PROGRESS: std::cell::RefCell<Option<ProgressSink>> = const { std::cell::RefCell::new(None) };
}

/// 设置（或清除）当前线程的进度回调。
pub(crate) fn set_progress_sink(sink: Option<ProgressSink>) {
    PROGRESS.with(|slot| *slot.borrow_mut() = sink);
}

/// 通知一次「命令即将开始」。
fn notify_progress(name: &str, args: &[String]) {
    PROGRESS.with(|slot| {
        if let Some(sink) = slot.borrow_mut().as_mut() {
            sink(name, args);
        }
    });
}

/// 进程内共享的**命令沙箱**。
///
/// coreutils 组件 7.4 MB，编译一次实测 ~10 s，而实例化只要几毫秒——所以引擎要跨 host
/// 复用。会话根与挂载是 per-`Workspace` 的，因此不参与缓存键。
static COMMAND_SANDBOXES: Mutex<Vec<(u64, Arc<VfsCommandSandbox>)>> = Mutex::new(Vec::new());

fn shared_sandbox(
    wasm: &[u8],
    command_timeout: Duration,
    options: &SandboxOptions,
) -> Result<Arc<VfsCommandSandbox>, CodemodeError> {
    let mut hasher = DefaultHasher::new();
    wasm.hash(&mut hasher);
    command_timeout.as_millis().hash(&mut hasher);
    options.memory_limit.hash(&mut hasher);
    options.max_wasm_stack.hash(&mut hasher);
    let key = hasher.finish();

    let mut cache = COMMAND_SANDBOXES
        .lock()
        .map_err(|_| CodemodeError::Worker("命令沙箱缓存中毒".to_owned()))?;
    if let Some((_, sandbox)) = cache.iter().find(|(cached, _)| *cached == key) {
        return Ok(Arc::clone(sandbox));
    }
    let sandbox = Arc::new(
        VfsCommandSandbox::new(
            wasm,
            VfsSandboxOptions {
                memory_limit: options.memory_limit,
                max_wasm_stack: options.max_wasm_stack,
                timeout: Some(command_timeout),
            },
        )
        .map_err(|error| CodemodeError::Worker(format!("coreutils sandbox: {error}")))?,
    );
    cache.push((key, Arc::clone(&sandbox)));
    Ok(sandbox)
}

/// 命令层的后端：一份共享的 coreutils 沙箱 + 一个工作区。
///
/// 所有命令实例共享同一个编译产物，但每次执行都开一个新的 `Store`——
/// 也就是「组件编译一次、实例每次新建」。trap 只污染那一次的 `Store`。
pub struct ExecService {
    sandbox: Arc<VfsCommandSandbox>,
    workspace: Workspace,
    root: PathBuf,
}

impl ExecService {
    /// 用 coreutils 组件字节、会话根与挂载表构造。`root` 会被映射成 guest 的 `/`。
    pub fn new(
        coreutils_wasm: &[u8],
        root: &Path,
        mounts: &[Mount],
        command_timeout: Duration,
        options: &SandboxOptions,
    ) -> Result<Self, CodemodeError> {
        let workspace = workspace_with_mounts(root, mounts)?;
        Ok(Self {
            sandbox: shared_sandbox(coreutils_wasm, command_timeout, options)?,
            workspace,
            root: root.to_path_buf(),
        })
    }

    /// 会话根。
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 命令与 `fs.*` 共用的工作区。
    #[must_use]
    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    /// 跑一条命令。`name` 是裸命令名（`cat`）。
    pub async fn exec(
        &self,
        name: &str,
        args: &[String],
        opts: &ExecOpts,
    ) -> Result<ExecResult, String> {
        notify_progress(name, args);

        // argv = [命令名, 参数…] —— 第 0 个元素就是组件要的 `argv[0]`。
        let mut argv = Vec::with_capacity(args.len() + 1);
        argv.push(name.to_owned());
        argv.extend(args.iter().cloned());

        let timeout = opts
            .timeout_ms
            .map(|ms| Duration::from_millis(u64::from(ms)));
        let output = self
            .sandbox
            .run(
                &self.workspace,
                &argv,
                &[],
                opts.stdin.clone().unwrap_or_default(),
                timeout,
            )
            .await
            .map_err(|error| format!("{name}: {error}"))?;

        Ok(ExecResult {
            code: output.code,
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }
}

pub(crate) fn workspace_with_mounts(root: &Path, mounts: &[Mount]) -> Result<Workspace, CodemodeError> {
    let workspace =
        Workspace::local(root).map_err(|error| CodemodeError::Worker(error.to_string()))?;
    for mount in mounts {
        let guest = VfsPath::parse(&mount.guest).map_err(|error| {
            CodemodeError::Worker(format!("挂载点 `{}`: {error}", mount.guest))
        })?;
        let mode = if mount.read_only {
            MountMode::ReadOnly
        } else {
            MountMode::ReadWrite
        };
        workspace
            .mount_host(&mount.host, guest, mode)
            .map_err(|error| CodemodeError::Worker(format!("挂载 `{}`: {error}", mount.host.display())))?;
    }
    Ok(workspace)
}
