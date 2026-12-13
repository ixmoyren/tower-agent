//! `.gitignore` 语义（虚拟路径版）。
//!
//! 这是**资源可见性**的一部分，不属于任何一层的呈现逻辑：同一个 `Workspace` 上，
//! cmdline 面的 `grep -r` / `find` 与 agent 工具面的 `grep` / `find` 必须对
//! 「哪些文件算在项目里」得出同一个答案，否则两边会看到不同的文件树。
//!
//! 每个 `.gitignore` 按自身目录为基准构建匹配器，深层规则优先，支持 `!` 取反。
//! 只对 `Workspace::list` 的虚拟路径生效；本地 `Fs` 挂载上想用 `ignore` 的 walker
//! 时由调用方自己决定（它会绕过挂载/配额，见 `docs/vfs.md`）。

use crate::{VfsKind, VfsPath, Workspace};
use ignore::gitignore::{Gitignore, GitignoreBuilder};

/// 从工作区里收集到的 `.gitignore` 规则集合。
#[derive(Debug, Default)]
pub struct VfsIgnores {
    rules: Vec<(VfsPath, Gitignore)>,
}

impl VfsIgnores {
    /// 扫描 `root` 之下的所有 `.gitignore` 并建索引。
    #[must_use]
    pub async fn load(workspace: &Workspace, root: &VfsPath) -> Self {
        let entries = workspace.list(root, true).await.unwrap_or_default();
        let mut rules = Vec::new();
        for entry in entries {
            if entry.kind != VfsKind::File || entry.path.file_name() != Some(".gitignore") {
                continue;
            }
            let Ok(bytes) = workspace.read(&entry.path).await else {
                continue;
            };
            let Some(base) = entry.path.parent() else {
                continue;
            };
            let mut builder = GitignoreBuilder::new(base.as_str());
            for line in String::from_utf8_lossy(&bytes).lines() {
                let _ = builder.add_line(None, line);
            }
            if let Ok(gitignore) = builder.build() {
                rules.push((base, gitignore));
            }
        }
        rules.sort_by_key(|(base, _)| std::cmp::Reverse(base.as_str().len()));
        Self { rules }
    }

    /// 虚拟路径是否被忽略。
    ///
    /// 会先检查**祖先目录**：`target/` 这类规则作用在目录上，光看文件路径匹配不到；
    /// 而且按 git 语义，被排除目录里的 `!规则` 不能把文件复活。
    #[must_use]
    pub fn is_ignored(&self, path: &VfsPath, is_dir: bool) -> bool {
        let mut ancestor = path.parent();
        while let Some(dir) = ancestor {
            if dir.is_root() || dir == *path {
                break;
            }
            if self.matched(&dir, true) == Some(true) {
                return true;
            }
            ancestor = dir.parent();
        }
        self.matched(path, is_dir) == Some(true)
    }

    /// 单路径匹配：`Some(true)` 忽略、`Some(false)` 白名单、`None` 无规则。
    ///
    /// 规则按 base 深度降序排列，深层 `.gitignore` 先命中。
    fn matched(&self, path: &VfsPath, is_dir: bool) -> Option<bool> {
        for (base, rule) in &self.rules {
            let Some(relative) = path.strip_mount(base) else {
                continue;
            };
            match rule.matched(&relative, is_dir) {
                ignore::Match::Ignore(_) => return Some(true),
                ignore::Match::Whitelist(_) => return Some(false),
                ignore::Match::None => {}
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WriteOptions;

    #[tokio::test]
    async fn memory_gitignore_filters_ignored_paths() {
        let workspace = Workspace::memory().unwrap();
        let ignore = workspace.resolve(".gitignore").unwrap();
        workspace
            .write(&ignore, b"target/\n*.log\n!keep.log\n")
            .await
            .unwrap();
        workspace
            .write_with(
                &workspace.resolve("src/main.rs").unwrap(),
                b"fn main() {}",
                WriteOptions {
                    create_parent: true,
                    ..WriteOptions::default()
                },
            )
            .await
            .unwrap();
        let ignores = VfsIgnores::load(&workspace, &VfsPath::root()).await;
        assert!(ignores.is_ignored(&workspace.resolve("target").unwrap(), true));
        assert!(ignores.is_ignored(&workspace.resolve("a.log").unwrap(), false));
        assert!(!ignores.is_ignored(&workspace.resolve("keep.log").unwrap(), false));
        assert!(!ignores.is_ignored(&workspace.resolve("src/main.rs").unwrap(), false));
    }
}
