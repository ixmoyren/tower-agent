//! 后端选择：本地默认原生 `std::fs`，OpenDAL 是可选 feature。

use tower_agent_vfs::Workspace;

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
            tower_agent_vfs::WriteOptions {
                atomic: true,
                ..tower_agent_vfs::WriteOptions::default()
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
            tower_agent_vfs::WriteOptions {
                create_parent: true,
                ..tower_agent_vfs::WriteOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        workspace
            .list(&tower_agent_vfs::VfsPath::parse("/d").unwrap(), false)
            .await
            .unwrap()
            .len(),
        1
    );
}
