//! 同步引擎。
//!
//! 负责对比本地与远端两个 [`StorageBackend`]，执行增量同步。
//! MVP 阶段实现「单向备份」（本地 → 网盘）；双向同步已预留方向参数。

pub mod engine;
pub mod state;

pub use engine::{SyncDirection, SyncEngine, SyncReport};
