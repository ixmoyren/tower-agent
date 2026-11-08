//! 读-改-写（compare-and-swap）。

#![cfg(feature = "opendal")]

use tower_agent_sandbox::{MountMode, VfsPath, WorkspaceBuilder, WorkspaceId};

fn workspace() -> tower_agent_sandbox::Workspace {
    WorkspaceBuilder::new(WorkspaceId::new("cas"))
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
async fn modify_appends_once_and_reports_change() {
    let workspace = workspace();
    let file = workspace.resolve("a.txt").unwrap();
    workspace.write(&file, b"one").await.unwrap();

    let outcome = workspace
        .modify(&file, 3, |bytes| {
            let mut next = bytes.to_vec();
            next.extend_from_slice(b"-two");
            Some(next)
        })
        .await
        .unwrap();
    assert!(outcome.changed);
    assert_eq!(outcome.attempts, 1);
    assert_eq!(workspace.read(&file).await.unwrap(), b"one-two");
}

#[tokio::test]
async fn modify_can_abort_without_writing() {
    let workspace = workspace();
    let file = workspace.resolve("a.txt").unwrap();
    workspace.write(&file, b"keep").await.unwrap();

    let outcome = workspace.modify(&file, 3, |_| None).await.unwrap();
    assert!(!outcome.changed);
    assert_eq!(workspace.read(&file).await.unwrap(), b"keep");
}

#[tokio::test]
async fn concurrent_modifies_are_serialized_in_process() {
    let workspace = workspace();
    let file = workspace.resolve("counter.txt").unwrap();
    workspace.write(&file, b"").await.unwrap();

    let mut tasks = Vec::new();
    for _ in 0..8 {
        let workspace = workspace.clone();
        let file = file.clone();
        tasks.push(tokio::spawn(async move {
            workspace
                .modify(&file, 3, |bytes| {
                    let mut next = bytes.to_vec();
                    next.push(b'x');
                    Some(next)
                })
                .await
                .unwrap();
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }

    // 8 次并发追加都必须生效（进程内按路径互斥，没有丢更新）。
    assert_eq!(workspace.read(&file).await.unwrap(), b"xxxxxxxx");
}

#[tokio::test]
async fn modify_keeps_existing_content_when_backend_has_no_conditional_write() {
    let workspace = workspace();
    let file = workspace.resolve("plain.txt").unwrap();
    workspace.write(&file, b"abc").await.unwrap();

    // Memory/Fs 都没有 if_match：退化为进程内互斥 + 普通写，语义仍然正确。
    let outcome = workspace
        .modify(&file, 3, |bytes| Some([bytes, b"d"].concat()))
        .await
        .unwrap();
    assert!(outcome.changed);
    assert_eq!(workspace.read(&file).await.unwrap(), b"abcd");
}
