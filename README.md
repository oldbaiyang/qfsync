# qfsync

本地目录 ↔ 网盘同步工具（macOS 优先，后续适配 Windows）。

使用 **Rust + Tauri 2 + Vue 3** 构建，Rust 负责核心同步引擎与网盘客户端，前端提供图形界面。

## 功能

- [x] 115 网盘扫码登录（官方 OAuth 2.0 + PKCE 设备码授权，无需开发者资质）
- [x] 登录态持久化（记住登录，重启免扫码，access_token 自动续期）
- [x] 本地 → 网盘 单向备份
- [x] 网盘 → 本地 单向恢复
- [x] 增量同步（按大小 + 修改时间比对）
- [x] 大文件 OSS 分片上传（100MB 以上自动分片，HMAC-SHA1 V1 签名）
- [ ] 双向同步（架构已预留，待实现冲突处理策略）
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
    └── state.rs         # 全局应用状态
```

### 关键设计

- **存储抽象**：`StorageBackend` 是统一的异步 trait（`list / mkdir / upload / download / delete / rename`），本地与网盘实现同一接口。新增网盘只需新增一个 backend 实现，同步引擎零改动。
- **115 认证**：走官方 `passportapi.115.com/open/authDeviceCode` 设备码授权，`client_id` 使用社区公开的 `100195125`，拿到 `access_token` + `refresh_token`（可续期）。
- **同步引擎**：递归收集两端目录树为「相对路径 → 元数据」映射，按大小/修改时间比对做增量同步。

## 开发

```bash
# 安装依赖
pnpm install

# 启动开发（需已配置 Rust 工具链）
pnpm tauri dev

# 构建生产版
pnpm tauri build
```

> 提示：Rust 工具链需在 `~/.cargo/bin`，若 `cargo` 不可用，先执行
> `source ~/.zprofile` 或 `export PATH="$HOME/.cargo/bin:$PATH"`。

## 115 接口参考

- 开放平台：https://open.115.com/
- 授权文档：https://www.yuque.com/115yun/open/shtpzfhewv5nag11
- 文件接口：`proapi.115.com/open/ufile/*`、`/open/upload/*`

## 待办 / 风险

- [ ] 双向同步冲突处理策略（同时修改同一文件）
- [ ] 文件监听（`notify` crate）实现自动同步
- [ ] 上传断点续传（`upload/resume` 接口已封装可接入）
- [ ] 115 开放接口可能对自动同步有频率限制，需注意合规使用
