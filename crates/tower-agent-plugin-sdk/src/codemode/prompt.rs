//! codemode 解释器共用、由能力集生成的提示词。

use std::{collections::BTreeSet, fmt::Write as _};

use super::{Capability, CapabilitySurface, ScriptLanguage, ScriptPermissions};

/// 路径暴露给 codemode 脚本的访问方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptMountMode {
    /// 允许读取，拒绝写入。
    ReadOnly,
    /// 允许读取和写入。
    ReadWrite,
    /// 写入保留在内存中，不会落到宿主路径。
    OverlayMemory,
}

impl PromptMountMode {
    /// 生成提示词中使用的可读说明。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "只读",
            Self::ReadWrite => "可读写",
            Self::OverlayMemory => "内存覆盖写入",
        }
    }
}

/// codemode 脚本可见的一个 guest 路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptMount {
    /// 脚本中看到的路径。
    pub guest_path: String,
    /// 挂载的访问模式。
    pub mode: PromptMountMode,
    /// 可选的可读用途说明，例如“工作区”或“会话输出”。
    pub description: Option<String>,
}

impl PromptMount {
    /// 构造只读 guest 挂载。
    #[must_use]
    pub fn read_only(guest_path: impl Into<String>) -> Self {
        Self {
            guest_path: guest_path.into(),
            mode: PromptMountMode::ReadOnly,
            description: None,
        }
    }

    /// 构造读写 guest 挂载。
    #[must_use]
    pub fn read_write(guest_path: impl Into<String>) -> Self {
        Self {
            guest_path: guest_path.into(),
            mode: PromptMountMode::ReadWrite,
            description: None,
        }
    }

    /// 附加可读用途说明。
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }
}

/// 模型可见的资源限制。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptLimits {
    /// 一次脚本运行的总实际耗时预算。
    pub timeout_ms: u64,
    /// 沙箱内存预算，单位为字节。
    pub memory_bytes: u64,
}

impl Default for PromptLimits {
    fn default() -> Self {
        Self {
            timeout_ms: 30_000,
            memory_bytes: 128 * 1024 * 1024,
        }
    }
}

/// codemode 工具的两个模型可见提示字段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptDocument {
    /// 简短的工具描述。
    pub tool_description: String,
    /// 完整使用说明。
    pub instructions: String,
}

impl PromptDocument {
    /// 将两个字段渲染为一份便于审阅的 Markdown 文档。
    #[must_use]
    pub fn render(&self) -> String {
        format!(
            "# Tool description\n\n{}\n\n# Instructions\n\n{}",
            self.tool_description, self.instructions
        )
    }
}

/// 生成脚本提示词所需的宿主侧输入。
///
/// 由宿主（CLI / axum / 测试）填充后交给 `ScriptRuntimeCatalog::describe_prompts`，
/// 这样「模型看到的可用能力」与「运行时真正授予的能力」同源。
#[derive(Debug, Clone)]
pub struct PromptOptions {
    /// 脚本可见的挂载（宿主的实际布局）。
    pub mounts: Vec<PromptMount>,
    /// 单次运行的时间 / 内存预算。
    pub limits: PromptLimits,
    /// 本次运行授予的权限；提示词只列出这些能力。
    pub permissions: ScriptPermissions,
    /// `exec` 可用的命令名（`tower_agent_command::builtin_names()`）。
    pub commands: Vec<String>,
}

impl Default for PromptOptions {
    fn default() -> Self {
        Self {
            mounts: Vec::new(),
            limits: PromptLimits::default(),
            permissions: ScriptPermissions::default(),
            commands: Vec::new(),
        }
    }
}

impl PromptOptions {
    /// 按已授予权限筛出要写进提示词的能力。
    #[must_use]
    pub fn capabilities(&self) -> Vec<Capability> {
        Capability::ALL
            .into_iter()
            .filter(|capability| self.permissions.allows(*capability))
            .collect()
    }
}

/// 根据已启用能力集构建 codemode 提示词。
#[derive(Debug, Clone)]
pub struct PromptBuilder {
    language: ScriptLanguage,
    capabilities: BTreeSet<Capability>,
    mounts: Vec<PromptMount>,
    limits: PromptLimits,
    /// `exec` 可用的命令名；空表示不声明（例如该宿主没启用 `command` 能力）。
    commands: Vec<String>,
}

impl PromptBuilder {
    /// 使用显式能力集合构造构建器。
    #[must_use]
    pub fn new(
        language: ScriptLanguage,
        capabilities: impl IntoIterator<Item = Capability>,
        mounts: Vec<PromptMount>,
        limits: PromptLimits,
    ) -> Self {
        Self {
            language,
            capabilities: capabilities.into_iter().collect(),
            mounts,
            limits,
            commands: Vec::new(),
        }
    }

    /// 声明 `exec` 可用的命令名。
    ///
    /// 清单来自宿主实际分发能力（`tower_agent_command::builtin_names()`），
    /// 因此模型看到的命令名与沙箱真正能跑的命令永远一致。
    #[must_use]
    pub fn with_commands<I, S>(mut self, commands: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.commands = commands.into_iter().map(Into::into).collect();
        self
    }

    /// 使用能力面中已启用的能力构造构建器。
    #[must_use]
    pub fn from_surface(
        surface: &dyn CapabilitySurface,
        language: ScriptLanguage,
        mounts: Vec<PromptMount>,
        limits: PromptLimits,
    ) -> Self {
        Self::new(language, surface.capabilities(), mounts, limits)
    }

    /// 按稳定顺序返回已启用能力。
    #[must_use]
    pub fn capabilities(&self) -> Vec<Capability> {
        self.capabilities.iter().copied().collect()
    }

    /// 构建模型可见的工具描述和使用说明。
    #[must_use]
    pub fn build(&self) -> PromptDocument {
        PromptDocument {
            tool_description: self.tool_description(),
            instructions: self.instructions(),
        }
    }

    fn tool_description(&self) -> String {
        let language = self.language_label();
        if self.capabilities.is_empty() {
            return format!(
                "在 wasm 沙箱中执行{language}codemode 脚本。当前未授予任何能力；请直接说明无法完成任务。"
            );
        }
        let capabilities = self
            .capabilities
            .iter()
            .map(|capability| capability.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "在 wasm 沙箱中执行{language}codemode 脚本，用于组合已授权的命令、文件、宿主工具和扩展能力。\
             已授权能力：{capabilities}。只能使用提示中明确列出的接口。"
        )
    }

    fn instructions(&self) -> String {
        let mut output = String::new();
        writeln!(output, "# Codemode").expect("writing to String cannot fail");
        writeln!(output).expect("writing to String cannot fail");
        writeln!(
            output,
            "你在 wasm 沙箱中执行{}脚本。脚本通过宿主能力与外部世界交互，不能直接访问网络。",
            self.language_label()
        )
        .expect("writing to String cannot fail");
        writeln!(output).expect("writing to String cannot fail");
        writeln!(output, "## 限制").expect("writing to String cannot fail");
        writeln!(output, "- 单次执行时间上限：{} ms", self.limits.timeout_ms)
            .expect("writing to String cannot fail");
        writeln!(
            output,
            "- 沙箱内存上限：{}",
            format_bytes(self.limits.memory_bytes)
        )
        .expect("writing to String cannot fail");
        writeln!(output, "- 网络：不可用").expect("writing to String cannot fail");
        writeln!(output).expect("writing to String cannot fail");

        self.write_mounts(&mut output);
        self.write_capabilities(&mut output);
        self.write_examples(&mut output);
        output
    }

    fn write_mounts(&self, output: &mut String) {
        writeln!(output, "## 文件系统挂载").expect("writing to String cannot fail");
        if self.mounts.is_empty() {
            writeln!(output, "没有挂载目录。").expect("writing to String cannot fail");
        } else {
            if !self.capabilities.contains(&Capability::Fs) {
                writeln!(output, "当前 `fs` 权限关闭；下列挂载不可由脚本直接访问。")
                    .expect("writing to String cannot fail");
            }
            for mount in &self.mounts {
                write!(output, "- `{}`：{}", mount.guest_path, mount.mode.as_str())
                    .expect("writing to String cannot fail");
                if let Some(description) = &mount.description {
                    write!(output, "（{description}）").expect("writing to String cannot fail");
                }
                writeln!(output).expect("writing to String cannot fail");
            }
        }
        writeln!(output).expect("writing to String cannot fail");
    }

    fn write_capabilities(&self, output: &mut String) {
        writeln!(output, "## 可用能力").expect("writing to String cannot fail");
        writeln!(
            output,
            "未列出的 host function 不可调用；不要假设额外能力存在。"
        )
        .expect("writing to String cannot fail");
        if self.capabilities.is_empty() {
            writeln!(output, "\n无。").expect("writing to String cannot fail");
            return;
        }
        for capability in &self.capabilities {
            writeln!(output).expect("writing to String cannot fail");
            match capability {
                Capability::Exec => {
                    writeln!(output, "### exec").expect("writing to String cannot fail");
                    writeln!(
                        output,
                        "- `exec(name, args, opts)` 运行宿主的命令集（`tower-agent-command`，只经 `Workspace` 访问文件）；返回 `code`、`stdout`、`stderr`。"
                    )
                    .expect("writing to String cannot fail");
                    if !self.commands.is_empty() {
                        let quoted = self
                            .commands
                            .iter()
                            .map(|name| format!("`{name}`"))
                            .collect::<Vec<_>>()
                            .join(" ");
                        writeln!(output, "- 可用命令（{}）：{quoted}", self.commands.len())
                            .expect("writing to String cannot fail");
                    }
                }
                Capability::Vfs => {
                    writeln!(output, "### vfs").expect("writing to String cannot fail");
                    writeln!(
                        output,
                        "- `vfs.read/stat/read_dir` 访问工作区；`vfs.open_read/open_write` 提供分块流式读写；`vfs.temp_root` 提供自动清理的临时目录；`vfs.config_root/data_root/cache_root` 返回持久配置、持久数据与可重建缓存目录；`vfs.cache_get/put/remove/contains` 按 key 访问可被淘汰的缓存。"
                    )
                    .expect("writing to String cannot fail");
                }
                Capability::Fs => {
                    writeln!(output, "### fs").expect("writing to String cannot fail");
                    writeln!(
                        output,
                        "- 文件操作只能访问上表挂载；写入范围由挂载模式决定。"
                    )
                    .expect("writing to String cannot fail");
                }
                Capability::Tools => {
                    writeln!(output, "### tools").expect("writing to String cannot fail");
                    writeln!(
                        output,
                        "- `tool_call(name, args)` 调用宿主工具；`tool_list()` 列出可用工具及其元数据。"
                    )
                    .expect("writing to String cannot fail");
                }
                Capability::RegisterTools => {
                    writeln!(output, "### register_tools").expect("writing to String cannot fail");
                    writeln!(
                        output,
                        "- `tool_register(...)` 注册脚本工具；`tool_unregister(name)` 只注销脚本自己注册的工具。"
                    )
                    .expect("writing to String cannot fail");
                }
                Capability::Hooks => {
                    writeln!(output, "### hooks").expect("writing to String cannot fail");
                    writeln!(
                        output,
                        "- `on(\"tool_call\", handler)` 和 `on(\"tool_result\", handler)` 可观察或调整工具调用。"
                    )
                    .expect("writing to String cannot fail");
                }
                Capability::SlashCommands => {
                    writeln!(output, "### slash_commands").expect("writing to String cannot fail");
                    writeln!(output, "- `register_command(name, handler)` 注册斜杠命令。")
                        .expect("writing to String cannot fail");
                }
                Capability::Ui => {
                    writeln!(output, "### ui").expect("writing to String cannot fail");
                    writeln!(
                        output,
                        "- `ui_status`、`ui_panel`、`ui_clear`、`ui_tool_render` 贡献前端无关的 UI。"
                    )
                    .expect("writing to String cannot fail");
                }
                Capability::State => {
                    writeln!(output, "### state").expect("writing to String cannot fail");
                    writeln!(
                        output,
                        "- `state_get(key)` / `state_set(key, value)` 读写脚本私有状态；`log(level, message)` 写日志。"
                    )
                    .expect("writing to String cannot fail");
                }
            }
        }
    }

    fn write_examples(&self, output: &mut String) {
        writeln!(output).expect("writing to String cannot fail");
        writeln!(output, "## 语法示例").expect("writing to String cannot fail");
        for capability in &self.capabilities {
            writeln!(output).expect("writing to String cannot fail");
            writeln!(output, "### {capability}").expect("writing to String cannot fail");
            match (self.language, capability) {
                (ScriptLanguage::JavaScript, Capability::Exec) => {
                    writeln!(
                        output,
                        "```js\nconst result = await exec(\"wc\", [\"-l\", \"/work/input.txt\"]);\nreturn result.stdout;\n```"
                    )
                    .expect("writing to String cannot fail");
                }
                (ScriptLanguage::Monty, Capability::Exec) => {
                    writeln!(
                        output,
                        "```python\nresult = exec(\"wc\", [\"-l\", \"/work/input.txt\"])\nreturn result[\"stdout\"]\n```"
                    )
                    .expect("writing to String cannot fail");
                }
                (ScriptLanguage::JavaScript, Capability::Fs) => {
                    writeln!(
                        output,
                        "```js\nconst text = fs.readFile(\"/work/input.txt\");\n```"
                    )
                    .expect("writing to String cannot fail");
                }
                (ScriptLanguage::Monty, Capability::Fs) => {
                    writeln!(
                        output,
                        "```python\nfrom pathlib import Path\ntext = Path(\"/work/input.txt\").read_text()\n```"
                    )
                    .expect("writing to String cannot fail");
                }
                (ScriptLanguage::JavaScript, Capability::Vfs) => {
                    writeln!(
                        output,
                        "```js\nconst handle = await vfs.open_read(\"/input.txt\");\nlet chunk;\nwhile ((chunk = await vfs.read_chunk(handle)) !== null) {{ /* ... */ }}\nawait vfs.close(handle);\n```"
                    )
                    .expect("writing to String cannot fail");
                }
                (ScriptLanguage::Monty, Capability::Vfs) => {
                    writeln!(
                        output,
                        "```python\nhandle = vfs.open_read(\"/input.txt\")\nwhile (chunk := vfs.read_chunk(handle)) is not None:\n    pass\nvfs.close(handle)\n```"
                    )
                    .expect("writing to String cannot fail");
                }
                (ScriptLanguage::JavaScript, Capability::Tools) => {
                    writeln!(
                        output,
                        "```js\nconst text = await tool_call(\"read\", {{ path: \"/work/input.txt\" }});\n```"
                    )
                    .expect("writing to String cannot fail");
                }
                (ScriptLanguage::Monty, Capability::Tools) => {
                    writeln!(
                        output,
                        "```python\ntext = tool_call(\"read\", {{\"path\": \"/work/input.txt\"}})\n```"
                    )
                    .expect("writing to String cannot fail");
                }
                (ScriptLanguage::JavaScript, Capability::RegisterTools) => {
                    writeln!(
                        output,
                        "```js\nfunction summarize(args) {{ return String(args.value); }}\ntool_register(\"summarize\", \"summarize\", \"Summarize a value\", {{ type: \"object\" }});\n```"
                    )
                    .expect("writing to String cannot fail");
                }
                (ScriptLanguage::Monty, Capability::RegisterTools) => {
                    writeln!(
                        output,
                        "```python\ndef summarize(args):\n    return str(args[\"value\"])\n\ntool_register(\"summarize\", \"summarize\", \"Summarize a value\", {{\"type\": \"object\"}})\n```"
                    )
                    .expect("writing to String cannot fail");
                }
                (_, Capability::Hooks) => {
                    writeln!(
                        output,
                        "```text\non(\"tool_call\", handler)\non(\"tool_result\", handler)\n```"
                    )
                    .expect("writing to String cannot fail");
                }
                (_, Capability::SlashCommands) => {
                    writeln!(output, "```text\nregister_command(\"name\", handler)\n```")
                        .expect("writing to String cannot fail");
                }
                (ScriptLanguage::JavaScript, Capability::Ui) => {
                    writeln!(
                        output,
                        "```js\nui_status(\"job\", \"running\", \"blue\", 1);\nui_panel(\"job\", \"Job\", [\"running\"]);\n```"
                    )
                    .expect("writing to String cannot fail");
                }
                (ScriptLanguage::Monty, Capability::Ui) => {
                    writeln!(
                        output,
                        "```python\nui_status(\"job\", \"running\", \"blue\", 1)\nui_panel(\"job\", \"Job\", [\"running\"])\n```"
                    )
                    .expect("writing to String cannot fail");
                }
                (ScriptLanguage::JavaScript, Capability::State) => {
                    writeln!(
                        output,
                        "```js\nawait state_set(\"last\", {{ value: 1 }});\nconst state = await state_get(\"last\");\nlog(\"info\", \"updated state\");\nreturn state;\n```"
                    )
                    .expect("writing to String cannot fail");
                }
                (ScriptLanguage::Monty, Capability::State) => {
                    writeln!(
                        output,
                        "```python\nstate_set(\"last\", {{\"value\": 1}})\nstate = state_get(\"last\")\nlog(\"info\", \"updated state\")\nreturn state\n```"
                    )
                    .expect("writing to String cannot fail");
                }
            }
        }
    }

    fn language_label(&self) -> &'static str {
        match self.language {
            ScriptLanguage::Monty => "Python（monty 子集）",
            ScriptLanguage::JavaScript => "JavaScript（rquickjs）",
        }
    }
}

fn format_bytes(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    if bytes.is_multiple_of(MIB) {
        format!("{} MiB", bytes / MIB)
    } else {
        format!("{bytes} bytes")
    }
}
