//! 后端选择：本地默认原生 `std::fs`，OpenDAL 是可选 feature。

use tower_agent_sandbox::Workspace;

#[tokio::test]
async fn local_workspace_uses_the_native_backend() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::local(dir.path()).unwrap();
    let file = workspace.resolve("a.txt").unwrap();
    workspace.write(&file, b"native").await.unwrap();
    assert_eq!(workspace.read(&file).await.unwrap(), b"native");

    // 原生后端直接落盘，不经过对象存储的目录标记。
    assert_eq!(std::fs::read(dir.path().join("a.txt")).unwrap(), b"native");
    // 原子写用同目录临时文件 + rename，不应留下内部目录。
    workspace
        .write_with(
            &file,
            b"atomic",
            tower_agent_sandbox::WriteOptions {
                atomic: true,
                ..tower_agent_sandbox::WriteOptions::default()
            },
        )
        .await
        .unwrap();
    let names: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["a.txt".to_owned()], "unexpected leftovers: {names:?}");
}

#[cfg(not(feature = "opendal"))]
#[tokio::test]
async fn local_workspace_works_without_the_opendal_feature() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::local(dir.path()).unwrap();
    workspace
        .write_with(
            &workspace.resolve("d/a.txt").unwrap(),
            b"x",
            tower_agent_sandbox::WriteOptions {
                create_parent: true,
                ..tower_agent_sandbox::WriteOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        workspace
            .list(&tower_agent_sandbox::VfsPath::parse("/d").unwrap(), false)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn native_backend_uses_a_weak_etag_for_conditional_writes() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::local(dir.path()).unwrap();
    let file = workspace.resolve("a.txt").unwrap();
    workspace.write(&file, b"one").await.unwrap();

    // 本地文件系统的弱 ETag（len + mtime + inode）：能力报告为支持条件写。
    let caps = workspace.capabilities_at(&file).unwrap();
    assert!(caps.write_if_match, "native fs exposes a weak ETag");

    let stale = workspace.stat(&file).await.unwrap().etag.expect("etag");
    // 模拟外部写者（不经过 VFS）修改文件。
    // 换长度更稳妥：即使文件系统 mtime 粒度很粗，弱 ETag 也会变。
    std::fs::write(dir.path().join("a.txt"), b"two!").unwrap();
    assert!(matches!(
        workspace
            .write_with(
                &file,
                b"three",
                tower_agent_sandbox::WriteOptions {
                    if_match: Some(stale),
                    atomic: true,
                    ..tower_agent_sandbox::WriteOptions::default()
                },
            )
            .await,
        Err(tower_agent_sandbox::VfsError::ConditionNotMatch(_))
    ));
    assert_eq!(workspace.read(&file).await.unwrap(), b"two!");

    // 用最新 ETag 重试成功。
    let fresh = workspace.stat(&file).await.unwrap().etag.expect("etag");
    workspace
        .write_with(
            &file,
            b"three",
            tower_agent_sandbox::WriteOptions {
                if_match: Some(fresh),
                atomic: true,
                ..tower_agent_sandbox::WriteOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(workspace.read(&file).await.unwrap(), b"three");

    // `modify` 依然可用。
    let outcome = workspace
        .modify(&file, 3, |bytes| {
            let mut next = bytes.to_vec();
            next.extend_from_slice(b"-four");
            Some(next)
        })
        .await
        .unwrap();
    assert!(outcome.changed);
    assert_eq!(workspace.read(&file).await.unwrap(), b"three-four");
}

#[tokio::test]
async fn cross_process_lock_blocks_a_second_holder() {
    use std::time::Duration;

    use tower_agent_sandbox::{Backend as _, StdFsBackend};

    let dir = tempfile::tempdir().unwrap();
    let backend = StdFsBackend::new(dir.path());
    let first = backend
        .cross_process_lock("a.txt", Duration::from_secs(1))
        .await
        .unwrap()
        .expect("flock supported");

    // 同一个进程里用另一个 fd 再拿同一把锁：flock 是 per-open-file-description，
    // 会冲突（这同时验证了跨进程路径）。
    let second = backend
        .cross_process_lock("a.txt", Duration::from_millis(100))
        .await;
    assert!(
        matches!(second, Err(tower_agent_sandbox::VfsError::LockTimeout(_))),
        "second holder must time out: {second:?}"
    );

    drop(first);
    let third = backend
        .cross_process_lock("a.txt", Duration::from_secs(1))
        .await
        .unwrap();
    assert!(third.is_some(), "lock is released with the guard");
}

#[tokio::test]
async fn extended_ops_write_at_set_len_times_and_mode() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::local(dir.path()).unwrap();
    let file = workspace.resolve("a.bin").unwrap();
    workspace.write(&file, b"0123456789").await.unwrap();

    workspace.write_at(&file, 4, b"AB").await.unwrap();
    assert_eq!(workspace.read(&file).await.unwrap(), b"0123AB6789");

    workspace.set_len(&file, 4).await.unwrap();
    assert_eq!(workspace.read(&file).await.unwrap(), b"0123");

    #[cfg(unix)]
    {
        workspace.set_mode(&file, 0o600).await.unwrap();
        let mode = workspace.stat(&file).await.unwrap().mode.unwrap();
        assert_eq!(mode & 0o777, 0o600);

        let stamp = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        workspace.set_times(&file, Some(stamp), Some(stamp)).await.unwrap();
        let modified = workspace.stat(&file).await.unwrap().last_modified.unwrap();
        let age = std::time::SystemTime::now()
            .duration_since(modified)
            .unwrap();
        assert!(age > std::time::Duration::from_secs(3000));
    }
}

#[tokio::test]
async fn symlink_and_read_link_use_relative_targets() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::local(dir.path()).unwrap();
    workspace
        .write_with(
            &workspace.resolve("d/file.txt").unwrap(),
            b"content",
            tower_agent_sandbox::WriteOptions {
                create_parent: true,
                ..tower_agent_sandbox::WriteOptions::default()
            },
        )
        .await
        .unwrap();

    let target = workspace.resolve("d/file.txt").unwrap();
    let link = workspace.resolve("d/link.txt").unwrap();
    workspace.symlink(&target, &link).await.unwrap();
    assert_eq!(workspace.read_link(&link).await.unwrap(), "file.txt");
    assert_eq!(workspace.read(&link).await.unwrap(), b"content");

    // 跨目录链接会得到相对路径。
    let other = workspace.resolve("top-link.txt").unwrap();
    workspace.symlink(&target, &other).await.unwrap();
    assert_eq!(workspace.read_link(&other).await.unwrap(), "d/file.txt");
}

#[tokio::test]
async fn symlink_rejects_self_and_cross_mount_targets() {
    let dir = tempfile::tempdir().unwrap();
    let extra = tempfile::tempdir().unwrap();
    let workspace = Workspace::local(dir.path()).unwrap();
    workspace
        .mount_host(
            extra.path(),
            tower_agent_sandbox::VfsPath::parse("/m").unwrap(),
            tower_agent_sandbox::MountMode::ReadWrite,
        )
        .unwrap();

    let link = workspace.resolve("link").unwrap();
    assert!(workspace.symlink(&link, &link).await.is_err());
    assert!(workspace
        .symlink(
            &tower_agent_sandbox::VfsPath::parse("/m/x").unwrap(),
            &link,
        )
        .await
        .is_err());
}
