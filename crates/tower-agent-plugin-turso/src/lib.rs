//! tower-agent 的**默认存储后端**：内嵌 [Turso]（Rust 重写的 SQLite 兼容引擎）。
//!
//! 实现 SDK 的通用 [`Storage`] 能力：一条 `(namespace, key) -> JSON value` 记录表，
//! 插件用各自声明的命名空间隔离数据。配置、凭据、会话、历史、记忆与 codemode
//! 脚本都由 SDK 在这些命名空间之上适配；除 `memory` 的中文 FTS 优化外，Turso 不感知业务域。
//!
//! # 中文全文检索
//!
//! `memory` 命名空间额外维护一份 FTS 索引：
//!
//! - 写入：原始 JSON 值写 `entry`，其中语义文本（记忆的 content / tags 等）
//!   原样写进 `entry_search.body`；
//! - 索引：`CREATE INDEX … USING fts (body) WITH (tokenizer = 'jieba')`，
//!   中文分词由 Turso 内建的 `jieba` 分词器完成（索引侧与查询侧同一套切分）；
//! - 查询：[`Storage::search`] 直接把查询串交给 `fts_match` / `fts_score`。
//!
//! 其他命名空间不建索引，`search` 回退到子串匹配，避免把凭据等敏感值放进 FTS。
//!
//! # 写入队列（生产者 / 消费者）
//!
//! 写路径不直接落到 Turso，而是走一条**异步队列**：
//!
//! ```text
//!   调用方（生产者） ──enqueue──▶ 无界队列 ──▶ 后台 writer（消费者） ──▶ Turso
//! ```
//!
//! - 写入方法（`put` / `delete` / 批量写）在调用方完成 **序列化**，把一条现成的
//!   SQL + 绑定参数推进队列后 **立即返回**——不等待、也不阻塞在 Turso 的磁盘 I/O 上；
//! - 一个后台任务独占**写连接**，把队列里的语句按序消费掉（单写者，天然有序）；
//! - 读走**另一条连接**，因此查询不会排在写连接的操作闸后面（见 [`Storage::flush`]）。
//!
//! 代价是写是「最终一致」的：`put().await` 返回时数据**可能还没落库**。
//! 需要读己之写、或需要在退出前确保落盘时，调用 [`Storage::flush`] 等一下
//! 队列排空即可。
//!
//! [Turso]: https://github.com/tursodatabase/turso

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use semver::Version;
use serde_json::Value as Json;
use tokio::sync::{mpsc, oneshot};
use tower_agent_plugin_sdk::storage::{
    MEMORY_NAMESPACE, Namespace, Storage, StorageEntry, StorageError, StorageFuture, StoragePlugin,
    StorageResult,
};
mod vfs;

use tower_agent_plugin_sdk::vfs::{ScopedWorkspace, VfsPath};
use turso::{Connection, Row, Value as TursoValue};

/// 后端（插件）名。
pub const BACKEND_NAME: &str = "turso";

/// 数据库 schema。所有 DDL 都幂等（`IF NOT EXISTS`），每次打开时执行一遍。
const SCHEMA: &str = "\
CREATE TABLE IF NOT EXISTS entry (\
    namespace TEXT NOT NULL,\
    key       TEXT NOT NULL,\
    value     TEXT NOT NULL,\
    PRIMARY KEY (namespace, key)\
);\
CREATE INDEX IF NOT EXISTS entry_namespace_key ON entry (namespace, key);\
CREATE TABLE IF NOT EXISTS entry_search (\
    namespace TEXT NOT NULL,\
    key       TEXT NOT NULL,\
    body      TEXT NOT NULL,\
    PRIMARY KEY (namespace, key)\
);\
CREATE INDEX IF NOT EXISTS entry_search_body_fts \
    ON entry_search USING fts (body) WITH (tokenizer = 'jieba');";

/// 检索表里存的检索文本列名（老版本叫 `tokens`，存的是应用层分词结果）。
const SEARCH_BODY_COLUMN: &str = "body";

const SQL_GET_ENTRY: &str = "SELECT value FROM entry WHERE namespace = ?1 AND key = ?2";
const SQL_PUT_ENTRY: &str =
    "INSERT OR REPLACE INTO entry (namespace, key, value) VALUES (?1, ?2, ?3)";
const SQL_DELETE_ENTRY: &str = "DELETE FROM entry WHERE namespace = ?1 AND key = ?2";
const SQL_LIST_ENTRIES: &str = "SELECT key, value FROM entry WHERE namespace = ?1 ORDER BY key";
const SQL_LIST_ENTRIES_PREFIX: &str = "SELECT key, value FROM entry \
     WHERE namespace = ?1 AND substr(key, 1, length(?2)) = ?2 ORDER BY key";
const SQL_LIST_NAMESPACES: &str = "SELECT DISTINCT namespace FROM entry ORDER BY namespace";
const SQL_PUT_SEARCH: &str =
    "INSERT OR REPLACE INTO entry_search (namespace, key, body) VALUES (?1, ?2, ?3)";
const SQL_DELETE_SEARCH: &str = "DELETE FROM entry_search WHERE namespace = ?1 AND key = ?2";
const SQL_SEARCH_KEYS: &str = "SELECT key, fts_score(body, ?2) AS score \
     FROM entry_search WHERE namespace = ?1 AND fts_match(body, ?2) \
     ORDER BY score DESC LIMIT ?3";

/// 排队中的写操作（写方法把「现成的 SQL + 参数」推进来，后台任务只负责执行）。
enum WriteOp {
    /// 一个事务里的多条语句（`sql`, `params`）。
    Transaction(Vec<(String, Vec<TursoValue>)>),
    /// 队列屏障：消费者处理到它时回执，用于 [`Storage::flush`]。
    Flush(oneshot::Sender<()>),
}

/// 内嵌 Turso 的通用命名空间存储后端。
///
/// 写走后台队列（见 crate 文档），读走独立的连接；两者都是 `Send + Sync`，
/// 因此后端可以放进 `Arc<dyn Storage>` 在多任务间共享。
pub struct TursoStorage {
    /// 读连接：查询不排在写连接后面。
    read: Connection,
    /// 写队列的发送端（生产者入口）。
    writes: mpsc::UnboundedSender<WriteOp>,
    /// 后台消费者记录的、尚未上报的第一个写入错误。
    write_error: Arc<Mutex<Option<StorageError>>>,
}

impl TursoStorage {
    /// 打开（不存在则新建）指定路径的数据库，建好 schema 并拉起后台写任务。
    pub async fn open(path: impl AsRef<Path>) -> StorageResult<Self> {
        let path = path.as_ref();
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        // Workspace 负责准备宿主根；数据库文件本身的读写全部走 VFS。
        let workspace = ScopedWorkspace::local(parent).map_err(|error| {
            StorageError::Backend(format!("open storage workspace {parent:?}: {error}"))
        })?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| StorageError::Backend(format!("invalid storage path {path:?}")))?;
        Self::open_in_workspace(workspace, VfsPath::root(), name).await
    }

    /// 在已有 VFS 工作区的 `directory` 下打开/新建 `name` 数据库。
    pub async fn open_in_workspace(
        workspace: ScopedWorkspace,
        directory: VfsPath,
        name: &str,
    ) -> StorageResult<Self> {
        let vfs = Arc::new(vfs::TursoVfs::new(workspace, directory));
        let database = turso::Builder::new_local(name)
            .experimental_index_method(true)
            .with_io_impl(vfs)
            .build()
            .await
            .map_err(backend)?;
        Self::from_database(database).await
    }

    /// 打开一个纯内存数据库（测试 / 临时会话用）。
    pub async fn in_memory() -> StorageResult<Self> {
        let database = turso::Builder::new_local(":memory:")
            .experimental_index_method(true)
            .build()
            .await
            .map_err(backend)?;
        Self::from_database(database).await
    }

    /// 打开默认位置的数据库（`dirs::data_local_dir()/tower-agent/storage.db`）。
    pub async fn open_default() -> StorageResult<Self> {
        Self::open(Self::default_path()).await
    }

    /// 默认数据库文件路径。
    #[must_use]
    pub fn default_path() -> PathBuf {
        dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("tower-agent")
            .join("storage.db")
    }

    /// 把后端包成静态存储插件（清单里给 `storage.turso` 能力）。
    ///
    /// 插件**不标 `protected`**，因此同名的动态 / JIT 插件可以顶替它——这正是
    /// 「Turso 只是默认实现」的机制保证。
    #[must_use]
    pub fn plugin(self) -> StoragePlugin {
        StoragePlugin::new(BACKEND_NAME, Version::new(1, 0, 0), Arc::new(self))
    }

    /// 生产者入口：把一条现成的写操作推进队列，立即返回。
    fn enqueue(&self, op: WriteOp) -> StorageResult<()> {
        self.writes
            .send(op)
            .map_err(|_| StorageError::Backend("turso write queue is closed".to_owned()))
    }

    /// 取出并清空后台记录的写入错误。
    fn take_write_error(&self) -> StorageResult<()> {
        let mut slot = self
            .write_error
            .lock()
            .expect("turso write error slot is never poisoned");
        match slot.take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// 建读 / 写两条连接、初始化 schema、拉起后台写任务。
    async fn from_database(database: turso::Database) -> StorageResult<Self> {
        let read = database.connect().map_err(backend)?;
        let write = database.connect().map_err(backend)?;
        // 老库的检索表布局（`tokens` + `simple`）必须先清掉，`SCHEMA` 才能建出
        // `body` + `jieba` 的新索引；被清空的检索表随后由 `ensure_search_index`
        // 从 `entry` 重建。
        drop_legacy_search_layout(&write).await?;
        write.execute_batch(SCHEMA).await.map_err(backend)?;
        ensure_search_index(&write).await?;

        let (writes, queue) = mpsc::unbounded_channel();
        let write_error = Arc::new(Mutex::new(None));
        tokio::spawn(consume_writes(queue, write, Arc::clone(&write_error)));

        Ok(Self {
            read,
            writes,
            write_error,
        })
    }
}

/// 后台消费者：按序执行写队列里的语句，把第一个错误记进 `write_error`。
async fn consume_writes(
    mut queue: mpsc::UnboundedReceiver<WriteOp>,
    conn: Connection,
    write_error: Arc<Mutex<Option<StorageError>>>,
) {
    while let Some(op) = queue.recv().await {
        let outcome = match op {
            WriteOp::Transaction(statements) => transaction(&conn, statements).await,
            WriteOp::Flush(reply) => {
                let _ = reply.send(());
                continue;
            }
        };
        if let Err(error) = outcome {
            let mut slot = write_error
                .lock()
                .expect("turso write error slot is never poisoned");
            // 只保留第一个未上报的错误，避免后到的错误盖掉根因。
            if slot.is_none() {
                *slot = Some(error);
            }
        }
    }
}

/// 在一个事务里执行多条语句。
async fn transaction(
    conn: &Connection,
    statements: Vec<(String, Vec<TursoValue>)>,
) -> StorageResult<()> {
    let mut batch = Vec::with_capacity(statements.len());
    for (sql, params) in statements {
        batch.push(turso::BatchStatement::new(sql, params).map_err(backend)?);
    }
    conn.transactional_batch(batch, turso::transaction::TransactionBehavior::Immediate)
        .await
        .map(|_| ())
        .map_err(backend)
}

impl Storage for TursoStorage {
    fn get(&self, namespace: &Namespace, key: &str) -> StorageFuture<'_, Option<StorageEntry>> {
        let namespace = namespace.as_str().to_owned();
        let key = key.to_owned();
        Box::pin(async move {
            let mut rows = self
                .read
                .query(SQL_GET_ENTRY, vec![text(namespace), text(key.clone())])
                .await
                .map_err(backend)?;
            let Some(row) = rows.next().await.map_err(backend)? else {
                return Ok(None);
            };
            Ok(Some(StorageEntry {
                key,
                value: deserialize(&column_text(&row, 0)?)?,
            }))
        })
    }

    fn put(&self, namespace: &Namespace, key: &str, value: Json) -> StorageFuture<'_, ()> {
        let namespace = namespace.as_str().to_owned();
        let key = key.to_owned();
        Box::pin(async move {
            let body = should_index(&namespace).then(|| search_index_text(&value));
            let mut statements = vec![(
                SQL_PUT_ENTRY.to_owned(),
                vec![
                    text(namespace.clone()),
                    text(key.clone()),
                    text(serialize(&value)?),
                ],
            )];
            if let Some(body) = body {
                statements.push((
                    SQL_PUT_SEARCH.to_owned(),
                    vec![text(namespace), text(key), text(body)],
                ));
            }
            self.enqueue(WriteOp::Transaction(statements))
        })
    }

    fn delete(&self, namespace: &Namespace, key: &str) -> StorageFuture<'_, ()> {
        let namespace = namespace.as_str().to_owned();
        let key = key.to_owned();
        Box::pin(async move {
            let mut statements = vec![(
                SQL_DELETE_ENTRY.to_owned(),
                vec![text(namespace.clone()), text(key.clone())],
            )];
            if should_index(&namespace) {
                statements.push((
                    SQL_DELETE_SEARCH.to_owned(),
                    vec![text(namespace), text(key)],
                ));
            }
            self.enqueue(WriteOp::Transaction(statements))
        })
    }

    fn list(
        &self,
        namespace: &Namespace,
        prefix: Option<&str>,
    ) -> StorageFuture<'_, Vec<StorageEntry>> {
        let namespace = namespace.as_str().to_owned();
        let prefix = prefix.map(str::to_owned);
        Box::pin(async move {
            let (sql, params) = match prefix {
                Some(prefix) => (SQL_LIST_ENTRIES_PREFIX, vec![text(namespace), text(prefix)]),
                None => (SQL_LIST_ENTRIES, vec![text(namespace)]),
            };
            let mut rows = self.read.query(sql, params).await.map_err(backend)?;
            let mut entries = Vec::new();
            while let Some(row) = rows.next().await.map_err(backend)? {
                entries.push(StorageEntry {
                    key: column_text(&row, 0)?,
                    value: deserialize(&column_text(&row, 1)?)?,
                });
            }
            Ok(entries)
        })
    }

    fn list_namespaces(&self) -> StorageFuture<'_, Vec<Namespace>> {
        Box::pin(async move {
            let mut rows = self
                .read
                .query(SQL_LIST_NAMESPACES, Vec::<TursoValue>::new())
                .await
                .map_err(backend)?;
            let mut namespaces = Vec::new();
            while let Some(row) = rows.next().await.map_err(backend)? {
                namespaces.push(Namespace::new(column_text(&row, 0)?)?);
            }
            Ok(namespaces)
        })
    }

    fn search(
        &self,
        namespace: &Namespace,
        query: &str,
        limit: usize,
    ) -> StorageFuture<'_, Vec<StorageEntry>> {
        let namespace = namespace.clone();
        let query = query.to_owned();
        Box::pin(async move {
            if limit == 0 {
                return Ok(Vec::new());
            }
            if !should_index(namespace.as_str()) {
                return fallback_search(self, &namespace, &query, limit).await;
            }
            if query.trim().is_empty() {
                return Ok(self
                    .list(&namespace, None)
                    .await?
                    .into_iter()
                    .take(limit)
                    .collect());
            }
            let mut rows = self
                .read
                .query(
                    SQL_SEARCH_KEYS,
                    vec![
                        text(namespace.as_str().to_owned()),
                        text(query),
                        TursoValue::Integer(limit as i64),
                    ],
                )
                .await
                .map_err(backend)?;
            let mut keys = Vec::new();
            while let Some(row) = rows.next().await.map_err(backend)? {
                keys.push(column_text(&row, 0)?);
            }
            let mut entries = Vec::with_capacity(keys.len());
            for key in keys {
                if let Some(entry) = self.get(&namespace, &key).await? {
                    entries.push(entry);
                }
            }
            Ok(entries)
        })
    }

    fn put_many(&self, namespace: &Namespace, entries: Vec<StorageEntry>) -> StorageFuture<'_, ()> {
        let namespace = namespace.as_str().to_owned();
        Box::pin(async move {
            let index = should_index(&namespace);
            let mut statements = Vec::with_capacity(entries.len());
            for entry in entries {
                let body = index.then(|| search_index_text(&entry.value));
                statements.push((
                    SQL_PUT_ENTRY.to_owned(),
                    vec![
                        text(namespace.clone()),
                        text(entry.key.clone()),
                        text(serialize(&entry.value)?),
                    ],
                ));
                if let Some(body) = body {
                    statements.push((
                        SQL_PUT_SEARCH.to_owned(),
                        vec![text(namespace.clone()), text(entry.key), text(body)],
                    ));
                }
            }
            if statements.is_empty() {
                return Ok(());
            }
            self.enqueue(WriteOp::Transaction(statements))
        })
    }

    fn delete_many(&self, namespace: &Namespace, keys: &[String]) -> StorageFuture<'_, ()> {
        let namespace = namespace.as_str().to_owned();
        let keys = keys.to_vec();
        Box::pin(async move {
            let index = should_index(&namespace);
            let mut statements = Vec::with_capacity(keys.len());
            for key in keys {
                statements.push((
                    SQL_DELETE_ENTRY.to_owned(),
                    vec![text(namespace.clone()), text(key.clone())],
                ));
                if index {
                    statements.push((
                        SQL_DELETE_SEARCH.to_owned(),
                        vec![text(namespace.clone()), text(key)],
                    ));
                }
            }
            if statements.is_empty() {
                return Ok(());
            }
            self.enqueue(WriteOp::Transaction(statements))
        })
    }

    fn flush(&self) -> StorageFuture<'_, ()> {
        Box::pin(async move {
            let (reply, wait) = oneshot::channel();
            self.enqueue(WriteOp::Flush(reply))?;
            // 消费者关闭时 `wait` 会直接报错；那说明写任务已经没了，按队列关闭处理。
            wait.await
                .map_err(|_| StorageError::Backend("turso write queue is closed".to_owned()))?;
            self.take_write_error()
        })
    }
}

/// 把一条 JSON 值转成写进检索表、交给 Turso `jieba` 分词器索引的文本。
///
/// `memory` 记录的语义文本是 `content` 与 `tags`；只索引它们可以避免 id / scope
/// 干扰检索。其他形状的 JSON 回退到全部字符串值。分词本身由 Turso 在索引与查询
/// 两侧统一完成，这里只负责挑出该索引的字段。
fn search_index_text(value: &Json) -> String {
    if let Json::Object(fields) = value {
        let mut parts = Vec::new();
        if let Some(Json::String(content)) = fields.get("content") {
            parts.push(content.as_str());
        }
        if let Some(Json::Array(tags)) = fields.get("tags") {
            parts.extend(tags.iter().filter_map(Json::as_str));
        }
        if !parts.is_empty() {
            return parts.join(" ");
        }
    }
    let mut strings = Vec::new();
    collect_json_strings(value, &mut strings);
    strings.join(" ")
}

/// 清掉老版本（`entry_search.tokens` + `simple` 分词器）的检索表布局。
///
/// 老库的 `entry_search` 没有 `body` 列，直接跑 [`SCHEMA`] 会因为在新索引里引用
/// 不存在的列而失败，所以先按表定义判一下布局：不是 `body` 布局就整表丢弃，
/// 交给 [`SCHEMA`] 重建、再由 [`ensure_search_index`] 从 `entry` 回灌。
///
/// 新建的库还没有 `entry_search`，这里什么都不做。
async fn drop_legacy_search_layout(conn: &Connection) -> StorageResult<()> {
    // 先取出表定义并丢掉 rows：同一个连接上有未读完的结果集时不能再发下一条语句。
    let definition = {
        let mut rows = conn
            .query(
                "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = 'entry_search'",
                Vec::<TursoValue>::new(),
            )
            .await
            .map_err(backend)?;
        let Some(row) = rows.next().await.map_err(backend)? else {
            return Ok(());
        };
        match row.get_value(0).map_err(backend)? {
            TursoValue::Text(definition) => Some(definition),
            _ => None,
        }
    };
    let Some(definition) = definition else {
        return Ok(());
    };
    if table_defines_column(&definition, SEARCH_BODY_COLUMN) {
        return Ok(());
    }
    conn.execute_batch(
        "DROP INDEX IF EXISTS entry_search_tokens_fts;\
         DROP INDEX IF EXISTS entry_search_body_fts;\
         DROP TABLE IF EXISTS entry_search;",
    )
    .await
    .map_err(backend)
}

/// `CREATE TABLE` 文本里是否定义了 `column` 列。
fn table_defines_column(definition: &str, column: &str) -> bool {
    definition
        .split(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
        .any(|word| word == column)
}

/// 打开数据库时修复 `memory` 的 FTS 索引。
///
/// 正常写入路径会同时维护 `entry` 与 `entry_search`；这里处理两种情况：
/// 旧版本升级后 `entry_search` 为空（或刚被 [`drop_legacy_search_layout`] 丢弃），
/// 或索引行数落后于记忆条目。发现落后时重建整个 `memory` 索引（只在打开时做
/// 一次），之后的写入仍走增量索引。
async fn ensure_search_index(conn: &Connection) -> StorageResult<()> {
    let entries = count_rows(conn, "SELECT COUNT(*) FROM entry WHERE namespace = ?1").await?;
    if entries == 0 {
        return Ok(());
    }
    let indexed = count_rows(
        conn,
        "SELECT COUNT(*) FROM entry_search WHERE namespace = ?1",
    )
    .await?;
    if indexed >= entries {
        return Ok(());
    }

    conn.execute(
        "DELETE FROM entry_search WHERE namespace = ?1",
        vec![text(MEMORY_NAMESPACE)],
    )
    .await
    .map_err(backend)?;
    // 先把要回灌的行读完再写入：同一个连接上有未读完的结果集时不能再发下一条语句。
    let rows = {
        let mut rows = conn
            .query(
                "SELECT key, value FROM entry WHERE namespace = ?1",
                vec![text(MEMORY_NAMESPACE)],
            )
            .await
            .map_err(backend)?;
        let mut buffered = Vec::new();
        while let Some(row) = rows.next().await.map_err(backend)? {
            let key = column_text(&row, 0)?;
            let value: Json = deserialize(&column_text(&row, 1)?)?;
            buffered.push((key, search_index_text(&value)));
        }
        buffered
    };
    for (key, body) in rows {
        conn.execute(
            SQL_PUT_SEARCH,
            vec![text(MEMORY_NAMESPACE), text(key), text(body)],
        )
        .await
        .map_err(backend)?;
    }
    Ok(())
}

/// 统计 `memory` 命名空间下的条目 / 索引行数（固定绑定 `MEMORY_NAMESPACE`）。
async fn count_rows(conn: &Connection, sql: &str) -> StorageResult<i64> {
    let mut rows = conn
        .query(sql, vec![text(MEMORY_NAMESPACE)])
        .await
        .map_err(backend)?;
    let Some(row) = rows.next().await.map_err(backend)? else {
        return Ok(0);
    };
    match row.get_value(0).map_err(backend)? {
        TursoValue::Integer(count) => Ok(count),
        other => Err(StorageError::Serialization(format!(
            "count column is not an integer: {other:?}"
        ))),
    }
}

/// `memory` 命名空间需要中文分词 FTS；其他命名空间不建索引。
fn should_index(namespace: &str) -> bool {
    namespace == MEMORY_NAMESPACE
}

/// 收集 JSON 里的全部字符串值（记忆的 content / tags 等），用于建索引。
fn collect_json_strings<'a>(value: &'a Json, out: &mut Vec<&'a str>) {
    match value {
        Json::String(text) => out.push(text),
        Json::Array(items) => {
            for item in items {
                collect_json_strings(item, out);
            }
        }
        Json::Object(fields) => {
            for value in fields.values() {
                collect_json_strings(value, out);
            }
        }
        Json::Null | Json::Bool(_) | Json::Number(_) => {}
    }
}

/// 没有 FTS 索引的命名空间回退到子串匹配。
async fn fallback_search(
    storage: &TursoStorage,
    namespace: &Namespace,
    query: &str,
    limit: usize,
) -> StorageResult<Vec<StorageEntry>> {
    let query = query.trim().to_lowercase();
    let entries = storage.list(namespace, None).await?;
    if query.is_empty() {
        return Ok(entries.into_iter().take(limit).collect());
    }
    Ok(entries
        .into_iter()
        .filter(|entry| json_contains(&entry.value, &query))
        .take(limit)
        .collect())
}

/// 递归判断 JSON 字符串值是否包含 `needle`（已小写）。
fn json_contains(value: &Json, needle: &str) -> bool {
    match value {
        Json::String(text) => text.to_lowercase().contains(needle),
        Json::Array(items) => items.iter().any(|item| json_contains(item, needle)),
        Json::Object(fields) => fields.values().any(|value| json_contains(value, needle)),
        Json::Null | Json::Bool(_) | Json::Number(_) => false,
    }
}

fn backend(error: turso::Error) -> StorageError {
    StorageError::Backend(error.to_string())
}

fn serialize(value: &Json) -> StorageResult<String> {
    serde_json::to_string(value).map_err(|error| StorageError::Serialization(error.to_string()))
}

fn deserialize(raw: &str) -> StorageResult<Json> {
    serde_json::from_str(raw).map_err(|error| StorageError::Serialization(error.to_string()))
}

fn text(value: impl Into<String>) -> TursoValue {
    TursoValue::Text(value.into())
}

/// 读一列文本（`NOT NULL` 列）。
fn column_text(row: &Row, index: usize) -> StorageResult<String> {
    match row.get_value(index).map_err(backend)? {
        TursoValue::Text(text) => Ok(text),
        other => Err(StorageError::Serialization(format!(
            "column {index} is not text: {other:?}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn namespace(name: &str) -> Namespace {
        Namespace::new(name).expect("valid namespace")
    }

    #[tokio::test]
    async fn generic_entries_round_trip_and_are_namespaced() {
        let storage = TursoStorage::in_memory().await.expect("open");
        let first = namespace("test.first");
        let second = namespace("test.second");

        storage.put(&first, "a", json!({ "n": 1 })).await.unwrap();
        storage.put(&first, "b", json!(2)).await.unwrap();
        storage.put(&second, "a", json!("other")).await.unwrap();
        storage.flush().await.unwrap();

        assert_eq!(
            storage
                .get(&first, "a")
                .await
                .unwrap()
                .map(|entry| entry.value),
            Some(json!({ "n": 1 }))
        );
        assert_eq!(
            storage
                .get(&second, "a")
                .await
                .unwrap()
                .map(|entry| entry.value),
            Some(json!("other"))
        );
        assert_eq!(
            storage
                .list(&first, None)
                .await
                .unwrap()
                .into_iter()
                .map(|entry| entry.key)
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(
            storage.list_namespaces().await.unwrap(),
            vec![first, second]
        );
    }

    #[tokio::test]
    async fn prefix_list_matches_exact_bytes() {
        let storage = TursoStorage::in_memory().await.expect("open");
        let namespace = namespace("test.prefix");
        for key in ["a%b", "a_b", "axb"] {
            storage.put(&namespace, key, json!(key)).await.unwrap();
        }
        storage.flush().await.unwrap();

        assert_eq!(
            storage
                .list(&namespace, Some("a%"))
                .await
                .unwrap()
                .into_iter()
                .map(|entry| entry.key)
                .collect::<Vec<_>>(),
            ["a%b"]
        );
        assert_eq!(
            storage
                .list(&namespace, Some("a_"))
                .await
                .unwrap()
                .into_iter()
                .map(|entry| entry.key)
                .collect::<Vec<_>>(),
            ["a_b"]
        );
    }

    #[tokio::test]
    async fn batch_writes_and_deletes_are_atomic() {
        let storage = TursoStorage::in_memory().await.expect("open");
        let namespace = namespace("test.batch");
        storage
            .put_many(
                &namespace,
                vec![
                    StorageEntry::new("a", json!(1)),
                    StorageEntry::new("b", json!(2)),
                ],
            )
            .await
            .unwrap();
        storage.flush().await.unwrap();
        assert_eq!(
            storage
                .get_many(&namespace, &["a".to_owned(), "b".to_owned()])
                .await
                .unwrap()
                .len(),
            2
        );
        storage
            .delete_many(&namespace, &["a".to_owned(), "b".to_owned()])
            .await
            .unwrap();
        storage.flush().await.unwrap();
        assert!(storage.list(&namespace, None).await.unwrap().is_empty());
    }
}
