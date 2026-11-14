//! Scoped VFS / 流式读写 / temp 语义。

use tower_agent_vfs::{
    ScopedWorkspace, VfsError, VfsLayout, VfsOpenOptions, VfsPath, VfsReader, VfsWriter, Workspace,
};

fn workspace() -> (tempfile::TempDir, Workspace) {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::local(dir.path()).unwrap();
    (dir, workspace)
}

#[tokio::test]
async fn scoped_workspace_reads_and_writes_within_scope() {
    let (_dir, workspace) = workspace();
    let scope = ScopedWorkspace::read_write(workspace);
    scope.create_dir("/sub").await.unwrap();
    scope
        .open_write("/sub/a.txt", VfsOpenOptions::create_truncate())
        .await
        .unwrap()
        .write_chunk(b"hello".to_vec())
        .await
        .unwrap();
    assert_eq!(scope.read("/sub/a.txt").await.unwrap(), b"hello");
    assert_eq!(scope.read_dir("/sub").await.unwrap().len(), 1);
}

#[tokio::test]
async fn scoped_workspace_rejects_escape_and_read_only_writes() {
    let (_dir, workspace) = workspace();
    let scoped = ScopedWorkspace::new(
        workspace.clone(),
        VfsPath::parse("/allowed").unwrap(),
        false,
    );
    scoped.create_dir("/allowed").await.unwrap();
    assert!(scoped.read("/outside.txt").await.is_err());
    assert!(scoped
        .read("/../outside.txt")
        .await
        .is_err());

    let readonly = ScopedWorkspace::read_only(workspace);
    assert!(matches!(
        readonly
            .open_write("/a.txt", VfsOpenOptions::create_truncate())
            .await,
        Err(VfsError::ReadOnly(_))
    ));
}

#[tokio::test]
async fn streaming_reader_and_writer_round_trip() {
    let (_dir, workspace) = workspace();
    let scoped = ScopedWorkspace::read_write(workspace);

    let mut writer = scoped
        .open_write("/large.bin", VfsOpenOptions::create_truncate())
        .await
        .unwrap();
    writer.write_chunk(vec![b'a'; 200_000]).await.unwrap();
    writer.write_chunk(vec![b'b'; 3]).await.unwrap();
    writer.flush().await.unwrap();
    writer.close().await.unwrap();

    let mut reader = scoped.open_read("/large.bin").await.unwrap();
    let mut total = 0usize;
    let mut chunks = Vec::new();
    while let Some(chunk) = reader.read_chunk(4096).await.unwrap() {
        total += chunk.len();
        chunks.push(chunk);
    }
    assert_eq!(total, 200_003);
    assert_eq!(chunks[0].len(), 4096);
    assert_eq!(chunks.last().unwrap().len(), 200_003 - 4096 * 48);
}

#[tokio::test]
async fn append_writer_starts_at_end() {
    let (_dir, workspace) = workspace();
    let scoped = ScopedWorkspace::read_write(workspace);
    scoped
        .open_write("/a.txt", VfsOpenOptions::create_truncate())
        .await
        .unwrap()
        .write_chunk(b"one".to_vec())
        .await
        .unwrap();
    scoped
        .open_write("/a.txt", VfsOpenOptions::append())
        .await
        .unwrap()
        .write_chunk(b"two".to_vec())
        .await
        .unwrap();
    assert_eq!(scoped.read("/a.txt").await.unwrap(), b"onetwo");
}

#[tokio::test]
async fn temp_root_is_created_under_layout_and_cleaned_up() {
    let (_dir, workspace) = workspace();
    let scoped = ScopedWorkspace::read_write(workspace);
    let layout = VfsLayout::default();
    let temp = scoped.temp_root("plugin-a").await.unwrap();
    let path = temp.path().clone();
    assert!(path.as_str().starts_with(layout.temp.as_str()));
    scoped
        .open_write(
            &format!("{}/x", path.as_str()),
            VfsOpenOptions::create_truncate(),
        )
        .await
        .unwrap();
    temp.cleanup().await.unwrap();
    assert!(matches!(
        scoped.stat(path.as_str()).await,
        Err(VfsError::NotFound(_))
    ));
}

#[tokio::test]
async fn temp_quota_is_independent_from_workspace_quota() {
    let (_dir, workspace) = workspace();
    let scoped = ScopedWorkspace::read_write(workspace.clone()).with_temp_quota(
        tower_agent_vfs::WorkspaceQuota {
            max_write_bytes: None,
            max_total_bytes: Some(4),
        },
    );
    let temp = scoped.temp_root("owner").await.unwrap();
    let temp_file = format!("{}/a.bin", temp.path().as_str());

    let mut writer = scoped
        .open_write(&temp_file, VfsOpenOptions::create_truncate())
        .await
        .unwrap();
    writer.write_chunk(b"1234".to_vec()).await.unwrap();
    writer.close().await.unwrap();

    // temp 已满，但 workspace 不受影响。
    let mut denied = scoped
        .open_write(&format!("{}/b.bin", temp.path().as_str()), VfsOpenOptions::create_truncate())
        .await
        .unwrap();
    assert!(denied.write_chunk(b"x".to_vec()).await.is_err());

    let mut root = scoped
        .open_write("/root.txt", VfsOpenOptions::create_truncate())
        .await
        .unwrap();
    root.write_chunk(b"12345".to_vec()).await.unwrap();
    root.close().await.unwrap();

    assert_eq!(workspace.used_bytes(), 5);
    assert_eq!(workspace.temp_used_bytes(), 4);
}

#[tokio::test]
async fn subdir_scope_keeps_temp_accessible_and_writable() {
    let (_dir, workspace) = workspace();
    let scoped = ScopedWorkspace::new(
        workspace,
        VfsPath::parse("/a").unwrap(),
        true, // 工作区只读 scope
    );
    scoped.create_dir("/a").await.ok(); // read-only: may fail, ignore
    let temp = scoped.temp_root("owner").await.unwrap();
    let path = format!("{}/scratch.txt", temp.path().as_str());
    let mut writer = scoped
        .open_write(&path, VfsOpenOptions::create_truncate())
        .await
        .unwrap();
    writer.write_chunk(b"scratch".to_vec()).await.unwrap();
    writer.close().await.unwrap();
    assert_eq!(scoped.read(&path).await.unwrap(), b"scratch");

    // 工作区路径仍被只读 scope 拒绝。
    assert!(scoped
        .open_write("/a/x.txt", VfsOpenOptions::create_truncate())
        .await
        .is_err());
}
