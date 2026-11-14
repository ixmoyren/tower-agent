//! monty mods 的宿主能力接口。
//!
//! 脚本调用未定义的 `function(*args)` 时，monty 会挂起为 `TurnEvent::FunctionCall`；
//! 宿主把参数转成 JSON 交给 [`MontyHost::dispatch`]，再把结果送回沙箱。参数与返回值
//! 都是 JSON，因此一个接口就能承载「调工具 / 改 TUI / 读写状态」等所有能力。
//!
//! 共享 `exec` 协议：`exec(name: str, args: list[str], opts: object)` 返回
//! `{code: int, stdout: str, stderr: str}`。`opts` 支持 `stdin`（UTF-8 字符串）、
//! `timeout_ms`；stdout/stderr 也按 UTF-8 字符串返回（非法字节会被替换）。
//! `cwd` 字段预留给后续统一文件系统实现，当前会明确返回不支持。
//! Python 自带同名内建函数，因此引擎预载的 `exec` 包装会转发到内部 host call
//! `__codemode_exec`；脚本可见 API 仍是 `exec(...)`。

use futures_util::future::BoxFuture;
use serde_json::Value;
pub use tower_agent_plugin_host::HostCall;

/// mods 的宿主能力派发器。
///
/// 实现方负责解析函数名、检查权限并执行；返回 `Err` 会让沙箱侧抛出
/// `RuntimeError`（带上错误文本），从而把失败暴露给 LLM 生成的代码。
pub trait MontyHost: Send + Sync + 'static {
    /// 派发一次宿主调用。
    fn dispatch(&self, call: HostCall) -> BoxFuture<'static, Result<Value, String>>;

    /// 脚本开始执行（用于停机时等待在途脚本）。
    fn begin_script(&self) {}

    /// 脚本结束执行。
    fn end_script(&self) {}

    /// 服务一次沙箱 OS 调用（文件系统等）。`call_json` 是序列化的 `OsFunctionCall`，
    /// 返回值是 `wire` 模块定义的三种结果之一。默认不处理。
    fn handle_os_call(&self, call_json: String) -> BoxFuture<'static, String> {
        let _ = call_json;
        Box::pin(async { crate::wire::NOT_HANDLED.to_string() })
    }
}
