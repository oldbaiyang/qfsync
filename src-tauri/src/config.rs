//! 配置与登录态持久化。
//!
//! 将 [`TokenSet`] 持久化到应用数据目录下的 `config.json`，
//! 实现「记住登录」：应用重启后自动加载，避免重复扫码。

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::error::{AppError, AppResult};
use crate::pan115::TokenSet;

/// 持久化的应用配置。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppConfig {
    /// 115 登录态（None 表示未登录）
    pub token: Option<TokenSet>,
}

/// 配置存储，负责读写磁盘文件。
pub struct ConfigStore {
    path: PathBuf,
}

impl ConfigStore {
    /// 从应用数据目录创建存储（文件可能尚不存在）。
    pub fn new(app_data_dir: PathBuf) -> Self {
        Self {
            path: app_data_dir.join("config.json"),
        }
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
