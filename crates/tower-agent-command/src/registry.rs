//! 命令契约、注册表与工具箱。

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use async_trait::async_trait;
use tower_agent_vfs::{VfsError, VfsPath, Workspace};

use crate::{
    DEFAULT_MAX_OUTPUT, DEFAULT_TIMEOUT, ToolError,
    util::{display_path, errno_text},
};

/// 一次命令执行的结果（等价于 `(exit code, stdout, stderr)`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandOutput {
    /// 退出码：`0` 成功，非零失败。
    pub code: i32,
    /// 标准输出（字节）。
    pub stdout: Vec<u8>,
    /// 标准错误（字节）。
    pub stderr: Vec<u8>,
}

impl CommandOutput {
    /// 成功，带 stdout。
    #[must_use]
    pub fn success(stdout: impl Into<Vec<u8>>) -> Self {
        Self {
            code: 0,
            stdout: stdout.into(),
            stderr: Vec::new(),
        }
    }

    /// 空成功。
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// 失败：`code` + stderr 文本。
    #[must_use]
    pub fn failure(code: i32, stderr: impl Into<String>) -> Self {
        Self {
            code,
            stdout: Vec::new(),
            stderr: stderr.into().into_bytes(),
        }
    }

    /// `name: path: strerror` 形式的失败。
    #[must_use]
    pub fn path_error(command: &str, path: &VfsPath, error: &VfsError) -> Self {
        Self::failure(1, format!("{command}: {path}: {}\n", errno_text(error)))
    }

    /// `name: message` 形式的用法错误（退出码 2，与 GNU coreutils 一致）。
    #[must_use]
    pub fn usage(command: &str, message: impl AsRef<str>) -> Self {
        Self::failure(2, format!("{command}: {}\n", message.as_ref()))
    }

    /// 是否成功。
    #[must_use]
    pub fn is_success(&self) -> bool {
        self.code == 0
    }
}

/// 一次命令执行的上下文：工作区、工作目录、stdin 与输出上限。
#[derive(Debug, Clone)]
pub struct CommandContext {
    /// 资源入口（挂载表、只读、配额、审计都在这一层）。
    pub workspace: Workspace,
    /// 工作目录（虚拟路径）。
    pub cwd: VfsPath,
    /// 标准输入。
    pub stdin: Vec<u8>,
    /// stdout / stderr 各自的字节上限。
    pub max_output: usize,
}

impl CommandContext {
    /// 构造一个上下文。
    #[must_use]
    pub fn new(workspace: Workspace, cwd: VfsPath, stdin: Vec<u8>) -> Self {
        Self {
            workspace,
            cwd,
            stdin,
            max_output: DEFAULT_MAX_OUTPUT,
        }
    }

    /// 把命令参数解析成虚拟路径（绝对路径直接解析，相对路径按 `cwd` 拼接）。
    ///
    /// # Errors
    ///
    /// 路径非法（含越根 `..`、NUL、Windows 保留名）时返回 [`VfsError::InvalidPath`]。
    pub fn resolve(&self, arg: &str) -> Result<VfsPath, VfsError> {
        if arg.starts_with('/') {
            VfsPath::parse(arg)
        } else {
            self.cwd.join(arg)
        }
    }

    /// 读一个文件参数；`None` 表示读 stdin。
    ///
    /// # Errors
    ///
    /// 路径非法或读取失败时返回可直接回给 guest 的 [`CommandOutput`]。
    pub async fn read_arg(
        &self,
        command: &str,
        arg: Option<&str>,
    ) -> Result<Vec<u8>, CommandOutput> {
        let Some(arg) = arg else {
            return Ok(self.stdin.clone());
        };
        if arg == "-" {
            return Ok(self.stdin.clone());
        }
        let path = self
            .resolve(arg)
            .map_err(|error| CommandOutput::failure(1, format!("{command}: {arg}: {error}\n")))?;
        self.workspace
            .read(&path)
            .await
            .map_err(|error| CommandOutput::path_error(command, &path, &error))
    }

    /// 展示用路径（相对 `cwd`）。
    #[must_use]
    pub fn display(&self, path: &VfsPath) -> String {
        display_path(&self.cwd, path)
    }
}

/// 一个命令：`name` 用于分发，`run` 负责语义。
#[async_trait]
pub trait Command: Send + Sync + 'static {
    /// 命令名（`argv[0]`）。
    fn name(&self) -> &'static str;

    /// 一行用法（`--help` / 未知参数时回显）。
    fn usage(&self) -> &'static str {
        ""
    }

    /// 执行。
    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput;
}

/// 命令名 → 实现的注册表。
#[derive(Default)]
pub struct Registry {
    commands: BTreeMap<&'static str, Arc<dyn Command>>,
}

impl std::fmt::Debug for Registry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Registry")
            .field("commands", &self.commands.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl Registry {
    /// 空注册表。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册（或覆盖）一个命令。
    #[must_use]
    pub fn register(mut self, command: impl Command) -> Self {
        self.commands.insert(command.name(), Arc::new(command));
        self
    }

    /// 注册（或覆盖）一个已经共享的命令实例。
    #[must_use]
    pub fn register_shared(mut self, command: Arc<dyn Command>) -> Self {
        self.commands.insert(command.name(), command);
        self
    }

    /// 按名字取共享的命令实例（组装子集注册表用）。
    #[must_use]
    pub fn shared(&self, name: &str) -> Option<Arc<dyn Command>> {
        self.commands.get(name).map(Arc::clone)
    }

    /// 命令是否已注册。
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.commands.contains_key(name)
    }

    /// 已注册的命令名（字典序）。
    #[must_use]
    pub fn names(&self) -> Vec<&'static str> {
        self.commands.keys().copied().collect()
    }

    /// 命令的用法字符串。
    #[must_use]
    pub fn usage(&self, name: &str) -> Option<&'static str> {
        self.commands.get(name).map(|command| command.usage())
    }

    /// 分发一次调用。未知命令返回退出码 `127`（shell 约定）。
    pub async fn run(&self, ctx: &CommandContext, name: &str, args: &[String]) -> CommandOutput {
        match self.commands.get(name) {
            Some(command) => command.run(ctx, args).await,
            None => CommandOutput::failure(127, format!("{name}: command not found\n")),
        }
    }
}

/// 工具箱：注册表 + 一个工作区 + 资源上限。
///
/// 沙箱（`tower-agent-sandbox`）把这个类型当作 `exec` 宿主函数的实现：
/// guest 传来的 `(name, args, stdin, cwd, timeout)` 直接落成一次
/// [`Toolbox::exec`]。
#[derive(Debug, Clone)]
pub struct Toolbox {
    workspace: Workspace,
    registry: Arc<Registry>,
    cwd: VfsPath,
    max_output: usize,
    timeout: Option<Duration>,
}

impl Toolbox {
    /// 用默认（全部内建命令）注册表构造。
    #[must_use]
    pub fn new(workspace: Workspace) -> Self {
        Self {
            workspace,
            registry: Arc::new(crate::coreutils()),
            cwd: VfsPath::root(),
            max_output: DEFAULT_MAX_OUTPUT,
            timeout: Some(DEFAULT_TIMEOUT),
        }
    }

    /// 换一份注册表（例如只给某个插件暴露子集）。
    #[must_use]
    pub fn with_registry(workspace: Workspace, registry: Arc<Registry>) -> Self {
        Self {
            workspace,
            registry,
            cwd: VfsPath::root(),
            max_output: DEFAULT_MAX_OUTPUT,
            timeout: Some(DEFAULT_TIMEOUT),
        }
    }

    /// 默认工作目录。
    #[must_use]
    pub fn with_cwd(mut self, cwd: VfsPath) -> Self {
        self.cwd = cwd;
        self
    }

    /// 输出上限（stdout / stderr 各自）。
    #[must_use]
    pub fn with_max_output(mut self, max_output: usize) -> Self {
        self.max_output = max_output;
        self
    }

    /// 单次调用超时；`None` = 不限。
    #[must_use]
    pub fn with_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.timeout = timeout;
        self
    }

    /// 工作区。
    #[must_use]
    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    /// 注册表。
    #[must_use]
    pub fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }

    /// 默认工作目录。
    #[must_use]
    pub fn cwd(&self) -> &VfsPath {
        &self.cwd
    }

    /// 输出上限。
    #[must_use]
    pub fn max_output(&self) -> usize {
        self.max_output
    }

    /// 单次调用超时。
    #[must_use]
    pub fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    /// 可用命令名。
    #[must_use]
    pub fn names(&self) -> Vec<&'static str> {
        self.registry.names()
    }

    /// 跑一条命令。
    ///
    /// # Errors
    ///
    /// - [`ToolError::EmptyCommand`]：`name` 为空；
    /// - [`ToolError::Timeout`]：超过配置的超时；
    /// - [`ToolError::Vfs`]：`cwd` 无法解析。
    ///
    /// 命令自身失败（找不到文件、用法错误）走 [`CommandOutput::code`]，不是 `Err`。
    pub async fn exec(
        &self,
        name: &str,
        args: &[String],
        stdin: &[u8],
        cwd: Option<&str>,
    ) -> Result<CommandOutput, ToolError> {
        self.exec_with_timeout(name, args, stdin, cwd, None).await
    }

    /// 跑一条命令，`timeout` 覆盖默认超时（`None` 表示用工具箱的默认值）。
    ///
    /// # Errors
    ///
    /// 同 [`Toolbox::exec`]。
    pub async fn exec_with_timeout(
        &self,
        name: &str,
        args: &[String],
        stdin: &[u8],
        cwd: Option<&str>,
        timeout: Option<Duration>,
    ) -> Result<CommandOutput, ToolError> {
        if name.trim().is_empty() {
            return Err(ToolError::EmptyCommand);
        }
        let cwd = match cwd {
            Some(value) => self.resolve_cwd(value)?,
            None => self.cwd.clone(),
        };
        let context = CommandContext {
            workspace: self.workspace.clone(),
            cwd,
            stdin: stdin.to_vec(),
            max_output: self.max_output,
        };
        let run = self.registry.run(&context, name, args);
        let output = match timeout.or(self.timeout) {
            Some(limit) => tokio::time::timeout(limit, run)
                .await
                .map_err(|_| ToolError::Timeout)?,
            None => run.await,
        };
        Ok(self.limit(output))
    }

    /// 解析 `cwd`：绝对路径直接解析，相对路径相对默认 `cwd`。
    fn resolve_cwd(&self, value: &str) -> Result<VfsPath, ToolError> {
        let resolved = if value.starts_with('/') {
            VfsPath::parse(value)
        } else {
            self.cwd.join(value)
        };
        resolved.map_err(ToolError::Vfs)
    }

    /// 截断超限输出，并留一行提示。
    fn limit(&self, mut output: CommandOutput) -> CommandOutput {
        if output.stdout.len() > self.max_output {
            output.stdout.truncate(self.max_output);
            output
                .stderr
                .extend_from_slice(b"[stdout truncated by tower-agent-command]\n");
        }
        if output.stderr.len() > self.max_output {
            output.stderr.truncate(self.max_output);
            output
                .stderr
                .extend_from_slice(b"[stderr truncated by tower-agent-command]\n");
        }
        output
    }
}
