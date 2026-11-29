//! Turso 存储后端的端到端测试：通用命名空间 + 领域适配器 + 重开库持久化。
//!
//! 写入走后台队列、不阻塞调用方，因此「写后读」前要 `flush()`。

use serde_json::json;
use tower_agent_core::AgentMessage;
use tower_agent_plugin_sdk::storage::{
    ConfigScope, ConfigStore, HistoryStore, MemoryRecord, MemoryStore, Namespace,
    ProviderCredential, ProviderStore, SessionRecord, SessionStore, Storage, effective_config,
    resolve_config,
};
use tower_agent_plugin_turso::TursoStorage;
use tower_agent_provider::{Message, UserContent, UserMessage};

fn memory(id: &str, content: &str) -> MemoryRecord {
    MemoryRecord {
        id: id.to_owned(),
        content: content.to_owned(),
        tags: vec!["test".to_owned()],
        scope: Some("global".to_owned()),
        created_at: 1,
    }
}

fn user_message(text: &str, timestamp: i64) -> AgentMessage {
    AgentMessage::message(Message::User(UserMessage {
        content: UserContent::Text(text.to_owned()),
        timestamp,
    }))
}

/// 直接拼 legacy 库时用的绑定参数。
fn text(value: &str) -> turso::Value {
    turso::Value::Text(value.to_owned())
}

#[tokio::test]
async fn generic_namespaces_round_trip_json() {
    let storage = TursoStorage::in_memory().await.expect("open in-memory");
    let namespace = Namespace::new("plugin.demo").expect("namespace");

    assert!(storage.get(&namespace, "state").await.unwrap().is_none());
    storage
        .put(&namespace, "state", json!({ "count": 1 }))
        .await
        .unwrap();
    storage.flush().await.unwrap();
    assert_eq!(
        storage
            .get(&namespace, "state")
            .await
            .unwrap()
            .map(|entry| entry.value),
        Some(json!({ "count": 1 }))
    );

    let updated = storage
        .update(&namespace, "state", json!({ "label": "demo" }))
        .await
        .unwrap();
    assert_eq!(updated.value, json!({ "count": 1, "label": "demo" }));

    storage.delete(&namespace, "state").await.unwrap();
    storage.flush().await.unwrap();
    assert!(storage.get(&namespace, "state").await.unwrap().is_none());
}

#[tokio::test]
async fn config_round_trips_json() {
    let storage = TursoStorage::in_memory().await.expect("open in-memory");
    let user = ConfigScope::User;

    assert_eq!(storage.get_config(&user, "model").await.unwrap(), None);
    storage
        .set_config(&user, "model", json!({ "id": "gpt", "temp": 0.2 }))
        .await
        .unwrap();
    storage.flush().await.unwrap();
    assert_eq!(
        storage.get_config(&user, "model").await.unwrap(),
        Some(json!({ "id": "gpt", "temp": 0.2 }))
    );

    storage
        .set_config(&user, "theme", json!("dark"))
        .await
        .unwrap();
    storage.flush().await.unwrap();
    assert_eq!(
        storage.list_config(&user).await.unwrap(),
        vec!["model".to_owned(), "theme".to_owned()]
    );

    storage.delete_config(&user, "model").await.unwrap();
    storage.flush().await.unwrap();
    assert_eq!(storage.get_config(&user, "model").await.unwrap(), None);
}

#[tokio::test]
async fn project_config_overrides_user_and_is_isolated() {
    let storage = TursoStorage::in_memory().await.expect("open in-memory");
    let user = ConfigScope::User;
    let project_a = ConfigScope::project("/work/a");
    let project_b = ConfigScope::project("/work/b");

    storage
        .set_config(&user, "model", json!("gpt"))
        .await
        .unwrap();
    storage
        .set_config(&user, "theme", json!("dark"))
        .await
        .unwrap();
    storage
        .set_config(&project_a, "model", json!("claude"))
        .await
        .unwrap();
    storage.flush().await.unwrap();

    // 项目 A 覆盖 model，theme 落到用户级。
    assert_eq!(
        resolve_config(&storage, Some("/work/a"), "model")
            .await
            .unwrap(),
        Some(json!("claude"))
    );
    assert_eq!(
        resolve_config(&storage, Some("/work/a"), "theme")
            .await
            .unwrap(),
        Some(json!("dark"))
    );
    // 项目 B 没有自己的值，退回用户级。
    assert_eq!(
        resolve_config(&storage, Some("/work/b"), "model")
            .await
            .unwrap(),
        Some(json!("gpt"))
    );
    // 两个项目的 key 互不串扰。
    assert_eq!(
        storage.list_config(&project_b).await.unwrap(),
        Vec::<String>::new()
    );

    // 合并视图：project A = {model: claude, theme: dark}。
    let merged = effective_config(&storage, Some("/work/a")).await.unwrap();
    assert_eq!(
        merged,
        vec![
            ("model".to_owned(), json!("claude")),
            ("theme".to_owned(), json!("dark")),
        ]
    );
}

#[tokio::test]
async fn provider_credentials_round_trip() {
    let storage = TursoStorage::in_memory().await.expect("open in-memory");
    let credential = ProviderCredential {
        provider: "deepseek".to_owned(),
        api_key: "sk-secret".to_owned(),
        model: Some("deepseek-chat".to_owned()),
        base_url: None,
        updated_at: 42,
    };
    storage.put_provider(credential.clone()).await.unwrap();
    storage.flush().await.unwrap();

    assert_eq!(
        storage.get_provider("deepseek").await.unwrap(),
        Some(credential.clone())
    );
    assert_eq!(storage.list_providers().await.unwrap(), vec![credential]);

    storage.remove_provider("deepseek").await.unwrap();
    storage.flush().await.unwrap();
    assert_eq!(storage.get_provider("deepseek").await.unwrap(), None);
}

#[tokio::test]
async fn sessions_and_history_round_trip() {
    let storage = TursoStorage::in_memory().await.expect("open in-memory");
    let session = SessionRecord {
        id: "s1".to_owned(),
        title: Some("中文会话".to_owned()),
        model: Some("deepseek-chat".to_owned()),
        created_at: 1,
        updated_at: 2,
        metadata: json!({ "pinned": true }),
    };
    storage.upsert_session(session.clone()).await.unwrap();
    storage.flush().await.unwrap();
    assert_eq!(storage.get_session("s1").await.unwrap(), Some(session));

    storage
        .append_message("s1", user_message("你好", 10))
        .await
        .unwrap();
    // 自定义消息（不透明 JSON）也要能原样存取。
    storage
        .append_message(
            "s1",
            AgentMessage::custom(json!({ "role": "note", "v": 1 })),
        )
        .await
        .unwrap();
    storage.flush().await.unwrap();
    let loaded = storage.load_messages("s1").await.unwrap();
    assert_eq!(loaded.len(), 2);
    assert_eq!(loaded[0], user_message("你好", 10));
    assert_eq!(
        loaded[1],
        AgentMessage::custom(json!({ "role": "note", "v": 1 }))
    );

    // 覆盖式替换（compaction）。
    storage
        .replace_messages("s1", vec![user_message("只有一条", 20)])
        .await
        .unwrap();
    storage.flush().await.unwrap();
    assert_eq!(
        storage.load_messages("s1").await.unwrap(),
        vec![user_message("只有一条", 20)]
    );

    // 删除会话要连历史一起删。
    storage.delete_session("s1").await.unwrap();
    storage.flush().await.unwrap();
    assert_eq!(storage.get_session("s1").await.unwrap(), None);
    assert!(storage.load_messages("s1").await.unwrap().is_empty());
}

#[tokio::test]
async fn memory_recall_matches_content_and_tags() {
    let storage = TursoStorage::in_memory().await.expect("open in-memory");
    storage
        .remember(memory("a", "我们用 turso 做中文检索"))
        .await
        .unwrap();
    storage
        .remember(memory("b", "今天天气很好，适合散步"))
        .await
        .unwrap();
    storage
        .remember(memory("c", "the quick brown fox jumps"))
        .await
        .unwrap();
    storage.flush().await.unwrap();

    // 中文按字面匹配：检索 → a。
    let hits = storage.recall("中文检索", 10).await.unwrap();
    assert_eq!(
        hits.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["a"]
    );
    assert_eq!(hits[0].content, "我们用 turso 做中文检索");

    let hits = storage.recall("天气", 10).await.unwrap();
    assert_eq!(
        hits.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["b"]
    );

    // 英文查询不区分大小写。
    let hits = storage.recall("FOX", 10).await.unwrap();
    assert_eq!(
        hits.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["c"]
    );

    // 没有命中的查询返回空，而不是退回全部记忆。
    // 分词交给 Turso 的 `jieba` 分词器：它没有停用词表，`the` 也是词元，
    // 所以多词查询按 OR 命中含 `the` 的记忆。
    assert_eq!(
        storage
            .recall("the and of", 10)
            .await
            .unwrap()
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        ["c"]
    );
    assert!(storage.recall("zebra 鲸鱼", 10).await.unwrap().is_empty());
    assert_eq!(storage.recall("", 10).await.unwrap().len(), 3);

    assert_eq!(storage.list_memories(10).await.unwrap().len(), 3);
    storage.forget("b").await.unwrap();
    storage.flush().await.unwrap();
    assert_eq!(storage.list_memories(10).await.unwrap().len(), 2);
    assert!(
        storage.recall("天气", 10).await.unwrap().is_empty(),
        "deleting a memory must remove its FTS row"
    );
}

#[tokio::test]
async fn writes_apply_in_order_after_flush() {
    let storage = TursoStorage::in_memory().await.expect("open in-memory");
    // 先塞一批写，再一次性 flush：队列按序消费，最终状态是最后一次写入。
    for value in 0..32 {
        storage
            .set_config(&ConfigScope::User, "counter", json!(value))
            .await
            .unwrap();
    }
    storage.flush().await.unwrap();
    assert_eq!(
        storage
            .get_config(&ConfigScope::User, "counter")
            .await
            .unwrap(),
        Some(json!(31))
    );
}

#[tokio::test]
async fn legacy_simple_tokenizer_index_is_rebuilt_on_open() {
    // 旧版本把应用层分词结果写进 `entry_search.tokens`，索引用 `simple` 分词器。
    // 现在改为 `entry_search.body` + Turso 内建的 `jieba` 分词器，老库打开时必须
    // 自动换掉旧布局并从 `entry` 重建索引。
    const LEGACY_SCHEMA: &str = "\
CREATE TABLE entry (\
    namespace TEXT NOT NULL,\
    key       TEXT NOT NULL,\
    value     TEXT NOT NULL,\
    PRIMARY KEY (namespace, key)\
);\
CREATE TABLE entry_search (\
    namespace TEXT NOT NULL,\
    key       TEXT NOT NULL,\
    tokens    TEXT NOT NULL,\
    PRIMARY KEY (namespace, key)\
);\
CREATE INDEX entry_search_tokens_fts \
    ON entry_search USING fts (tokens) WITH (tokenizer = 'simple');";

    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("legacy.db");
    // 独立线程 + 独立 runtime：确保 legacy 库在 `TursoStorage::open` 之前完全关闭，
    // 否则两个实例同时操作同一个文件会报 “connection is busy”。
    {
        let path = path.clone();
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("legacy runtime")
                .block_on(async move {
                    let database = turso::Builder::new_local(path.to_str().expect("utf-8 path"))
                        .experimental_index_method(true)
                        .build()
                        .await
                        .expect("build legacy db");
                    let conn = database.connect().expect("legacy connection");
                    conn.execute_batch(LEGACY_SCHEMA)
                        .await
                        .expect("legacy schema");
                    conn.execute(
                        "INSERT INTO entry (namespace, key, value) VALUES (?1, ?2, ?3)",
                        vec![
                            text("memory"),
                            text("m1"),
                            text(
                                r#"{"id":"m1","content":"记得这次中文检索的结论","tags":[],"scope":"global","created_at":1}"#,
                            ),
                        ],
                    )
                    .await
                    .expect("legacy entry");
                    // 旧索引里是应用层分词结果（空格分隔）。
                    conn.execute(
                        "INSERT INTO entry_search (namespace, key, tokens) VALUES (?1, ?2, ?3)",
                        vec![
                            text("memory"),
                            text("m1"),
                            text("记得 这次 中文 检索 的 结论"),
                        ],
                    )
                    .await
                    .expect("legacy search row");
                });
        })
        .join()
        .expect("legacy setup thread");
    }

    let storage = TursoStorage::open(&path).await.expect("migrate legacy db");
    assert_eq!(
        storage
            .recall("中文检索", 10)
            .await
            .unwrap()
            .iter()
            .map(|record| record.id.as_str())
            .collect::<Vec<_>>(),
        ["m1"],
        "legacy search rows must be rebuilt from `entry` with the jieba tokenizer"
    );
}

#[tokio::test]
async fn storage_persists_across_reopen() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("tower-agent.db");
    let namespace = Namespace::new("plugin.persisted").expect("namespace");

    {
        let storage = TursoStorage::open(&path).await.expect("open file db");
        storage
            .set_config(&ConfigScope::User, "language", json!("zh"))
            .await
            .unwrap();
        storage
            .remember(memory("m1", "记得这次中文检索的结论"))
            .await
            .unwrap();
        storage
            .put(&namespace, "state", json!({ "version": 3 }))
            .await
            .unwrap();
        // 退出前排空队列，确保落盘。
        storage.flush().await.unwrap();
    }

    let storage = TursoStorage::open(&path).await.expect("reopen file db");
    assert_eq!(
        storage
            .get_config(&ConfigScope::User, "language")
            .await
            .unwrap(),
        Some(json!("zh"))
    );
    let hits = storage.recall("中文检索", 10).await.unwrap();
    assert_eq!(
        hits.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["m1"]
    );
    assert_eq!(
        storage
            .get(&namespace, "state")
            .await
            .unwrap()
            .map(|entry| entry.value),
        Some(json!({ "version": 3 }))
    );
}

#[tokio::test]
async fn memory_put_many_is_indexed() {
    let storage = TursoStorage::in_memory().await.expect("open in-memory");
    let namespace = Namespace::new("memory").expect("memory namespace");
    storage
        .put_many(
            &namespace,
            vec![tower_agent_plugin_sdk::storage::StorageEntry::new(
                "m1",
                json!({
                    "id": "m1",
                    "content": "记得这次中文检索的结论",
                    "tags": ["test"],
                    "scope": "global",
                    "created_at": 1,
                }),
            )],
        )
        .await
        .unwrap();
    storage.flush().await.unwrap();
    assert_eq!(
        storage
            .recall("中文检索", 10)
            .await
            .unwrap()
            .iter()
            .map(|record| record.id.as_str())
            .collect::<Vec<_>>(),
        ["m1"]
    );
}

#[tokio::test]
async fn opens_database_inside_vfs_workspace() {
    use tower_agent_plugin_sdk::vfs::{ScopedWorkspace, VfsPath};

    let dir = tempfile::tempdir().expect("temp dir");
    let workspace = ScopedWorkspace::local(dir.path()).expect("local vfs");
    let root = VfsPath::parse("/data").unwrap();
    let storage = TursoStorage::open_in_workspace(workspace.clone(), root.clone(), "vfs.db")
        .await
        .expect("open in vfs");
    storage
        .set_config(&ConfigScope::User, "vfs", json!(true))
        .await
        .unwrap();
    storage.flush().await.unwrap();
    let db = root.join("vfs.db").unwrap();
    assert!(
        workspace.stat(db.as_str()).await.is_ok(),
        "db file must live in VFS"
    );
    drop(storage);

    let reopened = TursoStorage::open_in_workspace(workspace, root, "vfs.db")
        .await
        .expect("reopen in vfs");
    assert_eq!(
        reopened
            .get_config(&ConfigScope::User, "vfs")
            .await
            .unwrap(),
        Some(json!(true))
    );
}
