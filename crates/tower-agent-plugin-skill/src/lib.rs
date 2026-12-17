//! 本地与 storage 的 skill / `AGENT.md` 管理插件。
//!
//! 支持：
//!
//! - 全局（user / `~/.config/tower-agent`）与工作区（`<workspace>/.tower-agent/config/skills`）
//!   两种作用域；
//! - `local`（工作区 VFS / 宿主配置目录）与 `storage`（SDK 命名空间存储）两种后端；
//! - skill 的读取、写入、编辑、删除与 `AGENT.md` 的读取、写入；
//! - skill 动态加载 / 卸载：已加载 skill 与 `AGENT.md` 会通过 agent 层注入 system prompt。
//!
//! skill 文件遵循 Agent Skills 的 `SKILL.md` 约定：目录 `<skills-root>/<name>/SKILL.md`，
//! 内容可带 YAML 风格 frontmatter（`name` / `description`）。storage 中使用命名空间
//! `skill.user` / `skill.project.<id>`（以及 `AGENT.md` 的 `skill.agent_md.*`）。

mod manager;
mod plugin;

pub use manager::{
    AGENT_MD_FILE_NAME, AGENT_MD_KEY, AGENT_MD_NAMESPACE, GLOBAL_SKILLS_DIR_NAME, SKILL_FILE_NAME,
    SKILL_NAMESPACE, SkillDocument, SkillError, SkillKey, SkillManager, SkillScope,
    SkillBackend, SkillSummary, agent_md_namespace, format_skill_content, parse_frontmatter,
    skill_namespace, validate_skill_name,
};
pub use plugin::{
    AGENT_MD_READ_TOOL, AGENT_MD_WRITE_TOOL, PLUGIN_NAME, SKILL_DELETE_TOOL, SKILL_EDIT_TOOL,
    SKILL_LIST_TOOL, SKILL_LOAD_TOOL, SKILL_READ_TOOL, SKILL_UNLOAD_TOOL, SKILL_WRITE_TOOL,
    SkillPlugin, TOOL_NAMES,
};
