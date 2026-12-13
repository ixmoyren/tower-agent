//! 命令实现共用的小工具：glob、行切分、数字解析、转义。

use tower_agent_vfs::{VfsError, VfsPath};

/// `*` / `?` 通配符匹配（不跨 `/`，与 shell 的 `-name` 语义一致）。
#[must_use]
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            p += 1;
            mark = t;
        } else if let Some(index) = star {
            p = index + 1;
            mark += 1;
            t = mark;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

/// 按 `\n` 切行，丢弃末尾空行（`a\nb\n` → `["a", "b"]`）。
#[must_use]
pub fn split_lines(data: &[u8]) -> Vec<&[u8]> {
    if data.is_empty() {
        return Vec::new();
    }
    let mut body = data;
    if let Some(stripped) = body.strip_suffix(b"\n") {
        body = stripped;
    }
    body.split(|byte| *byte == b'\n').collect()
}

/// 解析无符号整数（允许 `+` 前缀）。
#[must_use]
pub fn parse_uint(text: &str) -> Option<u64> {
    text.strip_prefix('+').unwrap_or(text).parse().ok()
}

/// 解析带符号整数。
#[must_use]
pub fn parse_int(text: &str) -> Option<i64> {
    text.parse().ok()
}

/// `path` 相对 `base` 的深度（`base` 自身为 0）。
#[must_use]
pub fn depth_of(base: &VfsPath, path: &VfsPath) -> usize {
    let base_depth = base.as_str().trim_matches('/').split('/').count();
    let base_depth = if base.is_root() { 0 } else { base_depth };
    let path_depth = path.as_str().trim_matches('/').split('/').count();
    path_depth.saturating_sub(base_depth)
}

/// 展示用路径：位于 `cwd` 之下时用相对路径，否则用虚拟绝对路径。
#[must_use]
pub fn display_path(cwd: &VfsPath, path: &VfsPath) -> String {
    if path == cwd {
        return ".".to_owned();
    }
    if let Some(rest) = path.strip_mount(cwd) {
        if !rest.is_empty() {
            return rest;
        }
    }
    path.as_str().to_owned()
}

/// 解释 `\n` `\t` `\r` `\\` `\0` `\xNN` `\NNN` 之类的转义。
#[must_use]
pub fn unescape(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut index = 0;
    while index < chars.len() {
        if chars[index] != '\\' || index + 1 >= chars.len() {
            out.push(chars[index]);
            index += 1;
            continue;
        }
        index += 1;
        match chars[index] {
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            '0' => out.push('\0'),
            '\\' => out.push('\\'),
            'x' => {
                let start = index + 1;
                let mut value = 0u32;
                let mut used = 0;
                while used < 2 {
                    match chars.get(start + used).and_then(|c| c.to_digit(16)) {
                        Some(digit) => {
                            value = value * 16 + digit;
                            used += 1;
                        }
                        None => break,
                    }
                }
                if used == 0 {
                    out.push('x');
                } else {
                    if let Some(character) = char::from_u32(value) {
                        out.push(character);
                    }
                    index += used;
                }
            }
            other => {
                out.push('\\');
                out.push(other);
            }
        }
        index += 1;
    }
    out
}

/// `VfsError` → `strerror` 风格文案（写进 stderr）。
#[must_use]
pub fn errno_text(error: &VfsError) -> &'static str {
    match error {
        VfsError::NotFound(_) => "No such file or directory",
        VfsError::PermissionDenied(_) | VfsError::ReadOnly(_) => "Permission denied",
        VfsError::IsADirectory(_) => "Is a directory",
        VfsError::NotADirectory(_) => "Not a directory",
        VfsError::DirectoryNotEmpty(_) => "Directory not empty",
        VfsError::QuotaExceeded => "No space left on device",
        VfsError::InvalidPath(_) => "Invalid argument",
        VfsError::InvalidMount(_) => "Invalid argument",
        VfsError::ConditionNotMatch(_) => "Resource changed",
        VfsError::LockTimeout(_) => "Resource temporarily unavailable",
        VfsError::MountHasChildren(_) => "Device or resource busy",
        VfsError::Unsupported { .. } => "Operation not supported",
        VfsError::Backend(_) => "Input/output error",
    }
}

/// 展开字符集合（支持 `a-z` 区间）。
#[must_use]
pub fn expand_set(set: &str) -> Vec<char> {
    let chars: Vec<char> = set.chars().collect();
    let mut out = Vec::with_capacity(chars.len());
    let mut index = 0;
    while index < chars.len() {
        let current = chars[index];
        let next = chars.get(index + 1).copied();
        if next == Some('-') {
            if let Some(end) = chars.get(index + 2).copied() {
                if current <= end {
                    let mut code = current as u32;
                    while code <= end as u32 {
                        if let Some(character) = char::from_u32(code) {
                            out.push(character);
                        }
                        code += 1;
                    }
                    index += 3;
                    continue;
                }
            }
        }
        out.push(current);
        index += 1;
    }
    out
}
