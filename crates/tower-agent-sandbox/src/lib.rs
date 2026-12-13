//! `tower-agent-sandbox` — 工作负载的 wasm 执行沙箱。
//!
//! 本 crate 只保留执行侧能力：
//!
//! - **WASI 文件系统**（`wasi`）：把 `tower_agent_vfs::Workspace` 实现成
//!   `wasi:filesystem`，并提供 `VfsCommandSandbox`；
//! - **工具宿主**（`tools`）：把 [`tower_agent_command`] 的命令注册表挂到沙箱宿主侧，
//!   供解释器插件的 WIT 宿主函数调用；
//! - **wasmtime 沙箱**（`wasmtime`）：引擎、宿主状态、实例池、资源限制。
//!
//! 工作区文件语义在 [`tower_agent_vfs`]，可审查工具在 [`tower_agent_command`]；
//! 沙箱依赖它们，而不是反过来。

pub mod tools;
#[cfg(feature = "wasmtime")]
pub mod wasm;
#[cfg(feature = "wasi")]
pub mod wasi;
