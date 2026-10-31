# 工作区虚拟文件系统（VFS）

状态：**Phase 1 已落地**（`crates/tower-agent-vfs`）。工具、wasmtime、CLI/axum 的接入按下面的阶段继续。

## 目标

工作区不是宿主路径，也不是 `cwd` 的别名，而是一个带命名空间、挂载和能力的虚拟文件系统：

- 工具只看到 `/src/main.rs` 这样的虚拟路径；
- CLI 的默认后端是 OpenDAL `services::Fs`，root = 启动目录；
- axum 可以按租户提供 `Memory` / `S3` / 其他 OpenDAL service；
- wasmtime / shell 这类只能吃宿主目录的执行器，通过 materializer 把 VFS 导出成临时目录。

## 分层

```text
tower-agent-vfs
├─ VfsPath                 虚拟绝对路径
├─ MountTable              / → (Operator, prefix, mode)
├─ Workspace               挂载 + 权限 + 能力 + 配额
└─ 工具层                  只依赖 Workspace

OpenDAL
├─ services::Fs            CLI 默认
├─ services::Memory        axum 临时 workspace / 测试
├─ services::S3/Gcs/...    按 feature 开启
└─ layers: retry/timeout/tracing/concurrency
```

**OpenDAL 是存储抽象**；`tower-agent-vfs` 是工作区语义层。不要另外定义一套 `VirtualFs` trait 去重复 OpenDAL 的操作。

## 已实现（Phase 1 + 工具/CLI 接线）

- `VfsPath`：`\` 规范化、`.` 折叠、拒绝越根 `..`、`/` 根。
- `MountMode` / `Mount` / `MountTable`：最长前缀匹配、每挂载 prefix、只读模式、重复挂载拒绝。
- `Workspace::local(cwd)`：OpenDAL `services::Fs`，root 为 cwd，`host_root()` 供物化 fast path。
- `Workspace::memory()`：OpenDAL `services::Memory`。
- `read` / `write` / `stat` / `list` / `create_dir` / `remove` / `rename` / `copy`。
- `WriteOptions { create_parent, overwrite, atomic }`；写前配额检查。
- `WorkspaceCapabilities`：从 `Operator::info().capability()` 读取 OpenDAL effective capability，再叠加挂载读写模式。
- 单元测试：路径规范化、挂载最长前缀、Memory 往返、Fs 后端、只读拒绝。
- **六个内置工具已切到 `Workspace`**：`read/write/edit/grep/find/ls` 的构造器接受 `Workspace`，保留 `create_*_tool(cwd)` 兼容包装。
- `HostPlugins::new(cwd)` 现在构造本地 `Workspace`，`HostPlugins::with_workspace` 供自定义工作区接入。
- **CLI 已接线**：`Session` 持有 `Workspace`；`--mount <dir>[:<guest>][:ro|rw]` 把额外宿主目录挂进工作区（缺省 guest 为 `/mnt/<name>`）；`Session::with_workspace_and_codemode` 是新的装配入口，`cwd` 只作为兼容/显示字段。
- `ConfigScope` 在本地 Fs 工作区继续用规范化 cwd（兼容既有记录），纯虚拟工作区用 `WorkspaceId`。

## 未实现（后续阶段）

1. **grep/find 的 VFS gitignore**：本地 Fs 仍走 `ignore` walker 保留 `.gitignore` 语义；纯 Memory/S3 分支走 `Workspace::list`，暂不解析 `.gitignore`。
2. **materializer**：VFS ⇄ 临时宿主目录，供 wasmtime / monty / shell 使用；CLI 的 `Fs` 根可走 `Direct` fast path。
3. **codemode / shell 的完整 VFS 化**：codemode 仍需要宿主目录；shell 仍是 brush + 宿主 cwd。
4. **axum 示例**：`Workspace::memory()` / S3 per-tenant、上传下载、配额、快照。
5. **能力降级**：`rename` fallback copy+delete、`read_range` fallback、`if_match` 乐观并发。
6. **安全**：Fs 后端的 symlink 逃逸检查；不可信租户建议 Memory/S3。

## 约束

- 对象存储没有真正的目录、硬链接、POSIX 权限；`create_dir` 可能 no-op，`rename` 可能非原子。
- OpenDAL 的 `Fs` 只约束路径在 root 下，符号链接仍可能指向 root 外；CLI 可信本地工作区可接受，多租户必须换后端或加 secure-fs。
- `write` 是整对象覆盖，不支持随机写；`edit` 用 read-modify-write。
- `Workspace` 是 cheap clone；挂载表用 `RwLock`，运行时可以追加授权挂载。
