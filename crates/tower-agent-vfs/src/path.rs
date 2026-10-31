//! 虚拟路径。

use std::{fmt, sync::Arc};

use crate::VfsError;

/// 工作区内的虚拟绝对路径。
///
/// 规则：
/// - 以 `/` 开头；
/// - 使用 `/` 分隔，`\` 会被规范化；
/// - 折叠 `.`，拒绝越根的 `..`；
/// - 根路径是 `/`，其 OpenDAL key 为空字符串。
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VfsPath(Arc<str>);

impl VfsPath {
    /// 根路径 `/`。
    #[must_use]
    pub fn root() -> Self {
        Self(Arc::from("/"))
    }

    /// 解析一个路径；相对路径按工作区根解析。
    pub fn parse(input: &str) -> Result<Self, VfsError> {
        let normalized = input.replace('\\', "/");
        if normalized.contains('\0') {
            return Err(VfsError::InvalidPath(input.to_owned()));
        }

        #[cfg(windows)]
        for part in normalized.split('/') {
            if is_windows_reserved(part) {
                return Err(VfsError::InvalidPath(input.to_owned()));
            }
        }

        let mut parts = Vec::new();
        for part in normalized.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    if parts.pop().is_none() {
                        return Err(VfsError::InvalidPath(input.to_owned()));
                    }
                }
                other => parts.push(other),
            }
        }

        let mut path = String::from("/");
        path.push_str(&parts.join("/"));
        Ok(Self(Arc::from(path)))
    }

    /// 从 OpenDAL key（不带前导 `/`）构造。
    pub fn from_key(key: &str) -> Result<Self, VfsError> {
        Self::parse(key)
    }

    /// 追加一个相对路径。
    pub fn join(&self, relative: &str) -> Result<Self, VfsError> {
        if relative.starts_with('/') || relative.starts_with('\\') {
            return Self::parse(relative);
        }
        let joined = format!("{}/{}", self.0.trim_end_matches('/'), relative);
        Self::parse(&joined)
    }

    /// 父路径；根没有父路径。
    #[must_use]
    pub fn parent(&self) -> Option<Self> {
        if self.is_root() {
            return None;
        }
        let parent =
            self.0.rsplit_once('/').map_or(
                "/",
                |(parent, _)| if parent.is_empty() { "/" } else { parent },
            );
        Some(Self(Arc::from(parent)))
    }

    /// 最后一段文件名。
    #[must_use]
    pub fn file_name(&self) -> Option<&str> {
        if self.is_root() {
            None
        } else {
            self.0.rsplit('/').next()
        }
    }

    /// 是否根路径。
    #[must_use]
    pub fn is_root(&self) -> bool {
        self.0.as_ref() == "/"
    }

    /// 去掉前导 `/` 的 OpenDAL key；根为空字符串。
    #[must_use]
    pub fn key(&self) -> &str {
        self.0.trim_start_matches('/')
    }

    /// 字符串形式（总是以 `/` 开头）。
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// `self` 是否位于 `mount` 之下（含相等）。
    #[must_use]
    pub fn starts_with_mount(&self, mount: &VfsPath) -> bool {
        if mount.is_root() {
            return true;
        }
        self == mount
            || self
                .0
                .strip_prefix(mount.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    }

    /// 相对于 `mount` 的剩余路径（不含前导 `/`）。
    #[must_use]
    pub fn strip_mount(&self, mount: &VfsPath) -> Option<String> {
        if mount.is_root() {
            return Some(self.key().to_owned());
        }
        if self == mount {
            return Some(String::new());
        }
        self.0
            .strip_prefix(mount.as_str())
            .and_then(|rest| rest.strip_prefix('/'))
            .map(str::to_owned)
    }
}

/// Windows 上不能作为文件名使用的保留名（含带扩展名的形式，如 `CON.txt`）。
#[cfg(windows)]
fn is_windows_reserved(part: &str) -> bool {
    if part.is_empty() {
        return false;
    }
    let stem = part
        .split_once('.')
        .map_or(part, |(stem, _)| stem)
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit()
            && stem.as_bytes()[3] != b'0')
}

impl fmt::Display for VfsPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for VfsPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl AsRef<str> for VfsPath {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_relative_and_separators() {
        assert_eq!(
            VfsPath::parse("src\\main.rs").unwrap().as_str(),
            "/src/main.rs"
        );
        assert_eq!(VfsPath::parse("/a/./b/../c").unwrap().as_str(), "/a/c");
        assert_eq!(VfsPath::parse("/").unwrap(), VfsPath::root());
    }

    #[test]
    fn rejects_escape_above_root() {
        assert!(VfsPath::parse("/../x").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn rejects_windows_reserved_names() {
        for input in [
            "/CON",
            "/aux.txt",
            "/dir/NUL",
            "/com1.log",
            "/LPT9",
        ] {
            assert!(
                VfsPath::parse(input).is_err(),
                "`{input}` should be rejected on Windows"
            );
        }
        // 只是前缀相同、不是保留名的路径仍然允许。
        assert!(VfsPath::parse("/console").is_ok());
        assert!(VfsPath::parse("/com0").is_ok());
        assert!(VfsPath::parse("/company/x").is_ok());
    }

    #[test]
    fn joins_and_strips_mounts() {
        let root = VfsPath::root();
        assert_eq!(root.join("a/b").unwrap().as_str(), "/a/b");
        let mount = VfsPath::parse("/data").unwrap();
        let path = VfsPath::parse("/data/x.csv").unwrap();
        assert!(path.starts_with_mount(&mount));
        assert_eq!(path.strip_mount(&mount).as_deref(), Some("x.csv"));
        assert!(
            !VfsPath::parse("/database")
                .unwrap()
                .starts_with_mount(&mount)
        );
    }
}
