//! 命令层：把 guest 的 `exec(name, args, opts)` 落到**宿主侧的工具注册表**上。
//!
//! 命令由 [`tower_agent_sandbox::tools::ToolHost`] 分发（内部是 `tower-agent-command`
//! 的实现，全部走 `Workspace`），因此：
//!
//! - 不再有 guest 侧的 coreutils 组件，也就没有「编译 7.4 MB 组件 + 每次新建 `Store`」；
//! - 挂载、只读、配额、审计、路径锁在**每条命令**上都自动生效（都在 `Workspace` 里）；
//! - 命令的 stdout/stderr 是宿主内存里的字节，不再经过 WASI 管道；
//! - 会话根就是 `Workspace` 的根，guest 的 `/` ↔ 工作区 `/`；`cwd` 直接是虚拟路径。

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use tower_agent_plugin_sdk::vfs::{MountMode, VfsPath, Workspace};
use tower_agent_sandbox::tools::{ToolHost, Toolbox};

use crate::{
    CodemodeError, Mount,
    component::tower_agent::rquickjs::host::{ExecOpts, ExecResult},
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

/// 命令层的后端：一个会话工作区 + 工具宿主。
///
/// 无状态（除工作区外），可以跨脚本共享；默认超时由 [`Toolbox`] 持有，`exec` 的
/// `timeoutMs` 会覆盖它。
pub struct ExecService {
    tools: ToolHost,
    workspace: Workspace,
    root: PathBuf,
    command_timeout: Duration,
}

impl ExecService {
    /// 用会话根与挂载表构造。`root` 映射成工作区根（也就是 guest 的 `/`）。
    pub fn new(
        root: &Path,
        mounts: &[Mount],
        command_timeout: Duration,
    ) -> Result<Self, CodemodeError> {
        let workspace = workspace_with_mounts(root, mounts)?;
        let toolbox = Toolbox::new(workspace.clone()).with_timeout(Some(command_timeout));
        Ok(Self {
            tools: ToolHost::with_toolbox(toolbox),
            workspace,
            root: root.to_path_buf(),
            command_timeout,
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

    /// 工具宿主（沙箱侧持有同一份能力）。
    #[must_use]
    pub fn tools(&self) -> &ToolHost {
        &self.tools
    }

    /// 单条命令的默认超时。
    #[must_use]
    pub fn command_timeout(&self) -> Duration {
        self.command_timeout
    }

    /// 可用命令名。
    #[must_use]
    pub fn commands(&self) -> Vec<&'static str> {
        self.tools.names()
    }

    /// 跑一条命令。`name` 是裸命令名（`cat`）。
    pub async fn exec(
        &self,
        name: &str,
        args: &[String],
        opts: &ExecOpts,
    ) -> Result<ExecResult, String> {
        notify_progress(name, args);

        let stdin = opts.stdin.clone().unwrap_or_default();
        let timeout = opts
            .timeout_ms
            .map(|ms| Duration::from_millis(u64::from(ms)));
        let output = self
            .tools
            .exec(name, args, &stdin, opts.cwd.as_deref(), timeout)
            .await
            .map_err(|error| format!("{name}: {error}"))?;

        Ok(ExecResult {
            code: output.code,
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }
}

/// 会话根 + 挂载表 → `Workspace`。
pub fn workspace_with_mounts(root: &Path, mounts: &[Mount]) -> Result<Workspace, CodemodeError> {
    let workspace =
        Workspace::local(root).map_err(|error| CodemodeError::Worker(error.to_string()))?;
    for mount in mounts {
        let guest = VfsPath::parse(&mount.guest)
            .map_err(|error| CodemodeError::Worker(format!("挂载点 `{}`: {error}", mount.guest)))?;
        let mode = if mount.read_only {
            MountMode::ReadOnly
        } else {
            MountMode::ReadWrite
        };
        workspace
            .mount_host(&mount.host, guest, mode)
            .map_err(|error| {
                CodemodeError::Worker(format!("挂载 `{}`: {error}", mount.host.display()))
            })?;
    }
    Ok(workspace)
}
