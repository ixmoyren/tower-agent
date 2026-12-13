//! 文本类命令：`cat` / `head` / `tail` / `wc` / `echo` / `printf` / `tee` / `tr` /
//! `cut` / `sort` / `uniq` / `seq`。

use async_trait::async_trait;

use crate::{
    registry::{Command, CommandContext, CommandOutput},
    util::{expand_set, parse_int, parse_uint, split_lines, unescape},
};

/// `-c N`（字节）解析，供 `head` / `tail` 使用。
fn parse_bytes(args: &[String]) -> Result<Option<(usize, Vec<String>)>, CommandOutput> {
    let mut bytes = None;
    let mut rest = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let value = if let Some(value) = arg.strip_prefix("-c") {
            if value.is_empty() {
                index += 1;
                match args.get(index) {
                    Some(value) => Some(value.as_str()),
                    None => return Err(CommandOutput::failure(2, "option requires an argument\n")),
                }
            } else {
                Some(value)
            }
        } else {
            None
        };
        match value {
            Some(value) => match parse_count_value(value) {
                Ok(count) => bytes = Some(count),
                Err(output) => return Err(output),
            },
            None => rest.push(arg.clone()),
        }
        index += 1;
    }
    Ok(bytes.map(|bytes| (bytes, rest)))
}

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

/// `-n -N`：除末尾 N 行以外的全部。
fn parse_skip_tail(value: &str) -> Option<usize> {
    value.strip_prefix('-').and_then(|rest| rest.parse().ok())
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

/// `-c` 与 `-n` 共存时的解析：返回 `(bytes, lines, files)`。
fn split_byte_and_line_args(
    args: &[String],
    command: &str,
    default_lines: usize,
) -> Result<(Option<usize>, usize, Vec<String>), CommandOutput> {
    let Some((bytes, rest)) = parse_bytes(args)? else {
        let (count, files) = parse_count(args, default_lines)?;
        return Ok((None, count, files));
    };
    let _ = command;
    let (count, files) = parse_count(&rest, default_lines)?;
    Ok((Some(bytes), count, files))
}

/// `head [-n N] [-c N] [file...]`
pub struct Head;

#[async_trait]
impl Command for Head {
    fn name(&self) -> &'static str {
        "head"
    }

    fn usage(&self) -> &'static str {
        "head [-n N | -n -N] [-c N] [file...]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        // `-n -N`：输出除末尾 N 行之外的全部。
        let mut skip_tail: Option<usize> = None;
        let mut rewritten = Vec::with_capacity(args.len());
        let mut index = 0;
        while index < args.len() {
            if args[index] == "-n" {
                index += 1;
                match args.get(index) {
                    Some(value) if parse_skip_tail(value).is_some() => {
                        skip_tail = parse_skip_tail(value);
                        index += 1;
                        continue;
                    }
                    Some(value) => {
                        rewritten.push("-n".to_owned());
                        rewritten.push(value.clone());
                        index += 1;
                        continue;
                    }
                    None => return CommandOutput::usage("head", "option requires an argument"),
                }
            }
            rewritten.push(args[index].clone());
            index += 1;
        }
        let (bytes, count, files) = match split_byte_and_line_args(&rewritten, "head", 10) {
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
            let data = match ctx.read_arg("head", file.as_deref()).await {
                Ok(data) => data,
                Err(output) => return output,
            };
            if let Some(bytes) = bytes {
                let end = bytes.min(data.len());
                out.extend_from_slice(&data[..end]);
                continue;
            }
            let lines = split_lines(&data);
            let keep = match skip_tail {
                Some(skip) => lines.len().saturating_sub(skip),
                None => count,
            };
            for line in lines.into_iter().take(keep) {
                out.extend_from_slice(line);
                out.push(b'\n');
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
        "tail [-n N] [-c N] [file...]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let (bytes, count, files) = match split_byte_and_line_args(args, "tail", 10) {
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
            let data = match ctx.read_arg("tail", file.as_deref()).await {
                Ok(data) => data,
                Err(output) => return output,
            };
            if let Some(bytes) = bytes {
                let start = data.len().saturating_sub(bytes);
                out.extend_from_slice(&data[start..]);
                continue;
            }
            let lines = split_lines(&data);
            let skip = lines.len().saturating_sub(count);
            for line in lines.into_iter().skip(skip) {
                out.extend_from_slice(line);
                out.push(b'\n');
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
        "wc [-l] [-w] [-c] [-m] [file...]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut show_lines = false;
        let mut show_words = false;
        let mut show_bytes = false;
        let mut show_chars = false;
        let mut files = Vec::new();
        for arg in args {
            match arg.as_str() {
                "-l" => show_lines = true,
                "-w" => show_words = true,
                "-c" => show_bytes = true,
                "-m" => show_chars = true,
                other if other.starts_with('-') => {
                    return CommandOutput::usage("wc", format!("invalid option -- '{other}'"));
                }
                other => files.push(other.to_owned()),
            }
        }
        if !show_lines && !show_words && !show_bytes && !show_chars {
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
            if show_chars {
                let chars = String::from_utf8_lossy(&data).chars().count();
                columns.push(format!("{chars:>7}"));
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
                stderr.extend_from_slice(format!("tee: {file}: {}\n", error.strerror()).as_bytes());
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
        "cut [-d DELIM] -f LIST | -c LIST [file...]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut delimiter: Option<char> = None;
        let mut fields: Option<Vec<(usize, usize)>> = None;
        let mut characters: Option<Vec<(usize, usize)>> = None;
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
                "-c" => {
                    index += 1;
                    match args.get(index) {
                        Some(value) => match parse_field_list(value) {
                            Some(parsed) => characters = Some(parsed),
                            None => return CommandOutput::usage("cut", "invalid character list"),
                        },
                        None => {
                            return CommandOutput::usage(
                                "cut",
                                "option requires an argument -- 'c'",
                            );
                        }
                    }
                }
                other => files.push(other.to_owned()),
            }
            index += 1;
        }
        if fields.is_none() && characters.is_none() {
            return CommandOutput::usage(
                "cut",
                "you must specify a list of bytes, characters, or fields",
            );
        }
        if characters.is_none() && delimiter.is_none() {
            return CommandOutput::usage("cut", "`-f` requires `-d`");
        }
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
                if let Some(characters) = &characters {
                    let chars: Vec<char> = text.chars().collect();
                    let mut selected = String::new();
                    for (start, end) in characters {
                        for column in *start..=*end {
                            if column == 0 {
                                continue;
                            }
                            if let Some(value) = chars.get(column - 1) {
                                selected.push(*value);
                            }
                        }
                    }
                    out.extend_from_slice(selected.as_bytes());
                    out.push(b'\n');
                    continue;
                }
                let Some(delimiter) = delimiter else {
                    continue;
                };
                let parts: Vec<&str> = text.split(delimiter).collect();
                let fields = fields.as_ref().expect("checked above");
                let mut selected: Vec<&str> = Vec::new();
                for (start, end) in fields {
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

/// `-k 2,3` / `-k 2` → 1-based 闭区间。
fn parse_key_spec(value: &str) -> Option<(usize, usize)> {
    match value.split_once(',') {
        Some((start, end)) => {
            let start: usize = start.parse().ok()?;
            let end: usize = end.parse().ok()?;
            (start >= 1 && end >= start).then_some((start, end))
        }
        None => {
            let start: usize = value.parse().ok()?;
            (start >= 1).then_some((start, start))
        }
    }
}

/// `1.5K` / `2Mi` → 字节数（`sort -h` 用）。
fn parse_human_size(value: &str) -> u64 {
    let digits: String = value
        .trim()
        .chars()
        .take_while(|ch| ch.is_ascii_digit() || *ch == '.')
        .collect();
    if digits.is_empty() {
        return 0;
    }
    let base: f64 = digits.parse().unwrap_or(0.0);
    let suffix = value.trim()[digits.len()..].trim();
    let mut multiplier = 1.0_f64;
    for ch in suffix.chars() {
        match ch.to_ascii_uppercase() {
            'K' => multiplier *= 1024.0,
            'M' => multiplier *= 1024.0 * 1024.0,
            'G' => multiplier *= 1024.0 * 1024.0 * 1024.0,
            'T' => multiplier *= 1024.0 * 1024.0 * 1024.0 * 1024.0,
            _ => {}
        }
    }
    (base * multiplier) as u64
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
        "sort [-r] [-n] [-u] [-f] [-h] [-t CHAR] [-k N[,M]] [file...]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut reverse = false;
        let mut numeric = false;
        let mut unique = false;
        let mut fold_case = false;
        let mut human = false;
        let mut delimiter: Option<char> = None;
        // 键区间是 1-based、闭区间；`None` 表示按整行。
        let mut key: Option<(usize, usize)> = None;
        let mut files = Vec::new();
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "-r" => reverse = true,
                "-n" => numeric = true,
                "-u" => unique = true,
                "-f" => fold_case = true,
                "-h" => human = true,
                "-t" => {
                    index += 1;
                    match args.get(index) {
                        Some(value) => delimiter = unescape(value).chars().next(),
                        None => return CommandOutput::usage("sort", "option requires an argument"),
                    }
                }
                "-k" => {
                    index += 1;
                    match args.get(index).and_then(|value| parse_key_spec(value)) {
                        Some(spec) => key = Some(spec),
                        None => return CommandOutput::usage("sort", "invalid `-k`"),
                    }
                }
                other if other.starts_with('-') => {
                    return CommandOutput::usage("sort", format!("invalid option -- '{other}'"));
                }
                other => files.push(other.to_owned()),
            }
            index += 1;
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
        let key_of = |line: &str| -> String {
            let Some((start, end)) = key else {
                return line.to_owned();
            };
            let fields: Vec<&str> = match delimiter {
                Some(delimiter) => line.split(delimiter).collect(),
                None => line.split_whitespace().collect(),
            };
            fields
                .iter()
                .enumerate()
                .filter(|(index, _)| *index + 1 >= start && *index < end)
                .map(|(_, value)| *value)
                .collect::<Vec<&str>>()
                .join(" ")
        };
        lines.sort_by(|left, right| {
            let (a, b) = (key_of(left), key_of(right));
            let ordering = if human {
                parse_human_size(&a).cmp(&parse_human_size(&b))
            } else if numeric {
                parse_int(a.trim())
                    .unwrap_or(0)
                    .cmp(&parse_int(b.trim()).unwrap_or(0))
            } else if fold_case {
                a.to_lowercase().cmp(&b.to_lowercase())
            } else {
                a.cmp(&b)
            };
            ordering
        });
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

/// `tac [file...]` —— 按行反转。
pub struct Tac;

#[async_trait]
impl Command for Tac {
    fn name(&self) -> &'static str {
        "tac"
    }

    fn usage(&self) -> &'static str {
        "tac [file...]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let files = if args.is_empty() {
            vec![None]
        } else {
            args.iter().map(|arg| Some(arg.as_str())).collect()
        };
        let mut out = Vec::new();
        for file in files {
            let data = match ctx.read_arg("tac", file).await {
                Ok(data) => data,
                Err(output) => return output,
            };
            for line in split_lines(&data).into_iter().rev() {
                out.extend_from_slice(line);
                out.push(b'\n');
            }
        }
        CommandOutput::success(out)
    }
}

/// `nl [-b a|t] [-w N] [-s SEP] [file]`
pub struct Nl;

#[async_trait]
impl Command for Nl {
    fn name(&self) -> &'static str {
        "nl"
    }

    fn usage(&self) -> &'static str {
        "nl [-b a|t] [-w N] [-s SEP] [file]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut number_empty = false;
        let mut width = 6usize;
        let mut separator = "\t".to_owned();
        let mut files = Vec::new();
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "-b" => {
                    index += 1;
                    match args.get(index).map(String::as_str) {
                        Some("a") => number_empty = true,
                        Some("t") => number_empty = false,
                        _ => return CommandOutput::usage("nl", "invalid `-b` style"),
                    }
                }
                "-w" => {
                    index += 1;
                    match args.get(index).and_then(|value| value.parse().ok()) {
                        Some(value) => width = value,
                        None => return CommandOutput::usage("nl", "invalid `-w`"),
                    }
                }
                "-s" => {
                    index += 1;
                    match args.get(index) {
                        Some(value) => separator = value.clone(),
                        None => return CommandOutput::usage("nl", "option requires an argument"),
                    }
                }
                other if other.starts_with('-') && other.len() > 1 => {
                    return CommandOutput::usage("nl", format!("invalid option -- '{other}'"));
                }
                other => files.push(other.to_owned()),
            }
            index += 1;
        }
        let target = files.first().map(String::as_str);
        let data = match ctx.read_arg("nl", target).await {
            Ok(data) => data,
            Err(output) => return output,
        };
        let mut out = Vec::new();
        let mut line_no = 0usize;
        for line in split_lines(&data) {
            if number_empty || !line.is_empty() {
                line_no += 1;
                out.extend_from_slice(format!("{line_no:>width$}{separator}").as_bytes());
            } else {
                out.extend_from_slice(" ".repeat(width + separator.len()).as_bytes());
            }
            out.extend_from_slice(line);
            out.push(b'\n');
        }
        CommandOutput::success(out)
    }
}

/// `fold [-w N] [file]`
pub struct Fold;

#[async_trait]
impl Command for Fold {
    fn name(&self) -> &'static str {
        "fold"
    }

    fn usage(&self) -> &'static str {
        "fold [-w N] [file]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut width = 80usize;
        let mut files = Vec::new();
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "-w" => {
                    index += 1;
                    match args.get(index).and_then(|value| value.parse().ok()) {
                        Some(value) if value > 0 => width = value,
                        _ => return CommandOutput::usage("fold", "invalid width"),
                    }
                }
                other if other.starts_with('-') && other.len() > 1 => {
                    return CommandOutput::usage("fold", format!("invalid option -- '{other}'"));
                }
                other => files.push(other.to_owned()),
            }
            index += 1;
        }
        let data = match ctx
            .read_arg("fold", files.first().map(String::as_str))
            .await
        {
            Ok(data) => data,
            Err(output) => return output,
        };
        let mut out = Vec::new();
        for line in split_lines(&data) {
            let chars: Vec<char> = String::from_utf8_lossy(line).chars().collect();
            if chars.is_empty() {
                out.push(b'\n');
                continue;
            }
            for chunk in chars.chunks(width) {
                let text: String = chunk.iter().collect();
                out.extend_from_slice(text.as_bytes());
                out.push(b'\n');
            }
        }
        CommandOutput::success(out)
    }
}

/// `expand [-t N] [file]`
pub struct Expand;

#[async_trait]
impl Command for Expand {
    fn name(&self) -> &'static str {
        "expand"
    }

    fn usage(&self) -> &'static str {
        "expand [-t N] [file]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let (tabs, files) = match parse_tab_stop(args, "expand") {
            Ok(parsed) => parsed,
            Err(output) => return output,
        };
        let data = match ctx
            .read_arg("expand", files.first().map(String::as_str))
            .await
        {
            Ok(data) => data,
            Err(output) => return output,
        };
        let mut out = String::new();
        let mut column = 0usize;
        for ch in String::from_utf8_lossy(&data).chars() {
            match ch {
                '\t' => {
                    let stop = next_tab_stop(column, tabs);
                    out.extend(std::iter::repeat_n(' ', stop - column));
                    column = stop;
                }
                '\n' => {
                    out.push('\n');
                    column = 0;
                }
                other => {
                    out.push(other);
                    column += 1;
                }
            }
        }
        CommandOutput::success(out)
    }
}

/// `unexpand [-t N] [file]` —— 只转换行首的连续空格（与 GNU 默认一致）。
pub struct Unexpand;

#[async_trait]
impl Command for Unexpand {
    fn name(&self) -> &'static str {
        "unexpand"
    }

    fn usage(&self) -> &'static str {
        "unexpand [-t N] [file]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let (tabs, files) = match parse_tab_stop(args, "unexpand") {
            Ok(parsed) => parsed,
            Err(output) => return output,
        };
        let data = match ctx
            .read_arg("unexpand", files.first().map(String::as_str))
            .await
        {
            Ok(data) => data,
            Err(output) => return output,
        };
        let mut out = String::new();
        for line in String::from_utf8_lossy(&data).split_inclusive('\n') {
            let (body, newline) = match line.strip_suffix('\n') {
                Some(body) => (body, true),
                None => (line, false),
            };
            let leading = body.len() - body.trim_start_matches(' ').len();
            let mut column = 0usize;
            let mut spaces = leading;
            while spaces > 0 {
                let stop = next_tab_stop(column, tabs);
                if stop - column <= spaces {
                    out.push('\t');
                    spaces -= stop - column;
                    column = stop;
                } else {
                    out.push(' ');
                    spaces -= 1;
                    column += 1;
                }
            }
            out.push_str(&body[leading..]);
            if newline {
                out.push('\n');
            }
        }
        CommandOutput::success(out)
    }
}

fn parse_tab_stop(args: &[String], command: &str) -> Result<(usize, Vec<String>), CommandOutput> {
    let mut tabs = 8usize;
    let mut files = Vec::new();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "-t" => {
                index += 1;
                match args.get(index).and_then(|value| value.parse().ok()) {
                    Some(value) if value > 0 => tabs = value,
                    _ => {
                        return Err(CommandOutput::usage(command, "invalid tab stop"));
                    }
                }
            }
            other if other.starts_with('-') && other.len() > 1 => {
                return Err(CommandOutput::usage(
                    command,
                    format!("invalid option -- '{other}'"),
                ));
            }
            other => files.push(other.to_owned()),
        }
        index += 1;
    }
    Ok((tabs, files))
}

fn next_tab_stop(column: usize, tabs: usize) -> usize {
    (column / tabs + 1) * tabs
}

/// `paste [-d LIST] [file...]`
pub struct Paste;

#[async_trait]
impl Command for Paste {
    fn name(&self) -> &'static str {
        "paste"
    }

    fn usage(&self) -> &'static str {
        "paste [-d CHAR] [file...]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut delimiter = '\t';
        let mut files = Vec::new();
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "-d" => {
                    index += 1;
                    match args.get(index) {
                        Some(value) => {
                            delimiter = unescape(value).chars().next().unwrap_or('\t');
                        }
                        None => {
                            return CommandOutput::usage("paste", "option requires an argument");
                        }
                    }
                }
                other if other.starts_with('-') && other.len() > 1 && other != "-" => {
                    return CommandOutput::usage("paste", format!("invalid option -- '{other}'"));
                }
                other => files.push(other.to_owned()),
            }
            index += 1;
        }
        if files.is_empty() {
            files.push("-".to_owned());
        }
        let mut columns: Vec<Vec<String>> = Vec::new();
        for file in &files {
            let data = match ctx
                .read_arg("paste", if file == "-" { None } else { Some(file) })
                .await
            {
                Ok(data) => data,
                Err(output) => return output,
            };
            columns.push(
                split_lines(&data)
                    .into_iter()
                    .map(|line| String::from_utf8_lossy(line).into_owned())
                    .collect(),
            );
        }
        let rows = columns.iter().map(Vec::len).max().unwrap_or(0);
        let mut out = String::new();
        for row in 0..rows {
            let cells: Vec<&str> = columns
                .iter()
                .map(|column| column.get(row).map_or("", String::as_str))
                .collect();
            out.push_str(&cells.join(&delimiter.to_string()));
            out.push('\n');
        }
        CommandOutput::success(out)
    }
}

/// `comm [-1] [-2] [-3] FILE1 FILE2`
pub struct Comm;

#[async_trait]
impl Command for Comm {
    fn name(&self) -> &'static str {
        "comm"
    }

    fn usage(&self) -> &'static str {
        "comm [-1] [-2] [-3] FILE1 FILE2"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut hide = [false; 3];
        let mut files = Vec::new();
        for arg in args {
            if let Some(flags) = arg.strip_prefix('-') {
                if !flags.is_empty() && flags.chars().all(|ch| matches!(ch, '1' | '2' | '3')) {
                    for ch in flags.chars() {
                        hide[usize::from(ch as u8 - b'1')] = true;
                    }
                    continue;
                }
                if !flags.is_empty() {
                    return CommandOutput::usage("comm", format!("invalid option -- '{arg}'"));
                }
            }
            files.push(arg.to_owned());
        }
        if files.len() != 2 {
            return CommandOutput::usage("comm", "expected two file operands");
        }
        let mut inputs = Vec::new();
        for file in &files {
            let data = match ctx.read_arg("comm", Some(file)).await {
                Ok(data) => data,
                Err(output) => return output,
            };
            inputs.push(
                split_lines(&data)
                    .into_iter()
                    .map(|line| String::from_utf8_lossy(line).into_owned())
                    .collect::<Vec<String>>(),
            );
        }
        let (left, right) = (&inputs[0], &inputs[1]);
        let (mut i, mut j) = (0usize, 0usize);
        let mut out = String::new();
        while i < left.len() || j < right.len() {
            let ordering = match (left.get(i), right.get(j)) {
                (Some(a), Some(b)) => a.cmp(b),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => break,
            };
            match ordering {
                std::cmp::Ordering::Less => {
                    if !hide[0] {
                        out.push_str(left[i].as_str());
                        out.push('\n');
                    }
                    i += 1;
                }
                std::cmp::Ordering::Greater => {
                    if !hide[1] {
                        if !hide[0] {
                            out.push('\t');
                        }
                        out.push_str(right[j].as_str());
                        out.push('\n');
                    }
                    j += 1;
                }
                std::cmp::Ordering::Equal => {
                    if !hide[2] {
                        if !hide[0] {
                            out.push('\t');
                        }
                        if !hide[1] {
                            out.push('\t');
                        }
                        out.push_str(left[i].as_str());
                        out.push('\n');
                    }
                    i += 1;
                    j += 1;
                }
            }
        }
        CommandOutput::success(out)
    }
}

/// `split [-l N | -b N] [file] [prefix]`
pub struct Split;

#[async_trait]
impl Command for Split {
    fn name(&self) -> &'static str {
        "split"
    }

    fn usage(&self) -> &'static str {
        "split [-l N | -b N] [file] [prefix]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut lines_per_file: Option<usize> = Some(1000);
        let mut bytes_per_file: Option<usize> = None;
        let mut operands = Vec::new();
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "-l" => {
                    index += 1;
                    match args.get(index).and_then(|value| value.parse().ok()) {
                        Some(value) if value > 0 => {
                            lines_per_file = Some(value);
                            bytes_per_file = None;
                        }
                        _ => return CommandOutput::usage("split", "invalid `-l`"),
                    }
                }
                "-b" => {
                    index += 1;
                    match args.get(index).map(|value| parse_uint(value)).flatten() {
                        Some(value) if value > 0 => {
                            bytes_per_file = Some(value as usize);
                            lines_per_file = None;
                        }
                        _ => return CommandOutput::usage("split", "invalid `-b`"),
                    }
                }
                other if other.starts_with('-') && other.len() > 1 => {
                    return CommandOutput::usage("split", format!("invalid option -- '{other}'"));
                }
                other => operands.push(other.to_owned()),
            }
            index += 1;
        }
        let data = match ctx
            .read_arg("split", operands.first().map(String::as_str))
            .await
        {
            Ok(data) => data,
            Err(output) => return output,
        };
        let prefix = operands.get(1).cloned().unwrap_or_else(|| "x".to_owned());
        let mut chunks: Vec<Vec<u8>> = match (bytes_per_file, lines_per_file) {
            (Some(size), _) => data.chunks(size).map(<[u8]>::to_vec).collect(),
            (None, Some(count)) => {
                let lines = split_lines(&data);
                let mut chunks = Vec::new();
                let mut start = 0usize;
                while start < lines.len() {
                    let end = (start + count).min(lines.len());
                    let mut chunk = Vec::new();
                    for line in &lines[start..end] {
                        chunk.extend_from_slice(line);
                        chunk.push(b'\n');
                    }
                    chunks.push(chunk);
                    start = end;
                }
                chunks
            }
            (None, None) => vec![data.clone()],
        };
        if chunks.is_empty() {
            // 空输入也要产出一个空分片，与 GNU split 一致。
            chunks.push(Vec::new());
        }
        let mut index = 0usize;
        for chunk in &chunks {
            let suffix = split_suffix(index);
            let target = match ctx.resolve(&format!("{prefix}{suffix}")) {
                Ok(path) => path,
                Err(error) => {
                    return CommandOutput::failure(1, format!("split: {prefix}: {error}\n"));
                }
            };
            if let Err(error) = ctx.workspace.write(&target, chunk).await {
                return CommandOutput::path_error("split", &target, &error);
            }
            index += 1;
        }
        CommandOutput::empty()
    }
}

fn split_suffix(mut index: usize) -> String {
    let mut suffix = String::with_capacity(2);
    for _ in 0..2 {
        suffix.push(char::from(b'a' + (index % 26) as u8));
        index /= 26;
    }
    suffix.chars().rev().collect()
}

/// `shuf [-n N] [file]`
pub struct Shuf;

#[async_trait]
impl Command for Shuf {
    fn name(&self) -> &'static str {
        "shuf"
    }

    fn usage(&self) -> &'static str {
        "shuf [-n N] [file]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut count: Option<usize> = None;
        let mut files = Vec::new();
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "-n" => {
                    index += 1;
                    match args.get(index).and_then(|value| value.parse().ok()) {
                        Some(value) => count = Some(value),
                        None => return CommandOutput::usage("shuf", "invalid `-n`"),
                    }
                }
                other if other.starts_with('-') && other.len() > 1 => {
                    return CommandOutput::usage("shuf", format!("invalid option -- '{other}'"));
                }
                other => files.push(other.to_owned()),
            }
            index += 1;
        }
        let data = match ctx
            .read_arg("shuf", files.first().map(String::as_str))
            .await
        {
            Ok(data) => data,
            Err(output) => return output,
        };
        let mut lines: Vec<String> = split_lines(&data)
            .into_iter()
            .map(|line| String::from_utf8_lossy(line).into_owned())
            .collect();
        // 无 rand 依赖：用时间做种子的 xorshift，够用且可复现性不重要。
        let mut state = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15)
            | 1;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for i in (1..lines.len()).rev() {
            let j = (next() % (i as u64 + 1)) as usize;
            lines.swap(i, j);
        }
        if let Some(count) = count {
            lines.truncate(count);
        }
        let mut out = String::new();
        for line in lines {
            out.push_str(&line);
            out.push('\n');
        }
        CommandOutput::success(out)
    }
}

/// `factor N...`
pub struct Factor;

#[async_trait]
impl Command for Factor {
    fn name(&self) -> &'static str {
        "factor"
    }

    fn usage(&self) -> &'static str {
        "factor N..."
    }

    async fn run(&self, _ctx: &CommandContext, args: &[String]) -> CommandOutput {
        if args.is_empty() {
            return CommandOutput::usage("factor", "missing operand");
        }
        let mut out = String::new();
        for arg in args {
            let Some(value) = parse_uint(arg) else {
                return CommandOutput::failure(
                    1,
                    format!("factor: '{arg}' is not a valid number\n"),
                );
            };
            out.push_str(&format!("{value}:"));
            let mut rest = value;
            let mut divisor = 2u64;
            while divisor.saturating_mul(divisor) <= rest {
                while rest % divisor == 0 {
                    out.push_str(&format!(" {divisor}"));
                    rest /= divisor;
                }
                divisor += if divisor == 2 { 1 } else { 2 };
            }
            if rest > 1 {
                out.push_str(&format!(" {rest}"));
            }
            out.push('\n');
        }
        CommandOutput::success(out)
    }
}

/// `base64 [-d] [-w N] [file]`
pub struct Base64;

#[async_trait]
impl Command for Base64 {
    fn name(&self) -> &'static str {
        "base64"
    }

    fn usage(&self) -> &'static str {
        "base64 [-d] [-w N] [file]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        use base64::Engine as _;

        let mut decode = false;
        let mut wrap = 76usize;
        let mut files = Vec::new();
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "-d" | "-D" => decode = true,
                "-w" => {
                    index += 1;
                    match args.get(index).and_then(|value| value.parse().ok()) {
                        Some(value) => wrap = value,
                        None => return CommandOutput::usage("base64", "invalid `-w`"),
                    }
                }
                other if other.starts_with('-') && other.len() > 1 => {
                    return CommandOutput::usage("base64", format!("invalid option -- '{other}'"));
                }
                other => files.push(other.to_owned()),
            }
            index += 1;
        }
        let data = match ctx
            .read_arg("base64", files.first().map(String::as_str))
            .await
        {
            Ok(data) => data,
            Err(output) => return output,
        };
        let engine = base64::engine::general_purpose::STANDARD;
        if decode {
            let text: String = String::from_utf8_lossy(&data)
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .collect();
            return match engine.decode(text.as_bytes()) {
                Ok(decoded) => CommandOutput::success(decoded),
                Err(error) => {
                    CommandOutput::failure(1, format!("base64: invalid input: {error}\n"))
                }
            };
        }
        let encoded = engine.encode(&data);
        let mut out = String::new();
        if wrap == 0 {
            out.push_str(&encoded);
            out.push('\n');
        } else {
            let chars: Vec<char> = encoded.chars().collect();
            for chunk in chars.chunks(wrap) {
                out.extend(chunk.iter());
                out.push('\n');
            }
        }
        CommandOutput::success(out)
    }
}

/// `sha256sum [file...]`
pub struct Sha256Sum;

#[async_trait]
impl Command for Sha256Sum {
    fn name(&self) -> &'static str {
        "sha256sum"
    }

    fn usage(&self) -> &'static str {
        "sha256sum [file...]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        use sha2::{Digest, Sha256};

        let files = if args.is_empty() {
            vec![None]
        } else {
            args.iter().map(|arg| Some(arg.as_str())).collect()
        };
        let mut out = String::new();
        for file in files {
            let data = match ctx.read_arg("sha256sum", file).await {
                Ok(data) => data,
                Err(output) => return output,
            };
            let digest = Sha256::digest(&data);
            let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
            match file {
                Some(name) => out.push_str(&format!("{hex}  {name}\n")),
                None => out.push_str(&format!("{hex}  -\n")),
            }
        }
        CommandOutput::success(out)
    }
}
