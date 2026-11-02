//! 挂载层与 VFS 配额/审计的联动。

#![cfg(feature = "opendal")]

#![cfg(all(feature = "mount-unix", unix))]

use std::sync::{Arc, Mutex};

use tower_agent_vfs::{
    MountOptions, VfsAuditEvent, VfsPath, WorkspaceBuilder, WorkspaceId, WorkspaceQuota,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires /dev/fuse and fusermount3"]
async fn writes_through_the_mount_are_accounted_and_audited() {
    let events: Arc<Mutex<Vec<VfsAuditEvent>>> = Arc::default();
    let sink = Arc::clone(&events);
    let workspace = WorkspaceBuilder::new(WorkspaceId::new("mount-quota"))
        .mount(
            VfsPath::root(),
            tower_agent_vfs::memory_operator(),
            tower_agent_vfs::MountMode::ReadWrite,
        )
        .unwrap()
        .quota(WorkspaceQuota {
            max_write_bytes: None,
            max_total_bytes: Some(10),
        })
        .audit_sink(move |event| sink.lock().unwrap().push(event.clone()))
        .build()
        .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let mnt = dir.path().join("mnt");
    std::fs::create_dir(&mnt).unwrap();
    let handle = tower_agent_vfs::mount_unix(
        workspace.clone(),
        MountOptions::default(),
        Some(mnt.clone()),
    )
    .await
    .expect("fuse mount");

    // 1. 挂载点上的写入会计入 VFS 配额并产生审计事件。
    std::fs::write(mnt.join("a.txt"), b"hello").unwrap();
    assert_eq!(workspace.used_bytes(), 5);
    assert_eq!(
        workspace.read(&VfsPath::parse("/a.txt").unwrap()).await.unwrap(),
        b"hello"
    );
    let recorded: Vec<(String, String)> = events
        .lock()
        .unwrap()
        .iter()
        .map(|event| (event.operation.to_owned(), event.path.to_string()))
        .collect();
    assert!(
        recorded.contains(&("write".to_owned(), "/a.txt".to_owned())),
        "mount writes must be audited: {recorded:?}"
    );

    // 2. 超额写入必须在 write() 就失败（ENOSPC），而不是静默丢弃。
    let error = std::fs::write(mnt.join("big.txt"), vec![0u8; 20]).unwrap_err();
    assert_eq!(
        error.raw_os_error(),
        Some(libc::ENOSPC),
        "quota violation must surface as ENOSPC: {error:?}"
    );
    assert_eq!(workspace.used_bytes(), 5, "failed write must not consume quota");
    // POSIX 语义：create 成功后 write 失败，文件可以存在但必须是空的。
    match workspace.read(&VfsPath::parse("/big.txt").unwrap()).await {
        Ok(bytes) => assert!(bytes.is_empty(), "rejected write must not persist data: {bytes:?}"),
        Err(tower_agent_vfs::VfsError::NotFound(_)) => {}
        Err(error) => panic!("unexpected error: {error}"),
    }

    handle.unmount_async().await;
}
