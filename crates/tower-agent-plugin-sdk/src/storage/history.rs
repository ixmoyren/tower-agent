//! 会话历史域：命名空间 `history`，每个会话一条有序消息数组。
//!
//! 通用后端不提供「追加行」语义，因此这里把整段 transcript 存成一个 JSON 数组；
//! 读取 / 替换 / 清空都是单条记录操作。追加是读-改-写，适合单写者的会话循环。

use tower_agent_core::AgentMessage;

use super::scope::encode_segment;
use super::{Namespace, Storage, StorageFuture, decode, encode};

const HISTORY_NAMESPACE: &str = "history";

pub(crate) fn history_namespace() -> Namespace {
    Namespace::trusted(HISTORY_NAMESPACE)
}

pub(crate) fn history_key(session_id: &str) -> String {
    encode_segment(session_id)
}

/// 原始对话历史：会话 transcript 的追加 / 读回 / 替换 / 清空。
///
/// 任何 [`Storage`] 自动实现它。
pub trait HistoryStore: Storage {
    /// 追加一条消息。
    fn append_message(&self, session_id: &str, message: AgentMessage) -> StorageFuture<'_, ()> {
        let namespace = history_namespace();
        let key = history_key(session_id);
        Box::pin(async move {
            // 追加是读-改-写：先等之前的写入落盘，否则连续两次 append 会读到同一份
            // 旧数组，后一次覆盖前一次。
            self.flush().await?;
            let mut messages = match self.get(&namespace, &key).await? {
                Some(entry) => decode::<Vec<AgentMessage>>(entry.value)?,
                None => Vec::new(),
            };
            messages.push(message);
            self.put(&namespace, &key, encode(&messages)?).await
        })
    }

    /// 读回某会话的完整 transcript（按写入顺序）。
    fn load_messages(&self, session_id: &str) -> StorageFuture<'_, Vec<AgentMessage>> {
        let namespace = history_namespace();
        let key = history_key(session_id);
        Box::pin(async move {
            let Some(entry) = self.get(&namespace, &key).await? else {
                return Ok(Vec::new());
            };
            decode(entry.value)
        })
    }

    /// 用给定 transcript 覆盖某会话的历史（compaction 用）。
    fn replace_messages(
        &self,
        session_id: &str,
        messages: Vec<AgentMessage>,
    ) -> StorageFuture<'_, ()> {
        let namespace = history_namespace();
        let key = history_key(session_id);
        Box::pin(async move {
            self.flush().await?;
            let value = encode(&messages)?;
            self.put(&namespace, &key, value).await
        })
    }

    /// 清空某会话的历史。
    fn clear_messages(&self, session_id: &str) -> StorageFuture<'_, ()> {
        let namespace = history_namespace();
        let key = history_key(session_id);
        Box::pin(async move {
            self.flush().await?;
            self.delete(&namespace, &key).await
        })
    }
}

impl<T> HistoryStore for T where T: Storage + ?Sized {}
