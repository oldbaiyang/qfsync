//! 115 网盘 API 客户端。
//!
//! 封装官方开放接口的文件操作（列目录、建目录、上传、下载、删除、移动），
//! 鉴权使用 Bearer access_token。

use std::time::Duration;

use serde::Serialize;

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

/// 115 开放接口最小请求间隔（约 2 次/秒），避免触发访问频率限制。
const MIN_REQUEST_INTERVAL: Duration = Duration::from_millis(500);
/// 触发限流后允许放慢到的最大间隔。
const MAX_REQUEST_INTERVAL: Duration = Duration::from_secs(5);
/// 触发限流后的最大重试次数（退避 2s/4s/8s/16s）。
const MAX_RATE_LIMIT_RETRIES: u32 = 4;

/// 请求限速状态。
struct RateState {
    /// 下一次允许发起请求的时间
    next_at: tokio::time::Instant,
    /// 当前请求间隔（成功时逐步回落到 MIN_REQUEST_INTERVAL，限流时翻倍）
    interval: Duration,
}

/// 115 客户端，持有 token 与 reqwest client。
pub struct Pan115Client {
    client: reqwest::Client,
    token: std::sync::Mutex<TokenSet>,
    /// token 刷新后的回调（用于持久化新 token）
    on_refresh: Option<std::sync::Arc<dyn Fn(TokenSet) + Send + Sync>>,
    /// 刷新互斥锁，防止并发请求同时刷新触发限流
    refresh_lock: tokio::sync::Mutex<()>,
    /// 请求限速状态（115 开放接口有访问频率限制）
    rate: tokio::sync::Mutex<RateState>,
}

/// 115 返回的远端文件条目。
#[derive(Debug, Clone, Serialize)]
pub struct RemoteFile {
    /// 文件 ID
    pub file_id: String,
    /// 分类 ID
    pub category_id: String,
    /// 文件名
    pub name: String,
    /// 大小（统一为字符串，目录为空串）
    pub size: String,
    /// 是否为文件夹（fc=0 表示目录，fc=1 表示文件）
    pub file_category: String,
    /// 提取码（下载用）
    pub pick_code: String,
    /// 修改时间（Unix 秒）
    pub time: Option<i64>,
    /// 修改时间字符串
    pub time_str: Option<String>,
}

impl RemoteFile {
    /// 从 115 返回的 JSON 条目宽松解析。
    ///
    /// 115 接口的字段类型并不稳定（例如 `fs` 可能是数字也可能是字符串，
    /// `fc` 可能是 `"0"` 也可能是 `0`），直接用 serde 派生反序列化会因
    /// 类型不匹配而整条丢弃，导致文件在列表中"消失"。这里逐字段兼容取值。
    pub fn from_value(item: &serde_json::Value) -> Option<Self> {
        fn get(item: &serde_json::Value, keys: &[&str]) -> Option<String> {
            for k in keys {
                if let Some(v) = item.get(*k) {
                    match v {
                        serde_json::Value::String(s) => return Some(s.clone()),
                        serde_json::Value::Number(n) => return Some(n.to_string()),
                        serde_json::Value::Bool(b) => return Some(b.to_string()),
                        _ => {}
                    }
                }
            }
            None
        }

        let file_id = get(item, &["file_id", "fid"])?;
        let name = get(item, &["name", "fn"])?;
        let size = get(item, &["size", "fs"]).unwrap_or_default();
        let file_category = get(item, &["file_category", "fc"]).unwrap_or_default();
        let category_id = get(item, &["category_id", "cid"]).unwrap_or_default();
        let pick_code = get(item, &["pick_code", "pc"]).unwrap_or_default();
        let time = get(item, &["time", "upt"]).and_then(|s| s.parse::<i64>().ok());
        let time_str = get(item, &["time_str", "t"]);

        Some(Self {
            file_id,
            category_id,
            name,
            size,
            file_category,
            pick_code,
            time,
            time_str,
        })
    }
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
            rate: tokio::sync::Mutex::new(RateState {
                next_at: tokio::time::Instant::now(),
                interval: MIN_REQUEST_INTERVAL,
            }),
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

    /// 按当前限速间隔等待，保证相邻请求之间至少间隔 `interval`。
    async fn throttle(&self) {
        let mut st = self.rate.lock().await;
        let now = tokio::time::Instant::now();
        if now < st.next_at {
            tokio::time::sleep_until(st.next_at).await;
        }
        st.next_at = tokio::time::Instant::now() + st.interval;
    }

    /// 触发限流后放慢请求间隔并退避等待（2s/4s/8s/16s）。
    async fn slow_down(&self, attempt: u32) {
        let mut st = self.rate.lock().await;
        st.interval = (st.interval * 2).min(MAX_REQUEST_INTERVAL);
        let backoff = Duration::from_secs(2u64 << attempt.min(3));
        st.next_at = tokio::time::Instant::now() + backoff;
    }

    /// 请求成功后逐步把间隔回落到最小间隔。
    async fn speed_up(&self) {
        let mut st = self.rate.lock().await;
        if st.interval > MIN_REQUEST_INTERVAL {
            st.interval = (st.interval * 9 / 10).max(MIN_REQUEST_INTERVAL);
        }
    }

    /// 统一请求封装，附带 Bearer 鉴权、错误检查、限速与限流重试。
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
        let mut attempt: u32 = 0;

        loop {
            self.throttle().await;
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
            if state {
                self.speed_up().await;
                return Ok(body);
            }

            let msg = body
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("接口错误")
                .to_string();
            if is_rate_limited(&msg) {
                if attempt < MAX_RATE_LIMIT_RETRIES {
                    self.slow_down(attempt).await;
                    attempt += 1;
                    continue;
                }
                return Err(AppError::Pan115(format!(
                    "访问频率受限（{msg}），已自动重试 {attempt} 次仍失败，请等待几分钟后再试"
                )));
            }
            return Err(AppError::Pan115(msg));
        }
    }

    /// 查询用户信息，验证登录态。
    pub async fn user_info(&self) -> AppResult<serde_json::Value> {
        self.request(reqwest::Method::GET, API_USER_INFO, &[])
            .await
    }

    /// 列出指定目录下的所有条目（自动分页）。
    ///
    /// `cid` 为目录 ID，根目录为 "0"。
    pub async fn list_dir(&self, cid: &str) -> AppResult<Vec<RemoteFile>> {
        const PAGE: usize = 500;
        let mut files = Vec::new();
        let mut offset: u64 = 0;

        loop {
            let body = self
                .request(
                    reqwest::Method::GET,
                    API_FILES,
                    &[
                        ("cid", cid.to_string()),
                        ("limit", PAGE.to_string()),
                        ("offset", offset.to_string()),
                        ("show_dir", "1".to_string()),
                    ],
                )
                .await?;

            // 115 返回结构：{ "state": true, "count": N, "data": [ {fid, fc, fn, fs, ...}, ... ] }
            let list = body
                .get("data")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let got = list.len();
            for item in list {
                match RemoteFile::from_value(&item) {
                    Some(f) => files.push(f),
                    None => eprintln!("[pan115] 跳过无法解析的目录条目: {item}"),
                }
            }

            offset += got as u64;
            if got < PAGE {
                break;
            }
            if let Some(count) = body.get("count").and_then(|v| v.as_u64()) {
                if offset >= count {
                    break;
                }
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
    /// 115 的删除接口统一为 `/open/ufile/delete`，参数为 `file_ids`（可批量，逗号分隔）
    /// 与 `parent_id`（条目所在父目录的 cid）。
    pub async fn delete(&self, file_id: &str, parent_id: &str, _is_dir: bool) -> AppResult<()> {
        self.request(
            reqwest::Method::POST,
            API_DELETE,
            &[
                ("file_ids", file_id.to_string()),
                ("parent_id", parent_id.to_string()),
            ],
        )
        .await?;
        Ok(())
    }

    /// 重命名文件或目录。
    ///
    /// 使用 `/open/ufile/update` 接口，参数为 `file_id` + `file_name`。
    pub async fn rename(&self, file_id: &str, _to_cid: &str, new_name: &str) -> AppResult<()> {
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
    ///
    /// 115 要求 POST form 提交 `pick_code`，返回的 `data` 是以文件 ID 为键的映射：
    /// `{ "<fid>": { "url": { "url": "https://..." }, ... } }`。
    pub async fn download_url(&self, pick_code: &str) -> AppResult<String> {
        let body = self
            .request(
                reqwest::Method::POST,
                API_DOWNURL,
                &[("pick_code", pick_code.to_string())],
            )
            .await?;
        let data = body.get("data").cloned().unwrap_or(serde_json::Value::Null);
        extract_download_url(&data)
            .ok_or_else(|| AppError::Pan115(format!("获取下载链接失败: {body}")))
    }

    /// 下载指定 URL 的内容到字节。
    pub async fn download_bytes(&self, url: &str) -> AppResult<Vec<u8>> {
        let resp = self.client.get(url).send().await?;
        let bytes = resp.bytes().await?;
        Ok(bytes.to_vec())
    }

    /// 上传文件到指定目录。
    ///
    /// 流程：初始化（秒传 / 二次验证）→ 若需真实上传则走 OSS 直传（小文件 PutObject / 大文件分片）。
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
        // 115 要求 SHA1 大写：fileid 为整文件 SHA1，preid 为前 128KB 的 SHA1
        let (sha1_full, sha1_pre) = sha1_full_and_prefix(local_path, 128 * 1024)?;

        // 上传初始化（target 需加 U_1_ 前缀；参数名以官方开放接口为准：file_name / file_size）
        let mut form: Vec<(&str, String)> = vec![
            ("file_name", file_name),
            ("file_size", size.to_string()),
            ("target", format!("U_1_{cid}")),
            ("fileid", sha1_full),
            ("preid", sha1_pre),
        ];

        let body = self
            .request(reqwest::Method::POST, API_UPLOAD_INIT, &form)
            .await?;
        let mut data = body.get("data").cloned().unwrap_or(serde_json::Value::Null);
        let mut status = data
            .get("status")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);

        // status: 1=需要上传，2=秒传成功，6/7/8=需要二次验证（抽样区间 SHA1）
        if status == 2 {
            // 秒传成功
            if let Some(cb) = on_progress {
                cb(size, size);
            }
            return Ok(());
        }

        if matches!(status, 6 | 7 | 8) {
            let sign_key = data
                .get("sign_key")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AppError::Pan115(format!("上传二次验证缺少 sign_key: {body}")))?
                .to_string();
            let sign_check = data
                .get("sign_check")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AppError::Pan115(format!("上传二次验证缺少 sign_check: {body}")))?
                .to_string();
            let (start, end) = parse_sign_check(&sign_check)?;
            // 区间为闭区间 [start, end]，计算该段内容的 SHA1（大写）
            let sign_val = sha1_range(local_path, start, end - start + 1)?;

            form.push(("sign_key", sign_key));
            form.push(("sign_val", sign_val));
            let body2 = self
                .request(reqwest::Method::POST, API_UPLOAD_INIT, &form)
                .await?;
            data = body2
                .get("data")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            status = data
                .get("status")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            if status == 2 {
                if let Some(cb) = on_progress {
                    cb(size, size);
                }
                return Ok(());
            }
        }

        // 其余状态进入真实上传（需要 init 返回 bucket / object / callback）
        let bucket = data.get("bucket").and_then(|v| v.as_str()).unwrap_or_default();
        let object = data.get("object").and_then(|v| v.as_str()).unwrap_or_default();
        if bucket.is_empty() || object.is_empty() {
            return Err(AppError::Pan115(format!(
                "上传初始化失败(status={status}): {body}"
            )));
        }
        self.upload_via_oss(&data, local_path, size, on_progress)
            .await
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

/// 判断接口错误信息是否为访问频率受限。
fn is_rate_limited(msg: &str) -> bool {
    ["访问上限", "稍后再试", "频率", "频繁", "限流"]
        .iter()
        .any(|k| msg.contains(k))
}

/// 解析二次验证区间 `"start-end"`（闭区间）。
fn parse_sign_check(s: &str) -> AppResult<(u64, u64)> {
    let (a, b) = s
        .split_once('-')
        .ok_or_else(|| AppError::Pan115(format!("无效的 sign_check: {s}")))?;
    let start = a
        .trim()
        .parse::<u64>()
        .map_err(|_| AppError::Pan115(format!("无效的 sign_check: {s}")))?;
    let end = b
        .trim()
        .parse::<u64>()
        .map_err(|_| AppError::Pan115(format!("无效的 sign_check: {s}")))?;
    if end < start {
        return Err(AppError::Pan115(format!("无效的 sign_check: {s}")));
    }
    Ok((start, end))
}

/// 从下载接口的 `data` 中提取直链。
///
/// 兼容两种结构：
/// - 官方当前结构：`{ "<fid>": { "url": { "url": "https://..." }, ... } }`
/// - 简化结构：`{ "url": "https://..." }` 或 `{ "url": { "url": "https://..." } }`
fn extract_download_url(data: &serde_json::Value) -> Option<String> {
    if let Some(s) = data.get("url").and_then(|v| v.as_str()) {
        return Some(s.to_string());
    }
    if let Some(s) = data
        .get("url")
        .and_then(|v| v.get("url"))
        .and_then(|v| v.as_str())
    {
        return Some(s.to_string());
    }
    if let Some(obj) = data.as_object() {
        for item in obj.values() {
            if let Some(s) = item
                .get("url")
                .and_then(|u| u.get("url"))
                .and_then(|v| v.as_str())
            {
                return Some(s.to_string());
            }
            if let Some(s) = item.get("url").and_then(|v| v.as_str()) {
                return Some(s.to_string());
            }
        }
    }
    None
}

/// 计算整文件 SHA1 与前 `prefix_len` 字节的 SHA1（均返回大写十六进制）。
fn sha1_full_and_prefix(
    path: &std::path::Path,
    prefix_len: u64,
) -> AppResult<(String, String)> {
    use sha1::Digest as _;
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut full = sha1::Sha1::new();
    let mut prefix = sha1::Sha1::new();
    let mut buf = [0u8; 64 * 1024];
    let mut read_total: u64 = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        full.update(&buf[..n]);
        if read_total < prefix_len {
            let take = ((prefix_len - read_total) as usize).min(n);
            prefix.update(&buf[..take]);
        }
        read_total += n as u64;
    }
    Ok((
        format!("{:X}", full.finalize()),
        format!("{:X}", prefix.finalize()),
    ))
}

/// 计算文件指定区间 [start, start+len) 的 SHA1（大写十六进制）。
fn sha1_range(path: &std::path::Path, start: u64, len: u64) -> AppResult<String> {
    use sha1::Digest as _;
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut hasher = sha1::Sha1::new();
    let mut remaining = len;
    let mut buf = [0u8; 64 * 1024];
    while remaining > 0 {
        let want = remaining.min(buf.len() as u64) as usize;
        let n = file.read(&mut buf[..want])?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        remaining -= n as u64;
    }
    Ok(format!("{:X}", hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_rate_limited() {
        assert!(is_rate_limited("已达到当前访问上限，请稍后再试"));
        assert!(is_rate_limited("请求过于频繁"));
        assert!(!is_rate_limited("参数错误"));
        assert!(!is_rate_limited("文件不存在"));
    }

    #[test]
    fn test_parse_sign_check() {
        assert_eq!(parse_sign_check("2392148-2392298").unwrap(), (2392148, 2392298));
        assert!(parse_sign_check("abc").is_err());
        assert!(parse_sign_check("10-5").is_err());
    }

    #[test]
    fn test_extract_download_url() {
        // 官方映射结构
        let v: serde_json::Value = serde_json::from_str(
            r#"{"123":{"file_name":"a.txt","url":{"url":"https://cdn.example/a"}}}"#,
        )
        .unwrap();
        assert_eq!(
            extract_download_url(&v).as_deref(),
            Some("https://cdn.example/a")
        );
        // 简化结构
        let v2: serde_json::Value =
            serde_json::from_str(r#"{"url":"https://cdn.example/b"}"#).unwrap();
        assert_eq!(
            extract_download_url(&v2).as_deref(),
            Some("https://cdn.example/b")
        );
        let empty: serde_json::Value = serde_json::json!({});
        assert!(extract_download_url(&empty).is_none());
    }

    #[test]
    fn test_remote_file_from_value() {
        // 115 真实返回：fs 为数字、fc 为字符串
        let file_json = serde_json::json!({
            "fid": "3588981136279209323",
            "fn": "测试文档.pdf",
            "fc": "1",
            "fs": 288767,
            "upt": 1797856003,
            "pc": "ayib8bazlki1uhjan"
        });
        let f = RemoteFile::from_value(&file_json).expect("应能解析文件条目");
        assert_eq!(f.file_id, "3588981136279209323");
        assert_eq!(f.name, "测试文档.pdf");
        assert_eq!(f.size, "288767");
        assert_eq!(f.file_category, "1");
        assert_eq!(f.time, Some(1797856003));
        assert_eq!(f.pick_code, "ayib8bazlki1uhjan");

        // 目录条目：无 fs 字段，fc 可能是字符串或数字
        let dir_json = serde_json::json!({
            "fid": "3588066230440822278",
            "fn": "temp",
            "fc": 0,
            "upt": "1797855892"
        });
        let d = RemoteFile::from_value(&dir_json).expect("应能解析目录条目");
        assert_eq!(d.file_category, "0");
        assert_eq!(d.size, "");
        assert_eq!(d.time, Some(1797855892));

        // 缺少标识字段的条目应被跳过
        assert!(RemoteFile::from_value(&serde_json::json!({"fn": "x"})).is_none());
    }

    #[test]
    fn test_sha1_helpers() {
        let path = std::env::temp_dir().join(format!(
            "qfsync-sha1-test-{}.txt",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&path, b"hello world").unwrap();
        // sha1("hello world") = 2aae6c35c94fcfb415dbe95f408b9ce91ee846ed
        let (full, prefix) = sha1_full_and_prefix(&path, 5).unwrap();
        assert_eq!(full, "2AAE6C35C94FCFB415DBE95F408B9CE91EE846ED");
        // sha1("hello") = aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d
        assert_eq!(prefix, "AAF4C61DDCC5E8A2DABEDE0F3B482CD9AEA9434D");
        // 区间 [6, 10] = "world"
        assert_eq!(
            sha1_range(&path, 6, 5).unwrap(),
            "7C211433F02071597741E6FF5A8EA34789ABBF43"
        );
        std::fs::remove_file(&path).ok();
    }
}
