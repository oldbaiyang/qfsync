<script setup lang="ts">
import { ref, onMounted, onUnmounted } from "vue";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import QRCode from "qrcode";

// ===== 状态 =====
const loggedIn = ref(false);
const userId = ref("");

const localPath = ref("");
const remotePath = ref("");
const direction = ref("local_to_remote");

// ===== 网盘目录浏览器 =====
const showDirBrowser = ref(false);
const dirBrowserPath = ref(""); // 当前浏览的远端相对路径（空 = 根目录）
const dirBrowserEntries = ref<
  { name: string; is_dir: boolean; size: number }[]
>([]);
const dirBrowserLoading = ref(false);
const dirBrowserError = ref("");

// 新建目录
const showNewDir = ref(false);
const newDirName = ref("");

// 重命名目录
const renamingTarget = ref<string | null>(null); // 被重命名的目录名
const renameNewName = ref("");

const syncing = ref(false);
const progress = ref<{
  currentPath: string;
  done: number;
  total: number;
  action: string;
  transferred: number;
  fileSize: number;
} | null>(null);
const logs = ref<string[]>([]);

const qrImage = ref("");
const qrUid = ref("");
const qrStatus = ref(""); // pending / scanned / expired
let pollTimer: number | null = null;

// ===== 工具 =====
function formatSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

function addLog(msg: string) {
  logs.value.push(`[${new Date().toLocaleTimeString()}] ${msg}`);
  if (logs.value.length > 200) logs.value.shift();
}

// ===== 登录 =====
async function checkLogin() {
  try {
    const state = await invoke<{ logged_in: boolean; user_id: string }>("pan115_login_state");
    loggedIn.value = state.logged_in;
    if (state.logged_in) {
      await fetchUserInfo();
    }
  } catch (e) {
    addLog(`检查登录态失败: ${e}`);
  }
}

async function startQrLogin() {
  qrStatus.value = "";
  try {
    const payload = await invoke<{ uid: string; qrcode: string }>("pan115_request_qrcode");
    qrUid.value = payload.uid;
    qrImage.value = await QRCode.toDataURL(payload.qrcode, { width: 240, margin: 1 });
    addLog("已生成登录二维码，请用 115 App 扫码");
    startPolling();
  } catch (e) {
    addLog(`生成二维码失败: ${e}`);
  }
}

function startPolling() {
  stopPolling();
  pollTimer = window.setInterval(async () => {
    try {
      const result = await invoke<{ status: string; user_id: string }>("pan115_poll_login", {
        uid: qrUid.value,
      });
      if (result.status === "scanned") {
        qrStatus.value = "scanned";
      } else if (result.status === "confirmed") {
        stopPolling();
        loggedIn.value = true;
        addLog("登录成功");
        // 清空二维码与登录会话
        qrImage.value = "";
        qrUid.value = "";
        qrStatus.value = "";
        // 获取真实账号信息
        await fetchUserInfo();
      } else if (result.status === "expired") {
        stopPolling();
        qrStatus.value = "expired";
        addLog("二维码已过期，请重新生成");
      }
    } catch (e) {
      // 静默处理轮询错误
    }
  }, 2000);
}

async function fetchUserInfo() {
  try {
    const info = await invoke<{ user_name: string; user_id: string }>("pan115_user_info");
    userId.value = info.user_name || info.user_id || "已登录";
  } catch (e) {
    userId.value = "已登录";
    addLog(`获取账号信息失败: ${e}`);
  }
}

function stopPolling() {
  if (pollTimer !== null) {
    clearInterval(pollTimer);
    pollTimer = null;
  }
}

async function logout() {
  await invoke("pan115_logout");
  loggedIn.value = false;
  userId.value = "";
  addLog("已退出登录");
}

// ===== 目录选择 =====
async function chooseDir() {
  try {
    const selected = await open({ directory: true, multiple: false });
    if (typeof selected === "string") {
      localPath.value = selected;
      addLog(`已选择目录: ${selected}`);
    }
  } catch (e) {
    addLog(`打开目录选择失败: ${e}`);
  }
}

// ===== 网盘目录浏览 =====
interface DirEntry {
  name: string;
  is_dir: boolean;
  size: number;
}

async function loadDirEntries() {
  dirBrowserLoading.value = true;
  dirBrowserError.value = "";
  try {
    const entries = await invoke<DirEntry[]>("pan115_list", {
      path: dirBrowserPath.value,
    });
    dirBrowserEntries.value = entries;
  } catch (e) {
    dirBrowserError.value = `加载目录失败: ${e}`;
    dirBrowserEntries.value = [];
  } finally {
    dirBrowserLoading.value = false;
  }
}

async function openDirBrowser() {
  if (!loggedIn.value) {
    addLog("请先登录 115 网盘");
    return;
  }
  // 从当前已填的 remotePath 作为起始浏览位置（若存在）
  dirBrowserPath.value = (remotePath.value || "").trim().replace(/^\/+|\/+$/g, "");
  showDirBrowser.value = true;
  await loadDirEntries();
}

function enterDir(name: string) {
  dirBrowserPath.value = dirBrowserPath.value
    ? `${dirBrowserPath.value}/${name}`
    : name;
  loadDirEntries();
}

function goUp() {
  if (!dirBrowserPath.value) return;
  const idx = dirBrowserPath.value.lastIndexOf("/");
  dirBrowserPath.value = idx === -1 ? "" : dirBrowserPath.value.slice(0, idx);
  loadDirEntries();
}

function confirmSelectDir() {
  remotePath.value = dirBrowserPath.value;
  showDirBrowser.value = false;
  addLog(
    `已选择网盘目录: ${remotePath.value || "网盘根目录"}`
  );
}

// 面包屑分段
function breadcrumbParts(): { label: string; path: string }[] {
  const parts = [{ label: "根目录", path: "" }];
  if (dirBrowserPath.value) {
    dirBrowserPath.value.split("/").forEach((seg, i, arr) => {
      const p = arr.slice(0, i + 1).join("/");
      parts.push({ label: seg, path: p });
    });
  }
  return parts;
}

function jumpToPath(path: string) {
  dirBrowserPath.value = path;
  loadDirEntries();
}

// 新建目录
async function createDir() {
  const name = newDirName.value.trim();
  if (!name) {
    dirBrowserError.value = "请输入目录名";
    return;
  }
  try {
    await invoke("pan115_mkdir", {
      parentPath: dirBrowserPath.value,
      name,
    });
    newDirName.value = "";
    showNewDir.value = false;
    addLog(`已新建目录: ${name}`);
    await loadDirEntries();
  } catch (e) {
    dirBrowserError.value = `新建目录失败: ${e}`;
  }
}

// 开始重命名
function startRename(name: string) {
  renamingTarget.value = name;
  renameNewName.value = name;
}
// 确认重命名
async function confirmRename() {
  const target = renamingTarget.value;
  const newName = renameNewName.value.trim();
  if (!target || !newName) {
    dirBrowserError.value = "请输入目录名";
    return;
  }
  const oldPath = dirBrowserPath.value
    ? `${dirBrowserPath.value}/${target}`
    : target;
  try {
    await invoke("pan115_rename", {
      path: oldPath,
      newName,
    });
    renamingTarget.value = null;
    renameNewName.value = "";
    addLog(`已重命名: ${target} → ${newName}`);
    await loadDirEntries();
  } catch (e) {
    dirBrowserError.value = `重命名失败: ${e}`;
  }
}

function cancelRename() {
  renamingTarget.value = null;
  renameNewName.value = "";
}

// ===== 同步 =====
async function startSync() {
  if (!localPath.value) {
    addLog("请先选择要同步的本地目录");
    return;
  }
  if (!loggedIn.value) {
    addLog("请先登录 115 网盘");
    return;
  }
  syncing.value = true;
  progress.value = null;
  const remoteDesc = remotePath.value || "网盘根目录";
  addLog(`开始同步: ${localPath.value} → ${remoteDesc}`);
  try {
    const report = await invoke<{
      uploaded: number;
      downloaded: number;
      deleted: number;
      skipped: number;
      failed: number;
      errors: string[];
    }>("run_sync", {
      localPath: localPath.value,
      remotePath: remotePath.value || null,
      direction: direction.value,
    });
    addLog(
      `同步完成：上传 ${report.uploaded}，下载 ${report.downloaded}，删除 ${report.deleted}，跳过 ${report.skipped}，失败 ${report.failed}`
    );
    if (report.errors && report.errors.length > 0) {
      report.errors.forEach((e: string) => addLog(`错误: ${e}`));
    }
  } catch (e) {
    addLog(`同步失败: ${e}`);
  } finally {
    syncing.value = false;
    progress.value = null;
  }
}

// ===== 生命周期 =====
onMounted(async () => {
  await checkLogin();

  // 监听同步进度事件
  const unlisten = await listen<{
    current_path: string;
    done: number;
    total: number;
    action: string;
    transferred: number;
    file_size: number;
  }>("sync-progress", (event) => {
    progress.value = {
      currentPath: event.payload.current_path,
      done: event.payload.done,
      total: event.payload.total,
      action: event.payload.action,
      transferred: event.payload.transferred,
      fileSize: event.payload.file_size,
    };
  });
  onUnmounted(() => {
    unlisten();
    stopPolling();
  });
});
</script>

<template>
  <div class="app">
    <header class="header">
      <h1>qfsync</h1>
      <span class="subtitle">本地目录 ↔ 115 网盘同步工具</span>
      <div class="login-status">
        <template v-if="loggedIn">
          <span class="badge ok">已登录 · {{ userId }}</span>
          <button class="btn ghost" @click="logout">退出</button>
        </template>
        <template v-else>
          <span class="badge warn">未登录</span>
        </template>
      </div>
    </header>

    <!-- 登录区 -->
    <section v-if="!loggedIn" class="card login-card">
      <h2>登录 115 网盘</h2>
      <p class="hint">使用 115 App 扫码登录，安全便捷。</p>
      <button class="btn primary" @click="startQrLogin">生成登录二维码</button>

      <div v-if="qrImage" class="qr-box">
        <img :src="qrImage" alt="登录二维码" />
        <div class="qr-tip">
          <template v-if="qrStatus === ''">请用 115 App 扫码</template>
          <template v-else-if="qrStatus === 'scanned'">已扫码，请在手机上确认</template>
          <template v-else-if="qrStatus === 'expired'">
            <span class="warn-text">二维码已过期</span>
          </template>
        </div>
        <button v-if="qrStatus === 'expired'" class="btn ghost" @click="startQrLogin">重新生成</button>
      </div>
    </section>

    <!-- 同步配置区 -->
    <section class="card">
      <h2>同步配置</h2>
      <div class="field">
        <label>本地目录</label>
        <div class="dir-row">
          <input v-model="localPath" placeholder="选择要同步的本地目录" readonly />
          <button class="btn" @click="chooseDir">浏览…</button>
        </div>
      </div>

      <div class="field">
        <label>网盘目标目录</label>
        <div class="dir-row">
          <input v-model="remotePath" placeholder="留空则同步到网盘根目录" readonly />
          <button class="btn" :disabled="!loggedIn" @click="openDirBrowser">浏览…</button>
        </div>
        <div class="hint">相对网盘根目录的路径，可点击「浏览」从网盘中选择</div>
      </div>

      <div class="field">
        <label>同步方向</label>
        <div class="radio-group">
          <label class="radio">
            <input type="radio" value="local_to_remote" v-model="direction" />
            <span>本地 → 网盘（备份）</span>
          </label>
          <label class="radio">
            <input type="radio" value="remote_to_local" v-model="direction" />
            <span>网盘 → 本地（恢复）</span>
          </label>
          <label class="radio disabled">
            <input type="radio" value="bidirectional" v-model="direction" disabled />
            <span>双向同步（开发中）</span>
          </label>
        </div>
      </div>

      <button
        class="btn primary big"
        :disabled="syncing || !loggedIn || !localPath"
        @click="startSync"
      >
        {{ syncing ? "同步中…" : "开始同步" }}
      </button>

      <!-- 进度条 -->
      <div v-if="progress" class="progress-box">
        <!-- 文件级进度（上传/下载时显示字节进度） -->
        <div v-if="progress.fileSize > 0" class="file-progress">
          <div class="progress-bar">
            <div
              class="progress-fill"
              :style="{
                width:
                  progress.fileSize > 0
                    ? Math.min(100, (progress.transferred / progress.fileSize) * 100) + '%'
                    : '0%',
              }"
            ></div>
          </div>
          <div class="progress-text">
            <span>{{ progress.action }}: {{ progress.currentPath }}</span>
            <span>{{ formatSize(progress.transferred) }} / {{ formatSize(progress.fileSize) }}</span>
          </div>
        </div>
        <!-- 文件级进度条（总体进度） -->
        <div class="progress-bar">
          <div
            class="progress-fill"
            :style="{ width: progress.total > 0 ? (progress.done / progress.total) * 100 + '%' : '0%' }"
          ></div>
        </div>
        <div class="progress-text">
          <span>{{ progress.action }}: {{ progress.currentPath }}</span>
          <span>{{ progress.done }}/{{ progress.total }} 个文件</span>
        </div>
      </div>
    </section>

    <!-- 日志区 -->
    <section class="card">
      <h2>日志</h2>
      <div class="logs">
        <div v-for="(line, i) in logs" :key="i" class="log-line">{{ line }}</div>
        <div v-if="logs.length === 0" class="hint">暂无日志</div>
      </div>
    </section>

    <!-- 网盘目录浏览模态框 -->
    <div v-if="showDirBrowser" class="modal-mask" @click.self="showDirBrowser = false">
      <div class="modal">
        <div class="modal-header">
          <h3>选择网盘目录</h3>
          <button class="modal-close" @click="showDirBrowser = false">×</button>
        </div>

        <!-- 面包屑 -->
        <div class="breadcrumb">
          <template v-for="(part, i) in breadcrumbParts()" :key="part.path">
            <span v-if="i > 0" class="crumb-sep">/</span>
            <button class="crumb" @click="jumpToPath(part.path)">{{ part.label }}</button>
          </template>
        </div>

        <!-- 目录列表 -->
        <div class="dir-list">
          <button v-if="dirBrowserPath" class="dir-item up" @click="goUp">
            <span class="dir-icon">↩</span>
            <span class="dir-name">返回上级</span>
          </button>

          <div v-if="dirBrowserLoading" class="dir-loading">加载中…</div>
          <div v-else-if="dirBrowserError" class="dir-error">{{ dirBrowserError }}</div>
          <template v-else>
            <template
              v-for="entry in dirBrowserEntries.filter((e) => e.is_dir)"
              :key="entry.name"
            >
              <!-- 重命名中的目录项：就地显示输入框 -->
              <div v-if="renamingTarget === entry.name" class="rename-row">
                <input
                  v-model="renameNewName"
                  class="rename-input"
                  placeholder="输入新名称"
                  @keyup.enter="confirmRename"
                />
                <button class="btn primary sm" @click="confirmRename">确定</button>
                <button class="btn sm" @click="cancelRename">取消</button>
              </div>
              <!-- 正常目录项 -->
              <div v-else class="dir-item" @click="enterDir(entry.name)">
                <span class="dir-icon">📁</span>
                <span class="dir-name">{{ entry.name }}</span>
                <span class="dir-actions" @click.stop>
                  <button class="rename-btn" title="重命名" @click="startRename(entry.name)">重命名</button>
                </span>
              </div>
            </template>
            <div v-if="dirBrowserEntries.filter((e) => e.is_dir).length === 0" class="hint">
              该目录下没有子目录
            </div>
          </template>
        </div>

        <div class="modal-footer">
          <button class="btn ghost" @click="showNewDir = !showNewDir">＋ 新建目录</button>
          <span class="cur-path">当前：{{ dirBrowserPath || "网盘根目录" }}</span>
          <div class="footer-btns">
            <button class="btn ghost" @click="showDirBrowser = false">取消</button>
            <button class="btn primary" @click="confirmSelectDir">选择此目录</button>
          </div>
        </div>

        <!-- 新建目录输入行 -->
        <div v-if="showNewDir" class="new-dir-row">
          <input
            v-model="newDirName"
            class="rename-input"
            placeholder="输入新目录名"
            @keyup.enter="createDir"
          />
          <button class="btn primary sm" @click="createDir">创建</button>
          <button class="btn sm" @click="showNewDir = false">取消</button>
        </div>
      </div>
    </div>
  </div>
</template>

<style>
:root {
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", "PingFang SC", "Hiragino Sans GB",
    "Microsoft YaHei", sans-serif;
  font-size: 14px;
  line-height: 1.6;
  color: #1a1a1a;
  background-color: #f5f6f8;
  font-synthesis: none;
  text-rendering: optimizeLegibility;
  -webkit-font-smoothing: antialiased;
}

* {
  box-sizing: border-box;
}

body {
  margin: 0;
}

.app {
  max-width: 720px;
  margin: 0 auto;
  padding: 24px 20px 40px;
}

.header {
  display: flex;
  align-items: baseline;
  gap: 12px;
  margin-bottom: 20px;
}

.header h1 {
  font-size: 22px;
  font-weight: 600;
  margin: 0;
}

.subtitle {
  color: #888;
  flex: 1;
}

.login-status {
  display: flex;
  align-items: center;
  gap: 8px;
}

.badge {
  font-size: 12px;
  padding: 2px 10px;
  border-radius: 20px;
}

.badge.ok {
  background: #e6f7e6;
  color: #2e7d32;
}

.badge.warn {
  background: #fff3e0;
  color: #e65100;
}

.card {
  background: #fff;
  border-radius: 12px;
  padding: 20px;
  margin-bottom: 16px;
  box-shadow: 0 1px 3px rgba(0, 0, 0, 0.06);
}

.card h2 {
  font-size: 16px;
  font-weight: 600;
  margin: 0 0 12px;
}

.hint {
  color: #999;
  font-size: 13px;
}

.btn {
  display: inline-block;
  padding: 8px 16px;
  border-radius: 8px;
  border: 1px solid #d0d0d0;
  background: #fff;
  cursor: pointer;
  font-size: 14px;
  transition: all 0.15s;
}

.btn:hover {
  border-color: #888;
}

.btn.primary {
  background: #2563eb;
  border-color: #2563eb;
  color: #fff;
}

.btn.primary:hover {
  background: #1d4ed8;
}

.btn.primary:disabled {
  background: #a5b4d4;
  border-color: #a5b4d4;
  cursor: not-allowed;
}

.btn.ghost {
  background: transparent;
  border-color: transparent;
  color: #2563eb;
}

.btn.big {
  width: 100%;
  padding: 12px;
  font-size: 15px;
  font-weight: 500;
}

.qr-box {
  margin-top: 16px;
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 10px;
}

.qr-box img {
  border: 1px solid #eee;
  border-radius: 8px;
}

.qr-tip {
  font-size: 13px;
  color: #666;
}

.warn-text {
  color: #d32f2f;
}

.field {
  margin-bottom: 16px;
}

.field label {
  display: block;
  font-size: 13px;
  font-weight: 500;
  color: #555;
  margin-bottom: 6px;
}

.dir-row {
  display: flex;
  gap: 8px;
}

.dir-row input {
  flex: 1;
  padding: 8px 12px;
  border: 1px solid #d0d0d0;
  border-radius: 8px;
  font-size: 14px;
}

.radio-group {
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.radio {
  display: flex;
  align-items: center;
  gap: 8px;
  cursor: pointer;
  font-size: 14px;
}

.radio.disabled {
  opacity: 0.5;
  cursor: not-allowed;
}

.progress-box {
  margin-top: 16px;
}

.file-progress {
  margin-bottom: 12px;
  padding-bottom: 12px;
  border-bottom: 1px dashed #e0e0e0;
}

.progress-bar {
  height: 8px;
  background: #eef0f3;
  border-radius: 4px;
  overflow: hidden;
}

.progress-fill {
  height: 100%;
  background: #2563eb;
  border-radius: 4px;
  transition: width 0.3s;
}

.progress-text {
  display: flex;
  justify-content: space-between;
  font-size: 12px;
  color: #888;
  margin-top: 6px;
  gap: 12px;
}

.progress-text span:first-child {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.logs {
  background: #fafafa;
  border-radius: 8px;
  padding: 12px;
  max-height: 240px;
  overflow-y: auto;
  font-family: "SF Mono", Monaco, Menlo, monospace;
  font-size: 12px;
}

.log-line {
  color: #555;
  padding: 2px 0;
  word-break: break-all;
}

/* ===== 目录浏览模态框 ===== */
.modal-mask {
  position: fixed;
  inset: 0;
  background: rgba(0, 0, 0, 0.4);
  display: flex;
  align-items: center;
  justify-content: center;
  z-index: 100;
}

.modal {
  background: #fff;
  border-radius: 12px;
  width: 90%;
  max-width: 480px;
  max-height: 80vh;
  display: flex;
  flex-direction: column;
  overflow: hidden;
  box-shadow: 0 8px 30px rgba(0, 0, 0, 0.2);
}

.modal-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 16px 20px;
  border-bottom: 1px solid #eee;
}

.modal-header h3 {
  margin: 0;
  font-size: 16px;
  font-weight: 600;
}

.modal-close {
  border: none;
  background: transparent;
  font-size: 22px;
  line-height: 1;
  cursor: pointer;
  color: #888;
  padding: 0 4px;
}

.breadcrumb {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 4px;
  padding: 10px 20px;
  border-bottom: 1px solid #f0f0f0;
  font-size: 13px;
}

.crumb-sep {
  color: #ccc;
}

.crumb {
  border: none;
  background: transparent;
  color: #2563eb;
  cursor: pointer;
  padding: 2px 4px;
  border-radius: 4px;
  font-size: 13px;
}

.crumb:hover {
  background: #eef3ff;
}

.dir-list {
  flex: 1;
  overflow-y: auto;
  padding: 8px;
  min-height: 200px;
  max-height: 320px;
}

.dir-item {
  display: flex;
  align-items: center;
  gap: 10px;
  width: 100%;
  padding: 10px 12px;
  border: none;
  background: transparent;
  cursor: pointer;
  border-radius: 8px;
  text-align: left;
  font-size: 14px;
}

.dir-item:hover {
  background: #f2f4f7;
}

.dir-item.up {
  color: #888;
}

.dir-icon {
  font-size: 16px;
}

.dir-name {
  flex: 1;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.dir-actions {
  display: flex;
  align-items: center;
  flex-shrink: 0;
}

.rename-btn {
  border: 1px solid #d0d0d0;
  background: #fff;
  cursor: pointer;
  font-size: 12px;
  padding: 2px 8px;
  border-radius: 4px;
  line-height: 1.5;
  color: #555;
}

.rename-btn:hover {
  border-color: #2563eb;
  color: #2563eb;
  background: #eef3ff;
}

.rename-row,
.new-dir-row {
  display: flex;
  gap: 8px;
  padding: 8px 12px;
  align-items: center;
}

.rename-input {
  flex: 1;
  padding: 6px 10px;
  border: 1px solid #d0d0d0;
  border-radius: 6px;
  font-size: 14px;
}

.btn.sm {
  padding: 5px 10px;
  font-size: 13px;
  border-radius: 6px;
}

.new-dir-row {
  border-top: 1px solid #f0f0f0;
  padding: 12px 20px;
}

.dir-loading,
.dir-error {
  padding: 20px;
  text-align: center;
  color: #888;
  font-size: 13px;
}

.dir-error {
  color: #d32f2f;
}

.modal-footer {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 14px 20px;
  border-top: 1px solid #eee;
}

.cur-path {
  flex: 1;
  font-size: 12px;
  color: #888;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.footer-btns {
  display: flex;
  gap: 8px;
}

@media (prefers-color-scheme: dark) {
  :root {
    color: #e8e8e8;
    background-color: #1e1f22;
  }
  .card {
    background: #2a2b2f;
    box-shadow: 0 1px 3px rgba(0, 0, 0, 0.3);
  }
  .subtitle,
  .hint {
    color: #888;
  }
  .btn {
    background: #3a3b40;
    border-color: #555;
    color: #e8e8e8;
  }
  .btn.primary {
    background: #2563eb;
    border-color: #2563eb;
  }
  .dir-row input {
    background: #3a3b40;
    border-color: #555;
    color: #e8e8e8;
  }
  .file-progress {
    border-bottom-color: #444;
  }
  .logs {
    background: #1a1b1e;
  }
  .log-line {
    color: #bbb;
  }
  .badge.ok {
    background: #1e3a1e;
    color: #7ccf7c;
  }
  .badge.warn {
    background: #3a2a10;
    color: #e8a04c;
  }
  .progress-bar {
    background: #3a3b40;
  }
  .modal {
    background: #2a2b2f;
    box-shadow: 0 8px 30px rgba(0, 0, 0, 0.5);
  }
  .modal-header,
  .modal-footer {
    border-color: #3a3b40;
  }
  .breadcrumb {
    border-color: #333;
  }
  .crumb:hover {
    background: #333a4d;
  }
  .dir-item:hover {
    background: #33353a;
  }
  .modal-close {
    color: #bbb;
  }
  .rename-input {
    background: #3a3b40;
    border-color: #555;
    color: #e8e8e8;
  }
  .rename-btn {
    background: #3a3b40;
    border-color: #555;
    color: #bbb;
  }
  .rename-btn:hover {
    border-color: #2563eb;
    color: #7cb3ff;
    background: #333a4d;
  }
  .new-dir-row {
    border-color: #333;
  }
}
</style>
