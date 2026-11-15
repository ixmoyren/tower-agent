//! `.gitignore` support for non-host-backed (`Memory`/S3) workspaces.
//!
//! 本地 Fs 分支继续使用 `ignore` 的 walker；这里只为 `Workspace::list` 的虚拟路径
//! 提供同样的过滤语义。每个 `.gitignore` 文件按自身目录为基准构建匹配器，深层的
//! 规则优先。

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use tower_agent_plugin_sdk::vfs::{VfsKind, VfsPath, Workspace};

pub(crate) struct VfsIgnores {
    rules: Vec<(VfsPath, Gitignore)>,
}

impl VfsIgnores {
    pub(crate) async fn load(workspace: &Workspace, root: &VfsPath) -> Self {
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

    pub(crate) fn is_ignored(&self, path: &VfsPath, is_dir: bool) -> bool {
        for (base, rule) in &self.rules {
            let Some(relative) = path.strip_mount(base) else {
                continue;
            };
            match rule.matched(&relative, is_dir) {
                ignore::Match::Ignore(_) => return true,
                ignore::Match::Whitelist(_) => return false,
                ignore::Match::None => {}
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_agent_plugin_sdk::vfs::WriteOptions;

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
