//! 修改操作审计。

#![cfg(feature = "opendal")]

use std::sync::{Arc, Mutex};

use tower_agent_sandbox::{
    MountMode, VfsAuditEvent, VfsPath, WorkspaceBuilder, WorkspaceId,
};

#[tokio::test]
async fn mutations_are_audited_including_rejected_attempts() {
    let events: Arc<Mutex<Vec<VfsAuditEvent>>> = Arc::default();
    let sink = Arc::clone(&events);
    let workspace = WorkspaceBuilder::new(WorkspaceId::new("audit"))
        .mount(
            VfsPath::root(),
            tower_agent_sandbox::memory_operator(),
            MountMode::ReadWrite,
        )
        .unwrap()
        .audit_sink(move |event| sink.lock().unwrap().push(event.clone()))
        .build()
        .unwrap();

    let file = workspace.resolve("a.txt").unwrap();
    workspace.write(&file, b"x").await.unwrap();
    workspace.copy(&file, &workspace.resolve("b.txt").unwrap()).await.unwrap();
    workspace.remove(&file, false).await.unwrap();
    // 被拒绝的尝试同样要留痕。
    assert!(workspace.remove(&VfsPath::root(), true).await.is_err());

    let recorded: Vec<(&str, String)> = events
        .lock()
        .unwrap()
        .iter()
        .map(|event| (event.operation, event.path.to_string()))
        .collect();
    assert_eq!(
        recorded,
        vec![
            ("write", "/a.txt".to_owned()),
            ("copy", "/a.txt".to_owned()),
            ("remove", "/a.txt".to_owned()),
            ("remove", "/".to_owned()),
        ]
    );

    // copy 的目标路径也要记录。
    let target = events
        .lock()
        .unwrap()
        .iter()
        .find(|event| event.operation == "copy")
        .and_then(|event| event.target.clone());
    assert_eq!(target, Some(VfsPath::parse("/b.txt").unwrap()));
}

#[tokio::test]
async fn workspaces_without_audit_sink_still_work() {
    let workspace = WorkspaceBuilder::new(WorkspaceId::new("no-audit"))
        .mount(
            VfsPath::root(),
            tower_agent_sandbox::memory_operator(),
            MountMode::ReadWrite,
        )
        .unwrap()
        .build()
        .unwrap();
    workspace
        .write(&workspace.resolve("a.txt").unwrap(), b"x")
        .await
        .unwrap();
}
