//! 以 coreutils 命令服务为后端的共享能力面适配器。

use std::{path::Path, sync::Arc};

use tower_agent_plugin_sdk::vfs::{VfsKind, VfsPath, Workspace};

use serde_json::Value;
use tower_agent_plugin_sdk::codemode::{
    Capability, CapabilityError, CapabilityFuture, CapabilitySurface, ExecOptions,
    ExecResult as CapabilityExecResult, FsEntry, FsEntryKind, LogLevel, ScriptPermissions,
    ToolDescriptor, ToolRegistration, UiPanel,
};

use crate::{
    CodemodeError, DEFAULT_COMMAND_TIMEOUT, EMBEDDED_COREUTILS, ExecService, Mount, SessionRoot,
    component::tower_agent::codemode::host::{ExecOpts, ExecResult},
};

/// codemode 宿主实现的共享能力面。
///
/// 暴露 `exec` 与 `fs` 两类能力；两者都落在 `tower-agent-sandbox` 的
/// [`Workspace`] 上（挂载、只读、配额、审计全部生效）。其余方法存在是因为
/// 两个脚本解释器共享同一份对象安全契约，未接入前会安全失败。
pub struct ExecCapabilitySurface {
    exec: Arc<ExecService>,
    permissions: ScriptPermissions,
    _session: Option<Arc<tempfile::TempDir>>,
}

impl ExecCapabilitySurface {
    /// 基于 codemode 会话根和挂载表构建 `exec` 能力面。
    ///
    /// 临时会话在能力面存活期间持有其临时目录。命令 stdout/stderr 通过共享 JSON
    /// 能力契约返回时按 UTF-8 解码。
    pub fn new(session: SessionRoot, mounts: Vec<Mount>) -> Result<Self, CodemodeError> {
        let (root, owner) = match session {
            SessionRoot::Ephemeral => {
                let directory = Arc::new(
                    tempfile::tempdir()
                        .map_err(|error| CodemodeError::Worker(error.to_string()))?,
                );
                (directory.path().to_path_buf(), Some(directory))
            }
            SessionRoot::Persistent(root) => (root, None),
        };
        let options = crate::CodemodeOptions::embedded(&root);
        let exec = Arc::new(ExecService::new(
            EMBEDDED_COREUTILS,
            &root,
            &mounts,
            DEFAULT_COMMAND_TIMEOUT,
            &options.sandbox,
        )?);
        let mut permissions = ScriptPermissions::deny_all();
        permissions.exec = true;
        permissions.fs = true;
        Ok(Self {
            exec,
            permissions,
            _session: owner,
        })
    }

    /// 映射为 guest `/` 的会话根。
    #[must_use]
    pub fn root(&self) -> &Path {
        self.exec.root()
    }

    fn unsupported<T>(
        &self,
        capability: Capability,
        operation: &'static str,
    ) -> CapabilityFuture<'_, T> {
        let authorization = self.authorize(capability);
        Box::pin(async move {
            authorization?;
            Err(CapabilityError::Engine {
                capability,
                message: format!("{operation} is not implemented by the exec capability surface"),
            })
        })
    }
}

impl CapabilitySurface for ExecCapabilitySurface {
    fn permissions(&self) -> ScriptPermissions {
        self.permissions
    }

    fn exec(
        &self,
        name: &str,
        args: Vec<String>,
        options: ExecOptions,
    ) -> CapabilityFuture<'_, CapabilityExecResult> {
        let authorization = self.authorize(Capability::Exec);
        let exec = Arc::clone(&self.exec);
        let name = name.to_owned();
        Box::pin(async move {
            authorization?;
            if options.cwd.is_some() {
                return Err(CapabilityError::InvalidRequest {
                    capability: Capability::Exec,
                    message: "cwd is not supported by the coreutils-wasm adapter".to_owned(),
                });
            }
            let timeout_ms = options
                .timeout_ms
                .map(u32::try_from)
                .transpose()
                .map_err(|_| CapabilityError::InvalidRequest {
                    capability: Capability::Exec,
                    message: "timeout_ms exceeds the wasm command limit".to_owned(),
                })?;
            let opts = ExecOpts {
                stdin: options.stdin.map(String::into_bytes),
                cwd: None,
                timeout_ms,
            };
            let result: ExecResult = exec.exec(&name, &args, &opts).await.map_err(|message| {
                CapabilityError::Engine {
                    capability: Capability::Exec,
                    message,
                }
            })?;
            Ok(CapabilityExecResult {
                code: result.code,
                stdout: String::from_utf8_lossy(&result.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&result.stderr).into_owned(),
            })
        })
    }

    fn fs_read(&self, path: &str) -> CapabilityFuture<'_, Vec<u8>> {
        let authorization = self.authorize(Capability::Fs);
        let workspace = self.exec.workspace().clone();
        let path = path.to_owned();
        Box::pin(async move {
            authorization?;
            let path = fs_path(&path)?;
            workspace
                .read(&path)
                .await
                .map_err(|error| fs_error(&path, error))
        })
    }

    fn fs_write(&self, path: &str, contents: Vec<u8>) -> CapabilityFuture<'_, ()> {
        let authorization = self.authorize(Capability::Fs);
        let workspace = self.exec.workspace().clone();
        let path = path.to_owned();
        Box::pin(async move {
            authorization?;
            let path = fs_path(&path)?;
            workspace
                .write(&path, &contents)
                .await
                .map_err(|error| fs_error(&path, error))
        })
    }

    fn fs_read_dir(&self, path: &str) -> CapabilityFuture<'_, Vec<FsEntry>> {
        let authorization = self.authorize(Capability::Fs);
        let workspace = self.exec.workspace().clone();
        let path = path.to_owned();
        Box::pin(async move {
            authorization?;
            let path = fs_path(&path)?;
            let entries = workspace
                .list(&path, false)
                .await
                .map_err(|error| fs_error(&path, error))?;
            let mut result = entries
                .into_iter()
                .filter_map(|entry| {
                    entry.path.file_name().map(|name| FsEntry {
                        name: name.to_owned(),
                        kind: match entry.kind {
                            VfsKind::Directory => FsEntryKind::Directory,
                            VfsKind::File => FsEntryKind::File,
                        },
                    })
                })
                .collect::<Vec<_>>();
            result.sort_by(|left, right| left.name.cmp(&right.name));
            Ok(result)
        })
    }

    fn fs_exists(&self, path: &str) -> CapabilityFuture<'_, bool> {
        let authorization = self.authorize(Capability::Fs);
        let workspace = self.exec.workspace().clone();
        let path = path.to_owned();
        Box::pin(async move {
            authorization?;
            let path = fs_path(&path)?;
            Ok(workspace.stat(&path).await.is_ok())
        })
    }

    fn fs_mkdir(&self, path: &str, recursive: bool) -> CapabilityFuture<'_, ()> {
        let authorization = self.authorize(Capability::Fs);
        let workspace = self.exec.workspace().clone();
        let path = path.to_owned();
        Box::pin(async move {
            authorization?;
            let path = fs_path(&path)?;
            if recursive {
                mkdir_all(&workspace, &path).await
            } else {
                workspace
                    .create_dir(&path)
                    .await
                    .map_err(|error| fs_error(&path, error))
            }
        })
    }

    fn fs_remove(&self, path: &str, recursive: bool) -> CapabilityFuture<'_, ()> {
        let authorization = self.authorize(Capability::Fs);
        let workspace = self.exec.workspace().clone();
        let path = path.to_owned();
        Box::pin(async move {
            authorization?;
            let path = fs_path(&path)?;
            workspace
                .remove(&path, recursive)
                .await
                .map_err(|error| fs_error(&path, error))
        })
    }

    fn tool_call(&self, _name: &str, _args: Value) -> CapabilityFuture<'_, Value> {
        self.unsupported(Capability::Tools, "tool_call")
    }

    fn tool_list(&self) -> CapabilityFuture<'_, Vec<ToolDescriptor>> {
        self.unsupported(Capability::Tools, "tool_list")
    }

    fn tool_register(&self, _registration: ToolRegistration) -> CapabilityFuture<'_, ()> {
        self.unsupported(Capability::RegisterTools, "tool_register")
    }

    fn tool_unregister(&self, _name: &str) -> CapabilityFuture<'_, ()> {
        self.unsupported(Capability::RegisterTools, "tool_unregister")
    }

    fn state_get(&self, _key: &str) -> CapabilityFuture<'_, Option<Value>> {
        self.unsupported(Capability::State, "state_get")
    }

    fn state_set(&self, _key: &str, _value: Value) -> CapabilityFuture<'_, ()> {
        self.unsupported(Capability::State, "state_set")
    }

    fn log(&self, _level: LogLevel, _message: &str) -> CapabilityFuture<'_, ()> {
        self.unsupported(Capability::State, "log")
    }

    fn ui_status(&self, _message: &str) -> CapabilityFuture<'_, ()> {
        self.unsupported(Capability::Ui, "ui_status")
    }

    fn ui_panel(&self, _panel: UiPanel) -> CapabilityFuture<'_, ()> {
        self.unsupported(Capability::Ui, "ui_panel")
    }

    fn ui_clear(&self) -> CapabilityFuture<'_, ()> {
        self.unsupported(Capability::Ui, "ui_clear")
    }

    fn ui_tool_render(&self, _tool: &str, _renderer: Value) -> CapabilityFuture<'_, ()> {
        self.unsupported(Capability::Ui, "ui_tool_render")
    }
}


fn fs_path(path: &str) -> Result<VfsPath, CapabilityError> {
    VfsPath::parse(path).map_err(|error| CapabilityError::InvalidRequest {
        capability: Capability::Fs,
        message: format!("{path}: {error}"),
    })
}

fn fs_error(path: &VfsPath, error: tower_agent_plugin_sdk::vfs::VfsError) -> CapabilityError {
    CapabilityError::Engine {
        capability: Capability::Fs,
        message: format!("{path}: {error}"),
    }
}

async fn mkdir_all(workspace: &Workspace, path: &VfsPath) -> Result<(), CapabilityError> {
    let mut pending = Vec::new();
    let mut current = Some(path.clone());
    while let Some(directory) = current {
        if directory.is_root() {
            break;
        }
        pending.push(directory.clone());
        current = directory.parent();
    }
    pending.reverse();
    for directory in pending {
        match workspace.stat(&directory).await {
            Ok(metadata) if metadata.kind == VfsKind::Directory => {}
            Ok(_) => return Err(fs_error(&directory, tower_agent_plugin_sdk::vfs::VfsError::NotADirectory(directory.to_string()))),
            Err(tower_agent_plugin_sdk::vfs::VfsError::NotFound(_)) => {
                workspace
                    .create_dir(&directory)
                    .await
                    .map_err(|error| fs_error(&directory, error))?;
            }
            Err(error) => return Err(fs_error(&directory, error)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Mount, SessionRoot};

    fn surface(root: std::path::PathBuf, mounts: Vec<Mount>) -> ExecCapabilitySurface {
        ExecCapabilitySurface::new(SessionRoot::Persistent(root), mounts).expect("surface")
    }

    #[tokio::test]
    async fn fs_capabilities_use_the_workspace_vfs() {
        let dir = tempfile::tempdir().expect("temp dir");
        let surface = surface(dir.path().to_path_buf(), Vec::new());
        assert!(surface.permissions().fs);

        surface.fs_write("/a.txt", b"hi".to_vec()).await.unwrap();
        assert_eq!(surface.fs_read("/a.txt").await.unwrap(), b"hi");
        assert!(surface.fs_exists("/a.txt").await.unwrap());

        surface.fs_mkdir("/d/e", true).await.unwrap();
        let entries = surface.fs_read_dir("/").await.unwrap();
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert!(names.contains(&"a.txt"), "entries: {names:?}");
        assert!(names.contains(&"d"), "entries: {names:?}");
        assert_eq!(entries.iter().find(|entry| entry.name == "d").unwrap().kind, FsEntryKind::Directory);

        surface.fs_remove("/d", true).await.unwrap();
        assert!(!surface.fs_exists("/d").await.unwrap());
        assert!(dir.path().join("a.txt").exists());
    }

    #[tokio::test]
    async fn fs_capabilities_respect_read_only_mounts() {
        let root = tempfile::tempdir().expect("root");
        let ro = tempfile::tempdir().expect("ro");
        std::fs::write(ro.path().join("note.txt"), "hello").unwrap();
        let surface = surface(
            root.path().to_path_buf(),
            vec![Mount {
                host: ro.path().to_path_buf(),
                guest: "/ro".to_owned(),
                read_only: true,
            }],
        );

        assert_eq!(surface.fs_read("/ro/note.txt").await.unwrap(), b"hello");
        assert!(surface.fs_write("/ro/x.txt", b"x".to_vec()).await.is_err());
        assert!(!ro.path().join("x.txt").exists());
    }
}
