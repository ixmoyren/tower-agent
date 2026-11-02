//! FUSE3 真实挂载验证（需要 `/dev/fuse` 与 `fusermount3`）。
//!
//! 这些用例默认 `#[ignore]`：普通 `cargo test` 不会尝试挂载。开发机或
//! 具备 FUSE 的 CI 用下面的命令运行：
//!
//! ```sh
//! cargo test -p tower-agent-vfs --features mount-unix --test fuse_runtime -- --ignored --nocapture
//! ```

#![cfg(all(feature = "mount-unix", unix, feature = "opendal"))]

use std::path::Path;

use tower_agent_vfs::{MountOptions, Workspace};

/// 挂载点必须在挂载前存在且为空目录。
fn mountpoint() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("mnt");
    std::fs::create_dir(&path).expect("mkdir mountpoint");
    (dir, path)
}

fn workspace() -> Workspace {
    Workspace::memory().expect("memory workspace")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires /dev/fuse and fusermount3"]
async fn fuse_round_trip_covers_posix_file_operations() {
    let workspace = workspace();
    workspace
        .write(&workspace.resolve("hello.txt").unwrap(), b"hello")
        .await
        .unwrap();
    let (_temp, mnt) = mountpoint();

    let handle = tower_agent_vfs::mount_unix(workspace.clone(), MountOptions::default(), Some(mnt.clone()))
        .await
        .expect("fuse mount");

    // 1. 读挂载点里已有的文件。
    assert_eq!(
        std::fs::read(mnt.join("hello.txt")).unwrap(),
        b"hello",
        "existing file must be visible through the mount"
    );

    // 2. 创建新文件并经工作区读回。
    {
        use std::io::Write as _;
        let mut file = std::fs::File::create(mnt.join("created.txt")).unwrap();
        file.write_all(b"from-fuse").unwrap();
        // `fsync` 是明确的持久化屏障（映射到 MountFs::flush）。
        file.sync_all().unwrap();
    }
    assert_eq!(
        workspace.read(&workspace.resolve("created.txt").unwrap()).await.unwrap(),
        b"from-fuse"
    );

    // 3. 目录：mkdir / readdir / rmdir。
    std::fs::create_dir(mnt.join("dir")).unwrap();
    std::fs::write(mnt.join("dir/inner.txt"), b"inner").unwrap();
    let mut names: Vec<String> = std::fs::read_dir(mnt.join("dir"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, vec!["inner.txt".to_owned()]);
    assert!(std::fs::remove_dir(mnt.join("dir")).is_err(), "non-empty rmdir must fail");

    // 4. 改名。
    std::fs::rename(mnt.join("created.txt"), mnt.join("renamed.txt")).unwrap();
    assert_eq!(
        workspace.read(&workspace.resolve("renamed.txt").unwrap()).await.unwrap(),
        b"from-fuse"
    );
    assert!(workspace.stat(&workspace.resolve("created.txt").unwrap()).await.is_err());

    // 5. truncate：先写长内容再截断。
    std::fs::write(mnt.join("big.txt"), b"0123456789").unwrap();
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(mnt.join("big.txt"))
        .unwrap();
    file.set_len(4).unwrap();
    drop(file);
    assert_eq!(
        workspace.read(&workspace.resolve("big.txt").unwrap()).await.unwrap(),
        b"0123",
        "truncate must survive release"
    );

    // 6. O_TRUNC 写。
    std::fs::write(mnt.join("big.txt"), b"xy").unwrap();
    assert_eq!(
        workspace.read(&workspace.resolve("big.txt").unwrap()).await.unwrap(),
        b"xy"
    );

    // 7. 删除。
    std::fs::remove_file(mnt.join("renamed.txt")).unwrap();
    assert!(workspace.stat(&workspace.resolve("renamed.txt").unwrap()).await.is_err());

    // 8. 目录项里 `.` 与 `..` 各出现一次（FUSE 适配器不再重复添加）。
    let listing = std::process::Command::new("ls")
        .arg("-a")
        .arg(mnt.join("dir"))
        .output()
        .expect("ls");
    let listing = String::from_utf8_lossy(&listing.stdout);
    let names: Vec<&str> = listing.split_whitespace().collect();
    assert_eq!(
        names.iter().filter(|name| **name == ".").count(),
        1,
        "duplicate `.` entries: {names:?}"
    );
    assert_eq!(
        names.iter().filter(|name| **name == "..").count(),
        1,
        "duplicate `..` entries: {names:?}"
    );

    // 9. 元数据：mode 来自工作区，目录是 0o755。
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(mnt.join("dir")).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);

    // 10. statfs：`df` 不应显示 4 KiB 的假容量。
    let df = std::process::Command::new("df")
        .arg("-k")
        .arg(&mnt)
        .output()
        .expect("df");
    let df = String::from_utf8_lossy(&df.stdout);
    let line = df.lines().nth(1).unwrap_or_default();
    let total_kb: u64 = line
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    assert!(
        total_kb > 1024,
        "statfs must report a usable capacity, got {total_kb} KiB ({line:?})"
    );

    handle.unmount_async().await;
    assert!(!is_mounted(&mnt), "mount must be gone after unmount");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires /dev/fuse and fusermount3"]
async fn fuse_read_only_mount_rejects_writes() {
    let workspace = workspace();
    workspace
        .write(&workspace.resolve("a.txt").unwrap(), b"x")
        .await
        .unwrap();
    let (_temp, mnt) = mountpoint();
    let handle = tower_agent_vfs::mount_unix(
        workspace.clone(),
        MountOptions {
            read_only: true,
        },
        Some(mnt.clone()),
    )
    .await
    .expect("fuse mount");

    assert_eq!(std::fs::read(mnt.join("a.txt")).unwrap(), b"x");
    // 只读挂载点上的写入必须失败（内核直接 EROFS，或工作区返回 ReadOnly）。
    assert!(std::fs::write(mnt.join("b.txt"), b"y").is_err());

    handle.unmount_async().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires /dev/fuse and fusermount3"]
async fn fuse_unmount_releases_a_busy_mountpoint() {
    let workspace = workspace();
    workspace
        .write(&workspace.resolve("a.txt").unwrap(), b"x")
        .await
        .unwrap();
    let (_temp, mnt) = mountpoint();
    let handle = tower_agent_vfs::mount_unix(workspace, MountOptions::default(), Some(mnt.clone()))
        .await
        .expect("fuse mount");

    // 保持目录句柄打开，模拟 busy 挂载点。
    let held = std::fs::read_dir(&mnt).unwrap();
    assert!(mnt.join("a.txt").exists());

    handle.unmount_async().await;
    drop(held);
    assert!(!is_mounted(&mnt), "mount must be gone even with open handles");
}

fn is_mounted(mountpoint: &Path) -> bool {
    // /proc/self/mounts 里出现该挂载点即视为仍挂载。
    let Ok(mounts) = std::fs::read_to_string("/proc/self/mounts") else {
        return false;
    };
    let target = mountpoint.to_string_lossy();
    mounts
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .any(|mount| mount == target)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires /dev/fuse and fusermount3"]
async fn fuse_multi_block_writes_and_appends() {
    let workspace = workspace();
    let (_temp, mnt) = mountpoint();
    let handle = tower_agent_vfs::mount_unix(workspace.clone(), MountOptions::default(), Some(mnt.clone()))
        .await
        .expect("fuse mount");

    // 超过 MAX_WRITE（128 KiB）的数据会被内核拆成多次 write。
    let payload: Vec<u8> = (0..300 * 1024).map(|index| (index % 251) as u8).collect();
    std::fs::write(mnt.join("big.bin"), &payload).unwrap();
    assert_eq!(
        workspace.read(&workspace.resolve("big.bin").unwrap()).await.unwrap(),
        payload,
        "multi-block write must round-trip through the workspace"
    );
    assert_eq!(std::fs::read(mnt.join("big.bin")).unwrap(), payload);

    // 追加写。
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(mnt.join("big.bin"))
        .unwrap();
    file.write_all(b"tail").unwrap();
    file.sync_all().unwrap();
    drop(file);
    let stored = workspace.read(&workspace.resolve("big.bin").unwrap()).await.unwrap();
    assert_eq!(stored.len(), payload.len() + 4);
    assert_eq!(&stored[payload.len()..], b"tail");

    handle.unmount_async().await;
}


#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires /dev/fuse and fusermount3"]
async fn shell_commands_can_run_inside_the_mounted_workspace() {
    // Memory 工作区没有宿主根，`mount_execution_root` 会走 FUSE。
    let workspace = Workspace::memory().unwrap();
    workspace
        .write(&workspace.resolve("a.txt").unwrap(), b"hello from vfs")
        .await
        .unwrap();

    // `mount_execution_root` 是 shell/monty/wasmtime 拿执行根的入口。
    let root = workspace.mount_execution_root().await.expect("mount");
    assert!(
        matches!(root, tower_agent_vfs::ExecutionRoot::Mounted(_)),
        "non-local workspace must be mounted for execution"
    );

    let output = std::process::Command::new("sh")
        .arg("-c")
        .arg("cat a.txt && echo ok")
        .current_dir(root.path())
        .output()
        .expect("run shell in mount");
    assert!(
        output.status.success(),
        "shell failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "hello from vfsok\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires /dev/fuse and fusermount3"]
async fn nested_mounts_are_visible_through_fuse() {
    let root = tempfile::tempdir().unwrap();
    let extra = tempfile::tempdir().unwrap();
    std::fs::write(extra.path().join("report.csv"), b"a,b\n").unwrap();

    let workspace = Workspace::local(root.path()).unwrap();
    workspace
        .mount_host(
            extra.path(),
            tower_agent_vfs::VfsPath::parse("/data").unwrap(),
            tower_agent_vfs::MountMode::ReadWrite,
        )
        .unwrap();

    let (_temp, mnt) = mountpoint();
    let handle = tower_agent_vfs::mount_unix(workspace.clone(), MountOptions::default(), Some(mnt.clone()))
        .await
        .expect("fuse mount");

    // 挂载点与祖先目录由命名空间合成，宿主根里并没有 `data/`。
    assert!(mnt.join("data").is_dir(), "/data must be visible");
    assert_eq!(std::fs::read(mnt.join("data/report.csv")).unwrap(), b"a,b\n");

    // 通过挂载点写入，落到额外挂载对应的宿主目录。
    std::fs::write(mnt.join("data/new.txt"), b"new").unwrap();
    assert_eq!(std::fs::read(extra.path().join("new.txt")).unwrap(), b"new");

    handle.unmount_async().await;
}
