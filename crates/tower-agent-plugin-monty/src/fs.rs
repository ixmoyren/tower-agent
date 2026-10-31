//! Direct host filesystem servicing for monty `OsFunctionCall`.
//!
//! monty 只负责解释；这里把 `/work` 映射到 `Workspace` 的执行根，权限/只读由
//! Workspace 或 FUSE/WinFsp 挂载层决定。

use std::{
    fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
    time::UNIX_EPOCH,
};

use monty_types::{
    ExcType, FileMode, MontyException, MontyFileHandle, MontyObject, dir_stat, file_stat,
    scan::{EntryInfo, ScanArgs, ScanEntry, ScanReply},
};

const MAX_SCAN_ENTRIES: usize = 100_000;

/// 处理文件系统相关的 OS 调用；非 FS 调用返回 `None`，交给宿主默认逻辑。
pub(crate) fn handle(root: &Path, call: &monty_types::OsFunctionCall) -> Option<Result<MontyObject, MontyException>> {
    use monty_types::OsFunctionCall as Call;
    let result = match call {
        Call::Exists(path) => path_arg(root, path).map(|path| MontyObject::bool(path.exists())),
        Call::IsFile(path) => path_arg(root, path).map(|path| MontyObject::bool(path.is_file())),
        Call::IsDir(path) => path_arg(root, path).map(|path| MontyObject::bool(path.is_dir())),
        Call::IsSymlink(path) => path_arg(root, path).map(|path| {
            MontyObject::bool(
                fs::symlink_metadata(&path)
                    .map(|metadata| metadata.file_type().is_symlink())
                    .unwrap_or(false),
            )
        }),
        Call::ReadText(path) => path_arg(root, path).and_then(|path| {
            let bytes = fs::read(&path).map_err(|e| os_error(&path, e))?;
            String::from_utf8(bytes)
                .map(MontyObject::string)
                .map_err(|_| MontyException::new(ExcType::UnicodeDecodeError, Some("invalid UTF-8".to_owned())))
        }),
        Call::ReadBytes(path) => {
            path_arg(root, path).and_then(|path| fs::read(&path).map(MontyObject::bytes).map_err(|e| os_error(&path, e)))
        }
        Call::Stat(path) => path_arg(root, path).and_then(|path| {
            let metadata = fs::metadata(&path).map_err(|e| os_error(&path, e))?;
            let mtime = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0.0, |duration| duration.as_secs_f64());
            if metadata.is_dir() {
                Ok(dir_stat(0o755, mtime))
            } else {
                Ok(file_stat(0o644, metadata.len().min(i64::MAX as u64) as i64, mtime))
            }
        }),
        Call::Iterdir(vpath) => path_arg(root, vpath).and_then(|host| {
            let mut items = fs::read_dir(&host)
                .map_err(|e| os_error(&host, e))?
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            items.sort();
            let base = vpath.as_str().trim_end_matches('/');
            Ok(MontyObject::list(
                items
                    .into_iter()
                    .map(|name| MontyObject::path(format!("{base}/{name}")))
                    .collect::<Vec<_>>(),
            ))
        }),
        Call::Resolve(vpath) => path_arg(root, vpath).and_then(|host| {
            let resolved = host.canonicalize().map_err(|e| os_error(&host, e))?;
            let relative = resolved.strip_prefix(root).map_err(|_| permission(host.clone()))?;
            let relative = relative.to_string_lossy().replace('\\', "/");
            Ok(MontyObject::string(if relative.is_empty() {
                "/work".to_owned()
            } else {
                format!("/work/{relative}")
            }))
        }),
        Call::Absolute(vpath) => {
            path_arg(root, vpath).map(|_| MontyObject::string(vpath.as_str().to_owned()))
        }
        Call::WriteText(args) => path_arg(root, &args.path).and_then(|path| {
            fs::write(&path, args.data.as_bytes()).map_err(|e| os_error(&path, e))?;
            Ok(MontyObject::int(args.data.chars().count() as i64))
        }),
        Call::WriteBytes(args) => path_arg(root, &args.path).and_then(|path| {
            fs::write(&path, &args.data).map_err(|e| os_error(&path, e))?;
            Ok(MontyObject::int(args.data.len() as i64))
        }),
        Call::AppendText(args) => path_arg(root, &args.path).and_then(|path| {
            use std::io::Write;
            let mut file = fs::OpenOptions::new().create(true).append(true).open(&path).map_err(|e| os_error(&path, e))?;
            file.write_all(args.data.as_bytes()).map_err(|e| os_error(&path, e))?;
            Ok(MontyObject::int(args.data.chars().count() as i64))
        }),
        Call::AppendBytes(args) => path_arg(root, &args.path).and_then(|path| {
            use std::io::Write;
            let mut file = fs::OpenOptions::new().create(true).append(true).open(&path).map_err(|e| os_error(&path, e))?;
            file.write_all(&args.data).map_err(|e| os_error(&path, e))?;
            Ok(MontyObject::int(args.data.len() as i64))
        }),
        Call::Mkdir(args) => path_arg(root, &args.path).and_then(|path| {
            let outcome = if args.parents {
                fs::create_dir_all(&path)
            } else {
                fs::create_dir(&path)
            };
            match outcome {
                Ok(()) => Ok(MontyObject::none()),
                Err(error) if args.exist_ok && error.kind() == ErrorKind::AlreadyExists => Ok(MontyObject::none()),
                Err(error) => Err(os_error(&path, error)),
            }
        }),
        Call::Unlink(path) => path_arg(root, path).and_then(|path| {
            fs::remove_file(&path).map_err(|e| os_error(&path, e))?;
            Ok(MontyObject::none())
        }),
        Call::Rmdir(path) => path_arg(root, path).and_then(|path| {
            fs::remove_dir(&path).map_err(|e| os_error(&path, e))?;
            Ok(MontyObject::none())
        }),
        Call::Rename(args) => path_arg(root, &args.src).and_then(|from| {
            let to = path_arg(root, &args.dst)?;
            fs::rename(&from, &to).map_err(|e| os_error(&from, e))?;
            Ok(MontyObject::none())
        }),
        Call::Open(args) => path_arg(root, &args.path).and_then(|path| {
            open_file(&path, args.mode)?;
            Ok(MontyObject::file_handle(MontyFileHandle {
                path: args.path.as_str().to_owned(),
                mode: args.mode,
                position: 0,
            }))
        }),
        Call::Scan(args) => scan(root, args).map(|reply| reply.into_object()),
        _ => return None,
    };
    Some(result)
}

fn path_arg(root: &Path, path: &monty_types::MontyPath) -> Result<PathBuf, MontyException> {
    let raw = path.as_str();
    let rest = raw.strip_prefix("/work").ok_or_else(|| permission(PathBuf::from(raw)))?;
    if !rest.is_empty() && !rest.starts_with('/') {
        return Err(permission(PathBuf::from(raw)));
    }
    let relative = rest.trim_start_matches('/');
    if relative.is_empty() {
        return Ok(root.to_path_buf());
    }
    let relative = Path::new(relative);
    if relative
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
    {
        return Err(permission(PathBuf::from(raw)));
    }
    let host = root.join(relative);
    if !host.starts_with(root) {
        return Err(permission(host));
    }
    Ok(host)
}

fn open_file(path: &Path, mode: FileMode) -> Result<(), MontyException> {
    match mode {
        FileMode::Read(_) | FileMode::ReadUpdate(_) => {
            if !path.exists() {
                return Err(os_error(path, std::io::Error::from(ErrorKind::NotFound)));
            }
        }
        FileMode::Write(_) | FileMode::WriteUpdate(_) => {
            fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(path)
                .map_err(|error| os_error(path, error))?;
        }
        FileMode::Append(_) | FileMode::AppendUpdate(_) => {
            fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(path)
                .map_err(|error| os_error(path, error))?;
        }
    }
    Ok(())
}

fn scan(root: &Path, args: &ScanArgs) -> Result<ScanReply, MontyException> {
    let host = path_arg(root, &args.path)?;
    let mut entries = Vec::new();
    let root_info = info(&host)?;
    entries.push(ScanEntry {
        path: String::new(),
        info: root_info,
    });
    if root_info.is_dir {
        walk_scan(&host, "", 0, args.max_depth, &mut entries)?;
    }
    Ok(ScanReply::Tree(entries))
}

fn walk_scan(
    host: &Path,
    relative: &str,
    depth: u32,
    max_depth: Option<u32>,
    entries: &mut Vec<ScanEntry>,
) -> Result<(), MontyException> {
    if max_depth.is_some_and(|max| depth >= max) || entries.len() >= MAX_SCAN_ENTRIES {
        return Ok(());
    }
    let mut children = fs::read_dir(host)
        .map_err(|error| os_error(host, error))?
        .filter_map(Result::ok)
        .collect::<Vec<_>>();
    children.sort_by_key(|entry| entry.file_name());
    for child in children {
        if entries.len() >= MAX_SCAN_ENTRIES {
            break;
        }
        let child_path = child.path();
        let child_relative = if relative.is_empty() {
            child.file_name().to_string_lossy().into_owned()
        } else {
            format!("{relative}/{}", child.file_name().to_string_lossy())
        };
        let info = info(&child_path)?;
        entries.push(ScanEntry {
            path: child_relative.clone(),
            info,
        });
        if info.is_dir {
            walk_scan(&child_path, &child_relative, depth + 1, max_depth, entries)?;
        }
    }
    Ok(())
}

fn info(path: &Path) -> Result<EntryInfo, MontyException> {
    let metadata = fs::symlink_metadata(path).map_err(|error| os_error(path, error))?;
    Ok(EntryInfo {
        is_dir: metadata.is_dir(),
        is_file: metadata.is_file(),
        is_symlink: metadata.file_type().is_symlink(),
    })
}

fn permission(path: PathBuf) -> MontyException {
    MontyException::new(
        ExcType::PermissionError,
        Some(format!("path outside /work: {}", path.display())),
    )
}

fn os_error(path: &Path, error: std::io::Error) -> MontyException {
    let kind = match error.kind() {
        ErrorKind::NotFound => ExcType::FileNotFoundError,
        ErrorKind::PermissionDenied => ExcType::PermissionError,
        ErrorKind::AlreadyExists => ExcType::FileExistsError,
        ErrorKind::IsADirectory => ExcType::IsADirectoryError,
        ErrorKind::NotADirectory => ExcType::NotADirectoryError,
        _ => ExcType::OSError,
    };
    MontyException::new(kind, Some(format!("{}: {error}", path.display())))
}
