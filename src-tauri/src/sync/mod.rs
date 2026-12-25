//! 同步引擎。
//!
//! 负责对比本地与远端两个 [`StorageBackend`]，执行增量同步。
//! 支持「本地 → 网盘」备份、「网盘 → 本地」恢复，以及基于基线的双向同步。

pub mod cancel;
pub mod engine;
pub mod exclude;
pub mod history;
pub mod state;
pub mod watcher;

pub use engine::{SyncEngine, SyncReport};
