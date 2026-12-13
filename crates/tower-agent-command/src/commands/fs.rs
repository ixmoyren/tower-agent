//! 文件类命令：`ls` / `pwd` / `mkdir` / `rmdir` / `rm` / `cp` / `mv` / `touch` /
//! `ln` / `stat` / `basename` / `dirname` / `du` / `test` / `true` / `false`。

use std::time::SystemTime;

use async_trait::async_trait;
use tower_agent_vfs::{VfsKind, VfsPath};

use crate::{
    registry::{Command, CommandContext, CommandOutput},
    util::errno_text,
};

/// `ls [-a] [-l] [-R] [path...]`
pub struct Ls;

#[async_trait]
impl Command for Ls {
    fn name(&self) -> &'static str {
        "ls"
    }

    fn usage(&self) -> &'static str {
        "ls [-a] [-l] [-R] [path...]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut long = false;
        let mut recursive = false;
        let mut paths = Vec::new();
        for arg in args {
            match arg.as_str() {
                "-l" => long = true,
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
            if metadata.kind == VfsKind::File {
                out.extend_from_slice(
                    render(long, metadata.kind, metadata.len, &ctx.display(&resolved)).as_bytes(),
                );
                continue;
            }
            let entries = match ctx.workspace.list(&resolved, false).await {
                Ok(entries) => entries,
                Err(error) => return CommandOutput::path_error("ls", &resolved, &error),
            };
            for entry in entries {
                out.extend_from_slice(
                    render(long, entry.kind, entry.len, &ctx.display(&entry.path)).as_bytes(),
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

fn render(long: bool, kind: VfsKind, len: u64, name: &str) -> String {
    if long {
        let tag = if kind == VfsKind::Directory { 'd' } else { '-' };
        format!("{tag} {len:>10} {name}\n")
    } else {
        let suffix = if kind == VfsKind::Directory { "/" } else { "" };
        format!("{name}{suffix}\n")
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
                .map_err(|error| errno_text(&error).to_owned())?,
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
        "rm [-r] [-f] FILE..."
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut recursive = false;
        let mut force = false;
        let mut targets = Vec::new();
        for arg in args {
            match arg.as_str() {
                "-r" | "-R" => recursive = true,
                "-f" => force = true,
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
            if metadata.is_some_and(|metadata| metadata.kind == VfsKind::Directory) && !recursive {
                return CommandOutput::failure(
                    1,
                    format!("rm: {target}: Is a directory (use -r)\n"),
                );
            }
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
        "cp [-r] SOURCE... DEST"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let recursive = args.iter().any(|arg| arg == "-r" || arg == "-R");
        let operands: Vec<&String> = args
            .iter()
            .filter(|arg| *arg != "-r" && *arg != "-R")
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
