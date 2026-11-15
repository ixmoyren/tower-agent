//! bashkit 通过 `WorkspaceFs` 读写工作区。


use std::sync::Arc;

use bashkit::Bash;
use tower_agent_plugin_shell::workspace_fs::WorkspaceFs;
use tower_agent_plugin_sdk::vfs::Workspace;

#[tokio::test]
async fn bashkit_commands_round_trip_through_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::local(dir.path()).unwrap();
    let mut bash = Bash::builder()
        .cwd("/")
        .fs(Arc::new(WorkspaceFs::new(workspace.clone())))
        .build();

    let result = bash
        .exec(
            "echo hi > a.txt\n\
             cat a.txt\n\
             mkdir -p d/e\n\
             cp a.txt d/c.txt\n\
             mv d/c.txt d/m.txt\n\
             rm a.txt\n\
             ls d\n",
        )
        .await
        .unwrap();
    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(result.stdout, "hi\ne\nm.txt\n");
    assert_eq!(std::fs::read_to_string(dir.path().join("d/m.txt")).unwrap(), "hi\n");
    assert!(!dir.path().join("a.txt").exists());
}

#[tokio::test]
async fn bashkit_writes_respect_read_only_mounts() {
    let root = tempfile::tempdir().unwrap();
    let ro = tempfile::tempdir().unwrap();
    std::fs::write(ro.path().join("note.txt"), "hello").unwrap();

    let workspace = Workspace::local(root.path()).unwrap();
    workspace
        .mount_host(
            ro.path(),
            tower_agent_plugin_sdk::vfs::VfsPath::parse("/ro").unwrap(),
            tower_agent_plugin_sdk::vfs::MountMode::ReadOnly,
        )
        .unwrap();

    let mut bash = Bash::builder()
        .cwd("/")
        .fs(Arc::new(WorkspaceFs::new(workspace)))
        .build();
    let read = bash.exec("cat /ro/note.txt").await.unwrap();
    assert_eq!(read.exit_code, 0);
    assert_eq!(read.stdout, "hello");

    let write = bash.exec("echo x > /ro/x.txt").await.unwrap();
    assert_ne!(write.exit_code, 0, "read-only mount must reject writes");
    assert!(!ro.path().join("x.txt").exists());
}
