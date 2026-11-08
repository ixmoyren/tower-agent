//! `shell` 工具：内嵌 bashkit 的 bash 兼容执行器。
//!
//! 命令在**当前进程内**由 bashkit 解释执行，文件系统通过
//! [`tower_agent_sandbox::WorkspaceFs`] 落到工作区 VFS（挂载、只读、配额、审计
//! 全部生效），不依赖宿主 bash、也不把工作区投影成宿主目录。
//!
//! - 同一个工具复用一条持久 bashkit 会话：变量 / 函数 / 别名跨命令保留；
//! - 每条命令开始前把 cwd 钉回 `/`，`cd` 只影响当前这条命令；
//! - stdout / stderr 合并进同一个累加器，展示输出按尾截断（默认 2000 行 / 50KB），
//!   截断时把完整输出落到临时文件；
//! - 超时 / 取消会作废整条会话，下一条命令重建。

use std::{
    path::Path,
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use bashkit::{Bash, ExecOptions};
use futures_util::future::BoxFuture;
use tokio::{
    sync::{Mutex, mpsc},
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use tower::Service;
use tower_agent_plugin_tools::truncate::{
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, TruncatedBy, TruncationOptions, format_size,
    truncate_tail,
};
use tower_agent_provider::Arguments;
use tower_agent_runtime::{AgentError, AgentToolResult, ToolCallRequest, ToolResultStream};
use crate::workspace_fs::WorkspaceFs;
use tower_agent_sandbox::Workspace;

/// `structuredContent.output` 的上限。
const STRUCTURED_OUTPUT_MAX_BYTES: usize = 1024 * 1024;
/// `timeout` 参数（秒）的上限。
const MAX_TIMEOUT_SECONDS: f64 = 2_147_483.647;
/// 截断时完整输出落盘用的临时文件前缀。
const TEMP_PREFIX: &str = "bashkit-shell";

/// `shell` 工具的选项。
#[derive(Debug, Clone, Default)]
pub struct ShellToolOptions {
    /// 每次执行前追加的命令前缀（例如 shell 初始化）。
    pub command_prefix: Option<String>,
}

/// 一个持久 bashkit 会话。
struct Session {
    /// 构建会话时的工作区代号；`set_workspace_root` 后失效。
    generation: u64,
    bash: Bash,
}

/// 执行 shell 命令的工具（内嵌 bashkit）。
#[derive(Clone)]
pub struct ShellTool {
    /// 当前工作目录（宿主目录，用于构造本地 Workspace）。
    cwd: Arc<RwLock<Arc<Path>>>,
    command_prefix: Option<String>,
    /// 持久会话；惰性创建，超时 / 取消 / 换根后作废。
    session: Arc<Mutex<Option<Session>>>,
    /// 工作区代号：`set_workspace_root` 递增，用于让旧会话失效。
    generation: Arc<AtomicU64>,
}

impl ShellTool {
    /// `shell` 工具名。
    pub const NAME: &'static str = "shell";

    /// 用工作目录构造一个 `shell` 工具。
    pub fn new(cwd: impl AsRef<Path>) -> Self {
        Self::with_options(cwd, ShellToolOptions::default())
    }

    /// 用工作目录与选项构造。
    pub fn with_options(cwd: impl AsRef<Path>, options: ShellToolOptions) -> Self {
        Self {
            cwd: Arc::new(RwLock::new(Arc::from(cwd.as_ref()))),
            command_prefix: options.command_prefix,
            session: Arc::new(Mutex::new(None)),
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    /// 当前工作目录。
    #[must_use]
    pub fn cwd(&self) -> Arc<Path> {
        self.cwd
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 改写工作目录（宿主切换执行根时调用）。
    pub fn set_workspace_root(&self, root: impl AsRef<Path>) {
        let next: Arc<Path> = Arc::from(root.as_ref());
        let mut slot = self
            .cwd
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if **slot != *next {
            *slot = next;
            // 只有真的换根才让旧会话失效，避免每次工具调用都丢 shell 状态。
            self.generation.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// 与实例无关的模型可见描述。
    pub(crate) fn description_text() -> String {
        format!(
            "Execute a bash-compatible shell command inside the workspace. Shell state \
            (variables, functions, aliases) persists across calls, but every command starts \
            at the workspace root (`cd` only affects the current command). Commands run in \
            bashkit's virtual shell: host executables such as cargo, git, or node are not \
            available. Returns stdout and stderr. Output is truncated to last {} lines or \
            {}KB (whichever is hit first). If truncated, full output is saved to a temp file. \
            Optionally provide a timeout in seconds.",
            DEFAULT_MAX_LINES,
            DEFAULT_MAX_BYTES / 1024
        )
    }

    /// 参数的 JSON Schema。
    pub fn parameters() -> tower_agent_provider::JsonValue {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "Shell command to execute" },
                "timeout": { "type": "number", "description": "Timeout in seconds (optional, no default timeout)" }
            },
            "required": ["command"]
        })
    }

    async fn run(
        &self,
        args: &Arguments,
        signal: Option<CancellationToken>,
        updates: mpsc::Sender<AgentToolResult>,
    ) {
        let (command, timeout) = match parse_shell_args(args) {
            Ok(parsed) => parsed,
            Err(message) => {
                let _ = updates.send(error_result(message)).await;
                return;
            }
        };
        let command = match self.command_prefix.as_deref() {
            Some(prefix) => format!("{prefix}\n{command}"),
            None => command,
        };
        // 每条命令从工作区根开始；`cd` 只影响本条命令。
        let script = format!("cd /\n{command}");

        let cwd = self.cwd();
        let workspace = match Workspace::local(&cwd) {
            Ok(workspace) => workspace,
            Err(error) => {
                let _ = updates
                    .send(error_result(format!(
                        "Working directory does not exist: {}\nCannot execute shell commands: {error}",
                        cwd.display()
                    )))
                    .await;
                return;
            }
        };

        let _ = updates
            .send(AgentToolResult {
                content: Vec::new(),
                ..AgentToolResult::default()
            })
            .await;

        let generation = self.generation.load(Ordering::SeqCst);
        let mut session = self.session.lock().await;
        if session
            .as_ref()
            .is_none_or(|session| session.generation != generation)
        {
            let bash = Bash::builder()
                .cwd("/")
                .fs(Arc::new(WorkspaceFs::new(workspace)))
                .build();
            *session = Some(Session { generation, bash });
        }
        let bash = &mut session.as_mut().expect("session ensured").bash;

        let mut options = ExecOptions::new();
        if let Some(seconds) = timeout {
            options = options.timeout(Duration::from_secs_f64(seconds));
        }

        let started = Instant::now();
        let deadline = timeout.map(|seconds| started + Duration::from_secs_f64(seconds));
        let mut accumulator = OutputAccumulator::new(TEMP_PREFIX);
        let mut terminated: Option<String> = None;
        let mut exit_code = 0;

        let outcome = tokio::select! {
            result = bash.exec_with_options(&script, options) => Some(result),
            () = sleep_until(deadline) => {
                terminated = Some(format!(
                    "Command timed out after {} seconds",
                    timeout.unwrap_or_default()
                ));
                None
            }
            () = wait_for_cancel(&signal) => {
                terminated = Some("Command aborted".into());
                None
            }
        };

        match outcome {
            Some(Ok(result)) => {
                accumulator.append(result.stdout.to_string().as_bytes());
                accumulator.append(result.stderr.to_string().as_bytes());
                exit_code = result.exit_code;
            }
            Some(Err(error)) => {
                terminated = Some(format!("Shell execution failed: {error}"));
            }
            None => {
                // 超时 / 取消：bash 可能停在命令中间，整条会话作废。
                *session = None;
            }
        }
        drop(session);
        accumulator.finish();
        let snapshot = accumulator.snapshot();
        let (mut text, details) = format_output(&snapshot, &mut accumulator);

        if let Some(message) = terminated {
            let _ = updates
                .send(error_result(append_status(&text, &message)))
                .await;
            return;
        }

        let wall_time = started.elapsed();
        let structured = structured_content(&snapshot, &mut accumulator, exit_code, wall_time);
        if exit_code == 0 {
            let mut result = text_result(text);
            result.details = details;
            result.structured_content = Some(structured);
            let _ = updates.send(result).await;
        } else {
            text = append_status(&text, &format!("Command exited with code {exit_code}"));
            let mut result = error_result(text);
            result.details = details;
            result.structured_content = Some(structured);
            let _ = updates.send(result).await;
        }
    }
}

impl Service<ToolCallRequest> for ShellTool {
    type Response = ToolResultStream;
    type Error = AgentError;
    type Future = BoxFuture<'static, Result<ToolResultStream, AgentError>>;

    fn poll_ready(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: ToolCallRequest) -> Self::Future {
        let tool = self.clone();
        let args = request.tool_call.arguments.clone();
        let signal = request.signal.clone();
        Box::pin(async move {
            let (tx, rx) = mpsc::channel(16);
            tokio::spawn(async move {
                tool.run(&args, signal, tx).await;
            });
            let stream = futures_util::stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            });
            Ok(ToolResultStream::new(stream))
        })
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

async fn wait_for_cancel(signal: &Option<CancellationToken>) {
    match signal {
        Some(signal) => signal.cancelled().await,
        None => std::future::pending().await,
    }
}

fn parse_shell_args(args: &Arguments) -> Result<(String, Option<f64>), String> {
    let command = args.arg_str("command")?;
    let timeout = args.opt_f64("timeout")?;
    if let Some(timeout) = timeout {
        if !timeout.is_finite() || timeout <= 0.0 {
            return Err("Invalid timeout: must be a finite number of seconds".into());
        }
        if timeout > MAX_TIMEOUT_SECONDS {
            return Err(format!(
                "Invalid timeout: maximum is {MAX_TIMEOUT_SECONDS} seconds"
            ));
        }
    }
    Ok((command, timeout))
}

fn format_output(
    snapshot: &Snapshot,
    accumulator: &mut OutputAccumulator,
) -> (String, Option<tower_agent_provider::JsonValue>) {
    let mut text = if snapshot.content.is_empty() {
        "(no output)".to_string()
    } else {
        snapshot.content.clone()
    };
    if !snapshot.truncated {
        return (text, None);
    }

    let start_line = snapshot.total_lines - snapshot.output_lines + 1;
    let end_line = snapshot.total_lines;
    let path = snapshot.full_output_path.clone().unwrap_or_default();
    if snapshot.last_line_partial {
        let last_line_size = format_size(accumulator.current_line_bytes());
        text.push_str(&format!(
            "\n\n[Showing last {} of line {end_line} (line is {last_line_size}). Full output: {path}]",
            format_size(snapshot.output_bytes)
        ));
    } else if snapshot.truncated_by_lines {
        text.push_str(&format!(
            "\n\n[Showing lines {start_line}-{end_line} of {}. Full output: {path}]",
            snapshot.total_lines
        ));
    } else {
        text.push_str(&format!(
            "\n\n[Showing lines {start_line}-{end_line} of {} ({} limit). Full output: {path}]",
            snapshot.total_lines,
            format_size(DEFAULT_MAX_BYTES)
        ));
    }
    (
        text,
        Some(serde_json::json!({
            "truncation": truncation_json(snapshot),
            "fullOutputPath": snapshot.full_output_path,
        })),
    )
}

fn structured_content(
    snapshot: &Snapshot,
    accumulator: &mut OutputAccumulator,
    exit_code: i32,
    wall_time: Duration,
) -> tower_agent_provider::JsonValue {
    let full = accumulator.read_full_output(STRUCTURED_OUTPUT_MAX_BYTES);
    serde_json::json!({
        "output": full.content,
        "truncated": full.truncated,
        "full_output_path": if full.truncated { snapshot.full_output_path.clone() } else { None },
        "exit_code": exit_code,
        "wall_time_seconds": (wall_time.as_millis() as f64 / 100.0).round() / 10.0,
    })
}

fn truncation_json(snapshot: &Snapshot) -> tower_agent_provider::JsonValue {
    serde_json::json!({
        "truncated": snapshot.truncated,
        "truncatedBy": if snapshot.truncated_by_lines { "lines" } else { "bytes" },
        "totalLines": snapshot.total_lines,
        "totalBytes": snapshot.total_bytes,
        "outputLines": snapshot.output_lines,
        "outputBytes": snapshot.output_bytes,
        "lastLinePartial": snapshot.last_line_partial,
        "maxLines": DEFAULT_MAX_LINES,
        "maxBytes": DEFAULT_MAX_BYTES,
    })
}

fn append_status(text: &str, status: &str) -> String {
    if text.is_empty() {
        status.to_string()
    } else {
        format!("{text}\n\n{status}")
    }
}

/// 输出快照（pi `OutputSnapshot`）。
struct Snapshot {
    content: String,
    truncated: bool,
    truncated_by_lines: bool,
    total_lines: usize,
    total_bytes: usize,
    output_lines: usize,
    output_bytes: usize,
    last_line_partial: bool,
    full_output_path: Option<String>,
}

/// 流式输出累加器（pi `OutputAccumulator` 的简化版）。
///
/// 只保留有界的解码尾部用于展示；一旦超过阈值就把完整输出写入临时文件，
/// 不再在内存里累积原始字节。
struct OutputAccumulator {
    prefix: String,
    pending: Vec<u8>,
    tail: String,
    tail_starts_at_line_boundary: bool,
    raw: Vec<u8>,
    spill: Option<tempfile::NamedTempFile>,
    total_raw_bytes: usize,
    total_decoded_bytes: usize,
    completed_lines: usize,
    current_line_bytes: usize,
    has_open_line: bool,
    total_lines: usize,
    finished: bool,
}

impl OutputAccumulator {
    fn new(prefix: &str) -> Self {
        Self {
            prefix: prefix.to_string(),
            pending: Vec::new(),
            tail: String::new(),
            tail_starts_at_line_boundary: true,
            raw: Vec::new(),
            spill: None,
            total_raw_bytes: 0,
            total_decoded_bytes: 0,
            completed_lines: 0,
            current_line_bytes: 0,
            has_open_line: false,
            total_lines: 0,
            finished: false,
        }
    }

    fn append(&mut self, data: &[u8]) {
        if data.is_empty() || self.finished {
            return;
        }
        self.total_raw_bytes += data.len();
        let mut decoded = String::new();
        decode_stream(&mut self.pending, data, &mut decoded);
        self.push_text(&decoded);

        if self.spill.is_some() || self.should_use_temp_file() {
            self.ensure_spill();
            if let Some(spill) = self.spill.as_mut() {
                use std::io::Write as _;
                let _ = spill.write_all(data);
            }
        } else {
            self.raw.extend_from_slice(data);
        }
    }

    fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        let pending = std::mem::take(&mut self.pending);
        let decoded = String::from_utf8_lossy(&pending).into_owned();
        self.push_text(&decoded);
    }

    fn snapshot(&mut self) -> Snapshot {
        let snapshot_text = self.snapshot_text();
        let truncation = truncate_tail(
            &snapshot_text,
            TruncationOptions {
                max_lines: Some(DEFAULT_MAX_LINES),
                max_bytes: Some(DEFAULT_MAX_BYTES),
            },
        );
        let truncated =
            self.total_lines > DEFAULT_MAX_LINES || self.total_decoded_bytes > DEFAULT_MAX_BYTES;
        if truncated {
            self.ensure_spill();
        }
        let truncated_by_lines = match truncation.truncated_by {
            Some(TruncatedBy::Lines) => true,
            Some(TruncatedBy::Bytes) => false,
            None => self.total_decoded_bytes <= DEFAULT_MAX_BYTES,
        };
        Snapshot {
            content: truncation.content,
            truncated,
            truncated_by_lines,
            total_lines: self.total_lines,
            total_bytes: self.total_decoded_bytes,
            output_lines: truncation.output_lines,
            output_bytes: truncation.output_bytes,
            last_line_partial: truncation.last_line_partial,
            full_output_path: self
                .spill
                .as_ref()
                .map(|file| file.path().to_string_lossy().into_owned()),
        }
    }

    fn read_full_output(&mut self, max_bytes: usize) -> FullOutput {
        let Some(spill) = self.spill.as_ref() else {
            return FullOutput {
                content: String::from_utf8_lossy(&self.raw).into_owned(),
                truncated: false,
            };
        };
        let bytes = std::fs::read(spill.path()).unwrap_or_default();
        if bytes.len() <= max_bytes {
            return FullOutput {
                content: String::from_utf8_lossy(&bytes).into_owned(),
                truncated: false,
            };
        }
        let head_bytes = max_bytes / 2;
        let tail_bytes = max_bytes - head_bytes;
        let head = String::from_utf8_lossy(&bytes[..head_bytes]).into_owned();
        let mut tail_start = bytes.len() - tail_bytes;
        while tail_start < bytes.len() && !is_char_boundary_byte(bytes[tail_start]) {
            tail_start += 1;
        }
        let tail = String::from_utf8_lossy(&bytes[tail_start..]).into_owned();
        let omitted = bytes.len() - head_bytes - tail_bytes;
        FullOutput {
            content: format!("{head}\n\n[... {omitted} bytes omitted ...]\n\n{tail}"),
            truncated: true,
        }
    }

    fn current_line_bytes(&self) -> usize {
        self.current_line_bytes
    }

    fn push_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.total_decoded_bytes += text.len();
        self.tail.push_str(text);
        if self.tail.len() > DEFAULT_MAX_BYTES * 4 {
            self.trim_tail();
        }

        let newlines = text.matches('\n').count();
        if newlines == 0 {
            self.current_line_bytes += text.len();
            self.has_open_line = true;
        } else {
            self.completed_lines += newlines;
            let tail = text.rsplit('\n').next().unwrap_or_default();
            self.current_line_bytes = tail.len();
            self.has_open_line = !tail.is_empty();
        }
        self.total_lines = self.completed_lines + usize::from(self.has_open_line);
    }

    fn trim_tail(&mut self) {
        let target = DEFAULT_MAX_BYTES * 2;
        if self.tail.len() <= target {
            return;
        }
        let mut start = self.tail.len() - target;
        while start < self.tail.len() && !self.tail.is_char_boundary(start) {
            start += 1;
        }
        self.tail_starts_at_line_boundary = start == 0 || self.tail.as_bytes()[start - 1] == b'\n';
        self.tail = self.tail[start..].to_string();
    }

    fn snapshot_text(&self) -> String {
        if self.tail_starts_at_line_boundary {
            return self.tail.clone();
        }
        match self.tail.find('\n') {
            Some(index) => self.tail[index + 1..].to_string(),
            None => self.tail.clone(),
        }
    }

    fn should_use_temp_file(&self) -> bool {
        self.total_raw_bytes > DEFAULT_MAX_BYTES
            || self.total_decoded_bytes > DEFAULT_MAX_BYTES
            || self.total_lines > DEFAULT_MAX_LINES
    }

    fn ensure_spill(&mut self) {
        if self.spill.is_some() {
            return;
        }
        let Ok(mut file) = tempfile::Builder::new()
            .prefix(&format!("{}-", self.prefix))
            .suffix(".log")
            .tempfile()
        else {
            return;
        };
        {
            use std::io::Write as _;
            let _ = file.write_all(&self.raw);
        }
        self.raw = Vec::new();
        self.spill = Some(file);
    }
}

struct FullOutput {
    content: String,
    truncated: bool,
}

fn is_char_boundary_byte(byte: u8) -> bool {
    (byte & 0b1100_0000) != 0b1000_0000
}

/// 增量 UTF-8 解码（pi 用 `TextDecoder` 的 streaming 模式）。
fn decode_stream(pending: &mut Vec<u8>, data: &[u8], out: &mut String) {
    pending.extend_from_slice(data);
    loop {
        match std::str::from_utf8(pending) {
            Ok(text) => {
                out.push_str(text);
                pending.clear();
                return;
            }
            Err(error) => {
                let valid = error.valid_up_to();
                if valid > 0 {
                    if let Ok(text) = std::str::from_utf8(&pending[..valid]) {
                        out.push_str(text);
                    }
                    pending.drain(..valid);
                }
                match error.error_len() {
                    Some(len) => {
                        out.push('\u{FFFD}');
                        pending.drain(..len);
                    }
                    // 尾部是被截断的多字节序列，等下一个 chunk。
                    None => return,
                }
            }
        }
    }
}

pub(crate) fn shell_output_schema() -> tower_agent_provider::JsonValue {
    serde_json::json!({
        "type": "object",
        "properties": {
            "output": { "type": "string" },
            "truncated": { "type": "boolean" },
            "full_output_path": { "type": "string" },
            "exit_code": { "type": "number" },
            "wall_time_seconds": { "type": "number" }
        }
    })
}

fn text_content(value: impl Into<String>) -> Vec<tower_agent_provider::ContentBlock> {
    vec![tower_agent_provider::ContentBlock::Text(
        tower_agent_provider::TextContent {
            text: value.into(),
            text_signature: None,
        },
    )]
}

fn text_result(value: impl Into<String>) -> AgentToolResult {
    AgentToolResult {
        content: text_content(value),
        ..AgentToolResult::default()
    }
}

fn error_result(value: impl Into<String>) -> AgentToolResult {
    AgentToolResult {
        is_error: true,
        ..text_result(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(value: tower_agent_provider::JsonValue) -> Arguments {
        match value {
            tower_agent_provider::JsonValue::Object(map) => map.into(),
            _ => panic!("expected object"),
        }
    }

    #[test]
    fn workspace_root_can_be_changed_at_runtime() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let tool = ShellTool::new(first.path());
        assert_eq!(tool.cwd().as_ref(), first.path());
        tool.set_workspace_root(second.path());
        assert_eq!(tool.cwd().as_ref(), second.path());
        // 克隆共享同一份 cwd。
        let clone = tool.clone();
        assert_eq!(clone.cwd().as_ref(), second.path());
    }

    #[test]
    fn timeout_argument_is_validated() {
        assert!(parse_shell_args(&object(serde_json::json!({ "command": "ls" }))).is_ok());
        assert!(
            parse_shell_args(&object(
                serde_json::json!({ "command": "ls", "timeout": 5 })
            ))
            .is_ok()
        );
        assert!(
            parse_shell_args(&object(
                serde_json::json!({ "command": "ls", "timeout": 0 })
            ))
            .is_err()
        );
        assert!(
            parse_shell_args(&object(
                serde_json::json!({ "command": "ls", "timeout": -1 })
            ))
            .is_err()
        );
    }

    #[test]
    fn incremental_decoder_handles_split_multibyte_characters() {
        let mut pending = Vec::new();
        let mut out = String::new();
        let bytes = "é".as_bytes();
        decode_stream(&mut pending, &bytes[..1], &mut out);
        assert_eq!(out, "");
        decode_stream(&mut pending, &bytes[1..], &mut out);
        assert_eq!(out, "é");
    }

    #[test]
    fn accumulator_reports_truncation_and_totals() {
        let mut accumulator = OutputAccumulator::new("test");
        let content = (1..=3000)
            .map(|i| format!("line {i}\n"))
            .collect::<String>();
        accumulator.append(content.as_bytes());
        accumulator.finish();
        let snapshot = accumulator.snapshot();
        assert!(snapshot.truncated);
        assert!(snapshot.truncated_by_lines);
        assert_eq!(snapshot.total_lines, 3000);
        assert_eq!(snapshot.output_lines, DEFAULT_MAX_LINES);
        assert!(snapshot.full_output_path.is_some());
    }
}
