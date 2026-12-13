//! 检索类命令：`grep` / `find` / `sed`。

use async_trait::async_trait;
use regex::{Regex, RegexBuilder};
use tower_agent_vfs::VfsKind;

use crate::{
    registry::{Command, CommandContext, CommandOutput},
    util::{depth_of, glob_match, split_lines},
};

/// 收集 `grep` / `sed` 的输入文件：显式路径优先，否则读 stdin。
async fn collect_inputs(
    ctx: &CommandContext,
    command: &str,
    paths: &[String],
    recursive: bool,
    no_ignore: bool,
) -> Result<Vec<(String, Vec<u8>)>, CommandOutput> {
    if paths.is_empty() {
        return Ok(vec![("<stdin>".to_owned(), ctx.stdin.clone())]);
    }
    let mut inputs = Vec::new();
    for path in paths {
        let resolved = ctx
            .resolve(path)
            .map_err(|error| CommandOutput::failure(1, format!("{command}: {path}: {error}\n")))?;
        let metadata = ctx
            .workspace
            .stat(&resolved)
            .await
            .map_err(|error| CommandOutput::path_error(command, &resolved, &error))?;
        if metadata.kind == VfsKind::Directory {
            if !recursive {
                return Err(CommandOutput::failure(
                    1,
                    format!("{command}: {path}: Is a directory\n"),
                ));
            }
            let entries = ctx
                .workspace
                .list(&resolved, true)
                .await
                .map_err(|error| CommandOutput::path_error(command, &resolved, &error))?;
            let ignores = if no_ignore {
                None
            } else {
                Some(tower_agent_vfs::VfsIgnores::load(&ctx.workspace, &resolved).await)
            };
            for entry in entries {
                if entry.kind != VfsKind::File {
                    continue;
                }
                if ignores
                    .as_ref()
                    .is_some_and(|ignores| ignores.is_ignored(&entry.path, false))
                {
                    continue;
                }
                let data = ctx
                    .workspace
                    .read(&entry.path)
                    .await
                    .map_err(|error| CommandOutput::path_error(command, &entry.path, &error))?;
                inputs.push((ctx.display(&entry.path), data));
            }
        } else {
            let data = ctx
                .workspace
                .read(&resolved)
                .await
                .map_err(|error| CommandOutput::path_error(command, &resolved, &error))?;
            inputs.push((ctx.display(&resolved), data));
        }
    }
    Ok(inputs)
}

/// `grep` 的选项。
#[derive(Default)]
struct GrepOptions {
    ignore_case: bool,
    line_number: bool,
    invert: bool,
    count: bool,
    files_with_matches: bool,
    recursive: bool,
    no_ignore: bool,
    only_matching: bool,
    word_match: bool,
    line_match: bool,
    before: usize,
    after: usize,
}

/// `grep [-i] [-n] [-v] [-c] [-l] [-r] PATTERN [PATH...]`
pub struct Grep;

#[async_trait]
impl Command for Grep {
    fn name(&self) -> &'static str {
        "grep"
    }

    fn usage(&self) -> &'static str {
        "grep [-i] [-n] [-v] [-c] [-l] [-o] [-w] [-x] [-A N] [-B N] [-C N] [-r] [--no-ignore] PATTERN [PATH...]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut options = GrepOptions::default();
        let mut rest = Vec::new();
        let mut pattern: Option<String> = None;
        let mut index = 0;
        while index < args.len() {
            let arg = &args[index];
            match arg.as_str() {
                "-i" => options.ignore_case = true,
                "-n" => options.line_number = true,
                "-v" => options.invert = true,
                "-c" => options.count = true,
                "-l" => options.files_with_matches = true,
                "-r" | "-R" => options.recursive = true,
                "--no-ignore" => options.no_ignore = true,
                "-o" => options.only_matching = true,
                "-w" => options.word_match = true,
                "-x" => options.line_match = true,
                "-A" | "-B" | "-C" => {
                    let which = arg.clone();
                    index += 1;
                    let Some(value) = args
                        .get(index)
                        .and_then(|value| value.parse::<usize>().ok())
                    else {
                        return CommandOutput::usage("grep", format!("invalid `{which}`"));
                    };
                    match which.as_str() {
                        "-A" => options.after = value,
                        "-B" => options.before = value,
                        _ => {
                            options.before = value;
                            options.after = value;
                        }
                    }
                }
                "-E" | "-F" => {}
                other if other.starts_with('-') && other.len() > 1 => {
                    return CommandOutput::usage("grep", format!("invalid option -- '{other}'"));
                }
                other => match &pattern {
                    None => pattern = Some(other.to_owned()),
                    Some(_) => rest.push(other.to_owned()),
                },
            }
            index += 1;
        }
        let Some(pattern) = pattern else {
            return CommandOutput::usage("grep", "missing pattern");
        };
        let expression = if options.line_match {
            format!("^(?:{pattern})$")
        } else if options.word_match {
            format!(r"\b(?:{pattern})\b")
        } else {
            pattern.clone()
        };
        let regex = match build_regex(&expression, options.ignore_case) {
            Ok(regex) => regex,
            Err(error) => return CommandOutput::failure(2, format!("grep: {error}\n")),
        };
        let inputs =
            match collect_inputs(ctx, "grep", &rest, options.recursive, options.no_ignore).await {
                Ok(inputs) => inputs,
                Err(output) => return output,
            };
        let multiple = inputs.len() > 1 || options.recursive;
        let mut out = Vec::new();
        let mut matched_any = false;
        for (name, data) in inputs {
            let lines = split_lines(&data);
            let texts: Vec<String> = lines
                .iter()
                .map(|line| String::from_utf8_lossy(line).into_owned())
                .collect();
            let matches: Vec<bool> = texts
                .iter()
                .map(|text| regex.is_match(text) != options.invert)
                .collect();
            let hits = matches.iter().filter(|matched| **matched).count();
            if hits > 0 {
                matched_any = true;
            }
            if options.files_with_matches {
                if hits > 0 {
                    out.extend_from_slice(format!("{name}\n").as_bytes());
                }
                continue;
            }
            if options.count {
                if multiple {
                    out.extend_from_slice(format!("{name}:").as_bytes());
                }
                out.extend_from_slice(format!("{hits}\n").as_bytes());
                continue;
            }
            if options.only_matching {
                for (index, text) in texts.iter().enumerate() {
                    if !matches[index] {
                        continue;
                    }
                    for matched in regex.find_iter(text) {
                        if multiple {
                            out.extend_from_slice(format!("{name}:").as_bytes());
                        }
                        if options.line_number {
                            out.extend_from_slice(format!("{}:", index + 1).as_bytes());
                        }
                        out.extend_from_slice(matched.as_str().as_bytes());
                        out.push(b'\n');
                    }
                }
                continue;
            }
            // 上下文（-A/-B/-C）：先标记要输出的行区间，再按组输出，组间用 `--` 分隔。
            let with_context = options.before > 0 || options.after > 0;
            let mut selected = vec![false; texts.len()];
            if with_context {
                for (index, matched) in matches.iter().enumerate() {
                    if !*matched {
                        continue;
                    }
                    let start = index.saturating_sub(options.before);
                    let end = (index + options.after + 1).min(texts.len());
                    for slot in &mut selected[start..end] {
                        *slot = true;
                    }
                }
            } else {
                selected.clone_from(&matches);
            }
            let mut previous_emitted: Option<usize> = None;
            for (index, line) in lines.iter().enumerate() {
                if !selected[index] {
                    continue;
                }
                if with_context
                    && previous_emitted.is_some_and(|previous| index > previous + 1)
                    && index > 0
                {
                    out.extend_from_slice(b"--\n");
                }
                previous_emitted = Some(index);
                if multiple {
                    out.extend_from_slice(format!("{name}:").as_bytes());
                }
                if options.line_number {
                    out.extend_from_slice(format!("{}:", index + 1).as_bytes());
                }
                // 上下文行的分隔符：匹配行用 `:`，上下文行用 `-`。
                if with_context && options.line_number && !matches[index] {
                    let len = out.len();
                    if len > 0 && out[len - 1] == b':' {
                        out[len - 1] = b'-';
                    }
                }
                out.extend_from_slice(line);
                out.push(b'\n');
            }
        }
        CommandOutput {
            code: i32::from(!matched_any),
            stdout: out,
            stderr: Vec::new(),
        }
    }
}

fn build_regex(pattern: &str, ignore_case: bool) -> Result<Regex, String> {
    RegexBuilder::new(pattern)
        .case_insensitive(ignore_case)
        .build()
        .map_err(|error| format!("invalid pattern: {error}"))
}

/// `find [PATH...] [-name PAT] [-type f|d] [-maxdepth N] [-mindepth N]`
pub struct Find;

#[async_trait]
impl Command for Find {
    fn name(&self) -> &'static str {
        "find"
    }

    fn usage(&self) -> &'static str {
        "find [PATH...] [-name PAT] [-type f|d] [-maxdepth N] [-mindepth N] [--no-ignore]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut roots = Vec::new();
        let mut name: Option<String> = None;
        let mut kind: Option<VfsKind> = None;
        let mut max_depth: Option<usize> = None;
        let mut min_depth = 0usize;
        let mut no_ignore = false;
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "-name" => {
                    index += 1;
                    match args.get(index) {
                        Some(value) => name = Some(value.clone()),
                        None => return CommandOutput::usage("find", "missing argument to `-name`"),
                    }
                }
                "-type" => {
                    index += 1;
                    match args.get(index).map(String::as_str) {
                        Some("f") => kind = Some(VfsKind::File),
                        Some("d") => kind = Some(VfsKind::Directory),
                        Some(other) => {
                            return CommandOutput::usage("find", format!("unknown type: {other}"));
                        }
                        None => return CommandOutput::usage("find", "missing argument to `-type`"),
                    }
                }
                "--no-ignore" => no_ignore = true,
                "-maxdepth" => {
                    index += 1;
                    max_depth = args.get(index).and_then(|value| value.parse().ok());
                    if max_depth.is_none() {
                        return CommandOutput::usage("find", "invalid `-maxdepth`");
                    }
                }
                "-mindepth" => {
                    index += 1;
                    let value = args.get(index).and_then(|value| value.parse().ok());
                    match value {
                        Some(value) => min_depth = value,
                        None => return CommandOutput::usage("find", "invalid `-mindepth`"),
                    }
                }
                other if other.starts_with('-') => {
                    return CommandOutput::usage("find", format!("unknown predicate: {other}"));
                }
                other => roots.push(other.to_owned()),
            }
            index += 1;
        }
        if roots.is_empty() {
            roots.push(".".to_owned());
        }
        let mut out = Vec::new();
        for root in roots {
            let base = match ctx.resolve(&root) {
                Ok(path) => path,
                Err(error) => return CommandOutput::failure(1, format!("find: {root}: {error}\n")),
            };
            let metadata = match ctx.workspace.stat(&base).await {
                Ok(metadata) => metadata,
                Err(error) => {
                    return CommandOutput::path_error("find", &base, &error);
                }
            };
            if metadata.kind == VfsKind::File {
                if matches(kind, name.as_deref(), VfsKind::File, &base) {
                    out.extend_from_slice(format!("{}\n", ctx.display(&base)).as_bytes());
                }
                continue;
            }
            let entries = match ctx.workspace.list(&base, true).await {
                Ok(entries) => entries,
                Err(error) => return CommandOutput::path_error("find", &base, &error),
            };
            let ignores = if no_ignore {
                None
            } else {
                Some(tower_agent_vfs::VfsIgnores::load(&ctx.workspace, &base).await)
            };
            for entry in entries {
                if ignores.as_ref().is_some_and(|ignores| {
                    ignores.is_ignored(&entry.path, entry.kind == VfsKind::Directory)
                }) {
                    continue;
                }
                let depth = depth_of(&base, &entry.path);
                if depth < min_depth {
                    continue;
                }
                if max_depth.is_some_and(|limit| depth > limit) {
                    continue;
                }
                if !matches(kind, name.as_deref(), entry.kind, &entry.path) {
                    continue;
                }
                out.extend_from_slice(format!("{}\n", ctx.display(&entry.path)).as_bytes());
            }
        }
        CommandOutput::success(out)
    }
}

fn matches(
    kind: Option<VfsKind>,
    name: Option<&str>,
    actual: VfsKind,
    path: &tower_agent_vfs::VfsPath,
) -> bool {
    if kind.is_some_and(|expected| expected != actual) {
        return false;
    }
    match name {
        Some(pattern) => path
            .file_name()
            .is_some_and(|value| glob_match(pattern, value)),
        None => true,
    }
}

/// `sed [-n] [-e] 's/REGEX/REPLACEMENT/[g]' [file...]`
///
/// 只实现 s 命令（Agent 实际用到的部分）；其他表达式会明确报错，而不是静默跳过。
pub struct Sed;

#[async_trait]
impl Command for Sed {
    fn name(&self) -> &'static str {
        "sed"
    }

    fn usage(&self) -> &'static str {
        "sed [-n] [-i] 's/REGEX/REPLACEMENT/[g]' [file...]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut quiet = false;
        let mut in_place = false;
        let mut script: Option<String> = None;
        let mut files = Vec::new();
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "-n" => quiet = true,
                "-i" => in_place = true,
                "-e" => {
                    index += 1;
                    match args.get(index) {
                        Some(value) => script = Some(value.clone()),
                        None => return CommandOutput::usage("sed", "option requires an argument"),
                    }
                }
                other if other.starts_with('-') && other.len() > 1 => {
                    return CommandOutput::usage("sed", format!("invalid option -- '{other}'"));
                }
                other => match &script {
                    None => script = Some(other.to_owned()),
                    Some(_) => files.push(other.to_owned()),
                },
            }
            index += 1;
        }
        let Some(script) = script else {
            return CommandOutput::usage("sed", "missing script");
        };
        let substitution = match parse_substitution(&script) {
            Ok(substitution) => substitution,
            Err(message) => return CommandOutput::failure(2, format!("sed: {message}\n")),
        };
        if in_place {
            if files.is_empty() {
                return CommandOutput::usage("sed", "`-i` requires file operands");
            }
            for file in &files {
                let path = match ctx.resolve(file) {
                    Ok(path) => path,
                    Err(error) => {
                        return CommandOutput::failure(1, format!("sed: {file}: {error}\n"));
                    }
                };
                let data = match ctx.workspace.read(&path).await {
                    Ok(data) => data,
                    Err(error) => return CommandOutput::path_error("sed", &path, &error),
                };
                let mut updated = String::new();
                for line in split_lines(&data) {
                    updated.push_str(&substitution.apply(&String::from_utf8_lossy(line)));
                    updated.push('\n');
                }
                if let Err(error) = ctx.workspace.write(&path, updated.as_bytes()).await {
                    return CommandOutput::path_error("sed", &path, &error);
                }
            }
            return CommandOutput::empty();
        }
        let inputs = match collect_inputs(ctx, "sed", &files, false, false).await {
            Ok(inputs) => inputs,
            Err(output) => return output,
        };
        let mut out = Vec::new();
        for (_, data) in inputs {
            for line in split_lines(&data) {
                let text = String::from_utf8_lossy(line);
                let replaced = substitution.apply(&text);
                if !quiet {
                    out.extend_from_slice(replaced.as_bytes());
                    out.push(b'\n');
                }
            }
        }
        CommandOutput::success(out)
    }
}

/// 已解析的 `s/REGEX/REPLACEMENT/[g]`。
struct Substitution {
    regex: Regex,
    replacement: String,
    global: bool,
}

impl Substitution {
    fn apply(&self, input: &str) -> String {
        if self.global {
            self.regex
                .replace_all(input, self.replacement.as_str())
                .into_owned()
        } else {
            self.regex
                .replace(input, self.replacement.as_str())
                .into_owned()
        }
    }
}

fn parse_substitution(script: &str) -> Result<Substitution, String> {
    let mut chars = script.chars();
    match chars.next() {
        Some('s') => {}
        _ => {
            return Err(format!(
                "unsupported expression `{script}` (only `s///` is supported)"
            ));
        }
    }
    let Some(delimiter) = chars.next() else {
        return Err("unterminated `s` command".to_owned());
    };
    let body: String = chars.collect();
    let parts: Vec<&str> = body.split(delimiter).collect();
    if parts.len() < 2 {
        return Err(format!("unterminated `s` command: {script}"));
    }
    let flags = parts.get(2).copied().unwrap_or("");
    if parts.len() > 3 {
        return Err(format!("unterminated `s` command: {script}"));
    }
    let regex = Regex::new(parts[0]).map_err(|error| format!("invalid regex: {error}"))?;
    if !flags.chars().all(|flag| flag == 'g' || flag == 'i') {
        return Err(format!("unsupported flags `{flags}`"));
    }
    let regex = if flags.contains('i') {
        RegexBuilder::new(parts[0])
            .case_insensitive(true)
            .build()
            .map_err(|error| format!("invalid regex: {error}"))?
    } else {
        regex
    };
    Ok(Substitution {
        regex,
        replacement: translate_replacement(parts[1]),
        global: flags.contains('g'),
    })
}

/// `sed` 的 `\1` / `&` 换成 `regex` crate 的 `$1` / `$0`。
fn translate_replacement(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '&' => out.push_str("$0"),
            '\\' => match chars.next() {
                Some(digit) if digit.is_ascii_digit() => {
                    out.push_str("${");
                    out.push(digit);
                    out.push('}');
                }
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            },
            other => out.push(other),
        }
    }
    out
}
