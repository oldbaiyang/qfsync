//! 同步历史记录持久化。
//!
//! 每次同步（手动或自动）结束后写入一条记录到 `app_data_dir/sync_history.json`，
//! 记录同步时间、任务与目录、方向、触发方式、总体状态以及逐文件变更明细。
//! 最多保留最近 [`MAX_HISTORY_ENTRIES`] 条，最新的排在最前面。

use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::error::{AppError, AppResult};
use crate::sync::engine::{SyncDirection, SyncReport};

/// 最多保留的历史记录条数（超出时丢弃最旧的）。
pub const MAX_HISTORY_ENTRIES: usize = 200;

/// 单条文件变更明细。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncHistoryFile {
    /// 相对同步根目录的路径
    pub path: String,
    /// 是否为目录
    #[serde(default)]
    pub is_dir: bool,
    /// 动作代码：upload / download / delete_remote / delete_local /
    /// mkdir_remote / mkdir_local / conflict_keep_local / conflict_keep_remote / conflict_skip
    pub action: String,
    /// 结果：success / failed / skipped
    pub status: String,
    /// 文件大小（字节，目录为 0）
    #[serde(default)]
    pub size: u64,
    /// 失败原因（仅失败时有值）
    #[serde(default)]
    pub error: Option<String>,
}

/// 一次同步的完整历史记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncHistoryEntry {
    /// 记录 ID
    pub id: String,
    /// 任务 ID（任务可能已被删除，仅作关联用）
    pub task_id: String,
    /// 任务名称
    pub task_name: String,
    /// 本地目录绝对路径
    pub local_path: String,
    /// 网盘目录相对路径（空串表示网盘根目录）
    #[serde(default)]
    pub remote_path: String,
    /// 同步方向
    pub direction: SyncDirection,
    /// 触发方式：manual / auto
    pub trigger: String,
    /// 开始时间（Unix 秒）
    pub started_at: i64,
    /// 结束时间（Unix 秒）
    pub finished_at: i64,
    /// 总体状态：success（全部成功）/ partial（部分失败）/ failed（失败）/
    /// cancelled（用户暂停）
    pub status: String,
    #[serde(default)]
    pub uploaded: u64,
    #[serde(default)]
    pub downloaded: u64,
    #[serde(default)]
    pub deleted: u64,
    #[serde(default)]
    pub skipped: u64,
    #[serde(default)]
    pub conflicts: u64,
    #[serde(default)]
    pub failed: u64,
    /// 结果摘要（与任务卡片显示一致）
    #[serde(default)]
    pub summary: String,
    /// 错误信息（失败 / 暂停时）
    #[serde(default)]
    pub error: Option<String>,
    /// 本次同步实际发生变更（含失败与冲突跳过）的文件/目录明细
    #[serde(default)]
    pub files: Vec<SyncHistoryFile>,
}

/// `sync_history.json` 文件内容。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct HistoryFile {
    #[serde(default)]
    entries: Vec<SyncHistoryEntry>,
}

impl SyncHistoryEntry {
    /// 根据任务信息、时间范围与执行结果构造历史记录。
    ///
    /// - `report` 为 `Ok` 时按计数推导状态：无失败为 `success`；有失败且存在成功
    ///   变更（上传/下载/删除/跳过）为 `partial`；否则为 `failed`。
    /// - `cancelled` 为 true 时状态为 `cancelled`。
    /// - `error` 为执行失败（或暂停）的错误信息。
    #[allow(clippy::too_many_arguments)]
    pub fn from_result(
        task_id: &str,
        task_name: &str,
        local_path: &str,
        remote_path: &str,
        direction: SyncDirection,
        trigger: &str,
        started_at: i64,
        finished_at: i64,
        report: Option<&SyncReport>,
        cancelled: bool,
        error: Option<String>,
    ) -> Self {
        let mut entry = Self {
            id: uuid::Uuid::new_v4().to_string(),
            task_id: task_id.to_string(),
            task_name: task_name.to_string(),
            local_path: local_path.to_string(),
            remote_path: remote_path.to_string(),
            direction,
            trigger: trigger.to_string(),
            started_at,
            finished_at: finished_at.max(started_at),
            status: "failed".to_string(),
            uploaded: 0,
            downloaded: 0,
            deleted: 0,
            skipped: 0,
            conflicts: 0,
            failed: 0,
            summary: String::new(),
            error: error.clone(),
            files: Vec::new(),
        };

        match report {
            Some(r) => {
                entry.uploaded = r.uploaded;
                entry.downloaded = r.downloaded;
                entry.deleted = r.deleted;
                entry.skipped = r.skipped;
                entry.conflicts = r.conflicts;
                entry.failed = r.failed;
                entry.summary = format!(
                    "上传 {}，下载 {}，删除 {}，跳过 {}，冲突 {}，失败 {}",
                    r.uploaded, r.downloaded, r.deleted, r.skipped, r.conflicts, r.failed
                );
                entry.status = if r.failed == 0 {
                    "success".to_string()
                } else if r.uploaded + r.downloaded + r.deleted + r.skipped > 0 {
                    "partial".to_string()
                } else {
                    "failed".to_string()
                };
                entry.files = r
                    .changes
                    .iter()
                    .map(|c| SyncHistoryFile {
                        path: c.path.clone(),
                        is_dir: c.is_dir,
                        action: c.action.clone(),
                        status: c.status.clone(),
                        size: c.size,
                        error: c.error.clone(),
                    })
                    .collect();
            }
            None => {
                if cancelled {
                    entry.status = "cancelled".to_string();
                    entry.summary = "已暂停".to_string();
                    entry.error = Some(error.unwrap_or_else(|| "同步已暂停".to_string()));
                } else {
                    entry.status = "failed".to_string();
                    entry.summary = format!(
                        "失败: {}",
                        error.clone().unwrap_or_else(|| "未知错误".to_string())
                    );
                    entry.error = error;
                }
            }
        }
        entry
    }
}

/// 同步历史存储（`app_data_dir/sync_history.json`）。
pub struct HistoryStore {
    path: PathBuf,
    lock: Mutex<()>,
}

impl HistoryStore {
    pub fn new(app_data_dir: PathBuf) -> Self {
        Self {
            path: app_data_dir.join("sync_history.json"),
            lock: Mutex::new(()),
        }
    }

    fn load_unlocked(&self) -> HistoryFile {
        if !self.path.exists() {
            return HistoryFile::default();
        }
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save_unlocked(&self, file: &HistoryFile) -> AppResult<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(AppError::Io)?;
        }
        let content = serde_json::to_string(file).map_err(AppError::Json)?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, content).map_err(AppError::Io)?;
        std::fs::rename(&tmp, &self.path).map_err(AppError::Io)?;
        Ok(())
    }

    /// 追加一条记录（插入最前面），超过上限时丢弃最旧的记录。
    pub fn add(&self, entry: SyncHistoryEntry) -> AppResult<()> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut file = self.load_unlocked();
        file.entries.insert(0, entry);
        if file.entries.len() > MAX_HISTORY_ENTRIES {
            file.entries.truncate(MAX_HISTORY_ENTRIES);
        }
        self.save_unlocked(&file)
    }

    /// 列出历史记录（最新在前），可按任务过滤并限制条数。
    pub fn list(&self, task_id: Option<&str>, limit: Option<usize>) -> Vec<SyncHistoryEntry> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let file = self.load_unlocked();
        let mut entries: Vec<SyncHistoryEntry> = file
            .entries
            .into_iter()
            .filter(|e| match task_id {
                Some(id) if !id.is_empty() => e.task_id == id,
                _ => true,
            })
            .collect();
        if let Some(limit) = limit {
            entries.truncate(limit);
        }
        entries
    }

    /// 清空全部历史记录。
    pub fn clear(&self) -> AppResult<()> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.save_unlocked(&HistoryFile::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> (HistoryStore, PathBuf) {
        let dir = std::env::temp_dir().join(format!("qfsync-history-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        (HistoryStore::new(dir.clone()), dir)
    }

    fn entry(task_id: &str, started_at: i64) -> SyncHistoryEntry {
        SyncHistoryEntry::from_result(
            task_id,
            "任务",
            "/tmp/local",
            "backup",
            SyncDirection::LocalToRemote,
            "manual",
            started_at,
            started_at + 5,
            None,
            false,
            Some("boom".to_string()),
        )
    }

    fn report_with_changes() -> SyncReport {
        SyncReport {
            uploaded: 1,
            downloaded: 0,
            deleted: 1,
            skipped: 2,
            conflicts: 0,
            failed: 0,
            errors: Vec::new(),
            local_writes: Vec::new(),
            changes: vec![
                crate::sync::engine::SyncFileChange {
                    path: "a.txt".to_string(),
                    is_dir: false,
                    action: "upload".to_string(),
                    status: "success".to_string(),
                    size: 10,
                    error: None,
                },
                crate::sync::engine::SyncFileChange {
                    path: "old.txt".to_string(),
                    is_dir: false,
                    action: "delete_remote".to_string(),
                    status: "success".to_string(),
                    size: 0,
                    error: None,
                },
            ],
        }
    }

    #[test]
    fn test_add_orders_newest_first_and_filters() {
        let (store, dir) = temp_store();
        store.add(entry("t1", 100)).unwrap();
        store.add(entry("t2", 200)).unwrap();
        store.add(entry("t1", 300)).unwrap();

        let all = store.list(None, None);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].started_at, 300);
        assert_eq!(all[2].started_at, 100);

        let t1 = store.list(Some("t1"), None);
        assert_eq!(t1.len(), 2);
        assert!(t1.iter().all(|e| e.task_id == "t1"));

        let limited = store.list(None, Some(2));
        assert_eq!(limited.len(), 2);

        // 清空
        store.clear().unwrap();
        assert!(store.list(None, None).is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_capacity_limit() {
        let (store, dir) = temp_store();
        for i in 0..(MAX_HISTORY_ENTRIES + 5) {
            store.add(entry("t", i as i64)).unwrap();
        }
        let all = store.list(None, None);
        assert_eq!(all.len(), MAX_HISTORY_ENTRIES);
        // 最新的保留、最旧的被丢弃
        assert_eq!(all[0].started_at, (MAX_HISTORY_ENTRIES + 4) as i64);
        assert_eq!(all.last().unwrap().started_at, 5);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_from_result_status_and_files() {
        let report = report_with_changes();
        let ok = SyncHistoryEntry::from_result(
            "t1",
            "备份",
            "/tmp/a",
            "",
            SyncDirection::Bidirectional,
            "auto",
            10,
            20,
            Some(&report),
            false,
            None,
        );
        assert_eq!(ok.status, "success");
        assert_eq!(ok.files.len(), 2);
        assert_eq!(ok.files[0].path, "a.txt");
        assert_eq!(ok.files[0].action, "upload");
        assert_eq!(ok.files[1].action, "delete_remote");
        assert!(ok.summary.contains("上传 1"));
        assert_eq!(ok.trigger, "auto");
        assert_eq!(ok.finished_at, 20);

        let mut partial_report = report.clone();
        partial_report.failed = 1;
        let partial = SyncHistoryEntry::from_result(
            "t1", "备份", "/tmp/a", "", SyncDirection::LocalToRemote, "manual", 10, 20,
            Some(&partial_report), false, None,
        );
        assert_eq!(partial.status, "partial");

        let mut failed_report = report.clone();
        failed_report.uploaded = 0;
        failed_report.deleted = 0;
        failed_report.skipped = 0;
        failed_report.failed = 2;
        let failed = SyncHistoryEntry::from_result(
            "t1", "备份", "/tmp/a", "", SyncDirection::LocalToRemote, "manual", 10, 20,
            Some(&failed_report), false, None,
        );
        assert_eq!(failed.status, "failed");

        let cancelled = SyncHistoryEntry::from_result(
            "t1", "备份", "/tmp/a", "", SyncDirection::LocalToRemote, "manual", 10, 20,
            None, true, Some("同步已暂停".to_string()),
        );
        assert_eq!(cancelled.status, "cancelled");
        assert_eq!(cancelled.summary, "已暂停");
        assert!(cancelled.files.is_empty());

        let errored = SyncHistoryEntry::from_result(
            "t1", "备份", "/tmp/a", "", SyncDirection::LocalToRemote, "manual", 10, 20,
            None, false, Some("网络错误".to_string()),
        );
        assert_eq!(errored.status, "failed");
        assert!(errored.summary.contains("网络错误"));
    }

    #[test]
    fn test_persistence_across_store_instances() {
        let (store, dir) = temp_store();
        store.add(entry("t1", 100)).unwrap();
        let reloaded = HistoryStore::new(dir.clone());
        let all = reloaded.list(None, None);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].task_id, "t1");
        std::fs::remove_dir_all(&dir).ok();
    }
}
