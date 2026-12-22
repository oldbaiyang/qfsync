//! 统一错误类型，跨模块使用。

use thiserror::Error;

/// 应用统一错误类型。
///
/// 通过 `#[derive(serde::Serialize)]` 让错误能作为 Tauri command 的返回值
/// 序列化回前端展示。
#[derive(Debug, Error)]
pub enum AppError {
    #[error("网络请求失败: {0}")]
    Http(#[from] reqwest::Error),

    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON 解析失败: {0}")]
    Json(#[from] serde_json::Error),

    #[error("115 接口返回错误: {0}")]
    Pan115(String),

    #[error("未登录或登录态已失效")]
    NotLoggedIn,

    #[error("二维码登录已过期，请重新发起")]
    QrCodeExpired,

    #[error("二维码尚未被扫描")]
    QrCodePending,

    #[error("配置错误: {0}")]
    Config(String),

    #[error("同步错误: {0}")]
    Sync(String),

    #[error("同步已暂停")]
    Cancelled,

    #[error("{0}")]
    Other(String),
}

/// 便于 Tauri command 序列化错误给前端的结构。
///
/// Tauri 的 `Result<T, E>` 要求 E 实现 `Serialize`，这里通过 `impl Serialize`
/// 把错误转成字符串形式。
impl serde::Serialize for AppError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

pub type AppResult<T> = Result<T, AppError>;
