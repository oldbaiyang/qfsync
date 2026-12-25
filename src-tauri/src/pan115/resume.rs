//! 上传分片断点续传状态持久化。
//!
//! 大文件走 OSS 分片上传时，把 `uploadId`、已完成分片（ETag）以及
//! 115 的 callback 信息写入应用数据目录；中断后再次上传同一文件时，
//! 先向 OSS 查询已上传分片，跳过它们，只补缺失分片。

use std::path::PathBuf;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

use crate::error::{AppError, AppResult};

static RESUME_DIR: OnceLock<PathBuf> = OnceLock::new();

/// 设置断点续传状态目录（应用启动时调用一次）。
pub fn set_resume_dir(dir: PathBuf) {
    let _ = RESUME_DIR.set(dir);
}

fn resume_dir() -> PathBuf {
    RESUME_DIR
        .get()
        .cloned()
        .unwrap_or_else(|| std::env::temp_dir().join("qfsync-upload-resume"))
}

/// 已完成分片记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PartRecord {
    pub part_number: i32,
    pub etag: String,
    pub size: u64,
}

/// 一次分片上传的断点状态。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MultipartState {
    pub version: u32,
    pub bucket: String,
    pub object: String,
    pub callback: String,
    pub callback_var: String,
    pub upload_id: String,
    pub part_size: u64,
    pub file_size: u64,
    pub file_mtime_ns: u64,
    pub cid: String,
    pub file_name: String,
    pub parts: Vec<PartRecord>,
    pub created_at: i64,
}

/// 生成断点状态的键：同一目标目录 + 文件名 + 大小 + 修改时间。
pub fn key(cid: &str, file_name: &str, file_size: u64, file_mtime_ns: u64) -> String {
    let mut h = Sha1::new();
    h.update(cid.as_bytes());
    h.update([0u8]);
    h.update(file_name.as_bytes());
    h.update([0u8]);
    h.update(file_size.to_le_bytes());
    h.update(file_mtime_ns.to_le_bytes());
    hex::encode(h.finalize())
}

fn state_path(key: &str) -> PathBuf {
    resume_dir().join(format!("{key}.json"))
}

/// 读取断点状态（损坏或不存在返回 None）。
pub fn load(key: &str) -> Option<MultipartState> {
    let content = std::fs::read_to_string(state_path(key)).ok()?;
    serde_json::from_str(&content).ok()
}

/// 保存断点状态（原子写入）。
pub fn save(key: &str, state: &MultipartState) -> AppResult<()> {
    let dir = resume_dir();
    std::fs::create_dir_all(&dir).map_err(AppError::Io)?;
    let path = state_path(key);
    let tmp = path.with_extension("json.tmp");
    let content = serde_json::to_string_pretty(state).map_err(AppError::Json)?;
    std::fs::write(&tmp, content).map_err(AppError::Io)?;
    std::fs::rename(&tmp, &path).map_err(AppError::Io)?;
    Ok(())
}

/// 删除断点状态。
pub fn remove(key: &str) {
    let _ = std::fs::remove_file(state_path(key));
}

/// 清理超过 `days` 天未更新的断点状态，避免目录无限增长。
pub fn cleanup_old(days: u64) {
    let Ok(entries) = std::fs::read_dir(resume_dir()) else {
        return;
    };
    let Some(cutoff) = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(days * 24 * 3600))
    else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            if let Ok(modified) = meta.modified() {
                if modified < cutoff {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_key_stable_and_sensitive() {
        let a = key("100", "a.bin", 1000, 123);
        let b = key("100", "a.bin", 1000, 123);
        let c = key("100", "a.bin", 1000, 124);
        let d = key("101", "a.bin", 1000, 123);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
        assert_eq!(a.len(), 40);
    }
}
