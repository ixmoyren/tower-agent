//! 把工作区导出成宿主临时目录（materializer）。
//!
//! shell、wasmtime、外部命令只认宿主路径；非本地工作区（Memory / S3 /
//! 多挂载本地工作区）通过这里导出一份真实目录，并在需要时把改动写回。

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use crate::{VfsError, VfsPath, Workspace};

/// 物化选项。
#[derive(Debug, Clone, Copy, Default)]
pub struct MaterializeOptions {
    /// 只读导出：`flush_back` 会被拒绝。
    pub read_only: bool,
}

impl MaterializeOptions {
    /// 可写导出（默认）。
    #[must_use]
    pub fn writable() -> Self {
        Self::default()
    }

    /// 只读导出。
    #[must_use]
    pub fn read_only() -> Self {
        Self { read_only: true }
    }
}

/// 写回统计。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MaterializeReport {
    /// 新增或内容变化的文件数。
    pub written: usize,
    /// 读取工作区时跳过的条目数（例如物化后才出现的目录）。
    pub skipped: usize,
}

/// 一份物化出来的宿主目录。
///
/// Cheap clone：所有句柄共享同一份目录与工作区；最后一个句柄 Drop 时删除
/// 目录（除非调用 [`MaterializedWorkspace::into_path`] 保留）。目录归本类型
/// 所有，因此可以安全地 `remove_dir_all`。
#[derive(Debug, Clone)]
pub struct MaterializedWorkspace {
    inner: std::sync::Arc<MaterializedInner>,
}

#[derive(Debug)]
struct MaterializedInner {
    workspace: Workspace,
    dir: PathBuf,
    read_only: bool,
    keep: AtomicBool,
}

impl Drop for MaterializedInner {
    fn drop(&mut self) {
        if !self.keep.load(Ordering::Acquire) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

impl MaterializedWorkspace {
    /// 宿主目录。
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.inner.dir
    }

    /// 是否只读导出。
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.inner.read_only
    }

    /// 把宿主目录里的新增/修改文件写回工作区。
    ///
    /// 只做“写回”和“新增”，**不删除**工作区里宿主目录缺失的文件：外部程序
    /// 可能只解压了一部分内容，静默删除风险太大。需要删除时调用方自己走
    /// `Workspace::remove`。
    pub async fn flush_back(&self) -> Result<MaterializeReport, VfsError> {
        if self.inner.read_only {
            return Err(VfsError::ReadOnly(format!(
                "materialized workspace {} is read-only",
                self.inner.dir.display()
            )));
        }
        let mut report = MaterializeReport::default();
        let mut stack = vec![self.inner.dir.clone()];
        while let Some(dir) = stack.pop() {
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(VfsError::Backend(format!("{}: {error}", dir.display())));
                }
            };
            for entry in entries {
                let entry =
                    entry.map_err(|error| VfsError::Backend(format!("{}: {error}", dir.display())))?;
                let path = entry.path();
                let file_type = entry
                    .file_type()
                    .map_err(|error| VfsError::Backend(format!("{}: {error}", path.display())))?;
                if file_type.is_dir() {
                    stack.push(path);
                    continue;
                }
                if !file_type.is_file() {
                    report.skipped += 1;
                    continue;
                }
                let relative = match path.strip_prefix(&self.inner.dir) {
                    Ok(relative) => relative,
                    Err(_) => {
                        report.skipped += 1;
                        continue;
                    }
                };
                let Some(relative) = relative.to_str() else {
                    report.skipped += 1;
                    continue;
                };
                let virtual_path = match self.inner.workspace.resolve(relative) {
                    Ok(path) => path,
                    Err(_) => {
                        report.skipped += 1;
                        continue;
                    }
                };
                let data = std::fs::read(&path)
                    .map_err(|error| VfsError::Backend(format!("{}: {error}", path.display())))?;
                let unchanged = self
                    .inner
                    .workspace
                    .read(&virtual_path)
                    .await
                    .is_ok_and(|existing| existing == data);
                if unchanged {
                    continue;
                }
                // 副本里可能有工作区还不存在的嵌套目录；写回时补齐父目录。
                self.inner
                    .workspace
                    .write_with(
                        &virtual_path,
                        &data,
                        crate::WriteOptions {
                            create_parent: true,
                            ..crate::WriteOptions::default()
                        },
                    )
                    .await?;
                report.written += 1;
            }
        }
        Ok(report)
    }

    /// 保留目录并交出所有权（调用方负责清理）。
    #[must_use]
    pub fn into_path(self) -> PathBuf {
        self.inner.keep.store(true, Ordering::Release);
        self.inner.dir.clone()
    }
}

fn temp_dir() -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "tower-agent-sandbox-materialized-{}-{seq}",
        std::process::id()
    ))
}

impl Workspace {
    /// 把工作区导出到临时目录。
    ///
    /// 目录树按 `list(recursive)` 的结果重建，文件内容通过 `read` 读取；
    /// 目录权限使用 0o755，文件在能拿到 POSIX 权限位时沿用，否则 0o644。
    pub async fn materialize(
        &self,
        options: MaterializeOptions,
    ) -> Result<MaterializedWorkspace, VfsError> {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir)
            .map_err(|error| VfsError::Backend(format!("{}: {error}", dir.display())))?;
        let root = VfsPath::root();
        let entries = match self.list(&root, true).await {
            Ok(entries) => entries,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(error);
            }
        };
        for entry in entries {
            let Some(relative) = entry.path.strip_mount(&root) else {
                continue;
            };
            if relative.is_empty() {
                continue;
            }
            let host = dir.join(&relative);
            match entry.kind {
                crate::VfsKind::Directory => {
                    if let Err(error) = std::fs::create_dir_all(&host) {
                        let _ = std::fs::remove_dir_all(&dir);
                        return Err(VfsError::Backend(format!("{}: {error}", host.display())));
                    }
                }
                crate::VfsKind::File => {
                    if let Some(parent) = host.parent()
                        && let Err(error) = std::fs::create_dir_all(parent)
                    {
                        let _ = std::fs::remove_dir_all(&dir);
                        return Err(VfsError::Backend(format!(
                            "{}: {error}",
                            parent.display()
                        )));
                    }
                    let data = match self.read(&entry.path).await {
                        Ok(data) => data,
                        Err(error) => {
                            let _ = std::fs::remove_dir_all(&dir);
                            return Err(error);
                        }
                    };
                    if let Err(error) = std::fs::write(&host, &data) {
                        let _ = std::fs::remove_dir_all(&dir);
                        return Err(VfsError::Backend(format!("{}: {error}", host.display())));
                    }
                    #[cfg(unix)]
                    if let Ok(metadata) = self.stat(&entry.path).await
                        && let Some(mode) = metadata.mode
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = std::fs::set_permissions(
                            &host,
                            std::fs::Permissions::from_mode(mode & 0o777),
                        );
                    }
                }
            }
        }
        Ok(MaterializedWorkspace {
            inner: std::sync::Arc::new(MaterializedInner {
                workspace: self.clone(),
                dir,
                read_only: options.read_only,
                keep: AtomicBool::new(false),
            }),
        })
    }
}
