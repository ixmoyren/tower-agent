//! `tower-agent-cli` — 使用 `tower-agent` 作为核心来构建的命令行应用。
//!
//! 该应用可以组装一次会话，有内置工具，实现 agent 编排循环，提供 TUI 界面。
//! 应用依赖的大模型 provider 由 `--provider` / `--model` 选择，内置了 anthropic/openai/google/deepseek 等 provider。
//! 可以通过加载实现了 provider 能力的动态插件，接入其他的大模型。接入 provider 时需要提供凭证，没显式指定时，从环境变量中获取。
//!
//! 本 crate 负责解析命令行参数，提供会话入口，上下文压缩，加载插件，Wasmtime 沙箱，内置了七个核心工具（`read` / `edit` / `write` / `grep` / `find` / `ls` / `command`）。
//! 通过动态插件提供 Shell 工具，Shell 工具使用 bashkit 解释器和工作区 VFS，不依赖系统提供的 Shell。
//! 借助 Wasmtime 沙箱和 `tower-agent` 提供的拓展点，实现 codemode 和 jit 插件。
//! 针对复杂任务，简单的工具调用，会频繁和大模型交互，导致上下文膨胀。可以使用大模型为这个复杂任务构建 `Python` 或者 `Javascript` 脚本，在 codemode 上运行，提升效能。
//! 同样可以使用 codemode 让大模型编排 MCP 调用，解决单一工具或者脚本无法实现的能力。
//! 当前 Agent 如果没有满足需求的插件，借助 `tower-agent` 提供的拓展点和 JIT 插件，可以让大模型按需生成插件，并且加载运行。

pub mod args;
pub mod codemode_transfer;
#[cfg(feature = "mcp")]
pub mod mcp;
pub mod provider;
pub mod session;
pub mod stack;
pub mod storage_admin;
pub mod store;
pub mod vfs_script_store;

use args::{CliArgs, CliCommand, ConfigScopeArg, parse};
use provider::ProviderStackOptions;
use session::{Session, run_print, run_tui};
use std::{
    future::Future,
    io::{IsTerminal as _, Read as _},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};
use tower_agent::{
    plugin_sdk::{
        codemode::{EngineSelection, ScriptLanguage},
        storage::{ConfigScope, StorageError},
    },
    runtime::{ShutdownCoordinator, ShutdownOptions},
};

fn main() -> ExitCode {
    let args = match parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(error) => {
            // clap 已经格式化好：`--help` / `--version` 走 stdout 且视为成功，
            // 参数错误走 stderr 且视为失败。
            let code = if error.use_stderr() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            };
            let _ = error.print();
            return code;
        }
    };

    if args.list_tools {
        print_tools(args.codemode);
        return ExitCode::SUCCESS;
    }

    if let Some(CliCommand::Storage { action }) = args.command.as_ref() {
        return run_storage_command(action);
    }

    // 会话管理与 agent 无关，`.arg` 一出现就干完退出。
    if args.codemode_sessions {
        return print_sessions();
    }
    if let Some(name) = args.codemode_session_clear.as_deref() {
        return clear_session(name);
    }

    let cwd = args
        .cwd
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    if args.codemode_export.is_some() || args.codemode_import.is_some() {
        return run_codemode_transfer_command(&args, &cwd);
    }

    // 配置查看 / 修改（`--config-*`）：配置一律走 SDK 的 storage feature，CLI 只是消费端。
    if args.config_list
        || args.config_get.is_some()
        || args.config_set.is_some()
        || args.config_unset.is_some()
    {
        return run_config_command(&args, &cwd);
    }

    // pi 的行为：stdin/stdout 都是终端时默认进 TUI；`--print` 或任一路被重定向时
    // 走一次性的纯文本模式（那次必须有提示词）。
    //
    // 模式判断要在读 stdin 之前完成：TUI 模式下绝不能碰 stdin，否则会在终端上一直
    // 等 EOF（看起来就是“没有进入 TUI”）。只有 print 模式才从 stdin 取提示词。
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let print_mode = args.print || !interactive;
    let prompt = if print_mode {
        args.prompt_text().or_else(read_stdin_prompt)
    } else {
        // TUI 只接受位置参数作为一次性提示词；没有参数就直接进交互界面。
        args.prompt_text()
    };
    if print_mode && prompt.is_none() {
        eprintln!(
            "没有提示词。传入提示词，或通过 stdin 提供；运行 `tower-agent --help` 查看用法。"
        );
        return ExitCode::FAILURE;
    }

    // 打开配置存储（失败只警告：CLI 仍按环境变量 / 命令行工作，只是不持久化）。
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("无法启动运行时：{error}");
            return ExitCode::FAILURE;
        }
    };
    #[cfg(feature = "observability")]
    let _observability = init_observability(&args, interactive);
    #[cfg(not(feature = "observability"))]
    if args.observability || args.otel_endpoint.is_some() {
        eprintln!(
            "可观测性未启用：本构建未包含 `observability` feature。请用 `--features observability` 重新编译。"
        );
    }

    let shutdown = ShutdownCoordinator::new();
    let store = match store::CliStore::open_for_cli(
        &runtime,
        store::storage_path(),
        args.storage.as_deref(),
        interactive,
    ) {
        Ok(store) => Some(Arc::new(store)),
        Err(error @ StorageError::Selection(_)) => {
            eprintln!("配置存储未选择：{error}");
            return ExitCode::FAILURE;
        }
        Err(error) => {
            eprintln!("配置存储不可用（{error}）；本次会话的配置不会持久化。");
            None
        }
    };
    let project = store::project_id(&cwd);
    #[cfg(feature = "mcp")]
    let mcp_plugin = match load_mcp_plugin(&runtime, &args, store.as_ref(), &project) {
        Ok(plugin) => plugin,
        Err(error) => {
            eprintln!("MCP 配置加载失败：{error}");
            return ExitCode::FAILURE;
        }
    };
    #[cfg(feature = "mcp")]
    let mcp_notice = mcp_plugin.as_ref().and_then(|plugin| {
        (!plugin.failures().is_empty()).then(|| {
            plugin
                .failures()
                .iter()
                .map(|failure| format!("MCP 服务器 {} 不可用：{}", failure.server, failure.message))
                .collect::<Vec<_>>()
                .join("\n")
        })
    });
    #[cfg(not(feature = "mcp"))]
    let mcp_notice: Option<String> = None;
    let snapshot = match &store {
        Some(store) => runtime.block_on(store.snapshot(Some(&project))),
        None => store::StoreSnapshot::default(),
    };
    let configured_engine = snapshot
        .codemode_engine
        .as_deref()
        .and_then(ScriptLanguage::parse);
    if snapshot.codemode_engine.is_some() && configured_engine.is_none() {
        eprintln!(
            "忽略未知 codemode.engine 配置：{}（可用：monty / js）",
            snapshot.codemode_engine.as_deref().unwrap_or_default()
        );
    }
    let codemode_engine = EngineSelection {
        cli: args.codemode_engine.map(Into::into),
        config: configured_engine,
    }
    .process_default();

    let provider_registry = match provider::provider_registry(&cwd) {
        Ok(registry) => registry,
        Err(error) => {
            eprintln!("provider 配置无效：{error}");
            return ExitCode::FAILURE;
        }
    };

    // provider 选择：`--provider` 优先；没给就用存储里的 `defaultProvider`（必须确实
    // 有凭据），其次按 pi 的默认顺序挑第一个在环境里有凭据的，再次挑第一个有存储凭据的。
    // 都没有时：print 模式直接报错；TUI 模式先进界面，用 `/login` 配置。
    let requested = match args.provider.as_deref() {
        Some(value) => match provider_registry.descriptor(value) {
            Some(descriptor) => Some(descriptor.id),
            None => {
                eprintln!(
                    "未知 provider：{value}（可用：{}）",
                    provider_registry.provider_ids().join(" / ")
                );
                return ExitCode::FAILURE;
            }
        },
        // 没有 provider 就没法知道 `--api-key` 是哪家的，让用户显式指定。
        None if args.api_key.is_some() => {
            eprintln!("`--api-key` 需要配合 `--provider` 使用：本移植版不会替你猜 provider。");
            return ExitCode::FAILURE;
        }
        None => default_provider(&snapshot, &provider_registry),
    };

    let setup =
        match requested.as_deref() {
            Some(provider_id) => {
                // api key：`--api-key` > 环境变量 > 存储凭据；模型：`--model` > 存储默认 > 内置默认。
                let stored = snapshot
                    .credential(provider_id)
                    .map(|credential| credential.api_key.as_str());
                let api_key = provider::resolve_api_key_for_provider(
                    &provider_registry,
                    provider_id,
                    args.api_key.as_deref(),
                    stored,
                );
                let model = args
                    .model
                    .as_deref()
                    .or_else(|| default_model_for(provider_id, &snapshot));
                let result = provider::build_from_registry(
                    &provider_registry,
                    provider_id,
                    model,
                    ProviderStackOptions::default(),
                    api_key.as_deref(),
                );
                match result {
                    Ok(setup) => setup,
                    // TUI 里缺凭据可以用 `/login` 补，先进界面而不是直接退出。
                    Err(tower_agent::provider::ProviderPluginError::MissingCredentials {
                        ..
                    }) if !print_mode => provider::unconfigured_setup(),
                    Err(error) => {
                        eprintln!("provider 配置失败：{error}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            None if print_mode => {
                let providers = provider_registry
                    .descriptors()
                    .into_iter()
                    .filter_map(|descriptor| {
                        descriptor
                            .credentials
                            .env()
                            .map(|env| format!("{env} ({})", descriptor.id))
                    })
                    .collect::<Vec<_>>()
                    .join(" / ");
                eprintln!(
                    "没有可用的 provider：请设置 {providers}，或用 `--provider` + `--api-key` \
                 指定，或先用 `/login` 登录。"
                );
                return ExitCode::FAILURE;
            }
            None => provider::unconfigured_setup(),
        };

    // 会话续接 / 新建：`--no-session` 关闭持久化；`--session <id>` / `--continue` 续接已有
    // 会话；否则开一个新会话（默认自动保存）。
    let (resume_id, initial_messages, resume_record) = match &store {
        Some(store) if !args.no_session => {
            let record = match &args.session {
                Some(id) => runtime.block_on(store.session_record(id)),
                None if args.continue_session => runtime.block_on(store.latest_session(&project)),
                None => None,
            };
            match record {
                Some(record) => {
                    let messages = runtime.block_on(store.load_transcript(&record.id));
                    (Some(record.id.clone()), messages, Some(record))
                }
                None => (None, Vec::new(), None),
            }
        }
        _ => (None, Vec::new(), None),
    };
    if !args.no_session && resume_record.is_none() {
        if let Some(id) = &args.session {
            eprintln!("找不到会话 {id}，已开始新会话。");
        } else if args.continue_session {
            eprintln!("没有可续接的会话（{project}），已开始新会话。");
        }
    }

    let transcript = match (&store, args.no_session) {
        (Some(store), false) => Some(Arc::new(store::Transcript::new(
            Arc::clone(store),
            project.clone(),
            resume_id.clone(),
            initial_messages.len(),
        ))),
        _ => None,
    };

    // 上下文压缩：核心能力，设置来自 storage（user / project 有效值，缺省对齐 pi）。
    let compaction = match &store {
        Some(store) => runtime.block_on(store.compaction_settings(Some(&project))),
        None => tower_agent::runtime::CompactionSettings::default(),
    };
    let compactor = Arc::new(tower_agent::runtime::Compactor::new(compaction));
    // 续接会话时恢复持久化的压缩状态，避免重新摘要一遍。
    if let Some(record) = &resume_record
        && let Some(restored) = store::compaction_from_record(record)
    {
        compactor.restore(restored);
    }

    let mut runtime_credentials: Vec<(String, String)> = snapshot
        .credentials
        .iter()
        .map(|credential| (credential.provider.clone(), credential.api_key.clone()))
        .collect();
    if let (Some(provider), Some(api_key)) = (requested.as_deref(), args.api_key.as_deref()) {
        runtime_credentials.push((provider.to_owned(), api_key.to_owned()));
    }

    let workspace = match build_workspace(&cwd, &args.workspace_mounts) {
        Ok(workspace) => workspace,
        Err(error) => {
            eprintln!("工作区初始化失败：{error}");
            return ExitCode::FAILURE;
        }
    };

    // shell / codemode 使用的执行根：本地单根工作区就是宿主根目录，
    // 其他工作区是物化出来的临时目录（句柄必须活到进程结束，Drop 时清理）。
    let execution_root = prepare_execution_root(&runtime, &workspace);
    let exec_root_path = execution_root
        .as_ref()
        .map(|root| root.path().to_path_buf());

    let session = Session::with_workspace_codemode_root_and_store(
        workspace.clone(),
        exec_root_path.clone(),
        setup.stream_fn(),
        setup.model.clone(),
        initial_messages,
        Some(Arc::clone(&compactor)),
        !args.no_codemode,
        store.clone(),
    )
    .with_shutdown(shutdown.clone())
    .with_provider_registry(Arc::new(provider_registry))
    .with_provider_credentials(runtime_credentials);
    #[cfg(feature = "mcp")]
    let session = match &mcp_plugin {
        Some(plugin) => {
            if let Err(error) = session.install_static_plugin(
                Arc::clone(plugin) as Arc<dyn tower_agent::plugin::StaticPlugin>
            ) {
                eprintln!("MCP 插件安装失败：{error}");
                return ExitCode::FAILURE;
            }
            session
        }
        None => session,
    };
    let session = match &transcript {
        Some(transcript) => session.with_transcript(Arc::clone(transcript)),
        None => session,
    };
    let session = Arc::new(match &store {
        Some(store) => session.with_store(Arc::clone(store)),
        None => session,
    });
    if let Err(error) = shutdown.register_hook("cli-session", session.shutdown_hook()) {
        eprintln!("注册 CLI 停机 Hook 失败：{error}");
        return ExitCode::FAILURE;
    }
    session.set_codemode_engine(codemode_engine);
    if args.codemode {
        #[cfg(feature = "rquickjs")]
        {
            let codemode_root = exec_root_path.as_deref().unwrap_or(&cwd);
            if let Err(error) = session.enable_codemode(
                codemode_root,
                args.codemode_session.as_deref(),
                &args.codemode_mounts,
            ) {
                eprintln!("codemode 未启用：{error}");
            }
        }
        #[cfg(not(feature = "rquickjs"))]
        eprintln!("codemode 未启用：本构建未包含 codemode（缺少 `codemode` feature）。");
    }
    // 还没有 provider 时在 TUI 里先给一句提示，告诉用户用 `/login` 配置。
    let provider_notice = (setup.model.provider == "unconfigured").then(|| {
        "No provider configured. Use /login <provider> <api-key> to set one up.".to_string()
    });
    let tui_notice = match (provider_notice, mcp_notice.clone()) {
        (Some(provider), Some(mcp)) => Some(format!("{provider}\n{mcp}")),
        (Some(notice), None) | (None, Some(notice)) => Some(notice),
        (None, None) => None,
    };
    if print_mode && let Some(notice) = &mcp_notice {
        eprintln!("{notice}");
    }

    // 思考级别：`--thinking` > 存储里的 `defaultThinkingLevel`。
    match args.thinking.as_deref() {
        Some(value) => match session::parse_thinking_level(value) {
            Some(level) => session.set_thinking_level(level),
            None => eprintln!(
                "忽略未知思考级别：{value}（可用：{}）",
                session::THINKING_LEVELS
            ),
        },
        None => {
            if let Some(level) = snapshot
                .default_thinking_level
                .as_deref()
                .and_then(session::parse_thinking_level)
            {
                session.set_thinking_level(level);
            }
        }
    }
    session.set_tool_filter(select_filter(&args));

    let outcome = if print_mode {
        match prompt {
            Some(prompt) => run_print_blocking(&session, prompt, &runtime, &shutdown),
            // 上面已经拦住了 print 模式下没有提示词的情况。
            None => return ExitCode::FAILURE,
        }
    } else {
        run_tui_blocking(&session, prompt, tui_notice, &runtime, &shutdown)
    };

    // 把 `/login` `/model` `/thinking` 写下的配置落盘（写入是 fire-and-forget）。
    if let Some(store) = &store
        && let Err(error) = runtime.block_on(store.flush())
    {
        eprintln!("配置落盘失败：{error}");
    }

    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("运行失败：{error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(feature = "mcp")]
fn load_mcp_plugin(
    runtime: &tokio::runtime::Runtime,
    args: &CliArgs,
    store: Option<&Arc<store::CliStore>>,
    project: &str,
) -> Result<Option<Arc<tower_agent::mcp::McpPlugin>>, String> {
    if args.no_mcp {
        return Ok(None);
    }
    let config_store: Option<Arc<dyn tower_agent::plugin_sdk::storage::ConfigStore>> =
        match store {
            Some(store) => {
                let cloned: Arc<store::CliStore> = Arc::clone(store);
                let trait_store: Arc<dyn tower_agent::plugin_sdk::storage::ConfigStore> = cloned;
                Some(trait_store)
            }
            None => None,
        };
    let plugin = runtime.block_on(mcp::load_plugin(config_store, project))?;
    let Some(plugin) = plugin else {
        return Ok(None);
    };
    Ok(Some(Arc::new(plugin)))
}

/// 为只认宿主路径的执行器准备执行根。
///
/// 本地单根工作区直接返回宿主目录；其他工作区物化到临时目录（没有 FUSE/WinFsp
/// 视图）。本地工作区即使有额外挂载也优先 `Direct`（shell 只看到根挂载，
/// 但写回不会丢）。失败时返回 `None`，调用方回退到 `cwd`。
fn prepare_execution_root(
    runtime: &tokio::runtime::Runtime,
    workspace: &tower_agent::vfs::Workspace,
) -> Option<tower_agent::vfs::ExecutionRoot> {
    let root = workspace.execution_root().or_else(|_| {
        runtime.block_on(
            workspace.materialize_execution_root(tower_agent::vfs::MaterializeOptions::writable()),
        )
    });
    match root {
        Ok(root) => Some(root),
        Err(error) => {
            eprintln!(
                "提示：无法为 shell / codemode 准备执行根（{error}），它们将使用宿主工作目录。"
            );
            None
        }
    }
}

fn build_workspace(cwd: &Path, specs: &[String]) -> Result<tower_agent::vfs::Workspace, String> {
    let workspace = tower_agent::vfs::Workspace::local(cwd).map_err(|error| error.to_string())?;
    for spec in specs {
        let mount = tower_agent::plugin_sdk::codemode::Mount::parse(spec)?;
        let explicit_guest = spec.split(':').skip(1).any(|part| part.starts_with('/'));
        let guest = if explicit_guest {
            mount.guest.clone()
        } else {
            let name = mount
                .host
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("mount");
            format!("/mnt/{name}")
        };
        let host = if mount.host.is_absolute() {
            mount.host
        } else {
            cwd.join(&mount.host)
        };
        let mode = if mount.read_only {
            tower_agent::vfs::MountMode::ReadOnly
        } else {
            tower_agent::vfs::MountMode::ReadWrite
        };
        let virtual_path =
            tower_agent::vfs::VfsPath::parse(&guest).map_err(|error| error.to_string())?;
        workspace
            .mount_host(host, virtual_path, mode)
            .map_err(|error| error.to_string())?;
    }
    Ok(workspace)
}

fn print_sessions() -> ExitCode {
    #[cfg(feature = "rquickjs")]
    {
        let Some(root) = tower_agent::plugin_sdk::codemode::sessions_root() else {
            eprintln!("拿不到配置目录，无法列出会话。");
            return ExitCode::FAILURE;
        };
        let sessions = tower_agent::plugin_sdk::codemode::list_sessions_in(&root);
        println!(
            "codemode 会话（{} 个，{})：",
            sessions.len(),
            root.display()
        );
        for (name, path) in sessions {
            println!("  {:<16} {}", name, path.display());
        }
        ExitCode::SUCCESS
    }
    #[cfg(not(feature = "rquickjs"))]
    {
        eprintln!("本构建未包含 codemode（缺少 `codemode` feature）。");
        ExitCode::FAILURE
    }
}

fn clear_session(name: &str) -> ExitCode {
    #[cfg(feature = "rquickjs")]
    {
        let Some(root) = tower_agent::plugin_sdk::codemode::sessions_root() else {
            eprintln!("拿不到配置目录，无法清理会话。");
            return ExitCode::FAILURE;
        };
        match tower_agent::plugin_sdk::codemode::clear_session_in(&root, name) {
            Ok(true) => {
                println!("已删除 codemode 会话 `{name}`。");
                ExitCode::SUCCESS
            }
            Ok(false) => {
                println!("codemode 会话 `{name}` 不存在（无需清理）。");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("清理会话 `{name}` 失败：{error}");
                ExitCode::FAILURE
            }
        }
    }
    #[cfg(not(feature = "rquickjs"))]
    {
        let _ = name;
        eprintln!("本构建未包含 codemode（缺少 `codemode` feature）。");
        ExitCode::FAILURE
    }
}

/// `--config-get` / `--config-set` / `--config-unset` / `--config-list`：配置查看与修改。
///
/// 配置一律经 `tower-agent-plugin-sdk/storage` 读写（不写 JSON、不走别的路子）；作用域由
/// `--config-scope` 决定。CLI 只是消费端，axum / webui 走同一套 storage 接口。
fn run_config_command(args: &CliArgs, cwd: &Path) -> ExitCode {
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("无法启动运行时：{error}");
            return ExitCode::FAILURE;
        }
    };
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let store = match store::CliStore::open_for_cli(
        &runtime,
        store::storage_path(),
        args.storage.as_deref(),
        interactive,
    ) {
        Ok(store) => store,
        Err(error) => {
            eprintln!("配置存储不可用：{error}");
            return ExitCode::FAILURE;
        }
    };
    let project = store::project_id(cwd);

    match runtime.block_on(run_config_op(&store, args, &project)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

/// `--codemode-export` / `--codemode-import`：脚本仓库与可审阅文件之间的显式投影。
fn run_codemode_transfer_command(args: &CliArgs, cwd: &Path) -> ExitCode {
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("无法启动运行时：{error}");
            return ExitCode::FAILURE;
        }
    };
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let store = match store::CliStore::open_for_cli(
        &runtime,
        store::storage_path(),
        args.storage.as_deref(),
        interactive,
    ) {
        Ok(store) => Arc::new(store),
        Err(error) => {
            eprintln!("脚本存储不可用：{error}");
            return ExitCode::FAILURE;
        }
    };
    let project = store::project_id(cwd);
    let script_store = store.script_store();
    let result = runtime.block_on(async {
        if let Some(dir) = &args.codemode_export {
            let dir = resolve_transfer_dir(cwd, dir);
            let scope = scope_of(
                args.codemode_script_scope
                    .unwrap_or(ConfigScopeArg::Project),
                &project,
            );
            codemode_transfer::export_scripts(script_store.as_ref(), &scope, &dir)
                .await
                .map(|count| format!("已导出 {count} 个 codemode 脚本到 `{}`。", dir.display()))
        } else if let Some(dir) = &args.codemode_import {
            let dir = resolve_transfer_dir(cwd, dir);
            let scope = args
                .codemode_script_scope
                .map(|scope| scope_of(scope, &project));
            codemode_transfer::import_scripts(script_store.as_ref(), &dir, scope.as_ref())
                .await
                .map(|count| format!("已从 `{}` 导入 {count} 个 codemode 脚本。", dir.display()))
        } else {
            Ok(String::new())
        }
    });
    match result {
        Ok(message) => {
            println!("{message}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

/// `tower-agent storage ...`：选择控制面与排他式迁移入口。
fn run_storage_command(action: &args::StorageAction) -> ExitCode {
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("无法启动运行时：{error}");
            return ExitCode::FAILURE;
        }
    };
    match storage_admin::run(&runtime, action) {
        Ok(output) => {
            println!("{output}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("storage 操作失败：{error}");
            ExitCode::FAILURE
        }
    }
}

fn resolve_transfer_dir(cwd: &Path, dir: &Path) -> PathBuf {
    if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        cwd.join(dir)
    }
}

/// 执行一次配置操作（在 runtime 里跑，读走有效值 / 写走指定作用域）。
async fn run_config_op(
    store: &store::CliStore,
    args: &CliArgs,
    project: &str,
) -> Result<(), String> {
    if args.config_list {
        let entries = match args.config_scope {
            Some(scope) => store.scoped_entries(&scope_of(scope, project)).await,
            None => store.effective_config(Some(project)).await,
        };
        for (key, value) in entries {
            println!("{key} = {}", render_config_value(&value));
        }
        return Ok(());
    }
    if let Some(key) = &args.config_get {
        let value = match args.config_scope {
            Some(scope) => store.get_config(&scope_of(scope, project), key).await,
            None => store.resolve_config(Some(project), key).await,
        };
        return match value {
            Some(value) => {
                println!("{}", render_config_value(&value));
                Ok(())
            }
            None => Err(format!("未设置：{key}")),
        };
    }
    if let Some(spec) = &args.config_set {
        let (key, value) = parse_config_set(spec)?;
        let scope = scope_of(args.config_scope.unwrap_or(ConfigScopeArg::User), project);
        store
            .set_config(&scope, key, value)
            .await
            .map_err(|error| error.to_string())?;
        store.flush().await.map_err(|error| error.to_string())?;
        return Ok(());
    }
    if let Some(key) = &args.config_unset {
        let scope = scope_of(args.config_scope.unwrap_or(ConfigScopeArg::User), project);
        store
            .delete_config(&scope, key)
            .await
            .map_err(|error| error.to_string())?;
        store.flush().await.map_err(|error| error.to_string())?;
        return Ok(());
    }
    Ok(())
}

/// `--config-scope` → storage 作用域。
fn scope_of(scope: ConfigScopeArg, project: &str) -> ConfigScope {
    match scope {
        ConfigScopeArg::User => ConfigScope::User,
        ConfigScopeArg::Project => ConfigScope::Project(project.to_owned()),
    }
}

/// 解析 `--config-set` 的 `<key>=<value>`：value 先按 JSON 解析，失败则当字符串。
fn parse_config_set(spec: &str) -> Result<(String, serde_json::Value), String> {
    let (key, raw) = spec
        .split_once('=')
        .ok_or_else(|| "用法：--config-set <key>=<value>".to_owned())?;
    let key = key.trim();
    if key.is_empty() {
        return Err("配置 key 不能为空".to_owned());
    }
    let value = serde_json::from_str::<serde_json::Value>(raw)
        .unwrap_or_else(|_| serde_json::Value::String(raw.to_owned()));
    Ok((key.to_owned(), value))
}

/// 打印配置值：字符串直接打印（不加引号），其余用紧凑 JSON。
fn render_config_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// `--list-tools` 里工具名所占的宽度（含 `  ` 前缀）。
const TOOL_NAME_COLUMN: usize = 14;

/// `--list-tools` 的单行宽度上限（终端里不折行、也不刷屏）。
const TOOL_LINE_WIDTH: usize = 100;

/// 每个工具最多显示多少行描述；超出的部分用 `…` 截断。
const TOOL_DESCRIPTION_LINES: usize = 4;

/// 按词折行，并在超过 [`TOOL_DESCRIPTION_LINES`] 行时截断。
///
/// 描述本身可能是单行长文本（例如 `command` 会内联全部命令名），也可能是多段；
/// 这里统一按空白重新折行，保证终端输出不会出现超宽行。
fn wrap_description_with_width(text: &str, width: usize) -> Vec<String> {
    let width = width.max(20);
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        if current.is_empty() {
            current.push_str(word);
            continue;
        }
        if current.chars().count() + 1 + word.chars().count() > width {
            lines.push(std::mem::take(&mut current));
            current.push_str(word);
        } else {
            current.push(' ');
            current.push_str(word);
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    if lines.len() > TOOL_DESCRIPTION_LINES {
        lines.truncate(TOOL_DESCRIPTION_LINES);
        if let Some(last) = lines.last_mut() {
            last.push_str(" …");
        }
    }
    lines
}

fn print_tool_group(
    tools: &[tower_agent::runtime::AgentTool],
    name_width: usize,
    continuation_indent: usize,
    wrap_width: usize,
) {
    for tool in tools {
        let wrapped = wrap_description_with_width(&tool.tool_description(), wrap_width);
        let mut lines = wrapped.into_iter();
        println!(
            "  {:<width$} {}",
            tool.name(),
            lines.next().unwrap_or_default(),
            width = name_width
        );
        for line in lines {
            println!("{}{line}", " ".repeat(continuation_indent));
        }
    }
}

fn print_tools(codemode: bool) {
    let all_tools = tower_agent::assembly::HostPlugins::new(PathBuf::from("."))
        .tools()
        .expect("内置工具插件应可解析");
    let (builtin, extra): (Vec<_>, Vec<_>) = all_tools.into_iter().partition(|tool| {
        tower_agent::tools::DEFAULT_TOOL_NAMES.contains(&tool.name())
    });
    println!(
        "内置工具（{} 个）：",
        tower_agent::tools::DEFAULT_TOOL_NAMES.len()
    );
    print_tool_group(&builtin, TOOL_NAME_COLUMN - 2, TOOL_NAME_COLUMN, TOOL_LINE_WIDTH - TOOL_NAME_COLUMN);
    if !extra.is_empty() {
        println!("扩展工具（{} 个）：", extra.len());
        let name_width = extra
            .iter()
            .map(|tool| tool.name().chars().count())
            .max()
            .unwrap_or(0)
            .max(TOOL_NAME_COLUMN - 2);
        let continuation = name_width + 2;
        print_tool_group(
            &extra,
            name_width,
            continuation,
            TOOL_LINE_WIDTH.saturating_sub(name_width + 3),
        );
    }
    // codemode 只在 `--codemode` 打开时才进工具集；这里只列名字与描述，**不构造工具**
    // （构造要编译 7.4 MB 组件，为了列个名字不值）。
    if codemode {
        #[cfg(feature = "rquickjs")]
        {
            println!(
                "  {:<12} {}",
                tower_agent::rquickjs::TOOL_NAME,
                tower_agent::rquickjs::tool_description()
                    .lines()
                    .next()
                    .unwrap_or_default()
            );
            println!("  （--codemode-session <name> 可把会话根持久化到 config 目录）");
        }
        #[cfg(not(feature = "rquickjs"))]
        println!("  （本构建未包含 codemode，`--codemode` 无效）");
    }
}

/// 按 pi 的工具选项算出本次会话启用的内置工具。
///
/// `--tools` 是白名单（替换默认全集），`--exclude-tools` 是黑名单，`--no-tools` /
/// `--no-builtin-tools` 直接清空；过滤作用在工具目录（静态 + JIT 统一解析结果）上。
fn select_filter(args: &CliArgs) -> session::ToolFilter {
    for name in args.tools.iter().chain(args.exclude_tools.iter()) {
        warn_unknown_tool(name);
    }
    session::ToolFilter {
        none: args.no_tools || args.no_builtin_tools,
        allow: args.tools.clone(),
        exclude: args.exclude_tools.clone(),
    }
}

/// `--tools` / `--exclude-tools` 里写了不存在的工具名时给出提示（pi 会忽略它们）。
fn warn_unknown_tool(name: &str) {
    if !name.is_empty() && !tower_agent::tools::DEFAULT_TOOL_NAMES.contains(&name) {
        eprintln!(
            "忽略未知工具：{name}（可用：{}）",
            tower_agent::tools::DEFAULT_TOOL_NAMES.join(", ")
        );
    }
}

/// 没显式给 `--provider` 时的 provider 选择（对齐 pi 的优先级）：
///
/// 1. 存储里的 `defaultProvider`（只有当它确实有凭据可用时才采纳）；
/// 2. provider 插件描述符的默认优先级；
/// 3. 第一个有存储凭据的 provider。
fn default_provider(
    snapshot: &store::StoreSnapshot,
    registry: &tower_agent::provider::ProviderRegistry,
) -> Option<String> {
    let configured = snapshot
        .default_provider
        .as_deref()
        .filter(|provider| {
            registry.descriptor(provider).is_some()
                && provider::resolve_api_key_for_provider(
                    registry,
                    provider,
                    None,
                    snapshot
                        .credential(provider)
                        .map(|credential| credential.api_key.as_str()),
                )
                .is_some()
        })
        .map(str::to_owned);
    configured
        .or_else(|| {
            provider::providers_with_env_credentials(registry)
                .into_iter()
                .next()
        })
        .or_else(|| {
            registry
                .descriptors()
                .into_iter()
                .find(|descriptor| snapshot.credential(&descriptor.id).is_some())
                .map(|descriptor| descriptor.id)
        })
}

/// 存储里的 `defaultModel`：只有 `defaultProvider` 与当前 provider 一致时才套用
/// （pi 把 `defaultProvider` / `defaultModel` 成对使用）。
fn default_model_for<'a>(provider: &str, snapshot: &'a store::StoreSnapshot) -> Option<&'a str> {
    if snapshot.default_provider.as_deref() == Some(provider) {
        snapshot.default_model.as_deref()
    } else {
        None
    }
}

/// 没有位置参数时从 stdin 读取提示词（便于管道使用）。
fn read_stdin_prompt() -> Option<String> {
    let mut buffer = String::new();
    if std::io::stdin().read_to_string(&mut buffer).is_err() {
        return None;
    }
    let trimmed = buffer.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// `--print`：跑一轮并把事件打成纯文本。
#[cfg(feature = "observability")]
fn init_observability(
    args: &CliArgs,
    interactive: bool,
) -> Option<tower_agent::observability::ObservabilityGuard> {
    use tower_agent::observability::{LogFormat, ObservabilityConfig, Sampling, init};

    let env_enabled = std::env::var_os("OTEL_EXPORTER_OTLP_ENDPOINT").is_some()
        || std::env::var_os("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT").is_some()
        || std::env::var_os("TOWER_AGENT_OBSERVABILITY").is_some();
    let enabled = args.observability
        || args.otel_endpoint.is_some()
        || args.otel_protocol.is_some()
        || args.otel_sampling.is_some()
        || args.otel_content
        || args.log_file.is_some()
        || args.log_filter.is_some()
        || args.log_format.is_some()
        || args.log_otlp
        || env_enabled;
    if !enabled {
        return None;
    }
    if std::env::var("OTEL_SDK_DISABLED")
        .is_ok_and(|value| matches!(value.trim(), "1" | "true" | "TRUE"))
    {
        return None;
    }

    let mut config = ObservabilityConfig::default();
    if let Some(endpoint) = args.otel_endpoint.clone() {
        config.endpoint = Some(endpoint);
    }
    config.otlp_enabled = config.endpoint.is_some();
    if let Some(protocol) = args.otel_protocol.as_deref() {
        match tower_agent::observability::Protocol::parse(protocol) {
            Some(protocol) => config.protocol = protocol,
            None => eprintln!("忽略未知 OTLP 协议：{protocol}（可用：http/protobuf / grpc）"),
        }
    }
    if let Some(ratio) = args.otel_sampling {
        config.sampling = if ratio >= 1.0 {
            Sampling::AlwaysOn
        } else if ratio <= 0.0 {
            Sampling::AlwaysOff
        } else {
            Sampling::ParentBased(ratio)
        };
    }
    if args.otel_content {
        config.content_capture = true;
    }
    if let Some(filter) = &args.log_filter {
        config.log.filter = filter.clone();
    }
    if let Some(format) = args.log_format.as_deref() {
        match LogFormat::parse(format) {
            Some(format) => config.log.format = format,
            None => eprintln!("忽略未知日志格式：{format}（可用：text / json）"),
        }
    }
    if let Some(path) = &args.log_file {
        config.log.file = Some(path.clone());
    } else if interactive && config.log.file.is_none() {
        config.log.file = Some(default_log_file());
    }
    if args.log_otlp {
        config.log.otlp = true;
    }
    config.log.max_files.get_or_insert(7);

    match init(config) {
        Ok(guard) => {
            tracing::info!(
                target: "tower_agent::cli",
                service = %std::env::var("OTEL_SERVICE_NAME").unwrap_or_else(|_| "tower-agent".to_owned()),
                "observability initialized"
            );
            Some(guard)
        }
        Err(error) => {
            eprintln!("可观测性初始化失败（继续运行）：{error}");
            None
        }
    }
}

#[cfg(feature = "observability")]
fn default_log_file() -> PathBuf {
    dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("tower-agent")
        .join("logs")
        .join("tower-agent.log")
}

fn run_print_blocking(
    session: &Session,
    prompt: String,
    runtime: &tokio::runtime::Runtime,
    shutdown: &ShutdownCoordinator,
) -> std::io::Result<()> {
    run_with_cli_shutdown(runtime, shutdown, async {
        session.load_persisted_mods().await;
        if let Some(notice) = session.load_dynamic_plugins().await.shell_notice() {
            eprintln!("{notice}");
        }
        session.prewarm_mods();
        let subscription = session.subscribe();
        let ask = session.ask(prompt);
        let (result, printed) =
            tokio::join!(ask, run_print(subscription, std::io::stdout().lock()));
        printed?;
        result.map_err(|error| std::io::Error::other(error.to_string()))
    })
}

/// 默认模式：跑一轮并交给 TUI 渲染（只读视图，`q`/`Esc`/`Ctrl+C` 退出）。
fn run_tui_blocking(
    session: &Arc<Session>,
    prompt: Option<String>,
    notice: Option<String>,
    runtime: &tokio::runtime::Runtime,
    shutdown: &ShutdownCoordinator,
) -> std::io::Result<()> {
    run_with_cli_shutdown(runtime, shutdown, async {
        run_tui(session, prompt, "tower-agent", notice).await
    })
}

fn run_with_cli_shutdown<F>(
    runtime: &tokio::runtime::Runtime,
    shutdown: &ShutdownCoordinator,
    operation: F,
) -> std::io::Result<()>
where
    F: Future<Output = std::io::Result<()>>,
{
    runtime.block_on(async {
        let coordinator = shutdown.clone();
        let operation = async {
            let _guard = coordinator
                .track_operation()
                .map_err(|error| std::io::Error::other(error.to_string()))?;
            operation.await
        };
        let shutdown_options = ShutdownOptions {
            grace_period: Duration::from_secs(30),
            cancellation_timeout: Duration::from_secs(5),
            hook_timeout: Duration::from_secs(5),
        };
        let drain = async {
            tokio::select! {
                _ = cli_shutdown_signal() => {
                    shutdown.begin_shutdown();
                }
                _ = shutdown.wait_for_shutdown_start() => {}
            }
            // 第一次信号之后继续监听：第二次信号把正常排空升级为强制取消，
            // 避免某个挂死的 turn / Hook 让进程只能等 SIGKILL。
            let escalation = {
                let shutdown = shutdown.clone();
                tokio::spawn(async move {
                    cli_shutdown_signal().await;
                    if shutdown.force_shutdown() {
                        eprintln!("收到第二次停机信号：跳过宽限期并强制取消在途操作。");
                    }
                })
            };
            let report = shutdown.shutdown_with(shutdown_options).await;
            escalation.abort();
            report
        };
        tokio::pin!(operation, drain);
        tokio::select! {
            result = &mut operation => {
                shutdown.begin_shutdown();
                let report = shutdown.shutdown_with(shutdown_options).await;
                log_shutdown_report(&report, false);
                result
            }
            report = &mut drain => {
                log_shutdown_report(&report, true);
                let message = if report.forced && report.remaining_operations > 0 {
                    "收到停机信号，CLI 到达停机上限并强制退出"
                } else if report.forced {
                    "收到停机信号，CLI 已强制取消在途操作并完成停机"
                } else {
                    "收到停机信号，CLI 已完成排空"
                };
                Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    message,
                ))
            }
        }
    })
}

async fn cli_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                result = tokio::signal::ctrl_c() => {
                    let _ = result;
                }
                _ = terminate.recv() => {}
            }
        } else {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn log_shutdown_report(report: &tower_agent::runtime::ShutdownReport, verbose: bool) {
    // 信号触发的停机在 stderr 输出一行阶段耗时，便于排查停机卡点；正常跑完的
    // 一次 CLI 调用保持安静，只在真的有问题时出声。
    if verbose || report.forced || report.remaining_operations > 0 || !report.hook_errors.is_empty()
    {
        eprintln!(
            "停机耗时：排空 {} ms，Hook {} ms（drained={}，forced={}）。",
            report.drain_duration.as_millis(),
            report.hooks_duration.as_millis(),
            report.drained,
            report.forced
        );
    }
    if report.forced {
        eprintln!("已触发强制取消（宽限期耗尽或收到第二次停机信号）。");
    }
    if report.remaining_operations > 0 {
        eprintln!(
            "停机结束时仍有 {} 个操作未完成。",
            report.remaining_operations
        );
    }
    for error in &report.hook_errors {
        eprintln!("停机 Hook 失败：{error}");
    }
}

/// 构造 CLI 使用的 tokio runtime。
///
/// 用多线程：给「主任务（turn / TUI）」和「动态插件宿主回调的派发任务」留并行头寸，
/// 避免一段没有 `.await` 的 CPU 工作把派发拖住（通道桥下不会死锁，只是延迟）。
/// worker 数由 `TPA_WORKERS` 覆盖，默认取 `std::thread::available_parallelism()`。
fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_count())
        .enable_all()
        .build()
}

/// worker 线程数：`TPA_WORKERS`（正整数）优先，否则用可用并行度。
fn worker_count() -> usize {
    parse_workers(std::env::var("TPA_WORKERS").ok().as_deref()).unwrap_or_else(default_workers)
}

/// 解析 `TPA_WORKERS`：只接受正整数，其余（含 0、非法值）返回 `None`。
fn parse_workers(value: Option<&str>) -> Option<usize> {
    value
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|count| *count > 0)
}

/// 默认 worker 数：可用并行度（取不到时退化为 1）。
fn default_workers() -> usize {
    std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::write_event;

    #[tokio::test]
    async fn workspace_mounts_are_visible_to_vfs() {
        let root = tempfile::tempdir().expect("temp dir");
        let data = root.path().join("data");
        std::fs::create_dir_all(&data).expect("data dir");
        std::fs::write(data.join("note.txt"), "mounted").expect("note");
        let workspace = build_workspace(root.path(), &["data:/data:ro".to_owned()])
            .expect("build workspace with mount");
        let note = workspace.resolve("/data/note.txt").expect("path");
        assert_eq!(workspace.read(&note).await.expect("read"), b"mounted");
    }

    #[test]
    fn worker_count_parses_overrides() {
        assert_eq!(parse_workers(Some("4")), Some(4));
        assert_eq!(parse_workers(Some(" 8 ")), Some(8));
        assert_eq!(parse_workers(Some("0")), None, "0 不是合法 worker 数");
        assert_eq!(parse_workers(Some("-1")), None);
        assert_eq!(parse_workers(Some("abc")), None);
        assert_eq!(parse_workers(None), None);
        assert!(default_workers() >= 1);
    }

    #[test]
    fn stdin_prompt_reader_is_available() {
        // 这个测试进程的 stdin 在 cargo test 下通常是空/非 TTY，两种结果都合法；
        // 关键是调用不会 panic。
        let _ = read_stdin_prompt();
    }

    #[test]
    fn cli_shutdown_runs_registered_hooks_after_normal_operation() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Hook(Arc<AtomicUsize>);

        impl tower_agent::runtime::ShutdownHook for Hook {
            fn shutdown(&self) -> futures_util::future::BoxFuture<'static, Result<(), String>> {
                let calls = Arc::clone(&self.0);
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            }
        }

        let runtime = runtime().expect("runtime");
        let shutdown = ShutdownCoordinator::new();
        let calls = Arc::new(AtomicUsize::new(0));
        shutdown
            .register_hook("test", Arc::new(Hook(Arc::clone(&calls))))
            .expect("register hook");
        run_with_cli_shutdown(&runtime, &shutdown, async { Ok(()) }).expect("graceful shutdown");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            shutdown.state(),
            tower_agent::runtime::ShutdownState::Stopped
        );
    }

    #[test]
    fn print_renderer_formats_core_events() {
        use tower_agent::runtime::{AgentEvent, AgentMessage};
        let mut out: Vec<u8> = Vec::new();
        write_event(
            &mut out,
            &AgentEvent::MessageEnd {
                message: AgentMessage::Message(tower_agent::provider::Message::User(
                    tower_agent::provider::UserMessage {
                        content: tower_agent::provider::UserContent::Text("你好".into()),
                        timestamp: 0,
                    },
                )),
            },
        )
        .expect("write succeeds");
        assert_eq!(String::from_utf8(out).expect("utf-8"), "[user] 你好\n");
    }
}
