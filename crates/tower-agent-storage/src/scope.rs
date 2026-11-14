//! 配置 / 脚本共用的作用域，以及它到存储命名空间的映射。

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::Namespace;

/// 配置作用域：同一批配置按作用域隔离存储，读取时**项目级覆盖用户级**。
///
/// 作用域是接口的一部分（不是某个后端的私事）：CLI、axum、webui 等任何消费端都通过
/// [`super::ConfigStore`] + [`super::resolve_config`] 读写同一套语义，后端只负责
/// 通用命名空间键值存储。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ConfigScope {
    /// 用户级：跨项目共享（对应 pi 的 agent 目录设置）。
    User,
    /// 项目级：按项目 id（通常是规范化后的工作目录）隔离。
    Project(String),
}

impl ConfigScope {
    /// 用项目 id 构造项目级作用域。
    #[must_use]
    pub fn project(id: impl Into<String>) -> Self {
        Self::Project(id.into())
    }

    /// 从工作目录构造项目作用域；能 `canonicalize` 就规范化，否则退回去掉尾分隔符的字面路径。
    #[must_use]
    pub fn from_working_dir(dir: impl AsRef<Path>) -> Self {
        let dir = dir.as_ref();
        let resolved = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        Self::Project(normalize_project_id(&resolved))
    }

    /// 是否是用户级作用域。
    #[must_use]
    pub fn is_user(&self) -> bool {
        matches!(self, Self::User)
    }

    /// 项目 id（用户级返回 `None`）。
    #[must_use]
    pub fn project_id(&self) -> Option<&str> {
        match self {
            Self::User => None,
            Self::Project(id) => Some(id),
        }
    }

    /// 落库用的两部分：`(scope_kind, scope_id)`。
    ///
    /// 通用存储后端不再关心作用域；保留该辅助方法供仍然需要稳定 scope 标识的宿主使用。
    #[must_use]
    pub fn storage_parts(&self) -> (&'static str, &str) {
        match self {
            Self::User => ("user", ""),
            Self::Project(id) => ("project", id.as_str()),
        }
    }

    /// 该作用域在某个根命名空间下的命名空间。
    ///
    /// 用户级是 `<root>.user`；项目级是 `<root>.project.<百分号编码的项目 id>`，
    /// 因此每个项目天然与其他项目隔离。
    /// Map this scope to a namespace below `root`.
    pub fn namespace(&self, root: &str) -> Namespace {
        let name = match self {
            Self::User => format!("{root}.user"),
            Self::Project(id) => format!("{root}.project.{}", encode_segment(id)),
        };
        Namespace::trusted(name)
    }

    /// 从命名空间反解作用域；不是该根命名空间下的作用域时返回 `None`。
    pub fn from_namespace(root: &str, namespace: &Namespace) -> Option<Self> {
        let rest = namespace.as_str().strip_prefix(root)?.strip_prefix('.')?;
        if rest == "user" {
            return Some(Self::User);
        }
        rest.strip_prefix("project.")
            .and_then(decode_segment)
            .map(Self::Project)
    }
}

/// 项目 id 规范化：去掉尾部的路径分隔符（`/a/b/` → `/a/b`）。
fn normalize_project_id(path: &Path) -> String {
    let text = path.to_string_lossy();
    let trimmed = text.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        text.into_owned()
    } else {
        trimmed.to_owned()
    }
}

/// 把任意字符串编码成单个合法的命名空间段。
pub(crate) fn encode_segment(value: &str) -> String {
    if value.is_empty() {
        return "%00".to_owned();
    }
    let mut encoded = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'~') {
            encoded.push(char::from(*byte));
        } else {
            encoded.push('%');
            encoded.push_str(&format!("{byte:02X}"));
        }
    }
    encoded
}

/// 解码 [`encode_segment`] 的结果。
pub(crate) fn decode_segment(value: &str) -> Option<String> {
    if value == "%00" {
        return Some(String::new());
    }
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = std::str::from_utf8(bytes.get(index + 1..index + 3)?).ok()?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_scope_round_trips_through_a_namespace() {
        for scope in [
            ConfigScope::User,
            ConfigScope::project("/work/a"),
            ConfigScope::project(""),
            ConfigScope::project("a..b/c%d"),
            ConfigScope::project("中文目录"),
        ] {
            let namespace = scope.namespace("demo");
            assert!(
                Namespace::new(namespace.as_str()).is_ok(),
                "invalid generated namespace: {namespace}"
            );
            assert_eq!(ConfigScope::from_namespace("demo", &namespace), Some(scope));
        }
    }

    #[test]
    fn unrelated_namespaces_are_not_scopes() {
        for name in ["demo", "demo2.user", "other.user", "demo.project"] {
            let namespace = Namespace::new(name).expect("valid namespace");
            assert_eq!(ConfigScope::from_namespace("demo", &namespace), None);
        }
    }
}
