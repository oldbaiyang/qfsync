//! 存储抽象层。
//!
//! 定义统一的 [`StorageBackend`] trait 以及文件条目模型 [`FileEntry`]。
//! 本地文件系统与各类网盘都实现同一个 trait，使同步引擎与具体存储解耦，
//! 后续新增网盘（百度、阿里等）只需新增一个 backend 实现。

pub mod local;
pub mod pan115;

use serde::{Deserialize, Serialize};

/// 云端/本地统一的文件条目信息。
///
/// `id` 对本地文件系统而言是相对路径，对网盘而言是远端文件 ID。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    /// 条目唯一标识（本地：相对路径；网盘：远端 ID）
    pub id: String,
    /// 条目名称（不含父路径）
    pub name: String,
    /// 是否为目录
    pub is_dir: bool,
    /// 文件大小（字节），目录为 0
    pub size: u64,
    /// 最后修改时间（Unix 秒），用于变更检测
    pub modified: i64,
}

/// 上传/下载的进度回调。
///
/// `transferred` 为已传输字节数，`total` 为总字节数（未知时可为 0）。
pub type ProgressCallback<'a> = Box<dyn Fn(u64, u64) + Send + Sync + 'a>;

/// 存储后端统一接口。
///
/// 所有操作以「相对路径」为单位（如 `a/b/c.txt`），后端内部负责
/// 映射到自己的标识体系（本地路径 / 网盘目录 ID）。
/// 方法均为异步，便于网盘后端做网络 IO。
#[async_trait::async_trait]
pub trait StorageBackend: Send + Sync {
    /// 列出指定相对目录下的所有条目。
    ///
    /// `path` 为空字符串表示根目录。
    async fn list(&self, path: &str) -> AppResult<Vec<FileEntry>>;

    /// 创建目录（父目录需已存在）。
    async fn mkdir(&self, path: &str) -> AppResult<()>;

    /// 上传本地文件到指定相对路径。
    ///
    /// `on_progress` 为可选进度回调，参数为 (已传输字节, 总字节)。
    async fn upload(
        &self,
        local_path: &std::path::Path,
        remote_path: &str,
        on_progress: Option<&ProgressCallback<'_>>,
    ) -> AppResult<()>;

    /// 下载远端文件到本地路径（支持断点续传：中断后保留临时分片，重试时继续）。
    ///
    /// `on_progress` 为可选进度回调，参数为 (已传输字节, 总字节)。
    async fn download(
        &self,
        remote_path: &str,
        local_path: &std::path::Path,
        on_progress: Option<&ProgressCallback<'_>>,
    ) -> AppResult<()>;

    /// 删除远端条目（文件或目录）。
    async fn delete(&self, remote_path: &str) -> AppResult<()>;

    /// 移动/重命名远端条目。
    async fn rename(&self, from_path: &str, to_path: &str) -> AppResult<()>;

    /// 后端名称标识（如 "local" / "pan115"），用于日志与调试。
    fn name(&self) -> &str;
}

use crate::error::AppResult;
