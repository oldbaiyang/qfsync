//! 同步引擎核心逻辑。

use std::collections::HashMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::backend::StorageBackend;
use crate::error::{AppError, AppResult};

/// 同步方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncDirection {
    /// 单向：本地 → 网盘（备份）
    LocalToRemote,
    /// 单向：网盘 → 本地（恢复）
    RemoteToLocal,
    /// 双向同步（预留，MVP 暂不启用）
    Bidirectional,
}

/// 同步进度事件，通过回调/事件推送给前端。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncProgress {
    /// 当前处理的相对路径
    pub current_path: String,
    /// 已完成文件数
    pub done: u64,
    /// 总文件数
    pub total: u64,
    /// 动作描述（如 "上传" / "跳过"）
    pub action: String,
    /// 当前文件已传输字节数（文件级进度，无则为 0）
    pub transferred: u64,
    /// 当前文件总字节数（文件级进度，无则为 0）
    pub file_size: u64,
}

/// 同步结果报告。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncReport {
    /// 上传/复制的文件数
    pub uploaded: u64,
    /// 下载/还原的文件数
    pub downloaded: u64,
    /// 删除的文件数
    pub deleted: u64,
    /// 跳过的文件数（未变化）
    pub skipped: u64,
    /// 出错的文件数
    pub failed: u64,
    /// 错误明细
    pub errors: Vec<String>,
}

/// 同步引擎。
pub struct SyncEngine {
    /// 本地后端
    local: Arc<dyn StorageBackend>,
    /// 远端后端
    remote: Arc<dyn StorageBackend>,
    /// 本地根目录路径（用于上传时拼出真实文件路径）
    local_root: Option<std::path::PathBuf>,
    /// 远端目标目录（相对路径，空串表示网盘根目录）
    remote_root: String,
}

impl SyncEngine {
    pub fn new(local: Arc<dyn StorageBackend>, remote: Arc<dyn StorageBackend>) -> Self {
        Self {
            local,
            remote,
            local_root: None,
            remote_root: String::new(),
        }
    }

    /// 返回构造器。
    pub fn builder() -> SyncEngineBuilder {
        SyncEngineBuilder::new()
    }

    /// 将「相对本地根目录的路径」映射为「相对远端根目录的路径」。
    fn to_remote_path(&self, rel: &str) -> String {
        if self.remote_root.is_empty() {
            rel.to_string()
        } else {
            format!("{}/{}", self.remote_root.trim_matches('/'), rel)
        }
    }

    /// 递归收集某后端目录树为「相对路径 → FileEntry」的扁平映射。
    async fn collect_tree(
        &self,
        backend: &Arc<dyn StorageBackend>,
        path: &str,
        map: &mut HashMap<String, crate::backend::FileEntry>,
    ) -> AppResult<()> {
        let entries = backend.list(path).await?;
        for entry in entries {
            let rel = if path.is_empty() {
                entry.name.clone()
            } else {
                format!("{path}/{}", entry.name)
            };
            if entry.is_dir {
                map.insert(rel.clone(), entry);
                Box::pin(self.collect_tree(backend, &rel, map)).await?;
            } else {
                map.insert(rel, entry);
            }
        }
        Ok(())
    }

    /// 执行单向同步。
    ///
    /// `on_progress` 为进度回调（每处理一个文件调用一次）。
    pub async fn run<F>(
        &self,
        direction: SyncDirection,
        on_progress: F,
    ) -> AppResult<SyncReport>
    where
        F: Fn(SyncProgress) + Send + Sync + 'static,
    {
        let cb = Arc::new(on_progress);
        match direction {
            SyncDirection::LocalToRemote => {
                self.run_local_to_remote(cb).await
            }
            SyncDirection::RemoteToLocal => {
                self.run_remote_to_local(cb).await
            }
            SyncDirection::Bidirectional => {
                // MVP 暂未实现双向，先按本地→远端处理并提示
                Err(AppError::Sync(
                    "双向同步尚未实现，请使用单向备份模式".to_string(),
                ))
            }
        }
    }

    /// 本地 → 网盘：把本地新增/变更的文件上传到远端，删除远端多余文件。
    async fn run_local_to_remote<F>(&self, on_progress: Arc<F>) -> AppResult<SyncReport>
    where
        F: Fn(SyncProgress) + Send + Sync + 'static,
    {
        let mut local_tree = HashMap::new();
        let mut remote_tree = HashMap::new();
        self.collect_tree(&self.local, "", &mut local_tree).await?;
        // 远端树：从 remote_root 收集，key 存相对 remote_root 的路径
        self.collect_tree(&self.remote, &self.remote_root, &mut remote_tree)
            .await?;
        // 去掉 remote_root 前缀，使 key 与本地树（相对 local root）对齐
        if !self.remote_root.is_empty() {
            let prefix = format!("{}/", self.remote_root.trim_matches('/'));
            remote_tree = remote_tree
                .into_iter()
                .filter_map(|(k, v)| {
                    k.strip_prefix(&prefix)
                        .map(|stripped| (stripped.to_string(), v))
                })
                .collect();
        }

        let mut report = SyncReport {
            uploaded: 0,
            downloaded: 0,
            deleted: 0,
            skipped: 0,
            failed: 0,
            errors: Vec::new(),
        };

        let total = local_tree.len() as u64;
        let mut done: u64 = 0;

        // 1. 上传本地有、远端无或已变更的文件
        let mut local_paths: Vec<&String> = local_tree.keys().collect();
        local_paths.sort();

        for rel in local_paths {
            let entry = local_tree.get(rel).unwrap().clone();
            done += 1;

            let should_upload = match remote_tree.get(rel) {
                None => true,
                Some(remote) => {
                    remote.is_dir != entry.is_dir
                        || remote.size != entry.size
                        || remote.modified < entry.modified
                }
            };

            if should_upload {
                let action = if entry.is_dir { "创建目录" } else { "上传" };
                on_progress(SyncProgress {
                    current_path: rel.clone(),
                    done,
                    total,
                    action: action.to_string(),
                    transferred: 0,
                    file_size: if entry.is_dir { 0 } else { entry.size },
                });

                let result = if entry.is_dir {
                    self.remote.mkdir(&self.to_remote_path(rel)).await
                } else {
                    match &self.local_root {
                        Some(root) => {
                            let full = root.join(rel);
                            let remote_path = self.to_remote_path(rel);
                            // 传入字节进度回调，转发为 sync-progress 事件
                            let on_bytes = Arc::clone(&on_progress);
                            let cb: Box<dyn Fn(u64, u64) + Send + Sync> =
                                Box::new(move |transferred: u64, file_size: u64| {
                                    on_bytes(SyncProgress {
                                        current_path: rel.clone(),
                                        done,
                                        total,
                                        action: "上传".to_string(),
                                        transferred,
                                        file_size,
                                    });
                                });
                            self.remote.upload(&full, &remote_path, Some(&cb)).await
                        }
                        None => Err(AppError::Config("缺少本地根目录".to_string())),
                    }
                };

                match result {
                    Ok(_) => report.uploaded += 1,
                    Err(e) => {
                        report.failed += 1;
                        report.errors.push(format!("{rel}: {e}"));
                    }
                }
            } else {
                on_progress(SyncProgress {
                    current_path: rel.clone(),
                    done,
                    total,
                    action: "跳过".to_string(),
                    transferred: 0,
                    file_size: 0,
                });
                report.skipped += 1;
            }
        }

        // 2. 删除远端有、本地无的条目（反向遍历，先文件后目录）
        let mut remote_only: Vec<&String> = remote_tree
            .keys()
            .filter(|k| !local_tree.contains_key(*k))
            .collect();
        remote_only.sort_by_key(|k| std::cmp::Reverse(k.len()));

        for rel in remote_only {
            on_progress(SyncProgress {
                current_path: rel.clone(),
                done,
                total,
                action: "删除远端".to_string(),
                transferred: 0,
                file_size: 0,
            });
            done += 1;
            match self.remote.delete(&self.to_remote_path(rel)).await {
                Ok(_) => report.deleted += 1,
                Err(e) => {
                    report.failed += 1;
                    report.errors.push(format!("{rel}: {e}"));
                }
            }
        }

        Ok(report)
    }

    /// 网盘 → 本地：把远端文件下载到本地（MVP 简化，仅新增，不删除本地）。
    async fn run_remote_to_local<F>(&self, on_progress: Arc<F>) -> AppResult<SyncReport>
    where
        F: Fn(SyncProgress) + Send + Sync + 'static,
    {
        let mut remote_tree = HashMap::new();
        self.collect_tree(&self.remote, &self.remote_root, &mut remote_tree)
            .await?;
        // 去掉 remote_root 前缀
        if !self.remote_root.is_empty() {
            let prefix = format!("{}/", self.remote_root.trim_matches('/'));
            remote_tree = remote_tree
                .into_iter()
                .filter_map(|(k, v)| {
                    k.strip_prefix(&prefix)
                        .map(|stripped| (stripped.to_string(), v))
                })
                .collect();
        }

        let mut report = SyncReport {
            uploaded: 0,
            downloaded: 0,
            deleted: 0,
            skipped: 0,
            failed: 0,
            errors: Vec::new(),
        };

        let total = remote_tree.len() as u64;
        let mut done: u64 = 0;
        let mut paths: Vec<&String> = remote_tree.keys().collect();
        paths.sort();

        for rel in paths {
            let entry = remote_tree.get(rel).unwrap().clone();
            done += 1;

            if entry.is_dir {
                on_progress(SyncProgress {
                    current_path: rel.clone(),
                    done,
                    total,
                    action: "创建目录".to_string(),
                    transferred: 0,
                    file_size: 0,
                });
                match self.local.mkdir(rel).await {
                    Ok(_) => {}
                    Err(e) => {
                        report.failed += 1;
                        report.errors.push(format!("{rel}: {e}"));
                    }
                }
                continue;
            }

            let root = self
                .local_root
                .as_ref()
                .ok_or_else(|| AppError::Config("缺少本地根目录".to_string()))?;
            let full = root.join(rel);

            // 若本地已存在且大小一致则跳过
            let exists = full.exists();
            let same_size = exists
                && std::fs::metadata(&full).map(|m| m.len() == entry.size).unwrap_or(false);

            if same_size {
                report.skipped += 1;
                on_progress(SyncProgress {
                    current_path: rel.clone(),
                    done,
                    total,
                    action: "跳过".to_string(),
                    transferred: 0,
                    file_size: 0,
                });
                continue;
            }

            on_progress(SyncProgress {
                current_path: rel.clone(),
                done,
                total,
                action: "下载".to_string(),
                transferred: 0,
                file_size: entry.size,
            });
            let remote_path = self.to_remote_path(rel);
            match self.remote.download(&remote_path, &full).await {
                Ok(_) => report.downloaded += 1,
                Err(e) => {
                    report.failed += 1;
                    report.errors.push(format!("{rel}: {e}"));
                }
            }
        }

        Ok(report)
    }
}

/// 引擎构造器。
pub struct SyncEngineBuilder {
    local: Option<Arc<dyn StorageBackend>>,
    remote: Option<Arc<dyn StorageBackend>>,
    local_root: Option<std::path::PathBuf>,
    remote_root: String,
}

impl SyncEngineBuilder {
    pub fn new() -> Self {
        Self {
            local: None,
            remote: None,
            local_root: None,
            remote_root: String::new(),
        }
    }

    pub fn local(mut self, b: Arc<dyn StorageBackend>) -> Self {
        self.local = Some(b);
        self
    }

    pub fn remote(mut self, b: Arc<dyn StorageBackend>) -> Self {
        self.remote = Some(b);
        self
    }

    pub fn local_root(mut self, p: impl Into<std::path::PathBuf>) -> Self {
        self.local_root = Some(p.into());
        self
    }

    pub fn remote_root(mut self, p: impl Into<String>) -> Self {
        self.remote_root = p.into();
        self
    }

    pub fn build(self) -> AppResult<SyncEngine> {
        Ok(SyncEngine {
            local: self
                .local
                .ok_or_else(|| AppError::Config("缺少本地后端".to_string()))?,
            remote: self
                .remote
                .ok_or_else(|| AppError::Config("缺少远端后端".to_string()))?,
            local_root: self.local_root,
            remote_root: self.remote_root,
        })
    }
}

impl Default for SyncEngineBuilder {
    fn default() -> Self {
        Self::new()
    }
}
