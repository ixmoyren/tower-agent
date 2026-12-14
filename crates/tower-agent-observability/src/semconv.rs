//! Stable attribute and metric names used by tower-agent instrumentation.
//!
//! Keeping these in one crate prevents string drift between the runtime, providers,
//! VFS and plugin layers. Field names are intentionally static; high-cardinality
//! values (session ids, paths, tool call ids) belong in span attributes and never in
//! metric labels.

/// GenAI operation names.
pub mod gen_ai {
    /// Agent invocation operation.
    pub const OPERATION_INVOKE_AGENT: &str = "invoke_agent";
    /// Chat completion operation.
    pub const OPERATION_CHAT: &str = "chat";

    /// Requested model.
    pub const REQUEST_MODEL: &str = "gen_ai.request.model";
    /// Provider name.
    pub const PROVIDER_NAME: &str = "gen_ai.provider.name";
    /// Whether the response is streamed.
    pub const REQUEST_STREAM: &str = "gen_ai.request.stream";
    /// Maximum output tokens.
    pub const REQUEST_MAX_TOKENS: &str = "gen_ai.request.max_tokens";
    /// Sampling temperature.
    pub const REQUEST_TEMPERATURE: &str = "gen_ai.request.temperature";
    /// Finish reason(s).
    pub const RESPONSE_FINISH_REASONS: &str = "gen_ai.response.finish_reasons";
    /// Input token usage.
    pub const USAGE_INPUT_TOKENS: &str = "gen_ai.usage.input_tokens";
    /// Output token usage.
    pub const USAGE_OUTPUT_TOKENS: &str = "gen_ai.usage.output_tokens";
    /// Cache-read token usage.
    pub const USAGE_CACHE_READ_TOKENS: &str = "gen_ai.usage.cache_read.input_tokens";
    /// Cache-write token usage.
    pub const USAGE_CACHE_WRITE_TOKENS: &str = "gen_ai.usage.cache_write.input_tokens";
    /// Tool name.
    pub const TOOL_NAME: &str = "gen_ai.tool.name";
    /// Tool call id.
    pub const TOOL_CALL_ID: &str = "gen_ai.tool.call.id";
}

/// Agent-specific span attributes.
pub mod agent {
    /// Agent name.
    pub const NAME: &str = "agent.name";
    /// Session id.
    pub const SESSION_ID: &str = "agent.session_id";
    /// Number of input messages.
    pub const INPUT_MESSAGES: &str = "agent.input.messages";
    /// Number of enabled tools.
    pub const TOOLS_COUNT: &str = "agent.tools.count";
    /// Run mode (`prompt` / `continue`).
    pub const RUN_MODE: &str = "agent.run.mode";
    /// Turn index.
    pub const TURN_INDEX: &str = "agent.turn.index";
    /// Number of tool calls in a turn.
    pub const TOOL_CALLS_COUNT: &str = "agent.tool_calls.count";
    /// Stop reason.
    pub const STOP_REASON: &str = "agent.stop_reason";
    /// Whether the run was cancelled.
    pub const CANCELLED: &str = "agent.cancelled";
    /// Time to first token, milliseconds.
    pub const TTFT_MS: &str = "agent.llm.ttft_ms";
}

/// Tool execution attributes.
pub mod tool {
    /// Serialized argument size in bytes.
    pub const ARGS_BYTES: &str = "tool.args.bytes";
    /// Result content size in bytes.
    pub const RESULT_BYTES: &str = "tool.result.bytes";
    /// Number of content blocks in the result.
    pub const RESULT_BLOCKS: &str = "tool.result.blocks";
    /// Whether the result is an error.
    pub const IS_ERROR: &str = "tool.is_error";
    /// Execution mode (`parallel` / `sequential`).
    pub const EXECUTION_MODE: &str = "tool.execution.mode";
}

/// VFS attributes.
pub mod vfs {
    /// Operation name.
    pub const OP: &str = "vfs.op";
    /// Mount path.
    pub const MOUNT: &str = "vfs.mount";
    /// Path (only recorded when content capture is enabled).
    pub const PATH: &str = "vfs.path";
    /// Number of bytes.
    pub const BYTES: &str = "vfs.bytes";
}

/// Plugin attributes.
pub mod plugin {
    /// Plugin id.
    pub const ID: &str = "plugin.id";
    /// Plugin kind.
    pub const KIND: &str = "plugin.kind";
    /// Host call/function.
    pub const CALL: &str = "plugin.call";
}

/// Sandbox attributes.
pub mod sandbox {
    /// Runtime/interpreter name.
    pub const RUNTIME: &str = "sandbox.runtime";
    /// Script size in bytes.
    pub const SCRIPT_BYTES: &str = "sandbox.script.bytes";
    /// Exit code.
    pub const EXIT_CODE: &str = "sandbox.exit_code";
}

/// Metric event field prefixes/names (used with `tracing` metric events).
pub mod metrics {
    /// Number of agent runs.
    pub const RUNS: &str = "agent_runs";
    /// Agent run duration (seconds).
    pub const RUN_DURATION: &str = "agent_run_duration";
    /// Number of turns.
    pub const TURNS: &str = "agent_turns";
    /// Number of LLM requests.
    pub const LLM_REQUESTS: &str = "agent_llm_requests";
    /// LLM request duration (seconds).
    pub const LLM_DURATION: &str = "agent_llm_duration";
    /// Time to first token (seconds).
    pub const LLM_TTFT: &str = "agent_llm_ttft";
    /// Token usage.
    pub const TOKEN_USAGE: &str = "gen_ai_client_token_usage";
    /// Tool calls.
    pub const TOOL_CALLS: &str = "agent_tool_calls";
    /// Tool duration (seconds).
    pub const TOOL_DURATION: &str = "agent_tool_duration";
    /// In-flight requests.
    pub const POOL_INFLIGHT: &str = "agent_pool_inflight";
    /// Queued requests.
    pub const POOL_QUEUED: &str = "agent_pool_queued";
    /// VFS bytes.
    pub const VFS_BYTES: &str = "agent_vfs_bytes";
    /// Plugin calls.
    pub const PLUGIN_CALLS: &str = "agent_plugin_calls";
    /// Sandbox duration (seconds).
    pub const SANDBOX_DURATION: &str = "agent_sandbox_duration";
    /// Shutdown duration (seconds).
    pub const SHUTDOWN_DURATION: &str = "agent_shutdown_duration";
    /// Dropped telemetry records.
    pub const DROPPED: &str = "agent_telemetry_dropped";
}
