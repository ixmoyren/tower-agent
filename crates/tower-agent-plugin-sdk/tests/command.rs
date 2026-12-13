//! `command` feature：命令集能力（隐式依赖 `vfs`）。
#![cfg(feature = "command")]

use tower_agent_plugin_sdk::command::{Toolbox, builtin_names, coreutils};
// 用 `crate::vfs` 的类型，说明 `command` 隐含 `vfs`（关掉 vfs 时这里编译不过）。
use tower_agent_plugin_sdk::vfs::{VfsPath, Workspace};

#[tokio::test]
async fn command_capability_runs_on_a_workspace() {
    let workspace = Workspace::memory().expect("memory workspace");
    workspace
        .write(&VfsPath::parse("/a.txt").unwrap(), b"b\na\nb\n")
        .await
        .expect("write");
    let toolbox = Toolbox::new(workspace);

    let out = toolbox
        .exec("sort", &["/a.txt".to_owned()], b"", None)
        .await
        .expect("exec");
    assert_eq!(out.code, 0);
    assert_eq!(out.stdout, b"a\nb\nb\n");

    // 未知命令按 shell 约定是 127。
    let missing = toolbox.exec("nope", &[], b"", None).await.expect("exec");
    assert_eq!(missing.code, 127);
}

#[test]
fn command_set_is_exposed_through_the_sdk() {
    let names = builtin_names();
    for expected in ["cat", "grep", "sed", "cp", "base64", "sha256sum"] {
        assert!(names.contains(&expected), "missing `{expected}`");
    }
    assert_eq!(names, coreutils().names().as_slice());
}
