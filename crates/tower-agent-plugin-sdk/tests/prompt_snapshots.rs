//! 根据能力集生成的 codemode 提示词快照，便于审阅变化。
#![cfg(feature = "codemode")]

use tower_agent_plugin_sdk::codemode::{
    Capability, PromptBuilder, PromptLimits, PromptMount, ScriptLanguage,
};

fn normalize(text: &str) -> String {
    text.replace("\r\n", "\n")
}

fn mounts() -> Vec<PromptMount> {
    vec![
        PromptMount::read_only("/work").with_description("workspace"),
        PromptMount::read_write("/output").with_description("session output"),
    ]
}

#[test]
fn javascript_full_prompt_matches_snapshot() {
    let document = PromptBuilder::new(
        ScriptLanguage::JavaScript,
        Capability::ALL,
        mounts(),
        PromptLimits::default(),
    )
    .build();
    assert_eq!(
        normalize(&document.render()),
        normalize(include_str!("snapshots/javascript-full.md"))
    );
}

#[test]
fn python_full_prompt_matches_snapshot() {
    let document = PromptBuilder::new(
        ScriptLanguage::Monty,
        Capability::ALL,
        mounts(),
        PromptLimits::default(),
    )
    .build();
    assert_eq!(
        normalize(&document.render()),
        normalize(include_str!("snapshots/python-full.md"))
    );
}

#[test]
fn exec_section_lists_the_host_commands() {
    let document = PromptBuilder::new(
        ScriptLanguage::JavaScript,
        [Capability::Exec, Capability::Fs],
        Vec::new(),
        PromptLimits::default(),
    )
    .with_commands(["cat", "grep", "sed"])
    .build();
    let instructions = document.instructions;
    assert!(instructions.contains("### exec"), "{instructions}");
    assert!(
        instructions.contains("可用命令（3）：`cat` `grep` `sed`"),
        "{instructions}"
    );
    // 没声明命令时不出现这一行（宿主没启用 `command` 能力）。
    let bare = PromptBuilder::new(
        ScriptLanguage::JavaScript,
        [Capability::Exec],
        Vec::new(),
        PromptLimits::default(),
    )
    .build();
    assert!(
        !bare.instructions.contains("可用命令"),
        "{}",
        bare.instructions
    );
}

#[test]
fn disabling_capabilities_removes_their_prompt_sections() {
    let document = PromptBuilder::new(
        ScriptLanguage::JavaScript,
        [Capability::Fs],
        mounts(),
        PromptLimits {
            timeout_ms: 5_000,
            memory_bytes: 64 * 1024 * 1024,
        },
    )
    .build();
    assert_eq!(
        normalize(&document.render()),
        normalize(include_str!("snapshots/javascript-fs-only.md"))
    );
    assert!(!document.instructions.contains("tool_call"));
    assert!(!document.instructions.contains("state_get"));
    assert!(!document.instructions.contains("ui_status"));
}

#[test]
fn engines_share_capability_model_and_differ_only_in_examples() {
    let python = PromptBuilder::new(
        ScriptLanguage::Monty,
        Capability::ALL,
        mounts(),
        PromptLimits::default(),
    )
    .build();
    let javascript = PromptBuilder::new(
        ScriptLanguage::JavaScript,
        Capability::ALL,
        mounts(),
        PromptLimits::default(),
    )
    .build();

    for capability in Capability::ALL {
        let heading = format!("### {capability}");
        assert!(python.instructions.contains(&heading));
        assert!(javascript.instructions.contains(&heading));
    }
    assert!(python.instructions.contains("```python"));
    assert!(javascript.instructions.contains("```js"));
}

#[test]
fn catalog_describes_each_language_with_the_host_commands() {
    use tower_agent_plugin_sdk::{
        codemode::{PromptMount, PromptOptions},
        jit::ScriptRuntimeCatalog,
    };

    let catalog = ScriptRuntimeCatalog::from_interpreters([
        tower_agent_plugin_sdk::codemode::InterpreterDescriptor::new(
            "rquickjs",
            "rquickjs",
            "javascript",
        ),
        tower_agent_plugin_sdk::codemode::InterpreterDescriptor::new("monty", "monty", "monty"),
    ]);
    let options = PromptOptions {
        mounts: vec![PromptMount::read_only("/work").with_description("workspace")],
        commands: vec!["cat".to_owned(), "grep".to_owned()],
        ..PromptOptions::default()
    };
    let prompt = catalog.describe_prompts(&options);

    // 解释器清单 + 每种语言各一份能力说明书。
    assert!(prompt.contains("可用脚本解释器"), "{prompt}");
    assert_eq!(
        prompt.matches("- 可用命令（2）：`cat` `grep`").count(),
        2,
        "两种语言各一份命令清单：{prompt}"
    );
    assert!(prompt.contains("### exec"), "{prompt}");
    assert!(prompt.contains("`/work`"), "{prompt}");
}
