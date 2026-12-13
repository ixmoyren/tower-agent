//! 内建命令集合与默认注册表。
//!
//! 新增一个命令 = 一个 `impl Command` + 这里加一行 `register` + `names()` 里加一个名字。

mod fs;
mod misc;
mod search;
mod text;

use crate::Registry;

/// 内建命令名（字典序）。
#[must_use]
pub fn names() -> &'static [&'static str] {
    &[
        "base64",
        "basename",
        "cat",
        "comm",
        "cp",
        "cut",
        "dirname",
        "du",
        "echo",
        "expand",
        "expr",
        "factor",
        "false",
        "find",
        "fold",
        "grep",
        "head",
        "ln",
        "ls",
        "mkdir",
        "mktemp",
        "mv",
        "nl",
        "paste",
        "printf",
        "pwd",
        "readlink",
        "realpath",
        "rm",
        "rmdir",
        "sed",
        "seq",
        "sha256sum",
        "shuf",
        "sort",
        "split",
        "stat",
        "tac",
        "tail",
        "tee",
        "test",
        "touch",
        "tr",
        "true",
        "unexpand",
        "uniq",
        "unlink",
        "wc",
    ]
}

/// 全部内建命令的注册表。
#[must_use]
pub fn registry() -> Registry {
    Registry::new()
        .register(text::Base64)
        .register(fs::Basename)
        .register(text::Cat)
        .register(text::Comm)
        .register(fs::Cp)
        .register(text::Cut)
        .register(fs::Dirname)
        .register(fs::Du)
        .register(text::Expand)
        .register(misc::Expr)
        .register(text::Factor)
        .register(text::Echo)
        .register(fs::False)
        .register(search::Find)
        .register(text::Fold)
        .register(search::Grep)
        .register(text::Head)
        .register(fs::Ln)
        .register(fs::Ls)
        .register(fs::Mkdir)
        .register(fs::Mktemp)
        .register(fs::Mv)
        .register(text::Nl)
        .register(text::Paste)
        .register(text::Printf)
        .register(fs::Pwd)
        .register(fs::Readlink)
        .register(fs::Realpath)
        .register(fs::Rm)
        .register(fs::Rmdir)
        .register(search::Sed)
        .register(text::Seq)
        .register(text::Sha256Sum)
        .register(text::Shuf)
        .register(text::Sort)
        .register(text::Split)
        .register(fs::Stat)
        .register(text::Tac)
        .register(text::Tail)
        .register(text::Tee)
        .register(fs::Test)
        .register(fs::Touch)
        .register(text::Tr)
        .register(text::Unexpand)
        .register(fs::True)
        .register(fs::Unlink)
        .register(text::Uniq)
        .register(text::Wc)
}
