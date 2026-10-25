//! 长期记忆域：命名空间 `memory`，key 为记忆 id。
//!
//! 召回走 [`Storage::search`]：后端可以提供全文索引（Turso 对 `memory` 命名空间
//! 维护中文分词 + FTS），没有索引的后端则回退到大小写不敏感的子串匹配。

use serde::{Deserialize, Serialize};

use super::{Namespace, Storage, StorageFuture, decode, encode};

/// 长期记忆的稳定性命名空间。
pub const MEMORY_NAMESPACE: &str = "memory";

/// 记忆命名空间。
#[must_use]
pub fn memory_namespace() -> Namespace {
    Namespace::trusted(MEMORY_NAMESPACE)
}

/// 一条长期记忆。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryRecord {
    /// 记忆 id。
    pub id: String,
    /// 记忆正文。
    pub content: String,
    /// 标签（便于过滤 / 召回）。
    #[serde(default)]
    pub tags: Vec<String>,
    /// 作用域（`global` / 项目路径 / 会话 id …）。
    pub scope: Option<String>,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
}

/// 记忆存储：跨会话的长期事实。
///
/// 任何 [`Storage`] 自动实现它。
pub trait MemoryStore: Storage {
    /// 写入 / 覆盖一条记忆。
    fn remember(&self, record: MemoryRecord) -> StorageFuture<'_, ()> {
        let namespace = memory_namespace();
        Box::pin(async move {
            let key = record.id.clone();
            let value = encode(&record)?;
            self.put(&namespace, &key, value).await
        })
    }

    /// 按关键词召回记忆，最多 `limit` 条。
    ///
    /// 具体匹配由后端决定：支持全文索引的后端做分词检索，其余后端回退到子串匹配。
    fn recall(&self, query: &str, limit: usize) -> StorageFuture<'_, Vec<MemoryRecord>> {
        let namespace = memory_namespace();
        let query = query.to_owned();
        Box::pin(async move {
            if limit == 0 {
                return Ok(Vec::new());
            }
            if query.trim().is_empty() {
                return self.list_memories(limit).await;
            }
            self.search(&namespace, &query, limit)
                .await?
                .into_iter()
                .map(|entry| decode(entry.value))
                .collect()
        })
    }

    /// 列出最近 `limit` 条记忆。
    fn list_memories(&self, limit: usize) -> StorageFuture<'_, Vec<MemoryRecord>> {
        let namespace = memory_namespace();
        Box::pin(async move {
            if limit == 0 {
                return Ok(Vec::new());
            }
            let mut records = self
                .list(&namespace, None)
                .await?
                .into_iter()
                .map(|entry| decode(entry.value))
                .collect::<Result<Vec<MemoryRecord>, _>>()?;
            sort_newest_first(&mut records);
            records.truncate(limit);
            Ok(records)
        })
    }

    /// 删除一条记忆。
    fn forget(&self, id: &str) -> StorageFuture<'_, ()> {
        let namespace = memory_namespace();
        let id = id.to_owned();
        Box::pin(async move { self.delete(&namespace, &id).await })
    }
}

impl<T> MemoryStore for T where T: Storage + ?Sized {}

fn sort_newest_first(records: &mut [MemoryRecord]) {
    records.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| right.id.cmp(&left.id))
    });
}
