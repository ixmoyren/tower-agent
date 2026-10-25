//! codemode 解释器选择的优先级规则。

use serde::{Deserialize, Serialize};

use super::ScriptLanguage;

/// 附加到已存储 codemode 脚本的元数据。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScriptMetadata {
    /// 脚本自身声明的语言。
    pub language: Option<ScriptLanguage>,
}

impl ScriptMetadata {
    /// 使用显式脚本语言构造元数据。
    #[must_use]
    pub const fn with_language(language: ScriptLanguage) -> Self {
        Self {
            language: Some(language),
        }
    }
}

/// 不考虑脚本声明时的进程级解释器选择。
///
/// 优先级依次为脚本元数据、CLI、配置、JavaScript 默认值。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EngineSelection {
    /// 显式命令行选择。
    pub cli: Option<ScriptLanguage>,
    /// 生效的用户或项目配置值。
    pub config: Option<ScriptLanguage>,
}

impl EngineSelection {
    /// 解析可选脚本使用的语言。
    #[must_use]
    pub fn resolve(self, script: Option<ScriptMetadata>) -> ScriptLanguage {
        script
            .and_then(|metadata| metadata.language)
            .or(self.cli)
            .or(self.config)
            .unwrap_or_default()
    }

    /// 在没有脚本参与时解析进程默认语言。
    #[must_use]
    pub fn process_default(self) -> ScriptLanguage {
        self.resolve(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precedence_is_script_cli_config_then_javascript() {
        let selection = EngineSelection {
            cli: Some(ScriptLanguage::Monty),
            config: Some(ScriptLanguage::JavaScript),
        };
        assert_eq!(
            selection.resolve(Some(ScriptMetadata::with_language(
                ScriptLanguage::JavaScript
            ))),
            ScriptLanguage::JavaScript
        );
        assert_eq!(selection.process_default(), ScriptLanguage::Monty);
        assert_eq!(
            EngineSelection {
                config: Some(ScriptLanguage::Monty),
                ..EngineSelection::default()
            }
            .process_default(),
            ScriptLanguage::Monty
        );
        assert_eq!(
            EngineSelection::default().process_default(),
            ScriptLanguage::JavaScript
        );
    }
}
