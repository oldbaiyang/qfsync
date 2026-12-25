//! 本地文件系统后端。
//!
//! 实现 [`StorageBackend`] trait，作为「本地端」存储。同步引擎将本地目录
//! 视为一个 backend，网盘视为另一个 backend，从而实现双向/单向同步。

use std::path::{Path, PathBuf};

use super::{FileEntry, StorageBackend};
use crate::error::{AppError, AppResult};

/// 本地文件系统后端，`root` 为映射的根目录。
pub struct LocalBackend {
    root: PathBuf,
}

impl LocalBackend {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// 将相对路径解析为根目录下的绝对路径，并做安全检查防止越界。
    ///
    /// - 逐段校验，拒绝 `..` 段，杜绝词法逃逸；
    /// - 根目录先 canonicalize，避免根目录本身含符号链接（如 macOS 的 /tmp、/var）时误判越界；
    /// - 目标不存在时，取最深的已存在祖先做 canonicalize 校验后再拼回剩余段，
    ///   防止通过符号链接目录逃逸出根目录。
    fn resolve(&self, rel: &str) -> AppResult<PathBuf> {
        let canon_root = self.root.canonicalize().map_err(AppError::Io)?;
        let mut target = canon_root.clone();
        for seg in rel.split('/') {
            match seg {
                "" | "." => continue,
                ".." => {
                    return Err(AppError::Other(format!(
                        "路径越界: {rel} 超出本地根目录范围"
                    )))
                }
                other => target.push(other),
            }
        }

        // 找到最深的已存在祖先并规范化
        let mut existing = target.clone();
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        while !existing.exists() {
            match (existing.parent(), existing.file_name()) {
                (Some(parent), Some(name)) => {
                    tail.push(name.to_os_string());
                    existing = parent.to_path_buf();
                }
                _ => break,
            }
        }
        let canon_existing = existing.canonicalize().map_err(AppError::Io)?;
        if !canon_existing.starts_with(&canon_root) {
            return Err(AppError::Other(format!(
                "路径越界: {rel} 超出本地根目录范围"
            )));
        }
        let mut full = canon_existing;
        for seg in tail.into_iter().rev() {
            full.push(seg);
        }
        Ok(full)
    }
}

#[async_trait::async_trait]
impl StorageBackend for LocalBackend {
    async fn list(&self, path: &str) -> AppResult<Vec<FileEntry>> {
        let dir = self.resolve(path)?;
        let mut entries = Vec::new();
        let read = std::fs::read_dir(&dir).map_err(AppError::Io)?;
        for item in read {
            let item = item.map_err(AppError::Io)?;
            let meta = item.metadata().map_err(AppError::Io)?;
            let name = item.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let rel_path = if path.is_empty() {
                name.clone()
            } else {
                format!("{path}/{name}")
            };
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            entries.push(FileEntry {
                id: rel_path.clone(),
                name,
                is_dir: meta.is_dir(),
                size: if meta.is_dir() { 0 } else { meta.len() },
                modified,
            });
        }
        entries.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(entries)
    }

    async fn mkdir(&self, path: &str) -> AppResult<()> {
        let dir = self.resolve(path)?;
        std::fs::create_dir_all(&dir).map_err(AppError::Io)?;
        Ok(())
    }

    async fn upload(
        &self,
        local_path: &Path,
        remote_path: &str,
        on_progress: Option<&crate::backend::ProgressCallback<'_>>,
    ) -> AppResult<()> {
        let dest = self.resolve(remote_path)?;
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(AppError::Io)?;
        }
        let size = std::fs::metadata(local_path).map(|m| m.len()).unwrap_or(0);
        std::fs::copy(local_path, &dest).map_err(AppError::Io)?;
        // 本地复制一次性完成，直接上报 100%
        if let Some(cb) = on_progress {
            cb(size, size);
        }
        Ok(())
    }

    async fn download(
        &self,
        remote_path: &str,
        local_path: &Path,
        on_progress: Option<&crate::backend::ProgressCallback<'_>>,
    ) -> AppResult<()> {
        let src = self.resolve(remote_path)?;
        if let Some(parent) = local_path.parent() {
            std::fs::create_dir_all(parent).map_err(AppError::Io)?;
        }
        let size = std::fs::metadata(&src).map(|m| m.len()).unwrap_or(0);
        std::fs::copy(&src, local_path).map_err(AppError::Io)?;
        if let Some(cb) = on_progress {
            cb(size, size);
        }
        Ok(())
    }

    async fn delete(&self, remote_path: &str) -> AppResult<()> {
        let target = self.resolve(remote_path)?;
        let meta = std::fs::metadata(&target).map_err(AppError::Io)?;
        if meta.is_dir() {
            std::fs::remove_dir_all(&target).map_err(AppError::Io)?;
        } else {
            std::fs::remove_file(&target).map_err(AppError::Io)?;
        }
        Ok(())
    }

    async fn rename(&self, from_path: &str, to_path: &str) -> AppResult<()> {
        let from = self.resolve(from_path)?;
        let to = self.resolve(to_path)?;
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent).map_err(AppError::Io)?;
        }
        std::fs::rename(&from, &to).map_err(AppError::Io)?;
        Ok(())
    }

    fn name(&self) -> &str {
        "local"
    }
}
