//! qfsync 应用入口。
//!
//! 注册所有 Tauri command，桥接前端（Vue）与 Rust 后端。

mod backend;
mod config;
mod error;
mod pan115;
mod sync;

use std::sync::Arc;

use tauri::{Emitter, Manager};

use backend::pan115::Pan115Backend;
use backend::local::LocalBackend;
use backend::StorageBackend;
use config::ConfigStore;
use error::{AppError, AppResult};
use pan115::{auth, DeviceCode, Pan115Client, QrStatus};
use sync::state::AppState;
use sync::{SyncDirection, SyncEngine, SyncReport};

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

// ============ 同步相关 command ============

/// 执行同步（MVP：本地 → 网盘）。
#[tauri::command]
async fn run_sync(
    state: tauri::State<'_, std::sync::Arc<AppState>>,
    local_path: String,
    remote_path: Option<String>,
    direction: String,
    app: tauri::AppHandle,
) -> AppResult<SyncReport> {
    let token = state
        .get_token()
        .ok_or_else(|| AppError::NotLoggedIn)?;

    let local = Arc::new(LocalBackend::new(local_path.clone())) as Arc<dyn backend::StorageBackend>;

    // 传入刷新回调：token 续期后写回 AppState 持久化
    let refresh_state = Arc::clone(&state);
    let remote = Arc::new(Pan115Backend::new_with_refresh(token, Some(move |new_token| {
        let _ = refresh_state.set_token(new_token);
    }))) as Arc<dyn backend::StorageBackend>;

    let dir = match direction.as_str() {
        "local_to_remote" => SyncDirection::LocalToRemote,
        "remote_to_local" => SyncDirection::RemoteToLocal,
        "bidirectional" => SyncDirection::Bidirectional,
        _ => SyncDirection::LocalToRemote,
    };

    let remote_root = remote_path.unwrap_or_default();

    let engine = SyncEngine::builder()
        .local(local)
        .remote(remote)
        .local_root(local_path)
        .remote_root(remote_root)
        .build()?;

    let report = engine
        .run(dir, move |progress| {
            let _ = app.emit("sync-progress", progress);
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
    let backend = Pan115Backend::new(token);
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
    let backend = Pan115Backend::new(token);
    let trimmed = path.trim_matches('/');
    // 计算父路径与目标路径
    let to_path = match trimmed.rsplit_once('/') {
        Some((parent, _)) => format!("{parent}/{new_name}"),
        None => new_name,
    };
    StorageBackend::rename(&backend, trimmed, &to_path).await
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

/// 全局设备会话缓存（未完成的扫码会话）。
static DEVICE_SESSION: std::sync::Mutex<Option<DeviceCode>> = std::sync::Mutex::new(None);

/// 供测试/内部使用的：手动保存设备会话（在 request 时调用）。
fn save_device_session(device: DeviceCode) {
    let mut guard = DEVICE_SESSION.lock().unwrap();
    *guard = Some(device);
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .setup(|app| {
            // 初始化应用状态：定位数据目录并加载已保存的登录态
            let data_dir = app
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| std::path::PathBuf::from("."));
            let store = ConfigStore::new(data_dir);
            let state = AppState::new(store);
            state.load_from_disk();
            app.manage(std::sync::Arc::new(state));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            pan115_request_qrcode,
            pan115_poll_login,
            pan115_login_state,
            pan115_logout,
            pan115_user_info,
            run_sync,
            pan115_list,
            pan115_mkdir,
            pan115_rename,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
