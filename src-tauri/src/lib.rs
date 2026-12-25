//! qfsync 应用入口。
//!
//! 注册所有 Tauri command，桥接前端（Vue）与 Rust 后端。

mod backend;
mod config;
mod error;
mod pan115;
mod sync;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Weak};

use tauri::{Emitter, Manager};
use tokio::sync::mpsc;

use backend::pan115::Pan115Backend;
use backend::local::LocalBackend;
use backend::StorageBackend;
use config::{ConfigStore, SyncTask};
use error::{AppError, AppResult};
use pan115::{auth, DeviceCode, Pan115Client, QrStatus};
use sync::engine::{SyncDirection, SyncProgress};
use sync::history::SyncHistoryEntry;
use sync::state::AppState;
use sync::watcher::{SyncRequest, SyncTrigger, WatcherManager, WatcherStatus};
use sync::{SyncEngine, SyncReport};

// ============ 认证相关 command ============

/// 阶段 1：请求扫码登录的设备码与二维码内容。
#[tauri::command]
async fn pan115_request_qrcode() -> AppResult<QrCodePayload> {
    let device = auth::request_device_code(auth::DEFAULT_CLIENT_ID).await?;
    let payload = QrCodePayload {
        uid: device.uid.clone(),
        qrcode: device.qrcode.clone(),
    };
    save_device_session(device);
    Ok(payload)
}

/// 阶段 2：轮询扫码状态，返回是否已登录。
#[tauri::command]
async fn pan115_poll_login(state: tauri::State<'_, std::sync::Arc<AppState>>, uid: String) -> AppResult<PollResult> {
    // 由于 poll 需要 code_verifier，而 request 阶段生成的 verifier 需要跨请求保存。
    // 这里简化：用一个全局缓存保存未完成的 device 会话。
    let device = {
        let guard = DEVICE_SESSION.lock().unwrap();
        guard
            .as_ref()
            .filter(|d| d.uid == uid)
            .cloned()
            .ok_or_else(|| AppError::Other("扫码会话不存在或已过期，请重新发起".to_string()))?
    };

    let (status, token) = auth::poll_status(&device).await?;
    match status {
        QrStatus::Confirmed => {
            if let Some(t) = token {
                state.set_token(t.clone())?;
                return Ok(PollResult {
                    status: "confirmed".to_string(),
                    user_id: t.user_id,
                });
            }
            Ok(PollResult {
                status: "confirmed".to_string(),
                user_id: String::new(),
            })
        }
        QrStatus::Scanned => Ok(PollResult {
            status: "scanned".to_string(),
            user_id: String::new(),
        }),
        QrStatus::Expired => Ok(PollResult {
            status: "expired".to_string(),
            user_id: String::new(),
        }),
        QrStatus::Pending => Ok(PollResult {
            status: "pending".to_string(),
            user_id: String::new(),
        }),
    }
}

/// 检查当前登录态，必要时自动用 refresh_token 续期。
#[tauri::command]
async fn pan115_login_state(state: tauri::State<'_, std::sync::Arc<AppState>>) -> AppResult<LoginState> {
    match state.get_token() {
        Some(t) if !t.is_expired() => Ok(LoginState {
            logged_in: true,
            user_id: t.user_id,
        }),
        Some(t) => {
            // access_token 已过期，尝试用 refresh_token 续期
            match auth::refresh_token(&t.refresh_token).await {
                Ok(new) => {
                    state.set_token(new.clone())?;
                    Ok(LoginState {
                        logged_in: true,
                        user_id: new.user_id,
                    })
                }
                Err(_) => {
                    // 续期失败，视为未登录（但保留原 token 供前端提示）
                    Ok(LoginState {
                        logged_in: false,
                        user_id: String::new(),
                    })
                }
            }
        }
        None => Ok(LoginState {
            logged_in: false,
            user_id: String::new(),
        }),
    }
}

/// 退出登录。
#[tauri::command]
async fn pan115_logout(state: tauri::State<'_, std::sync::Arc<AppState>>) -> AppResult<()> {
    state.clear_token()?;
    Ok(())
}

// ============ 同步任务相关 command ============

/// 列出全部同步任务、当前选中任务与监听状态。
#[tauri::command]
async fn list_tasks(state: tauri::State<'_, Arc<AppState>>) -> AppResult<TasksPayload> {
    let file = state.tasks.load();
    Ok(TasksPayload {
        tasks: file.tasks,
        active_task_id: file.active_task_id,
        statuses: state.watchers.statuses(),
    })
}

/// 新建或更新同步任务，并按需启动/停止监听器。
#[tauri::command]
async fn save_task(
    state: tauri::State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    mut task: SyncTask,
) -> AppResult<SyncTask> {
    task.local_path = task.local_path.trim().to_string();
    task.remote_path = task.remote_path.trim().trim_matches('/').to_string();
    task.name = task.name.trim().to_string();
    task.excludes = crate::sync::exclude::normalize_excludes(&task.excludes);

    if task.local_path.is_empty() {
        return Err(AppError::Other("请先选择要同步的本地目录".to_string()));
    }
    let local = std::path::Path::new(&task.local_path);
    if !local.is_dir() {
        return Err(AppError::Other(format!(
            "本地目录不存在或不是目录: {}",
            task.local_path
        )));
    }
    if task.name.is_empty() {
        task.name = local
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("同步任务")
            .to_string();
    }
    task.debounce_seconds = task.debounce_seconds.clamp(2, 30);
    // 网盘 → 本地方向监听本地没有意义，强制关闭自动同步
    if !task.auto_sync_allowed() {
        task.auto_sync = false;
    }

    let saved = state.tasks.upsert(task)?;
    let file = state.tasks.load();
    let statuses = state.watchers.sync_watchers(&file.tasks);
    emit_statuses(&app, &statuses);
    Ok(saved)
}

/// 删除同步任务（同时停止其监听器）。
#[tauri::command]
async fn delete_task(
    state: tauri::State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    id: String,
) -> AppResult<()> {
    state.tasks.delete(&id)?;
    let file = state.tasks.load();
    let statuses = state.watchers.sync_watchers(&file.tasks);
    emit_statuses(&app, &statuses);
    Ok(())
}

/// 记住当前选中的任务。
#[tauri::command]
async fn set_active_task(
    state: tauri::State<'_, Arc<AppState>>,
    id: Option<String>,
) -> AppResult<()> {
    state.tasks.set_active(id)
}

/// 暂停任务：停止当前正在执行的同步，并暂停自动同步触发，直到重新开始同步。
#[tauri::command]
async fn pause_task(
    state: tauri::State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    task_id: String,
) -> AppResult<()> {
    let status = state.watchers.pause(&task_id);
    emit_status(&app, &task_id, &status);
    Ok(())
}

/// 恢复任务：解除暂停状态并重置取消令牌（重新开始同步前调用）。
#[tauri::command]
async fn resume_task(
    state: tauri::State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    task_id: String,
) -> AppResult<()> {
    let status = state.watchers.resume(&task_id);
    emit_status(&app, &task_id, &status);
    Ok(())
}

/// 手动触发指定任务的同步（与自动同步共用同一个串行执行器）。
#[tauri::command]
async fn run_task_sync(
    state: tauri::State<'_, Arc<AppState>>,
    task_id: String,
) -> AppResult<SyncReport> {
    let rx = state
        .watchers
        .request_sync(&task_id, SyncTrigger::Manual)
        .ok_or_else(|| AppError::Other("同步执行器不可用".to_string()))?;
    rx.await
        .map_err(|_| AppError::Other("同步任务被中断".to_string()))?
}

/// 列出同步历史记录（最新在前），可按任务过滤并限制条数。
#[tauri::command]
async fn list_sync_history(
    state: tauri::State<'_, Arc<AppState>>,
    task_id: Option<String>,
    limit: Option<usize>,
) -> AppResult<Vec<SyncHistoryEntry>> {
    Ok(state.history.list(task_id.as_deref(), limit))
}

/// 清空全部同步历史记录。
#[tauri::command]
async fn clear_sync_history(state: tauri::State<'_, Arc<AppState>>) -> AppResult<()> {
    state.history.clear()
}

/// 把同步报告格式化为一行摘要。
fn format_report(report: &SyncReport) -> String {
    format!(
        "上传 {}，下载 {}，删除 {}，跳过 {}，冲突 {}，失败 {}",
        report.uploaded,
        report.downloaded,
        report.deleted,
        report.skipped,
        report.conflicts,
        report.failed
    )
}

fn emit_status(app: &tauri::AppHandle, task_id: &str, status: &WatcherStatus) {
    let _ = app.emit(
        "task-status",
        TaskStatusEvent {
            task_id: task_id.to_string(),
            watching: status.watching,
            syncing: status.syncing,
            paused: status.paused,
            error: status.error.clone(),
        },
    );
}

fn emit_statuses(app: &tauri::AppHandle, statuses: &HashMap<String, WatcherStatus>) {
    for (task_id, status) in statuses {
        emit_status(app, task_id, status);
    }
}

/// 中央同步执行器：串行处理手动与自动同步请求，避免并发触发 115 接口限流。
async fn run_sync_worker(
    app: tauri::AppHandle,
    state: Weak<AppState>,
    mut rx: mpsc::UnboundedReceiver<SyncRequest>,
) {
    while let Some(req) = rx.recv().await {
        let Some(state) = state.upgrade() else {
            break;
        };
        // 任务已暂停：自动同步请求直接拒绝；手动点击「开始同步」视为重新启动任务
        if state.watchers.is_paused(&req.task_id) {
            if req.trigger == SyncTrigger::Manual {
                let status = state.watchers.resume(&req.task_id);
                emit_status(&app, &req.task_id, &status);
            } else {
                if let Some(reply) = req.reply {
                    let _ = reply.send(Err(AppError::Cancelled));
                }
                continue;
            }
        }
        let result = execute_task_sync(&app, &state, &req.task_id, req.trigger).await;
        if let Some(reply) = req.reply {
            let _ = reply.send(result);
        }
    }
}

/// 执行一次任务同步：维护同步中状态、记录结果、推送事件。
async fn execute_task_sync(
    app: &tauri::AppHandle,
    state: &Arc<AppState>,
    task_id: &str,
    trigger: SyncTrigger,
) -> AppResult<SyncReport> {
    let status = state.watchers.set_syncing(task_id, true);
    emit_status(app, task_id, &status);

    let task_snapshot = state.tasks.get(task_id);
    let started_at = chrono::Utc::now().timestamp();
    let result = execute_task_sync_inner(app, state, task_id).await;
    let now = chrono::Utc::now().timestamp();

    match &result {
        Ok(report) => {
            let summary = format_report(report);
            let _ = state
                .tasks
                .update_result(task_id, Some(now), Some(summary.clone()));
            // 记录本次同步写入本地的路径，供监听器抑制自触发事件
            if let Some(task) = state.tasks.get(task_id) {
                state.watchers.record_local_writes(
                    task_id,
                    std::path::Path::new(&task.local_path),
                    &report.local_writes,
                );
            }
            let _ = app.emit(
                "sync-finished",
                SyncFinishedEvent {
                    task_id: task_id.to_string(),
                    trigger,
                    ok: true,
                    cancelled: false,
                    report: Some(report.clone()),
                    error: None,
                    summary: Some(summary),
                    last_sync_at: Some(now),
                },
            );
        }
        Err(AppError::Cancelled) => {
            // 用户主动暂停：不算失败，保留上次成功同步时间，只记录「已暂停」
            let prev_at = state.tasks.get(task_id).and_then(|t| t.last_sync_at);
            let _ = state
                .tasks
                .update_result(task_id, prev_at, Some("已暂停".to_string()));
            let _ = app.emit(
                "sync-finished",
                SyncFinishedEvent {
                    task_id: task_id.to_string(),
                    trigger,
                    ok: false,
                    cancelled: true,
                    report: None,
                    error: Some("同步已暂停".to_string()),
                    summary: None,
                    last_sync_at: prev_at,
                },
            );
        }
        Err(e) => {
            let msg = e.to_string();
            let _ = state
                .tasks
                .update_result(task_id, Some(now), Some(format!("失败: {msg}")));
            let _ = app.emit(
                "sync-finished",
                SyncFinishedEvent {
                    task_id: task_id.to_string(),
                    trigger,
                    ok: false,
                    cancelled: false,
                    report: None,
                    error: Some(msg),
                    summary: None,
                    last_sync_at: Some(now),
                },
            );
        }
    }

    // 写入同步历史（记录时间、目录、方向、状态与文件明细），并通知前端刷新
    let entry = {
        let (task_name, local_path, remote_path, direction) = match &task_snapshot {
            Some(t) => (
                t.name.clone(),
                t.local_path.clone(),
                t.remote_path.clone(),
                t.direction,
            ),
            None => (
                String::new(),
                String::new(),
                String::new(),
                SyncDirection::LocalToRemote,
            ),
        };
        let trigger_str = match trigger {
            SyncTrigger::Manual => "manual",
            SyncTrigger::Auto => "auto",
        };
        let (report_opt, cancelled, error) = match &result {
            Ok(r) => (Some(r), false, None),
            Err(AppError::Cancelled) => (None, true, Some("同步已暂停".to_string())),
            Err(e) => (None, false, Some(e.to_string())),
        };
        SyncHistoryEntry::from_result(
            task_id,
            &task_name,
            &local_path,
            &remote_path,
            direction,
            trigger_str,
            started_at,
            now,
            report_opt,
            cancelled,
            error,
        )
    };
    if let Err(e) = state.history.add(entry.clone()) {
        eprintln!("[history] 保存同步历史失败: {e}");
    }
    let _ = app.emit("sync-history-updated", entry);

    let status = state.watchers.set_syncing(task_id, false);
    emit_status(app, task_id, &status);
    result
}

async fn execute_task_sync_inner(
    app: &tauri::AppHandle,
    state: &Arc<AppState>,
    task_id: &str,
) -> AppResult<SyncReport> {
    let task = state
        .tasks
        .get(task_id)
        .ok_or_else(|| AppError::Other("同步任务不存在".to_string()))?;
    let token = state.get_token().ok_or(AppError::NotLoggedIn)?;

    let local = Arc::new(LocalBackend::new(task.local_path.clone())) as Arc<dyn StorageBackend>;

    // 传入刷新回调：token 续期后写回 AppState 持久化
    let refresh_state = Arc::clone(state);
    let remote = Arc::new(Pan115Backend::new_with_refresh(token, Some(move |new_token| {
        let _ = refresh_state.set_token(new_token);
    }))) as Arc<dyn StorageBackend>;

    let remote_root = task.remote_path.trim_matches('/').to_string();

    // 双向同步基线按「本地目录|网盘目录」隔离
    let canonical_local = std::fs::canonicalize(&task.local_path)
        .unwrap_or_else(|_| PathBuf::from(&task.local_path));
    let pair_key = format!("{}|{}", canonical_local.display(), remote_root);

    let engine = SyncEngine::builder()
        .local(local)
        .remote(remote)
        .local_root(task.local_path.clone())
        .remote_root(remote_root)
        .state_store(Arc::clone(&state.sync_state))
        .pair_key(pair_key)
        .conflict_strategy(task.conflict_strategy)
        .excludes(task.excludes.clone())
        .cancel(state.watchers.cancel_token(task_id))
        .build()?;

    let app_handle = app.clone();
    let tid = task_id.to_string();
    let report = engine
        .run(task.direction, move |progress| {
            let _ = app_handle.emit(
                "sync-progress",
                SyncProgressEvent {
                    task_id: tid.clone(),
                    progress,
                },
            );
        })
        .await?;
    Ok(report)
}

/// 列出网盘目录（目录浏览器用）。
#[tauri::command]
async fn pan115_list(state: tauri::State<'_, std::sync::Arc<AppState>>, path: String) -> AppResult<Vec<backend::FileEntry>> {
    let token = state.get_token().ok_or_else(|| AppError::NotLoggedIn)?;
    // 带刷新回调：token 续期后写回 AppState 持久化，避免每次请求都重复刷新触发限流
    let refresh_state = std::sync::Arc::clone(&state);
    let backend = Pan115Backend::new_with_refresh(token, Some(move |new_token| {
        let _ = refresh_state.set_token(new_token);
    }));
    StorageBackend::list(&backend, &path).await
}

/// 在指定网盘目录下新建子目录。
#[tauri::command]
async fn pan115_mkdir(
    state: tauri::State<'_, std::sync::Arc<AppState>>,
    parent_path: String,
    name: String,
) -> AppResult<()> {
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err(AppError::Other("目录名不能为空".to_string()));
    }
    if name.contains('/') || name.contains('\\') {
        return Err(AppError::Other("目录名不能包含斜杠".to_string()));
    }
    let token = state.get_token().ok_or_else(|| AppError::NotLoggedIn)?;
    let refresh_state = std::sync::Arc::clone(&state);
    let backend = Pan115Backend::new_with_refresh(token, Some(move |new_token| {
        let _ = refresh_state.set_token(new_token);
    }));
    let full = if parent_path.trim().is_empty() {
        name
    } else {
        format!("{}/{}", parent_path.trim_matches('/'), name)
    };
    StorageBackend::mkdir(&backend, &full).await
}

/// 重命名网盘目录。
#[tauri::command]
async fn pan115_rename(
    state: tauri::State<'_, std::sync::Arc<AppState>>,
    path: String,
    new_name: String,
) -> AppResult<()> {
    let new_name = new_name.trim().to_string();
    if new_name.is_empty() {
        return Err(AppError::Other("目录名不能为空".to_string()));
    }
    if new_name.contains('/') || new_name.contains('\\') {
        return Err(AppError::Other("目录名不能包含斜杠".to_string()));
    }
    let token = state.get_token().ok_or_else(|| AppError::NotLoggedIn)?;
    let refresh_state = std::sync::Arc::clone(&state);
    let backend = Pan115Backend::new_with_refresh(token, Some(move |new_token| {
        let _ = refresh_state.set_token(new_token);
    }));
    let trimmed = path.trim_matches('/');
    // 计算父路径与目标路径
    let to_path = match trimmed.rsplit_once('/') {
        Some((parent, _)) => format!("{parent}/{new_name}"),
        None => new_name,
    };
    StorageBackend::rename(&backend, trimmed, &to_path).await
}

// ============ 本地目录相关 command ============

/// 列出本地同步根目录下某个相对路径的直接子目录（用于勾选排除目录）。
///
/// `rel` 为空表示同步根目录本身；只返回目录名，按「非隐藏在前、字典序」排序。
#[tauri::command]
async fn list_local_dirs(root: String, rel: String) -> AppResult<Vec<String>> {
    let root = root.trim().to_string();
    if root.is_empty() {
        return Err(AppError::Other("请先选择本地目录".to_string()));
    }
    read_subdirs(&PathBuf::from(root), &rel)
}

/// 读取 `root/rel` 下的直接子目录名。拒绝包含 `..` 的 `rel`，避免越界。
fn read_subdirs(root: &std::path::Path, rel: &str) -> AppResult<Vec<String>> {
    let rel = rel.trim().trim_matches('/');
    if rel.split('/').any(|seg| seg == "..") {
        return Err(AppError::Other("非法的目录路径".to_string()));
    }
    let dir = if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let entries =
        std::fs::read_dir(&dir).map_err(|e| AppError::Other(format!("读取本地目录失败: {e}")))?;
    let mut names: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };
        if !ft.is_dir() {
            continue;
        }
        if let Some(name) = entry.file_name().to_str() {
            names.push(name.to_string());
        }
    }
    // 隐藏目录（.git 等）排在后面，其余按不区分大小写的字典序
    names.sort_by(|a, b| {
        let ah = a.starts_with('.');
        let bh = b.starts_with('.');
        ah.cmp(&bh)
            .then_with(|| a.to_lowercase().cmp(&b.to_lowercase()))
            .then_with(|| a.cmp(b))
    });
    Ok(names)
}

/// 获取当前登录用户的账号信息。
#[tauri::command]
async fn pan115_user_info(state: tauri::State<'_, std::sync::Arc<AppState>>) -> AppResult<UserInfoPayload> {
    let token = state.get_token().ok_or_else(|| AppError::NotLoggedIn)?;
    let client = Pan115Client::new(token);
    let body = client.user_info().await?;
    let data = body.get("data").cloned().unwrap_or(serde_json::Value::Null);
    let user_name = data
        .get("user_name")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let user_id = data
        .get("user_id")
        .and_then(|v| v.as_i64())
        .map(|i| i.to_string())
        .unwrap_or_default();
    Ok(UserInfoPayload { user_name, user_id })
}

// ============ 数据结构 ============

/// 二维码载荷。
#[derive(serde::Serialize, Clone)]
struct QrCodePayload {
    uid: String,
    qrcode: String,
}

/// 轮询结果。
#[derive(serde::Serialize)]
struct PollResult {
    status: String,
    user_id: String,
}

/// 登录状态。
#[derive(serde::Serialize)]
struct LoginState {
    logged_in: bool,
    user_id: String,
}

/// 用户账号信息。
#[derive(serde::Serialize)]
struct UserInfoPayload {
    user_name: String,
    user_id: String,
}

/// 任务列表响应（含监听状态）。
#[derive(serde::Serialize)]
struct TasksPayload {
    tasks: Vec<SyncTask>,
    active_task_id: Option<String>,
    statuses: HashMap<String, WatcherStatus>,
}

/// 任务状态事件载荷。
#[derive(serde::Serialize, Clone)]
struct TaskStatusEvent {
    task_id: String,
    watching: bool,
    syncing: bool,
    paused: bool,
    error: Option<String>,
}

/// 同步进度事件载荷（带上 task_id，前端按任务过滤）。
#[derive(serde::Serialize, Clone)]
struct SyncProgressEvent {
    task_id: String,
    #[serde(flatten)]
    progress: SyncProgress,
}

/// 同步完成事件载荷。
#[derive(serde::Serialize, Clone)]
struct SyncFinishedEvent {
    task_id: String,
    trigger: SyncTrigger,
    ok: bool,
    cancelled: bool,
    report: Option<SyncReport>,
    error: Option<String>,
    summary: Option<String>,
    last_sync_at: Option<i64>,
}

/// 全局设备会话缓存（未完成的扫码会话）。
static DEVICE_SESSION: std::sync::Mutex<Option<DeviceCode>> = std::sync::Mutex::new(None);

/// 供测试/内部使用的：手动保存设备会话（在 request 时调用）。
fn save_device_session(device: DeviceCode) {
    let mut guard = DEVICE_SESSION.lock().unwrap();
    *guard = Some(device);
}

/// 初始化系统顶部状态栏托盘图标与菜单（macOS 菜单栏 / Windows 托盘区）。
///
/// 关闭主窗口后应用不退出：窗口隐藏、Dock 图标隐藏，仅保留状态栏图标后台运行
/// （自动同步监听与同步执行器不受影响）。左键点击图标或选择「显示主窗口」恢复窗口。
fn setup_tray(app: &tauri::App) -> tauri::Result<()> {
    use tauri::menu::{Menu, MenuItem};
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let show_item = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "退出 qfsync", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show_item, &quit_item])?;

    let mut builder = TrayIconBuilder::with_id("qfsync-tray")
        // 固定 autosave 名称：macOS 据此把状态项放入菜单栏并记住用户拖动后的位置
        .autosave_name("com.zcy.qfsync.tray")
        .tooltip("qfsync · 目录同步工具")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => show_main_window(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon() {
        // macOS 使用模板图标：跟随系统浅色/深色菜单栏自动反色
        #[cfg(target_os = "macos")]
        {
            builder = builder.icon_templated(icon.clone());
        }
        #[cfg(not(target_os = "macos"))]
        {
            builder = builder.icon(icon.clone());
        }
    }

    builder.build(app)?;
    Ok(())
}

/// 显示主窗口并切回前台：恢复 Dock 图标、取消最小化并聚焦。
fn show_main_window(app: &tauri::AppHandle) {
    #[cfg(target_os = "macos")]
    let _ = app.set_dock_visibility(true);
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .on_window_event(|window, event| {
            // 关闭主窗口时只隐藏不退出，应用驻留顶部状态栏后台运行
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" {
                    api.prevent_close();
                    let _ = window.hide();
                    #[cfg(target_os = "macos")]
                    {
                        let _ = window.app_handle().set_dock_visibility(false);
                    }
                }
            }
        })
        .setup(|app| {
            // 系统顶部状态栏托盘图标
            setup_tray(app)?;

            // 初始化应用状态：定位数据目录并加载已保存的登录态
            let data_dir = app
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| std::path::PathBuf::from("."));
            // 上传分片断点续传状态目录（启动时顺带清理过期断点）
            pan115::resume::set_resume_dir(data_dir.join("upload_resume"));
            pan115::resume::cleanup_old(30);
            let store = ConfigStore::new(data_dir);

            // 同步请求通道：监听器与手动同步命令都通过它提交给中央执行器
            let (trigger_tx, trigger_rx) = mpsc::unbounded_channel::<SyncRequest>();
            let watchers = WatcherManager::new(trigger_tx);
            let state = Arc::new(AppState::new(store, watchers));
            state.load_from_disk();
            app.manage(Arc::clone(&state));

            // 启动中央同步执行器
            let worker_state = Arc::downgrade(&state);
            let worker_app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                run_sync_worker(worker_app, worker_state, trigger_rx).await;
            });

            // 恢复上次保存的自动同步监听
            let file = state.tasks.load();
            state.watchers.sync_watchers(&file.tasks);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            pan115_request_qrcode,
            pan115_poll_login,
            pan115_login_state,
            pan115_logout,
            pan115_user_info,
            list_tasks,
            save_task,
            delete_task,
            set_active_task,
            pause_task,
            resume_task,
            run_task_sync,
            list_sync_history,
            clear_sync_history,
            list_local_dirs,
            pan115_list,
            pan115_mkdir,
            pan115_rename,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app_handle, event| match event {
            // 退出时停止所有目录监听器
            tauri::RunEvent::Exit => {
                if let Some(state) = app_handle.try_state::<Arc<AppState>>() {
                    state.watchers.stop_all();
                }
            }
            // 用户从访达 / 启动台再次打开应用时，恢复主窗口
            #[cfg(target_os = "macos")]
            tauri::RunEvent::Reopen { .. } => show_main_window(app_handle),
            _ => {}
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_read_subdirs_lists_only_dirs_sorted() {
        let root = std::env::temp_dir().join(format!("qfsync-dirs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("beta")).unwrap();
        std::fs::create_dir_all(root.join("Alpha")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("beta/nested")).unwrap();
        std::fs::write(root.join("file.txt"), "x").unwrap();

        let top = read_subdirs(&root, "").unwrap();
        assert_eq!(top, vec!["Alpha", "beta", ".git"]);

        let nested = read_subdirs(&root, "beta").unwrap();
        assert_eq!(nested, vec!["nested"]);

        // 越界路径被拒绝
        assert!(read_subdirs(&root, "../etc").is_err());
        // 不存在的目录返回错误
        assert!(read_subdirs(&root, "missing").is_err());

        std::fs::remove_dir_all(&root).ok();
    }
}
