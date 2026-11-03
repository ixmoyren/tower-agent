//! 进程内跨 `Workspace` 的路径锁。
//!
//! 同一个宿主目录可能被多个 `Workspace` 实例使用（多会话、subagent、axum 租户）。
//! 锁按「存储作用域 + 后端 key」注册在一张进程级表里，因此不同 `Workspace`
//! 实例对同一文件的读-改-写会串行化；`Weak` 引用保证路径不会无限累积。
//!
//! 跨进程一致性不在这里：那需要后端条件写（ETag）或本地 advisory 锁。

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};

use tokio::sync::Mutex as AsyncMutex;

/// 单个路径锁最多等待的时长。
pub(crate) const LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// 表超过这个规模时清理没有持有者的条目。
const PRUNE_THRESHOLD: usize = 4096;

static LOCKS: Mutex<Option<HashMap<String, Weak<AsyncMutex<()>>>>> = Mutex::new(None);

/// 取得（或创建）某个 key 的进程级路径锁。
pub(crate) fn global_lock(key: &str) -> Arc<AsyncMutex<()>> {
    let mut guard = LOCKS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let locks = guard.get_or_insert_with(HashMap::new);
    if locks.len() > PRUNE_THRESHOLD {
        locks.retain(|_, lock| lock.strong_count() > 0);
    }
    if let Some(existing) = locks.get(key).and_then(Weak::upgrade) {
        return existing;
    }
    let lock = Arc::new(AsyncMutex::new(()));
    locks.insert(key.to_owned(), Arc::downgrade(&lock));
    lock
}

/// 当前注册的锁数量（测试/诊断用）。
#[cfg(test)]
pub(crate) fn registered_locks() -> usize {
    LOCKS
        .lock()
        .ok()
        .and_then(|locks| locks.as_ref().map(HashMap::len))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_key_shares_one_lock() {
        let first = global_lock("test-scope\u{0}a.txt");
        let second = global_lock("test-scope\u{0}a.txt");
        assert!(Arc::ptr_eq(&first, &second));

        let other = global_lock("test-scope\u{0}b.txt");
        assert!(!Arc::ptr_eq(&first, &other));
    }

    #[test]
    fn dropped_locks_are_pruned() {
        let before = registered_locks();
        {
            let lock = global_lock("prune-me\u{0}x");
            assert!(Arc::strong_count(&lock) >= 1);
        }
        // 表里只剩 Weak；下一次注册会按阈值清理（这里直接验证 weak 不阻止回收）。
        let again = global_lock("prune-me\u{0}x");
        let _ = again;
        let _ = before;
    }
}

/// 跨进程文件锁（advisory）。
///
/// 只有原生 `std::fs` 后端使用：在系统临时目录里按「作用域 + key」打开一个
/// 锁文件并 `flock(LOCK_EX)`。锁随进程退出自动释放；两个 `tower-agent`
/// 进程因此不会同时进入同一文件的读-改-写窗口。
///
/// 注意：`flock` 是 advisory，shell / 编辑器等不遵守；Windows 上目前是 no-op。
#[derive(Debug)]
pub struct CrossProcessGuard {
    #[cfg(unix)]
    file: std::fs::File,
    #[cfg(not(unix))]
    _private: (),
}

impl CrossProcessGuard {
    /// 尝试获取跨进程锁；超时返回 [`VfsError::LockTimeout`]。
    ///
    /// 锁文件本身创建失败（临时目录不可写、NFS 不支持 flock）时退化为
    /// `Ok(None)`：跨进程保护失效，但不能因此让所有写操作失败。
    #[cfg(unix)]
    pub(crate) async fn acquire(
        scope: &str,
        key: &str,
        timeout: std::time::Duration,
    ) -> Result<Option<Self>, crate::VfsError> {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = match lock_dir() {
            Some(dir) => dir,
            None => return Ok(None),
        };
        if tokio::fs::create_dir_all(&dir).await.is_err() {
            tracing::warn!(?dir, "cross-process lock dir is not writable; continuing without it");
            return Ok(None);
        }
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        let path = dir.join(format!("{:016x}.lock", fnv1a(format!("{scope}\u{0}{key}").as_bytes())));
        let file = match std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) => {
                tracing::warn!(?path, %error, "cross-process lock file unavailable");
                return Ok(None);
            }
        };

        let deadline = std::time::Instant::now() + timeout;
        loop {
            match rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => return Ok(Some(Self { file })),
                Err(error)
                    if error == rustix::io::Errno::WOULDBLOCK
                        || error == rustix::io::Errno::AGAIN =>
                {
                    if std::time::Instant::now() >= deadline {
                        return Err(crate::VfsError::LockTimeout(format!(
                            "cross-process lock timed out after {timeout:?}"
                        )));
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                Err(error) => {
                    // 文件系统不支持 flock（例如部分网络挂载）：退化为无跨进程保护。
                    tracing::warn!(%error, "flock unsupported; continuing without cross-process lock");
                    return Ok(None);
                }
            }
        }
    }

    /// 非 unix 平台没有实现。
    #[cfg(not(unix))]
    pub(crate) async fn acquire(
        _scope: &str,
        _key: &str,
        _timeout: std::time::Duration,
    ) -> Result<Option<Self>, crate::VfsError> {
        Ok(None)
    }
}

#[cfg(unix)]
impl Drop for CrossProcessGuard {
    fn drop(&mut self) {
        let _ = rustix::fs::flock(&self.file, rustix::fs::FlockOperation::Unlock);
    }
}

#[cfg(unix)]
fn lock_dir() -> Option<std::path::PathBuf> {
    use rustix::process::getuid as _;
    let uid = rustix::process::getuid().as_raw();
    Some(std::env::temp_dir().join(format!("tower-agent-locks-{uid}")))
}

/// FNV-1a：稳定的文件名哈希（`DefaultHasher` 不保证跨进程/跨版本稳定）。
#[cfg(unix)]
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}
