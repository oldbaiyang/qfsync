//! 阿里云 OSS 直传模块。
//!
//! 使用 115 返回的 STS 临时凭证，实现 OSS V1 签名（HMAC-SHA1）与
//! 分片上传（InitiateMultipartUpload → UploadPart → CompleteMultipartUpload）。
//!
//! 参考: https://help.aliyun.com/zh/oss/user-guide/multipart-upload

use base64::{engine::general_purpose::STANDARD as B64_STD, Engine as _};
use hmac::{Hmac, Mac};
use sha1::Sha1;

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

/// 分片上传结果（单个分片的 ETag 信息）。
#[derive(Debug, Clone)]
struct PartInfo {
    part_number: i32,
    etag: String,
}

/// 使用 STS 凭证向 OSS 上传文件（自动选择单文件或分片）。
///
/// `threshold` 为分片阈值（字节），超过则走分片上传。
/// `on_progress` 为进度回调，参数为 (已传输字节, 总字节)。
pub async fn upload_file(
    client: &reqwest::Client,
    cred: &StsCredential,
    target: &OssTarget,
    local_path: &std::path::Path,
    size: u64,
    threshold: u64,
    on_progress: Option<&crate::backend::ProgressCallback<'_>>,
) -> AppResult<()> {
    if size <= threshold {
        put_object(client, cred, target, local_path, size, on_progress).await
    } else {
        multipart_upload(client, cred, target, local_path, size, on_progress).await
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

/// 分片上传（Multipart Upload）。
async fn multipart_upload(
    client: &reqwest::Client,
    cred: &StsCredential,
    target: &OssTarget,
    local_path: &std::path::Path,
    size: u64,
    on_progress: Option<&crate::backend::ProgressCallback<'_>>,
) -> AppResult<()> {
    let base_url = format!("https://{}.{}/{}", target.bucket, cred.endpoint, target.object);

    // 1. 初始化分片上传，获取 uploadId
    // 115 要求顺序分片上传（sequential），该参数需同时参与 OSS V1 签名
    let date = gmt_date();
    let resource = canonicalized_resource(&target.bucket, &target.object, "sequential&uploads");
    let auth = oss_authorization(
        &cred.access_key_id,
        &cred.access_key_secret,
        "POST",
        "",
        "application/octet-stream",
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

    let mut parts: Vec<PartInfo> = Vec::new();

    // 3. 逐个上传分片
    for i in 0..part_count {
        let part_number = (i + 1) as i32;
        let offset = i * part_size;
        let this_size = if i == part_count - 1 {
            size - offset
        } else {
            part_size
        };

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
                "上传分片 {part_number}/{part_count_i32} 失败: {body}"
            )));
        }

        // 从响应头提取 ETag
        let etag = resp
            .headers()
            .get("ETag")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();

        parts.push(PartInfo {
            part_number,
            etag,
        });

        // 上报进度：已上传字节 = 已处理分片的累计大小
        if let Some(cb) = on_progress {
            let transferred = offset + this_size;
            cb(transferred, size);
        }
    }

    // 4. 完成分片上传
    complete_multipart(client, cred, target, &base_url, &upload_id, &parts).await
}

/// 完成分片上传。
async fn complete_multipart(
    client: &reqwest::Client,
    cred: &StsCredential,
    target: &OssTarget,
    base_url: &str,
    upload_id: &str,
    parts: &[PartInfo],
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
    fn test_calc_part_size() {
        // 小文件 5MB 分片
        assert_eq!(calc_part_size(10 * 1024 * 1024), 5 * 1024 * 1024);
        // 大文件需避免超过 10000 片
        let huge = 60u64 * 1024 * 1024 * 1024 * 1024; // 60TB
        let ps = calc_part_size(huge);
        assert!(huge / ps <= 10_000, "分片数应 <= 10000");
    }
}
