//! 115 网盘认证模块。
//!
//! 使用官方 OAuth 2.0 + PKCE「设备码授权」流程（无后端客户端场景）：
//! 1. 生成随机 `code_verifier`，计算 `code_challenge`
//! 2. 请求设备码与二维码内容
//! 3. 用户用 115 App 扫码授权
//! 4. 用 `code_verifier` 换取 `access_token` / `refresh_token`
//!
//! 参考: https://www.yuque.com/115yun/open/shtpzfhewv5nag11

use base64::{engine::general_purpose::STANDARD as B64_STD, Engine as _};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{AppError, AppResult};

/// 判断 115 接口响应中的 `state` 字段是否为「成功」。
///
/// 115 接口的 `state` 字段既可能是布尔值（`true`/`false`），也可能是数字
/// （`1`/`0`），这里统一兼容处理。
pub(crate) fn is_state_ok(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::Number(n) => n.as_i64().map(|i| i != 0).unwrap_or(false),
        serde_json::Value::String(s) => s == "1" || s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

/// 官方开放接口的 AppID（社区公开值，p115client 默认）。
pub const DEFAULT_CLIENT_ID: &str = "100195125";

const AUTH_DEVICE_CODE_URL: &str = "https://passportapi.115.com/open/authDeviceCode";
const DEVICE_CODE_TO_TOKEN_URL: &str = "https://passportapi.115.com/open/deviceCodeToToken";
const REFRESH_TOKEN_URL: &str = "https://passportapi.115.com/open/refreshToken";
const QR_CODE_STATUS_URL: &str = "https://qrcodeapi.115.com/get/status/";

/// 生成 43~128 位的随机 `code_verifier`（标准 base64，带填充）。
fn gen_code_verifier() -> String {
    let mut bytes = [0u8; 64];
    rand::thread_rng().fill_bytes(&mut bytes);
    B64_STD.encode(bytes)
}

/// 计算 PKCE `code_challenge` = base64(sha256(verifier))（标准 base64，带填充）。
fn calc_code_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    B64_STD.encode(digest)
}

/// 设备码授权阶段 1 的响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceCode {
    /// 设备码，轮询与换 token 时使用
    pub uid: String,
    /// 二维码内容（字符串，前端据此生成二维码）
    pub qrcode: String,
    /// 轮询签名
    pub sign: String,
    /// 校验时间戳
    pub time: u64,
    /// 本地保存的 code_verifier，换 token 时使用
    #[serde(skip)]
    pub code_verifier: String,
}

/// 扫码状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QrStatus {
    /// 等待扫码
    Pending,
    /// 已扫码待确认
    Scanned,
    /// 已授权（登录成功）
    Confirmed,
    /// 已取消 / 过期
    Expired,
}

/// 令牌信息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenSet {
    pub access_token: String,
    pub refresh_token: String,
    /// access_token 过期时间（Unix 秒）
    pub expires_at: i64,
    /// 用户 ID
    pub user_id: String,
}

impl TokenSet {
    pub fn is_expired(&self) -> bool {
        let now = chrono::Utc::now().timestamp();
        self.expires_at <= now + 60
    }
}

/// 阶段 1：请求设备码与二维码。
pub async fn request_device_code(client_id: &str) -> AppResult<DeviceCode> {
    let verifier = gen_code_verifier();
    let challenge = calc_code_challenge(&verifier);

    let client = reqwest::Client::new();
    let resp = client
        .post(AUTH_DEVICE_CODE_URL)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .form(&[
            ("client_id", client_id),
            ("code_challenge", &challenge),
            ("code_challenge_method", "sha256"),
        ])
        .send()
        .await?;

    let body: serde_json::Value = resp.json().await?;
    let state = body.get("state").map(is_state_ok).unwrap_or(false);
    if !state {
        let msg = body
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("未知错误");
        return Err(AppError::Pan115(msg.to_string()));
    }

    let data = body
        .get("data")
        .cloned()
        .unwrap_or(serde_json::Value::Null);

    Ok(DeviceCode {
        uid: data
            .get("uid")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        qrcode: data
            .get("qrcode")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        sign: data
            .get("sign")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        time: data
            .get("time")
            .and_then(|v| v.as_u64())
            .unwrap_or_default(),
        code_verifier: verifier,
    })
}

/// 阶段 2：轮询扫码状态。
///
/// 返回 `(QrStatus, Option<TokenSet>)`：已授权时携带 token。
pub async fn poll_status(device: &DeviceCode) -> AppResult<(QrStatus, Option<TokenSet>)> {
    // 注意：uid 是 query 参数，不是路径参数。正确地址形如
    // https://qrcodeapi.115.com/get/status/?uid=xxx&time=xxx&sign=xxx
    let client = reqwest::Client::new();
    let resp = client
        .get(QR_CODE_STATUS_URL)
        .query(&[
            ("uid", device.uid.as_str()),
            ("time", &device.time.to_string()),
            ("sign", device.sign.as_str()),
        ])
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await?;

    let body: serde_json::Value = resp.json().await?;
    // 状态码: 0=等待扫码, 1=已扫码待确认, 2=已授权, -1=过期/取消
    let status = body
        .get("status")
        .or_else(|| body.get("data").and_then(|d| d.get("status")))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    match status {
        0 => Ok((QrStatus::Pending, None)),
        1 => Ok((QrStatus::Scanned, None)),
        2 => {
            // 已授权，换取 token
            let token = exchange_token(device).await?;
            Ok((QrStatus::Confirmed, Some(token)))
        }
        _ => Ok((QrStatus::Expired, None)),
    }
}

/// 阶段 3：用 code_verifier 换取 token。
async fn exchange_token(device: &DeviceCode) -> AppResult<TokenSet> {
    let client = reqwest::Client::new();
    let resp = client
        .post(DEVICE_CODE_TO_TOKEN_URL)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .form(&[
            ("uid", device.uid.as_str()),
            ("code_verifier", device.code_verifier.as_str()),
        ])
        .send()
        .await?;

    let body: serde_json::Value = resp.json().await?;
    let state = body.get("state").map(is_state_ok).unwrap_or(false);
    if !state {
        let msg = body
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("换取 token 失败");
        return Err(AppError::Pan115(msg.to_string()));
    }
    let data = body
        .get("data")
        .cloned()
        .unwrap_or(serde_json::Value::Null);

    let access_token = data
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| AppError::Pan115(format!("换取 token 失败: {body}")))?;

    let refresh_token = data
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();

    // expires_in 单位秒，默认 30 天
    let expires_in = data
        .get("expires_in")
        .and_then(|v| v.as_i64())
        .unwrap_or(2_592_000);
    let expires_at = chrono::Utc::now().timestamp() + expires_in;

    let user_id = data
        .get("user_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();

    Ok(TokenSet {
        access_token: access_token.to_string(),
        refresh_token,
        expires_at,
        user_id,
    })
}

/// 刷新 access_token。
pub async fn refresh_token(refresh_token: &str) -> AppResult<TokenSet> {
    let client = reqwest::Client::new();
    let resp = client
        .post(REFRESH_TOKEN_URL)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .form(&[("refresh_token", refresh_token)])
        .send()
        .await?;

    let body: serde_json::Value = resp.json().await?;
    let state = body.get("state").map(is_state_ok).unwrap_or(false);
    if !state {
        let msg = body
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("刷新失败");
        return Err(AppError::Pan115(msg.to_string()));
    }
    let data = body.get("data").cloned().unwrap_or(serde_json::Value::Null);

    let access_token = data
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| AppError::Pan115("刷新 token 失败".to_string()))?
        .to_string();

    let new_refresh = data
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .unwrap_or(refresh_token)
        .to_string();

    let expires_in = data
        .get("expires_in")
        .and_then(|v| v.as_i64())
        .unwrap_or(2_592_000);
    let expires_at = chrono::Utc::now().timestamp() + expires_in;

    let user_id = data
        .get("user_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();

    Ok(TokenSet {
        access_token,
        refresh_token: new_refresh,
        expires_at,
        user_id,
    })
}
