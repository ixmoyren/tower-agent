//! 挂载命名空间（挂载点合成、联合遍历、shadow）的回归测试。

#![cfg(feature = "opendal")]

use tower_agent_sandbox::{MountMode, VfsKind, VfsPath, Workspace};

fn has(entries: &[tower_agent_sandbox::VfsEntry], path: &str) -> bool {
    entries.iter().any(|entry| entry.path.as_str() == path)
}

#[tokio::test]
async fn mount_points_and_ancestors_are_visible() {
    let outer = tempfile::tempdir().unwrap();
    let mount_dir = tempfile::tempdir().unwrap();
    std::fs::write(mount_dir.path().join("hello.txt"), b"hello").unwrap();

    let workspace = Workspace::local(outer.path()).unwrap();
    workspace
        .mount_host(
            mount_dir.path(),
            VfsPath::parse("/mnt/data").unwrap(),
            MountMode::ReadOnly,
        )
        .unwrap();

    let mnt = workspace.resolve("/mnt").unwrap();
    let data = workspace.resolve("/mnt/data").unwrap();
    assert_eq!(workspace.stat(&mnt).await.unwrap().kind, VfsKind::Directory);
    assert_eq!(workspace.stat(&data).await.unwrap().kind, VfsKind::Directory);

    let root = workspace.list(&VfsPath::root(), false).await.unwrap();
    assert!(has(&root, "/mnt"));
    let mnt_entries = workspace.list(&mnt, false).await.unwrap();
    assert!(has(&mnt_entries, "/mnt/data"));
    assert!(workspace.host_path(&VfsPath::root()).is_none());

    let recursive = workspace.list(&VfsPath::root(), true).await.unwrap();
    assert!(has(&recursive, "/mnt/data/hello.txt"));
    assert_eq!(
        workspace
            .read(&workspace.resolve("/mnt/data/hello.txt").unwrap())
            .await
            .unwrap(),
        b"hello"
    );
}

#[tokio::test]
async fn deep_mount_ancestors_are_synthesized() {
    let outer = tempfile::tempdir().unwrap();
    let mount_dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::local(outer.path()).unwrap();
    workspace
        .mount_host(
            mount_dir.path(),
            VfsPath::parse("/a/b/data").unwrap(),
            MountMode::ReadOnly,
        )
        .unwrap();

    let root = workspace.list(&VfsPath::root(), false).await.unwrap();
    assert!(has(&root, "/a"));
    let a = workspace.list(&workspace.resolve("/a").unwrap(), false).await.unwrap();
    assert!(has(&a, "/a/b"));
    let b = workspace.list(&workspace.resolve("/a/b").unwrap(), false).await.unwrap();
    assert!(has(&b, "/a/b/data"));
}

#[tokio::test]
async fn child_mount_shadows_backend_entries() {
    let outer = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(outer.path().join("data")).unwrap();
    std::fs::write(outer.path().join("data/hidden.txt"), b"hidden").unwrap();
    let replacement = tempfile::tempdir().unwrap();
    std::fs::write(replacement.path().join("visible.txt"), b"visible").unwrap();

    let workspace = Workspace::local(outer.path()).unwrap();
    workspace
        .mount_host(
            replacement.path(),
            VfsPath::parse("/data").unwrap(),
            MountMode::ReadOnly,
        )
        .unwrap();

    let entries = workspace.list(&VfsPath::root(), true).await.unwrap();
    assert!(!has(&entries, "/data/hidden.txt"));
    assert!(has(&entries, "/data/visible.txt"));
    assert_eq!(
        workspace
            .read(&workspace.resolve("/data/visible.txt").unwrap())
            .await
            .unwrap(),
        b"visible"
    );
}
