//! 文本类命令：`cat` / `head` / `tail` / `wc` / `echo` / `printf` / `tee` / `tr` /
//! `cut` / `sort` / `uniq` / `seq`。

use async_trait::async_trait;

use crate::{
    registry::{Command, CommandContext, CommandOutput},
    util::{expand_set, parse_int, parse_uint, split_lines, unescape},
};

fn parse_count(args: &[String], default: usize) -> Result<(usize, Vec<String>), CommandOutput> {
    let mut count = default;
    let mut rest = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if let Some(value) = arg.strip_prefix("-n") {
            if value.is_empty() {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err(CommandOutput::failure(2, "option requires an argument\n"));
                };
                count = parse_count_value(value)?;
            } else {
                count = parse_count_value(value)?;
            }
        } else if arg.len() > 1
            && arg.starts_with('-')
            && arg[1..].chars().all(|c| c.is_ascii_digit())
        {
            count = parse_count_value(&arg[1..])?;
        } else {
            rest.push(arg.clone());
        }
        index += 1;
    }
    Ok((count, rest))
}

fn parse_count_value(value: &str) -> Result<usize, CommandOutput> {
    let value = value.strip_prefix('+').unwrap_or(value);
    value
        .parse::<usize>()
        .map_err(|_| CommandOutput::failure(2, format!("invalid number: {value}\n")))
}

/// `cat [-n] [file...]`
pub struct Cat;

#[async_trait]
impl Command for Cat {
    fn name(&self) -> &'static str {
        "cat"
    }

    fn usage(&self) -> &'static str {
        "cat [-n] [file...]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let numbered = args.iter().any(|arg| arg == "-n");
        let files: Vec<&str> = args
            .iter()
            .filter(|arg| *arg != "-n")
            .map(String::as_str)
            .collect();
        let files = if files.is_empty() {
            vec![None]
        } else {
            files.into_iter().map(Some).collect()
        };
        let mut out = Vec::new();
        let mut stderr = Vec::new();
        let mut code = 0;
        let mut line_no = 0usize;
        for file in files {
            match ctx.read_arg("cat", file).await {
                Ok(data) => {
                    if numbered {
                        for line in split_lines(&data) {
                            line_no += 1;
                            out.extend_from_slice(format!("{line_no:>6}\t").as_bytes());
                            out.extend_from_slice(line);
                            out.push(b'\n');
                        }
                    } else {
                        out.extend_from_slice(&data);
                    }
                }
                Err(output) => {
                    code = output.code;
                    stderr.extend_from_slice(&output.stderr);
                }
            }
        }
        CommandOutput {
            code,
            stdout: out,
            stderr,
        }
    }
}

/// `head [-n N] [file...]`
pub struct Head;

#[async_trait]
impl Command for Head {
    fn name(&self) -> &'static str {
        "head"
    }

    fn usage(&self) -> &'static str {
        "head [-n N] [file...]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let (count, files) = match parse_count(args, 10) {
            Ok(parsed) => parsed,
            Err(output) => return output,
        };
        let files = if files.is_empty() {
            vec![None]
        } else {
            files.into_iter().map(Some).collect()
        };
        let mut out = Vec::new();
        for file in files {
            match ctx.read_arg("head", file.as_deref()).await {
                Ok(data) => {
                    for line in split_lines(&data).into_iter().take(count) {
                        out.extend_from_slice(line);
                        out.push(b'\n');
                    }
                }
                Err(output) => return output,
            }
        }
        CommandOutput::success(out)
    }
}

/// `tail [-n N] [file...]`
pub struct Tail;

#[async_trait]
impl Command for Tail {
    fn name(&self) -> &'static str {
        "tail"
    }

    fn usage(&self) -> &'static str {
        "tail [-n N] [file...]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let (count, files) = match parse_count(args, 10) {
            Ok(parsed) => parsed,
            Err(output) => return output,
        };
        let files = if files.is_empty() {
            vec![None]
        } else {
            files.into_iter().map(Some).collect()
        };
        let mut out = Vec::new();
        for file in files {
            match ctx.read_arg("tail", file.as_deref()).await {
                Ok(data) => {
                    let lines = split_lines(&data);
                    let skip = lines.len().saturating_sub(count);
                    for line in lines.into_iter().skip(skip) {
                        out.extend_from_slice(line);
                        out.push(b'\n');
                    }
                }
                Err(output) => return output,
            }
        }
        CommandOutput::success(out)
    }
}

/// `wc [-l] [-w] [-c] [file...]`
pub struct Wc;

#[async_trait]
impl Command for Wc {
    fn name(&self) -> &'static str {
        "wc"
    }

    fn usage(&self) -> &'static str {
        "wc [-l] [-w] [-c] [file...]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut show_lines = false;
        let mut show_words = false;
        let mut show_bytes = false;
        let mut files = Vec::new();
        for arg in args {
            match arg.as_str() {
                "-l" => show_lines = true,
                "-w" => show_words = true,
                "-c" => show_bytes = true,
                other if other.starts_with('-') => {
                    return CommandOutput::usage("wc", format!("invalid option -- '{other}'"));
                }
                other => files.push(other.to_owned()),
            }
        }
        if !show_lines && !show_words && !show_bytes {
            show_lines = true;
            show_words = true;
            show_bytes = true;
        }
        let targets: Vec<Option<String>> = if files.is_empty() {
            vec![None]
        } else {
            files.into_iter().map(Some).collect()
        };
        let mut out = String::new();
        for target in targets {
            let data = match ctx.read_arg("wc", target.as_deref()).await {
                Ok(data) => data,
                Err(output) => return output,
            };
            let lines = data.iter().filter(|byte| **byte == b'\n').count();
            let words = String::from_utf8_lossy(&data).split_whitespace().count();
            let mut columns = Vec::new();
            if show_lines {
                columns.push(format!("{lines:>7}"));
            }
            if show_words {
                columns.push(format!("{words:>7}"));
            }
            if show_bytes {
                columns.push(format!("{:>7}", data.len()));
            }
            match &target {
                Some(name) => out.push_str(&format!("{} {name}\n", columns.join(" "))),
                None => out.push_str(&format!("{}\n", columns.join(" "))),
            }
        }
        CommandOutput::success(out)
    }
}

/// `echo [-n] [-e] [args...]`
pub struct Echo;

#[async_trait]
impl Command for Echo {
    fn name(&self) -> &'static str {
        "echo"
    }

    fn usage(&self) -> &'static str {
        "echo [-n] [-e] [args...]"
    }

    async fn run(&self, _ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut newline = true;
        let mut escapes = false;
        let mut text = Vec::new();
        for arg in args {
            match arg.as_str() {
                "-n" => newline = false,
                "-e" => escapes = true,
                other => text.push(other.to_owned()),
            }
        }
        let joined = text.join(" ");
        let rendered = if escapes { unescape(&joined) } else { joined };
        let mut out = rendered.into_bytes();
        if newline {
            out.push(b'\n');
        }
        CommandOutput::success(out)
    }
}

/// `printf FORMAT [args...]`（支持 `%s` `%d` `%i` `%x` `%%` 与转义）。
pub struct Printf;

#[async_trait]
impl Command for Printf {
    fn name(&self) -> &'static str {
        "printf"
    }

    fn usage(&self) -> &'static str {
        "printf FORMAT [args...]"
    }

    async fn run(&self, _ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let Some(format) = args.first() else {
            return CommandOutput::usage("printf", "missing format operand");
        };
        let format = unescape(format).replace("\\n", "\n");
        let values = &args[1..];
        let mut cursor = 0usize;
        let mut out = String::new();
        let mut chars = format.chars().peekable();
        while let Some(character) = chars.next() {
            if character != '%' {
                out.push(character);
                continue;
            }
            let Some(spec) = chars.next() else {
                out.push('%');
                break;
            };
            match spec {
                '%' => out.push('%'),
                's' | 'd' | 'i' | 'x' => {
                    let value = values.get(cursor).map_or("", String::as_str);
                    cursor += 1;
                    match spec {
                        's' => out.push_str(value),
                        'x' => match parse_uint(value) {
                            Some(number) => out.push_str(&format!("{number:x}")),
                            None => out.push('0'),
                        },
                        _ => match parse_int(value) {
                            Some(number) => out.push_str(&number.to_string()),
                            None => out.push('0'),
                        },
                    }
                }
                other => {
                    out.push('%');
                    out.push(other);
                }
            }
        }
        CommandOutput::success(out)
    }
}

/// `tee [-a] [file...]`
pub struct Tee;

#[async_trait]
impl Command for Tee {
    fn name(&self) -> &'static str {
        "tee"
    }

    fn usage(&self) -> &'static str {
        "tee [-a] [file...]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let append = args.iter().any(|arg| arg == "-a");
        let files: Vec<&str> = args
            .iter()
            .filter(|arg| *arg != "-a")
            .map(String::as_str)
            .collect();
        let mut code = 0;
        let mut stderr = Vec::new();
        for file in files {
            let path = match ctx.resolve(file) {
                Ok(path) => path,
                Err(error) => {
                    return CommandOutput::failure(1, format!("tee: {file}: {error}\n"));
                }
            };
            let mut data = if append {
                ctx.workspace.read(&path).await.unwrap_or_default()
            } else {
                Vec::new()
            };
            data.extend_from_slice(&ctx.stdin);
            if let Err(error) = ctx.workspace.write(&path, &data).await {
                code = 1;
                stderr.extend_from_slice(
                    format!("tee: {file}: {}\n", crate::util::errno_text(&error)).as_bytes(),
                );
            }
        }
        CommandOutput {
            code,
            stdout: ctx.stdin.clone(),
            stderr,
        }
    }
}

/// `tr [-d] SET1 [SET2]`
pub struct Tr;

#[async_trait]
impl Command for Tr {
    fn name(&self) -> &'static str {
        "tr"
    }

    fn usage(&self) -> &'static str {
        "tr [-d] SET1 [SET2]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let delete = args.iter().any(|arg| arg == "-d");
        let sets: Vec<&String> = args.iter().filter(|arg| *arg != "-d").collect();
        let Some(set1) = sets.first() else {
            return CommandOutput::usage("tr", "missing operand");
        };
        let set1 = expand_set(set1);
        let out: Vec<u8> = if delete {
            ctx.stdin
                .iter()
                .copied()
                .filter(|byte| !set1.iter().any(|c| *c as u32 == u32::from(*byte)))
                .collect()
        } else {
            let Some(set2) = sets.get(1) else {
                return CommandOutput::usage("tr", "missing operand");
            };
            let set2 = expand_set(set2);
            let last = set2.last().copied().unwrap_or(' ');
            ctx.stdin
                .iter()
                .map(
                    |byte| match set1.iter().position(|c| *c as u32 == u32::from(*byte)) {
                        Some(index) => set2.get(index).copied().unwrap_or(last),
                        None => char::from(*byte),
                    },
                )
                .map(|c| c as u32 as u8)
                .collect()
        };
        CommandOutput::success(out)
    }
}

/// `cut -d DELIM -f LIST [file...]`
pub struct Cut;

#[async_trait]
impl Command for Cut {
    fn name(&self) -> &'static str {
        "cut"
    }

    fn usage(&self) -> &'static str {
        "cut -d DELIM -f LIST [file...]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut delimiter: Option<char> = None;
        let mut fields: Option<Vec<(usize, usize)>> = None;
        let mut files = Vec::new();
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "-d" => {
                    index += 1;
                    match args.get(index) {
                        Some(value) => {
                            delimiter = unescape(value).chars().next();
                        }
                        None => {
                            return CommandOutput::usage(
                                "cut",
                                "option requires an argument -- 'd'",
                            );
                        }
                    }
                }
                "-f" => {
                    index += 1;
                    match args.get(index) {
                        Some(value) => match parse_field_list(value) {
                            Some(parsed) => fields = Some(parsed),
                            None => return CommandOutput::usage("cut", "invalid field list"),
                        },
                        None => {
                            return CommandOutput::usage(
                                "cut",
                                "option requires an argument -- 'f'",
                            );
                        }
                    }
                }
                other => files.push(other.to_owned()),
            }
            index += 1;
        }
        let (Some(delimiter), Some(fields)) = (delimiter, fields) else {
            return CommandOutput::usage("cut", "both -d and -f are required");
        };
        let targets: Vec<Option<String>> = if files.is_empty() {
            vec![None]
        } else {
            files.into_iter().map(Some).collect()
        };
        let mut out = Vec::new();
        for target in targets {
            let data = match ctx.read_arg("cut", target.as_deref()).await {
                Ok(data) => data,
                Err(output) => return output,
            };
            for line in split_lines(&data) {
                let text = String::from_utf8_lossy(line);
                let parts: Vec<&str> = text.split(delimiter).collect();
                let mut selected: Vec<&str> = Vec::new();
                for (start, end) in &fields {
                    for field in *start..=*end {
                        if field == 0 {
                            continue;
                        }
                        if let Some(value) = parts.get(field - 1) {
                            selected.push(value);
                        }
                    }
                }
                out.extend_from_slice(selected.join(&delimiter.to_string()).as_bytes());
                out.push(b'\n');
            }
        }
        CommandOutput::success(out)
    }
}

fn parse_field_list(value: &str) -> Option<Vec<(usize, usize)>> {
    let mut ranges = Vec::new();
    for part in value.split(',') {
        if let Some((start, end)) = part.split_once('-') {
            let start: usize = start.parse().ok()?;
            let end: usize = if end.is_empty() {
                start
            } else {
                end.parse().ok()?
            };
            ranges.push((start, end.max(start)));
        } else {
            let field: usize = part.parse().ok()?;
            ranges.push((field, field));
        }
    }
    (!ranges.is_empty()).then_some(ranges)
}

/// `sort [-r] [-n] [-u] [file...]`
pub struct Sort;

#[async_trait]
impl Command for Sort {
    fn name(&self) -> &'static str {
        "sort"
    }

    fn usage(&self) -> &'static str {
        "sort [-r] [-n] [-u] [file...]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut reverse = false;
        let mut numeric = false;
        let mut unique = false;
        let mut files = Vec::new();
        for arg in args {
            match arg.as_str() {
                "-r" => reverse = true,
                "-n" => numeric = true,
                "-u" => unique = true,
                other if other.starts_with('-') => {
                    return CommandOutput::usage("sort", format!("invalid option -- '{other}'"));
                }
                other => files.push(other.to_owned()),
            }
        }
        let mut data = Vec::new();
        for file in files {
            match ctx.read_arg("sort", Some(&file)).await {
                Ok(chunk) => data.extend_from_slice(&chunk),
                Err(output) => return output,
            }
        }
        if data.is_empty() {
            data = ctx.stdin.clone();
        }
        let mut lines: Vec<String> = split_lines(&data)
            .into_iter()
            .map(|line| String::from_utf8_lossy(line).into_owned())
            .collect();
        if numeric {
            lines.sort_by(|left, right| {
                let left = parse_int(left.trim()).unwrap_or(0);
                let right = parse_int(right.trim()).unwrap_or(0);
                left.cmp(&right)
            });
        } else {
            lines.sort();
        }
        if unique {
            lines.dedup();
        }
        if reverse {
            lines.reverse();
        }
        let mut out = String::new();
        for line in lines {
            out.push_str(&line);
            out.push('\n');
        }
        CommandOutput::success(out)
    }
}

/// `uniq [-c] [-d] [-u] [file]`
pub struct Uniq;

#[async_trait]
impl Command for Uniq {
    fn name(&self) -> &'static str {
        "uniq"
    }

    fn usage(&self) -> &'static str {
        "uniq [-c] [-d] [-u] [file]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut count = false;
        let mut only_duplicates = false;
        let mut only_unique = false;
        let mut files = Vec::new();
        for arg in args {
            match arg.as_str() {
                "-c" => count = true,
                "-d" => only_duplicates = true,
                "-u" => only_unique = true,
                other if other.starts_with('-') => {
                    return CommandOutput::usage("uniq", format!("invalid option -- '{other}'"));
                }
                other => files.push(other.to_owned()),
            }
        }
        let data = match files.first() {
            Some(file) => match ctx.read_arg("uniq", Some(file)).await {
                Ok(data) => data,
                Err(output) => return output,
            },
            None => ctx.stdin.clone(),
        };
        let lines: Vec<String> = split_lines(&data)
            .into_iter()
            .map(|line| String::from_utf8_lossy(line).into_owned())
            .collect();
        let mut out = String::new();
        let mut index = 0;
        while index < lines.len() {
            let mut repeat = 1;
            while index + repeat < lines.len() && lines[index + repeat] == lines[index] {
                repeat += 1;
            }
            let emit = if only_duplicates {
                repeat > 1
            } else if only_unique {
                repeat == 1
            } else {
                true
            };
            if emit {
                if count {
                    out.push_str(&format!("{repeat:>7} {}\n", lines[index]));
                } else {
                    out.push_str(&lines[index]);
                    out.push('\n');
                }
            }
            index += repeat;
        }
        CommandOutput::success(out)
    }
}

/// `seq [FIRST [INC]] LAST`
pub struct Seq;

#[async_trait]
impl Command for Seq {
    fn name(&self) -> &'static str {
        "seq"
    }

    fn usage(&self) -> &'static str {
        "seq [FIRST [INC]] LAST"
    }

    async fn run(&self, _ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut numbers = Vec::new();
        for arg in args {
            match parse_int(arg) {
                Some(value) => numbers.push(value),
                None => return CommandOutput::usage("seq", format!("invalid number: {arg}")),
            }
        }
        let (first, step, last) = match numbers.as_slice() {
            [last] => (1, 1, *last),
            [first, last] => (*first, 1, *last),
            [first, step, last] => (*first, *step, *last),
            _ => return CommandOutput::usage("seq", "missing operand"),
        };
        if step == 0 {
            return CommandOutput::usage("seq", "step must not be zero");
        }
        let mut out = String::new();
        let mut value = first;
        if step > 0 {
            while value <= last {
                out.push_str(&value.to_string());
                out.push('\n');
                value += step;
            }
        } else {
            while value >= last {
                out.push_str(&value.to_string());
                out.push('\n');
                value += step;
            }
        }
        CommandOutput::success(out)
    }
}
