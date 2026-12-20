//! 115 网盘 API 客户端。
//!
//! 封装官方开放接口的文件操作（列目录、建目录、上传、下载、删除、移动），
//! 鉴权使用 Bearer access_token。

use serde::{Deserialize, Serialize};

use super::auth::{refresh_token, TokenSet};
use crate::error::{AppError, AppResult};

/// 开放接口基地址。
const API_BASE: &str = "https://proapi.115.com";

/// 列目录
const API_FILES: &str = "/open/ufile/files";
/// 建目录
const API_MKDIR: &str = "/open/folder/add";
/// 获取文件下载直链
const API_DOWNURL: &str = "/open/ufile/downurl";
/// 删除
const API_DELETE: &str = "/open/ufile/delete";
/// 移动（批量移动，参数 file_ids + to_cid）
const API_MOVE: &str = "/open/ufile/move";
/// 重命名/更新文件或目录（参数 file_id + file_name）
const API_UPDATE: &str = "/open/ufile/update";
/// 上传：获取 token（STS 凭证）
const API_UPLOAD_GET_TOKEN: &str = "/open/upload/get_token";
/// 上传：初始化（秒传/断点续传入口）
const API_UPLOAD_INIT: &str = "/open/upload/init";
/// 查询用户信息（验证 token 是否有效）
const API_USER_INFO: &str = "/open/user/info";

/// 115 客户端，持有 token 与 reqwest client。
pub struct Pan115Client {
    client: reqwest::Client,
    token: std::sync::Mutex<TokenSet>,
    /// token 刷新后的回调（用于持久化新 token）
    on_refresh: Option<std::sync::Arc<dyn Fn(TokenSet) + Send + Sync>>,
    /// 刷新互斥锁，防止并发请求同时刷新触发限流
    refresh_lock: tokio::sync::Mutex<()>,
}

/// 115 返回的远端文件条目。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteFile {
    /// 文件 ID
    #[serde(alias = "fid")]
    pub file_id: String,
    /// 分类 ID（目录通常为 0）
    #[serde(alias = "cid", default)]
    pub category_id: String,
    /// 文件名
    #[serde(alias = "fn")]
    pub name: String,
    /// 大小（目录条目可能没有 fs 字段，默认空）
    #[serde(alias = "fs", default)]
    pub size: String,
    /// 是否为文件夹（fc=0 或 cid=0）
    #[serde(alias = "fc", default)]
    pub file_category: String,
    /// 提取码（下载用）
    #[serde(alias = "pc", default)]
    pub pick_code: String,
    /// 修改时间（Unix 秒）
    #[serde(alias = "upt", default)]
    pub time: Option<i64>,
    /// 修改时间字符串
    #[serde(alias = "t", default)]
    pub time_str: Option<String>,
}

impl Pan115Client {
    pub fn new(token: TokenSet) -> Self {
        Self {
            client: reqwest::Client::builder()
                .user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) qfsync/0.1")
                .build()
                .unwrap_or_default(),
            token: std::sync::Mutex::new(token),
            on_refresh: None,
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// 设置 token 刷新回调。
    pub fn with_refresh_callback<F>(mut self, cb: F) -> Self
    where
        F: Fn(TokenSet) + Send + Sync + 'static,
    {
        self.on_refresh = Some(std::sync::Arc::new(cb));
        self
    }

    /// 获取当前 access_token（必要时自动刷新）。
    async fn access_token(&self) -> AppResult<String> {
        let expired = self.token.lock().unwrap().is_expired();
        if expired {
            // 串行化刷新，避免并发请求同时刷新触发 115 限流
            let _guard = self.refresh_lock.lock().await;
            // 二次检查：拿到锁后 token 可能已被其他请求刷新过了
            let expired = self.token.lock().unwrap().is_expired();
            if expired {
                let rt = self.token.lock().unwrap().refresh_token.clone();
                let new = refresh_token(&rt).await?;
                *self.token.lock().unwrap() = new.clone();
                // 通知刷新回调（持久化）
                if let Some(cb) = &self.on_refresh {
                    cb(new);
                }
            }
        }
        Ok(self.token.lock().unwrap().access_token.clone())
    }

    /// 统一请求封装，附带 Bearer 鉴权与错误检查。
    ///
    /// GET 请求参数放 URL query string；POST 请求参数放 form body
    /// （115 的部分写接口如 `/open/ufile/update` 要求参数在 body 里，
    /// 放 query string 会报「参数错误」）。
    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, String)],
    ) -> AppResult<serde_json::Value> {
        let token = self.access_token().await?;
        let url = format!("{API_BASE}{path}");
        let mut req = self.client.request(method.clone(), &url).bearer_auth(&token);

        if method == reqwest::Method::GET {
            req = req.query(query);
        } else {
            req = req.form(query);
        }

        // 额外带上 user-agent 以规避部分限制
        req = req.header(
            "User-Agent",
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) qfsync/0.1",
        );
        let resp = req.send().await?;
        let body: serde_json::Value = resp.json().await?;

        let state = body
            .get("state")
            .map(super::auth::is_state_ok)
            .unwrap_or(true);
        if !state {
            let msg = body
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("接口错误");
            eprintln!("[qfsync-debug] request failed path={path} body={body}");
            return Err(AppError::Pan115(msg.to_string()));
        }
        Ok(body)
    }

    /// 查询用户信息，验证登录态。
    pub async fn user_info(&self) -> AppResult<serde_json::Value> {
        self.request(reqwest::Method::GET, API_USER_INFO, &[])
            .await
    }

    /// 列出指定目录下的所有条目。
    ///
    /// `cid` 为目录 ID，根目录为 "0"。
    pub async fn list_dir(&self, cid: &str) -> AppResult<Vec<RemoteFile>> {
        let body = self
            .request(
                reqwest::Method::GET,
                API_FILES,
                &[
                    ("cid", cid.to_string()),
                    ("limit", "1150".to_string()),
                    ("show_dir", "1".to_string()),
                ],
            )
            .await?;

        // 115 返回结构：{ "state": true, "data": [ {fid, fc, fn, fs, ...}, ... ] }
        // data 直接是条目数组。
        let list = body
            .get("data")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        let mut files = Vec::new();
        for item in list {
            if let Ok(f) = serde_json::from_value::<RemoteFile>(item) {
                files.push(f);
            }
        }
        Ok(files)
    }

    /// 创建目录，返回新目录 ID。
    pub async fn mkdir(&self, parent_cid: &str, name: &str) -> AppResult<String> {
        let body = self
            .request(
                reqwest::Method::POST,
                API_MKDIR,
                &[
                    ("pid", parent_cid.to_string()),
                    ("file_name", name.to_string()),
                ],
            )
            .await?;
        let data = body.get("data").cloned().unwrap_or(serde_json::Value::Null);
        let cid = data
            .get("file_id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| AppError::Pan115("创建目录失败".to_string()))?;
        Ok(cid)
    }

    /// 删除文件或目录。
    ///
    /// 115 的删除接口统一为 `/open/ufile/delete`，参数为 `file_ids`（可批量，逗号分隔）。
    pub async fn delete(&self, file_id: &str, _is_dir: bool) -> AppResult<()> {
        self.request(
            reqwest::Method::POST,
            API_DELETE,
            &[("file_ids", file_id.to_string())],
        )
        .await?;
        Ok(())
    }

    /// 重命名文件或目录。
    ///
    /// 使用 `/open/ufile/update` 接口，参数为 `file_id` + `file_name`。
    pub async fn rename(&self, file_id: &str, _to_cid: &str, new_name: &str) -> AppResult<()> {
        eprintln!("[qfsync-debug] rename file_id={file_id:?} new_name={new_name:?}");
        self.request(
            reqwest::Method::POST,
            API_UPDATE,
            &[
                ("file_id", file_id.to_string()),
                ("file_name", new_name.to_string()),
            ],
        )
        .await?;
        Ok(())
    }

    /// 获取文件下载直链。
    pub async fn download_url(&self, pick_code: &str) -> AppResult<String> {
        let body = self
            .request(
                reqwest::Method::GET,
                API_DOWNURL,
                &[("pick_code", pick_code.to_string())],
            )
            .await?;
        let data = body.get("data").cloned().unwrap_or(serde_json::Value::Null);
        let url = data
            .get("url")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| AppError::Pan115("获取下载链接失败".to_string()))?;
        Ok(url)
    }

    /// 下载指定 URL 的内容到字节。
    pub async fn download_bytes(&self, url: &str) -> AppResult<Vec<u8>> {
        let resp = self.client.get(url).send().await?;
        let bytes = resp.bytes().await?;
        Ok(bytes.to_vec())
    }

    /// 上传文件到指定目录。
    ///
    /// 流程：初始化（支持秒传）→ 若需真实上传则走 OSS 直传（小文件 PutObject / 大文件分片）。
    pub async fn upload(
        &self,
        local_path: &std::path::Path,
        cid: &str,
        on_progress: Option<&crate::backend::ProgressCallback<'_>>,
    ) -> AppResult<()> {
        let file_name = local_path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| AppError::Other("无效文件名".to_string()))?
            .to_string();

        let size = std::fs::metadata(local_path)?.len();
        let file_id = sha1_file(local_path)?;

        // 上传初始化（target 需加 U_1_ 前缀）
        let body = self
            .request(
                reqwest::Method::POST,
                API_UPLOAD_INIT,
                &[
                    ("filename", file_name),
                    ("filesize", size.to_string()),
                    ("target", format!("U_1_{cid}")),
                    ("fileid", file_id),
                ],
            )
            .await?;

        let data = body.get("data").cloned().unwrap_or(serde_json::Value::Null);
        let status = data
            .get("status")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);

        match status {
            2 => {
                // 秒传成功
                if let Some(cb) = on_progress {
                    cb(size, size);
                }
                Ok(())
            }
            1 => {
                // 需要真实上传，走 STS + OSS 直传
                self.upload_via_oss(&data, local_path, size, on_progress)
                    .await
            }
            _ => Err(AppError::Pan115(format!(
                "上传初始化失败: {}",
                body
            ))),
        }
    }

    /// 通过 OSS 直传真实上传文件字节（小文件单传，大文件分片）。
    async fn upload_via_oss(
        &self,
        init_data: &serde_json::Value,
        local_path: &std::path::Path,
        size: u64,
        on_progress: Option<&crate::backend::ProgressCallback<'_>>,
    ) -> AppResult<()> {
        // 解析 init 返回的 OSS 目标信息
        let bucket = init_data
            .get("bucket")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let object = init_data
            .get("object")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();

        // callback 可能是对象或数组，取其中的 callback / callback_var 字符串
        let (callback, callback_var) = parse_callback(init_data)?;

        // 获取 STS 临时凭证
        let token_body = self
            .request(reqwest::Method::GET, API_UPLOAD_GET_TOKEN, &[])
            .await?;
        let token_data = token_body
            .get("data")
            .cloned()
            .unwrap_or(serde_json::Value::Null);

        let access_key_id = token_data
            .get("AccessKeyId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| AppError::Pan115("获取 STS 凭证失败: 缺少 AccessKeyId".to_string()))?
            .to_string();
        let access_key_secret = token_data
            .get("AccessKeySecret")
            .and_then(|v| v.as_str())
            .ok_or_else(|| AppError::Pan115("获取 STS 凭证失败: 缺少 AccessKeySecret".to_string()))?
            .to_string();
        let security_token = token_data
            .get("SecurityToken")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        // endpoint 字段可能带或不带 https:// 前缀
        let endpoint = token_data
            .get("endpoint")
            .or_else(|| token_data.get("Endpoint"))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .to_string();

        if endpoint.is_empty() {
            return Err(AppError::Pan115("获取 STS 凭证失败: 缺少 endpoint".to_string()));
        }

        let cred = super::oss::StsCredential {
            access_key_id,
            access_key_secret,
            security_token,
            endpoint,
        };
        let target = super::oss::OssTarget {
            bucket,
            object,
            callback,
            callback_var,
        };

        // 分片阈值：100MB 以上走分片
        const THRESHOLD: u64 = 100 * 1024 * 1024;
        super::oss::upload_file(
            &self.client,
            &cred,
            &target,
            local_path,
            size,
            THRESHOLD,
            on_progress,
        )
        .await
    }
}

/// 从 init 响应解析 callback / callback_var。
///
/// 115 返回的 callback 字段可能是一个对象，也可能是数组（StructOrArray），
/// 这里兼容两种结构。
fn parse_callback(data: &serde_json::Value) -> AppResult<(String, String)> {
    let callback = data.get("callback").cloned().unwrap_or(serde_json::Value::Null);

    // 对象形式: {"callback": "...", "callback_var": "..."}
    if let Some(cb) = callback.get("callback").and_then(|v| v.as_str()) {
        let var = callback
            .get("callback_var")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        return Ok((cb.to_string(), var.to_string()));
    }

    // 数组形式: [{"callback": "...", "callback_var": "..."}]
    if let Some(arr) = callback.as_array() {
        if let Some(first) = arr.first() {
            if let Some(cb) = first.get("callback").and_then(|v| v.as_str()) {
                let var = first
                    .get("callback_var")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                return Ok((cb.to_string(), var.to_string()));
            }
        }
    }

    Err(AppError::Pan115(
        "解析上传回调参数失败: callback 字段缺失".to_string(),
    ))
}

/// 计算文件 SHA1（115 秒传用）。
fn sha1_file(path: &std::path::Path) -> AppResult<String> {
    use sha1::Digest as _;
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = sha1::Sha1::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}
