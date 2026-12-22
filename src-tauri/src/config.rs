//! 配置与登录态持久化。
//!
//! 将 [`TokenSet`] 持久化到应用数据目录下的 `config.json`，
//! 实现「记住登录」：应用重启后自动加载，避免重复扫码。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::error::{AppError, AppResult};
use crate::pan115::TokenSet;
use crate::sync::engine::{ConflictStrategy, SyncDirection};

/// 持久化的应用配置。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppConfig {
    /// 115 登录态（None 表示未登录）
    pub token: Option<TokenSet>,
}

/// 配置存储，负责读写磁盘文件。
pub struct ConfigStore {
    dir: PathBuf,
    path: PathBuf,
}

impl ConfigStore {
    /// 从应用数据目录创建存储（文件可能尚不存在）。
    pub fn new(app_data_dir: PathBuf) -> Self {
        let path = app_data_dir.join("config.json");
        Self {
            dir: app_data_dir,
            path,
        }
    }

    /// 应用数据目录（同步基线等其他持久化文件也放这里）。
    pub fn data_dir(&self) -> PathBuf {
        self.dir.clone()
    }

    /// 读取配置；文件不存在时返回默认空配置。
    pub fn load(&self) -> AppResult<AppConfig> {
        if !self.path.exists() {
            return Ok(AppConfig::default());
        }
        let content = std::fs::read_to_string(&self.path).map_err(AppError::Io)?;
        let config = serde_json::from_str(&content)
            .unwrap_or_else(|_| AppConfig::default());
        Ok(config)
    }

    /// 写入配置（原子写入：先写临时文件再重命名）。
    pub fn save(&self, config: &AppConfig) -> AppResult<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(AppError::Io)?;
        }
        let content = serde_json::to_string_pretty(config).map_err(AppError::Json)?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, content).map_err(AppError::Io)?;
        std::fs::rename(&tmp, &self.path).map_err(AppError::Io)?;
        Ok(())
    }
}

/// 双向同步的基线条目。
///
/// 记录「上一次同步成功时」两端各自的元数据快照，下次同步通过对比当前状态
/// 与基线判断某一侧是「新增 / 修改 / 删除 / 未变化」，从而正确传播删除并
/// 识别双端同时修改的冲突。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineEntry {
    /// 是否为目录（目录只关心是否存在，不关心时间）
    pub is_dir: bool,
    /// 本地文件大小（字节），目录为 0
    pub local_size: u64,
    /// 本地修改时间（Unix 秒）
    pub local_mtime: i64,
    /// 远端文件大小（字节），目录为 0
    pub remote_size: u64,
    /// 远端修改时间（Unix 秒）
    pub remote_mtime: i64,
}

/// 同步状态文件内容：按「本地目录|网盘目录」分组保存基线。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncStateFile {
    #[serde(default)]
    pub pairs: HashMap<String, HashMap<String, BaselineEntry>>,
}

/// 同步基线存储（`app_data_dir/sync_state.json`）。
///
/// 每个「本地目录 + 网盘目录」组合对应一份独立的基线，互不干扰。
pub struct SyncStateStore {
    path: PathBuf,
}

impl SyncStateStore {
    pub fn new(app_data_dir: PathBuf) -> Self {
        Self {
            path: app_data_dir.join("sync_state.json"),
        }
    }

    fn load(&self) -> SyncStateFile {
        if !self.path.exists() {
            return SyncStateFile::default();
        }
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save(&self, file: &SyncStateFile) -> AppResult<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(AppError::Io)?;
        }
        let content = serde_json::to_string_pretty(file).map_err(AppError::Json)?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, content).map_err(AppError::Io)?;
        std::fs::rename(&tmp, &self.path).map_err(AppError::Io)?;
        Ok(())
    }

    /// 读取指定同步对的基线（不存在时返回空表）。
    pub fn load_pair(&self, key: &str) -> HashMap<String, BaselineEntry> {
        self.load().pairs.get(key).cloned().unwrap_or_default()
    }

    /// 覆盖保存指定同步对的基线。
    pub fn save_pair(
        &self,
        key: &str,
        entries: &HashMap<String, BaselineEntry>,
    ) -> AppResult<()> {
        let mut file = self.load();
        file.pairs.insert(key.to_string(), entries.clone());
        self.save(&file)
    }
}

fn default_direction() -> SyncDirection {
    SyncDirection::LocalToRemote
}

fn default_strategy() -> ConflictStrategy {
    ConflictStrategy::NewerWins
}

fn default_debounce() -> u64 {
    3
}

/// 持久化的同步任务配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncTask {
    /// 任务 ID（新建时为空字符串，保存时生成 UUID）
    #[serde(default)]
    pub id: String,
    /// 任务名称（为空时保存阶段用本地目录名补全）
    #[serde(default)]
    pub name: String,
    /// 本地目录绝对路径
    pub local_path: String,
    /// 网盘目录相对路径（空串表示网盘根目录）
    #[serde(default)]
    pub remote_path: String,
    /// 同步方向
    #[serde(default = "default_direction")]
    pub direction: SyncDirection,
    /// 冲突处理策略（仅双向同步生效）
    #[serde(default = "default_strategy")]
    pub conflict_strategy: ConflictStrategy,
    /// 是否开启本地目录监听自动同步
    #[serde(default)]
    pub auto_sync: bool,
    /// 自动同步防抖秒数（2~30）
    #[serde(default = "default_debounce")]
    pub debounce_seconds: u64,
    /// 排除的子目录（相对本地同步根目录的路径，如 "node_modules"、"a/b"）
    #[serde(default)]
    pub excludes: Vec<String>,
    /// 上次同步完成时间（Unix 秒）
    #[serde(default)]
    pub last_sync_at: Option<i64>,
    /// 上次同步结果摘要
    #[serde(default)]
    pub last_result: Option<String>,
}

impl SyncTask {
    /// 用于前端展示与监听器比对的配置指纹（忽略 id 与同步结果字段）。
    pub fn watch_key(&self) -> (String, u64, Vec<String>) {
        let mut excludes: Vec<String> = self.excludes.clone();
        excludes.sort();
        (self.local_path.clone(), self.debounce_seconds, excludes)
    }

    /// 是否允许开启自动同步：网盘 → 本地方向监听本地没有意义。
    pub fn auto_sync_allowed(&self) -> bool {
        self.direction != SyncDirection::RemoteToLocal
    }
}

/// `tasks.json` 文件内容。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TasksFile {
    #[serde(default)]
    pub tasks: Vec<SyncTask>,
    #[serde(default)]
    pub active_task_id: Option<String>,
}

/// 同步任务存储（`app_data_dir/tasks.json`）。
pub struct TaskStore {
    path: PathBuf,
    lock: Mutex<()>,
}

impl TaskStore {
    pub fn new(app_data_dir: PathBuf) -> Self {
        Self {
            path: app_data_dir.join("tasks.json"),
            lock: Mutex::new(()),
        }
    }

    fn load_unlocked(&self) -> TasksFile {
        if !self.path.exists() {
            return TasksFile::default();
        }
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save_unlocked(&self, file: &TasksFile) -> AppResult<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(AppError::Io)?;
        }
        let content = serde_json::to_string_pretty(file).map_err(AppError::Json)?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, content).map_err(AppError::Io)?;
        std::fs::rename(&tmp, &self.path).map_err(AppError::Io)?;
        Ok(())
    }

    /// 读取全部任务与当前选中任务。
    pub fn load(&self) -> TasksFile {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.load_unlocked()
    }

    /// 查询单个任务。
    pub fn get(&self, id: &str) -> Option<SyncTask> {
        self.load().tasks.into_iter().find(|t| t.id == id)
    }

    /// 新增或更新任务，并把它设为当前任务。
    pub fn upsert(&self, mut task: SyncTask) -> AppResult<SyncTask> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut file = self.load_unlocked();
        if task.id.trim().is_empty() {
            task.id = uuid::Uuid::new_v4().to_string();
        }
        match file.tasks.iter_mut().find(|t| t.id == task.id) {
            Some(existing) => *existing = task.clone(),
            None => file.tasks.push(task.clone()),
        }
        file.active_task_id = Some(task.id.clone());
        self.save_unlocked(&file)?;
        Ok(task)
    }

    /// 删除任务；若删除的是当前任务则清空 active_task_id。
    pub fn delete(&self, id: &str) -> AppResult<()> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut file = self.load_unlocked();
        file.tasks.retain(|t| t.id != id);
        if file.active_task_id.as_deref() == Some(id) {
            file.active_task_id = None;
        }
        self.save_unlocked(&file)
    }

    /// 记录任务上次同步结果。
    pub fn update_result(
        &self,
        id: &str,
        last_sync_at: Option<i64>,
        last_result: Option<String>,
    ) -> AppResult<()> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut file = self.load_unlocked();
        if let Some(t) = file.tasks.iter_mut().find(|t| t.id == id) {
            t.last_sync_at = last_sync_at;
            t.last_result = last_result;
        }
        self.save_unlocked(&file)
    }

    /// 设置当前选中任务。
    pub fn set_active(&self, id: Option<String>) -> AppResult<()> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut file = self.load_unlocked();
        file.active_task_id = id.filter(|id| file.tasks.iter().any(|t| &t.id == id));
        self.save_unlocked(&file)
    }
}

#[cfg(test)]
mod task_tests {
    use super::*;

    fn temp_store() -> (TaskStore, PathBuf) {
        let dir = std::env::temp_dir().join(format!("qfsync-tasks-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        (TaskStore::new(dir.clone()), dir)
    }

    fn sample_task(local: &str) -> SyncTask {
        SyncTask {
            id: String::new(),
            name: String::new(),
            local_path: local.to_string(),
            remote_path: "a/b".to_string(),
            direction: SyncDirection::Bidirectional,
            conflict_strategy: ConflictStrategy::LocalWins,
            auto_sync: true,
            debounce_seconds: 5,
            excludes: vec!["node_modules".to_string()],
            last_sync_at: None,
            last_result: None,
        }
    }

    #[test]
    fn test_task_store_crud() {
        let (store, dir) = temp_store();
        assert!(store.load().tasks.is_empty());

        let saved = store.upsert(sample_task("/tmp/x")).unwrap();
        assert!(!saved.id.is_empty());
        let file = store.load();
        assert_eq!(file.tasks.len(), 1);
        assert_eq!(file.active_task_id.as_deref(), Some(saved.id.as_str()));

        // 更新同一任务不新增
        let mut updated = saved.clone();
        updated.auto_sync = false;
        updated.last_result = Some("上传 1".to_string());
        let saved2 = store.upsert(updated).unwrap();
        assert_eq!(saved2.id, saved.id);
        let file = store.load();
        assert_eq!(file.tasks.len(), 1);
        assert!(!file.tasks[0].auto_sync);

        // 更新结果
        store
            .update_result(&saved.id, Some(123), Some("删除 2".to_string()))
            .unwrap();
        let got = store.get(&saved.id).unwrap();
        assert_eq!(got.last_sync_at, Some(123));
        assert_eq!(got.last_result.as_deref(), Some("删除 2"));

        // 删除
        store.delete(&saved.id).unwrap();
        assert!(store.load().tasks.is_empty());
        assert!(store.load().active_task_id.is_none());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_task_serde_roundtrip() {
        let t = sample_task("/tmp/y");
        let json = serde_json::to_string(&t).unwrap();
        assert!(json.contains("\"direction\":\"bidirectional\""));
        assert!(json.contains("\"conflict_strategy\":\"local_wins\""));
        let back: SyncTask = serde_json::from_str(&json).unwrap();
        assert_eq!(back, t);
    }

    #[test]
    fn test_watch_key_includes_excludes() {
        let a = sample_task("/tmp/w");
        let mut b = a.clone();
        assert_eq!(a.watch_key(), b.watch_key());
        b.excludes.push("dist".to_string());
        assert_ne!(a.watch_key(), b.watch_key());
        // 顺序不同视为同一配置
        let mut c = a.clone();
        c.excludes = vec!["dist".to_string(), "node_modules".to_string()];
        assert_eq!(b.watch_key(), c.watch_key());
    }

    #[test]
    fn test_excludes_default_empty_when_missing_in_json() {
        let json = concat!(
            "{\"id\":\"x\",\"name\":\"n\",\"local_path\":\"/tmp\",",
            "\"remote_path\":\"\",\"direction\":\"local_to_remote\"}"
        );
        let t: SyncTask = serde_json::from_str(json).unwrap();
        assert!(t.excludes.is_empty());
    }

    #[test]
    fn test_auto_sync_direction_rule() {
        let mut t = sample_task("/tmp/z");
        assert!(t.auto_sync_allowed());
        t.direction = SyncDirection::RemoteToLocal;
        assert!(!t.auto_sync_allowed());
        t.direction = SyncDirection::LocalToRemote;
        assert!(t.auto_sync_allowed());
    }
}
