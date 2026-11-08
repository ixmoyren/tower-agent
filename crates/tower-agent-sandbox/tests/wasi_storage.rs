//! `Workspace` → WASI VFS 存储适配器。

#![cfg(feature = "wasi")]

use std::time::SystemTime;

use tower_agent_sandbox::{MountMode, VfsPath, Workspace, WorkspaceBuilder, WorkspaceId, WorkspaceQuota};
use tower_agent_sandbox::wasi::{WorkspaceStorage, VfsStorage as _};

fn storage() -> WorkspaceStorage {
    WorkspaceStorage::new(Workspace::memory().unwrap())
}

#[tokio::test]
async fn read_write_list_stat_round_trip() {
    let storage = storage();
    storage.write("/hello.txt", b"hi").await.unwrap();
    assert_eq!(storage.read("/hello.txt").await.unwrap(), b"hi");
    assert!(storage.exists("/hello.txt").await.unwrap());

    let metadata = storage.stat("/hello.txt").await.unwrap();
    assert!(!metadata.is_dir);
    assert_eq!(metadata.size, 2);

    let entries = storage.list("/").await.unwrap();
    assert!(entries.iter().any(|entry| entry.name == "hello.txt"));
}

#[tokio::test]
async fn write_at_and_set_size_follow_posix_semantics() {
    let storage = storage();
    storage.write("/f.bin", b"0123456789").await.unwrap();
    storage.write_at("/f.bin", 4, b"AB").await.unwrap();
    assert_eq!(storage.read("/f.bin").await.unwrap(), b"0123AB6789");

    // 越过 EOF 写会补零。
    storage.write_at("/f.bin", 12, b"Z").await.unwrap();
    assert_eq!(storage.read("/f.bin").await.unwrap(), b"0123AB6789\0\0Z");

    storage.set_size("/f.bin", 4).await.unwrap();
    assert_eq!(storage.read("/f.bin").await.unwrap(), b"0123");
}

#[tokio::test]
async fn mkdir_rmdir_rename_delete() {
    let storage = storage();
    storage.mkdir("/d").await.unwrap();
    assert!(storage.stat("/d").await.unwrap().is_dir);
    storage.rename("/d", "/e").await.unwrap();
    assert!(storage.stat("/e").await.unwrap().is_dir);
    assert!(!storage.exists("/d").await.unwrap());
    storage.rmdir("/e").await.unwrap();
    assert!(!storage.exists("/e").await.unwrap());

    storage.write("/a.txt", b"a").await.unwrap();
    storage.delete("/a.txt").await.unwrap();
    assert!(!storage.exists("/a.txt").await.unwrap());
}

#[tokio::test]
async fn missing_paths_report_not_found() {
    let storage = storage();
    assert!(matches!(
        storage.read("/nope").await,
        Err(tower_agent_sandbox::wasi::VfsError::NotFound(_))
    ));
    assert!(!storage.exists("/nope").await.unwrap());
}

#[tokio::test]
async fn quota_and_read_only_mount_are_enforced() {
    let workspace = WorkspaceBuilder::new(WorkspaceId::new("wasi-quota"))
        .mount(
            VfsPath::root(),
            tower_agent_sandbox::memory_operator(),
            MountMode::ReadWrite,
        )
        .unwrap()
        .quota(WorkspaceQuota {
            max_write_bytes: None,
            max_total_bytes: Some(4),
        })
        .build()
        .unwrap();
    let storage = WorkspaceStorage::new(workspace.clone());
    storage.write("/a.txt", b"1234").await.unwrap();
    assert!(matches!(
        storage.write("/b.txt", b"x").await,
        Err(tower_agent_sandbox::wasi::VfsError::QuotaExceeded(_))
    ));

    let root = tempfile::tempdir().unwrap();
    let ro = tempfile::tempdir().unwrap();
    let workspace = Workspace::local(root.path()).unwrap();
    workspace
        .mount_host(ro.path(), VfsPath::parse("/ro").unwrap(), MountMode::ReadOnly)
        .unwrap();
    let storage = WorkspaceStorage::new(workspace);
    assert!(matches!(
        storage.write("/ro/x.txt", b"x").await,
        Err(tower_agent_sandbox::wasi::VfsError::AccessDenied(_))
    ));
}

#[tokio::test]
async fn set_times_works_on_local_and_is_unsupported_on_memory() {
    // Memory 后端没有时间戳能力。
    let storage = storage();
    storage.write("/a.txt", b"x").await.unwrap();
    assert!(matches!(
        storage
            .set_times("/a.txt", None, Some(SystemTime::now()))
            .await,
        Err(tower_agent_sandbox::wasi::VfsError::Unsupported(_))
    ));

    // 本地 std::fs 后端支持。
    #[cfg(unix)]
    {
        let dir = tempfile::tempdir().unwrap();
        let local = Workspace::local(dir.path()).unwrap();
        let storage = WorkspaceStorage::new(local);
        storage.write("/a.txt", b"x").await.unwrap();
        let stamp = SystemTime::now() - std::time::Duration::from_secs(60);
        storage
            .set_times("/a.txt", Some(stamp), Some(stamp))
            .await
            .unwrap();
    }
}
