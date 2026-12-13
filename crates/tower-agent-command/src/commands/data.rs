//! 数据处理命令：`od` / `join` / `tsort` / `numfmt` / `cksum` / 摘要（`md5sum` / `sha1sum` / `b2sum`）。

use async_trait::async_trait;

use crate::{
    registry::{Command, CommandContext, CommandOutput},
    util::{parse_uint, split_lines, unescape},
};

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

macro_rules! digest_sum {
    ($struct_name:ident, $name:literal, $krate:ident, $hasher:ty, $bits:literal) => {
        #[doc = concat!("`", $name, " [file...]`")]
        pub struct $struct_name;

        #[async_trait]
        impl Command for $struct_name {
            fn name(&self) -> &'static str {
                $name
            }

            fn usage(&self) -> &'static str {
                concat!($name, " [file...]")
            }

            async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
                use $krate::Digest as _;

                let files = if args.is_empty() {
                    vec![None]
                } else {
                    args.iter().map(|arg| Some(arg.as_str())).collect()
                };
                let mut out = String::new();
                for file in files {
                    let data = match ctx.read_arg($name, file).await {
                        Ok(data) => data,
                        Err(output) => return output,
                    };
                    let digest = <$hasher>::digest(&data);
                    let hex = hex_lower(&digest);
                    let _ = $bits;
                    match file {
                        Some(name) => out.push_str(&format!("{hex}  {name}\n")),
                        None => out.push_str(&format!("{hex}  -\n")),
                    }
                }
                CommandOutput::success(out)
            }
        }
    };
}

digest_sum!(Md5Sum, "md5sum", md5, md5::Md5, 128);
digest_sum!(Sha1Sum, "sha1sum", sha1, sha1::Sha1, 160);
digest_sum!(B2Sum, "b2sum", blake2, blake2::Blake2b512, 512);

/// `cksum [file...]` —— POSIX CRC-32（含长度尾部）+ 字节数 + 名字。
pub struct Cksum;

#[async_trait]
impl Command for Cksum {
    fn name(&self) -> &'static str {
        "cksum"
    }

    fn usage(&self) -> &'static str {
        "cksum [file...]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let files = if args.is_empty() {
            vec![None]
        } else {
            args.iter().map(|arg| Some(arg.as_str())).collect()
        };
        let mut out = String::new();
        for file in files {
            let data = match ctx.read_arg("cksum", file).await {
                Ok(data) => data,
                Err(output) => return output,
            };
            let crc = posix_crc32(&data);
            match file {
                Some(name) => out.push_str(&format!("{crc} {} {name}\n", data.len())),
                None => out.push_str(&format!("{crc} {}\n", data.len())),
            }
        }
        CommandOutput::success(out)
    }
}

/// POSIX `cksum` 的 CRC：多项式 0x04C11DB7，末尾把长度按字节折叠进去。
fn posix_crc32(data: &[u8]) -> u32 {
    let table = crc_table();
    let mut crc = 0u32;
    for byte in data {
        crc = (crc << 8) ^ table[(((crc >> 24) ^ u32::from(*byte)) & 0xFF) as usize];
    }
    let mut length = data.len() as u64;
    while length != 0 {
        crc = (crc << 8) ^ table[(((crc >> 24) ^ (length & 0xFF) as u32) & 0xFF) as usize];
        length >>= 8;
    }
    !crc
}

/// CRC 查找表（首次调用时生成，避免手抄 256 个常量）。
fn crc_table() -> &'static [u32; 256] {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = [0u32; 256];
        for (index, slot) in table.iter_mut().enumerate() {
            let mut crc = (index as u32) << 24;
            for _ in 0..8 {
                crc = if crc & 0x8000_0000 != 0 {
                    (crc << 1) ^ 0x04C1_1DB7
                } else {
                    crc << 1
                };
            }
            *slot = crc;
        }
        table
    })
}

/// `od [-A RADIX] [-t TYPE] [-N BYTES] [-j SKIP] [file...]`
pub struct Od;

#[async_trait]
impl Command for Od {
    fn name(&self) -> &'static str {
        "od"
    }

    fn usage(&self) -> &'static str {
        "od [-A o|d|x|n] [-t o1|o2|x1|x2|d1|d2|c] [-N BYTES] [-j SKIP] [file...]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut radix = 'o';
        let mut kind = "o2".to_owned();
        let mut limit: Option<usize> = None;
        let mut skip = 0usize;
        let mut files = Vec::new();
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "-A" => {
                    index += 1;
                    match args.get(index).and_then(|value| value.chars().next()) {
                        Some(value @ ('o' | 'd' | 'x' | 'n')) => radix = value,
                        _ => return CommandOutput::usage("od", "invalid `-A`"),
                    }
                }
                "-t" => {
                    index += 1;
                    match args.get(index) {
                        Some(value) => kind = value.clone(),
                        None => return CommandOutput::usage("od", "option requires an argument"),
                    }
                }
                "-c" => kind = "c".to_owned(),
                "-x" => kind = "x1".to_owned(),
                other if other.starts_with("-A") && other.len() > 2 => {
                    match other[2..].chars().next() {
                        Some(value @ ('o' | 'd' | 'x' | 'n')) => radix = value,
                        _ => return CommandOutput::usage("od", "invalid `-A`"),
                    }
                }
                other if other.starts_with("-t") && other.len() > 2 => {
                    kind = other[2..].to_owned();
                }
                other if other.starts_with("-N") && other.len() > 2 => {
                    match other[2..].parse::<usize>() {
                        Ok(value) => limit = Some(value),
                        Err(_) => return CommandOutput::usage("od", "invalid `-N`"),
                    }
                }
                other if other.starts_with("-j") && other.len() > 2 => {
                    match other[2..].parse::<usize>() {
                        Ok(value) => skip = value,
                        Err(_) => return CommandOutput::usage("od", "invalid `-j`"),
                    }
                }
                "-N" => {
                    index += 1;
                    match args.get(index).and_then(|value| value.parse().ok()) {
                        Some(value) => limit = Some(value),
                        None => return CommandOutput::usage("od", "invalid `-N`"),
                    }
                }
                "-j" => {
                    index += 1;
                    match args.get(index).and_then(|value| value.parse().ok()) {
                        Some(value) => skip = value,
                        None => return CommandOutput::usage("od", "invalid `-j`"),
                    }
                }
                other if other.starts_with('-') && other.len() > 1 => {
                    return CommandOutput::usage("od", format!("invalid option -- '{other}'"));
                }
                other => files.push(other.to_owned()),
            }
            index += 1;
        }
        let mut data = Vec::new();
        let targets: Vec<Option<String>> = if files.is_empty() {
            vec![None]
        } else {
            files.into_iter().map(Some).collect()
        };
        for target in targets {
            match ctx.read_arg("od", target.as_deref()).await {
                Ok(chunk) => data.extend_from_slice(&chunk),
                Err(output) => return output,
            }
        }
        let data = &data[skip.min(data.len())..];
        let data = match limit {
            Some(limit) => &data[..limit.min(data.len())],
            None => data,
        };
        let width = match kind.as_str() {
            "o1" | "x1" | "d1" | "c" => 1,
            "o2" | "x2" | "d2" => 2,
            other => {
                return CommandOutput::usage("od", format!("unsupported type `{other}`"));
            }
        };
        let per_line = 16 / width;
        let mut out = String::new();
        for (chunk_index, chunk) in data.chunks(16).enumerate() {
            if radix != 'n' {
                let offset = chunk_index * 16;
                match radix {
                    'd' => out.push_str(&format!("{offset:07}")),
                    'x' => out.push_str(&format!("{offset:07x}")),
                    _ => out.push_str(&format!("{offset:07o}")),
                }
            }
            for word in 0..per_line {
                let start = word * width;
                if start >= chunk.len() {
                    break;
                }
                out.push(' ');
                let slice = &chunk[start..(start + width).min(chunk.len())];
                match kind.as_str() {
                    "c" => {
                        let ch = slice[0];
                        match ch {
                            0 => out.push_str(" \\0"),
                            b'\n' => out.push_str(" \\n"),
                            b'\t' => out.push_str(" \\t"),
                            b'\r' => out.push_str(" \\r"),
                            b' '..=b'~' => out.push_str(&format!("  {}", ch as char)),
                            other => out.push_str(&format!("{other:03o}")),
                        }
                    }
                    "o1" => out.push_str(&format!("{:03o}", slice[0])),
                    "x1" => out.push_str(&format!("{:02x}", slice[0])),
                    "d1" => out.push_str(&format!("{}", slice[0] as i8)),
                    "o2" => out.push_str(&format!(
                        "{:06o}",
                        u16::from_le_bytes([slice[0], *slice.get(1).unwrap_or(&0)])
                    )),
                    "x2" => out.push_str(&format!(
                        "{:04x}",
                        u16::from_le_bytes([slice[0], *slice.get(1).unwrap_or(&0)])
                    )),
                    _ => out.push_str(&format!(
                        "{}",
                        u16::from_le_bytes([slice[0], *slice.get(1).unwrap_or(&0)])
                    )),
                }
            }
            out.push('\n');
        }
        if radix != 'n' {
            match radix {
                'd' => out.push_str(&format!("{:07}\n", data.len())),
                'x' => out.push_str(&format!("{:07x}\n", data.len())),
                _ => out.push_str(&format!("{:07o}\n", data.len())),
            }
        }
        CommandOutput::success(out)
    }
}

/// `join [-1 N] [-2 N] [-t CHAR] [-a 1|2] FILE1 FILE2`
pub struct Join;

#[async_trait]
impl Command for Join {
    fn name(&self) -> &'static str {
        "join"
    }

    fn usage(&self) -> &'static str {
        "join [-1 N] [-2 N] [-t CHAR] [-a 1|2] FILE1 FILE2"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut field1 = 1usize;
        let mut field2 = 1usize;
        let mut delimiter: Option<char> = None;
        let mut print_unpaired = [false, false];
        let mut files = Vec::new();
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "-1" | "-2" => {
                    let which = args[index].as_str();
                    index += 1;
                    match args.get(index).and_then(|value| value.parse().ok()) {
                        Some(value) if value >= 1 => {
                            if which == "-1" {
                                field1 = value;
                            } else {
                                field2 = value;
                            }
                        }
                        _ => return CommandOutput::usage("join", format!("invalid `{which}`")),
                    }
                }
                "-t" => {
                    index += 1;
                    match args.get(index) {
                        Some(value) => {
                            delimiter = unescape(value).chars().next();
                        }
                        None => return CommandOutput::usage("join", "option requires an argument"),
                    }
                }
                "-a" => {
                    index += 1;
                    match args.get(index).map(String::as_str) {
                        Some("1") => print_unpaired[0] = true,
                        Some("2") => print_unpaired[1] = true,
                        _ => return CommandOutput::usage("join", "invalid `-a`"),
                    }
                }
                other if other.starts_with('-') && other.len() > 1 => {
                    return CommandOutput::usage("join", format!("invalid option -- '{other}'"));
                }
                other => files.push(other.to_owned()),
            }
            index += 1;
        }
        if files.len() != 2 {
            return CommandOutput::usage("join", "expected two file operands");
        }
        let mut inputs = Vec::new();
        for file in &files {
            let data = match ctx.read_arg("join", Some(file)).await {
                Ok(data) => data,
                Err(output) => return output,
            };
            inputs.push(
                split_lines(&data)
                    .into_iter()
                    .map(|line| {
                        let text = String::from_utf8_lossy(line).into_owned();
                        match delimiter {
                            Some(delimiter) => text
                                .split(delimiter)
                                .map(str::to_owned)
                                .collect::<Vec<String>>(),
                            None => text
                                .split_whitespace()
                                .map(str::to_owned)
                                .collect::<Vec<String>>(),
                        }
                    })
                    .collect::<Vec<Vec<String>>>(),
            );
        }
        let (left, right) = (&inputs[0], &inputs[1]);
        let separator = delimiter.map_or_else(|| " ".to_owned(), |value| value.to_string());
        let mut out = String::new();
        let (mut i, mut j) = (0usize, 0usize);
        while i < left.len() || j < right.len() {
            let left_key = left.get(i).and_then(|fields| fields.get(field1 - 1));
            let right_key = right.get(j).and_then(|fields| fields.get(field2 - 1));
            match (left_key, right_key) {
                (Some(a), Some(b)) if a == b => {
                    let mut cells = vec![a.clone()];
                    cells.extend(
                        left[i]
                            .iter()
                            .enumerate()
                            .filter(|(index, _)| *index + 1 != field1)
                            .map(|(_, value)| value.clone()),
                    );
                    cells.extend(
                        right[j]
                            .iter()
                            .enumerate()
                            .filter(|(index, _)| *index + 1 != field2)
                            .map(|(_, value)| value.clone()),
                    );
                    out.push_str(&cells.join(&separator));
                    out.push('\n');
                    i += 1;
                    j += 1;
                }
                (Some(a), Some(b)) if a < b => {
                    if print_unpaired[0] {
                        out.push_str(&left[i].join(&separator));
                        out.push('\n');
                    }
                    i += 1;
                }
                (Some(_), Some(_)) => {
                    if print_unpaired[1] {
                        out.push_str(&right[j].join(&separator));
                        out.push('\n');
                    }
                    j += 1;
                }
                (Some(_), None) => {
                    if print_unpaired[0] {
                        out.push_str(&left[i].join(&separator));
                        out.push('\n');
                    }
                    i += 1;
                }
                (None, Some(_)) => {
                    if print_unpaired[1] {
                        out.push_str(&right[j].join(&separator));
                        out.push('\n');
                    }
                    j += 1;
                }
                (None, None) => break,
            }
        }
        CommandOutput::success(out)
    }
}

/// `tsort [file]` —— 按「成对出现」的依赖做拓扑排序。
pub struct Tsort;

#[async_trait]
impl Command for Tsort {
    fn name(&self) -> &'static str {
        "tsort"
    }

    fn usage(&self) -> &'static str {
        "tsort [file]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let data = match ctx
            .read_arg("tsort", args.first().map(String::as_str))
            .await
        {
            Ok(data) => data,
            Err(output) => return output,
        };
        let tokens: Vec<String> = String::from_utf8_lossy(&data)
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        if tokens.len() % 2 != 0 {
            return CommandOutput::failure(1, "tsort: input contains an odd number of tokens\n");
        }

        let mut nodes: Vec<String> = Vec::new();
        let mut edges: Vec<(usize, usize)> = Vec::new();
        let node_index = |nodes: &mut Vec<String>, name: &str| match nodes
            .iter()
            .position(|node| node == name)
        {
            Some(index) => index,
            None => {
                nodes.push(name.to_owned());
                nodes.len() - 1
            }
        };
        for pair in tokens.chunks(2) {
            let from = node_index(&mut nodes, &pair[0]);
            let to = node_index(&mut nodes, &pair[1]);
            edges.push((from, to));
        }

        let mut indegree = vec![0usize; nodes.len()];
        for (_, to) in &edges {
            indegree[*to] += 1;
        }
        let mut out = String::new();
        let mut emitted = vec![false; nodes.len()];
        for _ in 0..nodes.len() {
            let Some(next) =
                (0..nodes.len()).find(|index| !emitted[*index] && indegree[*index] == 0)
            else {
                return CommandOutput::failure(1, "tsort: input contains a loop\n");
            };
            emitted[next] = true;
            out.push_str(&nodes[next]);
            out.push('\n');
            for (from, to) in &edges {
                if *from == next {
                    indegree[*to] = indegree[*to].saturating_sub(1);
                }
            }
        }
        CommandOutput::success(out)
    }
}

/// `numfmt [--to=si|iec|iec-i] [--from=si|iec] [NUMBER...]`
pub struct Numfmt;

#[async_trait]
impl Command for Numfmt {
    fn name(&self) -> &'static str {
        "numfmt"
    }

    fn usage(&self) -> &'static str {
        "numfmt [--to=si|iec|iec-i] [--from=si|iec] [NUMBER...]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut to: Option<String> = None;
        let mut from: Option<String> = None;
        let mut inputs = Vec::new();
        for arg in args {
            if let Some(value) = arg.strip_prefix("--to=") {
                to = Some(value.to_owned());
                continue;
            }
            if let Some(value) = arg.strip_prefix("--from=") {
                from = Some(value.to_owned());
                continue;
            }
            if arg.starts_with("--") {
                return CommandOutput::usage("numfmt", format!("unsupported option `{arg}`"));
            }
            inputs.push(arg.clone());
        }
        let raw = if inputs.is_empty() {
            String::from_utf8_lossy(&ctx.stdin).into_owned()
        } else {
            inputs.join("\n")
        };
        let mut out = String::new();
        for token in raw.split_whitespace() {
            let value = match from.as_deref() {
                Some(mode) => match parse_scaled(token, mode) {
                    Some(value) => value,
                    None => {
                        return CommandOutput::failure(
                            1,
                            format!("numfmt: invalid number: '{token}'\n"),
                        );
                    }
                },
                None => match parse_uint(token) {
                    Some(value) => value,
                    None => {
                        return CommandOutput::failure(
                            2,
                            format!("numfmt: invalid number: '{token}'\n"),
                        );
                    }
                },
            };
            let rendered = match to.as_deref() {
                None => value.to_string(),
                Some(mode) => format_scaled(value, mode),
            };
            out.push_str(&rendered);
            out.push('\n');
        }
        CommandOutput::success(out)
    }
}

/// `1K` / `2Gi` → 字节数。`si` 用 1000，`iec` 用 1024。
fn parse_scaled(token: &str, mode: &str) -> Option<u64> {
    let digits: String = token.chars().take_while(|ch| ch.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let value: u64 = digits.parse().ok()?;
    let suffix = token[digits.len()..].trim();
    let base: u64 = if mode.starts_with("iec") { 1024 } else { 1000 };
    let mut power = 0u32;
    for ch in suffix.chars() {
        match ch.to_ascii_uppercase() {
            'K' => power = 1,
            'M' => power = 2,
            'G' => power = 3,
            'T' => power = 4,
            'P' => power = 5,
            'E' => power = 6,
            'I' => {}
            _ => return None,
        }
    }
    Some(value.saturating_mul(base.saturating_pow(power)))
}

fn format_scaled(value: u64, mode: &str) -> String {
    let iec = mode.starts_with("iec");
    let base = if iec { 1024.0_f64 } else { 1000.0_f64 };
    let mut scaled = value as f64;
    let mut unit = 0usize;
    let units = ["", "K", "M", "G", "T", "P", "E"];
    while scaled >= base && unit + 1 < units.len() {
        scaled /= base;
        unit += 1;
    }
    let mut text = if scaled.fract() == 0.0 {
        format!("{scaled:.0}")
    } else {
        format!("{scaled:.1}")
    };
    if unit == 0 {
        return text;
    }
    text.push_str(units[unit]);
    if mode == "iec-i" {
        text.push('i');
    }
    text
}
