//! 文件类命令：`ls` / `pwd` / `mkdir` / `rmdir` / `rm` / `cp` / `mv` / `touch` /
//! `ln` / `stat` / `basename` / `dirname` / `du` / `test` / `true` / `false`。

use std::time::SystemTime;

use async_trait::async_trait;
use tower_agent_vfs::{VfsKind, VfsPath};

use crate::registry::{Command, CommandContext, CommandOutput};

/// `ls [-a] [-l] [-R] [path...]`
pub struct Ls;

#[async_trait]
impl Command for Ls {
    fn name(&self) -> &'static str {
        "ls"
    }

    fn usage(&self) -> &'static str {
        "ls [-a] [-l] [-h] [-d] [-R] [path...]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut long = false;
        let mut recursive = false;
        let mut human = false;
        let mut directory_only = false;
        let mut paths = Vec::new();
        for arg in args {
            match arg.as_str() {
                "-l" => long = true,
                "-h" => human = true,
                "-d" => directory_only = true,
                "-R" | "-r" => recursive = true,
                "-a" | "-A" => {}
                other if other.starts_with('-') && other.len() > 1 => {
                    return CommandOutput::usage("ls", format!("invalid option -- '{other}'"));
                }
                other => paths.push(other.to_owned()),
            }
        }
        if paths.is_empty() {
            paths.push(".".to_owned());
        }
        let mut out = Vec::new();
        for path in paths {
            let resolved = match ctx.resolve(&path) {
                Ok(path) => path,
                Err(error) => return CommandOutput::failure(1, format!("ls: {path}: {error}\n")),
            };
            let metadata = match ctx.workspace.stat(&resolved).await {
                Ok(metadata) => metadata,
                Err(error) => return CommandOutput::path_error("ls", &resolved, &error),
            };
            if metadata.kind == VfsKind::File || directory_only {
                out.extend_from_slice(
                    render(
                        long,
                        human,
                        metadata.kind,
                        metadata.len,
                        &ctx.display(&resolved),
                    )
                    .as_bytes(),
                );
                continue;
            }
            let entries = match ctx.workspace.list(&resolved, false).await {
                Ok(entries) => entries,
                Err(error) => return CommandOutput::path_error("ls", &resolved, &error),
            };
            for entry in entries {
                out.extend_from_slice(
                    render(
                        long,
                        human,
                        entry.kind,
                        entry.len,
                        &ctx.display(&entry.path),
                    )
                    .as_bytes(),
                );
            }
            if recursive {
                let nested = match ctx.workspace.list(&resolved, true).await {
                    Ok(entries) => entries,
                    Err(error) => return CommandOutput::path_error("ls", &resolved, &error),
                };
                for entry in nested {
                    let mut line = String::from(&ctx.display(&entry.path));
                    if entry.kind == VfsKind::Directory {
                        line.push('/');
                    }
                    out.extend_from_slice(format!("{line}\n").as_bytes());
                }
            }
        }
        CommandOutput::success(out)
    }
}

fn render(long: bool, human: bool, kind: VfsKind, len: u64, name: &str) -> String {
    if long {
        let tag = if kind == VfsKind::Directory { 'd' } else { '-' };
        let size = if human {
            format!("{:>10}", human_size(len))
        } else {
            format!("{len:>10}")
        };
        format!("{tag} {size} {name}\n")
    } else {
        let suffix = if kind == VfsKind::Directory { "/" } else { "" };
        format!("{name}{suffix}\n")
    }
}

/// `1536` → `1.5K`（`ls -h` 用）。
fn human_size(len: u64) -> String {
    let units = ["", "K", "M", "G", "T"];
    let mut value = len as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < units.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{len}")
    } else if value >= 10.0 {
        format!("{value:.0}{}", units[unit])
    } else {
        format!("{value:.1}{}", units[unit])
    }
}

/// `pwd`
pub struct Pwd;

#[async_trait]
impl Command for Pwd {
    fn name(&self) -> &'static str {
        "pwd"
    }

    fn usage(&self) -> &'static str {
        "pwd"
    }

    async fn run(&self, ctx: &CommandContext, _args: &[String]) -> CommandOutput {
        CommandOutput::success(format!("{}\n", ctx.cwd))
    }
}

/// `mkdir [-p] DIR...`
pub struct Mkdir;

#[async_trait]
impl Command for Mkdir {
    fn name(&self) -> &'static str {
        "mkdir"
    }

    fn usage(&self) -> &'static str {
        "mkdir [-p] DIR..."
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let parents = args.iter().any(|arg| arg == "-p");
        let targets: Vec<&String> = args.iter().filter(|arg| *arg != "-p").collect();
        if targets.is_empty() {
            return CommandOutput::usage("mkdir", "missing operand");
        }
        for target in targets {
            let path = match ctx.resolve(target) {
                Ok(path) => path,
                Err(error) => {
                    return CommandOutput::failure(1, format!("mkdir: {target}: {error}\n"));
                }
            };
            if parents {
                if let Err(error) = create_parents(ctx, &path).await {
                    return CommandOutput::failure(1, format!("mkdir: {target}: {error}\n"));
                }
            } else if let Err(error) = ctx.workspace.create_dir(&path).await {
                return CommandOutput::path_error("mkdir", &path, &error);
            }
        }
        CommandOutput::empty()
    }
}

async fn create_parents(ctx: &CommandContext, path: &VfsPath) -> Result<(), String> {
    let mut current = path.parent();
    let mut chain = vec![path.clone()];
    while let Some(parent) = current {
        if parent.is_root() {
            break;
        }
        chain.push(parent.clone());
        current = parent.parent();
    }
    chain.reverse();
    for entry in chain {
        match ctx.workspace.stat(&entry).await {
            Ok(metadata) if metadata.kind == VfsKind::Directory => continue,
            Ok(_) => return Err(format!("{entry} exists and is not a directory")),
            Err(_) => ctx
                .workspace
                .create_dir(&entry)
                .await
                .map_err(|error| error.strerror().to_owned())?,
        }
    }
    Ok(())
}

/// `rmdir DIR...`
pub struct Rmdir;

#[async_trait]
impl Command for Rmdir {
    fn name(&self) -> &'static str {
        "rmdir"
    }

    fn usage(&self) -> &'static str {
        "rmdir DIR..."
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        if args.is_empty() {
            return CommandOutput::usage("rmdir", "missing operand");
        }
        for target in args {
            let path = match ctx.resolve(target) {
                Ok(path) => path,
                Err(error) => {
                    return CommandOutput::failure(1, format!("rmdir: {target}: {error}\n"));
                }
            };
            if let Err(error) = ctx.workspace.remove(&path, false).await {
                return CommandOutput::path_error("rmdir", &path, &error);
            }
        }
        CommandOutput::empty()
    }
}

/// `rm [-r] [-f] FILE...`
pub struct Rm;

#[async_trait]
impl Command for Rm {
    fn name(&self) -> &'static str {
        "rm"
    }

    fn usage(&self) -> &'static str {
        "rm [-r] [-f] [-d] FILE..."
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut recursive = false;
        let mut force = false;
        let mut remove_empty_dirs = false;
        let mut targets = Vec::new();
        for arg in args {
            match arg.as_str() {
                "-r" | "-R" => recursive = true,
                "-f" => force = true,
                "-d" => remove_empty_dirs = true,
                other if other.starts_with('-') && other.len() > 1 => {
                    return CommandOutput::usage("rm", format!("invalid option -- '{other}'"));
                }
                other => targets.push(other.to_owned()),
            }
        }
        if targets.is_empty() {
            return if force {
                CommandOutput::empty()
            } else {
                CommandOutput::usage("rm", "missing operand")
            };
        }
        for target in targets {
            let path = match ctx.resolve(&target) {
                Ok(path) => path,
                Err(error) => {
                    return CommandOutput::failure(1, format!("rm: {target}: {error}\n"));
                }
            };
            let metadata = match ctx.workspace.stat(&path).await {
                Ok(metadata) => Some(metadata),
                Err(error) => {
                    if force {
                        continue;
                    }
                    return CommandOutput::path_error("rm", &path, &error);
                }
            };
            if metadata.is_some_and(|metadata| metadata.kind == VfsKind::Directory)
                && !recursive
                && !remove_empty_dirs
            {
                return CommandOutput::failure(
                    1,
                    format!("rm: {target}: Is a directory (use -r)\n"),
                );
            }
            // `-d` 只删空目录：非递归删除，非空时后端返回 `DirectoryNotEmpty`。
            if let Err(error) = ctx.workspace.remove(&path, recursive).await {
                if force {
                    continue;
                }
                return CommandOutput::path_error("rm", &path, &error);
            }
        }
        CommandOutput::empty()
    }
}

/// `cp [-r] SOURCE... DEST`
pub struct Cp;

#[async_trait]
impl Command for Cp {
    fn name(&self) -> &'static str {
        "cp"
    }

    fn usage(&self) -> &'static str {
        "cp [-r] [-n] SOURCE... DEST"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let recursive = args.iter().any(|arg| arg == "-r" || arg == "-R");
        let no_clobber = args.iter().any(|arg| arg == "-n");
        let operands: Vec<&String> = args
            .iter()
            .filter(|arg| !matches!(arg.as_str(), "-r" | "-R" | "-n"))
            .collect();
        if operands.len() < 2 {
            return CommandOutput::usage("cp", "missing destination operand");
        }
        let (sources, destination) = operands.split_at(operands.len() - 1);
        let destination = match ctx.resolve(destination[0]) {
            Ok(path) => path,
            Err(error) => {
                return CommandOutput::failure(1, format!("cp: {}: {error}\n", destination[0]));
            }
        };
        let destination_is_dir = ctx
            .workspace
            .stat(&destination)
            .await
            .is_ok_and(|metadata| metadata.kind == VfsKind::Directory);
        if sources.len() > 1 && !destination_is_dir {
            return CommandOutput::failure(1, "cp: target is not a directory\n");
        }
        for source in sources {
            let from = match ctx.resolve(source) {
                Ok(path) => path,
                Err(error) => return CommandOutput::failure(1, format!("cp: {source}: {error}\n")),
            };
            let to = if destination_is_dir {
                match from.file_name() {
                    Some(name) => match destination.join(name) {
                        Ok(path) => path,
                        Err(error) => {
                            return CommandOutput::failure(1, format!("cp: {source}: {error}\n"));
                        }
                    },
                    None => return CommandOutput::failure(1, format!("cp: {source}: invalid\n")),
                }
            } else {
                destination.clone()
            };
            let metadata = match ctx.workspace.stat(&from).await {
                Ok(metadata) => metadata,
                Err(error) => return CommandOutput::path_error("cp", &from, &error),
            };
            if no_clobber && ctx.workspace.stat(&to).await.is_ok() {
                continue;
            }
            let result = if metadata.kind == VfsKind::Directory {
                if !recursive {
                    return CommandOutput::failure(
                        1,
                        format!("cp: {source}: Is a directory (use -r)\n"),
                    );
                }
                ctx.workspace.copy(&from, &to).await
            } else {
                ctx.workspace.copy(&from, &to).await
            };
            if let Err(error) = result {
                return CommandOutput::path_error("cp", &to, &error);
            }
        }
        CommandOutput::empty()
    }
}

/// `mv SOURCE... DEST`
pub struct Mv;

#[async_trait]
impl Command for Mv {
    fn name(&self) -> &'static str {
        "mv"
    }

    fn usage(&self) -> &'static str {
        "mv SOURCE... DEST"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let operands: Vec<&String> = args.iter().filter(|arg| !arg.starts_with('-')).collect();
        if operands.len() < 2 {
            return CommandOutput::usage("mv", "missing destination operand");
        }
        let (sources, destination) = operands.split_at(operands.len() - 1);
        let destination = match ctx.resolve(destination[0]) {
            Ok(path) => path,
            Err(error) => {
                return CommandOutput::failure(1, format!("mv: {}: {error}\n", destination[0]));
            }
        };
        let destination_is_dir = ctx
            .workspace
            .stat(&destination)
            .await
            .is_ok_and(|metadata| metadata.kind == VfsKind::Directory);
        if sources.len() > 1 && !destination_is_dir {
            return CommandOutput::failure(1, "mv: target is not a directory\n");
        }
        for source in sources {
            let from = match ctx.resolve(source) {
                Ok(path) => path,
                Err(error) => return CommandOutput::failure(1, format!("mv: {source}: {error}\n")),
            };
            let to = if destination_is_dir {
                match from.file_name() {
                    Some(name) => match destination.join(name) {
                        Ok(path) => path,
                        Err(error) => {
                            return CommandOutput::failure(1, format!("mv: {source}: {error}\n"));
                        }
                    },
                    None => return CommandOutput::failure(1, format!("mv: {source}: invalid\n")),
                }
            } else {
                destination.clone()
            };
            if let Err(error) = ctx.workspace.rename(&from, &to).await {
                return CommandOutput::path_error("mv", &from, &error);
            }
        }
        CommandOutput::empty()
    }
}

/// `touch FILE...`
pub struct Touch;

#[async_trait]
impl Command for Touch {
    fn name(&self) -> &'static str {
        "touch"
    }

    fn usage(&self) -> &'static str {
        "touch FILE..."
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        if args.is_empty() {
            return CommandOutput::usage("touch", "missing operand");
        }
        let now = SystemTime::now();
        for target in args {
            let path = match ctx.resolve(target) {
                Ok(path) => path,
                Err(error) => {
                    return CommandOutput::failure(1, format!("touch: {target}: {error}\n"));
                }
            };
            let exists = ctx.workspace.stat(&path).await.is_ok();
            if exists {
                if let Err(error) = ctx.workspace.set_times(&path, Some(now), Some(now)).await {
                    if !matches!(error, tower_agent_vfs::VfsError::Unsupported { .. }) {
                        return CommandOutput::path_error("touch", &path, &error);
                    }
                }
            } else if let Err(error) = ctx.workspace.write(&path, &[]).await {
                return CommandOutput::path_error("touch", &path, &error);
            }
        }
        CommandOutput::empty()
    }
}

/// `ln -s TARGET LINK`
pub struct Ln;

#[async_trait]
impl Command for Ln {
    fn name(&self) -> &'static str {
        "ln"
    }

    fn usage(&self) -> &'static str {
        "ln -s TARGET LINK"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let symbolic = args.iter().any(|arg| arg == "-s");
        let operands: Vec<&String> = args.iter().filter(|arg| !arg.starts_with('-')).collect();
        if !symbolic {
            return CommandOutput::failure(
                2,
                "ln: hard links are not supported by the workspace; use -s\n",
            );
        }
        if operands.len() != 2 {
            return CommandOutput::usage("ln", "missing operand");
        }
        let target = match ctx.resolve(operands[0]) {
            Ok(path) => path,
            Err(error) => {
                return CommandOutput::failure(1, format!("ln: {}: {error}\n", operands[0]));
            }
        };
        let link = match ctx.resolve(operands[1]) {
            Ok(path) => path,
            Err(error) => {
                return CommandOutput::failure(1, format!("ln: {}: {error}\n", operands[1]));
            }
        };
        match ctx.workspace.symlink(&target, &link).await {
            Ok(()) => CommandOutput::empty(),
            Err(error) => CommandOutput::path_error("ln", &link, &error),
        }
    }
}

/// `stat PATH`
pub struct Stat;

#[async_trait]
impl Command for Stat {
    fn name(&self) -> &'static str {
        "stat"
    }

    fn usage(&self) -> &'static str {
        "stat PATH"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        if args.is_empty() {
            return CommandOutput::usage("stat", "missing operand");
        }
        let mut out = String::new();
        for target in args {
            let path = match ctx.resolve(target) {
                Ok(path) => path,
                Err(error) => {
                    return CommandOutput::failure(1, format!("stat: {target}: {error}\n"));
                }
            };
            let metadata = match ctx.workspace.stat(&path).await {
                Ok(metadata) => metadata,
                Err(error) => return CommandOutput::path_error("stat", &path, &error),
            };
            let kind = if metadata.kind == VfsKind::Directory {
                "directory"
            } else {
                "file"
            };
            out.push_str(&format!("  File: {}\n", ctx.display(&path)));
            out.push_str(&format!("  Type: {kind}\n"));
            out.push_str(&format!("  Size: {}\n", metadata.len));
            if let Some(modified) = metadata.last_modified {
                if let Ok(since) = modified.duration_since(SystemTime::UNIX_EPOCH) {
                    out.push_str(&format!("Modify: {}\n", since.as_secs()));
                }
            }
        }
        CommandOutput::success(out)
    }
}

/// `basename PATH [SUFFIX]`
pub struct Basename;

#[async_trait]
impl Command for Basename {
    fn name(&self) -> &'static str {
        "basename"
    }

    fn usage(&self) -> &'static str {
        "basename PATH [SUFFIX]"
    }

    async fn run(&self, _ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let Some(path) = args.first() else {
            return CommandOutput::usage("basename", "missing operand");
        };
        let trimmed = path.trim_end_matches('/');
        let mut name = trimmed.rsplit('/').next().unwrap_or(trimmed).to_owned();
        if let Some(suffix) = args.get(1) {
            if !suffix.is_empty() && name.ends_with(suffix.as_str()) {
                let keep = name.len() - suffix.len();
                name.truncate(keep);
            }
        }
        CommandOutput::success(format!("{name}\n"))
    }
}

/// `dirname PATH`
pub struct Dirname;

#[async_trait]
impl Command for Dirname {
    fn name(&self) -> &'static str {
        "dirname"
    }

    fn usage(&self) -> &'static str {
        "dirname PATH"
    }

    async fn run(&self, _ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let Some(path) = args.first() else {
            return CommandOutput::usage("dirname", "missing operand");
        };
        let trimmed = path.trim_end_matches('/');
        let parent = match trimmed.rsplit_once('/') {
            Some(("", _)) => "/",
            Some((parent, _)) => parent,
            None => ".",
        };
        CommandOutput::success(format!("{parent}\n"))
    }
}

/// `du [-s] [-a] [path...]`
pub struct Du;

#[async_trait]
impl Command for Du {
    fn name(&self) -> &'static str {
        "du"
    }

    fn usage(&self) -> &'static str {
        "du [-s] [path...]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let summary = args.iter().any(|arg| arg == "-s");
        let mut paths: Vec<String> = args
            .iter()
            .filter(|arg| !arg.starts_with('-'))
            .cloned()
            .collect();
        if paths.is_empty() {
            paths.push(".".to_owned());
        }
        let mut out = String::new();
        for target in paths {
            let path = match ctx.resolve(&target) {
                Ok(path) => path,
                Err(error) => {
                    return CommandOutput::failure(1, format!("du: {target}: {error}\n"));
                }
            };
            let metadata = match ctx.workspace.stat(&path).await {
                Ok(metadata) => metadata,
                Err(error) => return CommandOutput::path_error("du", &path, &error),
            };
            if metadata.kind == VfsKind::File {
                out.push_str(&format!("{}\t{}\n", metadata.len, ctx.display(&path)));
                continue;
            }
            let entries = match ctx.workspace.list(&path, true).await {
                Ok(entries) => entries,
                Err(error) => return CommandOutput::path_error("du", &path, &error),
            };
            let total: u64 = entries
                .iter()
                .filter(|entry| entry.kind == VfsKind::File)
                .map(|entry| entry.len)
                .sum();
            out.push_str(&format!("{total}\t{}\n", ctx.display(&path)));
            if !summary {
                for entry in entries.iter().filter(|entry| entry.kind == VfsKind::File) {
                    out.push_str(&format!("{}\t{}\n", entry.len, ctx.display(&entry.path)));
                }
            }
        }
        CommandOutput::success(out)
    }
}

/// `test EXPR` / `[ EXPR ]`
pub struct Test;

#[async_trait]
impl Command for Test {
    fn name(&self) -> &'static str {
        "test"
    }

    fn usage(&self) -> &'static str {
        "test [-e|-f|-d|-s|-z|-n] OPERAND | A = B | A != B"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let args: Vec<&str> = if args.first().is_some_and(|arg| arg == "[") {
            args.iter()
                .filter(|arg| *arg != "[" && *arg != "]")
                .map(String::as_str)
                .collect()
        } else {
            args.iter().map(String::as_str).collect()
        };
        let result = evaluate(ctx, &args).await;
        CommandOutput {
            code: i32::from(!result),
            stdout: Vec::new(),
            stderr: Vec::new(),
        }
    }
}

async fn evaluate(ctx: &CommandContext, args: &[&str]) -> bool {
    match args {
        [] => false,
        [operand] => !operand.is_empty(),
        ["-z", operand] => operand.is_empty(),
        ["-n", operand] => !operand.is_empty(),
        [left, "=", right] | [left, "==", right] => left == right,
        [left, "!=", right] => left != right,
        [flag, operand] => {
            let Ok(path) = ctx.resolve(operand) else {
                return false;
            };
            let Ok(metadata) = ctx.workspace.stat(&path).await else {
                return false;
            };
            match *flag {
                "-e" => true,
                "-f" => metadata.kind == VfsKind::File,
                "-d" => metadata.kind == VfsKind::Directory,
                "-s" => metadata.len > 0,
                _ => false,
            }
        }
        _ => false,
    }
}

/// `true`
pub struct True;

#[async_trait]
impl Command for True {
    fn name(&self) -> &'static str {
        "true"
    }

    fn usage(&self) -> &'static str {
        "true"
    }

    async fn run(&self, _ctx: &CommandContext, _args: &[String]) -> CommandOutput {
        CommandOutput::empty()
    }
}

/// `false`
pub struct False;

#[async_trait]
impl Command for False {
    fn name(&self) -> &'static str {
        "false"
    }

    fn usage(&self) -> &'static str {
        "false"
    }

    async fn run(&self, _ctx: &CommandContext, _args: &[String]) -> CommandOutput {
        CommandOutput::failure(1, "")
    }
}

/// `realpath PATH...` —— 归一化并解析符号链接后的虚拟绝对路径。
pub struct Realpath;

#[async_trait]
impl Command for Realpath {
    fn name(&self) -> &'static str {
        "realpath"
    }

    fn usage(&self) -> &'static str {
        "realpath PATH..."
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        if args.is_empty() {
            return CommandOutput::usage("realpath", "missing operand");
        }
        let mut out = String::new();
        for target in args {
            let path = match ctx.resolve(target) {
                Ok(path) => path,
                Err(error) => {
                    return CommandOutput::failure(1, format!("realpath: {target}: {error}\n"));
                }
            };
            if let Err(error) = ctx.workspace.stat(&path).await {
                return CommandOutput::path_error("realpath", &path, &error);
            }
            let resolved = match follow_links(ctx, path).await {
                Ok(path) => path,
                Err(output) => return output,
            };
            out.push_str(resolved.as_str());
            out.push('\n');
        }
        CommandOutput::success(out)
    }
}

/// 逐级解析符号链接（最多 40 跳，和 Linux 的 `MAXSYMLINKS` 一致）。
async fn follow_links(ctx: &CommandContext, path: VfsPath) -> Result<VfsPath, CommandOutput> {
    let mut current = path;
    for _ in 0..40 {
        match ctx.workspace.read_link(&current).await {
            Ok(target) => {
                let next = if target.starts_with('/') {
                    VfsPath::parse(&target)
                } else {
                    current.parent().unwrap_or_else(VfsPath::root).join(&target)
                };
                current = match next {
                    Ok(path) => path,
                    Err(error) => {
                        return Err(CommandOutput::failure(
                            1,
                            format!("realpath: {target}: {error}\n"),
                        ));
                    }
                };
            }
            Err(_) => return Ok(current),
        }
    }
    Err(CommandOutput::failure(
        1,
        "realpath: too many levels of symbolic links\n",
    ))
}

/// `readlink PATH`
pub struct Readlink;

#[async_trait]
impl Command for Readlink {
    fn name(&self) -> &'static str {
        "readlink"
    }

    fn usage(&self) -> &'static str {
        "readlink PATH"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        if args.is_empty() {
            return CommandOutput::usage("readlink", "missing operand");
        }
        let mut out = String::new();
        for target in args {
            let path = match ctx.resolve(target) {
                Ok(path) => path,
                Err(error) => {
                    return CommandOutput::failure(1, format!("readlink: {target}: {error}\n"));
                }
            };
            match ctx.workspace.read_link(&path).await {
                Ok(link) => {
                    out.push_str(&link);
                    out.push('\n');
                }
                Err(_) => {
                    return CommandOutput::failure(
                        1,
                        format!("readlink: {target}: Invalid argument\n"),
                    );
                }
            }
        }
        CommandOutput::success(out)
    }
}

/// `unlink PATH` —— 只删单个文件（不递归、不删目录）。
pub struct Unlink;

#[async_trait]
impl Command for Unlink {
    fn name(&self) -> &'static str {
        "unlink"
    }

    fn usage(&self) -> &'static str {
        "unlink PATH"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let Some(target) = args.first() else {
            return CommandOutput::usage("unlink", "missing operand");
        };
        if args.len() > 1 {
            return CommandOutput::usage("unlink", "too many operands");
        }
        let path = match ctx.resolve(target) {
            Ok(path) => path,
            Err(error) => return CommandOutput::failure(1, format!("unlink: {target}: {error}\n")),
        };
        if ctx
            .workspace
            .stat(&path)
            .await
            .is_ok_and(|metadata| metadata.kind == VfsKind::Directory)
        {
            return CommandOutput::failure(1, format!("unlink: {target}: Is a directory\n"));
        }
        match ctx.workspace.remove(&path, false).await {
            Ok(()) => CommandOutput::empty(),
            Err(error) => CommandOutput::path_error("unlink", &path, &error),
        }
    }
}

/// `mktemp [-d] [template]`
pub struct Mktemp;

#[async_trait]
impl Command for Mktemp {
    fn name(&self) -> &'static str {
        "mktemp"
    }

    fn usage(&self) -> &'static str {
        "mktemp [-d] [template]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut directory = false;
        let mut operands = Vec::new();
        for arg in args {
            match arg.as_str() {
                "-d" => directory = true,
                "-p" => return CommandOutput::usage("mktemp", "`-p` is not supported; use a path"),
                other if other.starts_with('-') && other.len() > 1 => {
                    return CommandOutput::usage("mktemp", format!("invalid option -- '{other}'"));
                }
                other => operands.push(other.to_owned()),
            }
        }
        let template = operands
            .first()
            .cloned()
            .unwrap_or_else(|| "tmp.XXXXXXXXXX".to_owned());
        // 只支持 GNU 的 `X` 占位（模板末尾的连续 X 被替换）。
        let (prefix, placeholders) = match template.rfind(|ch: char| ch != 'X') {
            Some(index) => (&template[..=index], template[index + 1..].len()),
            None => ("", template.len()),
        };
        let width = placeholders.max(6);
        let mut seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15)
            | 1;
        for _ in 0..64 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let alphabet = b"abcdefghijklmnopqrstuvwxyz0123456789";
            let mut name = String::from(prefix);
            let mut value = seed;
            for _ in 0..width {
                name.push(char::from(
                    alphabet[(value % alphabet.len() as u64) as usize],
                ));
                value /= alphabet.len() as u64;
            }
            let path = match ctx.resolve(&name) {
                Ok(path) => path,
                Err(error) => {
                    return CommandOutput::failure(1, format!("mktemp: {name}: {error}\n"));
                }
            };
            let result = if directory {
                ctx.workspace.create_dir(&path).await
            } else {
                ctx.workspace
                    .write_with(
                        &path,
                        &[],
                        tower_agent_vfs::WriteOptions {
                            overwrite: false,
                            ..tower_agent_vfs::WriteOptions::default()
                        },
                    )
                    .await
            };
            match result {
                Ok(()) => return CommandOutput::success(format!("{}\n", ctx.display(&path))),
                Err(tower_agent_vfs::VfsError::ConditionNotMatch(_)) => continue,
                Err(error) => return CommandOutput::path_error("mktemp", &path, &error),
            }
        }
        CommandOutput::failure(1, "mktemp: failed to create a unique name\n")
    }
}
