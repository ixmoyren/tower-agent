//! 工具集的端到端测试：命令语义 + 它们确实跑在 `Workspace` 之上。

use std::sync::Arc;

use tempfile::TempDir;
use tower_agent_command::{CommandOutput, Registry, Toolbox, coreutils};
use tower_agent_vfs::{
    Mount, MountMode, StdFsBackend, VfsPath, Workspace, WorkspaceBuilder, WorkspaceId,
    WorkspaceQuota,
};

fn workspace() -> (TempDir, Toolbox) {
    let dir = tempfile::tempdir().expect("temp dir");
    let workspace = Workspace::local(dir.path()).expect("workspace");
    (dir, Toolbox::new(workspace))
}

async fn write(toolbox: &Toolbox, path: &str, data: &str) {
    if let Some((parent, _)) = path.rsplit_once('/') {
        if !parent.is_empty() {
            let args = vec!["-p".to_owned(), parent.to_owned()];
            toolbox
                .exec("mkdir", &args, b"", None)
                .await
                .expect("mkdir -p");
        }
    }
    toolbox
        .workspace()
        .write(&VfsPath::parse(path).unwrap(), data.as_bytes())
        .await
        .expect("write");
}

async fn read(toolbox: &Toolbox, path: &str) -> String {
    String::from_utf8(
        toolbox
            .workspace()
            .read(&VfsPath::parse(path).unwrap())
            .await
            .expect("read"),
    )
    .expect("utf8")
}

async fn run(toolbox: &Toolbox, name: &str, args: &[&str]) -> CommandOutput {
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    toolbox.exec(name, &args, b"", None).await.expect("exec")
}

fn stdout(output: &CommandOutput) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[tokio::test]
async fn registry_exposes_the_documented_commands() {
    let registry = coreutils();
    let names = registry.names();
    for expected in ["cat", "grep", "sed", "find", "ls", "cp", "mv"] {
        assert!(registry.contains(expected), "missing `{expected}`");
    }
    for name in tower_agent_command::builtin_names() {
        assert!(names.contains(name), "`{name}` not registered");
    }
}

#[tokio::test]
async fn unknown_command_is_127() {
    let (_dir, toolbox) = workspace();
    let output = run(&toolbox, "nope", &[]).await;
    assert_eq!(output.code, 127);
    assert!(String::from_utf8_lossy(&output.stderr).contains("command not found"));
}

#[tokio::test]
async fn text_commands_read_and_slice() {
    let (_dir, toolbox) = workspace();
    write(&toolbox, "/notes.txt", "one\ntwo\nthree\nfour\n").await;

    assert_eq!(
        stdout(&run(&toolbox, "cat", &["notes.txt"]).await),
        "one\ntwo\nthree\nfour\n"
    );
    assert_eq!(
        stdout(&run(&toolbox, "head", &["-n", "2", "notes.txt"]).await),
        "one\ntwo\n"
    );
    assert_eq!(
        stdout(&run(&toolbox, "tail", &["-n", "2", "notes.txt"]).await),
        "three\nfour\n"
    );

    let wc = stdout(&run(&toolbox, "wc", &["-l", "notes.txt"]).await);
    assert_eq!(wc.trim(), "4 notes.txt");

    let numbered = stdout(&run(&toolbox, "cat", &["-n", "notes.txt"]).await);
    assert!(numbered.contains("1\tone"), "{numbered}");
}

#[tokio::test]
async fn grep_marks_line_numbers_and_supports_recursion() {
    let (_dir, toolbox) = workspace();
    write(&toolbox, "/src/main.rs", "fn main() {}\n// TODO: fix\n").await;
    write(&toolbox, "/src/lib.rs", "// TODO: docs\n").await;

    let direct = run(&toolbox, "grep", &["-n", "TODO", "src/main.rs"]).await;
    assert_eq!(direct.code, 0);
    assert_eq!(stdout(&direct), "2:// TODO: fix\n");

    let recursive = run(&toolbox, "grep", &["-r", "-n", "TODO", "src"]).await;
    let text = stdout(&recursive);
    assert!(text.contains("src/lib.rs:1:// TODO: docs"), "{text}");
    assert!(text.contains("src/main.rs:2:// TODO: fix"), "{text}");

    let missing = run(&toolbox, "grep", &["absent", "src/main.rs"]).await;
    assert_eq!(missing.code, 1, "grep exits 1 when nothing matches");
}

#[tokio::test]
async fn find_filters_by_name_and_type() {
    let (_dir, toolbox) = workspace();
    write(&toolbox, "/a/one.rs", "").await;
    write(&toolbox, "/a/two.txt", "").await;
    write(&toolbox, "/a/nested/three.rs", "").await;

    let found = stdout(&run(&toolbox, "find", &["a", "-name", "*.rs"]).await);
    let mut lines: Vec<&str> = found.lines().collect();
    lines.sort_unstable();
    assert_eq!(lines, ["a/nested/three.rs", "a/one.rs"]);

    let dirs = stdout(&run(&toolbox, "find", &["a", "-type", "d"]).await);
    let mut lines: Vec<&str> = dirs.lines().collect();
    lines.sort_unstable();
    assert_eq!(lines, ["a/nested"]);
}

#[tokio::test]
async fn sed_substitutes_with_backreferences() {
    let (_dir, toolbox) = workspace();
    write(&toolbox, "/v.txt", "version=1.2.3\n").await;
    let output = run(&toolbox, "sed", &["s/version=([0-9.]+)/v:\\1/", "v.txt"]).await;
    assert_eq!(stdout(&output), "v:1.2.3\n");
}

#[tokio::test]
async fn mutation_commands_go_through_the_workspace() {
    let (_dir, toolbox) = workspace();
    assert_eq!(run(&toolbox, "mkdir", &["-p", "a/b/c"]).await.code, 0);
    write(&toolbox, "/a/b/c/file.txt", "hello\n").await;

    assert_eq!(
        run(&toolbox, "cp", &["a/b/c/file.txt", "a/copy.txt"])
            .await
            .code,
        0
    );
    assert_eq!(read(&toolbox, "/a/copy.txt").await, "hello\n");

    assert_eq!(
        run(&toolbox, "mv", &["a/copy.txt", "a/moved.txt"])
            .await
            .code,
        0
    );
    assert_eq!(read(&toolbox, "/a/moved.txt").await, "hello\n");

    let ls = stdout(&run(&toolbox, "ls", &["a"]).await);
    assert!(ls.contains("moved.txt"), "{ls}");

    assert_eq!(run(&toolbox, "rm", &["-r", "a/b"]).await.code, 0);
    assert!(run(&toolbox, "ls", &["a/b"]).await.code != 0);
}

#[tokio::test]
async fn rm_refuses_directories_without_recursion() {
    let (_dir, toolbox) = workspace();
    write(&toolbox, "/keep/file.txt", "").await;
    let output = run(&toolbox, "rm", &["keep"]).await;
    assert_ne!(output.code, 0);
    assert!(String::from_utf8_lossy(&output.stderr).contains("Is a directory"));
    assert_eq!(read(&toolbox, "/keep/file.txt").await, "");
}

#[tokio::test]
async fn sort_uniq_and_cut_pipeline() {
    let (_dir, toolbox) = workspace();
    write(&toolbox, "/rows.csv", "b,2\na,1\nb,2\n").await;

    let sorted = stdout(&run(&toolbox, "sort", &["rows.csv"]).await);
    assert_eq!(sorted, "a,1\nb,2\nb,2\n");

    let unique = stdout(&run(&toolbox, "uniq", &["rows.csv"]).await);
    assert_eq!(unique, "b,2\na,1\nb,2\n");

    let cut = stdout(&run(&toolbox, "cut", &["-d", ",", "-f", "1", "rows.csv"]).await);
    assert_eq!(cut, "b\na\nb\n");
}

#[tokio::test]
async fn test_command_reports_existence() {
    let (_dir, toolbox) = workspace();
    write(&toolbox, "/present.txt", "x").await;
    assert_eq!(run(&toolbox, "test", &["-f", "present.txt"]).await.code, 0);
    assert_eq!(run(&toolbox, "test", &["-d", "present.txt"]).await.code, 1);
    assert_eq!(run(&toolbox, "test", &["-e", "absent.txt"]).await.code, 1);
}

#[tokio::test]
async fn workspace_quota_is_enforced_by_tools() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().canonicalize().expect("canonical root");
    let workspace = WorkspaceBuilder::new(WorkspaceId::from_path(&root))
        .add_mount(
            Mount::from_backend(
                VfsPath::root(),
                Arc::new(StdFsBackend::new(root.clone())),
                MountMode::ReadWrite,
            )
            .with_host_root(root.clone()),
        )
        .expect("mount")
        .host_root(&root)
        .quota(WorkspaceQuota {
            max_write_bytes: Some(8),
            max_total_bytes: Some(8),
        })
        .build()
        .expect("workspace");
    let toolbox = Toolbox::new(workspace);
    let output = toolbox
        .exec("tee", &["big.txt".to_owned()], b"0123456789", None)
        .await
        .expect("exec");
    assert_ne!(output.code, 0, "quota should reject the write");
    assert!(String::from_utf8_lossy(&output.stderr).contains("No space left on device"));
}

#[tokio::test]
async fn read_only_mounts_reject_writes() {
    let root = tempfile::tempdir().expect("root");
    let shared = tempfile::tempdir().expect("shared");
    let workspace = Workspace::local(root.path()).expect("workspace");
    workspace
        .mount_host(
            shared.path(),
            VfsPath::parse("/shared").unwrap(),
            MountMode::ReadOnly,
        )
        .expect("mount");
    let toolbox = Toolbox::new(workspace);

    let output = toolbox
        .exec("mkdir", &["shared/new".to_owned()], b"", None)
        .await
        .expect("exec");
    assert_ne!(output.code, 0);
    assert!(String::from_utf8_lossy(&output.stderr).contains("Permission denied"));
}

#[tokio::test]
async fn custom_registry_limits_the_surface() {
    let dir = tempfile::tempdir().expect("temp dir");
    let workspace = Workspace::local(dir.path()).expect("workspace");
    let registry = Arc::new(
        Registry::new().register_shared(tower_agent_command::command("pwd").expect("pwd command")),
    );
    let toolbox = Toolbox::with_registry(workspace, registry);

    assert!(
        toolbox
            .exec("pwd", &[], b"", None)
            .await
            .expect("pwd")
            .is_success()
    );
    assert_eq!(
        toolbox.exec("rm", &[], b"", None).await.expect("rm").code,
        127
    );
}

#[tokio::test]
async fn recursive_search_honours_gitignore() {
    let (_dir, toolbox) = workspace();
    write(&toolbox, "/.gitignore", "target/\n*.log\n!keep.log\n").await;
    write(&toolbox, "/src/main.rs", "// TODO: real\n").await;
    write(&toolbox, "/target/build.rs", "// TODO: generated\n").await;
    write(&toolbox, "/debug.log", "TODO: noisy\n").await;
    write(&toolbox, "/keep.log", "TODO: wanted\n").await;

    // grep -r 默认跳过被忽略的路径（与 agent 工具面一致）。
    let found = run(&toolbox, "grep", &["-r", "-n", "TODO", "."]).await;
    let text = stdout(&found);
    assert!(text.contains("src/main.rs:1:// TODO: real"), "{text}");
    assert!(text.contains("keep.log:1:TODO: wanted"), "{text}");
    assert!(
        !text.contains("target/build.rs"),
        "target/ 应被 .gitignore 跳过：{text}"
    );
    assert!(
        !text.contains("debug.log"),
        "*.log 应被 .gitignore 跳过：{text}"
    );

    // `--no-ignore` 恢复全量；显式文件参数不受影响。
    let all = stdout(&run(&toolbox, "grep", &["-r", "-n", "--no-ignore", "TODO", "."]).await);
    assert!(all.contains("target/build.rs"), "{all}");
    assert!(all.contains("debug.log"), "{all}");
    let explicit = run(&toolbox, "grep", &["TODO", "debug.log"]).await;
    assert_eq!(explicit.code, 0, "显式文件参数不该被 .gitignore 过滤");

    // find 同样遵守。
    let listed = stdout(&run(&toolbox, "find", &[".", "-name", "*.rs"]).await);
    assert!(listed.contains("src/main.rs"), "{listed}");
    assert!(!listed.contains("target/build.rs"), "{listed}");
    let listed_all = stdout(&run(&toolbox, "find", &[".", "-name", "*.rs", "--no-ignore"]).await);
    assert!(listed_all.contains("target/build.rs"), "{listed_all}");
}

#[tokio::test]
async fn posix_error_text_is_shared_with_the_vfs_enum() {
    let (_dir, toolbox) = workspace();
    let output = run(&toolbox, "cat", &["missing.txt"]).await;
    assert_eq!(output.code, 1);
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "cat: /missing.txt: No such file or directory\n"
    );
}
