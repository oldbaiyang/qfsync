//! 应用状态管理。
//!
//! 持有登录态 token、配置存储等全局可变状态，供 Tauri command 访问。

use std::sync::{Arc, Mutex};

use crate::config::{AppConfig, ConfigStore, SyncStateStore, TaskStore};
use crate::sync::history::HistoryStore;
use crate::error::AppResult;
use crate::pan115::TokenSet;
use crate::sync::watcher::WatcherManager;

/// 应用全局状态。
pub struct AppState {
    /// 当前 115 登录态（None 表示未登录）
    pub token: Mutex<Option<TokenSet>>,
    /// 配置存储（用于持久化登录态）
    pub config: ConfigStore,
    /// 双向同步基线存储
    pub sync_state: Arc<SyncStateStore>,
    /// 同步任务存储
    pub tasks: TaskStore,
    /// 同步历史记录存储
    pub history: HistoryStore,
    /// 本地目录监听与自动同步管理
    pub watchers: WatcherManager,
}

impl AppState {
    pub fn new(config: ConfigStore, watchers: WatcherManager) -> Self {
        let sync_state = Arc::new(SyncStateStore::new(config.data_dir()));
        let tasks = TaskStore::new(config.data_dir());
        let history = HistoryStore::new(config.data_dir());
        Self {
            token: Mutex::new(None),
            config,
            sync_state,
            tasks,
            history,
            watchers,
        }
    }

    /// 获取当前登录态（克隆）。
    pub fn get_token(&self) -> Option<TokenSet> {
        self.token.lock().ok()?.clone()
    }

    /// 保存登录态到内存并持久化到磁盘。
    pub fn set_token(&self, token: TokenSet) -> AppResult<()> {
        if let Ok(mut t) = self.token.lock() {
            *t = Some(token.clone());
        }
        // 持久化
        let mut config = self.config.load().unwrap_or_default();
        config.token = Some(token);
        self.config.save(&config)?;
        Ok(())
    }

    /// 清除登录态（内存 + 磁盘）。
    pub fn clear_token(&self) -> AppResult<()> {
        if let Ok(mut t) = self.token.lock() {
            *t = None;
        }
        let mut config = self.config.load().unwrap_or_default();
        config.token = None;
        self.config.save(&config)?;
        Ok(())
    }

    /// 从磁盘加载登录态（应用启动时调用）。
    pub fn load_from_disk(&self) {
        if let Ok(config) = self.config.load() {
            if let Some(token) = config.token {
                if let Ok(mut t) = self.token.lock() {
                    *t = Some(token);
                }
            }
        }
    }
}

// AppConfig 的引用避免未使用告警（ConfigStore::load 已返回它）。
#[allow(unused)]
fn _unused(_: AppConfig) {}
