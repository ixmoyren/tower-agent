//! 工具宿主层：把 `tower-agent-command` 注册成沙箱的宿主能力。
//!
//! 分工（只有**一份实现**）：
//!
//! - [`tower_agent_command`] 是唯一的工具实现来源：它同时在 VFS 之上提供
//!   「agent 工具面」（`read`/`edit`/`write`/`grep`/`find`/`ls`）和「命令面」
//!   （`cat`/`ls`/`grep`/`cp`/…）；
//! - 本模块只做**注册与分发**，不实现任何命令语义：把 guest 的
//!   `exec(name, args, opts)` 翻成一次 [`Toolbox::exec`]；
//! - 命令跑在宿主进程内、只经 `Workspace` 访问文件，所以挂载、只读、配额、
//!   审计、路径锁对所有命令 + 所有工具一致生效。
//!
//! [`SandboxOptions`]: crate::wasm::SandboxOptions

use tower_agent_vfs::Workspace;

pub use tower_agent_command::{
    Command, CommandContext, CommandOutput, Registry, ToolError, Toolbox,
};

/// 宿主分发的命令名（= `tower-agent-command` 的注册表）。
///
/// 沙箱把它当成 guest 可见的 `utils` 列表，所以**它就是实际能力**，没有第二份表。
#[must_use]
pub fn builtin_names() -> Vec<&'static str> {
    tower_agent_command::builtin_names().to_vec()
}

/// 沙箱侧的工具宿主：一个注册表 + 一个工作区。
#[derive(Debug, Clone)]
pub struct ToolHost {
    toolbox: Toolbox,
}

impl ToolHost {
    /// 用工作区构造（全部内建命令）。
    #[must_use]
    pub fn new(workspace: Workspace) -> Self {
        Self {
            toolbox: Toolbox::new(workspace),
        }
    }

    /// 用现成的 [`Toolbox`] 构造（自定义注册表 / 超时 / 输出上限）。
    #[must_use]
    pub fn with_toolbox(toolbox: Toolbox) -> Self {
        Self { toolbox }
    }

    /// 底层工具箱。
    #[must_use]
    pub fn toolbox(&self) -> &Toolbox {
        &self.toolbox
    }

    /// 拆出工具箱。
    #[must_use]
    pub fn into_toolbox(self) -> Toolbox {
        self.toolbox
    }

    /// 可用命令名。
    #[must_use]
    pub fn names(&self) -> Vec<&'static str> {
        self.toolbox.names()
    }

    /// 跑一条命令。
    ///
    /// # Errors
    ///
    /// 宿主层面失败（空命令名、超时、`cwd` 无法解析）返回 `Err`；
    /// 命令自身失败走 [`CommandOutput::code`]。
    pub async fn exec(
        &self,
        name: &str,
        args: &[String],
        stdin: &[u8],
        cwd: Option<&str>,
        timeout: Option<std::time::Duration>,
    ) -> Result<CommandOutput, ToolError> {
        self.toolbox
            .exec_with_timeout(name, args, stdin, cwd, timeout)
            .await
    }
}

impl From<Workspace> for ToolHost {
    fn from(workspace: Workspace) -> Self {
        Self::new(workspace)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_agent_vfs::VfsPath;

    #[tokio::test]
    async fn host_dispatches_to_the_registry() {
        let dir = tempfile::tempdir().expect("temp dir");
        let workspace = Workspace::local(dir.path()).expect("workspace");
        workspace
            .write(&VfsPath::parse("/a.txt").unwrap(), b"hi\n")
            .await
            .expect("write");
        let host = ToolHost::new(workspace);
        assert!(host.names().contains(&"cat"));
        let output = host
            .exec("cat", &["/a.txt".to_owned()], b"", None, None)
            .await
            .expect("exec");
        assert_eq!(output.code, 0);
        assert_eq!(output.stdout, b"hi\n");
    }

    #[tokio::test]
    async fn unknown_command_is_127() {
        let dir = tempfile::tempdir().expect("temp dir");
        let workspace = Workspace::local(dir.path()).expect("workspace");
        let host = ToolHost::new(workspace);
        let output = host.exec("nope", &[], b"", None, None).await.expect("exec");
        assert_eq!(output.code, 127);
        assert!(String::from_utf8_lossy(&output.stderr).contains("command not found"));
    }

    #[test]
    fn command_names_are_the_registry_and_nothing_else() {
        // 只有一份实现：guest 看到的命令名必须就是注册表本身。
        let dir = tempfile::tempdir().expect("temp dir");
        let workspace = Workspace::local(dir.path()).expect("workspace");
        let host = ToolHost::new(workspace);
        assert_eq!(host.names(), tower_agent_command::coreutils().names());
    }
}
