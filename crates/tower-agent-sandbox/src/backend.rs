//! 存储后端抽象。
//!
//! [`Workspace`](crate::Workspace) 只依赖这个 trait：本地工作区默认使用
//! [`StdFsBackend`](crate::StdFsBackend)（`tokio::fs`），需要 Memory / S3 等
//! 远端后端时使用 OpenDAL（`opendal` feature）。

use std::{path::Path, time::SystemTime};

use async_trait::async_trait;

use crate::{VfsError, VfsKind};

/// 写选项（与 [`Workspace`](crate::Workspace) 的 `WriteOptions` 同一类型）。
///
/// `create_parent` 由 `Workspace` 处理（它需要知道挂载表）；后端只需关心
/// `overwrite` / `atomic` / `if_match`。
#[derive(Debug, Clone)]
pub struct WriteOptions {
    /// 自动创建父目录。
    pub create_parent: bool,
    /// 覆盖已有文件；`false` 时已存在则返回条件失败。
    pub overwrite: bool,
    /// 请求原子写（后端能保证时由后端实现）。
    pub atomic: bool,
    /// 乐观并发：仅当远端 ETag 匹配时写入。
    pub if_match: Option<String>,
}

impl Default for WriteOptions {
    fn default() -> Self {
        Self {
            create_parent: false,
            overwrite: true,
            atomic: false,
            if_match: None,
        }
    }
}

/// 后端返回的元数据。
#[derive(Debug, Clone)]
pub struct BackendMetadata {
    /// 文件类型。
    pub kind: VfsKind,
    /// 字节数。
    pub len: u64,
    /// ETag（后端支持时）。
    pub etag: Option<String>,
    /// 最后修改时间。
    pub last_modified: Option<SystemTime>,
    /// Content-Type（后端支持时）。
    pub content_type: Option<String>,
    /// POSIX 权限位（本地文件系统才有）。
    pub mode: Option<u32>,
}

/// 后端的目录项；`key` 是相对后端根的路径（不含前导 `/`）。
#[derive(Debug, Clone)]
pub struct BackendEntry {
    /// 后端 key。
    pub key: String,
    /// 文件类型。
    pub kind: VfsKind,
    /// 字节数。
    pub len: u64,
}

/// 后端能力（由具体实现报告）。
#[derive(Debug, Clone, Copy, Default)]
pub struct BackendCapabilities {
    /// 可读。
    pub read: bool,
    /// 可写。
    pub write: bool,
    /// 可列目录。
    pub list: bool,
    /// 原生 `rename`。
    pub rename: bool,
    /// 原生 `copy`。
    pub copy: bool,
    /// 可创建目录。
    pub create_dir: bool,
    /// 可追加。
    pub append: bool,
    /// 读支持 if-match。
    pub read_if_match: bool,
    /// 写支持 if-match。
    pub write_if_match: bool,
    /// 写支持 if-not-exists。
    pub write_if_not_exists: bool,
}

/// 存储后端。
///
/// 错误里的路径使用后端 key（不含前导 `/`）；`Workspace` 负责虚拟路径语义、
/// 配额、审计与命名空间合成。
#[async_trait]
pub trait Backend: Send + Sync + std::fmt::Debug {
    /// 读取整个对象。
    async fn read(&self, key: &str) -> Result<Vec<u8>, VfsError>;

    /// 读取 `[start, end)`；不支持的实现可以退化为整读后切片。
    async fn read_range(&self, key: &str, start: u64, end: u64) -> Result<Vec<u8>, VfsError> {
        if end <= start {
            return Ok(Vec::new());
        }
        let data = self.read(key).await?;
        let start = usize::try_from(start).unwrap_or(usize::MAX).min(data.len());
        let end = usize::try_from(end).unwrap_or(usize::MAX).min(data.len());
        Ok(data[start..end].to_vec())
    }

    /// 读取元数据。
    async fn stat(&self, key: &str) -> Result<BackendMetadata, VfsError>;

    /// 列出目录（`key` 为空表示后端根）。
    async fn list(&self, key: &str, recursive: bool) -> Result<Vec<BackendEntry>, VfsError>;

    /// 写入整个对象。
    async fn write(
        &self,
        key: &str,
        data: &[u8],
        options: &WriteOptions,
    ) -> Result<(), VfsError>;

    /// 创建目录（实现可以是幂等的）。
    async fn create_dir(&self, key: &str) -> Result<(), VfsError>;

    /// 删除文件或目录。
    async fn delete(&self, key: &str, recursive: bool) -> Result<(), VfsError>;

    /// 在指定偏移写入（不存在时创建）。
    ///
    /// 默认实现是读-改-写；后端能直接 seek 时可以覆盖以降低放大。
    async fn write_at(&self, key: &str, offset: u64, data: &[u8]) -> Result<(), VfsError> {
        let mut bytes = match self.read(key).await {
            Ok(bytes) => bytes,
            Err(VfsError::NotFound(_)) => Vec::new(),
            Err(error) => return Err(error),
        };
        let offset = usize::try_from(offset)
            .map_err(|_| VfsError::InvalidPath(format!("offset {offset} too large")))?;
        let end = offset
            .checked_add(data.len())
            .ok_or_else(|| VfsError::InvalidPath("write range overflows".to_owned()))?;
        if bytes.len() < end {
            bytes.resize(end, 0);
        }
        bytes[offset..end].copy_from_slice(data);
        self.write(key, &bytes, &WriteOptions::default()).await
    }

    /// 截断/扩展到指定长度。
    async fn set_len(&self, key: &str, len: u64) -> Result<(), VfsError> {
        let mut bytes = self.read(key).await?;
        let len = usize::try_from(len)
            .map_err(|_| VfsError::InvalidPath(format!("size {len} too large")))?;
        bytes.resize(len, 0);
        self.write(key, &bytes, &WriteOptions::default()).await
    }

    /// 设置访问/修改时间；不支持时返回 [`VfsError::Unsupported`]。
    async fn set_times(
        &self,
        _key: &str,
        _accessed: Option<std::time::SystemTime>,
        _modified: Option<std::time::SystemTime>,
    ) -> Result<(), VfsError> {
        Err(VfsError::Unsupported {
            operation: "set_times".to_owned(),
            message: "backend does not support setting times".to_owned(),
        })
    }

    /// 设置 POSIX 权限位；不支持时返回 [`VfsError::Unsupported`]。
    async fn set_mode(&self, _key: &str, _mode: u32) -> Result<(), VfsError> {
        Err(VfsError::Unsupported {
            operation: "set_mode".to_owned(),
            message: "backend does not support chmod".to_owned(),
        })
    }

    /// 创建符号链接；`target` 是链接内容。不支持时返回 [`VfsError::Unsupported`]。
    async fn symlink(&self, _target: &str, _link: &str) -> Result<(), VfsError> {
        Err(VfsError::Unsupported {
            operation: "symlink".to_owned(),
            message: "backend does not support symlinks".to_owned(),
        })
    }

    /// 读取符号链接目标。
    async fn read_link(&self, _key: &str) -> Result<String, VfsError> {
        Err(VfsError::Unsupported {
            operation: "read_link".to_owned(),
            message: "backend does not support symlinks".to_owned(),
        })
    }

    /// 原生重命名；不支持时返回 [`VfsError::Unsupported`]，由上层退化为 copy + delete。
    async fn rename(&self, _from: &str, _to: &str) -> Result<(), VfsError> {
        Err(VfsError::Unsupported {
            operation: "rename".to_owned(),
            message: "backend does not support native rename".to_owned(),
        })
    }

    /// 能力报告。
    fn capabilities(&self) -> BackendCapabilities;

    /// 宿主目录（仅原生 `Fs` 后端有）。
    fn host_root(&self) -> Option<&Path> {
        None
    }

    /// 跨进程 advisory 锁；后端不支持时返回 `Ok(None)`。
    ///
    /// `Workspace` 在进程内路径锁之后获取它，保证多个 `tower-agent` 进程
    /// 不会同时进入同一文件的读-改-写窗口。
    async fn cross_process_lock(
        &self,
        _key: &str,
        _timeout: std::time::Duration,
    ) -> Result<Option<crate::CrossProcessGuard>, VfsError> {
        Ok(None)
    }

    /// 进程内路径锁的作用域：指向同一份存储的后端必须返回相同值。
    ///
    /// 本地后端用规范化的宿主根；远端后端返回 `None`（跨进程一致性交给
    /// 后端的条件写，进程内只按 `Workspace` 实例隔离）。
    fn lock_scope(&self) -> Option<&str> {
        None
    }
}
