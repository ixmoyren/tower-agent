//! VFS span smoke test.

use std::sync::{Arc, Mutex};

use tower_agent_vfs::{VfsPath, Workspace};
use tracing::span;
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
use tracing_subscriber::registry;

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> Layer<S> for Capture {
    fn on_new_span(&self, attrs: &span::Attributes<'_>, _id: &span::Id, _ctx: Context<'_, S>) {
        self.0
            .lock()
            .expect("spans")
            .push(attrs.metadata().name().to_owned());
    }
}

#[test]
fn operations_emit_vfs_op_spans() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace = Workspace::local(dir.path()).expect("workspace");
    let spans = Arc::new(Mutex::new(Vec::new()));
    let subscriber = registry().with(Capture(Arc::clone(&spans)));
    tracing::subscriber::with_default(subscriber, || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let file = VfsPath::parse("/file.txt").expect("path");
            workspace.write(&file, b"hello").await.expect("write");
            workspace.read(&file).await.expect("read");
            workspace.stat(&file).await.expect("stat");
            let nested = VfsPath::parse("/nested").expect("path");
            workspace.create_dir(&nested).await.expect("mkdir");
            workspace.list(&nested, false).await.expect("list");
            workspace.remove(&nested, false).await.expect("rmdir");
        });
    });
    let names = spans.lock().expect("spans");
    assert!(
        names.iter().filter(|name| name.as_str() == "vfs.op").count() >= 6,
        "spans: {names:?}"
    );
}
