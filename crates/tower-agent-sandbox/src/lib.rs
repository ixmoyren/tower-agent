//! `tower-agent-sandbox` — 工作负载的 wasm 执行沙箱。
//!
//! 本 crate 只保留执行侧能力：
//!
//! - **WASI 文件系统**（`wasi`）：把 `tower_agent_vfs::Workspace` 实现成
//!   `wasi:filesystem`，并提供 `VfsCommandSandbox`；
//! - **wasmtime 沙箱**（`wasmtime`）：引擎、宿主状态、实例池、资源限制。
//!
//! 工作区文件语义在 [`tower_agent_vfs`]；沙箱依赖它，而不是反过来。

#[cfg(feature = "wasmtime")]
pub mod wasm;
#[cfg(feature = "wasi")]
pub mod wasi;
