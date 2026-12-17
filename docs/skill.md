# Skill 与 AGENT.md（`tower-agent-plugin-skill`）

`tower-agent-plugin-skill` 是内置静态插件，提供本地 / storage 两种后端的 skill 与
`AGENT.md` 管理，以及运行时动态加载 / 卸载 skill 的能力。

## 1. 作用域与后端

| 维度 | 取值 | 说明 |
|---|---|---|
| 作用域 `scope` | `workspace`（默认） | 当前工作区 |
|  | `global` | 跨工作区（`ConfigScope::User`） |
| 后端 `backend` | `local`（默认） | 文件系统 / 工作区 VFS |
|  | `storage` | SDK 通用命名空间 storage |

对应存储位置：

| 内容 | 作用域 | 本地路径 | storage 命名空间 |
|---|---|---|---|
| skill | workspace | `<workspace>/.tower-agent/config/skills/<name>/SKILL.md` | `skill.project.<百分号编码的 project-id>`（key = skill 名） |
| skill | global | `~/.config/tower-agent/skills/<name>/SKILL.md` | `skill.user`（key = skill 名） |
| `AGENT.md` | workspace | `<workspace>/AGENT.md` | `skill.agent_md.project.<百分号编码的 project-id>`（key = `AGENT.md`） |
| `AGENT.md` | global | `~/.config/tower-agent/AGENT.md` | `skill.agent_md.user`（key = `AGENT.md`） |

- skill 文件遵循 Agent Skills 的 `SKILL.md` 约定，支持简单的 YAML 风格 frontmatter
  （`name` / `description`，其余字段保留原文）。
- 写入时如果 `content` 没有 frontmatter，会自动生成：
  ```markdown
  ---
  name: demo
  description: ...
  ---

  <body>
  ```
- 已存在 frontmatter 的内容保持原文，`description` 从 frontmatter 解析。
- skill 名称限制为 1–64 个字符 `[A-Za-z0-9._-]`，不能是 `.` / `..`、不能以 `.` 开头或结尾、
  不能包含路径分隔符。
- storage 的 skill 记录是 JSON（`name` / `description` / `content` / `updated_at`），
  每次写入 / 删除后执行 `flush`，保证紧随其后的列表读取可见。

## 2. 工具

插件注册 9 个工具；除 `skill_list` 默认不限制 scope/backend（`all`）外，其余工具默认 `scope=workspace`、`backend=local`：

| 工具 | 作用 |
|---|---|
| `skill_list` | 列出 skill（可按 scope/backend 过滤，默认全部；`loaded_only=true` 只看已加载）。返回名称、描述、来源和 loaded 状态 |
| `skill_read` | 读取 skill 完整 `SKILL.md` 内容 |
| `skill_write` | 创建 / 覆盖 skill；`content` 可为 Markdown body 或完整 `SKILL.md` |
| `skill_edit` | 精确文本替换修改 skill；默认要求 `old_text` 唯一匹配，`replace_all=true` 替换全部 |
| `skill_delete` | 删除 skill；如果已加载会同时卸载 |
| `skill_load` | 动态加载 skill 到当前 agent 上下文 |
| `skill_unload` | 卸载已加载 skill；可按 name / scope / backend 过滤，无过滤时卸载全部 |
| `agent_md_read` | 读取 `AGENT.md`（不存在时返回 `exists:false`） |
| `agent_md_write` | 写入 / 覆盖 `AGENT.md` |

工具参数示例：

```json
{ "name": "deploy", "description": "Deployment steps", "content": "# Steps\n...", "scope": "workspace", "backend": "local" }
```

```json
{ "name": "deploy", "old_text": "step 1", "new_text": "step 2" }
```

## 3. 动态加载与卸载

- `skill_load` 读取并缓存 skill 内容到运行时 loaded map；同一 `(scope, backend, name)` 再次加载会刷新缓存。
- 已加载 skill 与 `AGENT.md` 通过插件注册的 agent 中间件注入请求的
  `system_prompt_sections["skills"]`：
  - 包含当前可用的 `AGENT.md`（global/workspace，local 以及配置的 storage）；
  - 包含可用 skill 索引（名称 + 描述，带 `[loaded]` 标记）；
  - 包含已加载 skill 的完整内容。
- 该 section 会替换式更新到系统 prompt 的具名段，不会在 transcript 中追加重复 system 消息；
  `skill_unload` 后下一次请求会移除对应内容（section 变为 `None` 或只保留可用索引）。
- `skill_write` / `skill_edit` 更新已加载 skill 时同步刷新缓存；`skill_delete` 自动卸载。
- 加载状态是进程内运行期状态，不落盘；`skill_list` 与 `skill_load` 结果会展示当前状态。

## 4. 宿主集成

- `tower-agent` facade 的 `skill` feature（默认启用）暴露 `tower_agent::skill`。
- `HostPlugins` 默认注册 `SkillPlugin`（local 后端）；CLI 在创建会话时通过
  `HostPlugins::with_skill_storage(store.script_store())` 注入 storage 后端。
- `Host::apply_agent_layers(service)` 把插件登记的 agent 层应用到 `BoxAgentService`；
  CLI 的 `Session` 已在 `stack::assemble` 后应用。
- 其他宿主可以直接使用 `SkillManager`：

```rust
use tower_agent_plugin_skill::{SkillManager, SkillScope, SkillBackend};

let manager = SkillManager::new(workspace)
    .with_storage(storage); // Arc<dyn Storage>
manager.write("demo", "desc", "# body", SkillScope::Workspace, SkillBackend::Local).await?;
let context = manager.prompt_context().await?;
```

## 5. 测试

`crates/tower-agent-plugin-skill/tests/skills.rs` 覆盖：

- workspace/global local skill CRUD 与隔离；
- workspace/global storage skill 与 `AGENT.md`；
- 工具调用 `skill_write` / `skill_read` / `skill_list` / `skill_edit` / `skill_load` / `skill_unload` / `agent_md_write`；
- agent 层对 `system_prompt_sections` 的注入与卸载。
