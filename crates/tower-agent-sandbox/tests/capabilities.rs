//! 能力声明与实际行为的端到端一致性。

#![cfg(feature = "opendal")]

use tower_agent_sandbox::{MountMode, VfsPath, Workspace, WorkspaceBuilder, WorkspaceId, WriteOptions};

fn memory_workspace(mode: MountMode) -> Workspace {
    WorkspaceBuilder::new(WorkspaceId::new("caps"))
        .mount(VfsPath::root(), tower_agent_sandbox::memory_operator(), mode)
        .unwrap()
        .build()
        .unwrap()
}

#[tokio::test]
async fn advertised_capabilities_match_behaviour_on_memory() {
    let workspace = memory_workspace(MountMode::ReadWrite);
    let root = VfsPath::root();
    let caps = workspace.capabilities_at(&root).unwrap();

    let file = workspace.resolve("a.txt").unwrap();
    workspace.write(&file, b"hello").await.unwrap();

    if caps.read {
        assert_eq!(workspace.read(&file).await.unwrap(), b"hello");
    }
    if caps.list {
        assert!(workspace.list(&root, false).await.is_ok());
    }
    if caps.read {
        assert!(workspace.stat(&file).await.is_ok());
    }
    if caps.create_dir {
        workspace
            .create_dir(&workspace.resolve("dir").unwrap())
            .await
            .unwrap();
    }
    if caps.rename {
        workspace
            .rename(&file, &workspace.resolve("b.txt").unwrap())
            .await
            .unwrap();
    }
    if caps.copy {
        workspace
            .copy(
                &workspace.resolve("b.txt").unwrap(),
                &workspace.resolve("c.txt").unwrap(),
            )
            .await
            .unwrap();
    }
    if caps.write_if_not_exists {
        assert!(matches!(
            workspace
                .write_with(
                    &workspace.resolve("c.txt").unwrap(),
                    b"x",
                    WriteOptions {
                        overwrite: false,
                        ..WriteOptions::default()
                    }
                )
                .await,
            Err(tower_agent_sandbox::VfsError::ConditionNotMatch(_))
        ));
    }
}

#[tokio::test]
async fn read_only_mount_advertises_no_writes_and_rejects_them() {
    let workspace = memory_workspace(MountMode::ReadOnly);
    let caps = workspace.capabilities_at(&VfsPath::root()).unwrap();
    assert!(caps.read);
    assert!(!caps.write);
    assert!(!caps.rename);
    assert!(!caps.copy);
    assert!(!caps.create_dir);
    assert!(!caps.write_if_not_exists);

    assert!(matches!(
        workspace
            .write(&workspace.resolve("a.txt").unwrap(), b"x")
            .await,
        Err(tower_agent_sandbox::VfsError::ReadOnly(_))
    ));
}

#[tokio::test]
async fn native_capabilities_are_honest_on_memory() {
    let workspace = memory_workspace(MountMode::ReadWrite);
    let caps = workspace.capabilities_at(&VfsPath::root()).unwrap();
    // Memory 没有服务端 rename/copy，逻辑能力靠 fallback。
    assert!(!caps.native_rename);
    assert!(!caps.native_copy);
    assert!(caps.rename && caps.copy);
}
