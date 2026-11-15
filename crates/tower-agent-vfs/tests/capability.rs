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

#[tokio::test]
async fn config_and_cache_are_scoped_and_writable_in_read_only_workspace() {
    let (_dir, workspace) = workspace();
    let scoped = ScopedWorkspace::new(
        workspace,
        VfsPath::parse("/a").unwrap(),
        true,
    );
    let config = scoped.config_path();
    let cache = scoped.cache_path();
    assert!(config.as_str().starts_with("/a/"));
    assert!(cache.as_str().starts_with("/a/"));
    scoped.create_dir(config.as_str()).await.unwrap();
    scoped.create_dir(cache.as_str()).await.unwrap();

    let config_file = format!("{}/settings.json", config.as_str());
    let mut writer = scoped
        .open_write(&config_file, VfsOpenOptions::create_truncate())
        .await
        .unwrap();
    writer.write_chunk(b"{\"x\":1}".to_vec()).await.unwrap();
    writer.close().await.unwrap();
    assert_eq!(scoped.read(&config_file).await.unwrap(), b"{\"x\":1}");

    let cache_file = format!("{}/blob", cache.as_str());
    let mut writer = scoped
        .open_write(&cache_file, VfsOpenOptions::create_truncate())
        .await
        .unwrap();
    writer.write_chunk(b"cached".to_vec()).await.unwrap();
    writer.close().await.unwrap();
    assert_eq!(scoped.read(&cache_file).await.unwrap(), b"cached");
}

#[tokio::test]
async fn gc_cache_removes_stale_cache_directories() {
    let (_dir, workspace) = workspace();
    let scoped = ScopedWorkspace::new(
        workspace,
        VfsPath::parse("/a").unwrap(),
        false,
    );
    let cache = scoped.cache_path();
    scoped.create_dir(&format!("{}/old", cache.as_str())).await.unwrap();
    let removed = scoped
        .gc_cache(std::time::Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(removed, 1);
}

#[tokio::test]
async fn cache_is_key_addressed_and_survives_new_scope() {
    let (_dir, workspace) = workspace();
    let scoped = ScopedWorkspace::read_write(workspace.clone());
    scoped.cache_put("build/artifact", b"v1").await.unwrap();
    assert_eq!(scoped.cache_get("build/artifact").await.unwrap(), Some(b"v1".to_vec()));
    assert!(scoped.cache_contains("build/artifact").await.unwrap());
    assert!(scoped.cache_get("missing").await.unwrap().is_none());

    // cache 不绑定 owner/session；同一 workspace 的新 scope 仍可读。
    let reopened = ScopedWorkspace::read_only(workspace);
    assert_eq!(
        reopened.cache_get("build/artifact").await.unwrap(),
        Some(b"v1".to_vec())
    );

    scoped.cache_remove("build/artifact").await.unwrap();
    assert!(!scoped.cache_contains("build/artifact").await.unwrap());
}

#[tokio::test]
async fn cache_rejects_escaping_keys() {
    let (_dir, workspace) = workspace();
    let scoped = ScopedWorkspace::read_write(workspace);
    assert!(scoped.cache_put("../escape", b"x").await.is_err());
    assert!(scoped.cache_put("a/../b", b"x").await.is_err());
    assert!(scoped.cache_put("/absolute", b"x").await.is_err());
}

#[tokio::test]
async fn data_is_persistent_scoped_and_writable_in_read_only_workspace() {
    let (_dir, workspace) = workspace();
    let scoped = ScopedWorkspace::new(
        workspace.clone(),
        VfsPath::parse("/a").unwrap(),
        true,
    );
    let data = scoped.data_path();
    assert!(data.as_str().starts_with("/a/"));
    scoped.create_dir(data.as_str()).await.unwrap();
    let file = format!("{}/state.bin", data.as_str());
    let mut writer = scoped
        .open_write(&file, VfsOpenOptions::create_truncate())
        .await
        .unwrap();
    writer.write_chunk(b"durable".to_vec()).await.unwrap();
    writer.close().await.unwrap();

    // 新的 scope 仍能读到（data 不是 temp）。
    let reopened = ScopedWorkspace::read_only(workspace);
    assert_eq!(reopened.read(&file).await.unwrap(), b"durable");
}

#[tokio::test]
async fn plugin_and_script_directories_follow_scope() {
    let (_dir, workspace) = workspace();
    let scoped = ScopedWorkspace::read_write(workspace);
    assert_eq!(
        scoped.plugin_dir().unwrap().as_str(),
        "/.tower-agent/data/plugins"
    );
    assert_eq!(
        scoped.script_dir().unwrap().as_str(),
        "/.tower-agent/config/scripts"
    );
}
