# WASI VFS：wasmtime 沙箱的文件系统方案

状态：**原型已落地**（`tower-agent-sandbox::wasi`，含 coreutils wasip2 端到端验证）。
目标：**已完全移除 FUSE/WinFsp 视图**，像 eryx 一样，把 `wasi:filesystem` 直接实现在 `Workspace` 上，让 wasip2 解释器（bash/python/js）在 wasmtime 里通过标准 WASI 读写工作区。

## 1. 架构

```
┌──────────────────────────────┐
│ wasmtime guest（wasip2 组件） │  bash / python / js / coreutils
│   std::fs / os.open  →  wasi:filesystem
└──────────────┬───────────────┘
               │ WASI 调用（描述符 + preopen 能力）
┌──────────────▼───────────────┐
│ 本地 wasi:filesystem host   │  descriptor / preopens / 权限 / 错误码
└──────────────┬───────────────┘
               │ VfsStorage trait
┌──────────────▼───────────────┐
│ WorkspaceStorage              │  本仓库新增
│   path → VfsPath → Workspace  │  挂载表 / 只读 / 配额 / 审计 / 锁
└──────────────┬───────────────┘
               │ Backend
┌──────────────▼───────────────┐
│ StdFsBackend / OpenDalBackend │
└──────────────────────────────┘
```

没有宿主路径直通：guest 只能看到 preopen 出来的虚拟路径；`/etc/passwd` 这类宿主绝对路径不在任何 preopen 里，WASI 直接拒绝。

## 2. 为什么自己实现（移植 eryx-vfs 设计）

之前用 `eryx-vfs` crate 直接实现 `VfsStorage`；现在把它的 WASI host 实现移植进 `tower-agent-sandbox`，只依赖 `wasmtime` / `wasmtime-wasi` / `wasmtime-wasi-io`：

- `wasi:filesystem` 的 WIT（`wasi:filesystem/types@0.2.x` + `preopens`）放在 `crates/tower-agent-sandbox/wit`，由 `bindgen!` 生成绑定；
- descriptor、目录流、preopen 权限（`DirPerms`/`FilePerms`）、error-code 映射、stream 实现都从 eryx-vfs（MIT OR Apache-2.0）移植并适配到 `Workspace`；
- 我们只保留纯 VFS 路径，去掉了 eryx-vfs 的 hybrid real-dir、scrubbing、InMemoryStorage 等不需要的部分；
- 覆盖方式不变：先 `wasmtime_wasi::p2::add_to_linker_async`，再在 `allow_shadowing(true)` 下调用 `add_vfs_to_linker`，最后恢复 `allow_shadowing(false)`。clocks/random/stdio 等仍用 wasmtime-wasi，只有 filesystem 被替换。

## 3. 已实现（`tower-agent-sandbox::wasi`）

| 文件 | 内容 |
|---|---|
| `src/wasi/storage.rs` | 本地 `VfsStorage` trait + `DirEntry`/`Metadata` 类型；不含第三方存储实现 |
| `src/wasi/workspace_storage.rs` | `WorkspaceStorage: VfsStorage`：路径映射、读写/范围读/offset 写/截断、目录、重命名、错误码映射；`vfs_ctx()` 按挂载表生成 preopen（只读挂载用 `DirPerms::READ`/`FilePerms::READ`） |
| `src/wasi/{bindings,host,wasi_impl,streams,linker,perms,error}.rs` | 移植的 `wasi:filesystem` host 实现 |
| `src/wasi/runner.rs` | `VfsCommandSandbox`：编译 wasip2 `wasi:cli/command` 组件，linker 挂 VFS，运行 `_start`，捕获 stdio，内存上限 + epoch 超时 |
| `tests/wasi_storage.rs` | 适配器单测：读写、offset 写、截断、目录、配额、只读挂载、`set_times`（本地支持 / Memory 不支持） |
| `tests/wasi_coreutils.rs` | 端到端：`coreutils.wasm`（wasip2）通过 WASI VFS 对 `Workspace` 执行 `cat`/`ls`/`mkdir`/`cp`/`rm`；验证无法读取宿主 `/etc/passwd` |

验证：

```sh
cargo test -p tower-agent-sandbox --features wasi            # storage 6 项
cargo test -p tower-agent-sandbox --features wasi --test wasi_coreutils   # 2 项 wasip2 端到端
```

## 4. VFS 语义映射

| WASI 语义 | Workspace 实现 |
|---|---|
| preopen `/` | 工作区根；额外挂载额外 preopen（只读挂载降权） |
| `open_at` 路径 | `VfsPath::parse`（拒绝越根 `..`）→ `Workspace` 解析到挂载 |
| `read` / `read_at` | `Workspace::read` / `read_range` |
| `write` | `Workspace::write`（父目录必须存在，WASI 语义） |
| `write_at` | `Workspace::modify` 做读-改-写（带路径锁 + CAS）；文件不存在时创建并补零 |
| `set_size` | `Workspace::modify` resize |
| `mkdir` / `rmdir` | `Workspace::create_dir` / `remove`（非空目录报 `DirectoryNotEmpty`） |
| `rename` | `Workspace::rename`（跨挂载自动 copy+delete） |
| `stat` | `Workspace::stat`（mode 不暴露给 WASI，WASI metadata 没有 mode） |
| `set_times` | `Workspace::set_times`（`StdFsBackend` 支持；Memory/OpenDAL 返回 Unsupported） |
| `symlink`/`read_link`/`chmod` | `Workspace` 已有对应能力；本地 `VfsStorage` trait 暂时没有这三个方法，WASI guest 暂时看不到它们 |

注意：

- `Workspace` 的后端是整文件 API，`write_at` 是读-改-写；大文件随机写会放大 IO。后续可在 `Backend` 增加 `write_at` 优化。
- 只读挂载同时由 preopen 权限和 `Workspace` 的 `MountMode` 两层拦截。
- 配额（`WorkspaceQuota`）、审计（`audit_sink`）、跨进程 `flock` 仍然生效，因为最终都走 `Workspace`。

## 5. 解释器路线

| 解释器 | 组件形态 | 说明 |
|---|---|---|
| coreutils（已有） | `wasi:cli/command` | 已用 `coreutils.wasm` 验证；codemode 的 `exec` 已切到 `VfsCommandSandbox` |
| codemode JS（已有） | 自定义 WIT | JS guest 的 `std::fs` 经 `SandboxEngine` 的 `vfs` 选项走 VFS；`fs.*` 宿主侧仍读会话根，后续可切到 `Workspace` |
| bash | bashkit 已直接在进程内嵌入（`WorkspaceFs`）；wasip2 版本可作为后续替代 | guest 内 `std::fs` 走 WASI → VFS；外部命令不可用 |
| python | CPython 3.14 WASI（componentize-py / eryx 同类产物） | `wasi:cli/command` 入口，`python -c` / 脚本路径作为 args；stdlib 以只读 preopen 挂入 |
| js | QuickJS/Boa 编译到 `wasm32-wasip2` + command 包装 | 与 bash 类似；若引擎需要自定义 WIT 入口（而非 CLI），runner 需扩展为“自定义 world runner” |

`VfsCommandSandbox` 目前只支持 `wasi:cli/command`。自定义 world（如 eryx 的 `execute(code)`）需要再加一个泛型 runner（按 WIT 绑定实例化并调用指定 export）。

## 6. 资源与安全

- **内存**：`StoreLimits`（默认 256 MiB）；
- **CPU/时间**：epoch 中断 + `tokio::time::timeout`（默认 50ms 一个 tick）；
- **输出**：stdout/stderr 各 8 MiB 管道上限；
- **网络**：WASI sockets 默认没有授权（`WasiCtxBuilder` 不启用 network）；后续显式策略；
- **文件系统**：只有 preopen 的虚拟路径，无宿主目录；越界由 WASI 能力模型拒绝；
- **配额**：`WorkspaceQuota`（字节）；后续补文件数/名字长度；
- **审计**：所有写经过 `Workspace`，`audit_sink` 可用。

## 7. 迁移计划

1. ✅ `tower-agent-sandbox::wasi`：`WorkspaceStorage` + `VfsCommandSandbox` + coreutils 端到端。
2. ✅ 把 `tower-agent-plugin-rquickjs` 的 `exec` 从“宿主 preopen”切到 `VfsCommandSandbox`（`ExecService` 现在构造 `Workspace` + `Mount` 表，命令读写全部走 VFS）；同时 JS guest 自己的 `std::fs` 也通过 `SandboxOptions::vfs = Some(Workspace)` 走 VFS（`HostState` 实现 `VfsView`，`SandboxEngine::new_store_with_ctx` 注入）。rquickjs 全量测试通过，且宿主 preopen 已删除。
3. bash：新增 `tower-agent-shell-wasm` 组件（brush-core + `wasi:cli/command`），在服务器形态替换宿主机 brush；本地可信形态保留宿主 brush（需要 cargo/git 等真实工具链）。
4. python：接入 CPython WASI 组件（可选 feature），替换/补充 monty。
5. js：QuickJS/Boa 组件；与 codemode 的 JS 引擎二选一。
6. 服务器构建不再启用 `mount-unix`/`mount-windows`；`ExecutionRoot` 保留给本地可信执行。
7. 后续：快照（线性内存 + VFS）、实例池、fuel 计量、网络策略。

补充：`monty` 的脚本 OS 调用也已收口到 `Workspace`（`crates/tower-agent-plugin-monty/src/fs.rs` 改为 async，`/work` 映射工作区根，`set_root` 只是构造一个本地 `Workspace` 覆盖），不再直接访问宿主执行根。

## 8. 风险

- **WIT 版本耦合**：`wit/deps` 里的 `wasi:filesystem` 版本必须与 `wasmtime-wasi` 一致；升级 wasmtime 时要同步更新。
- **组件构建链**：bash/python/js 需要各自的 wasm 构建产物（wasm32-wasip2 + 组件化）；这会是后续主要工作量。
- **整文件写放大**：`StdFsBackend` 已有 `write_at`/`set_len` 直接实现；OpenDAL 后端仍走读-改-写。
- **外部命令缺失**：bash 在 wasm 里没有 fork/exec；编码 agent 依赖的 `cargo`/`git` 只能在容器路线或宿主路线提供。
- **WASI 能力面**：本地 `VfsStorage` 已覆盖 read/write/stat/list/rename/set_times/symlink/read_link；
  chmod 与 hard link 不可用（前者 WASI 无对应调用，后者 `Workspace` 无此概念）。

## 9. 结论

WASI VFS 让“工作区即沙箱边界”成立：guest 的每个文件操作都经过 `wasi:filesystem` → `Workspace`，不需要 FUSE、不需要 materialize、不需要宿主路径。FUSE/WinFsp 适配器已从 `tower-agent-sandbox` 删除。coreutils 的端到端验证说明这条路可行；接下来把 bash/python/js 组件接进来即可。
