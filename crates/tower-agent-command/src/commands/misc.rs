//! 杂项命令：`expr`。

use async_trait::async_trait;

use crate::{
    registry::{Command, CommandContext, CommandOutput},
    util::parse_int,
};

/// `expr ARG...` —— 支持整数算术、比较与字符串比较（不含正则 `:`）。
pub struct Expr;

#[async_trait]
impl Command for Expr {
    fn name(&self) -> &'static str {
        "expr"
    }

    fn usage(&self) -> &'static str {
        "expr ARG...   (integers: + - * / %  | &  comparisons: = != < <= > >=)"
    }

    async fn run(&self, _ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let tokens: Vec<&str> = args.iter().map(String::as_str).collect();
        if tokens.is_empty() {
            return CommandOutput::usage("expr", "missing operand");
        }
        let mut parser = Parser {
            tokens: &tokens,
            index: 0,
        };
        match parser.parse_or() {
            Ok(value) => {
                let text = value.render();
                // GNU expr：结果为 0 或空串时退出码是 1。
                let code = i32::from(value.is_false());
                CommandOutput {
                    code,
                    stdout: format!("{text}\n").into_bytes(),
                    stderr: Vec::new(),
                }
            }
            Err(message) => CommandOutput::failure(2, format!("expr: {message}\n")),
        }
    }
}

#[derive(Debug, Clone)]
enum Value {
    Int(i64),
    Str(String),
}

impl Value {
    fn render(&self) -> String {
        match self {
            Self::Int(value) => value.to_string(),
            Self::Str(value) => value.clone(),
        }
    }

    fn is_false(&self) -> bool {
        match self {
            Self::Int(value) => *value == 0,
            Self::Str(value) => value.is_empty(),
        }
    }

    fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(value) => Some(*value),
            Self::Str(value) => parse_int(value),
        }
    }
}

struct Parser<'a> {
    tokens: &'a [&'a str],
    index: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a str> {
        self.tokens.get(self.index).copied()
    }

    fn next(&mut self) -> Option<&'a str> {
        let token = self.tokens.get(self.index).copied();
        if token.is_some() {
            self.index += 1;
        }
        token
    }

    fn parse_or(&mut self) -> Result<Value, String> {
        let mut left = self.parse_and()?;
        while self.peek() == Some("|") {
            self.next();
            let right = self.parse_and()?;
            left = if !left.is_false() {
                left
            } else if !right.is_false() {
                right
            } else {
                Value::Int(0)
            };
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Value, String> {
        let mut left = self.parse_compare()?;
        while self.peek() == Some("&") {
            self.next();
            let right = self.parse_compare()?;
            left = if left.is_false() || right.is_false() {
                Value::Int(0)
            } else {
                left
            };
        }
        Ok(left)
    }

    fn parse_compare(&mut self) -> Result<Value, String> {
        let mut left = self.parse_sum()?;
        while let Some(operator) = self.peek() {
            if !matches!(operator, "=" | "==" | "!=" | "<" | "<=" | ">" | ">=") {
                break;
            }
            self.next();
            let right = self.parse_sum()?;
            let ordering = match (left.as_int(), right.as_int()) {
                (Some(a), Some(b)) => a.cmp(&b),
                _ => left.render().cmp(&right.render()),
            };
            let matched = match operator {
                "=" | "==" => ordering.is_eq(),
                "!=" => ordering.is_ne(),
                "<" => ordering.is_lt(),
                "<=" => ordering.is_le(),
                ">" => ordering.is_gt(),
                _ => ordering.is_ge(),
            };
            left = Value::Int(i64::from(matched));
        }
        Ok(left)
    }

    fn parse_sum(&mut self) -> Result<Value, String> {
        let mut left = self.parse_product()?;
        while let Some(operator) = self.peek() {
            if !matches!(operator, "+" | "-") {
                break;
            }
            self.next();
            let right = self.parse_product()?;
            let (a, b) = match (left.as_int(), right.as_int()) {
                (Some(a), Some(b)) => (a, b),
                _ => return Err("non-integer argument".to_owned()),
            };
            left = Value::Int(if operator == "+" { a + b } else { a - b });
        }
        Ok(left)
    }

    fn parse_product(&mut self) -> Result<Value, String> {
        let mut left = self.parse_primary()?;
        while let Some(operator) = self.peek() {
            if !matches!(operator, "*" | "/" | "%") {
                break;
            }
            self.next();
            let right = self.parse_primary()?;
            let (a, b) = match (left.as_int(), right.as_int()) {
                (Some(a), Some(b)) => (a, b),
                _ => return Err("non-integer argument".to_owned()),
            };
            left = match operator {
                "*" => Value::Int(a * b),
                "/" if b == 0 => return Err("division by zero".to_owned()),
                "%" if b == 0 => return Err("division by zero".to_owned()),
                "/" => Value::Int(a / b),
                _ => Value::Int(a % b),
            };
        }
        Ok(left)
    }

    fn parse_primary(&mut self) -> Result<Value, String> {
        match self.next() {
            Some("(") => {
                let value = self.parse_or()?;
                if self.next() != Some(")") {
                    return Err("missing `)`".to_owned());
                }
                Ok(value)
            }
            Some(token) => Ok(match parse_int(token) {
                Some(value) => Value::Int(value),
                None => Value::Str(token.to_owned()),
            }),
            None => Err("missing operand".to_owned()),
        }
    }
}

/// `date [-u] [-d @EPOCH] [+FORMAT]`（没有 tzdb，一律按 UTC 输出）。
pub struct Date;

#[async_trait]
impl Command for Date {
    fn name(&self) -> &'static str {
        "date"
    }

    fn usage(&self) -> &'static str {
        "date [-u] [-d @EPOCH] [+FORMAT]"
    }

    async fn run(&self, _ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let mut timestamp: Option<i64> = None;
        let mut format: Option<String> = None;
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "-u" | "--utc" => {}
                "-d" => {
                    index += 1;
                    match args.get(index) {
                        Some(value) => match value.strip_prefix('@') {
                            Some(raw) => match raw.parse::<i64>() {
                                Ok(seconds) => timestamp = Some(seconds),
                                Err(_) => {
                                    return CommandOutput::failure(
                                        1,
                                        format!("date: invalid date '{value}'\n"),
                                    );
                                }
                            },
                            None => {
                                return CommandOutput::failure(
                                    2,
                                    "date: only `-d @EPOCH` is supported (no tz/database)\n",
                                );
                            }
                        },
                        None => return CommandOutput::usage("date", "option requires an argument"),
                    }
                }
                other if other.starts_with('+') => {
                    format = Some(other[1..].to_owned());
                }
                other => {
                    return CommandOutput::usage("date", format!("invalid operand '{other}'"));
                }
            }
            index += 1;
        }
        let seconds = timestamp.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_secs() as i64)
                .unwrap_or(0)
        });
        let format = format.unwrap_or_else(|| "%a %b %e %H:%M:%S UTC %Y".to_owned());
        CommandOutput::success(format!("{}\n", render_timestamp(seconds, &format)))
    }
}

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const WEEKDAYS_LONG: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const MONTHS_LONG: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

fn render_timestamp(seconds: i64, format: &str) -> String {
    let days = seconds.div_euclid(86_400);
    let rem = seconds.rem_euclid(86_400);
    let (hour, minute, second) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (year, month, day) = civil_from_days(days);
    // 1970-01-01 是周四。
    let weekday = ((days + 4).rem_euclid(7)) as usize;
    // `%j` 是 1-based 的年内第几天。
    let day_of_year = (days - days_from_civil(year, 1, 1)).unsigned_abs() as usize + 1;

    let mut out = String::with_capacity(format.len() + 8);
    let mut chars = format.chars();
    while let Some(ch) = chars.next() {
        if ch != '%' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('Y') => out.push_str(&format!("{year:04}")),
            Some('y') => out.push_str(&format!("{:02}", year.rem_euclid(100))),
            Some('m') => out.push_str(&format!("{month:02}")),
            Some('d') => out.push_str(&format!("{day:02}")),
            Some('e') => out.push_str(&format!("{day:2}")),
            Some('H') => out.push_str(&format!("{hour:02}")),
            Some('M') => out.push_str(&format!("{minute:02}")),
            Some('S') => out.push_str(&format!("{second:02}")),
            Some('F') => out.push_str(&format!("{year:04}-{month:02}-{day:02}")),
            Some('T') => out.push_str(&format!("{hour:02}:{minute:02}:{second:02}")),
            Some('j') => out.push_str(&format!("{day_of_year:03}")),
            Some('s') => out.push_str(&seconds.to_string()),
            Some('a') => out.push_str(WEEKDAYS[weekday]),
            Some('A') => out.push_str(WEEKDAYS_LONG[weekday]),
            Some('b') => out.push_str(MONTHS[(month - 1) as usize]),
            Some('B') => out.push_str(MONTHS_LONG[(month - 1) as usize]),
            Some('Z') => out.push_str("UTC"),
            Some('%') => out.push('%'),
            Some(other) => {
                out.push('%');
                out.push(other);
            }
            None => out.push('%'),
        }
    }
    out
}

/// 1970-01-01 起的天数 → (year, month, day)（Howard Hinnant 的算法）。
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `yes [STRING...]` —— 反复输出直到命中输出上限。
pub struct Yes;

#[async_trait]
impl Command for Yes {
    fn name(&self) -> &'static str {
        "yes"
    }

    fn usage(&self) -> &'static str {
        "yes [STRING...]"
    }

    async fn run(&self, ctx: &CommandContext, args: &[String]) -> CommandOutput {
        let line = if args.is_empty() {
            "y".to_owned()
        } else {
            args.join(" ")
        };
        let mut out = Vec::with_capacity(ctx.max_output.min(4096));
        while out.len() + line.len() < ctx.max_output {
            out.extend_from_slice(line.as_bytes());
            out.push(b'\n');
        }
        CommandOutput::success(out)
    }
}
