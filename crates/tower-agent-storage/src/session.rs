//! 会话元数据域：命名空间 `session`，key 为会话 id。
//!
//! 消息体在 [`super::history`] 里；删除会话时这里会一并删除历史。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Namespace, Storage, StorageFuture, decode, encode, history};

const SESSION_NAMESPACE: &str = "session";

fn session_namespace() -> Namespace {
    Namespace::trusted(SESSION_NAMESPACE)
}

/// 会话元数据（不含消息体；消息体在 [`super::HistoryStore`]）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    /// 会话 id。
    pub id: String,
    /// 人类可读标题（首条用户消息或模型生成）。
    pub title: Option<String>,
    /// 该会话使用的模型 id。
    pub model: Option<String>,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 最后更新时间（Unix 毫秒）。
    pub updated_at: i64,
    /// 应用自定义元数据。
    #[serde(default)]
    pub metadata: Value,
}

/// 会话存储：会话元数据的增删查。
///
/// 任何 [`Storage`] 自动实现它。
pub trait SessionStore: Storage {
    /// 新建 / 覆盖一个会话记录。
    fn upsert_session(&self, session: SessionRecord) -> StorageFuture<'_, ()> {
        let namespace = session_namespace();
        Box::pin(async move {
            let key = session.id.clone();
            let value = encode(&session)?;
            self.put(&namespace, &key, value).await
        })
    }

    /// 取一个会话记录。
    fn get_session(&self, id: &str) -> StorageFuture<'_, Option<SessionRecord>> {
        let namespace = session_namespace();
        let id = id.to_owned();
        Box::pin(async move {
            let Some(entry) = self.get(&namespace, &id).await? else {
                return Ok(None);
            };
            decode(entry.value).map(Some)
        })
    }

    /// 列出全部会话（按 `updated_at` 倒序）。
    fn list_sessions(&self) -> StorageFuture<'_, Vec<SessionRecord>> {
        let namespace = session_namespace();
        Box::pin(async move {
            let mut sessions = self
                .list(&namespace, None)
                .await?
                .into_iter()
                .map(|entry| decode(entry.value))
                .collect::<Result<Vec<SessionRecord>, _>>()?;
            sessions.sort_by(|left, right| {
                right
                    .updated_at
                    .cmp(&left.updated_at)
                    .then_with(|| right.id.cmp(&left.id))
            });
            Ok(sessions)
        })
    }

    /// 删除一个会话（连它的历史一起删）。
    fn delete_session(&self, id: &str) -> StorageFuture<'_, ()> {
        let namespace = session_namespace();
        let id = id.to_owned();
        Box::pin(async move {
            self.delete(&namespace, &id).await?;
            let history_namespace = history::history_namespace();
            self.delete(&history_namespace, &history::history_key(&id))
                .await
        })
    }
}

impl<T> SessionStore for T where T: Storage + ?Sized {}
