//! 内置后端实现。

mod std_fs;
#[cfg(feature = "opendal")]
mod opendal;

pub use std_fs::StdFsBackend;
#[cfg(feature = "opendal")]
pub use opendal::OpenDalBackend;
