//! tower-agent 的仓库任务入口，通过 `cargo xtask <command>` 调用（见 `.cargo/config.toml`）。
//!
//! 用 Rust 写这些任务，就不必再往仓库里塞 shell / python 脚本：编译期就能拿到类型检查，
//! 而且同步、无额外运行时依赖——直接 `std::process` 起子进程即可。
//! 目前提供主 workspace 构建、wasm 组件构建和内部 crate 依赖方向检查。
//!
//! 约定：**面向终端的所有文案（help / 报错 / 进度）用英语**，代码注释用中文。

use clap::{Parser, Subcommand};
use task::{WasmTarget, build, build_wasm, check_deps};

mod task;

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Repository tasks for tower-agent (usage: cargo xtask <command>)",
    long_about = None
)]
struct Cli {
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand, Debug)]
enum Action {
    #[command(about = "Build the main workspace")]
    Build {
        #[arg(short, long, help = "Build with the release profile")]
        release: bool,
    },
    #[command(about = "Check internal crate dependency direction")]
    CheckDeps,
    #[command(
        about = "Build the wasm components embedded in host crates (output goes to crates/*/assets/)",
        long_about = "Build the components of the standalone workspaces under wasm/ and copy the \
                      artifacts into the host crate's assets/ directory.\n\n\
                      Requires the wasm32-wasip2 target; monty and rquickjs additionally need \
                      wit-bindgen-cli to generate their bindings, and rquickjs needs the \
                      WASI_SDK environment variable to compile quickjs. Arguments after `--` are \
                      forwarded to cargo as-is.",
        after_help = "Examples:\n  cargo xtask build-wasm\n  cargo xtask build-wasm monty\n  \
                      cargo xtask build-wasm rquickjs -- --offline"
    )]
    BuildWasm {
        // 要构建的组件；all 按 monty → rquickjs → coreutils 依次构建
        #[arg(
            value_enum,
            default_value_t = WasmTarget::All,
            help = "Component to build; `all` builds monty, rquickjs and coreutils in order"
        )]
        target: WasmTarget,
        // 原样透传给 cargo 的额外参数
        #[arg(last = true, help = "Extra arguments forwarded to cargo as-is")]
        extra: Vec<String>,
    },
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    use crate::Action::*;
    match cli.action {
        Build { release } => build(release),
        BuildWasm { target, extra } => build_wasm(target, &extra),
        CheckDeps => check_deps(),
    }
}
