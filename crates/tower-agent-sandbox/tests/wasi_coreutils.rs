//! 端到端：wasip2 coreutils 组件通过 WASI 直接读写 `Workspace`。

#![cfg(feature = "wasi")]

use std::time::Duration;

use tower_agent_vfs::{VfsPath, Workspace};
use tower_agent_sandbox::wasi::{CommandResult, VfsCommandSandbox, VfsSandboxOptions};

const COREUTILS: &[u8] =
    include_bytes!("assets/coreutils.wasm");

fn sandbox() -> VfsCommandSandbox {
    VfsCommandSandbox::new(
        COREUTILS,
        VfsSandboxOptions {
            timeout: Some(Duration::from_secs(30)),
            ..VfsSandboxOptions::default()
        },
    )
    .expect("compile coreutils component")
}

async fn run(sandbox: &VfsCommandSandbox, workspace: &Workspace, args: &[&str]) -> CommandResult {
    let argv: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    sandbox
        .run(workspace, &argv, &[], Vec::new(), None)
        .await
        .unwrap_or_else(|error| panic!("run {args:?}: {error}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coreutils_reads_and_writes_the_workspace_vfs() {
    let workspace = Workspace::memory().unwrap();
    workspace
        .write(&workspace.resolve("hello.txt").unwrap(), b"hi\n")
        .await
        .unwrap();
    let sandbox = sandbox();

    // 读：cat 走 wasi:filesystem → WorkspaceStorage。
    let out = run(&sandbox, &workspace, &["cat", "/hello.txt"]).await;
    assert_eq!(out.code, 0, "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.stdout, b"hi\n");

    // 列目录：挂载点与文件都应可见。
    let out = run(&sandbox, &workspace, &["ls", "/"]).await;
    assert_eq!(out.code, 0);
    let listing = String::from_utf8_lossy(&out.stdout);
    assert!(listing.contains("hello.txt"), "ls output: {listing}");

    // 写：mkdir + cp 落在 Workspace 上。
    let out = run(&sandbox, &workspace, &["mkdir", "/d"]).await;
    assert_eq!(out.code, 0, "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        workspace
            .stat(&VfsPath::parse("/d").unwrap())
            .await
            .unwrap()
            .kind,
        tower_agent_vfs::VfsKind::Directory
    );

    let out = run(&sandbox, &workspace, &["cp", "/hello.txt", "/copy.txt"]).await;
    assert_eq!(out.code, 0, "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        workspace.read(&VfsPath::parse("/copy.txt").unwrap()).await.unwrap(),
        b"hi\n"
    );

    // 删：rm 之后 Workspace 里也消失。
    let out = run(&sandbox, &workspace, &["rm", "/copy.txt"]).await;
    assert_eq!(out.code, 0, "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(matches!(
        workspace.stat(&VfsPath::parse("/copy.txt").unwrap()).await,
        Err(tower_agent_vfs::VfsError::NotFound(_))
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coreutils_cannot_escape_the_workspace() {
    let workspace = Workspace::memory().unwrap();
    let sandbox = sandbox();

    // 绝对宿主路径不在 preopen 里：WASI 应拒绝。
    let out = run(&sandbox, &workspace, &["cat", "/etc/passwd"]).await;
    assert_ne!(out.code, 0, "guests must not see host /etc/passwd");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("root:"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coreutils_symlinks_go_through_the_workspace() {
    // 本地（StdFs）工作区才有真正的符号链接；`Workspace::symlink` 负责包含性检查
    // 并把链接内容存成相对形式。
    let dir = tempfile::tempdir().expect("temp dir");
    let workspace = Workspace::local(dir.path()).expect("workspace");
    workspace
        .write(&workspace.resolve("target.txt").unwrap(), b"hi\n")
        .await
        .unwrap();
    let sandbox = sandbox();

    let out = run(&sandbox, &workspace, &["ln", "-s", "/target.txt", "/link.txt"]).await;
    assert_eq!(out.code, 0, "stderr: {}", String::from_utf8_lossy(&out.stderr));

    let out = run(&sandbox, &workspace, &["readlink", "/link.txt"]).await;
    assert_eq!(out.code, 0, "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "target.txt");

    assert_eq!(
        workspace
            .read_link(&VfsPath::parse("/link.txt").unwrap())
            .await
            .unwrap(),
        "target.txt"
    );
}
