//! 绝对路径解析与挂载表生命周期。

use tower_agent_sandbox::{MountMode, VfsPath, Workspace};

#[test]
fn host_absolute_paths_map_to_virtual_paths() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::local(dir.path()).unwrap();

    let file = dir.path().join("src/main.rs");
    let resolved = workspace
        .resolve(&file.to_string_lossy())
        .expect("host path resolves");
    assert_eq!(resolved.as_str(), "/src/main.rs");

    // 宿主根目录本身映射到工作区根。
    let root = workspace
        .resolve(&dir.path().to_string_lossy())
        .expect("host root resolves");
    assert!(root.is_root());

    // 普通虚拟绝对路径与相对路径不受影响。
    assert_eq!(workspace.resolve("/src/lib.rs").unwrap().as_str(), "/src/lib.rs");
    assert_eq!(workspace.resolve("src/lib.rs").unwrap().as_str(), "/src/lib.rs");
    // 宿主根之外的路径仍按虚拟路径处理，不会被当成宿主路径放行。
    assert_eq!(
        workspace.resolve("/etc/passwd").unwrap().as_str(),
        "/etc/passwd"
    );
}

#[test]
fn nested_mount_host_path_wins_over_root() {
    let root = tempfile::tempdir().unwrap();
    let extra = tempfile::tempdir().unwrap();
    let workspace = Workspace::local(root.path()).unwrap();
    workspace
        .mount_host(extra.path(), VfsPath::parse("/data").unwrap(), MountMode::ReadOnly)
        .unwrap();

    let inside = extra.path().join("report.txt");
    assert_eq!(
        workspace.resolve(&inside.to_string_lossy()).unwrap().as_str(),
        "/data/report.txt"
    );
    // 根目录下的路径仍然映射到根挂载。
    let root_file = root.path().join("a.txt");
    assert_eq!(
        workspace.resolve(&root_file.to_string_lossy()).unwrap().as_str(),
        "/a.txt"
    );
}

#[tokio::test]
async fn mounts_and_unmount_lifecycle() {
    let root = tempfile::tempdir().unwrap();
    let extra = tempfile::tempdir().unwrap();
    let workspace = Workspace::local(root.path()).unwrap();

    assert_eq!(workspace.mounts().unwrap(), vec![VfsPath::root()]);

    workspace
        .mount_host(extra.path(), VfsPath::parse("/mnt/x").unwrap(), MountMode::ReadWrite)
        .unwrap();
    assert_eq!(
        workspace.mounts().unwrap(),
        vec![VfsPath::root(), VfsPath::parse("/mnt/x").unwrap()]
    );

    // 根挂载不能卸载。
    assert!(workspace.unmount(&VfsPath::root()).is_err());
    // 卸载不存在的挂载点会报 NotFound。
    assert!(workspace
        .unmount(&VfsPath::parse("/nope").unwrap())
        .is_err());

    workspace
        .unmount(&VfsPath::parse("/mnt/x").unwrap())
        .unwrap();
    assert_eq!(workspace.mounts().unwrap(), vec![VfsPath::root()]);
    // 卸载后路径回落到根挂载。
    assert!(workspace
        .stat(&VfsPath::parse("/mnt/x/missing").unwrap())
        .await
        .is_err());
}

#[test]
fn unmount_rejects_mount_with_children() {
    let root = tempfile::tempdir().unwrap();
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let workspace = Workspace::local(root.path()).unwrap();
    workspace
        .mount_host(a.path(), VfsPath::parse("/a").unwrap(), MountMode::ReadWrite)
        .unwrap();
    workspace
        .mount_host(b.path(), VfsPath::parse("/a/b").unwrap(), MountMode::ReadWrite)
        .unwrap();

    assert!(workspace
        .unmount(&VfsPath::parse("/a").unwrap())
        .is_err());
    assert_eq!(workspace.mounts().unwrap().len(), 3);
}

#[cfg(unix)]
#[tokio::test]
async fn local_files_report_posix_mode_and_exec_bit() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::local(dir.path()).unwrap();
    let script = dir.path().join("run.sh");
    std::fs::write(&script, b"#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let virtual_path = workspace.resolve("run.sh").unwrap();
    let mode = workspace
        .stat(&virtual_path)
        .await
        .unwrap()
        .mode
        .expect("local Fs reports a mode");
    assert_eq!(mode & 0o777, 0o755, "exec bit must survive the VFS layer");

    // 对象存储没有权限位。
    #[cfg(feature = "opendal")]
    {
        let memory = Workspace::memory().unwrap();
        memory
            .write(&memory.resolve("a.txt").unwrap(), b"x")
            .await
            .unwrap();
        assert!(memory
            .stat(&memory.resolve("a.txt").unwrap())
            .await
            .unwrap()
            .mode
            .is_none());
    }
}
