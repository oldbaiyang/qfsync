//! 同步引擎核心逻辑。
//!
//! - 单向模式（本地 → 网盘 / 网盘 → 本地）：直接对比两端目录树，按大小/修改时间增量同步。
//! - 双向模式：基于持久化基线（[`BaselineEntry`]）做三方比对，识别新增 / 修改 / 删除，
//!   传播删除，并按冲突策略处理双端同时修改。

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::backend::{FileEntry, StorageBackend};
use crate::config::{BaselineEntry, SyncStateStore};
use crate::error::{AppError, AppResult};
use crate::sync::cancel::CancelToken;
use crate::sync::exclude::{is_excluded, normalize_excludes};

/// 同步方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncDirection {
    /// 单向：本地 → 网盘（备份）
    LocalToRemote,
    /// 单向：网盘 → 本地（恢复）
    RemoteToLocal,
    /// 双向同步（基于基线，传播删除，冲突按策略处理）
    Bidirectional,
}

/// 双向同步冲突处理策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictStrategy {
    /// 本地优先：冲突时以本地版本为准
    LocalWins,
    /// 网盘优先：冲突时以网盘版本为准
    RemoteWins,
    /// 保留较新：比较修改时间取较新一方；删除 vs 修改冲突时保留被修改的文件
    NewerWins,
    /// 跳过：冲突路径不做任何改动，留待下次处理
    Skip,
}

impl ConflictStrategy {
    /// 从前端传入的字符串解析策略，未知值回退到「保留较新」。
    #[allow(dead_code)]
    pub fn from_str(s: &str) -> Self {
        match s {
            "local_wins" => Self::LocalWins,
            "remote_wins" => Self::RemoteWins,
            "skip" => Self::Skip,
            _ => Self::NewerWins,
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::LocalWins => "本地优先",
            Self::RemoteWins => "网盘优先",
            Self::NewerWins => "保留较新",
            Self::Skip => "跳过",
        }
    }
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
    /// 删除的文件/目录数（双向模式下包含本地与远端两侧）
    pub deleted: u64,
    /// 跳过的文件数（未变化）
    pub skipped: u64,
    /// 检测到的冲突数（含已按策略解决与跳过的）
    pub conflicts: u64,
    /// 出错的文件数
    pub failed: u64,
    /// 错误明细
    pub errors: Vec<String>,
    /// 本次同步写入/删除了本地的相对路径（用于监听自触发抑制，不序列化给前端）
    #[serde(skip)]
    pub local_writes: Vec<String>,
    /// 逐文件变更明细（用于同步历史记录，不序列化给前端）
    #[serde(skip)]
    pub changes: Vec<SyncFileChange>,
}

/// 单个文件/目录的变更明细。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncFileChange {
    /// 相对同步根目录的路径
    pub path: String,
    /// 是否为目录
    pub is_dir: bool,
    /// 动作代码（如 upload / download / delete_remote / conflict_keep_local）
    pub action: String,
    /// 结果：success / failed / skipped
    pub status: String,
    /// 文件大小（字节，目录为 0）
    pub size: u64,
    /// 失败原因（仅失败时有值）
    pub error: Option<String>,
}

impl SyncReport {
    /// 追加一条变更明细。
    fn record_change(
        &mut self,
        path: &str,
        is_dir: bool,
        action: &str,
        status: &str,
        size: u64,
        error: Option<String>,
    ) {
        self.changes.push(SyncFileChange {
            path: path.to_string(),
            is_dir,
            action: action.to_string(),
            status: status.to_string(),
            size,
            error,
        });
    }
}

/// 文件级决策结果（由 [`decide_file`] 产出，便于单测）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileOp {
    /// 两端一致，无需操作
    InSync,
    /// 本地 → 远端
    Upload,
    /// 远端 → 本地
    Download,
    /// 删除远端条目（本地已删除）
    DeleteRemote,
    /// 删除本地条目（远端已删除）
    DeleteLocal,
    /// 冲突且策略为跳过
    ConflictSkip,
}

/// 目录级决策结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirOp {
    /// 两端一致
    InSync,
    /// 本地缺少，远端存在 → 在本地创建
    MkdirLocal,
    /// 远端缺少，本地存在 → 在远端创建
    MkdirRemote,
    /// 本地存在、远端已删除 → 删除本地空目录
    DeleteLocal,
    /// 远端存在、本地已删除 → 删除远端空目录
    DeleteRemote,
}

fn local_changed(local: &FileEntry, base: &BaselineEntry) -> bool {
    local.is_dir != base.is_dir
        || local.size != base.local_size
        || local.modified != base.local_mtime
}

fn remote_changed(remote: &FileEntry, base: &BaselineEntry) -> bool {
    remote.is_dir != base.is_dir
        || remote.size != base.remote_size
        || remote.modified != base.remote_mtime
}

/// 两端都存在但内容不一致时的冲突决策。
fn resolve_conflict(
    strategy: ConflictStrategy,
    local: &FileEntry,
    remote: &FileEntry,
) -> FileOp {
    match strategy {
        ConflictStrategy::LocalWins => FileOp::Upload,
        ConflictStrategy::RemoteWins => FileOp::Download,
        ConflictStrategy::NewerWins => {
            if local.modified >= remote.modified {
                FileOp::Upload
            } else {
                FileOp::Download
            }
        }
        ConflictStrategy::Skip => FileOp::ConflictSkip,
    }
}

/// 文件的三方比对决策。
///
/// 返回 `(操作, 是否属于冲突)`。`base` 为上次同步成功时记录的基线（首次同步为 None）。
fn decide_file(
    local: Option<&FileEntry>,
    remote: Option<&FileEntry>,
    base: Option<&BaselineEntry>,
    strategy: ConflictStrategy,
) -> (FileOp, bool) {
    match (local, remote) {
        // 两端都存在
        (Some(l), Some(r)) => match base {
            Some(b) => {
                let lc = local_changed(l, b);
                let rc = remote_changed(r, b);
                match (lc, rc) {
                    (false, false) => (FileOp::InSync, false),
                    (true, false) => (FileOp::Upload, false),
                    (false, true) => (FileOp::Download, false),
                    (true, true) => (resolve_conflict(strategy, l, r), true),
                }
            }
            None => {
                // 首次同步（无基线）：大小相同且修改时间接近（≤2 秒）视为同一文件
                if l.size == r.size && (l.modified - r.modified).abs() <= 2 {
                    (FileOp::InSync, false)
                } else {
                    (resolve_conflict(strategy, l, r), true)
                }
            }
        },
        // 本地存在、远端不存在
        (Some(l), None) => match base {
            Some(b) => {
                if !local_changed(l, b) {
                    // 本地自上次同步后未改动 → 是远端删除了它 → 传播删除到本地
                    (FileOp::DeleteLocal, false)
                } else {
                    // 远端删除 vs 本地修改：冲突
                    let op = match strategy {
                        ConflictStrategy::LocalWins | ConflictStrategy::NewerWins => FileOp::Upload,
                        ConflictStrategy::RemoteWins => FileOp::DeleteLocal,
                        ConflictStrategy::Skip => FileOp::ConflictSkip,
                    };
                    (op, true)
                }
            }
            None => (FileOp::Upload, false),
        },
        // 本地不存在、远端存在
        (None, Some(r)) => match base {
            Some(b) => {
                if !remote_changed(r, b) {
                    // 远端自上次同步后未改动 → 是本地删除了它 → 传播删除到远端
                    (FileOp::DeleteRemote, false)
                } else {
                    // 本地删除 vs 远端修改：冲突
                    let op = match strategy {
                        ConflictStrategy::LocalWins => FileOp::DeleteRemote,
                        ConflictStrategy::RemoteWins | ConflictStrategy::NewerWins => {
                            FileOp::Download
                        }
                        ConflictStrategy::Skip => FileOp::ConflictSkip,
                    };
                    (op, true)
                }
            }
            None => (FileOp::Download, false),
        },
        (None, None) => (FileOp::InSync, false),
    }
}

/// 目录决策：目录只看是否存在（修改时间受子项变化影响，不参与比较）。
fn decide_dir(local_exists: bool, remote_exists: bool, in_baseline: bool) -> DirOp {
    match (local_exists, remote_exists) {
        (true, true) => DirOp::InSync,
        (true, false) => {
            if in_baseline {
                DirOp::DeleteLocal
            } else {
                DirOp::MkdirRemote
            }
        }
        (false, true) => {
            if in_baseline {
                DirOp::DeleteRemote
            } else {
                DirOp::MkdirLocal
            }
        }
        // 两端都不存在：基线在收尾阶段统一清理
        (false, false) => DirOp::InSync,
    }
}

/// 路径本身或其任一祖先目录已在本次同步中被成功删除。
fn is_under_deleted_dir(path: &str, deleted: &HashSet<String>) -> bool {
    let mut cur = path;
    loop {
        if deleted.contains(cur) {
            return true;
        }
        match cur.rfind('/') {
            Some(i) => cur = &cur[..i],
            None => return false,
        }
    }
}

/// 同一路径一端是文件、一端是目录时的冲突决策（Upload=采用本地，Download=采用远端）。
fn decide_type_conflict(
    strategy: ConflictStrategy,
    local: &FileEntry,
    remote: &FileEntry,
) -> FileOp {
    match strategy {
        ConflictStrategy::LocalWins => FileOp::Upload,
        ConflictStrategy::RemoteWins => FileOp::Download,
        ConflictStrategy::NewerWins => {
            if local.modified >= remote.modified {
                FileOp::Upload
            } else {
                FileOp::Download
            }
        }
        ConflictStrategy::Skip => FileOp::ConflictSkip,
    }
}

fn op_label(op: FileOp, is_conflict: bool, strategy: ConflictStrategy) -> String {
    let base = match op {
        FileOp::InSync => "跳过",
        FileOp::Upload => "上传",
        FileOp::Download => "下载",
        FileOp::DeleteRemote => "删除远端",
        FileOp::DeleteLocal => "删除本地",
        FileOp::ConflictSkip => "冲突(跳过)",
    };
    if is_conflict && op != FileOp::ConflictSkip && op != FileOp::InSync {
        format!("冲突→{base}({})", strategy.label())
    } else {
        base.to_string()
    }
}

/// 同步引擎。
pub struct SyncEngine {
    /// 本地后端
    local: Arc<dyn StorageBackend>,
    /// 远端后端
    remote: Arc<dyn StorageBackend>,
    /// 本地根目录路径（用于上传/下载时拼出真实文件路径）
    local_root: Option<std::path::PathBuf>,
    /// 远端目标目录（相对路径，空串表示网盘根目录）
    remote_root: String,
    /// 双向同步基线存储（单向模式不使用）
    state_store: Option<Arc<SyncStateStore>>,
    /// 当前同步对的基线键（本地目录|网盘目录）
    pair_key: Option<String>,
    /// 冲突处理策略
    conflict_strategy: ConflictStrategy,
    /// 排除的子目录（相对同步根目录，命中后整棵子树不参与同步）
    excludes: Vec<String>,
    /// 取消令牌：用于暂停 / 中断正在执行的同步
    cancel: Option<CancelToken>,
}

impl SyncEngine {
    pub fn new(local: Arc<dyn StorageBackend>, remote: Arc<dyn StorageBackend>) -> Self {
        Self {
            local,
            remote,
            local_root: None,
            remote_root: String::new(),
            state_store: None,
            pair_key: None,
            conflict_strategy: ConflictStrategy::NewerWins,
            excludes: Vec::new(),
            cancel: None,
        }
    }

    /// 返回构造器。
    pub fn builder() -> SyncEngineBuilder {
        SyncEngineBuilder::new()
    }

    /// 相对路径是否位于排除目录内。
    fn is_excluded(&self, rel: &str) -> bool {
        is_excluded(rel, &self.excludes)
    }

    /// 是否已收到暂停 / 取消请求。
    fn is_cancelled(&self) -> bool {
        self.cancel.as_ref().map(|t| t.is_cancelled()).unwrap_or(false)
    }

    /// 检查取消状态，已取消则返回 [`AppError::Cancelled`]。
    fn check_cancelled(&self) -> AppResult<()> {
        if self.is_cancelled() {
            Err(AppError::Cancelled)
        } else {
            Ok(())
        }
    }

    /// 等待异步操作完成；期间收到取消请求时立即返回 [`AppError::Cancelled`]。
    async fn cancellable<F, T>(&self, fut: F) -> AppResult<T>
    where
        F: std::future::Future<Output = AppResult<T>>,
    {
        match &self.cancel {
            Some(token) => {
                tokio::select! {
                    res = fut => res,
                    _ = token.cancelled() => Err(AppError::Cancelled),
                }
            }
            None => fut.await,
        }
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
        map: &mut HashMap<String, FileEntry>,
    ) -> AppResult<()> {
        let entries = self.cancellable(backend.list(path)).await?;
        for entry in entries {
            self.check_cancelled()?;
            let rel = if path.is_empty() {
                entry.name.clone()
            } else {
                format!("{path}/{}", entry.name)
            };
            // 排除目录：整个子树都不收集，也不再请求远端列目录
            if self.is_excluded(&rel) {
                continue;
            }
            if entry.is_dir {
                map.insert(rel.clone(), entry);
                Box::pin(self.collect_tree(backend, &rel, map)).await?;
            } else {
                map.insert(rel, entry);
            }
        }
        Ok(())
    }

    /// 收集本地目录树（key 为相对本地根目录的路径）。
    async fn collect_local_tree(&self) -> AppResult<HashMap<String, FileEntry>> {
        let mut map = HashMap::new();
        self.collect_tree(&self.local, "", &mut map).await?;
        Ok(map)
    }

    /// 收集远端目录树（key 已去掉 remote_root 前缀，与本地树对齐）。
    async fn collect_remote_tree(&self) -> AppResult<HashMap<String, FileEntry>> {
        let mut map = HashMap::new();
        self.collect_tree(&self.remote, &self.remote_root, &mut map)
            .await?;
        if !self.remote_root.is_empty() {
            let prefix = format!("{}/", self.remote_root.trim_matches('/'));
            map = map
                .into_iter()
                .filter_map(|(k, v)| {
                    k.strip_prefix(&prefix)
                        .map(|stripped| (stripped.to_string(), v))
                })
                .collect();
        }
        Ok(map)
    }

    /// 执行同步。
    ///
    /// `on_progress` 为进度回调（每处理一个文件/目录调用一次）。
    pub async fn run<F>(
        &self,
        direction: SyncDirection,
        on_progress: F,
    ) -> AppResult<SyncReport>
    where
        F: Fn(SyncProgress) + Send + Sync + 'static,
    {
        self.check_cancelled()?;
        let cb = Arc::new(on_progress);
        match direction {
            SyncDirection::LocalToRemote => self.run_local_to_remote(cb).await,
            SyncDirection::RemoteToLocal => self.run_remote_to_local(cb).await,
            SyncDirection::Bidirectional => self.run_bidirectional(cb).await,
        }
    }

    /// 本地 → 网盘：把本地新增/变更的文件上传到远端，删除远端多余文件。
    async fn run_local_to_remote<F>(&self, on_progress: Arc<F>) -> AppResult<SyncReport>
    where
        F: Fn(SyncProgress) + Send + Sync + 'static,
    {
        let local_tree = self.collect_local_tree().await?;
        let remote_tree = self.collect_remote_tree().await?;

        let mut report = SyncReport {
            uploaded: 0,
            downloaded: 0,
            deleted: 0,
            skipped: 0,
            conflicts: 0,
            failed: 0,
            errors: Vec::new(),
            local_writes: Vec::new(),
            changes: Vec::new(),
        };

        let total = local_tree.len() as u64;
        let mut done: u64 = 0;

        // 1. 上传本地有、远端无或已变更的文件
        let mut local_paths: Vec<&String> = local_tree.keys().collect();
        local_paths.sort();

        for rel in local_paths {
            self.check_cancelled()?;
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
                    self.cancellable(self.remote.mkdir(&self.to_remote_path(rel))).await
                } else {
                    match &self.local_root {
                        Some(root) => {
                            let full = root.join(rel);
                            let remote_path = self.to_remote_path(rel);
                            // 传入字节进度回调，转发为 sync-progress 事件
                            let on_bytes = Arc::clone(&on_progress);
                            let rel_cb = rel.clone();
                            let cb: Box<dyn Fn(u64, u64) + Send + Sync> =
                                Box::new(move |transferred: u64, file_size: u64| {
                                    on_bytes(SyncProgress {
                                        current_path: rel_cb.clone(),
                                        done,
                                        total,
                                        action: "上传".to_string(),
                                        transferred,
                                        file_size,
                                    });
                                });
                            self.cancellable(self.remote.upload(&full, &remote_path, Some(&cb))).await
                        }
                        None => Err(AppError::Config("缺少本地根目录".to_string())),
                    }
                };

                let op_code = if entry.is_dir { "mkdir_remote" } else { "upload" };
                match result {
                    Ok(_) => {
                        report.uploaded += 1;
                        report.record_change(
                            rel,
                            entry.is_dir,
                            op_code,
                            "success",
                            if entry.is_dir { 0 } else { entry.size },
                            None,
                        );
                    }
                    Err(AppError::Cancelled) => return Err(AppError::Cancelled),
                    Err(e) => {
                        let msg = e.to_string();
                        report.failed += 1;
                        report.record_change(
                            rel,
                            entry.is_dir,
                            op_code,
                            "failed",
                            if entry.is_dir { 0 } else { entry.size },
                            Some(msg.clone()),
                        );
                        report.errors.push(format!("{rel}: {msg}"));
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
            self.check_cancelled()?;
            on_progress(SyncProgress {
                current_path: rel.clone(),
                done,
                total,
                action: "删除远端".to_string(),
                transferred: 0,
                file_size: 0,
            });
            done += 1;
            let is_dir = remote_tree.get(rel).map(|e| e.is_dir).unwrap_or(false);
            let size = remote_tree.get(rel).map(|e| e.size).unwrap_or(0);
            match self
                .cancellable(self.remote.delete(&self.to_remote_path(rel)))
                .await
            {
                Ok(_) => {
                    report.deleted += 1;
                    report.record_change(rel, is_dir, "delete_remote", "success", size, None);
                }
                Err(AppError::Cancelled) => return Err(AppError::Cancelled),
                Err(e) => {
                    let msg = e.to_string();
                    report.failed += 1;
                    report.record_change(
                        rel,
                        is_dir,
                        "delete_remote",
                        "failed",
                        size,
                        Some(msg.clone()),
                    );
                    report.errors.push(format!("{rel}: {msg}"));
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
        let remote_tree = self.collect_remote_tree().await?;

        let mut report = SyncReport {
            uploaded: 0,
            downloaded: 0,
            deleted: 0,
            skipped: 0,
            conflicts: 0,
            failed: 0,
            errors: Vec::new(),
            local_writes: Vec::new(),
            changes: Vec::new(),
        };

        let total = remote_tree.len() as u64;
        let mut done: u64 = 0;
        let mut paths: Vec<&String> = remote_tree.keys().collect();
        paths.sort();

        for rel in paths {
            self.check_cancelled()?;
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
                match self.cancellable(self.local.mkdir(rel)).await {
                    Ok(_) => {
                        report.local_writes.push(rel.clone());
                        report.record_change(rel, true, "mkdir_local", "success", 0, None);
                    }
                    Err(AppError::Cancelled) => return Err(AppError::Cancelled),
                    Err(e) => {
                        let msg = e.to_string();
                        report.failed += 1;
                        report.record_change(
                            rel,
                            true,
                            "mkdir_local",
                            "failed",
                            0,
                            Some(msg.clone()),
                        );
                        report.errors.push(format!("{rel}: {msg}"));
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
            let on_bytes = Arc::clone(&on_progress);
            let rel_cb = rel.clone();
            let cb: Box<dyn Fn(u64, u64) + Send + Sync> =
                Box::new(move |transferred: u64, file_size: u64| {
                    on_bytes(SyncProgress {
                        current_path: rel_cb.clone(),
                        done,
                        total,
                        action: "下载".to_string(),
                        transferred,
                        file_size,
                    });
                });
            match self
                .cancellable(self.remote.download(&remote_path, &full, Some(&cb)))
                .await
            {
                Ok(_) => {
                    report.downloaded += 1;
                    report.local_writes.push(rel.clone());
                    report.record_change(rel, false, "download", "success", entry.size, None);
                }
                Err(AppError::Cancelled) => return Err(AppError::Cancelled),
                Err(e) => {
                    let msg = e.to_string();
                    report.failed += 1;
                    report.record_change(
                        rel,
                        false,
                        "download",
                        "failed",
                        entry.size,
                        Some(msg.clone()),
                    );
                    report.errors.push(format!("{rel}: {msg}"));
                }
            }
        }

        Ok(report)
    }

    /// 双向同步：基于基线做三方比对。
    ///
    /// 流程：
    /// 1. 阶段 0：处理「同一路径一端是文件、一端是目录」的类型冲突
    /// 2. 阶段 1：逐文件决策（上传 / 下载 / 删除远端 / 删除本地 / 跳过 / 冲突跳过）
    /// 3. 阶段 2：目录处理（补建缺失目录、删除已传播到空目录）
    /// 4. 收尾：重新扫描两端，刷新基线并持久化
    async fn run_bidirectional<F>(&self, on_progress: Arc<F>) -> AppResult<SyncReport>
    where
        F: Fn(SyncProgress) + Send + Sync + 'static,
    {
        let mut report = SyncReport {
            uploaded: 0,
            downloaded: 0,
            deleted: 0,
            skipped: 0,
            conflicts: 0,
            failed: 0,
            errors: Vec::new(),
            local_writes: Vec::new(),
            changes: Vec::new(),
        };

        let mut baseline: HashMap<String, BaselineEntry> =
            match (&self.state_store, &self.pair_key) {
                (Some(store), Some(key)) => store.load_pair(key),
                _ => HashMap::new(),
            };

        let mut local_tree = self.collect_local_tree().await?;
        let mut remote_tree = self.collect_remote_tree().await?;

        let mut failed: HashSet<String> = HashSet::new();
        let mut conflict_skipped: HashSet<String> = HashSet::new();
        let mut mutated_local = false;
        let mut mutated_remote = false;
        let mut done: u64 = 0;

        let mut all_paths: BTreeSet<String> = BTreeSet::new();
        all_paths.extend(local_tree.keys().cloned());
        all_paths.extend(remote_tree.keys().cloned());
        all_paths.extend(baseline.keys().cloned());
        let mut total = all_paths.len() as u64;

        // ===== 阶段 0：类型冲突（同一路径一端是文件、一端是目录）=====
        let type_conflicts: Vec<String> = all_paths
            .iter()
            .filter(|rel| match (local_tree.get(*rel), remote_tree.get(*rel)) {
                (Some(l), Some(r)) => l.is_dir != r.is_dir,
                _ => false,
            })
            .cloned()
            .collect();

        if !type_conflicts.is_empty() {
            let mut resolved_any = false;
            let mut resolved_paths: Vec<String> = Vec::new();
            for rel in type_conflicts {
                self.check_cancelled()?;
                done += 1;
                let l = local_tree.get(&rel).unwrap().clone();
                let r = remote_tree.get(&rel).unwrap().clone();
                let op = decide_type_conflict(self.conflict_strategy, &l, &r);
                report.conflicts += 1;

                if op == FileOp::ConflictSkip {
                    conflict_skipped.insert(rel.clone());
                    report.record_change(
                        &rel,
                        l.is_dir,
                        "conflict_skip",
                        "skipped",
                        if l.is_dir { 0 } else { l.size },
                        None,
                    );
                    on_progress(SyncProgress {
                        current_path: rel,
                        done,
                        total,
                        action: "冲突(跳过)".to_string(),
                        transferred: 0,
                        file_size: 0,
                    });
                    continue;
                }

                let local_wins = op == FileOp::Upload;
                let action = if local_wins {
                    format!("冲突→采用本地({})", self.conflict_strategy.label())
                } else {
                    format!("冲突→采用远端({})", self.conflict_strategy.label())
                };
                on_progress(SyncProgress {
                    current_path: rel.clone(),
                    done,
                    total,
                    action,
                    transferred: 0,
                    file_size: 0,
                });

                let mut result: AppResult<()> = Ok(());
                if local_wins {
                    // 删除远端冲突条目，再把本地条目推到远端
                    if let Err(e) = self
                        .cancellable(self.remote.delete(&self.to_remote_path(&rel)))
                        .await
                    {
                        result = Err(e);
                    } else if l.is_dir {
                        if let Err(e) = self
                            .cancellable(self.remote.mkdir(&self.to_remote_path(&rel)))
                            .await
                        {
                            result = Err(e);
                        }
                    } else {
                        match &self.local_root {
                            Some(root) => {
                                if let Err(e) = self
                                    .cancellable(self.remote.upload(
                                        &root.join(&rel),
                                        &self.to_remote_path(&rel),
                                        None,
                                    ))
                                    .await
                                {
                                    result = Err(e);
                                }
                            }
                            None => result = Err(AppError::Config("缺少本地根目录".to_string())),
                        }
                    }
                } else {
                    // 删除本地冲突条目，再把远端条目拉到本地
                    if let Err(e) = self.cancellable(self.local.delete(&rel)).await {
                        result = Err(e);
                    } else if r.is_dir {
                        if let Err(e) = self.cancellable(self.local.mkdir(&rel)).await {
                            result = Err(e);
                        }
                    } else {
                        match &self.local_root {
                            Some(root) => {
                                if let Err(e) = self
                                    .cancellable(
                                        self.remote
                                            .download(&self.to_remote_path(&rel), &root.join(&rel), None),
                                    )
                                    .await
                                {
                                    result = Err(e);
                                }
                            }
                            None => result = Err(AppError::Config("缺少本地根目录".to_string())),
                        }
                    }
                }

                let conflict_code = if local_wins {
                    "conflict_keep_local"
                } else {
                    "conflict_keep_remote"
                };
                let conflict_is_dir = if local_wins { l.is_dir } else { r.is_dir };
                let conflict_size = if local_wins {
                    if l.is_dir { 0 } else { l.size }
                } else if r.is_dir {
                    0
                } else {
                    r.size
                };
                match result {
                    Ok(_) => {
                        resolved_any = true;
                        if local_wins {
                            report.uploaded += 1;
                            mutated_remote = true;
                        } else {
                            report.downloaded += 1;
                            report.local_writes.push(rel.clone());
                            mutated_local = true;
                        }
                        report.record_change(
                            &rel,
                            conflict_is_dir,
                            conflict_code,
                            "success",
                            conflict_size,
                            None,
                        );
                        resolved_paths.push(rel);
                    }
                    Err(AppError::Cancelled) => return Err(AppError::Cancelled),
                    Err(e) => {
                        let msg = e.to_string();
                        report.failed += 1;
                        failed.insert(rel.clone());
                        report.record_change(
                            &rel,
                            conflict_is_dir,
                            conflict_code,
                            "failed",
                            conflict_size,
                            Some(msg.clone()),
                        );
                        report.errors.push(format!("{rel}: {msg}"));
                    }
                }
            }

            if resolved_any {
                // 被替换路径及其子树的旧基线已失效，清掉后按新状态重新判断
                for rel in &resolved_paths {
                    let prefix = format!("{rel}/");
                    baseline.retain(|k, _| k != rel && !k.starts_with(&prefix));
                }
                if mutated_local {
                    local_tree = self.collect_local_tree().await?;
                }
                if mutated_remote {
                    remote_tree = self.collect_remote_tree().await?;
                }
                all_paths.clear();
                all_paths.extend(local_tree.keys().cloned());
                all_paths.extend(remote_tree.keys().cloned());
                all_paths.extend(baseline.keys().cloned());
                total = all_paths.len().max(done as usize) as u64;
            }
        }

        // ===== 阶段 1：文件 =====
        let file_paths: Vec<String> = all_paths
            .iter()
            .filter(|rel| {
                !conflict_skipped.contains(*rel)
                    && !failed.contains(*rel)
                    && !local_tree.get(*rel).map(|e| e.is_dir).unwrap_or(false)
                    && !remote_tree.get(*rel).map(|e| e.is_dir).unwrap_or(false)
            })
            .cloned()
            .collect();

        for rel in file_paths {
            self.check_cancelled()?;
            done += 1;
            let l = local_tree.get(&rel);
            let r = remote_tree.get(&rel);
            let b = baseline.get(&rel);
            let (op, is_conflict) = decide_file(l, r, b, self.conflict_strategy);
            if is_conflict {
                report.conflicts += 1;
            }
            let action = op_label(op, is_conflict, self.conflict_strategy);

            match op {
                FileOp::InSync => {
                    report.skipped += 1;
                    on_progress(SyncProgress {
                        current_path: rel,
                        done,
                        total,
                        action,
                        transferred: 0,
                        file_size: 0,
                    });
                }
                FileOp::ConflictSkip => {
                    conflict_skipped.insert(rel.clone());
                    let size = l.map(|e| e.size).unwrap_or(0);
                    report.record_change(&rel, false, "conflict_skip", "skipped", size, None);
                    on_progress(SyncProgress {
                        current_path: rel,
                        done,
                        total,
                        action,
                        transferred: 0,
                        file_size: 0,
                    });
                }
                FileOp::Upload => {
                    let size = l.map(|e| e.size).unwrap_or(0);
                    // 文件可能在扫描后、上传前被删除或重命名（如自动同步与用户操作竞态），
                    // 此时跳过而不是记为失败，避免历史记录出现无意义的失败。
                    if let Some(root) = &self.local_root {
                        if !root.join(&rel).exists() {
                            report.skipped += 1;
                            report.record_change(
                                &rel,
                                false,
                                "upload",
                                "skipped",
                                size,
                                Some("本地文件已不存在，跳过上传".to_string()),
                            );
                            continue;
                        }
                    }
                    on_progress(SyncProgress {
                        current_path: rel.clone(),
                        done,
                        total,
                        action: action.clone(),
                        transferred: 0,
                        file_size: size,
                    });
                    let result = match &self.local_root {
                        Some(root) => {
                            let full = root.join(&rel);
                            let remote_path = self.to_remote_path(&rel);
                            let on_bytes = Arc::clone(&on_progress);
                            let rel_cb = rel.clone();
                            let action_cb = action.clone();
                            let cb: Box<dyn Fn(u64, u64) + Send + Sync> =
                                Box::new(move |transferred: u64, file_size: u64| {
                                    on_bytes(SyncProgress {
                                        current_path: rel_cb.clone(),
                                        done,
                                        total,
                                        action: action_cb.clone(),
                                        transferred,
                                        file_size,
                                    });
                                });
                            self.cancellable(self.remote.upload(&full, &remote_path, Some(&cb))).await
                        }
                        None => Err(AppError::Config("缺少本地根目录".to_string())),
                    };
                    match result {
                        Ok(_) => {
                            report.uploaded += 1;
                            mutated_remote = true;
                            report.record_change(&rel, false, "upload", "success", size, None);
                        }
                        Err(AppError::Cancelled) => return Err(AppError::Cancelled),
                        Err(e) => {
                            let msg = e.to_string();
                            report.failed += 1;
                            failed.insert(rel.clone());
                            report.record_change(
                                &rel,
                                false,
                                "upload",
                                "failed",
                                size,
                                Some(msg.clone()),
                            );
                            report.errors.push(format!("{rel}: {msg}"));
                        }
                    }
                }
                FileOp::Download => {
                    let size = r.map(|e| e.size).unwrap_or(0);
                    on_progress(SyncProgress {
                        current_path: rel.clone(),
                        done,
                        total,
                        action: action.clone(),
                        transferred: 0,
                        file_size: size,
                    });
                    let result = match &self.local_root {
                        Some(root) => {
                            let on_bytes = Arc::clone(&on_progress);
                            let rel_cb = rel.clone();
                            let action_cb = action.clone();
                            let cb: Box<dyn Fn(u64, u64) + Send + Sync> =
                                Box::new(move |transferred: u64, file_size: u64| {
                                    on_bytes(SyncProgress {
                                        current_path: rel_cb.clone(),
                                        done,
                                        total,
                                        action: action_cb.clone(),
                                        transferred,
                                        file_size,
                                    });
                                });
                            self.cancellable(self.remote.download(
                                &self.to_remote_path(&rel),
                                &root.join(&rel),
                                Some(&cb),
                            ))
                            .await
                        }
                        None => Err(AppError::Config("缺少本地根目录".to_string())),
                    };
                    match result {
                        Ok(_) => {
                            report.downloaded += 1;
                            report.local_writes.push(rel.clone());
                            mutated_local = true;
                            report.record_change(&rel, false, "download", "success", size, None);
                        }
                        Err(AppError::Cancelled) => return Err(AppError::Cancelled),
                        Err(e) => {
                            let msg = e.to_string();
                            report.failed += 1;
                            failed.insert(rel.clone());
                            report.record_change(
                                &rel,
                                false,
                                "download",
                                "failed",
                                size,
                                Some(msg.clone()),
                            );
                            report.errors.push(format!("{rel}: {msg}"));
                        }
                    }
                }
                FileOp::DeleteRemote => {
                    on_progress(SyncProgress {
                        current_path: rel.clone(),
                        done,
                        total,
                        action,
                        transferred: 0,
                        file_size: 0,
                    });
                    let size = l.map(|e| e.size).unwrap_or(0);
                    match self
                        .cancellable(self.remote.delete(&self.to_remote_path(&rel)))
                        .await
                    {
                        Ok(_) => {
                            report.deleted += 1;
                            mutated_remote = true;
                            report.record_change(&rel, false, "delete_remote", "success", size, None);
                        }
                        Err(AppError::Cancelled) => return Err(AppError::Cancelled),
                        Err(e) => {
                            let msg = e.to_string();
                            report.failed += 1;
                            failed.insert(rel.clone());
                            report.record_change(
                                &rel,
                                false,
                                "delete_remote",
                                "failed",
                                size,
                                Some(msg.clone()),
                            );
                            report.errors.push(format!("{rel}: {msg}"));
                        }
                    }
                }
                FileOp::DeleteLocal => {
                    on_progress(SyncProgress {
                        current_path: rel.clone(),
                        done,
                        total,
                        action,
                        transferred: 0,
                        file_size: 0,
                    });
                    let size = l.map(|e| e.size).unwrap_or(0);
                    match self.cancellable(self.local.delete(&rel)).await {
                        Ok(_) => {
                            report.deleted += 1;
                            report.local_writes.push(rel.clone());
                            mutated_local = true;
                            report.record_change(&rel, false, "delete_local", "success", size, None);
                        }
                        Err(AppError::Cancelled) => return Err(AppError::Cancelled),
                        Err(e) => {
                            let msg = e.to_string();
                            report.failed += 1;
                            failed.insert(rel.clone());
                            report.record_change(
                                &rel,
                                false,
                                "delete_local",
                                "failed",
                                size,
                                Some(msg.clone()),
                            );
                            report.errors.push(format!("{rel}: {msg}"));
                        }
                    }
                }
            }
        }

        // 刷新文件阶段改动过的目录树，供目录阶段与基线收尾使用
        if mutated_local {
            local_tree = self.collect_local_tree().await?;
        }
        if mutated_remote {
            remote_tree = self.collect_remote_tree().await?;
        }

        // ===== 阶段 2：目录 =====
        let mut dir_set: BTreeSet<String> = BTreeSet::new();
        for (k, v) in local_tree.iter().chain(remote_tree.iter()) {
            if v.is_dir {
                dir_set.insert(k.clone());
            }
        }
        dir_set.extend(baseline.keys().cloned());

        let mut mkdir_ops: Vec<(String, DirOp)> = Vec::new();
        let mut delete_ops: Vec<(String, DirOp)> = Vec::new();
        for rel in dir_set {
            if conflict_skipped.contains(&rel) || failed.contains(&rel) {
                continue;
            }
            // 文件路径（或未解决的类型冲突路径）不参与目录阶段
            if local_tree.get(&rel).map(|e| !e.is_dir).unwrap_or(false)
                || remote_tree.get(&rel).map(|e| !e.is_dir).unwrap_or(false)
            {
                continue;
            }
            let local_exists = local_tree.get(&rel).map(|e| e.is_dir).unwrap_or(false);
            let remote_exists = remote_tree.get(&rel).map(|e| e.is_dir).unwrap_or(false);
            let in_baseline = baseline.contains_key(&rel);
            let op = decide_dir(local_exists, remote_exists, in_baseline);
            match op {
                DirOp::MkdirLocal | DirOp::MkdirRemote => mkdir_ops.push((rel, op)),
                DirOp::DeleteLocal | DirOp::DeleteRemote => delete_ops.push((rel, op)),
                DirOp::InSync => {}
            }
        }
        // 建目录：先父后子；删目录：先子后父
        mkdir_ops.sort_by_key(|(p, _)| p.len());
        delete_ops.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));

        let mut dir_mutated_local = false;
        let mut dir_mutated_remote = false;
        // 本次已成功删除的远端目录（删除顺序先子后父，用于修正 remote_tree 快照的误判）
        let mut deleted_remote_dirs: HashSet<String> = HashSet::new();

        for (rel, op) in mkdir_ops {
            self.check_cancelled()?;
            done += 1;
            let (action, result) = match op {
                DirOp::MkdirRemote => (
                    "创建目录(远端)",
                    self.cancellable(self.remote.mkdir(&self.to_remote_path(&rel)))
                        .await,
                ),
                DirOp::MkdirLocal => (
                    "创建目录(本地)",
                    self.cancellable(self.local.mkdir(&rel)).await,
                ),
                _ => continue,
            };
            on_progress(SyncProgress {
                current_path: rel.clone(),
                done,
                total,
                action: action.to_string(),
                transferred: 0,
                file_size: 0,
            });
            let dir_code = if op == DirOp::MkdirRemote {
                "mkdir_remote"
            } else {
                "mkdir_local"
            };
            match result {
                Ok(_) => {
                    if op == DirOp::MkdirRemote {
                        dir_mutated_remote = true;
                    } else {
                        report.local_writes.push(rel.clone());
                        dir_mutated_local = true;
                    }
                    report.record_change(&rel, true, dir_code, "success", 0, None);
                }
                Err(AppError::Cancelled) => return Err(AppError::Cancelled),
                Err(e) => {
                    let msg = e.to_string();
                    report.failed += 1;
                    failed.insert(rel.clone());
                    report.record_change(&rel, true, dir_code, "failed", 0, Some(msg.clone()));
                    report.errors.push(format!("{rel}: {msg}"));
                }
            }
        }

        for (rel, op) in delete_ops {
            self.check_cancelled()?;
            done += 1;
            match op {
                DirOp::DeleteLocal => {
                    // 安全保护：只删空目录，避免误删仍在本地的新文件
                    let empty = match &self.local_root {
                        Some(root) => std::fs::read_dir(root.join(&rel))
                            .map(|mut it| it.next().is_none())
                            .unwrap_or(false),
                        None => false,
                    };
                    if !empty {
                        report.failed += 1;
                        failed.insert(rel.clone());
                        let msg = format!("{rel}: 本地目录非空，跳过删除");
                        report.record_change(
                            &rel,
                            true,
                            "delete_local",
                            "failed",
                            0,
                            Some("本地目录非空，跳过删除".to_string()),
                        );
                        report.errors.push(msg);
                        continue;
                    }
                    on_progress(SyncProgress {
                        current_path: rel.clone(),
                        done,
                        total,
                        action: "删除本地目录".to_string(),
                        transferred: 0,
                        file_size: 0,
                    });
                    match self.cancellable(self.local.delete(&rel)).await {
                        Ok(_) => {
                            report.deleted += 1;
                            report.local_writes.push(rel.clone());
                            dir_mutated_local = true;
                            report.record_change(&rel, true, "delete_local", "success", 0, None);
                        }
                        Err(AppError::Cancelled) => return Err(AppError::Cancelled),
                        Err(e) => {
                            let msg = e.to_string();
                            report.failed += 1;
                            failed.insert(rel.clone());
                            report.record_change(
                                &rel,
                                true,
                                "delete_local",
                                "failed",
                                0,
                                Some(msg.clone()),
                            );
                            report.errors.push(format!("{rel}: {msg}"));
                        }
                    }
                }
                DirOp::DeleteRemote => {
                    // 安全保护：远端目录下仍有条目时不删（115 删目录会递归删除）。
                    // remote_tree 是同步开始时的快照，已在本轮删除的子目录仍在其中，
                    // 需排除掉，否则父目录会被误判为非空。
                    let prefix = format!("{rel}/");
                    let has_children = remote_tree.keys().any(|k| {
                        k.starts_with(&prefix)
                            && !is_under_deleted_dir(k, &deleted_remote_dirs)
                    });
                    if has_children {
                        report.failed += 1;
                        failed.insert(rel.clone());
                        let msg = format!("{rel}: 远端目录非空，跳过删除");
                        report.record_change(
                            &rel,
                            true,
                            "delete_remote",
                            "failed",
                            0,
                            Some("远端目录非空，跳过删除".to_string()),
                        );
                        report.errors.push(msg);
                        continue;
                    }
                    on_progress(SyncProgress {
                        current_path: rel.clone(),
                        done,
                        total,
                        action: "删除远端目录".to_string(),
                        transferred: 0,
                        file_size: 0,
                    });
                    match self
                        .cancellable(self.remote.delete(&self.to_remote_path(&rel)))
                        .await
                    {
                        Ok(_) => {
                            report.deleted += 1;
                            dir_mutated_remote = true;
                            deleted_remote_dirs.insert(rel.clone());
                            report.record_change(&rel, true, "delete_remote", "success", 0, None);
                        }
                        Err(AppError::Cancelled) => return Err(AppError::Cancelled),
                        Err(e) => {
                            let msg = e.to_string();
                            report.failed += 1;
                            failed.insert(rel.clone());
                            report.record_change(
                                &rel,
                                true,
                                "delete_remote",
                                "failed",
                                0,
                                Some(msg.clone()),
                            );
                            report.errors.push(format!("{rel}: {msg}"));
                        }
                    }
                }
                _ => {}
            }
        }

        if dir_mutated_local {
            local_tree = self.collect_local_tree().await?;
        }
        if dir_mutated_remote {
            remote_tree = self.collect_remote_tree().await?;
        }

        // ===== 收尾：重建基线并持久化 =====
        // 规则：
        // - 失败 / 冲突跳过的路径保留旧基线，下次同步重试或再次提示
        // - 两端都存在的路径记录最新两端元数据
        // - 至少一端不存在的路径不记录（新文件待下次同步，或删除已传播完毕）
        let mut new_baseline: HashMap<String, BaselineEntry> = HashMap::new();
        let mut keys: BTreeSet<String> = BTreeSet::new();
        keys.extend(baseline.keys().cloned());
        keys.extend(local_tree.keys().cloned());
        keys.extend(remote_tree.keys().cloned());
        for rel in keys {
            if failed.contains(&rel) || conflict_skipped.contains(&rel) {
                if let Some(b) = baseline.get(&rel) {
                    new_baseline.insert(rel, b.clone());
                }
                continue;
            }
            if let (Some(l), Some(r)) = (local_tree.get(&rel), remote_tree.get(&rel)) {
                new_baseline.insert(
                    rel,
                    BaselineEntry {
                        is_dir: l.is_dir,
                        local_size: if l.is_dir { 0 } else { l.size },
                        local_mtime: l.modified,
                        remote_size: if r.is_dir { 0 } else { r.size },
                        remote_mtime: r.modified,
                    },
                );
            }
        }

        // 排除目录不写入基线
        if !self.excludes.is_empty() {
            new_baseline.retain(|rel, _| !self.is_excluded(rel));
        }

        if let (Some(store), Some(key)) = (&self.state_store, &self.pair_key) {
            if let Err(e) = store.save_pair(key, &new_baseline) {
                report.errors.push(format!("保存同步基线失败: {e}"));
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
    state_store: Option<Arc<SyncStateStore>>,
    pair_key: Option<String>,
    conflict_strategy: ConflictStrategy,
    excludes: Vec<String>,
    cancel: Option<CancelToken>,
}

impl SyncEngineBuilder {
    pub fn new() -> Self {
        Self {
            local: None,
            remote: None,
            local_root: None,
            remote_root: String::new(),
            state_store: None,
            pair_key: None,
            conflict_strategy: ConflictStrategy::NewerWins,
            excludes: Vec::new(),
            cancel: None,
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

    /// 双向同步基线存储。
    pub fn state_store(mut self, store: Arc<SyncStateStore>) -> Self {
        self.state_store = Some(store);
        self
    }

    /// 当前同步对的基线键（本地目录|网盘目录）。
    pub fn pair_key(mut self, key: impl Into<String>) -> Self {
        self.pair_key = Some(key.into());
        self
    }

    /// 冲突处理策略。
    pub fn conflict_strategy(mut self, strategy: ConflictStrategy) -> Self {
        self.conflict_strategy = strategy;
        self
    }

    /// 排除的子目录（相对同步根目录）。
    pub fn excludes(mut self, list: Vec<String>) -> Self {
        self.excludes = normalize_excludes(&list);
        self
    }

    /// 取消令牌（用于暂停 / 中断同步）。
    pub fn cancel(mut self, token: CancelToken) -> Self {
        self.cancel = Some(token);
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
            state_store: self.state_store,
            pair_key: self.pair_key,
            conflict_strategy: self.conflict_strategy,
            excludes: self.excludes,
            cancel: self.cancel,
        })
    }
}

impl Default for SyncEngineBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, size: u64, modified: i64) -> FileEntry {
        FileEntry {
            id: name.to_string(),
            name: name.to_string(),
            is_dir: false,
            size,
            modified,
        }
    }

    fn dir(name: &str) -> FileEntry {
        FileEntry {
            id: name.to_string(),
            name: name.to_string(),
            is_dir: true,
            size: 0,
            modified: 0,
        }
    }

    fn base(size: u64, lm: i64, rm: i64) -> BaselineEntry {
        BaselineEntry {
            is_dir: false,
            local_size: size,
            local_mtime: lm,
            remote_size: size,
            remote_mtime: rm,
        }
    }

    #[test]
    fn test_unchanged_is_in_sync() {
        let l = file("a", 10, 100);
        let r = file("a", 10, 200);
        let b = base(10, 100, 200);
        assert_eq!(
            decide_file(Some(&l), Some(&r), Some(&b), ConflictStrategy::NewerWins),
            (FileOp::InSync, false)
        );
    }

    #[test]
    fn test_local_modified_uploads() {
        let l = file("a", 20, 150);
        let r = file("a", 10, 200);
        let b = base(10, 100, 200);
        assert_eq!(
            decide_file(Some(&l), Some(&r), Some(&b), ConflictStrategy::NewerWins),
            (FileOp::Upload, false)
        );
    }

    #[test]
    fn test_remote_modified_downloads() {
        let l = file("a", 10, 100);
        let r = file("a", 20, 300);
        let b = base(10, 100, 200);
        assert_eq!(
            decide_file(Some(&l), Some(&r), Some(&b), ConflictStrategy::NewerWins),
            (FileOp::Download, false)
        );
    }

    #[test]
    fn test_both_modified_conflict_strategies() {
        let l = file("a", 20, 150);
        let r = file("a", 30, 300);
        let b = base(10, 100, 200);
        assert_eq!(
            decide_file(Some(&l), Some(&r), Some(&b), ConflictStrategy::LocalWins),
            (FileOp::Upload, true)
        );
        assert_eq!(
            decide_file(Some(&l), Some(&r), Some(&b), ConflictStrategy::RemoteWins),
            (FileOp::Download, true)
        );
        // 远端修改时间 300 > 本地 150 → 保留远端
        assert_eq!(
            decide_file(Some(&l), Some(&r), Some(&b), ConflictStrategy::NewerWins),
            (FileOp::Download, true)
        );
        assert_eq!(
            decide_file(Some(&l), Some(&r), Some(&b), ConflictStrategy::Skip),
            (FileOp::ConflictSkip, true)
        );
    }

    #[test]
    fn test_first_sync_without_baseline() {
        // 两端相同（大小相同、时间接近）→ 视为一致
        let l = file("a", 10, 100);
        let r = file("a", 10, 101);
        assert_eq!(
            decide_file(Some(&l), Some(&r), None, ConflictStrategy::NewerWins),
            (FileOp::InSync, false)
        );
        // 两端不同 → 冲突，按策略（远端修改时间 101 更新 → 采用远端）
        let r2 = file("a", 12, 101);
        assert_eq!(
            decide_file(Some(&l), Some(&r2), None, ConflictStrategy::NewerWins),
            (FileOp::Download, true)
        );
        // 本地更新 → 采用本地
        let r3 = file("a", 12, 50);
        assert_eq!(
            decide_file(Some(&l), Some(&r3), None, ConflictStrategy::NewerWins),
            (FileOp::Upload, true)
        );
        // 仅本地有 → 上传
        assert_eq!(
            decide_file(Some(&l), None, None, ConflictStrategy::NewerWins),
            (FileOp::Upload, false)
        );
        // 仅远端有 → 下载
        assert_eq!(
            decide_file(None, Some(&r), None, ConflictStrategy::NewerWins),
            (FileOp::Download, false)
        );
    }

    #[test]
    fn test_delete_propagation() {
        // 本地未改、远端已删 → 删除本地
        let l = file("a", 10, 100);
        let b = base(10, 100, 200);
        assert_eq!(
            decide_file(Some(&l), None, Some(&b), ConflictStrategy::NewerWins),
            (FileOp::DeleteLocal, false)
        );
        // 远端未改、本地已删 → 删除远端
        let r = file("a", 10, 200);
        assert_eq!(
            decide_file(None, Some(&r), Some(&b), ConflictStrategy::NewerWins),
            (FileOp::DeleteRemote, false)
        );
    }

    #[test]
    fn test_delete_vs_modify_conflict() {
        // 远端已删、本地已改
        let l = file("a", 20, 150);
        let b = base(10, 100, 200);
        assert_eq!(
            decide_file(Some(&l), None, Some(&b), ConflictStrategy::LocalWins),
            (FileOp::Upload, true)
        );
        assert_eq!(
            decide_file(Some(&l), None, Some(&b), ConflictStrategy::RemoteWins),
            (FileOp::DeleteLocal, true)
        );
        // 保留较新：保留被修改的文件（上传恢复远端），避免数据丢失
        assert_eq!(
            decide_file(Some(&l), None, Some(&b), ConflictStrategy::NewerWins),
            (FileOp::Upload, true)
        );
        assert_eq!(
            decide_file(Some(&l), None, Some(&b), ConflictStrategy::Skip),
            (FileOp::ConflictSkip, true)
        );

        // 本地已删、远端已改
        let r = file("a", 20, 300);
        assert_eq!(
            decide_file(None, Some(&r), Some(&b), ConflictStrategy::LocalWins),
            (FileOp::DeleteRemote, true)
        );
        assert_eq!(
            decide_file(None, Some(&r), Some(&b), ConflictStrategy::RemoteWins),
            (FileOp::Download, true)
        );
        assert_eq!(
            decide_file(None, Some(&r), Some(&b), ConflictStrategy::NewerWins),
            (FileOp::Download, true)
        );
    }

    #[test]
    fn test_dir_decision() {
        assert_eq!(decide_dir(true, true, true), DirOp::InSync);
        // 新增目录：只在本地有 → 远端创建
        assert_eq!(decide_dir(true, false, false), DirOp::MkdirRemote);
        assert_eq!(decide_dir(false, true, false), DirOp::MkdirLocal);
        // 删除传播：基线中存在但一侧缺失 → 删除另一侧
        assert_eq!(decide_dir(true, false, true), DirOp::DeleteLocal);
        assert_eq!(decide_dir(false, true, true), DirOp::DeleteRemote);
    }

    #[test]
    fn test_type_conflict_decision() {
        let d = dir("x");
        let f = file("x", 5, 100);
        assert_eq!(
            decide_type_conflict(ConflictStrategy::LocalWins, &d, &f),
            FileOp::Upload
        );
        assert_eq!(
            decide_type_conflict(ConflictStrategy::RemoteWins, &d, &f),
            FileOp::Download
        );
        assert_eq!(
            decide_type_conflict(ConflictStrategy::Skip, &d, &f),
            FileOp::ConflictSkip
        );
    }

    #[test]
    fn test_strategy_from_str() {
        assert_eq!(
            ConflictStrategy::from_str("local_wins"),
            ConflictStrategy::LocalWins
        );
        assert_eq!(
            ConflictStrategy::from_str("remote_wins"),
            ConflictStrategy::RemoteWins
        );
        assert_eq!(ConflictStrategy::from_str("skip"), ConflictStrategy::Skip);
        assert_eq!(
            ConflictStrategy::from_str("newer_wins"),
            ConflictStrategy::NewerWins
        );
        assert_eq!(
            ConflictStrategy::from_str("bogus"),
            ConflictStrategy::NewerWins
        );
    }

    /// 端到端测试：本地/远端均用 LocalBackend 指向两个临时目录，验证双向同步全流程。
    #[tokio::test]
    async fn test_bidirectional_end_to_end() {
        use crate::backend::local::LocalBackend;

        fn write(path: &std::path::Path, content: &str) {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }

        let tmp = std::env::temp_dir().join(format!(
            "qfsync-engine-test-{}",
            uuid::Uuid::new_v4()
        ));
        let local_dir = tmp.join("local");
        let remote_dir = tmp.join("remote");
        let state_dir = tmp.join("state");
        std::fs::create_dir_all(&local_dir).unwrap();
        std::fs::create_dir_all(&remote_dir).unwrap();

        let store = Arc::new(SyncStateStore::new(state_dir));
        let key = "test-pair";

        let build = |strategy: ConflictStrategy| {
            let local = Arc::new(LocalBackend::new(&local_dir)) as Arc<dyn StorageBackend>;
            let remote = Arc::new(LocalBackend::new(&remote_dir)) as Arc<dyn StorageBackend>;
            SyncEngine::builder()
                .local(local)
                .remote(remote)
                .local_root(&local_dir)
                .remote_root("")
                .state_store(Arc::clone(&store))
                .pair_key(key)
                .conflict_strategy(strategy)
                .build()
                .unwrap()
        };

        // 1. 首次同步：本地新增文件与目录 → 上传到远端
        write(&local_dir.join("a.txt"), "hello");
        write(&local_dir.join("sub/b.txt"), "world");
        let engine = build(ConflictStrategy::NewerWins);
        let report = engine
            .run(SyncDirection::Bidirectional, |_| {})
            .await
            .unwrap();
        assert_eq!(report.failed, 0, "errors: {:?}", report.errors);
        assert_eq!(report.uploaded, 2);
        assert_eq!(
            std::fs::read_to_string(remote_dir.join("a.txt")).unwrap(),
            "hello"
        );
        assert_eq!(
            std::fs::read_to_string(remote_dir.join("sub/b.txt")).unwrap(),
            "world"
        );
        assert!(!store.load_pair(key).is_empty());
        // 逐文件变更明细应记录上传与建目录
        let has_change = |path: &str, action: &str| {
            report
                .changes
                .iter()
                .any(|c| c.path == path && c.action == action && c.status == "success")
        };
        assert!(has_change("a.txt", "upload"));
        assert!(has_change("sub/b.txt", "upload"));
        assert_eq!(
            report
                .changes
                .iter()
                .find(|c| c.path == "a.txt")
                .map(|c| c.size),
            Some(5)
        );
        assert!(report.changes.iter().all(|c| !c.is_dir || c.size == 0));

        // 2. 无变更再次同步：全部跳过，无任何操作
        let report = engine
            .run(SyncDirection::Bidirectional, |_| {})
            .await
            .unwrap();
        assert_eq!(report.failed, 0, "errors: {:?}", report.errors);
        assert_eq!((report.uploaded, report.downloaded, report.deleted), (0, 0, 0));
        assert!(report.changes.is_empty(), "无变更时不应记录变更明细");
        assert_eq!(report.skipped, 2);

        // 3. 本地修改 → 上传
        write(&local_dir.join("a.txt"), "hello local v2");
        let report = engine
            .run(SyncDirection::Bidirectional, |_| {})
            .await
            .unwrap();
        assert_eq!(report.failed, 0, "errors: {:?}", report.errors);
        assert_eq!(report.uploaded, 1);
        assert_eq!(
            std::fs::read_to_string(remote_dir.join("a.txt")).unwrap(),
            "hello local v2"
        );

        // 4. 远端修改 → 下载
        write(&remote_dir.join("sub/b.txt"), "world remote v2");
        let report = engine
            .run(SyncDirection::Bidirectional, |_| {})
            .await
            .unwrap();
        assert_eq!(report.failed, 0, "errors: {:?}", report.errors);
        assert_eq!(report.downloaded, 1);
        assert_eq!(report.local_writes, vec!["sub/b.txt".to_string()]);
        assert_eq!(
            std::fs::read_to_string(local_dir.join("sub/b.txt")).unwrap(),
            "world remote v2"
        );

        // 5. 远端删除文件 → 删除传播到本地
        std::fs::remove_file(remote_dir.join("a.txt")).unwrap();
        let report = engine
            .run(SyncDirection::Bidirectional, |_| {})
            .await
            .unwrap();
        assert_eq!(report.failed, 0, "errors: {:?}", report.errors);
        assert_eq!(report.deleted, 1);
        assert_eq!(report.local_writes, vec!["a.txt".to_string()]);
        assert!(!local_dir.join("a.txt").exists());

        // 6. 双端同时修改同一文件：本地优先
        write(&local_dir.join("c.txt"), "base");
        engine
            .run(SyncDirection::Bidirectional, |_| {})
            .await
            .unwrap();
        write(&local_dir.join("c.txt"), "local wins content");
        write(&remote_dir.join("c.txt"), "remote wins content!!");
        let engine_local = build(ConflictStrategy::LocalWins);
        let report = engine_local
            .run(SyncDirection::Bidirectional, |_| {})
            .await
            .unwrap();
        assert_eq!(report.failed, 0, "errors: {:?}", report.errors);
        assert_eq!(report.conflicts, 1);
        assert_eq!(report.uploaded, 1);
        assert_eq!(
            std::fs::read_to_string(remote_dir.join("c.txt")).unwrap(),
            "local wins content"
        );

        // 7. 双端同时修改 + 跳过策略：两端内容都不变，冲突被记录
        write(&local_dir.join("c.txt"), "local again....");
        write(&remote_dir.join("c.txt"), "remote again...!");
        let engine_skip = build(ConflictStrategy::Skip);
        let report = engine_skip
            .run(SyncDirection::Bidirectional, |_| {})
            .await
            .unwrap();
        assert_eq!(report.failed, 0, "errors: {:?}", report.errors);
        assert_eq!(report.conflicts, 1);
        assert_eq!(
            std::fs::read_to_string(local_dir.join("c.txt")).unwrap(),
            "local again...."
        );
        assert_eq!(
            std::fs::read_to_string(remote_dir.join("c.txt")).unwrap(),
            "remote again...!"
        );

        // 8. 本地删除目录（含文件）→ 远端文件与空目录一并删除
        std::fs::remove_dir_all(local_dir.join("sub")).unwrap();
        let report = engine
            .run(SyncDirection::Bidirectional, |_| {})
            .await
            .unwrap();
        assert_eq!(report.failed, 0, "errors: {:?}", report.errors);
        assert!(!remote_dir.join("sub/b.txt").exists());
        assert!(!remote_dir.join("sub").exists());
        assert_eq!(report.deleted, 2);

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[tokio::test]
    async fn test_excludes_skip_local_and_remote() {
        let tmp = std::env::temp_dir().join(format!("qfsync-ex3-{}", uuid::Uuid::new_v4()));
        let local_dir = tmp.join("local");
        let remote_dir = tmp.join("remote");
        std::fs::create_dir_all(local_dir.join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(local_dir.join("keep")).unwrap();
        std::fs::create_dir_all(remote_dir.join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(remote_dir.join("cache")).unwrap();

        let write = |path: &std::path::Path, content: &str| {
            if let Some(p) = path.parent() {
                std::fs::create_dir_all(p).unwrap();
            }
            std::fs::write(path, content).unwrap();
        };
        write(&local_dir.join("keep/a.txt"), "a");
        write(&local_dir.join("node_modules/pkg/index.js"), "local js");
        write(&remote_dir.join("node_modules/pkg/index.js"), "remote js");
        // 远端独有的排除目录（本地不存在）也不应被本地 → 网盘模式删掉
        write(&remote_dir.join("cache/x.bin"), "cache");

        let build = |excludes: Vec<String>| {
            let local =
                Arc::new(crate::backend::local::LocalBackend::new(&local_dir)) as Arc<dyn StorageBackend>;
            let remote =
                Arc::new(crate::backend::local::LocalBackend::new(&remote_dir)) as Arc<dyn StorageBackend>;
            SyncEngine::builder()
                .local(local)
                .remote(remote)
                .local_root(&local_dir)
                .remote_root("")
                .excludes(excludes)
                .build()
                .unwrap()
        };

        // 本地 → 网盘：排除目录不上传、不删除
        let engine = build(vec!["node_modules".to_string()]);
        let report = engine
            .run(SyncDirection::LocalToRemote, |_| {})
            .await
            .unwrap();
        assert_eq!(report.failed, 0, "errors: {:?}", report.errors);
        // 上传 keep 目录 + a.txt；删除未排除的远端独有目录 cache（目录及其文件）
        assert_eq!((report.uploaded, report.deleted), (2, 2));
        assert_eq!(
            std::fs::read_to_string(remote_dir.join("keep/a.txt")).unwrap(),
            "a"
        );
        // 远端 node_modules 内容未被覆盖
        assert_eq!(
            std::fs::read_to_string(remote_dir.join("node_modules/pkg/index.js")).unwrap(),
            "remote js"
        );
        // 未排除的远端独有目录 cache 仍按原逻辑删除
        assert!(!remote_dir.join("cache").exists());

        // 网盘 → 本地：排除目录不下载
        std::fs::remove_file(local_dir.join("node_modules/pkg/index.js")).ok();
        write(&remote_dir.join("node_modules/pkg/new.js"), "remote new");
        let report = engine
            .run(SyncDirection::RemoteToLocal, |_| {})
            .await
            .unwrap();
        assert_eq!(report.failed, 0, "errors: {:?}", report.errors);
        assert!(!local_dir.join("node_modules/pkg/new.js").exists());
        assert!(!local_dir.join("node_modules/pkg/index.js").exists());

        std::fs::remove_dir_all(&tmp).ok();
    }

    /// 包装后端，记录远端每次 list 的目录路径，用于验证排除目录不会被请求。
    struct CountingBackend {
        inner: Arc<dyn StorageBackend>,
        listed: std::sync::Mutex<Vec<String>>,
    }

    impl CountingBackend {
        fn listed(&self) -> Vec<String> {
            self.listed.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl StorageBackend for CountingBackend {
        async fn list(&self, path: &str) -> AppResult<Vec<FileEntry>> {
            self.listed.lock().unwrap().push(path.to_string());
            self.inner.list(path).await
        }
        async fn mkdir(&self, path: &str) -> AppResult<()> {
            self.inner.mkdir(path).await
        }
        async fn upload(
            &self,
            local_path: &std::path::Path,
            remote_path: &str,
            on_progress: Option<&crate::backend::ProgressCallback<'_>>,
        ) -> AppResult<()> {
            self.inner.upload(local_path, remote_path, on_progress).await
        }
        async fn download(
            &self,
            remote_path: &str,
            local_path: &std::path::Path,
            on_progress: Option<&crate::backend::ProgressCallback<'_>>,
        ) -> AppResult<()> {
            self.inner
                .download(remote_path, local_path, on_progress)
                .await
        }
        async fn delete(&self, remote_path: &str) -> AppResult<()> {
            self.inner.delete(remote_path).await
        }
        async fn rename(&self, from_path: &str, to_path: &str) -> AppResult<()> {
            self.inner.rename(from_path, to_path).await
        }
        fn name(&self) -> &str {
            "counting"
        }
    }

    #[tokio::test]
    async fn test_excludes_do_not_list_remote_subdir() {
        let tmp = std::env::temp_dir().join(format!("qfsync-ex4-{}", uuid::Uuid::new_v4()));
        let local_dir = tmp.join("local");
        let remote_dir = tmp.join("remote");
        std::fs::create_dir_all(local_dir.join("keep")).unwrap();
        std::fs::create_dir_all(remote_dir.join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(remote_dir.join("keep")).unwrap();
        std::fs::write(local_dir.join("keep/a.txt"), "a").unwrap();
        std::fs::write(remote_dir.join("node_modules/pkg/index.js"), "x").unwrap();

        let local =
            Arc::new(crate::backend::local::LocalBackend::new(&local_dir)) as Arc<dyn StorageBackend>;
        let counting = Arc::new(CountingBackend {
            inner: Arc::new(crate::backend::local::LocalBackend::new(&remote_dir)),
            listed: std::sync::Mutex::new(Vec::new()),
        });
        let engine = SyncEngine::builder()
            .local(local)
            .remote(Arc::clone(&counting) as Arc<dyn StorageBackend>)
            .local_root(&local_dir)
            .excludes(vec!["node_modules".to_string()])
            .build()
            .unwrap();
        engine
            .run(SyncDirection::LocalToRemote, |_| {})
            .await
            .unwrap();
        let listed = counting.listed();
        assert!(listed.iter().any(|p| p == "keep"));
        assert!(
            !listed.iter().any(|p| p.starts_with("node_modules")),
            "排除目录不应被列目录: {listed:?}"
        );
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// 上传很慢的后端包装，用于验证同步中途被暂停时能及时退出。
    struct SlowUploadBackend {
        inner: Arc<dyn StorageBackend>,
        delay_ms: u64,
        uploads: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl StorageBackend for SlowUploadBackend {
        async fn list(&self, path: &str) -> AppResult<Vec<FileEntry>> {
            self.inner.list(path).await
        }
        async fn mkdir(&self, path: &str) -> AppResult<()> {
            self.inner.mkdir(path).await
        }
        async fn upload(
            &self,
            local_path: &std::path::Path,
            remote_path: &str,
            on_progress: Option<&crate::backend::ProgressCallback<'_>>,
        ) -> AppResult<()> {
            tokio::time::sleep(std::time::Duration::from_millis(self.delay_ms)).await;
            self.uploads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.upload(local_path, remote_path, on_progress).await
        }
        async fn download(
            &self,
            remote_path: &str,
            local_path: &std::path::Path,
            on_progress: Option<&crate::backend::ProgressCallback<'_>>,
        ) -> AppResult<()> {
            self.inner
                .download(remote_path, local_path, on_progress)
                .await
        }
        async fn delete(&self, remote_path: &str) -> AppResult<()> {
            self.inner.delete(remote_path).await
        }
        async fn rename(&self, from_path: &str, to_path: &str) -> AppResult<()> {
            self.inner.rename(from_path, to_path).await
        }
        fn name(&self) -> &str {
            "slow"
        }
    }

    #[tokio::test]
    async fn test_cancel_interrupts_running_sync() {
        let tmp = std::env::temp_dir().join(format!("qfsync-cancel-{}", uuid::Uuid::new_v4()));
        let local_dir = tmp.join("local");
        let remote_dir = tmp.join("remote");
        std::fs::create_dir_all(&local_dir).unwrap();
        std::fs::create_dir_all(&remote_dir).unwrap();
        for i in 0..6 {
            std::fs::write(local_dir.join(format!("f{i}.txt")), format!("data-{i}")).unwrap();
        }

        let token = CancelToken::new();
        let local =
            Arc::new(crate::backend::local::LocalBackend::new(&local_dir)) as Arc<dyn StorageBackend>;
        let slow = Arc::new(SlowUploadBackend {
            inner: Arc::new(crate::backend::local::LocalBackend::new(&remote_dir)),
            delay_ms: 120,
            uploads: std::sync::atomic::AtomicUsize::new(0),
        });
        let engine = SyncEngine::builder()
            .local(local)
            .remote(Arc::clone(&slow) as Arc<dyn StorageBackend>)
            .local_root(&local_dir)
            .cancel(token.clone())
            .build()
            .unwrap();

        // 同步进行到一半时暂停
        let cancel_task = {
            let t = token.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(180)).await;
                t.cancel();
            })
        };
        let err = engine
            .run(SyncDirection::LocalToRemote, |_| {})
            .await
            .expect_err("暂停后同步应返回错误");
        assert!(matches!(err, AppError::Cancelled), "应返回 Cancelled: {err:?}");
        cancel_task.await.unwrap();

        let uploaded = slow.uploads.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            uploaded < 6,
            "暂停后不应继续上传剩余文件，实际上传 {uploaded}"
        );
        let remote_count = std::fs::read_dir(&remote_dir).unwrap().count();
        assert!(remote_count < 6, "远端不应有全部文件: {remote_count}");

        // 取消令牌重置后（相当于恢复）可重新完整同步
        token.reset();
        let report = engine
            .run(SyncDirection::LocalToRemote, |_| {})
            .await
            .unwrap();
        assert_eq!(report.failed, 0, "errors: {:?}", report.errors);
        assert_eq!(std::fs::read_dir(&remote_dir).unwrap().count(), 6);

        std::fs::remove_dir_all(&tmp).ok();
    }
}
