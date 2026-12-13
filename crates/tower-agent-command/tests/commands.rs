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
    // 反向：注册表里的每个命令都必须出现在 names()（否则 guest 拿不到它）。
    assert_eq!(
        tower_agent_command::builtin_names(),
        registry.names().as_slice(),
        "builtin_names() 与注册表漂移"
    );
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

#[tokio::test]
async fn new_text_commands() {
    let (_dir, toolbox) = workspace();
    write(&toolbox, "/lines.txt", "a\nb\nc\n").await;

    assert_eq!(
        stdout(&run(&toolbox, "tac", &["lines.txt"]).await),
        "c\nb\na\n"
    );
    let numbered = stdout(&run(&toolbox, "nl", &["lines.txt"]).await);
    assert!(numbered.contains("     1\ta"), "{numbered}");

    write(&toolbox, "/wide.txt", "abcdefgh\n").await;
    assert_eq!(
        stdout(&run(&toolbox, "fold", &["-w", "3", "wide.txt"]).await),
        "abc\ndef\ngh\n"
    );

    write(&toolbox, "/tabs.txt", "a\tb\n").await;
    let expanded = stdout(&run(&toolbox, "expand", &["tabs.txt"]).await);
    assert_eq!(expanded, "a       b\n");
    let unexpanded = stdout(&run(&toolbox, "unexpand", &["tabs.txt"]).await);
    assert_eq!(unexpanded, "a\tb\n");

    write(&toolbox, "/l.txt", "1\n2\n").await;
    write(&toolbox, "/r.txt", "1\n3\n").await;
    // GNU comm：共同行属于第 3 列，前缀两个 tab。
    assert_eq!(
        stdout(&run(&toolbox, "comm", &["l.txt", "r.txt"]).await),
        "\t\t1\n2\n\t3\n"
    );
    // `-12` 只留第 3 列（共同行）。
    assert_eq!(
        stdout(&run(&toolbox, "comm", &["-12", "l.txt", "r.txt"]).await),
        "1\n"
    );

    let pasted = stdout(&run(&toolbox, "paste", &["l.txt", "r.txt"]).await);
    assert_eq!(pasted, "1\t1\n2\t3\n");

    assert_eq!(
        stdout(&run(&toolbox, "factor", &["12"]).await),
        "12: 2 2 3\n"
    );
    assert!(stdout(&run(&toolbox, "shuf", &["-n", "1", "lines.txt"]).await).ends_with('\n'));
}

#[tokio::test]
async fn base64_and_checksums_round_trip() {
    let (_dir, toolbox) = workspace();
    write(&toolbox, "/hello.txt", "hi\n").await;

    let encoded = stdout(&run(&toolbox, "base64", &["hello.txt"]).await);
    assert_eq!(encoded, "aGkK\n");
    let decoded = toolbox
        .exec("base64", &["-d".to_owned()], encoded.as_bytes(), None)
        .await
        .expect("exec");
    assert_eq!(decoded.stdout, b"hi\n");

    let digest = stdout(&run(&toolbox, "sha256sum", &["hello.txt"]).await);
    assert!(digest.starts_with("98ea6e4f216f2fb4b69fff9b3a44842c38686ca685f3f55dc48c5d3fb1107be4"));
}

#[tokio::test]
async fn split_and_mktemp_write_into_the_workspace() {
    let (_dir, toolbox) = workspace();
    write(&toolbox, "/big.txt", "a\nb\nc\n").await;

    assert_eq!(
        run(&toolbox, "split", &["-l", "2", "big.txt", "part"])
            .await
            .code,
        0
    );
    assert_eq!(read(&toolbox, "/partaa").await, "a\nb\n");
    assert_eq!(read(&toolbox, "/partab").await, "c\n");

    let created = stdout(&run(&toolbox, "mktemp", &[]).await)
        .trim()
        .to_owned();
    assert!(created.starts_with("tmp."), "{created}");
    let listed = stdout(&run(&toolbox, "ls", &["."]).await);
    assert!(listed.contains(created.trim_start_matches('/')), "{listed}");

    let dir = stdout(&run(&toolbox, "mktemp", &["-d", "dXXXXXX"]).await)
        .trim()
        .to_owned();
    assert!(run(&toolbox, "test", &["-d", &dir]).await.is_success());
}

#[tokio::test]
async fn realpath_readlink_and_unlink() {
    let (_dir, toolbox) = workspace();
    write(&toolbox, "/a.txt", "x").await;

    assert_eq!(
        stdout(&run(&toolbox, "realpath", &["a.txt"]).await),
        "/a.txt\n"
    );
    let missing = run(&toolbox, "realpath", &["nope.txt"]).await;
    assert_eq!(missing.code, 1);

    assert_eq!(
        run(&toolbox, "ln", &["-s", "/a.txt", "/link.txt"])
            .await
            .code,
        0
    );
    assert_eq!(
        stdout(&run(&toolbox, "readlink", &["link.txt"]).await),
        "a.txt\n"
    );
    assert_eq!(
        stdout(&run(&toolbox, "realpath", &["link.txt"]).await),
        "/a.txt\n"
    );

    assert_eq!(run(&toolbox, "unlink", &["link.txt"]).await.code, 0);
    assert!(!run(&toolbox, "ls", &["link.txt"]).await.is_success());
    let on_dir = run(&toolbox, "unlink", &["."]).await;
    assert_ne!(on_dir.code, 0);
}

#[tokio::test]
async fn expr_evaluates_arithmetic_and_comparisons() {
    let (_dir, toolbox) = workspace();
    assert_eq!(
        stdout(&run(&toolbox, "expr", &["1", "+", "2", "*", "3"]).await),
        "7\n"
    );
    assert_eq!(
        stdout(&run(&toolbox, "expr", &["(", "1", "+", "2", ")", "*", "3"]).await),
        "9\n"
    );
    assert_eq!(run(&toolbox, "expr", &["1", "=", "2"]).await.code, 1);
    assert_eq!(
        stdout(&run(&toolbox, "expr", &["2", ">", "1"]).await),
        "1\n"
    );
    let div0 = run(&toolbox, "expr", &["1", "/", "0"]).await;
    assert_ne!(div0.code, 0);
    assert!(String::from_utf8_lossy(&div0.stderr).contains("division by zero"));
}

#[tokio::test]
async fn added_options_work() {
    let (_dir, toolbox) = workspace();
    write(&toolbox, "/f.txt", "alpha\nbeta\n").await;

    // head/tail -c
    assert_eq!(
        stdout(&run(&toolbox, "head", &["-c", "3", "f.txt"]).await),
        "alp"
    );
    assert_eq!(
        stdout(&run(&toolbox, "tail", &["-c", "4", "f.txt"]).await),
        "eta\n"
    );
    // wc -m
    assert_eq!(
        stdout(&run(&toolbox, "wc", &["-m", "f.txt"]).await).trim(),
        "11 f.txt"
    );
    // cut -c
    assert_eq!(
        stdout(&run(&toolbox, "cut", &["-c", "1-3", "f.txt"]).await),
        "alp\nbet\n"
    );
    // grep -o：alpha 里有两个 a，beta 里一个。
    let matched = stdout(&run(&toolbox, "grep", &["-o", "a", "f.txt"]).await);
    assert_eq!(matched, "a\na\na\n");
    // sed -i
    assert_eq!(
        run(&toolbox, "sed", &["-i", "s/alpha/ALPHA/", "f.txt"])
            .await
            .code,
        0
    );
    assert_eq!(read(&toolbox, "/f.txt").await, "ALPHA\nbeta\n");
}

#[tokio::test]
async fn data_commands() {
    let (_dir, toolbox) = workspace();
    write(&toolbox, "/bin.dat", "abc\0\n").await;

    // od：默认八进制 2 字节字 / -c / -tx1
    let octal = stdout(&run(&toolbox, "od", &["bin.dat"]).await);
    assert!(octal.contains("061141"), "{octal}");
    let chars = stdout(&run(&toolbox, "od", &["-c", "bin.dat"]).await);
    assert!(chars.contains(" a   b   c  \\0  \\n"), "{chars}");
    let hex = stdout(&run(&toolbox, "od", &["-An", "-t", "x1", "bin.dat"]).await);
    assert!(hex.contains("61 62 63 00 0a"), "{hex}");

    // join
    write(&toolbox, "/j1.txt", "a 1\nb 2\n").await;
    write(&toolbox, "/j2.txt", "a X\nc Y\n").await;
    assert_eq!(
        stdout(&run(&toolbox, "join", &["j1.txt", "j2.txt"]).await),
        "a 1 X\n"
    );
    let outer = stdout(
        &run(
            &toolbox,
            "join",
            &["-a", "1", "-a", "2", "j1.txt", "j2.txt"],
        )
        .await,
    );
    assert!(outer.contains("b 2"), "{outer}");
    assert!(outer.contains("c Y"), "{outer}");

    // tsort
    write(&toolbox, "/deps.txt", "b a\nc b\n").await;
    assert_eq!(
        stdout(&run(&toolbox, "tsort", &["deps.txt"]).await),
        "c\nb\na\n"
    );
    write(&toolbox, "/loop.txt", "a b\nb a\n").await;
    assert_ne!(run(&toolbox, "tsort", &["loop.txt"]).await.code, 0);

    // numfmt
    assert_eq!(
        stdout(&run(&toolbox, "numfmt", &["--to=si", "1500"]).await),
        "1.5K\n"
    );
    assert_eq!(
        stdout(&run(&toolbox, "numfmt", &["--to=iec", "2048"]).await),
        "2K\n"
    );
    assert_eq!(
        stdout(&run(&toolbox, "numfmt", &["--from=iec", "--to=si", "2K"]).await),
        "2.0K\n"
    );

    // cksum 定值（POSIX，与 GNU cksum 输出一致）
    write(&toolbox, "/hi.txt", "hi\n").await;
    assert_eq!(
        stdout(&run(&toolbox, "cksum", &["hi.txt"]).await),
        "1479881546 3 hi.txt\n"
    );

    // 摘要
    let md5 = stdout(&run(&toolbox, "md5sum", &["hi.txt"]).await);
    assert!(md5.starts_with("764efa883dda1e11db47671c4a3bbd9e"), "{md5}");
    let sha1 = stdout(&run(&toolbox, "sha1sum", &["hi.txt"]).await);
    assert!(
        sha1.starts_with("55ca6286e3e4f4fba5d0448333fa99fc5a404a73"),
        "{sha1}"
    );
    let b2 = stdout(&run(&toolbox, "b2sum", &["hi.txt"]).await);
    assert!(b2.starts_with("7ea59e7a000ec003846b6607dfd5f921"), "{b2}");

    // date（固定 epoch，避免时区/时钟依赖）
    assert_eq!(
        stdout(&run(&toolbox, "date", &["-u", "-d", "@0", "+%Y-%m-%d %H:%M:%S"]).await),
        "1970-01-01 00:00:00\n"
    );
    assert_eq!(
        stdout(&run(&toolbox, "date", &["-d", "@1700000000", "+%F"]).await),
        "2023-11-14\n"
    );
    assert_eq!(
        stdout(&run(&toolbox, "date", &["-d", "@0", "+%a %j"]).await),
        "Thu 001\n"
    );

    // yes 受输出上限约束（不会无限写）
    let capped = toolbox
        .exec_with_timeout(
            "yes",
            &[],
            b"",
            None,
            Some(std::time::Duration::from_secs(5)),
        )
        .await
        .expect("exec");
    assert!(!capped.stdout.is_empty());
    assert!(capped.stdout.len() <= tower_agent_command::DEFAULT_MAX_OUTPUT);
    // 只由 `y\n` 组成，且正好在输出上限内停下（不会无限写）。
    assert_eq!(capped.stdout.len() % 2, 0);
    assert!(capped.stdout.chunks(2).all(|pair| pair == b"y\n"));
}

#[tokio::test]
async fn grep_context_and_matchers() {
    let (_dir, toolbox) = workspace();
    write(
        &toolbox,
        "/ctx.txt",
        "one\ntwo hit\nthree\nfour\nfive hit\nsix\n",
    )
    .await;

    // 组之间用 `--` 分隔（GNU grep 语义）。
    let after = stdout(&run(&toolbox, "grep", &["-A", "1", "hit", "ctx.txt"]).await);
    assert_eq!(after, "two hit\nthree\n--\nfive hit\nsix\n");

    let before = stdout(&run(&toolbox, "grep", &["-B", "1", "-n", "hit", "ctx.txt"]).await);
    assert_eq!(before, "1-one\n2:two hit\n--\n4-four\n5:five hit\n");

    let lines = stdout(&run(&toolbox, "grep", &["-x", "three", "ctx.txt"]).await);
    assert_eq!(lines, "three\n");

    let word = run(&toolbox, "grep", &["-w", "on", "ctx.txt"]).await;
    assert_eq!(word.code, 1, "-w 不应匹配 one");
    let word_ok = run(&toolbox, "grep", &["-w", "one", "ctx.txt"]).await;
    assert_eq!(word_ok.code, 0);
}

#[tokio::test]
async fn sort_keys_and_ls_rm_cp_head_options() {
    let (_dir, toolbox) = workspace();
    write(&toolbox, "/data.tsv", "b 2\na 1\nc 3\n").await;

    let by_first = stdout(&run(&toolbox, "sort", &["-k", "1,1", "data.tsv"]).await);
    assert_eq!(by_first, "a 1\nb 2\nc 3\n");
    let by_second_desc = stdout(&run(&toolbox, "sort", &["-k", "2,2", "-r", "data.tsv"]).await);
    assert_eq!(by_second_desc, "c 3\nb 2\na 1\n");

    write(&toolbox, "/case.txt", "B\na\nC\n").await;
    assert_eq!(
        stdout(&run(&toolbox, "sort", &["-f", "case.txt"]).await),
        "a\nB\nC\n"
    );

    write(&toolbox, "/sizes.txt", "1K\n900\n2K\n").await;
    assert_eq!(
        stdout(&run(&toolbox, "sort", &["-h", "sizes.txt"]).await),
        "900\n1K\n2K\n"
    );

    // ls -d / -h
    let dirs_only = stdout(&run(&toolbox, "ls", &["-d", "data.tsv"]).await);
    assert_eq!(dirs_only, "data.tsv\n");
    write(&toolbox, "/big.bin", &"x".repeat(2048)).await;
    let human = stdout(&run(&toolbox, "ls", &["-l", "-h", "big.bin"]).await);
    assert!(human.contains("2.0K"), "{human}");

    // rm -d
    assert_eq!(run(&toolbox, "mkdir", &["emptydir"]).await.code, 0);
    assert_eq!(run(&toolbox, "rm", &["-d", "emptydir"]).await.code, 0);
    assert_eq!(run(&toolbox, "mkdir", &["full"]).await.code, 0);
    write(&toolbox, "/full/x", "1").await;
    assert_ne!(run(&toolbox, "rm", &["-d", "full"]).await.code, 0);

    // cp -n
    write(&toolbox, "/src.txt", "new").await;
    write(&toolbox, "/dst.txt", "old").await;
    assert_eq!(
        run(&toolbox, "cp", &["-n", "src.txt", "dst.txt"])
            .await
            .code,
        0
    );
    assert_eq!(read(&toolbox, "/dst.txt").await, "old");

    // head -n -N
    write(&toolbox, "/five.txt", "1\n2\n3\n4\n5\n").await;
    assert_eq!(
        stdout(&run(&toolbox, "head", &["-n", "-2", "five.txt"]).await),
        "1\n2\n3\n"
    );
}
