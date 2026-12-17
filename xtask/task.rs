//! 具体任务实现。每个任务就是一个同步函数，由 `main.rs` 的 clap 子命令分发。
//!
//! 约定：**面向终端的所有文案（报错 / 进度）用英语**，代码注释用中文。

use anyhow::{Context, bail};
use clap::ValueEnum;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
};

/// 宿主内嵌组件时用的 wasm 目标：`wasm32-wasip2` 由 rustc 直出 component，
/// 不需要 preview1 adapter，也不需要 wasm-opt / wasm-tools。
const WASM_TARGET: &str = "wasm32-wasip2";

/// 要构建的 wasm 组件，对应 `wasm/` 下的一个独立 workspace。
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum WasmTarget {
    // 依次构建 monty、rquickjs、coreutils
    #[value(help = "Build monty, rquickjs and coreutils in order")]
    All,
    // 产物：tower-agent-plugin-monty/assets/monty-sandbox.wasm
    #[value(help = "monty-sandbox -> tower-agent-plugin-monty/assets/monty-sandbox.wasm")]
    Monty,
    // 产物：tower-agent-plugin-rquickjs/assets/rquickjs.wasm
    #[value(help = "rquickjs-sandbox -> tower-agent-plugin-rquickjs/assets/rquickjs.wasm")]
    Rquickjs,
    // 产物（仅 WASI VFS 端到端测试夹具）：tower-agent-sandbox/tests/assets/coreutils.wasm
    #[value(help = "coreutils-wasm -> tower-agent-sandbox/tests/assets/coreutils.wasm")]
    Coreutils,
}

impl WasmTarget {
    /// `all` 展开后的构建顺序。
    const SUPPORTED: [WasmTarget; 3] = [
        WasmTarget::Monty,
        WasmTarget::Rquickjs,
        WasmTarget::Coreutils,
    ];

    /// `wasm/` 下的 workspace 目录名。
    fn workspace_dir(self) -> &'static str {
        match self {
            WasmTarget::Monty => "monty-sandbox",
            WasmTarget::Rquickjs => "rquickjs-sandbox",
            WasmTarget::Coreutils => "coreutils-wasm",
            WasmTarget::All => {
                unreachable!("`all` is only a CLI value and never builds a single target")
            }
        }
    }

    /// cargo 产出的组件文件名（按 crate / bin 名）。
    fn artifact(self) -> &'static str {
        match self {
            WasmTarget::Monty => "monty_sandbox.wasm",
            WasmTarget::Rquickjs => "rquickjs_sandbox.wasm",
            WasmTarget::Coreutils => "coreutils.wasm",
            WasmTarget::All => {
                unreachable!("`all` is only a CLI value and never builds a single target")
            }
        }
    }

    /// 落盘位置：内嵌它的宿主 crate（`include_bytes!` 的相对路径基于文件，不在这里展开）。
    fn dest(self) -> &'static str {
        match self {
            WasmTarget::Monty => "crates/tower-agent-plugin-monty/assets/monty-sandbox.wasm",
            WasmTarget::Rquickjs => "crates/tower-agent-plugin-rquickjs/assets/rquickjs.wasm",
            WasmTarget::Coreutils => "crates/tower-agent-sandbox/tests/assets/coreutils.wasm",
            WasmTarget::All => {
                unreachable!("`all` is only a CLI value and never builds a single target")
            }
        }
    }

    /// 是否需要先跑 `wit-bindgen` 生成 WIT 绑定（monty 与 rquickjs 都有 wit/）。
    fn needs_bindings(self) -> bool {
        matches!(self, WasmTarget::Monty | WasmTarget::Rquickjs)
    }
}

/// 仓库根目录。用 `CARGO_MANIFEST_DIR`（`xtask/`）反推，跟调用时的 cwd 无关。
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the xtask crate must live directly under the repository root")
        .to_path_buf()
}


/// `cargo metadata --no-deps` 中与依赖检查相关的字段。
#[derive(Debug, Deserialize)]
struct Metadata {
    packages: Vec<Package>,
}

#[derive(Debug, Deserialize)]
struct Package {
    name: String,
    dependencies: Vec<Dependency>,
}

#[derive(Debug, Deserialize)]
struct Dependency {
    name: String,
    kind: Option<String>,
    optional: bool,
}

/// 检查内部 crate 的依赖方向。
///
/// 规则：
/// 1. 内部依赖图无环；
/// 2. 插件 crate（除 `tower-agent-plugin-sdk`）不得依赖 facade / CLI，也不得直接依赖 VFS 或 command；
/// 3. `tower-agent-vfs` 不依赖任何内部 crate；
/// 4. CLI 只直接依赖 facade / tui / 测试用 providers。
pub fn check_deps() -> anyhow::Result<()> {
    let output = Command::new("cargo")
        .current_dir(repo_root())
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .output()
        .context("failed to run `cargo metadata`")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("`cargo metadata` failed: {}", stderr.trim());
    }
    let metadata: Metadata =
        serde_json::from_slice(&output.stdout).context("failed to parse cargo metadata JSON")?;

    let names: BTreeSet<&str> = metadata
        .packages
        .iter()
        .map(|package| package.name.as_str())
        .collect();
    let mut graph: BTreeMap<String, BTreeSet<String>> = names
        .iter()
        .map(|name| ((*name).to_owned(), BTreeSet::new()))
        .collect();
    let mut errors: Vec<String> = Vec::new();

    for package in &metadata.packages {
        for dependency in &package.dependencies {
            // 只看 normal / optional 依赖（与旧脚本一致：dev / build 依赖不参与）。
            if dependency.kind.is_some() || !names.contains(dependency.name.as_str()) {
                continue;
            }
            graph
                .entry(package.name.clone())
                .or_default()
                .insert(dependency.name.clone());
            if dependency.optional {
                continue;
            }
            let name = package.name.as_str();
            if name.starts_with("tower-agent-plugin") && name != "tower-agent-plugin-sdk" {
                if matches!(dependency.name.as_str(), "tower-agent" | "tower-agent-cli") {
                    errors.push(format!(
                        "{name} must not depend on {}",
                        dependency.name
                    ));
                }
                if dependency.name == "tower-agent-vfs" {
                    errors.push(format!(
                        "{name} must use plugin-sdk vfs, not {}",
                        dependency.name
                    ));
                }
                if dependency.name == "tower-agent-command" {
                    errors.push(format!(
                        "{name} must use plugin-sdk command, not {}",
                        dependency.name
                    ));
                }
            }
            if name == "tower-agent-vfs" && dependency.name.starts_with("tower-agent") {
                errors.push(format!(
                    "vfs must stay a leaf, but depends on {}",
                    dependency.name
                ));
            }
            if name == "tower-agent-cli"
                && !matches!(
                    dependency.name.as_str(),
                    "tower-agent" | "tower-agent-tui" | "tower-agent-plugin-providers"
                )
            {
                errors.push(format!(
                    "cli has redundant internal dependency {}",
                    dependency.name
                ));
            }
        }
    }

    let mut seen = BTreeSet::new();
    let mut stack = Vec::new();
    for name in names {
        visit_graph(name, &graph, &mut seen, &mut stack, &mut errors);
    }

    if !errors.is_empty() {
        for error in &errors {
            eprintln!("  - {error}");
        }
        bail!("dependency check failed");
    }
    println!("dependency check passed ({} crates)", metadata.packages.len());
    Ok(())
}

/// DFS 环检测；发现环时把完整路径记入 `errors`。
fn visit_graph(
    node: &str,
    graph: &BTreeMap<String, BTreeSet<String>>,
    seen: &mut BTreeSet<String>,
    stack: &mut Vec<String>,
    errors: &mut Vec<String>,
) {
    if let Some(position) = stack.iter().position(|entry| entry == node) {
        let mut cycle: Vec<String> = stack[position..].to_vec();
        cycle.push(node.to_owned());
        errors.push(format!("cycle: {}", cycle.join(" -> ")));
        return;
    }
    if seen.contains(node) {
        return;
    }
    stack.push(node.to_owned());
    if let Some(children) = graph.get(node) {
        for child in children {
            visit_graph(child, graph, seen, stack, errors);
        }
    }
    stack.pop();
    seen.insert(node.to_owned());
}

/// 构建主 workspace。
pub fn build(release: bool) -> anyhow::Result<()> {
    let mut args = vec!["build"];
    if release {
        args.push("--release");
    }
    run(cargo_in(&repo_root()), args).context("`cargo build` failed")
}

/// 构建 wasm 组件并拷进宿主 crate 的 `assets/`。
pub fn build_wasm(target: WasmTarget, extra: &[String]) -> anyhow::Result<()> {
    match target {
        WasmTarget::All => {
            for target in WasmTarget::SUPPORTED {
                build_one(target, extra)?;
            }
        }
        target => build_one(target, extra)?,
    }
    Ok(())
}

fn build_one(target: WasmTarget, extra: &[String]) -> anyhow::Result<()> {
    let dir = repo_root().join("wasm").join(target.workspace_dir());
    if !dir.is_dir() {
        bail!("wasm workspace not found: {}", dir.display());
    }
    println!(
        "==> {} ({})",
        target.workspace_dir(),
        dir.strip_prefix(repo_root()).unwrap_or(&dir).display()
    );

    ensure_wasm_target()?;
    if target.needs_bindings() {
        ensure_wit_bindgen()?;
    }
    if target == WasmTarget::Rquickjs {
        ensure_wasi_sdk()?;
    }

    // 显式指定 target dir：开发机的全局 cargo 配置可能把 target-dir 指到别处。
    let target_dir = target_dir(&dir);

    // 有 wit/ 的要先敲一遍绑定：产物是 `src/bindings.rs`，由各 crate 的 `mod bindings;` 引入。
    let steps = if target.needs_bindings() { 2 } else { 1 };
    let mut step = 1;
    if target.needs_bindings() {
        let out_dir = target_dir.join("wit-bindgen");
        if out_dir.exists() {
            fs::remove_dir_all(&out_dir)
                .with_context(|| format!("failed to clear {}", out_dir.display()))?;
        }
        println!("[{step}/{steps}] wit-bindgen rust --out-dir <target> wit");
        run(
            program_in("wit-bindgen", &dir),
            [
                OsString::from("rust"),
                OsString::from("--out-dir"),
                out_dir.clone().into_os_string(),
                OsString::from("wit"),
            ],
        )
        .with_context(|| {
            format!(
                "failed to generate WIT bindings for {}",
                target.workspace_dir()
            )
        })?;
        install_bindings(&dir, &out_dir)?;
        step += 1;
    }

    let mut args: Vec<&str> = vec!["build"];
    args.extend(["--release", "--target", WASM_TARGET]);
    args.extend(extra.iter().map(String::as_str));
    println!("[{step}/{steps}] cargo {}", args.join(" "));

    let mut cmd = cargo_in(&dir);
    cmd.env("CARGO_TARGET_DIR", &target_dir);
    run(cmd, args).with_context(|| format!("failed to build {}", target.workspace_dir()))?;

    let artifact = target_dir
        .join(WASM_TARGET)
        .join("release")
        .join(target.artifact());
    let dest = repo_root().join(target.dest());
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    fs::copy(&artifact, &dest).with_context(|| {
        format!(
            "failed to copy {} (was the component actually produced?)",
            artifact.display()
        )
    })?;
    println!("wrote {} ({})", dest.display(), human_size(&dest));
    Ok(())
}

/// 在 `dir` 里跑的命令。
fn program_in(program: &str, dir: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(dir);
    cmd
}

/// 在 `dir` 里跑的 cargo 命令。
fn cargo_in(dir: &Path) -> Command {
    program_in("cargo", dir)
}

/// 把 `wit-bindgen` 生成的 `<world>.rs` 落成 `src/bindings.rs`，各 crate 的 `mod bindings;` 不用改。
fn install_bindings(workspace: &Path, out_dir: &Path) -> anyhow::Result<()> {
    let mut generated = Vec::new();
    for entry in
        fs::read_dir(out_dir).with_context(|| format!("failed to list {}", out_dir.display()))?
    {
        let path = entry?.path();
        if path.extension() == Some(OsStr::new("rs")) {
            generated.push(path);
        }
    }
    let [artifact] = generated.as_slice() else {
        bail!(
            "expected exactly one generated .rs in {}, found {}",
            out_dir.display(),
            generated.len()
        );
    };
    let dest = workspace.join("src").join("bindings.rs");
    fs::copy(artifact, &dest).with_context(|| format!("failed to write {}", dest.display()))?;
    Ok(())
}

/// wasm workspace 的 target 目录：优先 `CARGO_TARGET_DIR`（开发机的全局 cargo 配置
/// 可能把 target-dir 指到别处），未设置时用该 workspace 自己的 `target/`；
/// 相对路径按 workspace 目录解析。
fn target_dir(dir: &Path) -> PathBuf {
    match env::var_os("CARGO_TARGET_DIR") {
        Some(value) if !value.is_empty() => {
            let path = PathBuf::from(value);
            if path.is_absolute() {
                path
            } else {
                dir.join(path)
            }
        }
        _ => dir.join("target"),
    }
}

fn ensure_wasm_target() -> anyhow::Result<()> {
    let output = std::process::Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output()
        .context("failed to run rustup; make sure it is on PATH")?;
    if !output.status.success() {
        bail!("`rustup target list --installed` failed: {}", output.status);
    }
    let installed = String::from_utf8_lossy(&output.stdout);
    if !installed.lines().any(|line| line.trim() == WASM_TARGET) {
        bail!("missing the {WASM_TARGET} target: run `rustup target add {WASM_TARGET}`");
    }
    Ok(())
}

fn ensure_wit_bindgen() -> anyhow::Result<()> {
    let installed = std::process::Command::new("wit-bindgen")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    if !installed {
        bail!("wit-bindgen not found: run `cargo install wit-bindgen-cli`");
    }
    Ok(())
}

fn ensure_wasi_sdk() -> anyhow::Result<()> {
    match env::var("WASI_SDK") {
        Ok(value) if !value.is_empty() => Ok(()),
        // rquickjs 要编 quickjs 的 C 源码，所以这条链路必须有 wasi-sdk
        _ => bail!(
            "WASI_SDK=<wasi-sdk root> is required (rquickjs compiles quickjs's C sources); \
             locally it usually lives under ~/.cache/wasi-sdk-*"
        ),
    }
}

/// 带字节数的可读体积，替代 shell 里 `du -h` 那一行。
fn human_size(path: &Path) -> String {
    let bytes = fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else {
        format!("{:.0} KiB", bytes as f64 / 1024.0)
    }
}

/// 运行子进程，逐行转发输出，并在退出码非 0 时返回错误。
///
/// 两路管道各起一个线程读：只读一路的话，另一路写满 pipe 缓冲会把子进程卡死。
pub fn run<I, S>(mut cmd: Command, args: I) -> anyhow::Result<()>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    let display = format!("{cmd:?}");
    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn {display}"))?;

    let mut readers = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        readers.push(thread::spawn(move || forward(stdout, false)));
    }
    if let Some(stderr) = child.stderr.take() {
        readers.push(thread::spawn(move || forward(stderr, true)));
    }

    let status = child
        .wait()
        .with_context(|| format!("failed to wait for {display}"))?;
    for reader in readers {
        reader
            .join()
            .map_err(|_| anyhow::anyhow!("the thread forwarding {display} output panicked"))?
            .with_context(|| format!("failed to read the output of {display}"))?;
    }
    if !status.success() {
        bail!("{display} exited with {status}");
    }
    Ok(())
}

/// 逐行转发子进程输出：stdout 走标准输出，stderr 走标准错误。
fn forward<R>(reader: R, to_stderr: bool) -> std::io::Result<()>
where
    R: Read,
{
    let lines = BufReader::new(reader).lines();
    for line in lines {
        let line = line?;
        if to_stderr {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
    }
    Ok(())
}
