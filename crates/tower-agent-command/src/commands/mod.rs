//! 内建命令集合与默认注册表。
//!
//! 新增一个命令 = 一个 `impl Command` + 这里加一行 `register` + `names()` 里加一个名字。

mod fs;
mod search;
mod text;

use crate::Registry;

/// 内建命令名（字典序）。
#[must_use]
pub fn names() -> &'static [&'static str] {
    &[
        "basename", "cat", "cp", "cut", "dirname", "du", "echo", "false", "find", "grep", "head",
        "ln", "ls", "mkdir", "mv", "printf", "pwd", "rm", "rmdir", "sed", "seq", "sort", "stat",
        "tail", "tee", "test", "touch", "tr", "true", "uniq", "wc",
    ]
}

/// 全部内建命令的注册表。
#[must_use]
pub fn registry() -> Registry {
    Registry::new()
        .register(fs::Basename)
        .register(text::Cat)
        .register(fs::Cp)
        .register(text::Cut)
        .register(fs::Dirname)
        .register(fs::Du)
        .register(text::Echo)
        .register(fs::False)
        .register(search::Find)
        .register(search::Grep)
        .register(text::Head)
        .register(fs::Ln)
        .register(fs::Ls)
        .register(fs::Mkdir)
        .register(fs::Mv)
        .register(text::Printf)
        .register(fs::Pwd)
        .register(fs::Rm)
        .register(fs::Rmdir)
        .register(search::Sed)
        .register(text::Seq)
        .register(text::Sort)
        .register(fs::Stat)
        .register(text::Tail)
        .register(text::Tee)
        .register(fs::Test)
        .register(fs::Touch)
        .register(text::Tr)
        .register(fs::True)
        .register(text::Uniq)
        .register(text::Wc)
}
