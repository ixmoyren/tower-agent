# VFS 命名空间语义：workspace / config / data / cache / temp

五个命名空间共享同一个 `Workspace`（挂载、路径检查、配额、审计、锁），
但生命周期和一致性语义不同。**不要把它们当成五个普通目录。**

| 维度 | workspace | config | data | cache | temp |
|---|---|---|---|---|
| 定位 | 项目文件 | 持久配置 | 持久数据文件 | 可重建缓存 | 临时草稿 |
| 持久化 | 是 | 是 | 是 | 是（但不保证保留） | 否 |
| 权威性 | 用户数据权威 | 权威配置 | 权威数据 | 非权威，miss 可接受 | 非权威 |
| 生命周期 | 工作区存在期 | 工作区存在期 | 工作区存在期 | 跨进程/跨会话，直到被淘汰 | owner 生命周期 |
| 归属 | scope | scope | scope | scope（共享） | owner 独占 |
| 默认访问 | 只读 | 读写 | 读写 | 读写 | 读写 |
| 自动清理 | 否 | 否 | 否 | 可随时 TTL/容量/手动淘汰 | owner 结束/Host 关闭时清理 |
| 关闭时删除 | 否 | 否 | 否 | 否 | 是 |
| 配额 | workspace quota | 独立 quota | 独立 quota | 独立 quota | 独立 quota |
| 失败语义 | 错误必须处理 | 错误必须处理 | 错误必须处理 | miss/损坏可回退重算 | 不存在是正常状态 |

## workspace

项目文件。默认只读；写入必须显式授权（`set_vfs_writable` / 可写 scope）。
持久、权威，不能被缓存逻辑淘汰。

## config

插件/会话的持久配置：

- 按 scope 隔离（`<scope>/.tower-agent/config`）；
- 持久、权威，不做 TTL 淘汰；
- 写入应是显式的、可审计的；
- 读取失败不能静默当成默认值（除非调用方明确允许）。

## data

持久数据文件目录：

- 插件/应用自己的数据库、索引、上传物、检查点、产物等；
- 持久、权威：**不能像 cache 一样丢失后静默重算**；
- 按 scope 隔离（`<scope>/.tower-agent/data`），不跨租户共享；
- 不做自动 TTL/容量淘汰；清理必须显式（或由应用自己的保留策略）；
- 应与 workspace 一起备份/迁移；cache/temp 不进入备份；
- 写入建议原子写；结构化文件自行处理版本/崩溃恢复；
- 与 config 的分界：config 是小型设置，data 是可能很大的数据文件。

## cache

**cache 不是 temp。** 它是按 key 寻址、可重建、可随时淘汰的持久缓存：

- key 寻址：`cache_put(key, bytes)` / `cache_get(key)` / `cache_remove(key)` / `cache_contains(key)`；
- cache miss 返回 `None`，调用方必须能重新计算；
- 条目可能因为 TTL、容量、手动清理而消失，**不能把它当唯一存储**；
- 按 scope 共享，不绑定某个 owner/session；
- 跨进程重启保留，但**不保证**下次还在；
- 写入使用原子写（临时文件 + rename，后端尽力保证），读者不应看到半截内容；
- 并发写同一 key 是 last-writer-wins；需要严格一致性时用版本化 key（如 `v2/<hash>`）；
- Host 关闭、插件卸载**不会**删除 cache；只有显式 `cache_remove`、`gc_cache` 或容量策略会淘汰；
- key 不能是绝对路径，不能包含越出 cache 根的 `..`。

### 推荐用法

```text
计算 key -> cache_get(key)
  hit  -> 直接用
  miss -> 重新计算 -> cache_put(key, value)
```

cache 条目损坏或格式不兼容时，应删除并当作 miss，而不是报致命错误。

## temp

临时草稿，语义是 **owner 独占、生命周期绑定、自动清理**：

- `temp_root(owner)` 在 temp 根下创建唯一子目录；
- 内容不保证跨重启存在，不能作为持久存储；
- owner 结束、插件卸载、Host 关闭时清理；
- TTL GC 只用于清理异常退出留下的陈旧目录，不是正常淘汰路径；
- 不同 owner 的 temp 目录互相隔离；
- 只读 workspace scope 下 temp 仍可写。

`TempRoot` 被 drop 后不应再使用其路径。

## 选择建议

- 用户要长期保留、需要审计：**workspace**；
- 插件/会话设置：**config**；
- 可重建、希望跨请求复用：**cache**；
- 一次请求内的中间文件：**temp**。

## 插件文件位置

- **动态插件**：`.tower-agent/data/plugins`，由 `ScopedWorkspace::plugin_dir()` 定位；`Host::install_from_vfs_plugins` 复制到宿主临时目录后 `dlopen`；
- **JIT 脚本**：`.tower-agent/config/scripts`，由 `ScopedWorkspace::script_dir()` 定位；CLI 使用 `VfsScriptStore` 把 `codemode.scripts.*` 读写为 VFS JSON 文件；
- 动态插件库是权威数据，不自动清理；JIT 脚本也不自动清理；
- 两者都在 scope 内，租户/项目隔离与配额沿用 VFS。
