//! 工具宿主层：把 `tower-agent-command` 的命令注册表挂到沙箱的宿主侧。
//!
//! 这是「VFS 提供受控资源 + 可审查工具，沙箱提供运行环境」的接缝：
//!
//! - 命令实现只依赖 `tower-agent-vfs`（见 `tower-agent-command`），因此挂载、只读、
//!   配额、审计、路径锁在每条命令上都自动生效；
//! - 沙箱在这里把它包成宿主侧的一个能力（[`ToolHost`]），随 [`SandboxOptions`] 注入
//!   `Store`，解释器插件的 WIT 宿主函数只需把自己的协议翻译成 [`ToolHost::exec`]；
//! - 因此 guest 里**不再需要另一份命令组件**：命令跑在宿主进程内，不 spawn、不投影路径。
//!
//! [`SandboxOptions`]: crate::wasm::SandboxOptions

use tower_agent_vfs::Workspace;

pub use tower_agent_command::{
    Command, CommandContext, CommandOutput, Registry, ToolError, Toolbox, builtin_names, coreutils,
};

/// 沙箱侧的工具宿主：`Toolbox` + 面向 guest 协议的薄封装。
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

    /// 可用命令名（guest 的 `utils` 列表）。
    #[must_use]
    pub fn names(&self) -> Vec<&'static str> {
        self.toolbox.names()
    }

    /// 跑一条命令：`(name, args, stdin, cwd)` → `(code, stdout, stderr)`。
    ///
    /// # Errors
    ///
    /// 只有宿主层面的失败（空命令名、超时、`cwd` 无法解析）返回 `Err`；
    /// 命令自身失败走 [`CommandOutput::code`]。
    pub async fn exec(
        &self,
        name: &str,
        args: &[String],
        stdin: &[u8],
        cwd: Option<&str>,
    ) -> Result<CommandOutput, ToolError> {
        self.toolbox.exec(name, args, stdin, cwd).await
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

    #[tokio::test]
    async fn host_dispatches_to_the_registry() {
        let dir = tempfile::tempdir().expect("temp dir");
        let workspace = Workspace::local(dir.path()).expect("workspace");
        workspace
            .write(&tower_agent_vfs::VfsPath::parse("/a.txt").unwrap(), b"hi\n")
            .await
            .expect("write");
        let host = ToolHost::new(workspace);
        assert!(host.names().contains(&"cat"));
        let output = host
            .exec("cat", &["/a.txt".to_owned()], b"", None)
            .await
            .expect("exec");
        assert_eq!(output.code, 0);
        assert_eq!(output.stdout, b"hi\n");
    }
}
