//! 可选的 Wasm 沙箱基础设施。
//!
//! 本模块提供用 Wasmtime 运行 Wasm 组件时与解释器无关的公共部分：
//!
//! - [`SandboxEngine`] 编译组件并配置 WASI、资源限制和 Wasmtime JIT 缓存；
//! - [`HostState`] 保存每个实例的 WASI 与内存限制状态；
//! - [`Sandbox`] 拥有 store 和调用方定义的组件实例；
//! - [`SandboxPool`] 惰性创建引擎并池化实例以便复用。
//!
//! codemode、monty 等具体解释器仍使用 `wasmtime` 的 `bindgen!` 为各自 WIT world
//! 生成绑定，只复用本模块提供的共享沙箱基础设施。
//!
//! 沙箱是编译期 SDK feature，不是插件能力。启用该 feature 不会保留插件名或
//! `sandbox.*` 能力。

mod engine;
mod host;
mod pool;
mod sandbox;

pub use engine::{
    DEFAULT_MAX_WASM_STACK, DEFAULT_MEMORY_LIMIT, SandboxEngine, SandboxError, SandboxOptions,
};
pub use host::HostState;
pub use pool::SandboxPool;
pub use sandbox::Sandbox;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn pool_is_lazy_and_reuses_instances() {
        let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&created);
        let pool: SandboxPool<usize, String> = SandboxPool::new(
            2,
            move || Ok(counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst)),
            |engine| Ok(format!("instance-of-{engine}")),
        );

        assert_eq!(pool.idle_count(), 0);
        assert_eq!(created.load(std::sync::atomic::Ordering::SeqCst), 0);

        pool.warmup(2).expect("warmup");
        assert_eq!(pool.idle_count(), 2);
        assert_eq!(created.load(std::sync::atomic::Ordering::SeqCst), 1);

        let first = pool.acquire().expect("acquire");
        assert_eq!(pool.idle_count(), 1);
        pool.release(first.clone());
        assert_eq!(pool.acquire().expect("acquire again"), first);

        pool.release("extra".into());
        pool.release("extra2".into());
        assert_eq!(pool.idle_count(), 2);
    }
}
