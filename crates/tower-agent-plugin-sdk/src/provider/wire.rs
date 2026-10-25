//! 子进程与动态 Provider 共用的 JSONL 协议。
//!
//! 请求是一行 JSON；响应是一组 `SidecarEvent` JSON 行，由 [`SidecarAssembler`]
//! 组装成 Provider 事件流。

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};
use tower_agent_provider::{
    AssistantMessage, AssistantMessageEvent, ContentBlock, DoneReason, ErrorReason, Message, Model,
    StopReason, StreamRequest, TextContent, ThinkingContent,
};

const PROTOCOL_VERSION: u32 = 1;

/// 发送给 Sidecar 进程或动态插件的一次 Provider 请求。
#[derive(Debug, Serialize)]
pub struct SidecarRequest {
    protocol_version: u32,
    model: Model,
    messages: Vec<Message>,
    temperature: Option<f64>,
    max_tokens: Option<u32>,
    session_id: Option<String>,
    metadata: Option<serde_json::Value>,
}

impl SidecarRequest {
    /// 把 Provider 流请求转换为 JSONL 协议表示。
    #[must_use]
    pub fn from_request(request: &StreamRequest) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            model: request.model.clone(),
            messages: request.context.messages().to_vec(),
            temperature: request.options.base.temperature,
            max_tokens: request.options.base.max_tokens,
            session_id: request.options.base.session_id.clone(),
            metadata: request
                .options
                .base
                .metadata
                .clone()
                .map(serde_json::Value::Object),
        }
    }
}

/// 以一行 JSON 表示的 Provider 事件。
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SidecarEvent {
    /// Provider 流已开始。
    Start,
    /// 向响应追加文本。
    TextDelta {
        /// 要追加的文本片段。
        text: String,
    },
    /// 向响应追加推理文本。
    ThinkingDelta {
        /// 要追加的推理片段。
        text: String,
    },
    /// 完成响应。
    Done {
        /// 可选的完整 assistant 消息，用于替换已组装的消息。
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<Box<AssistantMessage>>,
        /// 组装消息的可选最终文本。
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    /// 使响应失败。
    Error {
        /// 面向用户的失败原因。
        message: String,
    },
}

impl SidecarEvent {
    /// 将该事件编码为以换行结束的一条 JSONL 记录。
    pub fn to_json_line(&self) -> Result<String, serde_json::Error> {
        let mut line = serde_json::to_string(self)?;
        line.push('\n');
        Ok(line)
    }
}

/// 将 Provider JSONL 事件转换为标准 assistant 事件流。
pub struct SidecarAssembler {
    partial: AssistantMessage,
    started: bool,
    terminal: bool,
    pending: VecDeque<AssistantMessageEvent>,
}

impl SidecarAssembler {
    /// 为请求的模型创建组装器。
    #[must_use]
    pub fn new(model: &Model) -> Self {
        Self {
            partial: empty_message(model),
            started: false,
            terminal: false,
            pending: VecDeque::new(),
        }
    }

    /// 是否已经产生或排队了终止事件。
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        self.terminal
    }

    /// 如果有就绪事件，取出下一个已组装事件。
    pub fn pop(&mut self) -> Option<AssistantMessageEvent> {
        self.pending.pop_front()
    }

    /// 应用一个协议事件，并排队对应的 assistant 事件。
    pub fn apply(&mut self, event: SidecarEvent) {
        match event {
            SidecarEvent::Start => self.ensure_started(),
            SidecarEvent::TextDelta { text } => {
                self.ensure_started();
                let index = self.ensure_text_block();
                if let Some(ContentBlock::Text(content)) = self.partial.content.get_mut(index) {
                    content.text.push_str(&text);
                }
                self.pending.push_back(AssistantMessageEvent::TextDelta {
                    content_index: index,
                    delta: text,
                    partial: self.partial.clone(),
                });
            }
            SidecarEvent::ThinkingDelta { text } => {
                self.ensure_started();
                let index = self.ensure_thinking_block();
                if let Some(ContentBlock::Thinking(content)) = self.partial.content.get_mut(index) {
                    content.thinking.push_str(&text);
                }
                self.pending
                    .push_back(AssistantMessageEvent::ThinkingDelta {
                        content_index: index,
                        delta: text,
                        partial: self.partial.clone(),
                    });
            }
            SidecarEvent::Done { message, text } => {
                self.ensure_started();
                if let Some(text) = text {
                    let index = self.ensure_text_block();
                    if let Some(ContentBlock::Text(content)) = self.partial.content.get_mut(index) {
                        content.text = text;
                    }
                }
                let message = message.map(|message| *message).unwrap_or_else(|| {
                    let mut message = self.partial.clone();
                    message.stop_reason = StopReason::Stop;
                    message
                });
                self.terminal = true;
                if message.stop_reason == StopReason::Error {
                    self.pending.push_back(AssistantMessageEvent::Error {
                        reason: ErrorReason::Error,
                        error: message,
                    });
                } else {
                    let reason = match message.stop_reason {
                        StopReason::Length => DoneReason::Length,
                        StopReason::ToolUse => DoneReason::ToolUse,
                        StopReason::Deferred => DoneReason::Deferred,
                        _ => DoneReason::Stop,
                    };
                    self.pending
                        .push_back(AssistantMessageEvent::Done { reason, message });
                }
            }
            SidecarEvent::Error { message } => self.fail(message),
        }
    }

    /// 使响应失败，并排队一个终止错误事件。
    pub fn fail(&mut self, message: String) {
        self.ensure_started();
        self.terminal = true;
        self.partial.stop_reason = StopReason::Error;
        self.partial.error_message = Some(message);
        self.pending.push_back(AssistantMessageEvent::Error {
            reason: ErrorReason::Error,
            error: self.partial.clone(),
        });
    }

    fn ensure_started(&mut self) {
        if !self.started {
            self.started = true;
            self.pending.push_back(AssistantMessageEvent::Start {
                partial: self.partial.clone(),
            });
        }
    }

    fn ensure_text_block(&mut self) -> usize {
        if let Some(index) = self
            .partial
            .content
            .iter()
            .position(|block| matches!(block, ContentBlock::Text(_)))
        {
            return index;
        }
        let index = self.partial.content.len();
        self.partial
            .content
            .push(ContentBlock::Text(TextContent::default()));
        self.pending.push_back(AssistantMessageEvent::TextStart {
            content_index: index,
            partial: self.partial.clone(),
        });
        index
    }

    fn ensure_thinking_block(&mut self) -> usize {
        if let Some(index) = self
            .partial
            .content
            .iter()
            .position(|block| matches!(block, ContentBlock::Thinking(_)))
        {
            return index;
        }
        let index = self.partial.content.len();
        self.partial
            .content
            .push(ContentBlock::Thinking(ThinkingContent::default()));
        self.pending
            .push_back(AssistantMessageEvent::ThinkingStart {
                content_index: index,
                partial: self.partial.clone(),
            });
        index
    }
}

fn empty_message(model: &Model) -> AssistantMessage {
    AssistantMessage {
        content: Vec::new(),
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        response_model: None,
        response_id: None,
        provider_thinking_level: None,
        thinking_level: None,
        usage: Default::default(),
        stop_reason: StopReason::Pending,
        deferred: None,
        error_message: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp: 0,
    }
}
