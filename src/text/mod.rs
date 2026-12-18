//! Text storage: original bytes, line index, snapshots, documents.

use std::sync::Arc;

pub mod document;
pub mod line_index;
#[allow(clippy::module_inception)]
pub mod text;

pub use line_index::{LineIndex, CHECKPOINT_EVERY};

/// The original file bytes (an mmap or an owned buffer), shared across threads.
pub type OrigBytes = Arc<dyn AsRef<[u8]> + Send + Sync>;
