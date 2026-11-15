//! monty `OsFunctionCall` 的 Workspace 实现。
//!
//! monty 只负责解释；这里把 `/work` 映射到 [`Workspace`] 的根，所有文件操作
//! 都走 `Workspace`（挂载、只读、配额、审计、路径包含性）。不再直接访问宿主
//! 执行根路径，因此 Memory / 多挂载工作区也能正确工作。

use std::time::UNIX_EPOCH;

use monty_types::{
    ExcType, FileMode, MontyException, MontyFileHandle, MontyObject, dir_stat, file_stat,
    scan::{EntryInfo, ScanArgs, ScanEntry, ScanReply},
};
use tower_agent_plugin_sdk::vfs::{
    VfsError, VfsKind, VfsPath, Workspace, WriteOptions,
};

const MAX_SCAN_ENTRIES: usize = 100_000;

/// 处理文件系统相关的 OS 调用；非 FS 调用返回 `None`，交给宿主默认逻辑。
pub(crate) async fn handle(
    workspace: &Workspace,
    call: &monty_types::OsFunctionCall,
) -> Option<Result<MontyObject, MontyException>> {
    use monty_types::OsFunctionCall as Call;
    let result = match call {
        Call::Exists(path) => match vpath(path) {
            Ok(path) => Ok(MontyObject::bool(workspace.stat(&path).await.is_ok())),
            Err(error) => Err(error),
        },
        Call::IsFile(path) => match vpath(path) {
            Ok(path) => Ok(MontyObject::bool(is_kind(workspace, &path, false).await)),
            Err(error) => Err(error),
        },
        Call::IsDir(path) => match vpath(path) {
            Ok(path) => Ok(MontyObject::bool(is_kind(workspace, &path, true).await)),
            Err(error) => Err(error),
        },
        Call::IsSymlink(path) => match vpath(path) {
            Ok(path) => Ok(MontyObject::bool(workspace.read_link(&path).await.is_ok())),
            Err(error) => Err(error),
        },
        Call::ReadText(path) => match vpath(path) {
            Ok(path) => read_text(workspace, &path).await,
            Err(error) => Err(error),
        },
        Call::ReadBytes(path) => match vpath(path) {
            Ok(path) => read_bytes(workspace, &path).await,
            Err(error) => Err(error),
        },
        Call::Stat(path) => match vpath(path) {
            Ok(path) => stat(workspace, &path).await,
            Err(error) => Err(error),
        },
        Call::Iterdir(vpath_arg) => match vpath(vpath_arg) {
            Ok(path) => iterdir(workspace, &path, vpath_arg).await,
            Err(error) => Err(error),
        },
        Call::Resolve(vpath_arg) => match vpath(vpath_arg) {
            Ok(path) => resolve(workspace, &path).await,
            Err(error) => Err(error),
        },
        Call::Absolute(vpath_arg) => vpath(vpath_arg).map(|_| MontyObject::string(vpath_arg.as_str().to_owned())),
        Call::WriteText(args) => match vpath(&args.path) {
            Ok(path) => write(workspace, &path, args.data.as_bytes()).await,
            Err(error) => Err(error),
        },
        Call::WriteBytes(args) => match vpath(&args.path) {
            Ok(path) => write(workspace, &path, &args.data).await,
            Err(error) => Err(error),
        },
        Call::AppendText(args) => match vpath(&args.path) {
            Ok(path) => append(workspace, &path, args.data.as_bytes()).await,
            Err(error) => Err(error),
        },
        Call::AppendBytes(args) => match vpath(&args.path) {
            Ok(path) => append(workspace, &path, &args.data).await,
            Err(error) => Err(error),
        },
        Call::Mkdir(args) => match vpath(&args.path) {
            Ok(path) => mkdir(workspace, &path, args.parents, args.exist_ok).await,
            Err(error) => Err(error),
        },
        Call::Unlink(path) => match vpath(path) {
            Ok(path) => unlink(workspace, &path).await,
            Err(error) => Err(error),
        },
        Call::Rmdir(path) => match vpath(path) {
            Ok(path) => rmdir(workspace, &path).await,
            Err(error) => Err(error),
        },
        Call::Rename(args) => match (vpath(&args.src), vpath(&args.dst)) {
            (Ok(from), Ok(to)) => rename(workspace, &from, &to).await,
            (Err(error), _) | (_, Err(error)) => Err(error),
        },
        Call::Open(args) => match vpath(&args.path) {
            Ok(path) => open(workspace, &path, args.mode, &args.path).await,
            Err(error) => Err(error),
        },
        Call::Scan(args) => match vpath(&args.path) {
            Ok(path) => scan(workspace, &path, args).await,
            Err(error) => Err(error),
        },
        _ => return None,
    };
    Some(result)
}

fn vpath(path: &monty_types::MontyPath) -> Result<VfsPath, MontyException> {
    let raw = path.as_str();
    let rest = raw.strip_prefix("/work").ok_or_else(|| permission(raw))?;
    if !rest.is_empty() && !rest.starts_with('/') {
        return Err(permission(raw));
    }
    let relative = rest.trim_start_matches('/');
    if relative.is_empty() {
        return Ok(VfsPath::root());
    }
    if relative
        .split('/')
        .any(|component| component.is_empty() || component == "." || component == "..")
    {
        return Err(permission(raw));
    }
    VfsPath::parse(&format!("/{relative}")).map_err(|_| permission(raw))
}

async fn read_text(workspace: &Workspace, path: &VfsPath) -> Result<MontyObject, MontyException> {
    let bytes = read_raw(workspace, path).await?;
    match String::from_utf8(bytes) {
        Ok(text) => Ok(MontyObject::string(text)),
        Err(_) => Err(MontyException::new(
            ExcType::UnicodeDecodeError,
            Some("invalid UTF-8".to_owned()),
        )),
    }
}

async fn is_kind(workspace: &Workspace, path: &VfsPath, dir: bool) -> bool {
    match workspace.stat(path).await {
        Ok(metadata) => (metadata.kind == VfsKind::Directory) == dir,
        Err(_) => false,
    }
}

async fn read_raw(workspace: &Workspace, path: &VfsPath) -> Result<Vec<u8>, MontyException> {
    workspace.read(path).await.map_err(|e| vfs_error(path, e))
}

async fn read_bytes(workspace: &Workspace, path: &VfsPath) -> Result<MontyObject, MontyException> {
    Ok(MontyObject::bytes(read_raw(workspace, path).await?))
}

async fn stat(workspace: &Workspace, path: &VfsPath) -> Result<MontyObject, MontyException> {
    let metadata = workspace.stat(path).await.map_err(|e| vfs_error(path, e))?;
    let mtime = metadata
        .last_modified
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0.0, |duration| duration.as_secs_f64());
    if metadata.kind == VfsKind::Directory {
        Ok(dir_stat(0o755, mtime))
    } else {
        Ok(file_stat(
            0o644,
            metadata.len.min(i64::MAX as u64) as i64,
            mtime,
        ))
    }
}

async fn iterdir(
    workspace: &Workspace,
    path: &VfsPath,
    original: &monty_types::MontyPath,
) -> Result<MontyObject, MontyException> {
    let entries = workspace
        .list(path, false)
        .await
        .map_err(|e| vfs_error(path, e))?;
    let mut names: Vec<String> = entries
        .into_iter()
        .filter_map(|entry| entry.path.file_name().map(str::to_owned))
        .collect();
    names.sort();
    let base = original.as_str().trim_end_matches('/');
    Ok(MontyObject::list(
        names
            .into_iter()
            .map(|name| MontyObject::path(format!("{base}/{name}")))
            .collect::<Vec<_>>(),
    ))
}

async fn resolve(workspace: &Workspace, path: &VfsPath) -> Result<MontyObject, MontyException> {
    let mut current = path.clone();
    for _ in 0..40 {
        match workspace.read_link(&current).await {
            Ok(target) => {
                let next = if target.starts_with('/') {
                    VfsPath::parse(&target).map_err(|_| permission(target.clone()))?
                } else {
                    current
                        .parent()
                        .unwrap_or_else(VfsPath::root)
                        .join(&target)
                        .map_err(|_| permission(target.clone()))?
                };
                current = next;
            }
            Err(_) => break,
        }
    }
    let relative = current.as_str().trim_start_matches('/');
    Ok(MontyObject::string(if relative.is_empty() {
        "/work".to_owned()
    } else {
        format!("/work/{relative}")
    }))
}

async fn write(
    workspace: &Workspace,
    path: &VfsPath,
    data: &[u8],
) -> Result<MontyObject, MontyException> {
    workspace
        .write_with(path, data, WriteOptions::default())
        .await
        .map_err(|e| vfs_error(path, e))?;
    Ok(MontyObject::int(data.len() as i64))
}

async fn append(
    workspace: &Workspace,
    path: &VfsPath,
    data: &[u8],
) -> Result<MontyObject, MontyException> {
    let outcome = workspace
        .modify(path, 5, |bytes| {
            let mut next = bytes.to_vec();
            next.extend_from_slice(data);
            Some(next)
        })
        .await;
    match outcome {
        Ok(_) => Ok(MontyObject::int(data.len() as i64)),
        Err(VfsError::NotFound(_)) => {
            workspace
                .write(path, data)
                .await
                .map_err(|e| vfs_error(path, e))?;
            Ok(MontyObject::int(data.len() as i64))
        }
        Err(error) => Err(vfs_error(path, error)),
    }
}

async fn mkdir(
    workspace: &Workspace,
    path: &VfsPath,
    parents: bool,
    exist_ok: bool,
) -> Result<MontyObject, MontyException> {
    if parents {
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
                Ok(_) => {
                    return Err(MontyException::new(
                        ExcType::FileExistsError,
                        Some(format!("{}: exists and is not a directory", directory)),
                    ));
                }
                Err(VfsError::NotFound(_)) => {
                    workspace
                        .create_dir(&directory)
                        .await
                        .map_err(|e| vfs_error(&directory, e))?;
                }
                Err(error) => return Err(vfs_error(&directory, error)),
            }
        }
        return Ok(MontyObject::none());
    }

    match workspace.stat(path).await {
        Ok(metadata) if metadata.kind == VfsKind::Directory => {
            if exist_ok {
                Ok(MontyObject::none())
            } else {
                Err(MontyException::new(
                    ExcType::FileExistsError,
                    Some(format!("{path}: exists")),
                ))
            }
        }
        Ok(_) => Err(MontyException::new(
            ExcType::FileExistsError,
            Some(format!("{path}: exists")),
        )),
        Err(VfsError::NotFound(_)) => {
            workspace
                .create_dir(path)
                .await
                .map_err(|e| vfs_error(path, e))?;
            Ok(MontyObject::none())
        }
        Err(error) => Err(vfs_error(path, error)),
    }
}

async fn unlink(workspace: &Workspace, path: &VfsPath) -> Result<MontyObject, MontyException> {
    match workspace.stat(path).await {
        Ok(metadata) if metadata.kind == VfsKind::Directory => Err(MontyException::new(
            ExcType::IsADirectoryError,
            Some(format!("{path}: is a directory")),
        )),
        Ok(_) => {
            workspace
                .remove(path, false)
                .await
                .map_err(|e| vfs_error(path, e))?;
            Ok(MontyObject::none())
        }
        Err(error) => Err(vfs_error(path, error)),
    }
}

async fn rmdir(workspace: &Workspace, path: &VfsPath) -> Result<MontyObject, MontyException> {
    match workspace.stat(path).await {
        Ok(metadata) if metadata.kind == VfsKind::Directory => {
            workspace
                .remove(path, false)
                .await
                .map_err(|e| vfs_error(path, e))?;
            Ok(MontyObject::none())
        }
        Ok(_) => Err(MontyException::new(
            ExcType::NotADirectoryError,
            Some(format!("{path}: not a directory")),
        )),
        Err(error) => Err(vfs_error(path, error)),
    }
}

async fn rename(
    workspace: &Workspace,
    from: &VfsPath,
    to: &VfsPath,
) -> Result<MontyObject, MontyException> {
    workspace
        .rename(from, to)
        .await
        .map_err(|e| vfs_error(from, e))?;
    Ok(MontyObject::none())
}

async fn open(
    workspace: &Workspace,
    path: &VfsPath,
    mode: FileMode,
    original: &monty_types::MontyPath,
) -> Result<MontyObject, MontyException> {
    match mode {
        FileMode::Read(_) | FileMode::ReadUpdate(_) => {
            workspace
                .stat(path)
                .await
                .map_err(|e| vfs_error(path, e))?;
        }
        FileMode::Write(_) | FileMode::WriteUpdate(_) => {
            workspace
                .write(path, b"")
                .await
                .map_err(|e| vfs_error(path, e))?;
        }
        FileMode::Append(_) | FileMode::AppendUpdate(_) => {
            if workspace.stat(path).await.is_err() {
                workspace
                    .write(path, b"")
                    .await
                    .map_err(|e| vfs_error(path, e))?;
            }
        }
    }
    Ok(MontyObject::file_handle(MontyFileHandle {
        path: original.as_str().to_owned(),
        mode,
        position: 0,
    }))
}

async fn scan(
    workspace: &Workspace,
    path: &VfsPath,
    args: &ScanArgs,
) -> Result<MontyObject, MontyException> {
    let root = workspace.stat(path).await.map_err(|e| vfs_error(path, e))?;
    let mut entries = vec![ScanEntry {
        path: String::new(),
        info: entry_info(&root, false),
    }];
    if root.kind == VfsKind::Directory {
        let listed = workspace
            .list(path, true)
            .await
            .map_err(|e| vfs_error(path, e))?;
        let mut children = listed;
        children.sort_by(|left, right| left.path.as_str().cmp(right.path.as_str()));
        let base = path.as_str().trim_end_matches('/');
        for entry in children {
            if entries.len() >= MAX_SCAN_ENTRIES {
                break;
            }
            let relative = entry.path
                .as_str()
                .strip_prefix(base)
                .unwrap_or(entry.path.as_str())
                .trim_start_matches('/')
                .to_owned();
            let depth = relative.matches('/').count() as u32 + 1;
            if args.max_depth.is_some_and(|max| depth > max) {
                continue;
            }
            let is_symlink = workspace.read_link(&entry.path).await.is_ok();
            let metadata = workspace.stat(&entry.path).await.ok();
            let info = match metadata {
                Some(metadata) => entry_info(&metadata, is_symlink),
                None => EntryInfo {
                    is_dir: entry.kind == VfsKind::Directory,
                    is_file: entry.kind == VfsKind::File,
                    is_symlink,
                },
            };
            entries.push(ScanEntry { path: relative, info });
        }
    }
    Ok(ScanReply::Tree(entries).into_object())
}

fn entry_info(metadata: &tower_agent_plugin_sdk::vfs::VfsMetadata, is_symlink: bool) -> EntryInfo {
    EntryInfo {
        is_dir: metadata.kind == VfsKind::Directory,
        is_file: metadata.kind == VfsKind::File,
        is_symlink,
    }
}

fn permission(path: impl std::fmt::Display) -> MontyException {
    MontyException::new(
        ExcType::PermissionError,
        Some(format!("path outside /work: {path}")),
    )
}

fn vfs_error(path: &VfsPath, error: VfsError) -> MontyException {
    let kind = match &error {
        VfsError::NotFound(_) => ExcType::FileNotFoundError,
        VfsError::PermissionDenied(_) | VfsError::ReadOnly(_) => ExcType::PermissionError,
        VfsError::ConditionNotMatch(_) | VfsError::MountHasChildren(_) => ExcType::FileExistsError,
        VfsError::IsADirectory(_) => ExcType::IsADirectoryError,
        VfsError::NotADirectory(_) => ExcType::NotADirectoryError,
        VfsError::DirectoryNotEmpty(_) => ExcType::OSError,
        VfsError::InvalidPath(_) => ExcType::PermissionError,
        VfsError::QuotaExceeded => ExcType::OSError,
        VfsError::Unsupported { .. }
        | VfsError::LockTimeout(_)
        | VfsError::InvalidMount(_)
        | VfsError::Backend(_) => ExcType::OSError,
    };
    MontyException::new(kind, Some(format!("{path}: {error}")))
}
