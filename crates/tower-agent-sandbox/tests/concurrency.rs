//! 多 Workspace / 多会话并发读写同一宿主目录。

use std::sync::Arc;

use tower_agent_sandbox::{VfsPath, Workspace};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_modify_across_workspaces_does_not_lose_updates() {
    let dir = tempfile::tempdir().unwrap();
    // 两个独立 Workspace 实例指向同一个宿主目录（模拟两个会话 / subagent）。
    let first = Workspace::local(dir.path()).unwrap();
    let second = Workspace::local(dir.path()).unwrap();
    let file = first.resolve("counter.txt").unwrap();
    first.write(&file, b"").await.unwrap();

    let mut tasks = Vec::new();
    for index in 0..40 {
        let workspace = if index % 2 == 0 {
            first.clone()
        } else {
            second.clone()
        };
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

    // 全局路径锁按宿主根共享：40 次并发追加必须全部生效。
    assert_eq!(first.read(&file).await.unwrap(), vec![b'x'; 40]);
    assert_eq!(second.read(&file).await.unwrap(), vec![b'x'; 40]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_write_and_modify_are_serialized() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Arc::new(Workspace::local(dir.path()).unwrap());
    let file = workspace.resolve("value.txt").unwrap();
    workspace.write(&file, b"0").await.unwrap();

    let mut tasks = Vec::new();
    for index in 0..10 {
        let workspace = Arc::clone(&workspace);
        let file = file.clone();
        tasks.push(tokio::spawn(async move {
            if index % 2 == 0 {
                workspace
                    .modify(&file, 3, |bytes| {
                        let mut next = bytes.to_vec();
                        next.push(b'+');
                        Some(next)
                    })
                    .await
                    .unwrap();
            } else {
                // 整文件覆盖不会插进 modify 的读-改-写窗口里。
                workspace.write(&file, b"W").await.unwrap();
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    // 无论顺序如何，文件内容始终是“某一次写入的完整结果”，不是半截拼接。
    let content = workspace.read(&file).await.unwrap();
    assert!(
        content == b"W" || content == b"0+" || content.starts_with(b"W"),
        "unexpected interleaving: {:?}",
        String::from_utf8_lossy(&content)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rename_does_not_deadlock_while_copying() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::local(dir.path()).unwrap();
    workspace
        .write_with(
            &workspace.resolve("src/a.txt").unwrap(),
            b"a",
            tower_agent_sandbox::WriteOptions {
                create_parent: true,
                ..tower_agent_sandbox::WriteOptions::default()
            },
        )
        .await
        .unwrap();

    let from = VfsPath::parse("/src").unwrap();
    let to = VfsPath::parse("/dst").unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), workspace.rename(&from, &to))
        .await
        .expect("rename must not deadlock")
        .unwrap();
    assert_eq!(
        workspace.read(&VfsPath::parse("/dst/a.txt").unwrap()).await.unwrap(),
        b"a"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cross_mount_rename_falls_back_without_self_deadlock() {
    let workspace = tower_agent_sandbox::WorkspaceBuilder::new(
        tower_agent_sandbox::WorkspaceId::new("cross-mount"),
    )
    .mount(
        VfsPath::root(),
        tower_agent_sandbox::memory_operator(),
        tower_agent_sandbox::MountMode::ReadWrite,
    )
    .unwrap()
    .mount(
        VfsPath::parse("/m").unwrap(),
        tower_agent_sandbox::memory_operator(),
        tower_agent_sandbox::MountMode::ReadWrite,
    )
    .unwrap()
    .build()
    .unwrap();

    workspace
        .write_with(
            &workspace.resolve("src/a.txt").unwrap(),
            b"a",
            tower_agent_sandbox::WriteOptions {
                create_parent: true,
                ..tower_agent_sandbox::WriteOptions::default()
            },
        )
        .await
        .unwrap();

    // 跨挂载：走 copy + delete fallback，而 rename 已经持有 from/to 的锁。
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        workspace.rename(
            &VfsPath::parse("/src").unwrap(),
            &VfsPath::parse("/m/dst").unwrap(),
        ),
    )
    .await
    .expect("cross-mount rename must not self-deadlock")
    .unwrap();

    assert_eq!(
        workspace
            .read(&VfsPath::parse("/m/dst/a.txt").unwrap())
            .await
            .unwrap(),
        b"a"
    );
    assert!(workspace.stat(&VfsPath::parse("/src").unwrap()).await.is_err());
}
