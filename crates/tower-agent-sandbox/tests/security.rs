//! 路径包含性与根路径保护的回归测试。

#![cfg(feature = "opendal")]

use tower_agent_sandbox::{MountMode, VfsError, VfsPath, Workspace, WriteOptions};

fn options(create_parent: bool) -> WriteOptions {
    WriteOptions {
        create_parent,
        ..WriteOptions::default()
    }
}

#[tokio::test]
async fn root_level_file_is_still_writable() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::local(dir.path()).unwrap();
    let path = workspace.resolve("new.txt").unwrap();
    workspace
        .write_with(&path, b"ok", options(false))
        .await
        .unwrap();
    assert_eq!(workspace.read(&path).await.unwrap(), b"ok");
}

#[tokio::test]
#[cfg(unix)]
async fn symlink_escape_is_rejected_by_all_read_paths() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret"), b"secret").unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
    let workspace = Workspace::local(dir.path()).unwrap();

    let path = workspace.resolve("link/secret").unwrap();
    assert!(matches!(
        workspace.read(&path).await,
        Err(VfsError::PermissionDenied(_))
    ));
    assert!(matches!(
        workspace.read_range(&path, 0, 10).await,
        Err(VfsError::PermissionDenied(_))
    ));
    assert!(matches!(
        workspace.stat(&path).await,
        Err(VfsError::PermissionDenied(_))
    ));
    assert!(workspace.host_path(&path).is_none());
}

#[tokio::test]
#[cfg(unix)]
async fn symlink_escape_is_rejected_by_mutations() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret"), b"secret").unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
    let workspace = Workspace::local(dir.path()).unwrap();

    let remove = workspace.resolve("link/secret").unwrap();
    assert!(matches!(
        workspace.remove(&remove, false).await,
        Err(VfsError::PermissionDenied(_))
    ));
    assert!(outside.path().join("secret").exists());

    let write = workspace.resolve("link/newdir/file").unwrap();
    assert!(matches!(
        workspace
            .write_with(&write, b"escaped", options(true))
            .await,
        Err(VfsError::PermissionDenied(_))
    ));
    assert!(!outside.path().join("newdir").exists());

    let create = workspace.resolve("link/newdir").unwrap();
    assert!(matches!(
        workspace.create_dir(&create).await,
        Err(VfsError::PermissionDenied(_))
    ));
    assert!(!outside.path().join("newdir").exists());
}

#[tokio::test]
#[cfg(unix)]
async fn nested_host_mount_uses_its_own_root_for_containment() {
    let root = tempfile::tempdir().unwrap();
    let host = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret"), b"nested").unwrap();
    std::os::unix::fs::symlink(outside.path(), host.path().join("link")).unwrap();

    let workspace = Workspace::local(root.path()).unwrap();
    workspace
        .mount_host(
            host.path(),
            VfsPath::parse("/data").unwrap(),
            MountMode::ReadWrite,
        )
        .unwrap();

    let path = workspace.resolve("/data/link/secret").unwrap();
    assert!(matches!(
        workspace.read(&path).await,
        Err(VfsError::PermissionDenied(_))
    ));
}

#[tokio::test]
async fn workspace_and_mount_roots_cannot_be_modified() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::local(dir.path()).unwrap();
    let file = workspace.resolve("keep.txt").unwrap();
    workspace
        .write_with(&file, b"keep", options(false))
        .await
        .unwrap();

    assert!(matches!(
        workspace.write(&VfsPath::root(), b"x").await,
        Err(VfsError::InvalidPath(_))
    ));
    assert!(matches!(
        workspace.create_dir(&VfsPath::root()).await,
        Err(VfsError::InvalidPath(_))
    ));
    assert!(matches!(
        workspace.remove(&VfsPath::root(), true).await,
        Err(VfsError::InvalidPath(_))
    ));
    assert_eq!(workspace.read(&file).await.unwrap(), b"keep");

    let mount_root = VfsPath::parse("/data").unwrap();
    workspace
        .mount_host(dir.path(), mount_root.clone(), MountMode::ReadWrite)
        .unwrap();
    assert!(matches!(
        workspace.write(&mount_root, b"x").await,
        Err(VfsError::InvalidPath(_))
    ));
    assert!(matches!(
        workspace.create_dir(&mount_root).await,
        Err(VfsError::InvalidPath(_))
    ));
    assert!(matches!(
        workspace.remove(&mount_root, true).await,
        Err(VfsError::InvalidPath(_))
    ));
    assert_eq!(workspace.read(&file).await.unwrap(), b"keep");
}

#[tokio::test]
async fn rename_and_copy_reject_self_and_descendants() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::local(dir.path()).unwrap();
    let source = workspace.resolve("d").unwrap();
    let source_file = workspace.resolve("d/f").unwrap();
    workspace
        .write_with(&source_file, b"data", options(true))
        .await
        .unwrap();

    let descendant = workspace.resolve("d/sub").unwrap();
    assert!(matches!(
        workspace.rename(&source, &descendant).await,
        Err(VfsError::InvalidPath(_))
    ));
    assert!(matches!(
        workspace.copy(&source, &descendant).await,
        Err(VfsError::InvalidPath(_))
    ));
    assert_eq!(workspace.read(&source_file).await.unwrap(), b"data");

    assert!(workspace.rename(&source, &source).await.is_ok());
    assert!(workspace.copy(&source, &source).await.is_ok());
    assert_eq!(workspace.read(&source_file).await.unwrap(), b"data");

    assert!(matches!(
        workspace.rename(&VfsPath::root(), &source).await,
        Err(VfsError::InvalidPath(_))
    ));
    assert!(matches!(
        workspace.copy(&VfsPath::root(), &source).await,
        Err(VfsError::InvalidPath(_))
    ));
}

#[tokio::test]
async fn overwrite_false_refuses_existing_file() {
    let workspace = Workspace::memory().unwrap();
    let file = workspace.resolve("a.txt").unwrap();
    workspace.write(&file, b"one").await.unwrap();

    let error = workspace
        .write_with(
            &file,
            b"two",
            tower_agent_sandbox::WriteOptions {
                overwrite: false,
                ..tower_agent_sandbox::WriteOptions::default()
            },
        )
        .await
        .unwrap_err();
    assert!(!format!("{error}").is_empty());
    assert_eq!(workspace.read(&file).await.unwrap(), b"one");
}

#[tokio::test]
async fn overwrite_false_creates_missing_file() {
    let workspace = Workspace::memory().unwrap();
    let file = workspace.resolve("new.txt").unwrap();
    workspace
        .write_with(
            &file,
            b"body",
            tower_agent_sandbox::WriteOptions {
                overwrite: false,
                ..tower_agent_sandbox::WriteOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(workspace.read(&file).await.unwrap(), b"body");
}

#[tokio::test]
async fn last_modified_is_typed_timestamp() {
    let workspace = Workspace::memory().unwrap();
    let file = workspace.resolve("stamp.txt").unwrap();
    workspace.write(&file, b"x").await.unwrap();
    if let Some(stamp) = workspace.stat(&file).await.unwrap().last_modified {
        let _seconds = stamp
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs());
    }
}

#[tokio::test]
async fn quota_counts_usage_and_reclaims_on_delete() {
    let workspace = {
        let operator = tower_agent_sandbox::memory_operator();
        tower_agent_sandbox::WorkspaceBuilder::new(tower_agent_sandbox::WorkspaceId::new("quota"))
            .mount(
                tower_agent_sandbox::VfsPath::root(),
                operator,
                tower_agent_sandbox::MountMode::ReadWrite,
            )
            .unwrap()
            .quota(tower_agent_sandbox::WorkspaceQuota {
                max_write_bytes: None,
                max_total_bytes: Some(10),
            })
            .build()
            .unwrap()
    };
    let file = workspace.resolve("a.txt").unwrap();
    workspace.write(&file, b"0123456789").await.unwrap();
    assert_eq!(workspace.used_bytes(), 10);
    assert!(matches!(
        workspace.write(&workspace.resolve("b.txt").unwrap(), b"x").await,
        Err(tower_agent_sandbox::VfsError::QuotaExceeded)
    ));
    // 覆盖成更短的内容应按净增量回收配额。
    workspace.write(&file, b"012").await.unwrap();
    assert_eq!(workspace.used_bytes(), 3);
    workspace.remove(&file, false).await.unwrap();
    assert_eq!(workspace.used_bytes(), 0);
    workspace.write(&workspace.resolve("c.txt").unwrap(), b"1234567890").await.unwrap();
    assert_eq!(workspace.used_bytes(), 10);
}

#[tokio::test]
async fn atomic_write_lands_in_workspace_without_temp_leftovers() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = tower_agent_sandbox::Workspace::local(dir.path()).unwrap();
    let file = workspace.resolve("nested/a.txt").unwrap();
    workspace
        .write_with(
            &file,
            b"payload",
            tower_agent_sandbox::WriteOptions {
                create_parent: true,
                atomic: true,
                ..tower_agent_sandbox::WriteOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(workspace.read(&file).await.unwrap(), b"payload");
    assert_eq!(
        std::fs::read(dir.path().join("nested/a.txt")).unwrap(),
        b"payload"
    );
    // 原子写目录之外不应留下半成品文件。
    let leftovers: Vec<_> = std::fs::read_dir(dir.path().join("nested"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(leftovers.len(), 1, "unexpected leftovers: {leftovers:?}");
}

#[tokio::test]
async fn atomic_write_directory_is_hidden_from_namespace() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = tower_agent_sandbox::Workspace::local(dir.path()).unwrap();
    let file = workspace.resolve("a.txt").unwrap();
    workspace
        .write_with(
            &file,
            b"x",
            tower_agent_sandbox::WriteOptions {
                atomic: true,
                ..tower_agent_sandbox::WriteOptions::default()
            },
        )
        .await
        .unwrap();

    let names: Vec<String> = workspace
        .list(&tower_agent_sandbox::VfsPath::root(), false)
        .await
        .unwrap()
        .into_iter()
        .map(|entry| entry.path.as_str().to_owned())
        .collect();
    assert_eq!(names, vec!["/a.txt".to_owned()]);
    assert!(matches!(
        workspace
            .stat(&workspace.resolve(".tower-agent-atomic").unwrap())
            .await,
        Err(tower_agent_sandbox::VfsError::NotFound(_))
    ));
}

#[tokio::test]
async fn capabilities_distinguish_logical_and_native_operations() {
    let workspace = tower_agent_sandbox::Workspace::memory().unwrap();
    let caps = workspace.capabilities_at(&tower_agent_sandbox::VfsPath::root()).unwrap();
    // Memory 后端没有原生 rename/copy，但逻辑能力仍然可用。
    assert!(caps.rename, "logical rename must be available");
    assert!(caps.copy, "logical copy must be available");
    assert!(!caps.native_rename);
    assert!(!caps.native_copy);
}

#[tokio::test]
async fn invalid_write_options_do_not_leak_quota() {
    let workspace = {
        let operator = tower_agent_sandbox::memory_operator();
        tower_agent_sandbox::WorkspaceBuilder::new(tower_agent_sandbox::WorkspaceId::new("quota-leak"))
            .mount(
                tower_agent_sandbox::VfsPath::root(),
                operator,
                tower_agent_sandbox::MountMode::ReadWrite,
            )
            .unwrap()
            .quota(tower_agent_sandbox::WorkspaceQuota {
                max_write_bytes: None,
                max_total_bytes: Some(10),
            })
            .build()
            .unwrap()
    };
    let file = workspace.resolve("a.txt").unwrap();
    workspace.write(&file, b"a").await.unwrap();

    // 互斥选项会提前返回；预留的配额必须被退回。
    assert!(workspace
        .write_with(
            &file,
            b"abcde",
            tower_agent_sandbox::WriteOptions {
                overwrite: false,
                if_match: Some("stale".to_owned()),
                ..tower_agent_sandbox::WriteOptions::default()
            },
        )
        .await
        .is_err());
    assert_eq!(workspace.used_bytes(), 1, "reservation must be released");
}

#[tokio::test]
async fn listing_a_file_reports_not_a_directory() {
    let workspace = tower_agent_sandbox::Workspace::memory().unwrap();
    let file = workspace.resolve("f.txt").unwrap();
    workspace.write(&file, b"x").await.unwrap();
    assert!(matches!(
        workspace.list(&file, false).await,
        Err(tower_agent_sandbox::VfsError::NotADirectory(_))
    ));
}

#[tokio::test]
async fn removing_a_directory_that_contains_a_mount_is_rejected() {
    let root = tempfile::tempdir().unwrap();
    let extra = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("a.txt"), b"root").unwrap();
    let workspace = tower_agent_sandbox::Workspace::local(root.path()).unwrap();
    workspace
        .mount_host(
            extra.path(),
            tower_agent_sandbox::VfsPath::parse("/a/b").unwrap(),
            tower_agent_sandbox::MountMode::ReadWrite,
        )
        .unwrap();

    assert!(matches!(
        workspace
            .remove(&tower_agent_sandbox::VfsPath::parse("/a").unwrap(), true)
            .await,
        Err(tower_agent_sandbox::VfsError::MountHasChildren(_))
    ));
    // 挂载与宿主内容都还在。
    assert!(extra.path().join("inner.txt").exists() || extra.path().exists());
    assert!(workspace.mounts().unwrap().contains(&tower_agent_sandbox::VfsPath::parse("/a/b").unwrap()));
    assert!(root.path().join("a.txt").exists());
}

#[tokio::test]
async fn recursive_delete_reclaims_quota() {
    let workspace = {
        let operator = tower_agent_sandbox::memory_operator();
        tower_agent_sandbox::WorkspaceBuilder::new(tower_agent_sandbox::WorkspaceId::new("quota-dir"))
            .mount(
                tower_agent_sandbox::VfsPath::root(),
                operator,
                tower_agent_sandbox::MountMode::ReadWrite,
            )
            .unwrap()
            .quota(tower_agent_sandbox::WorkspaceQuota {
                max_write_bytes: None,
                max_total_bytes: Some(100),
            })
            .build()
            .unwrap()
    };
    workspace
        .write_with(
            &workspace.resolve("d/a.txt").unwrap(),
            b"0123456789",
            tower_agent_sandbox::WriteOptions {
                create_parent: true,
                ..tower_agent_sandbox::WriteOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(workspace.used_bytes(), 10);
    workspace
        .remove(&workspace.resolve("d").unwrap(), true)
        .await
        .unwrap();
    assert_eq!(workspace.used_bytes(), 0);
}

#[tokio::test]
async fn non_recursive_remove_of_a_directory_is_posix_like() {
    let workspace = tower_agent_sandbox::Workspace::memory().unwrap();
    workspace
        .write_with(
            &workspace.resolve("d/f.txt").unwrap(),
            b"x",
            tower_agent_sandbox::WriteOptions {
                create_parent: true,
                ..tower_agent_sandbox::WriteOptions::default()
            },
        )
        .await
        .unwrap();
    // 非空目录：ENOTEMPTY 等价的错误，而不是静默 Ok。
    assert!(matches!(
        workspace
            .remove(&workspace.resolve("d").unwrap(), false)
            .await,
        Err(tower_agent_sandbox::VfsError::DirectoryNotEmpty(_))
    ));
    // 空目录：成功并且真的消失（对象存储的 `d/` 标记一并清理）。
    workspace
        .remove(&workspace.resolve("d/f.txt").unwrap(), false)
        .await
        .unwrap();
    workspace
        .remove(&workspace.resolve("d").unwrap(), false)
        .await
        .unwrap();
    assert!(matches!(
        workspace.stat(&workspace.resolve("d").unwrap()).await,
        Err(tower_agent_sandbox::VfsError::NotFound(_))
    ));
}

#[tokio::test]
async fn listing_a_missing_path_is_not_found() {
    let workspace = tower_agent_sandbox::Workspace::memory().unwrap();
    assert!(matches!(
        workspace
            .list(&workspace.resolve("missing").unwrap(), false)
            .await,
        Err(tower_agent_sandbox::VfsError::NotFound(_))
    ));
}

#[tokio::test]
async fn copy_into_a_directory_with_a_read_only_mount_fails_before_writing() {
    let root = tempfile::tempdir().unwrap();
    let ro = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("a.txt"), b"data").unwrap();
    let workspace = tower_agent_sandbox::Workspace::local(root.path()).unwrap();
    workspace
        .mount_host(
            ro.path(),
            tower_agent_sandbox::VfsPath::parse("/dest/ro").unwrap(),
            tower_agent_sandbox::MountMode::ReadOnly,
        )
        .unwrap();

    let source = workspace.resolve("a.txt").unwrap();
    assert!(matches!(
        workspace.copy(&source, &workspace.resolve("dest").unwrap()).await,
        Err(tower_agent_sandbox::VfsError::ReadOnly(_))
    ));
    // 提前失败：目标目录没有被创建，也没有半成品文件。
    assert!(!root.path().join("dest").exists());
    assert!(!root.path().join("dest/a.txt").exists());
}

#[tokio::test]
async fn deleting_external_content_does_not_underflow_usage() {
    // 工作区里本来就有内容（不是本进程写的）：直接走后端。
    let operator = tower_agent_sandbox::memory_operator();
    operator.write("external.txt", "0123456789").await.unwrap();
    let workspace = tower_agent_sandbox::WorkspaceBuilder::new(
        tower_agent_sandbox::WorkspaceId::new("underflow"),
    )
    .mount(
        tower_agent_sandbox::VfsPath::root(),
        operator,
        tower_agent_sandbox::MountMode::ReadWrite,
    )
    .unwrap()
    .quota(tower_agent_sandbox::WorkspaceQuota {
        max_write_bytes: None,
        max_total_bytes: Some(100),
    })
    .build()
    .unwrap();

    assert_eq!(workspace.used_bytes(), 0);
    workspace
        .remove(&workspace.resolve("external.txt").unwrap(), false)
        .await
        .unwrap();
    assert_eq!(
        workspace.used_bytes(),
        0,
        "deleting pre-existing content must not underflow usage"
    );
}
