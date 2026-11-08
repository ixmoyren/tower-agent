//! materializer：导出到宿主目录并写回。

#![cfg(feature = "opendal")]

use tower_agent_sandbox::{
    ExecutionRoot, MaterializeOptions, MountMode, VfsPath, WorkspaceBuilder, WorkspaceId,
};

fn workspace() -> tower_agent_sandbox::Workspace {
    WorkspaceBuilder::new(WorkspaceId::new("materialize"))
        .mount(
            VfsPath::root(),
            tower_agent_sandbox::memory_operator(),
            MountMode::ReadWrite,
        )
        .unwrap()
        .build()
        .unwrap()
}

#[tokio::test]
async fn exports_the_whole_tree_to_a_host_directory() {
    let workspace = workspace();
    workspace
        .write(&workspace.resolve("src/main.rs").unwrap(), b"fn main() {}\n")
        .await
        .unwrap();
    workspace
        .write(&workspace.resolve("README.md").unwrap(), b"# demo\n")
        .await
        .unwrap();

    let materialized = workspace
        .materialize(MaterializeOptions::writable())
        .await
        .unwrap();
    let root = materialized.path();
    assert_eq!(std::fs::read(root.join("src/main.rs")).unwrap(), b"fn main() {}\n");
    assert_eq!(std::fs::read(root.join("README.md")).unwrap(), b"# demo\n");
    assert!(!materialized.is_read_only());
}

#[tokio::test]
async fn flush_back_writes_new_and_changed_files_only() {
    let workspace = workspace();
    let file = workspace.resolve("a.txt").unwrap();
    workspace.write(&file, b"original").await.unwrap();

    let materialized = workspace
        .materialize(MaterializeOptions::writable())
        .await
        .unwrap();
    std::fs::write(materialized.path().join("a.txt"), b"changed").unwrap();
    std::fs::write(materialized.path().join("b.txt"), b"new").unwrap();

    let report = materialized.flush_back().await.unwrap();
    assert_eq!(report.written, 2);
    assert_eq!(workspace.read(&file).await.unwrap(), b"changed");
    assert_eq!(
        workspace
            .read(&workspace.resolve("b.txt").unwrap())
            .await
            .unwrap(),
        b"new"
    );
}

#[tokio::test]
async fn flush_back_is_rejected_for_read_only_exports() {
    let workspace = workspace();
    workspace
        .write(&workspace.resolve("a.txt").unwrap(), b"x")
        .await
        .unwrap();
    let materialized = workspace
        .materialize(MaterializeOptions::read_only())
        .await
        .unwrap();
    assert!(materialized.is_read_only());
    assert!(materialized.flush_back().await.is_err());
}

#[tokio::test]
async fn dropping_the_export_removes_the_temporary_directory() {
    let workspace = workspace();
    workspace
        .write(&workspace.resolve("a.txt").unwrap(), b"x")
        .await
        .unwrap();
    let path = {
        let materialized = workspace
            .materialize(MaterializeOptions::writable())
            .await
            .unwrap();
        materialized.path().to_path_buf()
    };
    assert!(!path.exists(), "temp dir should be cleaned on drop");
}

#[tokio::test]
async fn into_path_keeps_the_directory() {
    let workspace = workspace();
    workspace
        .write(&workspace.resolve("a.txt").unwrap(), b"x")
        .await
        .unwrap();
    let materialized = workspace
        .materialize(MaterializeOptions::writable())
        .await
        .unwrap();
    let path = materialized.into_path();
    assert!(path.join("a.txt").exists());
    std::fs::remove_dir_all(&path).unwrap();
}

#[tokio::test]
async fn materialized_execution_root_exposes_the_copy() {
    let workspace = workspace();
    workspace
        .write(&workspace.resolve("a.txt").unwrap(), b"x")
        .await
        .unwrap();
    let root = workspace
        .materialize_execution_root(MaterializeOptions::writable())
        .await
        .unwrap();
    assert!(matches!(root, ExecutionRoot::Materialized(_)));
    assert_eq!(std::fs::read(root.path().join("a.txt")).unwrap(), b"x");
}

#[tokio::test]
async fn local_workspace_stays_direct() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = tower_agent_sandbox::Workspace::local(dir.path()).unwrap();
    let root = workspace
        .materialize_execution_root(MaterializeOptions::writable())
        .await
        .unwrap();
    assert!(matches!(root, ExecutionRoot::Direct(_)));
}

#[tokio::test]
async fn flush_back_creates_missing_parent_directories() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = tower_agent_sandbox::Workspace::local(dir.path()).unwrap();
    workspace
        .write(&workspace.resolve("seed.txt").unwrap(), b"seed")
        .await
        .unwrap();

    let materialized = workspace
        .materialize(MaterializeOptions::writable())
        .await
        .unwrap();
    std::fs::create_dir_all(materialized.path().join("new/nested")).unwrap();
    std::fs::write(materialized.path().join("new/nested/file.txt"), b"deep").unwrap();

    let report = materialized.flush_back().await.unwrap();
    assert_eq!(report.written, 1);
    assert_eq!(
        workspace
            .read(&workspace.resolve("new/nested/file.txt").unwrap())
            .await
            .unwrap(),
        b"deep"
    );
    assert!(dir.path().join("new/nested/file.txt").exists());
}
