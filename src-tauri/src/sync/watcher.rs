//! 本地目录监听与自动同步调度。
//!
//! 每个开启自动同步的任务对应一个基于 `notify`（macOS 走 FSEvents）的递归监听器：
//! - 事件驱动，不轮询，空闲时不占 CPU；
//! - 事件先累积，静默 `debounce_seconds` 后合并触发一次同步；
//! - 同步期间产生的新事件会在本轮结束后再触发（合并为一次 pending 补跑）；
//! - 同步自身写入本地的路径会被短暂抑制，避免双向同步下载后自触发死循环。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use notify::event::ModifyKind;
use notify::{Event, EventKind, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

use crate::config::SyncTask;
use crate::error::AppResult;
use crate::sync::cancel::CancelToken;
use crate::sync::engine::SyncReport;
use crate::sync::exclude::{is_excluded_abs, normalize_excludes};

/// 同步触发来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncTrigger {
    /// 用户手动点击同步
    Manual,
    /// 本地目录变化自动触发
    Auto,
}

/// 交给中央同步执行器的请求。
pub struct SyncRequest {
    pub task_id: String,
    pub trigger: SyncTrigger,
    /// 手动同步命令通过它等待执行结果
    pub reply: Option<oneshot::Sender<AppResult<SyncReport>>>,
}

/// 任务运行状态（监听 + 同步中 + 暂停），供前端展示。
#[derive(Debug, Clone, Default, Serialize)]
pub struct WatcherStatus {
    /// 是否正在监听本地目录
    pub watching: bool,
    /// 是否有同步正在执行
    pub syncing: bool,
    /// 是否已暂停（暂停后中断当前同步，且不再自动触发新同步）
    pub paused: bool,
    /// 监听异常信息（目录不存在 / 启动监听失败 / 运行期错误）
    pub error: Option<String>,
}

/// 自触发抑制记录：上次同步写入本地的路径及时间。
struct Suppression {
    root: PathBuf,
    writes: HashSet<String>,
    at: Instant,
}

/// 自触发抑制的有效期：同步结束后这段时间内忽略对自身写入路径的事件。
const SUPPRESS_WINDOW: Duration = Duration::from_secs(10);

struct WatchHandle {
    /// (local_path, debounce_seconds, excludes)，配置变化时重启监听
    key: (String, u64, Vec<String>),
    join: tauri::async_runtime::JoinHandle<()>,
}

enum WatcherMsg {
    Paths(Vec<PathBuf>),
    Error(String),
}

/// 任务监听管理器（存放在 [`crate::sync::state::AppState`] 中）。
pub struct WatcherManager {
    trigger_tx: mpsc::UnboundedSender<SyncRequest>,
    handles: Mutex<HashMap<String, WatchHandle>>,
    statuses: Arc<Mutex<HashMap<String, WatcherStatus>>>,
    suppress: Arc<Mutex<HashMap<String, Suppression>>>,
    /// 每个任务的取消令牌（暂停同步时触发）
    cancels: Mutex<HashMap<String, CancelToken>>,
}

impl WatcherManager {
    pub fn new(trigger_tx: mpsc::UnboundedSender<SyncRequest>) -> Self {
        Self {
            trigger_tx,
            handles: Mutex::new(HashMap::new()),
            statuses: Arc::new(Mutex::new(HashMap::new())),
            suppress: Arc::new(Mutex::new(HashMap::new())),
            cancels: Mutex::new(HashMap::new()),
        }
    }

    /// 根据任务列表启动 / 停止 / 重启监听器，并返回最新的状态表。
    pub fn sync_watchers(&self, tasks: &[SyncTask]) -> HashMap<String, WatcherStatus> {
        let mut handles = self.handles.lock().unwrap_or_else(|e| e.into_inner());
        let mut statuses = self.statuses.lock().unwrap_or_else(|e| e.into_inner());

        let valid_ids: HashSet<&str> = tasks.iter().map(|t| t.id.as_str()).collect();
        handles.retain(|id, h| {
            let keep = valid_ids.contains(id.as_str());
            if !keep {
                h.join.abort();
            }
            keep
        });
        statuses.retain(|id, _| valid_ids.contains(id.as_str()));
        self.cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|id, _| valid_ids.contains(id.as_str()));

        for task in tasks {
            if task.id.is_empty() {
                continue;
            }
            let syncing = statuses.get(&task.id).map(|s| s.syncing).unwrap_or(false);
            let paused = statuses.get(&task.id).map(|s| s.paused).unwrap_or(false);
            let eligible = task.auto_sync
                && task.auto_sync_allowed()
                && !task.local_path.trim().is_empty();

            if !eligible {
                if let Some(h) = handles.remove(&task.id) {
                    h.join.abort();
                }
                let error = if task.auto_sync && !task.auto_sync_allowed() {
                    Some("「网盘 → 本地」方向不支持自动同步".to_string())
                } else {
                    None
                };
                statuses.insert(
                    task.id.clone(),
                    WatcherStatus {
                        watching: false,
                        syncing,
                        paused,
                        error,
                    },
                );
                continue;
            }

            let local = Path::new(&task.local_path);
            if !local.is_dir() {
                if let Some(h) = handles.remove(&task.id) {
                    h.join.abort();
                }
                statuses.insert(
                    task.id.clone(),
                    WatcherStatus {
                        watching: false,
                        syncing,
                        paused,
                        error: Some("本地目录不存在或不可访问".to_string()),
                    },
                );
                continue;
            }

            let key = task.watch_key();
            if let Some(h) = handles.get(&task.id) {
                if h.key == key {
                    statuses.insert(
                        task.id.clone(),
                        WatcherStatus {
                            watching: true,
                            syncing,
                            paused,
                            error: None,
                        },
                    );
                    continue;
                }
                // 路径或防抖参数变了，重启监听
                let old = handles.remove(&task.id).unwrap();
                old.join.abort();
            }

            match start_task_watcher(
                task.id.clone(),
                &task.local_path,
                task.debounce_seconds,
                normalize_excludes(&task.excludes),
                self.trigger_tx.clone(),
                Arc::clone(&self.statuses),
                Arc::clone(&self.suppress),
            ) {
                Ok(join) => {
                    handles.insert(task.id.clone(), WatchHandle { key, join });
                    statuses.insert(
                        task.id.clone(),
                        WatcherStatus {
                            watching: true,
                            syncing,
                            paused,
                            error: None,
                        },
                    );
                }
                Err(e) => {
                    statuses.insert(
                        task.id.clone(),
                        WatcherStatus {
                            watching: false,
                            syncing,
                            paused,
                            error: Some(format!("启动监听失败: {e}")),
                        },
                    );
                }
            }
        }

        statuses.clone()
    }

    /// 停止所有监听器。
    pub fn stop_all(&self) {
        let mut handles = self.handles.lock().unwrap_or_else(|e| e.into_inner());
        for (_, h) in handles.drain() {
            h.join.abort();
        }
        self.statuses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// 当前所有任务的状态表。
    pub fn statuses(&self) -> HashMap<String, WatcherStatus> {
        self.statuses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 更新任务的「同步中」标记，返回更新后的状态。
    pub fn set_syncing(&self, task_id: &str, syncing: bool) -> WatcherStatus {
        let mut statuses = self.statuses.lock().unwrap_or_else(|e| e.into_inner());
        let entry = statuses.entry(task_id.to_string()).or_default();
        entry.syncing = syncing;
        entry.clone()
    }

    /// 取（或创建）任务的取消令牌。
    pub fn cancel_token(&self, task_id: &str) -> CancelToken {
        let mut map = self.cancels.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(task_id.to_string())
            .or_insert_with(CancelToken::new)
            .clone()
    }

    /// 任务是否处于暂停状态。
    pub fn is_paused(&self, task_id: &str) -> bool {
        self.statuses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(task_id)
            .map(|s| s.paused)
            .unwrap_or(false)
    }

    /// 暂停任务：标记暂停并中断正在执行的同步。
    pub fn pause(&self, task_id: &str) -> WatcherStatus {
        let status = {
            let mut statuses = self.statuses.lock().unwrap_or_else(|e| e.into_inner());
            let entry = statuses.entry(task_id.to_string()).or_default();
            entry.paused = true;
            entry.clone()
        };
        // 通知正在执行的同步尽快退出
        self.cancel_token(task_id).cancel();
        status
    }

    /// 恢复任务：清除暂停标记并重置取消令牌，供下一次同步使用。
    pub fn resume(&self, task_id: &str) -> WatcherStatus {
        let status = {
            let mut statuses = self.statuses.lock().unwrap_or_else(|e| e.into_inner());
            let entry = statuses.entry(task_id.to_string()).or_default();
            entry.paused = false;
            entry.clone()
        };
        self.cancel_token(task_id).reset();
        status
    }

    /// 向中央执行器提交一次同步请求。
    pub fn request_sync(
        &self,
        task_id: &str,
        trigger: SyncTrigger,
    ) -> Option<oneshot::Receiver<AppResult<SyncReport>>> {
        let (tx, rx) = oneshot::channel();
        self.trigger_tx
            .send(SyncRequest {
                task_id: task_id.to_string(),
                trigger,
                reply: Some(tx),
            })
            .ok()
            .map(|_| rx)
    }

    /// 记录一次同步写入本地的路径，用于抑制自触发事件。
    pub fn record_local_writes(&self, task_id: &str, local_root: &Path, writes: &[String]) {
        let root = local_root
            .canonicalize()
            .unwrap_or_else(|_| local_root.to_path_buf());
        let mut map = self.suppress.lock().unwrap_or_else(|e| e.into_inner());
        if writes.is_empty() {
            map.remove(task_id);
        } else {
            map.insert(
                task_id.to_string(),
                Suppression {
                    root,
                    writes: writes.iter().map(|w| w.trim_matches('/').to_string()).collect(),
                    at: Instant::now(),
                },
            );
        }
    }
}

/// 启动单个任务的监听器，返回后台循环的句柄（abort 即停止并释放 watcher）。
fn start_task_watcher(
    task_id: String,
    local_path: &str,
    debounce_secs: u64,
    excludes: Vec<String>,
    trigger_tx: mpsc::UnboundedSender<SyncRequest>,
    statuses: Arc<Mutex<HashMap<String, WatcherStatus>>>,
    suppress: Arc<Mutex<HashMap<String, Suppression>>>,
) -> Result<tauri::async_runtime::JoinHandle<()>, String> {
    let watch_path = PathBuf::from(local_path)
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(local_path));

    let (msg_tx, mut msg_rx) = mpsc::unbounded_channel::<WatcherMsg>();
    let cb_tx = msg_tx.clone();
    let cb_root = watch_path.clone();
    let cb_excludes = excludes;
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| match res {
        Ok(ev) => {
            let paths = filter_event(&ev).and_then(|paths| {
                let kept: Vec<PathBuf> = paths
                    .into_iter()
                    .filter(|p| !is_excluded_abs(p, &cb_root, &cb_excludes))
                    .collect();
                if kept.is_empty() {
                    None
                } else {
                    Some(kept)
                }
            });
            if let Some(paths) = paths {
                let _ = cb_tx.send(WatcherMsg::Paths(paths));
            }
        }
        Err(e) => {
            let _ = cb_tx.send(WatcherMsg::Error(e.to_string()));
        }
    })
    .map_err(|e| e.to_string())?;
    watcher
        .watch(&watch_path, RecursiveMode::Recursive)
        .map_err(|e| e.to_string())?;

    let debounce = Duration::from_secs(debounce_secs.max(1));
    let join = tauri::async_runtime::spawn(async move {
        // watcher 必须在整个循环期间保持存活，drop 即停止监听
        let _watcher = watcher;
        let mut pending: HashSet<PathBuf> = HashSet::new();
        let mut deadline: Option<tokio::time::Instant> = None;

        loop {
            let current_deadline = deadline;
            tokio::select! {
                msg = msg_rx.recv() => {
                    match msg {
                        Some(WatcherMsg::Paths(paths)) => {
                            pending.extend(paths);
                            deadline = Some(tokio::time::Instant::now() + debounce);
                        }
                        Some(WatcherMsg::Error(e)) => {
                            if let Ok(mut st) = statuses.lock() {
                                if let Some(s) = st.get_mut(&task_id) {
                                    s.watching = false;
                                    s.error = Some(format!("监听异常: {e}"));
                                }
                            }
                            break;
                        }
                        None => break,
                    }
                }
                _ = async move {
                    match current_deadline {
                        Some(d) => tokio::time::sleep_until(d).await,
                        None => std::future::pending::<()>().await,
                    }
                }, if current_deadline.is_some() => {
                    deadline = None;
                    let paths = std::mem::take(&mut pending);
                    if paths.is_empty() {
                        continue;
                    }
                    // 本轮事件全部来自同步自身写入 → 忽略，避免自触发
                    if is_suppressed_paths(&suppress, &task_id, &paths) {
                        continue;
                    }
                    let (reply_tx, reply_rx) = oneshot::channel();
                    if trigger_tx
                        .send(SyncRequest {
                            task_id: task_id.clone(),
                            trigger: SyncTrigger::Auto,
                            reply: Some(reply_tx),
                        })
                        .is_err()
                    {
                        break;
                    }
                    // 等待同步结束；期间的新事件会留在 msg_rx 中，下一轮再合并触发
                    let _ = reply_rx.await;
                }
            }
        }
    });

    Ok(join)
}

/// 事件类型是否值得触发同步。
fn is_relevant_kind(kind: &EventKind) -> bool {
    match kind {
        // 仅访问（打开/读取/关闭）不触发
        EventKind::Access(_) | EventKind::Other => false,
        // 仅元数据变化（权限、xattr 等）不触发，避免无意义的同步
        EventKind::Modify(ModifyKind::Metadata(_)) => false,
        _ => true,
    }
}

/// 文件名是否属于应忽略的噪声文件。
pub fn is_ignored_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    // 隐藏文件/目录：.DS_Store、.git、编辑器交换文件等
    if name.starts_with('.') {
        return true;
    }
    // Office 临时文件
    if name.starts_with("~$") {
        return true;
    }
    let lower = name.to_lowercase();
    const SUFFIXES: [&str; 6] = [".tmp", ".temp", ".swp", ".swo", ".part", ".crdownload"];
    if SUFFIXES.iter().any(|s| lower.ends_with(s)) {
        return true;
    }
    matches!(lower.as_str(), "thumbs.db" | "desktop.ini")
}

fn is_ignored_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .map(is_ignored_name)
        .unwrap_or(false)
}

/// 从事件中筛出需要关心的路径（纯逻辑，便于单测）。
fn filter_paths(kind: &EventKind, paths: &[PathBuf]) -> Option<Vec<PathBuf>> {
    if !is_relevant_kind(kind) {
        return None;
    }
    let kept: Vec<PathBuf> = paths
        .iter()
        .filter(|p| !is_ignored_path(p))
        .cloned()
        .collect();
    if kept.is_empty() {
        None
    } else {
        Some(kept)
    }
}

fn filter_event(ev: &Event) -> Option<Vec<PathBuf>> {
    filter_paths(&ev.kind, &ev.paths)
}

/// 判断事件路径是否全部来自同步自身的本地写入（处于抑制窗口内）。
fn is_suppressed_paths(
    suppress: &Arc<Mutex<HashMap<String, Suppression>>>,
    task_id: &str,
    paths: &HashSet<PathBuf>,
) -> bool {
    let mut map = suppress.lock().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = map.get(task_id) else {
        return false;
    };
    if entry.at.elapsed() > SUPPRESS_WINDOW {
        map.remove(task_id);
        return false;
    }
    if entry.writes.is_empty() {
        return false;
    }
    for p in paths {
        let rel = match p.strip_prefix(&entry.root) {
            Ok(r) => r.to_path_buf(),
            Err(_) => match p.canonicalize() {
                Ok(c) => match c.strip_prefix(&entry.root) {
                    Ok(r) => r.to_path_buf(),
                    Err(_) => return false,
                },
                Err(_) => return false,
            },
        };
        let rel_str = rel
            .components()
            .filter_map(|c| c.as_os_str().to_str())
            .collect::<Vec<_>>()
            .join("/");
        // 监听根目录自身的事件视为同步写入导致
        if rel_str.is_empty() {
            continue;
        }
        let suppressed = entry.writes.iter().any(|w| {
            rel_str == *w
                || rel_str.starts_with(&format!("{w}/"))
                || w.starts_with(&format!("{rel_str}/"))
        });
        if !suppressed {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SyncTask;
    use crate::sync::engine::{ConflictStrategy, SyncDirection};

    #[test]
    fn test_ignored_names() {
        for n in [
            ".DS_Store",
            ".git",
            ".swp",
            "~$报告.docx",
            "a.tmp",
            "b.TEMP",
            "c.swp",
            "d.part",
            "e.crdownload",
            "Thumbs.db",
            "desktop.ini",
        ] {
            assert!(is_ignored_name(n), "{n} 应被忽略");
        }
        for n in ["报告.docx", "a.pdf", "temp", "notes.txt", "archive.tar.gz"] {
            assert!(!is_ignored_name(n), "{n} 不应被忽略");
        }
    }

    #[test]
    fn test_filter_paths() {
        let p1 = PathBuf::from("/root/a.txt");
        let p2 = PathBuf::from("/root/.DS_Store");

        // 访问事件忽略
        assert!(filter_paths(&EventKind::Access(notify::event::AccessKind::Any), &[p1.clone()]).is_none());
        // 仅元数据变化忽略
        assert!(filter_paths(
            &EventKind::Modify(ModifyKind::Metadata(notify::event::MetadataKind::Any)),
            &[p1.clone()]
        )
        .is_none());
        // 创建 / 修改数据 / 重命名 / 删除均触发
        for kind in [
            EventKind::Create(notify::event::CreateKind::Any),
            EventKind::Modify(ModifyKind::Data(notify::event::DataChange::Any)),
            EventKind::Modify(ModifyKind::Name(notify::event::RenameMode::Any)),
            EventKind::Remove(notify::event::RemoveKind::Any),
        ] {
            assert_eq!(filter_paths(&kind, &[p1.clone()]), Some(vec![p1.clone()]));
        }
        // 全是噪声文件 → 不触发
        assert!(filter_paths(&EventKind::Create(notify::event::CreateKind::Any), &[p2]).is_none());
        // 混合 → 只保留有效路径
        assert_eq!(
            filter_paths(
                &EventKind::Create(notify::event::CreateKind::Any),
                &[PathBuf::from("/root/.DS_Store"), p1.clone()]
            ),
            Some(vec![p1])
        );
    }

    #[test]
    fn test_suppression_matching() {
        let root = std::env::temp_dir().join(format!("qfsync-sup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let root = root.canonicalize().unwrap();

        let suppress: Arc<Mutex<HashMap<String, Suppression>>> = Arc::new(Mutex::new(HashMap::new()));
        record_writes(&suppress, "t1", &root, &["sub/a.txt".to_string()]);

        let mut paths = HashSet::new();
        // 写入文件本身
        paths.insert(root.join("sub/a.txt"));
        assert!(is_suppressed_paths(&suppress, "t1", &paths));
        // 父目录元数据事件
        let mut paths = HashSet::new();
        paths.insert(root.join("sub"));
        assert!(is_suppressed_paths(&suppress, "t1", &paths));
        // 其他文件的事件不应被抑制
        let mut paths = HashSet::new();
        paths.insert(root.join("other.txt"));
        assert!(!is_suppressed_paths(&suppress, "t1", &paths));
        // 其他任务不抑制
        let mut paths = HashSet::new();
        paths.insert(root.join("sub/a.txt"));
        assert!(!is_suppressed_paths(&suppress, "t2", &paths));

        // 记录为空 → 清除抑制
        record_writes(&suppress, "t1", &root, &[]);
        let mut paths = HashSet::new();
        paths.insert(root.join("sub/a.txt"));
        assert!(!is_suppressed_paths(&suppress, "t1", &paths));

        std::fs::remove_dir_all(&root).ok();
    }

    fn record_writes(
        suppress: &Arc<Mutex<HashMap<String, Suppression>>>,
        task_id: &str,
        local_root: &Path,
        writes: &[String],
    ) {
        // 复用管理器逻辑的简化版本（测试不依赖 trigger 通道）
        let root = local_root
            .canonicalize()
            .unwrap_or_else(|_| local_root.to_path_buf());
        let mut map = suppress.lock().unwrap();
        if writes.is_empty() {
            map.remove(task_id);
        } else {
            map.insert(
                task_id.to_string(),
                Suppression {
                    root,
                    writes: writes.iter().cloned().collect(),
                    at: Instant::now(),
                },
            );
        }
    }

    #[tokio::test]
    async fn test_watcher_debounce_triggers_once() {
        let dir = std::env::temp_dir().join(format!("qfsync-watch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let (trigger_tx, mut trigger_rx) = mpsc::unbounded_channel::<SyncRequest>();
        let manager = WatcherManager::new(trigger_tx);
        let task = SyncTask {
            id: "t1".to_string(),
            name: "test".to_string(),
            local_path: dir.to_string_lossy().to_string(),
            remote_path: String::new(),
            direction: SyncDirection::LocalToRemote,
            conflict_strategy: ConflictStrategy::NewerWins,
            auto_sync: true,
            debounce_seconds: 1,
            excludes: Vec::new(),
            last_sync_at: None,
            last_result: None,
        };
        let statuses = manager.sync_watchers(std::slice::from_ref(&task));
        assert!(statuses.get("t1").map(|s| s.watching).unwrap_or(false));

        // 等 FSEvents 监听就绪
        tokio::time::sleep(Duration::from_millis(500)).await;

        // 连续快速写入多个文件，应合并为一次触发
        for i in 0..5 {
            std::fs::write(dir.join(format!("f{i}.txt")), "hello").unwrap();
            tokio::time::sleep(Duration::from_millis(80)).await;
        }

        let req = tokio::time::timeout(Duration::from_secs(6), trigger_rx.recv())
            .await
            .expect("应触发自动同步")
            .expect("通道应打开");
        assert_eq!(req.task_id, "t1");
        assert_eq!(req.trigger, SyncTrigger::Auto);

        // 模拟执行完成
        if let Some(reply) = req.reply {
            let _ = reply.send(Ok(SyncReport {
                uploaded: 0,
                downloaded: 0,
                deleted: 0,
                skipped: 0,
                conflicts: 0,
                failed: 0,
                errors: Vec::new(),
                local_writes: Vec::new(),
                changes: Vec::new(),
            }));
        }

        // 防抖期间的多文件写入只应产生这一次触发
        let extra = tokio::time::timeout(Duration::from_millis(1500), trigger_rx.recv()).await;
        assert!(extra.is_err(), "不应产生额外触发");

        manager.stop_all();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn test_watcher_ignores_noise_files() {
        let dir = std::env::temp_dir().join(format!("qfsync-watch2-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let (trigger_tx, mut trigger_rx) = mpsc::unbounded_channel::<SyncRequest>();
        let manager = WatcherManager::new(trigger_tx);
        let task = SyncTask {
            id: "t2".to_string(),
            name: "test".to_string(),
            local_path: dir.to_string_lossy().to_string(),
            remote_path: String::new(),
            direction: SyncDirection::LocalToRemote,
            conflict_strategy: ConflictStrategy::NewerWins,
            auto_sync: true,
            debounce_seconds: 1,
            excludes: Vec::new(),
            last_sync_at: None,
            last_result: None,
        };
        manager.sync_watchers(std::slice::from_ref(&task));
        tokio::time::sleep(Duration::from_millis(500)).await;

        std::fs::write(dir.join(".DS_Store"), "x").unwrap();
        std::fs::write(dir.join("~$temp.docx"), "x").unwrap();
        std::fs::write(dir.join("cache.tmp"), "x").unwrap();

        let res = tokio::time::timeout(Duration::from_millis(1800), trigger_rx.recv()).await;
        assert!(res.is_err(), "噪声文件不应触发同步");

        manager.stop_all();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn test_watcher_ignores_excluded_subdir() {
        let dir = std::env::temp_dir().join(format!("qfsync-watch3-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
        let root = dir.canonicalize().unwrap();

        let (trigger_tx, mut trigger_rx) = mpsc::unbounded_channel::<SyncRequest>();
        let manager = WatcherManager::new(trigger_tx);
        let task = SyncTask {
            id: "t3".to_string(),
            name: "test".to_string(),
            local_path: root.to_string_lossy().to_string(),
            remote_path: String::new(),
            direction: SyncDirection::LocalToRemote,
            conflict_strategy: ConflictStrategy::NewerWins,
            auto_sync: true,
            debounce_seconds: 1,
            excludes: vec!["node_modules".to_string()],
            last_sync_at: None,
            last_result: None,
        };
        manager.sync_watchers(std::slice::from_ref(&task));
        tokio::time::sleep(Duration::from_millis(500)).await;

        // 排除目录内的写入不应触发
        std::fs::write(dir.join("node_modules/pkg/a.js"), "x").unwrap();
        std::fs::create_dir_all(dir.join("node_modules/newdir")).unwrap();
        std::fs::write(dir.join("node_modules/newdir/b.js"), "x").unwrap();
        let res = tokio::time::timeout(Duration::from_millis(1800), trigger_rx.recv()).await;
        assert!(res.is_err(), "排除目录内的变更不应触发同步");

        // 普通目录内的写入仍然触发
        std::fs::write(dir.join("main.js"), "x").unwrap();
        let req = tokio::time::timeout(Duration::from_secs(6), trigger_rx.recv())
            .await
            .expect("排除目录外的变更应触发同步")
            .expect("通道应打开");
        assert_eq!(req.task_id, "t3");
        assert_eq!(req.trigger, SyncTrigger::Auto);

        manager.stop_all();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn test_pause_resume_state_and_token() {
        let dir = std::env::temp_dir().join(format!("qfsync-watch4-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let (trigger_tx, _trigger_rx) = mpsc::unbounded_channel::<SyncRequest>();
        let manager = WatcherManager::new(trigger_tx);
        let task = SyncTask {
            id: "t4".to_string(),
            name: "test".to_string(),
            local_path: dir.to_string_lossy().to_string(),
            remote_path: String::new(),
            direction: SyncDirection::LocalToRemote,
            conflict_strategy: ConflictStrategy::NewerWins,
            auto_sync: true,
            debounce_seconds: 1,
            excludes: Vec::new(),
            last_sync_at: None,
            last_result: None,
        };
        manager.sync_watchers(std::slice::from_ref(&task));
        assert!(!manager.is_paused("t4"));

        // 暂停：状态标记 + 取消令牌被触发
        let token = manager.cancel_token("t4");
        let st = manager.pause("t4");
        assert!(st.paused);
        assert!(manager.is_paused("t4"));
        assert!(token.is_cancelled());

        // 重新同步监听器配置（如保存任务）后，暂停状态仍保留
        let statuses = manager.sync_watchers(std::slice::from_ref(&task));
        assert!(statuses.get("t4").map(|s| s.paused).unwrap_or(false));

        // 恢复：暂停标记清除 + 取消令牌重置
        let st = manager.resume("t4");
        assert!(!st.paused);
        assert!(!manager.is_paused("t4"));
        assert!(!token.is_cancelled());

        // 删除任务后取消令牌与状态一并清理
        manager.pause("t4");
        manager.sync_watchers(&[]);
        assert!(!manager.is_paused("t4"));
        assert!(!manager.cancel_token("t4").is_cancelled());

        manager.stop_all();
        std::fs::remove_dir_all(&dir).ok();
    }
}
