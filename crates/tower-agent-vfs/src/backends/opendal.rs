//! OpenDAL 后端：Memory / S3 / GCS 等远端存储。
//!
//! 本地工作区默认用 [`StdFsBackend`](crate::StdFsBackend)；只有需要非本地
//! 存储、或者用户显式传入了 `opendal::Operator` 时才走这里（`opendal` feature）。

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use opendal::{EntryMode, ErrorKind, Operator};

use crate::{
    backend::{Backend, BackendCapabilities, BackendEntry, BackendMetadata, WriteOptions},
    VfsError, VfsKind,
};

/// 包一个 OpenDAL `Operator` 的后端。
#[derive(Debug, Clone)]
pub struct OpenDalBackend {
    operator: Operator,
}

impl OpenDalBackend {
    /// 用 `Operator` 构造。
    #[must_use]
    pub fn new(operator: Operator) -> Self {
        Self { operator }
    }

    /// 底层 `Operator`。
    #[must_use]
    pub fn operator(&self) -> &Operator {
        &self.operator
    }

    fn map_error(key: &str, error: opendal::Error) -> VfsError {
        match error.kind() {
            ErrorKind::NotFound => VfsError::NotFound(key.to_owned()),
            ErrorKind::PermissionDenied => VfsError::PermissionDenied(key.to_owned()),
            ErrorKind::ConditionNotMatch => VfsError::ConditionNotMatch(format!("{key}: {error}")),
            ErrorKind::IsADirectory => VfsError::IsADirectory(format!("{key}: {error}")),
            ErrorKind::NotADirectory => VfsError::NotADirectory(format!("{key}: {error}")),
            ErrorKind::Unsupported => VfsError::Unsupported {
                operation: "storage operation".to_owned(),
                message: format!("{key}: {error}"),
            },
            _ => VfsError::Backend(format!("{key}: {error}")),
        }
    }

    fn list_key(key: &str) -> String {
        let key = key.trim_matches('/');
        if key.is_empty() {
            String::new()
        } else {
            format!("{key}/")
        }
    }

    fn timestamp_to_system(timestamp: opendal::raw::Timestamp) -> SystemTime {
        let inner = timestamp.into_inner();
        let seconds = inner.as_second();
        let nanos = inner.subsec_nanosecond().max(0) as u32;
        if seconds >= 0 {
            UNIX_EPOCH + Duration::new(seconds as u64, nanos)
        } else {
            UNIX_EPOCH - Duration::new(seconds.unsigned_abs(), nanos)
        }
    }

    async fn stat_with_dir_fallback(&self, key: &str) -> Result<opendal::Metadata, VfsError> {
        let mut metadata = self.operator.stat(key).await;
        if metadata
            .as_ref()
            .is_err_and(|error| error.kind() == ErrorKind::NotFound)
            && !key.trim_matches('/').is_empty()
        {
            metadata = self.operator.stat(&format!("{}/", key.trim_end_matches('/'))).await;
        }
        metadata.map_err(|error| Self::map_error(key, error))
    }
}

#[async_trait]
impl Backend for OpenDalBackend {
    async fn read(&self, key: &str) -> Result<Vec<u8>, VfsError> {
        self.operator
            .read(key)
            .await
            .map(|buffer| buffer.to_vec())
            .map_err(|error| Self::map_error(key, error))
    }

    async fn read_range(&self, key: &str, start: u64, end: u64) -> Result<Vec<u8>, VfsError> {
        if end <= start {
            return Ok(Vec::new());
        }
        match self
            .operator
            .read_with(key)
            .range(start..end)
            .await
        {
            Ok(buffer) => Ok(buffer.to_vec()),
            Err(error) if error.kind() == ErrorKind::Unsupported => {
                let data = self.read(key).await?;
                let start = usize::try_from(start).unwrap_or(usize::MAX).min(data.len());
                let end = usize::try_from(end).unwrap_or(usize::MAX).min(data.len());
                Ok(data[start..end].to_vec())
            }
            Err(error) => Err(Self::map_error(key, error)),
        }
    }

    async fn stat(&self, key: &str) -> Result<BackendMetadata, VfsError> {
        let metadata = self.stat_with_dir_fallback(key).await?;
        Ok(BackendMetadata {
            kind: match metadata.mode() {
                EntryMode::DIR => VfsKind::Directory,
                _ => VfsKind::File,
            },
            len: metadata.content_length(),
            etag: metadata.etag().map(str::to_owned),
            last_modified: metadata.last_modified().map(Self::timestamp_to_system),
            content_type: metadata.content_type().map(str::to_owned),
            mode: None,
        })
    }

    async fn list(&self, key: &str, recursive: bool) -> Result<Vec<BackendEntry>, VfsError> {
        let entries = self
            .operator
            .list_with(&Self::list_key(key))
            .recursive(recursive)
            .await
            .map_err(|error| Self::map_error(key, error))?;
        Ok(entries
            .into_iter()
            .map(|entry| BackendEntry {
                key: entry.path().trim_matches('/').to_owned(),
                kind: match entry.metadata().mode() {
                    EntryMode::DIR => VfsKind::Directory,
                    _ => VfsKind::File,
                },
                len: entry.metadata().content_length(),
            })
            .collect())
    }

    async fn write(
        &self,
        key: &str,
        data: &[u8],
        options: &WriteOptions,
    ) -> Result<(), VfsError> {
        let buffer = opendal::Buffer::from(data.to_vec());
        let mut write = self.operator.write_with(key, buffer);
        if !options.overwrite {
            write = write.if_not_exists(true);
        }
        if let Some(etag) = options.if_match.as_deref() {
            write = write.if_match(etag);
        }
        write
            .await
            .map(|_| ())
            .map_err(|error| Self::map_error(key, error))
    }

    async fn create_dir(&self, key: &str) -> Result<(), VfsError> {
        match self
            .operator
            .create_dir(&format!("{}/", key.trim_matches('/')))
            .await
        {
            Ok(()) => Ok(()),
            // 对象存储可能不支持目录：create_dir 视为 no-op。
            Err(error) if error.kind() == ErrorKind::Unsupported => Ok(()),
            Err(error) => Err(Self::map_error(key, error)),
        }
    }

    async fn delete(&self, key: &str, recursive: bool) -> Result<(), VfsError> {
        let key = key.trim_matches('/').to_owned();
        if recursive {
            match self.operator.delete_with(&key).recursive(true).await {
                Ok(()) => Ok(()),
                // 目录可能只以 `d/` 的形式存在。
                Err(error) if error.kind() == ErrorKind::NotFound => self
                    .operator
                    .delete_with(&format!("{key}/"))
                    .recursive(true)
                    .await
                    .map_err(|error| Self::map_error(&key, error)),
                Err(error) => Err(Self::map_error(&key, error)),
            }
        } else {
            match self.operator.delete(&key).await {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == ErrorKind::NotFound => self
                    .operator
                    .delete(&format!("{key}/"))
                    .await
                    .map_err(|error| Self::map_error(&key, error)),
                Err(error) => Err(Self::map_error(&key, error)),
            }
        }
    }

    async fn rename(&self, from: &str, to: &str) -> Result<(), VfsError> {
        self.operator
            .rename(from, to)
            .await
            .map_err(|error| Self::map_error(from, error))
    }

    fn capabilities(&self) -> BackendCapabilities {
        let capability = self.operator.info().capability();
        BackendCapabilities {
            read: capability.read,
            write: capability.write,
            list: capability.list,
            rename: capability.rename,
            copy: capability.copy,
            create_dir: capability.create_dir,
            append: capability.write_can_append,
            read_if_match: capability.read_with_if_match,
            write_if_match: capability.write_with_if_match,
            write_if_not_exists: capability.write_with_if_not_exists,
        }
    }
}
