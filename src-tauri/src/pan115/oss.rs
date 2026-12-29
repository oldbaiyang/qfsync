//! 阿里云 OSS 直传模块。
//!
//! 使用 115 返回的 STS 临时凭证，实现 OSS V1 签名（HMAC-SHA1）与
//! 分片上传（InitiateMultipartUpload → UploadPart → CompleteMultipartUpload）。
//!
//! 参考: https://help.aliyun.com/zh/oss/user-guide/multipart-upload

use base64::{engine::general_purpose::STANDARD as B64_STD, Engine as _};
use hmac::{Hmac, Mac};
use sha1::Sha1;

use super::resume::{self, MultipartState, PartRecord};
use crate::error::{AppError, AppResult};

type HmacSha1 = Hmac<Sha1>;

/// STS 临时凭证。
#[derive(Debug, Clone)]
pub struct StsCredential {
    pub access_key_id: String,
    pub access_key_secret: String,
    pub security_token: String,
    pub endpoint: String,
}

/// OSS 上传参数（来自 upload/init 响应）。
#[derive(Debug, Clone)]
pub struct OssTarget {
    pub bucket: String,
    pub object: String,
    /// callback 的原始 JSON（需 base64 后作为请求头）
    pub callback: String,
    /// callback_var 的原始 JSON（需 base64 后作为请求头）
    pub callback_var: String,
}

/// 计算 OSS V1 签名。
///
/// signature = base64(hmac-sha1(access_key_secret, string_to_sign))
fn oss_sign(secret: &str, string_to_sign: &str) -> String {
    let mut mac = HmacSha1::new_from_slice(secret.as_bytes()).expect("HMAC 密钥长度合法");
    mac.update(string_to_sign.as_bytes());
    let result = mac.finalize().into_bytes();
    B64_STD.encode(result)
}

/// 构造 OSS V1 请求的 Authorization 头。
fn oss_authorization(
    access_key_id: &str,
    access_key_secret: &str,
    verb: &str,
    content_md5: &str,
    content_type: &str,
    date: &str,
    canonicalized_oss_headers: &str,
    canonicalized_resource: &str,
) -> String {
    let string_to_sign = format!(
        "{verb}\n{content_md5}\n{content_type}\n{date}\n{canonicalized_oss_headers}{canonicalized_resource}"
    );
    let signature = oss_sign(access_key_secret, &string_to_sign);
    format!("OSS {access_key_id}:{signature}")
}

/// 构造 canonicalized resource（/bucket/object）。
fn canonicalized_resource(bucket: &str, object: &str, subresource: &str) -> String {
    if subresource.is_empty() {
        format!("/{bucket}/{object}")
    } else {
        format!("/{bucket}/{object}?{subresource}")
    }
}

/// 生成 OSS 请求需要的 Date（GMT 格式）。
fn gmt_date() -> String {
    // chrono 的 RFC2822 格式正好是 GMT 日期格式（如 "Sat, 19 Dec 2026 11:00:00 +0000"），
    // 但 OSS 需要固定 "GMT" 后缀，这里手动格式化。
    let now = chrono::Utc::now();
    now.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

/// 上传断点续传所需的文件身份信息。
#[derive(Debug, Clone)]
pub struct UploadResumeContext {
    /// 断点状态文件名（由目录 cid + 文件名 + 大小 + 修改时间生成）
    pub key: String,
    pub cid: String,
    pub file_name: String,
    pub file_size: u64,
    pub file_mtime_ns: u64,
}

/// 使用 STS 凭证向 OSS 上传文件（自动选择单文件或分片）。
///
/// `threshold` 为分片阈值（字节），超过则走分片上传（支持断点续传）。
/// `on_progress` 为进度回调，参数为 (已传输字节, 总字节)。
pub async fn upload_file(
    client: &reqwest::Client,
    cred: &StsCredential,
    target: &OssTarget,
    local_path: &std::path::Path,
    size: u64,
    threshold: u64,
    on_progress: Option<&crate::backend::ProgressCallback<'_>>,
    resume_ctx: &UploadResumeContext,
) -> AppResult<()> {
    if size <= threshold {
        put_object(client, cred, target, local_path, size, on_progress).await
    } else {
        multipart_upload(
            client,
            cred,
            target,
            local_path,
            size,
            on_progress,
            resume_ctx,
        )
        .await
    }
}

/// 单文件上传（PutObject）。
async fn put_object(
    client: &reqwest::Client,
    cred: &StsCredential,
    target: &OssTarget,
    local_path: &std::path::Path,
    size: u64,
    on_progress: Option<&crate::backend::ProgressCallback<'_>>,
) -> AppResult<()> {
    let bytes = std::fs::read(local_path)?;
    let url = format!("https://{}.{}/{}", target.bucket, cred.endpoint, target.object);

    let date = gmt_date();
    let content_type = "application/octet-stream";
    let callback_b64 = B64_STD.encode(target.callback.as_bytes());
    let callback_var_b64 = B64_STD.encode(target.callback_var.as_bytes());

    // canonicalized OSS headers：x-oss-callback + x-oss-security-token
    let canonicalized_oss_headers = format!(
        "x-oss-callback:{callback_b64}\nx-oss-callback-var:{callback_var_b64}\nx-oss-security-token:{}\n",
        cred.security_token
    );

    let resource = canonicalized_resource(&target.bucket, &target.object, "");
    let auth = oss_authorization(
        &cred.access_key_id,
        &cred.access_key_secret,
        "PUT",
        "",
        content_type,
        &date,
        &canonicalized_oss_headers,
        &resource,
    );

    let resp = client
        .put(&url)
        .header("Authorization", auth)
        .header("Date", date)
        .header("Content-Type", content_type)
        .header("x-oss-security-token", &cred.security_token)
        .header("x-oss-callback", &callback_b64)
        .header("x-oss-callback-var", &callback_var_b64)
        .body(bytes)
        .send()
        .await?;

    check_oss_result(resp).await?;
    // 单文件上传一次性完成，上报 100%
    if let Some(cb) = on_progress {
        cb(size, size);
    }
    Ok(())
}

/// 分片上传（Multipart Upload），支持断点续传。
///
/// 初始化拿到 `uploadId` 后立即把状态（uploadId / callback / 分片进度）
/// 持久化到本地；每成功上传一个分片就更新状态文件。
/// 若中途失败/取消，状态文件保留，下次上传同一文件时由 [`resume_multipart`] 续传。
async fn multipart_upload(
    client: &reqwest::Client,
    cred: &StsCredential,
    target: &OssTarget,
    local_path: &std::path::Path,
    size: u64,
    on_progress: Option<&crate::backend::ProgressCallback<'_>>,
    resume_ctx: &UploadResumeContext,
) -> AppResult<()> {
    let base_url = format!("https://{}.{}/{}", target.bucket, cred.endpoint, target.object);

    // 1. 初始化分片上传，获取 uploadId
    // 115 要求顺序分片上传（sequential），该参数需同时参与 OSS V1 签名。
    // 注意：InitiateMultipartUpload 请求不带 Content-Type 头，签名中的
    // Content-Type 必须为空，否则 OSS 返回 SignatureDoesNotMatch。
    let date = gmt_date();
    let resource = canonicalized_resource(&target.bucket, &target.object, "sequential&uploads");
    let auth = oss_authorization(
        &cred.access_key_id,
        &cred.access_key_secret,
        "POST",
        "",
        "",
        &date,
        &format!("x-oss-security-token:{}\n", cred.security_token),
        &resource,
    );

    let init_resp = client
        .post(&format!("{base_url}?sequential&uploads"))
        .header("Authorization", auth)
        .header("Date", date)
        .header("x-oss-security-token", &cred.security_token)
        .send()
        .await?;

    let init_body = init_resp.text().await?;
    let upload_id = parse_upload_id(&init_body)
        .ok_or_else(|| AppError::Other(format!("解析 uploadId 失败: {init_body}")))?;

    // 2. 计算分片大小（默认 5MB，最多 10000 片）
    let part_size = calc_part_size(size);
    let part_count = (size + part_size - 1) / part_size;
    let part_count_i32 = part_count as i32;

    // 3. 持久化断点状态（先存 uploadId，再逐片更新）
    let mut state = MultipartState {
        version: 1,
        bucket: target.bucket.clone(),
        object: target.object.clone(),
        callback: target.callback.clone(),
        callback_var: target.callback_var.clone(),
        upload_id: upload_id.clone(),
        part_size,
        file_size: resume_ctx.file_size,
        file_mtime_ns: resume_ctx.file_mtime_ns,
        cid: resume_ctx.cid.clone(),
        file_name: resume_ctx.file_name.clone(),
        parts: Vec::new(),
        created_at: chrono::Utc::now().timestamp(),
    };
    save_state_best_effort(&resume_ctx.key, &state);

    let mut parts: Vec<PartRecord> = Vec::new();

    // 4. 逐个上传分片
    for i in 0..part_count {
        let part_number = (i + 1) as i32;
        let offset = i * part_size;
        let this_size = if i == part_count - 1 {
            size - offset
        } else {
            part_size
        };

        let etag = upload_part(
            client,
            cred,
            target,
            &base_url,
            &upload_id,
            local_path,
            part_number,
            part_count_i32,
            offset,
            this_size,
        )
        .await?;

        parts.push(PartRecord {
            part_number,
            etag,
            size: this_size,
        });
        state.parts = parts.clone();
        save_state_best_effort(&resume_ctx.key, &state);

        // 上报进度：已上传字节 = 已处理分片的累计大小
        if let Some(cb) = on_progress {
            let transferred = offset + this_size;
            cb(transferred, size);
        }
    }

    // 5. 完成分片上传；成功后清理断点状态
    complete_multipart(client, cred, target, &base_url, &upload_id, &parts).await?;
    resume::remove(&resume_ctx.key);
    Ok(())
}

/// 上传单个分片，返回响应头中的 ETag。
#[allow(clippy::too_many_arguments)]
async fn upload_part(
    client: &reqwest::Client,
    cred: &StsCredential,
    target: &OssTarget,
    base_url: &str,
    upload_id: &str,
    local_path: &std::path::Path,
    part_number: i32,
    part_count: i32,
    offset: u64,
    this_size: u64,
) -> AppResult<String> {
    // 读取该分片的数据
    let part_data = read_file_range(local_path, offset, this_size)?;

    let date = gmt_date();
    let resource = canonicalized_resource(
        &target.bucket,
        &target.object,
        &format!("partNumber={part_number}&uploadId={upload_id}"),
    );
    let auth = oss_authorization(
        &cred.access_key_id,
        &cred.access_key_secret,
        "PUT",
        "",
        "application/octet-stream",
        &date,
        &format!("x-oss-security-token:{}\n", cred.security_token),
        &resource,
    );

    let resp = client
        .put(&format!(
            "{base_url}?partNumber={part_number}&uploadId={upload_id}"
        ))
        .header("Authorization", auth)
        .header("Date", date)
        .header("x-oss-security-token", &cred.security_token)
        .header("Content-Type", "application/octet-stream")
        .body(part_data)
        .send()
        .await?;

    if !resp.status().is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(AppError::Other(format!(
            "上传分片 {part_number}/{part_count} 失败: {body}"
        )));
    }

    // 从响应头提取 ETag
    let etag = resp
        .headers()
        .get("ETag")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    Ok(etag)
}

/// 尝试从断点继续分片上传。
///
/// 返回 `Ok(true)` 表示续传并完成；`Ok(false)` 表示断点已失效（如 uploadId 不存在、
/// 分片大小不匹配），调用方应丢弃状态并重新走完整上传流程；
/// `Err` 表示网络/IO 等错误，断点保留，下次可继续。
pub async fn resume_multipart(
    client: &reqwest::Client,
    cred: &StsCredential,
    target: &OssTarget,
    state: &MultipartState,
    local_path: &std::path::Path,
    size: u64,
    resume_key: &str,
    on_progress: Option<&crate::backend::ProgressCallback<'_>>,
) -> AppResult<bool> {
    let part_size = state.part_size;
    if part_size == 0 || size != state.file_size {
        return Ok(false);
    }
    let part_count = (size + part_size - 1) / part_size;
    if part_count == 0 || part_count > 10_000 {
        return Ok(false);
    }
    let part_count_i32 = part_count as i32;
    let base_url = format!("https://{}.{}/{}", target.bucket, cred.endpoint, target.object);

    // 以 OSS 服务端记录为准查询已上传分片
    let Some(server_parts) = list_parts(client, cred, target, &state.upload_id).await? else {
        return Ok(false); // uploadId 已不存在
    };

    // 顺序分片：只认从第 1 片开始连续且大小匹配的分片
    let mut uploaded = contiguous_uploaded_parts(&server_parts, part_size, size);

    let mut done_bytes: u64 = uploaded.iter().map(|p| p.size).sum();
    if let Some(cb) = on_progress {
        cb(done_bytes, size);
    }

    let mut state = state.clone();
    state.parts = uploaded.clone();
    save_state_best_effort(resume_key, &state);

    // 只补传缺失分片
    let start_idx = uploaded.len();
    for i in start_idx..part_count as usize {
        let part_number = (i + 1) as i32;
        let offset = i as u64 * part_size;
        let this_size = if i == part_count as usize - 1 {
            size - offset
        } else {
            part_size
        };
        let etag = upload_part(
            client,
            cred,
            target,
            &base_url,
            &state.upload_id,
            local_path,
            part_number,
            part_count_i32,
            offset,
            this_size,
        )
        .await?;
        uploaded.push(PartRecord {
            part_number,
            etag,
            size: this_size,
        });
        done_bytes += this_size;
        state.parts = uploaded.clone();
        save_state_best_effort(resume_key, &state);
        if let Some(cb) = on_progress {
            cb(done_bytes, size);
        }
    }

    match complete_multipart(client, cred, target, &base_url, &state.upload_id, &uploaded).await {
        Ok(()) => {
            resume::remove(resume_key);
            Ok(true)
        }
        Err(e) => {
            let msg = e.to_string();
            // uploadId 已不存在、分片/请求非法或 115 回调失败：断点已不可用，交由调用方重新上传
            if msg.contains("NoSuchUpload")
                || msg.contains("(HTTP 4")
                || matches!(e, AppError::Pan115(_))
            {
                Ok(false)
            } else {
                Err(e)
            }
        }
    }
}

/// 从服务端分片列表中找出从第 1 片开始连续且大小匹配的前缀。
fn contiguous_uploaded_parts(
    server_parts: &[PartRecord],
    part_size: u64,
    size: u64,
) -> Vec<PartRecord> {
    let mut uploaded = Vec::new();
    if part_size == 0 {
        return uploaded;
    }
    let part_count = (size + part_size - 1) / part_size;
    for i in 0..part_count {
        let part_number = (i + 1) as i32;
        let offset = i * part_size;
        let expected_size = if i == part_count - 1 {
            size - offset
        } else {
            part_size
        };
        match server_parts
            .iter()
            .find(|p| p.part_number == part_number && p.size == expected_size)
        {
            Some(p) => uploaded.push(p.clone()),
            None => break,
        }
    }
    uploaded
}

/// 查询分片上传任务已上传的分片列表（自动翻页）。
///
/// uploadId 不存在（NoSuchUpload / 404）时返回 `Ok(None)`。
async fn list_parts(
    client: &reqwest::Client,
    cred: &StsCredential,
    target: &OssTarget,
    upload_id: &str,
) -> AppResult<Option<Vec<PartRecord>>> {
    let mut all = Vec::new();
    let mut marker: Option<String> = None;
    loop {
        let date = gmt_date();
        let resource = canonicalized_resource(
            &target.bucket,
            &target.object,
            &format!("uploadId={upload_id}"),
        );
        let auth = oss_authorization(
            &cred.access_key_id,
            &cred.access_key_secret,
            "GET",
            "",
            "",
            &date,
            &format!("x-oss-security-token:{}\n", cred.security_token),
            &resource,
        );
        let mut url = format!(
            "https://{}.{}/{}?uploadId={}&max-parts=1000",
            target.bucket, cred.endpoint, target.object, upload_id
        );
        if let Some(m) = &marker {
            url.push_str(&format!("&part-number-marker={m}"));
        }
        let resp = client
            .get(&url)
            .header("Authorization", auth)
            .header("Date", date)
            .header("x-oss-security-token", &cred.security_token)
            .send()
            .await?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if status == reqwest::StatusCode::NOT_FOUND || body.contains("NoSuchUpload") {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(AppError::Other(format!(
                "查询已上传分片失败 (HTTP {status}): {body}"
            )));
        }
        let (parts, is_truncated, next_marker) = parse_list_parts(&body);
        all.extend(parts);
        if !is_truncated {
            break;
        }
        match next_marker {
            Some(m) if !m.is_empty() => marker = Some(m),
            _ => break,
        }
    }
    Ok(Some(all))
}

/// 读取 XML 标签文本（取第一个匹配）。
fn xml_tag_text(body: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = body.find(&open)? + open.len();
    let end = body[start..].find(&close)? + start;
    Some(body[start..end].trim().to_string())
}

/// 解析 OSS ListParts XML 响应，返回 (分片列表, 是否还有下一页, 下一页起始标记)。
fn parse_list_parts(body: &str) -> (Vec<PartRecord>, bool, Option<String>) {
    let mut parts = Vec::new();
    let mut rest = body;
    while let Some(s) = rest.find("<Part>") {
        let after = &rest[s + "<Part>".len()..];
        let Some(e) = after.find("</Part>") else {
            break;
        };
        let block = &after[..e];
        let part_number = xml_tag_text(block, "PartNumber").and_then(|v| v.parse::<i32>().ok());
        let etag = xml_tag_text(block, "ETag");
        let size = xml_tag_text(block, "Size").and_then(|v| v.parse::<u64>().ok());
        if let (Some(part_number), Some(etag), Some(size)) = (part_number, etag, size) {
            parts.push(PartRecord {
                part_number,
                etag,
                size,
            });
        }
        rest = &after[e + "</Part>".len()..];
    }
    let is_truncated = xml_tag_text(body, "IsTruncated")
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let next_marker = xml_tag_text(body, "NextPartNumberMarker");
    (parts, is_truncated, next_marker)
}

/// 保存断点状态（失败只记录日志，不影响上传本身）。
fn save_state_best_effort(key: &str, state: &MultipartState) {
    if let Err(e) = resume::save(key, state) {
        eprintln!("[upload] 保存分片断点状态失败: {e}");
    }
}

/// 完成分片上传。
async fn complete_multipart(
    client: &reqwest::Client,
    cred: &StsCredential,
    target: &OssTarget,
    base_url: &str,
    upload_id: &str,
    parts: &[PartRecord],
) -> AppResult<()> {
    // 构造 CompleteMultipartUpload XML body
    let mut xml = String::from("<CompleteMultipartUpload>");
    for p in parts {
        xml.push_str(&format!(
            "<Part><PartNumber>{}</PartNumber><ETag>{}</ETag></Part>",
            p.part_number, p.etag
        ));
    }
    xml.push_str("</CompleteMultipartUpload>");

    let callback_b64 = B64_STD.encode(target.callback.as_bytes());
    let callback_var_b64 = B64_STD.encode(target.callback_var.as_bytes());

    let date = gmt_date();
    let resource = canonicalized_resource(&target.bucket, &target.object, &format!("uploadId={upload_id}"));
    let canonicalized_oss_headers = format!(
        "x-oss-callback:{callback_b64}\nx-oss-callback-var:{callback_var_b64}\nx-oss-security-token:{}\n",
        cred.security_token
    );
    let auth = oss_authorization(
        &cred.access_key_id,
        &cred.access_key_secret,
        "POST",
        "",
        "application/xml",
        &date,
        &canonicalized_oss_headers,
        &resource,
    );

    let resp = client
        .post(&format!("{base_url}?uploadId={upload_id}"))
        .header("Authorization", auth)
        .header("Date", date)
        .header("Content-Type", "application/xml")
        .header("x-oss-security-token", &cred.security_token)
        .header("x-oss-callback", &callback_b64)
        .header("x-oss-callback-var", &callback_var_b64)
        .body(xml)
        .send()
        .await?;

    check_oss_result(resp).await
}

/// 检查 OSS 响应，解析 callback 结果（115 通过 callback 返回上传是否成功）。
async fn check_oss_result(resp: reqwest::Response) -> AppResult<()> {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();

    if !status.is_success() {
        return Err(AppError::Other(format!("OSS 上传失败 (HTTP {status}): {body}")));
    }

    // 解析 callback 返回的 JSON，检查 state
    if !body.is_empty() {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&body) {
            if let Some(state) = json.get("state") {
                if !super::auth::is_state_ok(state) {
                    let msg = json
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("上传回调失败");
                    return Err(AppError::Pan115(msg.to_string()));
                }
            }
        }
    }
    Ok(())
}

/// 从 InitiateMultipartUpload 响应中解析 uploadId。
fn parse_upload_id(body: &str) -> Option<String> {
    // XML: <UploadId>xxx</UploadId>
    let start = body.find("<UploadId>")? + "<UploadId>".len();
    let end = body.find("</UploadId>")?;
    Some(body[start..end].to_string())
}

/// 计算分片大小：默认 5MB，超大文件适当增大以控制在 10000 片以内。
fn calc_part_size(size: u64) -> u64 {
    const MB: u64 = 1024 * 1024;
    let mut part_size = 5 * MB;
    // 若 5MB 分片会导致超过 10000 片，则增大分片
    while size / part_size > 10_000 {
        part_size *= 2;
    }
    part_size
}

/// 读取文件指定区间的字节。
fn read_file_range(path: &std::path::Path, offset: u64, len: u64) -> AppResult<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; len as usize];
    file.read_exact(&mut buf)?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_oss_sign_matches_reference() {
        // 基准值来自 python: hmac.new(b'secret', b'message', hashlib.sha1)
        let sig = oss_sign("secret", "message");
        assert_eq!(sig, "DK9kn+7klT2Hv5A6wRdsReAo3xY=");
    }

    #[test]
    fn test_canonicalized_resource() {
        assert_eq!(canonicalized_resource("bucket", "obj/key", ""), "/bucket/obj/key");
        assert_eq!(
            canonicalized_resource("bucket", "obj", "uploads"),
            "/bucket/obj?uploads"
        );
    }

    #[test]
    fn test_parse_upload_id() {
        let xml = "<InitiateMultipartUploadResult><UploadId>ABC123</UploadId></InitiateMultipartUploadResult>";
        assert_eq!(parse_upload_id(xml), Some("ABC123".to_string()));
    }

    #[test]
    fn test_parse_list_parts() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListPartsResult>
  <Bucket>bucket</Bucket>
  <UploadId>ABC</UploadId>
  <Part>
    <PartNumber>1</PartNumber>
    <LastModified>2026-12-25T00:00:00.000Z</LastModified>
    <ETag>"111"</ETag>
    <Size>5242880</Size>
  </Part>
  <Part>
    <PartNumber>2</PartNumber>
    <ETag>"222"</ETag>
    <Size>1024</Size>
  </Part>
  <IsTruncated>true</IsTruncated>
  <NextPartNumberMarker>2</NextPartNumberMarker>
</ListPartsResult>"#;
        let (parts, truncated, marker) = parse_list_parts(xml);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].part_number, 1);
        assert_eq!(parts[0].etag, "\"111\"");
        assert_eq!(parts[0].size, 5 * 1024 * 1024);
        assert_eq!(parts[1].part_number, 2);
        assert!(truncated);
        assert_eq!(marker.as_deref(), Some("2"));
    }

    #[test]
    fn test_contiguous_uploaded_parts() {
        let ps = 5 * 1024 * 1024u64;
        let size = ps * 4;
        let server = vec![
            PartRecord {
                part_number: 1,
                etag: "a".into(),
                size: ps,
            },
            PartRecord {
                part_number: 2,
                etag: "b".into(),
                size: ps,
            },
            PartRecord {
                part_number: 4,
                etag: "d".into(),
                size: ps,
            },
        ];
        let got = contiguous_uploaded_parts(&server, ps, size);
        assert_eq!(got.len(), 2);
        assert_eq!(got.last().unwrap().part_number, 2);
    }

    #[test]
    fn test_calc_part_size() {
        // 小文件 5MB 分片
        assert_eq!(calc_part_size(10 * 1024 * 1024), 5 * 1024 * 1024);
        // 大文件需避免超过 10000 片
        let huge = 60u64 * 1024 * 1024 * 1024 * 1024; // 60TB
        let ps = calc_part_size(huge);
        assert!(huge / ps <= 10_000, "分片数应 <= 10000");
    }
}
