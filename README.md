# qfsync

本地目录 ↔ 网盘同步工具（macOS 优先，后续适配 Windows）。

使用 **Rust + Tauri 2 + Vue 3** 构建，Rust 负责核心同步引擎与网盘客户端，前端提供图形界面。

## 功能

- [x] 115 网盘扫码登录（官方 OAuth 2.0 + PKCE 设备码授权，无需开发者资质）
- [x] 登录态持久化（记住登录，重启免扫码，access_token 自动续期）
- [x] 本地 → 网盘 单向备份
- [x] 网盘 → 本地 单向恢复
- [x] 增量同步（按大小 + 修改时间比对）
- [x] 大文件 OSS 分片上传（16MB 以上自动分片，HMAC-SHA1 V1 签名）
- [x] 双向同步（基于持久化基线的三方比对：双向增删改传播 + 冲突策略）
- [x] 同步任务配置持久化（`tasks.json`：本地/网盘目录、方向、冲突策略、自动同步开关）
- [x] 本地目录监听自动同步（`notify` 事件驱动 + 防抖合并，空闲零轮询）
- [x] 自定义排除子目录（相对同步根目录，排除项及其子树不参与同步、不触发自动同步、不列远端目录）
- [x] 暂停同步（停止当前正在执行的同步并暂停自动同步触发，点「开始同步」重新启动）
- [x] 字节级断点续传：大文件上传分片断点持久化（重试跳过已完成分片，只补缺失分片）；下载流式写临时文件并支持 HTTP Range 续传与实时字节进度
- [x] 同步历史记录：每次同步（手动 / 自动）结束后记录时间、任务与本地/网盘目录、同步方向、触发方式、总体状态（成功 / 部分失败 / 失败 / 已暂停）及逐文件变更明细（上传 / 下载 / 删除 / 建目录 / 冲突处理及失败原因），保留最近 200 条，支持按任务和状态筛选、展开查看明细与清空
- [x] 版本查看与在线更新：侧边栏显示当前版本，启动时静默检查更新、支持手动检查；发现新版本可在线下载安装（minisign 签名校验 + 下载进度），重启应用后生效
- [x] 关闭窗口后驻留系统顶部状态栏（托盘）后台运行：隐藏窗口与 Dock 图标，自动同步与同步执行器继续工作；点击状态栏图标或「显示主窗口」恢复窗口，托盘菜单可退出应用
- [ ] 更多网盘（百度 / 阿里 / 天翼等，通过 `StorageBackend` trait 扩展）

## 技术架构

```
src-tauri/src/
├── main.rs              # 入口
├── lib.rs               # Tauri command 桥接层
├── error.rs             # 统一错误类型
├── config.rs            # 配置与登录态持久化
├── backend/
│   ├── mod.rs           # StorageBackend trait + FileEntry 模型
│   ├── local.rs         # 本地文件系统后端
│   └── pan115.rs        # 115 后端（路径 ↔ cid 适配）
├── pan115/
│   ├── mod.rs
│   ├── auth.rs          # OAuth PKCE 扫码登录
│   ├── client.rs        # 115 开放接口客户端
│   └── oss.rs           # OSS 直传（V1 签名 + 分片上传）
└── sync/
    ├── mod.rs
    ├── engine.rs        # 同步引擎（目录比对 + 增量同步）
    ├── cancel.rs        # 同步取消令牌（暂停 / 中断）
    ├── exclude.rs       # 排除子目录的规范化与匹配
    ├── history.rs       # 同步历史记录存储（sync_history.json）
    ├── watcher.rs       # 本地目录监听、防抖调度、自触发抑制
    └── state.rs         # 全局应用状态
```

### 关键设计

- **存储抽象**：`StorageBackend` 是统一的异步 trait（`list / mkdir / upload / download / delete / rename`），本地与网盘实现同一接口。新增网盘只需新增一个 backend 实现，同步引擎零改动。
- **115 认证**：走官方 `passportapi.115.com/open/authDeviceCode` 设备码授权，`client_id` 使用社区公开的 `100195125`，拿到 `access_token` + `refresh_token`（可续期）。
- **同步引擎**：递归收集两端目录树为「相对路径 → 元数据」映射，按大小/修改时间比对做增量同步。
- **双向同步**：每个「本地目录 + 网盘目录」组合在应用数据目录 `sync_state.json` 中保存上次同步成功的基线（两端大小/修改时间）。下次同步做三方比对：
  - 仅一侧变更 → 同步到另一侧；一侧删除且另一侧未改 → 传播删除（目录只删空目录，防误删）；
  - 两侧同时变更 → 按冲突策略处理：`newer_wins`（保留较新，默认）、`local_wins`（本地优先）、`remote_wins`（网盘优先）、`skip`（跳过，保留旧基线下次再提示）；
  - 首次同步无基线：同名同大小且修改时间相差 ≤2 秒视为一致，否则按冲突处理。
- **排除子目录**：任务里通过目录勾选弹窗选择本地同步根目录下的子目录（懒加载逐级浏览，支持多级路径）；排除目录及其子树不参与扫描/上传/下载/删除，双向基线中也不保留，监听器忽略其内的变更事件，远端列目录时会直接跳过不请求。
- **暂停同步**：同步进行中可点击「暂停同步」，通过取消令牌立即停止本次同步（列目录 / 上传 / 下载 / 删除各环节均可中断），并暂停该任务的自动同步触发；停止后不更新双向基线，需要同步时点击「开始同步」重新启动任务（自动解除暂停并重置取消令牌）。
- **字节级断点续传**：上传 ≥16MB 走 OSS 分片，断点状态（`uploadId`、已完成分片 ETag、callback 信息）保存在应用数据目录 `upload_resume/`，每传完一片落盘；失败/暂停后再次上传同一文件（目录 + 文件名 + 大小 + 修改时间一致）时先用 OSS `ListParts` 核对服务端已上传分片，只补缺失分片。下载写入同目录隐藏临时文件 `.<文件名>.qfsync.part`（旁边 `.meta` 记录远端大小与 `pick_code`），中断后重试发送 `Range: bytes=<offset>-` 续传，服务端不支持 Range 或远端文件变化时自动从头下载，完成后重命名替换目标文件。
- **同步历史**：每次同步结束（成功 / 部分失败 / 失败 / 暂停）由执行器写入 `app_data_dir/sync_history.json`，包含任务快照、方向、触发方式、起止时间、计数摘要与逐文件变更（由同步引擎在 `SyncReport.changes` 中采集，只记录实际发生变更、冲突跳过与失败的文件/目录，不记录未变化的跳过项）；最多保留 200 条，写入后推送 `sync-history-updated` 事件让前端实时刷新。
- **自动同步**：每个开启自动同步的任务由 `notify`（macOS FSEvents）递归监听本地目录，事件静默 `debounce_seconds` 后合并触发一次同步；忽略隐藏/临时文件与仅访问/元数据事件；同步自身写入本地的路径在 10 秒抑制窗口内不触发；所有手动与自动同步经中央执行器串行执行，避免 115 接口限流。

## 开发

```bash
# 安装依赖
pnpm install

# 启动开发（需已配置 Rust 工具链）
pnpm tauri dev

# 构建生产版（含在线更新产物，需要签名私钥）
export TAURI_SIGNING_PRIVATE_KEY="$HOME/.tauri/qfsync.key"
export TAURI_SIGNING_PRIVATE_KEY_PASSWORD=""
pnpm tauri build --bundles app
```

> 提示：Rust 工具链需在 `~/.cargo/bin`，若 `cargo` 不可用，先执行
> `source ~/.zprofile` 或 `export PATH="$HOME/.cargo/bin:$PATH"`。

## 发布与在线更新

应用通过 `tauri-plugin-updater` 从 GitHub Release 的 `latest.json` 检查更新：
`https://github.com/oldbaiyang/qfsync/releases/latest/download/latest.json`。

- 签名密钥对：私钥 `~/.tauri/qfsync.key`（**不要提交到仓库，务必备份**），公钥已写入 `src-tauri/tauri.conf.json` 的 `plugins.updater.pubkey`
- 每次发版前先修改 `package.json`、`src-tauri/Cargo.toml`、`src-tauri/tauri.conf.json` 三处版本号
- 构建后 `src-tauri/target/release/bundle/macos/` 会生成 `qfsync.app.tar.gz` 与 `qfsync.app.tar.gz.sig`
- 需要在 Release 中额外上传 `latest.json`（Tauri CLI 不自动生成）：

```json
{
  "version": "0.2.0",
  "notes": "本次更新内容",
  "pub_date": "2026-12-25T02:35:42Z",
  "platforms": {
    "darwin-aarch64": {
      "signature": "<qfsync.app.tar.gz.sig 的内容>",
      "url": "https://github.com/oldbaiyang/qfsync/releases/download/v0.2.0/qfsync.app.tar.gz"
    }
  }
}
```

- 同时上传 `qfsync.app.tar.gz` 与 `latest.json`；给新用户的首装包可继续提供 `qfsync_<version>_aarch64.app.zip`
- 只有 `latest.json` 指向的版本号高于当前应用版本时才会触发更新；更新包签名必须与内置公钥匹配，否则会被拒绝

## 115 接口参考

- 开放平台：https://open.115.com/
- 授权文档：https://www.yuque.com/115yun/open/shtpzfhewv5nag11
- 文件接口：`proapi.115.com/open/ufile/*`、`/open/upload/*`

## 待办 / 风险

- [ ] 115 开放接口可能对自动同步有频率限制，需注意合规使用
- [ ] 双向同步按文件大小 + 修改时间判断变更，同大小同秒内的修改可能识别不到（可考虑内容哈希）
