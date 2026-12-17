# VFS 并发读写方案（多会话 / subagent / 多进程）

状态：**L1 + L2 已实现**（进程内路径锁 + 本地跨进程 `flock`/弱 ETag）；L3（远端条件写）后端已具备能力。

## 1. 问题模型

会出现三类写者：

| 场景 | 写者 | 共享的东西 |
|---|---|---|
| 同一会话的工具 | read/write/edit/grep/find/ls | 一个 `Workspace` 克隆 |
| subagent / 多对话 | 多个 `Workspace` 实例（可能同一进程） | 同一宿主目录或同一远端 bucket |
| 外部进程 | 用户编辑器、真实工具链 | 同一批文件，但不经过 VFS API |

“并发读写问题”具体是：

1. **丢更新**：两个 `edit`（read-modify-write）交错，后写的覆盖先写的。
2. **读写撕裂**：读到别人写了一半的内容（非原子整文件写）。
3. **命名空间竞争**：rename / delete 与 write 交错，文件“凭空消失”或落到旧路径。
4. **跨进程/跨实例**：上述问题在多个 `tower-agent` 进程之间同样存在。

## 2. 分层方案

```
L1 进程内路径锁（已实现）
   └─ 同一宿主目录/同一 Workspace 的所有修改串行化
L2 本地跨进程锁（已实现，unix）
   └─ advisory flock + 弱 ETag 版本校验，约束其他 tower-agent 进程
L3 远端条件写（后端已具备）
   └─ ETag / if_match，由存储服务端做 compare-and-swap
```

### L1：进程内跨 Workspace 路径锁（已实现）

- 注册表在 [locks.rs](../crates/tower-agent-vfs/src/locks.rs)：`key = 后端作用域 + "\0" + 后端 key`，`Weak` 引用，表超过 4096 项时清理无持有者的条目。
- 后端作用域来自 `Backend::lock_scope()`：`StdFsBackend` 返回规范化的宿主根，因此**同一目录上的多个 `Workspace` 实例（两个会话、两个 subagent）共享同一把锁**；远端后端返回 `None`，退化为按 `WorkspaceId` 隔离（跨进程一致性交给 L3）。
- 加锁的操作：`write_with`、`modify`、`remove`、`create_dir`、`rename`（from/to 两把，按 key 排序获取）。读取（`read`/`list`/`stat`）不加锁。
- 嵌套调用使用 `*_inner` 变体（`write_inner`、`remove_inner`、`create_dir_inner`），避免同一把锁重入死锁；`rename` 的 copy+delete fallback 全部走 inner 版本。
- 等待超过 `LOCK_TIMEOUT`（30s）返回 `VfsError::LockTimeout`（工具错误码 `EBUSY`），避免一个挂起的修改拖死整个会话。
- `modify` 的写回使用 `atomic: true`：本地后端是 tmp+rename，读者只会看到旧内容或新内容，不会看到半截。

已覆盖的保证：

- 同一文件上的 `edit`/`write`/`remove`/`rename` 不会交错。
- 两个 `Workspace::local(同一目录)` 并发 `modify` 不丢更新（`tests/concurrency.rs` 验证 40 次并发追加全部生效）。
- 跨挂载 `rename` 的 copy+delete fallback 不会因子调用重复加锁而自锁。

仍未覆盖：

- `copy` 是整树操作，不持有目标锁；复制过程中目标被修改时结果可能混合（文档标注）。
- `read`/`list`/`stat` 不加锁，可能看到“删除进行到一半”的命名空间状态。
- 跨进程锁只约束协作进程；shell/编辑器不遵守 `flock`，只能靠弱 ETag 事后发现冲突（`modify` 重试，`write` 直接覆盖）。

### L2：本地跨进程（已实现，unix）

目标：同一宿主目录被多个 `tower-agent` 进程写入时，串行化读-改-写窗口，并检测非协作写者。

- **锁文件**：`$TMPDIR/tower-agent-locks-<uid>/<fnv64(scope + "\0" + key)>.lock`，`O_CREAT` 后 `flock(LOCK_EX)`；锁随 fd 关闭/进程退出释放。放在系统临时目录，不污染工作区。`Workspace::lock_paths` 在进程内互斥之后、按排序好的 key 逐个获取。
- **超时**：非阻塞 `flock` + 5ms 重试，超过 30s 返回 `VfsError::LockTimeout`。
- **退化**：临时目录不可写、文件系统不支持 `flock`（部分 NFS）时记录 `tracing::warn` 并返回 `Ok(None)`，不让所有写操作失败；此时只剩 L1。
- **弱 ETag**：`StdFsBackend::stat` 返回 `v1:<len>:<mtime_sec>.<mtime_nsec>:<inode>`，`write_if_match` 能力为 true。`Workspace::modify` 因此会带 ETag 写回；`write` 在写前重新 stat 比较，不一致返回 `ConditionNotMatch` 并重试。这样即使写者不遵守 `flock`（shell / 编辑器），`modify` 也能发现“读完之后文件被改过”。
- **原子替换**：带 `if_match` 或 `atomic` 的写在同目录写临时文件、`fsync`、`rename`，读者只会看到旧文件或新文件。
- **局限**：`flock` 是 advisory，非协作写者不会等待；ETag 检查与 rename 之间仍有极短 TOCTOU 窗口（协作进程由 flock 关闭）。Windows 上 `cross_process_lock` 目前返回 `None`（no-op）。

验证：`tests/backend.rs` 的 `cross_process_lock_blocks_a_second_holder`（同一路径第二个持有者超时）与 `native_backend_uses_a_weak_etag_for_conditional_writes`（外部写导致 `ConditionNotMatch`、新 ETag 重试成功）。

### L3：远端条件写（已具备）

- `OpenDalBackend` 把后端能力里的 `write_with_if_match` 透出为 `BackendCapabilities::write_if_match`。
- `Workspace::modify` 在能力为真时带 ETag 写回，`ConditionNotMatch` 时重试；S3/GCS 等由服务端保证跨进程 CAS。
- OpenDAL `services::Memory` 与原生 `std::fs` 没有 ETag，能力如实报告 false，`modify` 退化为 L1。

## 3. subagent / 多会话的接入建议

1. **共享同一 `Workspace`**：`Workspace` 是 cheap clone（`Arc<Inner>`），父 agent 与 subagent 共享克隆即可复用同一份挂载表、配额、审计与 L1 锁。
2. **独立 `Workspace` 也可以**：只要都指向同一宿主目录，`StdFsBackend::lock_scope()` 相同，L1 锁仍然共享；但配额与审计是各自独立的（`used_bytes`、`audit_sink` 在 `Inner` 里）。
3. **不要用工具层的队列当并发原语**：`FileMutationQueue` 只是每个 Host 一份的串行队列；真正的互斥在 `Workspace`。保留它只是为了兼容既有行为，后续可以删除。
4. **任务划分**：不同 subagent 负责不同文件/目录是最省锁的做法；同一文件的“多处编辑”应该由一个 agent 顺序执行，或用 `modify` 的闭包一次性完成。
5. **审计**：`VfsAuditEvent` 含 `operation` / `path` / `target` / `actor`；插件经 Host 调用时会带上插件名，宿主/内置工具为 `None`。多 agent 场景可在宿主侧给每个 agent 绑定独立的 `audit_sink`。
6. **配额**：多 subagent 共享一个 `Workspace` 时配额是全局的；需要 per-agent 配额时，用独立 `Workspace` 并接受 L1 只共享锁、不共享计数。

## 4. 死锁与超时规则

- 多路径操作按 key **排序后**加锁（`rename` 的 from/to）；
- 持锁期间只调用 `*_inner` 或后端方法，不再调用会加锁的公开方法；
- 所有加锁都有 30s 超时，返回 `LockTimeout`；
- 远端后端不在持锁期间做网络 CAS 重试——`modify` 的锁只覆盖本进程，跨进程冲突由 ETag 循环处理；
- 不允许在锁内 `await` 用户回调（`modify` 的闭包是同步 `Fn`）。

## 5. 读一致性

- `modify`/`write_with(atomic: true)`：读者看到旧文件或新文件，不会读到半截。
- 普通 `write`（`atomic: false`）：本地后端是截断+写入，读者可能看到部分内容；工具层写文件默认 `atomic: true`，建议所有调用方保持这个默认。
- `list`/`stat` 没有快照语义；跨多个目录的递归列可能混合两个时刻的状态。

## 6. 验证

```sh
cargo test -p tower-agent-vfs --test concurrency              # 40 路并发 modify / write vs modify / 跨挂载 rename
cargo test -p tower-agent-vfs --test backend                  # flock 冲突 + 弱 ETag 条件写
cargo test -p tower-agent-vfs --lib locks                     # 锁表共享与回收
cargo test -p tower-agent-vfs                                 # 全量
cargo test --workspace --no-fail-fast
```

## 7. 路线图

1. ~~L1 进程级路径锁~~（已完成）。
2. ~~L2：`flock` + 弱 ETag~~（unix 已完成；Windows 需要 `LockFileEx`，当前为 no-op）。
3. 子代理审计：per-agent `audit_sink`（`VfsAuditEvent.actor` 已在插件路径使用）。
4. 可选：`copy` 的快照式实现（先复制到临时目录再原子替换）。
5. 可选：把工具层 `FileMutationQueue` 收敛进 `Workspace`，去掉两套队列。
