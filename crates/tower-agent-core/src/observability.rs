//! Process-wide observability switches shared by engine crates.
//!
//! These switches are set once by the host's telemetry initializer. They are
//! deliberately simple atomics so hot paths can check them without allocating or
//! depending on the OpenTelemetry SDK.

use std::sync::atomic::{AtomicBool, Ordering};

static CONTENT_CAPTURE: AtomicBool = AtomicBool::new(false);

/// Enable/disable prompt/tool-content capture. Off by default.
pub fn set_content_capture(enabled: bool) {
    CONTENT_CAPTURE.store(enabled, Ordering::Relaxed);
}

/// Whether content capture is enabled.
#[must_use]
pub fn content_capture() -> bool {
    CONTENT_CAPTURE.load(Ordering::Relaxed)
}
