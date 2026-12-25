//! 115 网盘的 [`StorageBackend`] 适配器。
//!
//! 115 开放接口以「目录 ID（cid）」为单位，而 [`StorageBackend`] 以「相对路径」为单位。
//! 本适配器负责路径 ↔ cid 的转换，维护一份云端目录结构缓存。

use std::collections::HashMap;
use std::sync::RwLock;

use super::{FileEntry, StorageBackend};
use crate::error::{AppError, AppResult};
use crate::pan115::client::RemoteFile;
use crate::pan115::{Pan115Client, TokenSet};

/// 115 后端。
pub struct Pan115Backend {
    client: Pan115Client,
    /// 路径（如 "a/b"）→ 目录 cid 的缓存
    dir_cache: RwLock<HashMap<String, String>>,
}

impl Pan115Backend {
    pub fn new(token: TokenSet) -> Self {
        let mut cache = HashMap::new();
        cache.insert(String::new(), "0".to_string());
        Self {
            client: Pan115Client::new(token),
            dir_cache: RwLock::new(cache),
        }
    }

    /// 构造并可选地传入 token 刷新回调（用于持久化新 token）。
    pub fn new_with_refresh<F>(token: TokenSet, on_refresh: Option<F>) -> Self
    where
        F: Fn(TokenSet) + Send + Sync + 'static,
    {
        let mut cache = HashMap::new();
        cache.insert(String::new(), "0".to_string());
        let client = match on_refresh {
            Some(cb) => Pan115Client::new(token).with_refresh_callback(cb),
            None => Pan115Client::new(token),
        };
        Self {
            client,
            dir_cache: RwLock::new(cache),
        }
    }

    /// 根据相对路径解析目录 cid（不存在则逐级创建）。
    async fn resolve_dir_cid(&self, path: &str) -> AppResult<String> {
        let path = path.trim_matches('/').to_string();
        if let Some(cid) = self.dir_cache.read().unwrap().get(&path) {
            return Ok(cid.clone());
        }

        let mut current_cid = "0".to_string();
        let mut current_path = String::new();
        if !path.is_empty() {
            for seg in path.split('/') {
                let full = if current_path.is_empty() {
                    seg.to_string()
                } else {
                    format!("{current_path}/{seg}")
                };
                let cid = {
                    if let Some(c) = self.dir_cache.read().unwrap().get(&full) {
                        c.clone()
                    } else {
                        let files = self.client.list_dir(&current_cid).await?;
                        let found = files
                            .iter()
                            .find(|f| f.file_category == "0" && f.name == seg);
                        match found {
                            Some(f) => f.file_id.clone(),
                            None => self.client.mkdir(&current_cid, seg).await?,
                        }
                    }
                };
                self.dir_cache.write().unwrap().insert(full.clone(), cid.clone());
                current_cid = cid;
                current_path = full;
            }
        }
        Ok(current_cid)
    }

    /// 列出远端目录内容，并刷新子目录缓存。
    async fn list_and_cache(&self, path: &str) -> AppResult<Vec<RemoteFile>> {
        let cid = self.resolve_dir_cid(path).await?;
        let files = self.client.list_dir(&cid).await?;
        let trimmed = path.trim_matches('/').to_string();
        let mut cache = self.dir_cache.write().unwrap();
        for f in &files {
            if f.file_category == "0" {
                let full = if trimmed.is_empty() {
                    f.name.clone()
                } else {
                    format!("{trimmed}/{}", f.name)
                };
                cache.insert(full, f.file_id.clone());
            }
        }
        drop(cache);
        Ok(files)
    }
}

#[async_trait::async_trait]
impl StorageBackend for Pan115Backend {
    async fn list(&self, path: &str) -> AppResult<Vec<FileEntry>> {
        let files = self.list_and_cache(path).await?;
        let mut entries = Vec::new();
        for f in files {
            let is_dir = f.file_category == "0";
            let size = f.size.parse::<u64>().unwrap_or(0);
            let modified = f.time.unwrap_or(0);
            entries.push(FileEntry {
                id: f.file_id,
                name: f.name,
                is_dir,
                size,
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
        self.resolve_dir_cid(path).await?;
        Ok(())
    }

    async fn upload(
        &self,
        local_path: &std::path::Path,
        remote_path: &str,
        on_progress: Option<&crate::backend::ProgressCallback<'_>>,
    ) -> AppResult<()> {
        let parent = remote_path.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        let cid = self.resolve_dir_cid(parent).await?;
        self.client.upload(local_path, &cid, on_progress).await?;
        Ok(())
    }

    async fn download(
        &self,
        remote_path: &str,
        local_path: &std::path::Path,
        on_progress: Option<&crate::backend::ProgressCallback<'_>>,
    ) -> AppResult<()> {
        let parent = remote_path.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        let name = remote_path
            .rsplit_once('/')
            .map(|(_, n)| n)
            .unwrap_or(remote_path);

        let files = self.list_and_cache(parent).await?;
        let file = files
            .iter()
            .find(|f| f.file_category != "0" && f.name == name)
            .ok_or_else(|| AppError::Sync(format!("远端文件不存在: {remote_path}")))?;

        let size = file.size.parse::<u64>().unwrap_or(0);
        let version_key = if file.pick_code.is_empty() {
            file.file_id.as_str()
        } else {
            file.pick_code.as_str()
        };
        let url = self.client.download_url(&file.pick_code).await?;
        self.client
            .download_to_file(&url, local_path, size, version_key, on_progress)
            .await
    }

    async fn delete(&self, remote_path: &str) -> AppResult<()> {
        let parent = remote_path.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        let name = remote_path
            .rsplit_once('/')
            .map(|(_, n)| n)
            .unwrap_or(remote_path);

        let files = self.list_and_cache(parent).await?;
        let file = files
            .iter()
            .find(|f| f.name == name)
            .ok_or_else(|| AppError::Sync(format!("远端条目不存在: {remote_path}")))?;

        // 115 删除接口需要 parent_id（条目所在父目录的 cid）
        let parent_cid = self.resolve_dir_cid(parent).await?;
        self.client
            .delete(&file.file_id, &parent_cid, file.file_category == "0")
            .await?;
        let trimmed = remote_path.trim_matches('/').to_string();
        self.dir_cache.write().unwrap().remove(&trimmed);
        Ok(())
    }

    async fn rename(&self, from_path: &str, to_path: &str) -> AppResult<()> {
        let from_parent = from_path.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        let from_name = from_path
            .rsplit_once('/')
            .map(|(_, n)| n)
            .unwrap_or(from_path);
        let to_parent = to_path.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        let to_name = to_path.rsplit_once('/').map(|(_, n)| n).unwrap_or(to_path);

        let files = self.list_and_cache(from_parent).await?;
        let file = files
            .iter()
            .find(|f| f.name == from_name)
            .ok_or_else(|| AppError::Sync(format!("远端条目不存在: {from_path}")))?;

        let to_cid = self.resolve_dir_cid(to_parent).await?;
        self.client.rename(&file.file_id, &to_cid, to_name).await?;
        Ok(())
    }

    fn name(&self) -> &str {
        "pan115"
    }
}
