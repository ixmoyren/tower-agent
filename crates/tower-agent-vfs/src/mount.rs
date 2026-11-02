//! 挂载表：虚拟路径 → 存储后端。

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{Backend, VfsError, VfsPath};

/// 挂载读写模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountMode {
    /// 只读。
    ReadOnly,
    /// 可读写。
    ReadWrite,
}

impl MountMode {
    /// 是否允许写。
    #[must_use]
    pub fn writable(self) -> bool {
        matches!(self, Self::ReadWrite)
    }
}

/// 一个挂载点。
#[derive(Clone)]
pub struct Mount {
    path: VfsPath,
    backend: Arc<dyn Backend>,
    prefix: String,
    mode: MountMode,
    host_root: Option<PathBuf>,
}

impl std::fmt::Debug for Mount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mount")
            .field("path", &self.path)
            .field("prefix", &self.prefix)
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

impl Mount {
    /// 在 `path` 挂载一个 OpenDAL Operator（`opendal` feature）。
    #[cfg(feature = "opendal")]
    #[must_use]
    pub fn new(path: VfsPath, operator: opendal::Operator, mode: MountMode) -> Self {
        Self::from_backend(
            path,
            Arc::new(crate::OpenDalBackend::new(operator)),
            mode,
        )
    }

    /// 在 `path` 挂载任意 [`Backend`]。
    #[must_use]
    pub fn from_backend(path: VfsPath, backend: Arc<dyn Backend>, mode: MountMode) -> Self {
        Self {
            path,
            backend,
            prefix: String::new(),
            mode,
            host_root: None,
        }
    }

    /// 指定后端内的 key 前缀。
    #[must_use]
    pub fn with_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = prefix.into().trim_matches('/').to_owned();
        self
    }

    /// 标记该挂载的后端对应哪个宿主目录。
    ///
    /// 只有本地 `Fs` 挂载需要；用于把虚拟路径的符号链接包含性检查约束在
    /// **该挂载自己的** 根目录内，而不是工作区根目录内。
    #[must_use]
    pub fn with_host_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.host_root = Some(root.into());
        self
    }

    /// 挂载点。
    #[must_use]
    pub fn path(&self) -> &VfsPath {
        &self.path
    }

    /// 后端。
    #[must_use]
    pub fn backend(&self) -> &Arc<dyn Backend> {
        &self.backend
    }

    /// key 前缀。
    #[must_use]
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// 读写模式。
    #[must_use]
    pub fn mode(&self) -> MountMode {
        self.mode
    }

    /// 该挂载对应的宿主根目录（本地 `Fs` 挂载才有）。
    #[must_use]
    pub fn host_root(&self) -> Option<&Path> {
        self.host_root.as_deref()
    }
}

/// 解析后的挂载目标。
#[derive(Clone, Debug)]
pub struct Resolved {
    /// 命中的挂载点。
    pub mount: VfsPath,
    /// 命中的后端。
    pub backend: Arc<dyn Backend>,
    /// 后端 key。
    pub key: String,
    /// 读写模式。
    pub mode: MountMode,
    /// 该挂载对应的宿主根目录（本地 `Fs` 挂载才有）。
    pub host_root: Option<PathBuf>,
}

/// 虚拟路径到 [`Backend`] 的路由表。
#[derive(Default)]
pub struct MountTable {
    mounts: BTreeMap<VfsPath, Mount>,
}

impl MountTable {
    /// 空挂载表。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 添加挂载；重复挂载点会被拒绝。
    pub fn insert(&mut self, mount: Mount) -> Result<(), VfsError> {
        if self.mounts.contains_key(mount.path()) {
            return Err(VfsError::InvalidMount(format!(
                "duplicate mount `{}`",
                mount.path()
            )));
        }
        self.mounts.insert(mount.path().clone(), mount);
        Ok(())
    }

    /// 校验根挂载存在。
    pub fn validate(&self) -> Result<(), VfsError> {
        if !self.mounts.contains_key(&VfsPath::root()) {
            return Err(VfsError::InvalidMount(
                "workspace must mount `/`".to_owned(),
            ));
        }
        Ok(())
    }

    /// 按最长前缀解析路径。
    pub fn resolve(&self, path: &VfsPath) -> Result<Resolved, VfsError> {
        let mount = self
            .mounts
            .values()
            .filter(|mount| path.starts_with_mount(mount.path()))
            .max_by_key(|mount| mount.path().as_str().len())
            .ok_or_else(|| VfsError::NotFound(format!("no mount for `{path}`")))?;

        let relative = path
            .strip_mount(mount.path())
            .ok_or_else(|| VfsError::NotFound(format!("no mount for `{path}`")))?;
        let key = join_key(mount.prefix(), &relative);

        Ok(Resolved {
            mount: mount.path().clone(),
            backend: Arc::clone(mount.backend()),
            key,
            mode: mount.mode(),
            host_root: mount.host_root().map(Path::to_path_buf),
        })
    }

    /// 所有挂载点。
    #[must_use]
    pub fn mounts(&self) -> Vec<&Mount> {
        self.mounts.values().collect()
    }

    /// 移除一个挂载并返回它；根挂载不允许移除。
    ///
    /// 如果还有更深的挂载位于该挂载点之下，会被一起拒绝，避免留下孤儿挂载。
    pub fn remove(&mut self, path: &VfsPath) -> Result<Mount, VfsError> {
        if path.is_root() {
            return Err(VfsError::InvalidMount(
                "refusing to unmount workspace root".to_owned(),
            ));
        }
        if let Some(child) = self
            .mounts
            .keys()
            .find(|candidate| *candidate != path && candidate.starts_with_mount(path))
        {
            return Err(VfsError::InvalidMount(format!(
                "refusing to unmount `{path}` while `{child}` is still mounted"
            )));
        }
        self.mounts
            .remove(path)
            .ok_or_else(|| VfsError::NotFound(format!("no mount at `{path}`")))
    }
}

fn join_key(prefix: &str, relative: &str) -> String {
    let prefix = prefix.trim_matches('/');
    let relative = relative.trim_matches('/');
    match (prefix.is_empty(), relative.is_empty()) {
        (true, true) => String::new(),
        (true, false) => relative.to_owned(),
        (false, true) => prefix.to_owned(),
        (false, false) => format!("{prefix}/{relative}"),
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "opendal")]
    use opendal::services::Memory;

    use super::*;

    #[cfg(feature = "opendal")]
    fn operator() -> opendal::Operator {
        opendal::Operator::new(Memory::default()).unwrap()
    }

    #[cfg(feature = "opendal")]
    #[test]
    fn longest_prefix_wins() {
        let mut table = MountTable::new();
        table
            .insert(Mount::new(VfsPath::root(), operator(), MountMode::ReadOnly))
            .unwrap();
        table
            .insert(
                Mount::new(
                    VfsPath::parse("/data").unwrap(),
                    operator(),
                    MountMode::ReadWrite,
                )
                .with_prefix("tenant/a"),
            )
            .unwrap();
        table.validate().unwrap();

        let root = table
            .resolve(&VfsPath::parse("/src/main.rs").unwrap())
            .unwrap();
        assert_eq!(root.key, "src/main.rs");
        assert_eq!(root.mode, MountMode::ReadOnly);

        let data = table
            .resolve(&VfsPath::parse("/data/report.csv").unwrap())
            .unwrap();
        assert_eq!(data.key, "tenant/a/report.csv");
        assert_eq!(data.mode, MountMode::ReadWrite);

        assert!(table.resolve(&VfsPath::parse("/database").unwrap()).is_ok());
    }
}
