<script setup lang="ts">
import { ref, computed, watch, onMounted, onUnmounted } from "vue";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import QRCode from "qrcode";

// ===== 类型 =====
interface SyncTask {
  id: string;
  name: string;
  local_path: string;
  remote_path: string;
  direction: string;
  conflict_strategy: string;
  auto_sync: boolean;
  debounce_seconds: number;
  excludes: string[];
  last_sync_at: number | null;
  last_result: string | null;
}

interface WatcherStatus {
  watching: boolean;
  syncing: boolean;
  paused: boolean;
  error: string | null;
}

interface SyncReport {
  uploaded: number;
  downloaded: number;
  deleted: number;
  skipped: number;
  conflicts: number;
  failed: number;
  errors: string[];
}

// ===== 状态 =====
const loggedIn = ref(false);
const userId = ref("");

const localPath = ref("");
const remotePath = ref("");
const direction = ref("local_to_remote");
// 双向同步冲突处理策略
const conflictStrategy = ref("newer_wins");

// ===== 同步任务 =====
const tasks = ref<SyncTask[]>([]);
const activeTaskId = ref(""); // 空串表示新建未保存
const taskName = ref("");
const autoSync = ref(false);
const debounceSeconds = ref(3);
const excludes = ref<string[]>([]); // 排除的子目录（相对本地同步根目录）
// 排除目录选择弹窗
const showExcludePicker = ref(false);
const excludePickerRel = ref(""); // 当前浏览的相对路径（空 = 本地根目录）
const excludePickerDirs = ref<string[]>([]);
const excludePickerLoading = ref(false);
const excludePickerError = ref("");
const taskStatuses = ref<Record<string, WatcherStatus>>({});
const deleteArmed = ref(false);
let deleteTimer: number | null = null;

const currentTask = computed(
  () => tasks.value.find((t) => t.id === activeTaskId.value) || null
);
const currentStatus = computed<WatcherStatus | null>(
  () => taskStatuses.value[activeTaskId.value] || null
);
const paused = computed(() => !!currentStatus.value?.paused);
const statusText = computed(() => {
  if (!activeTaskId.value) return "未保存";
  const s = currentStatus.value;
  if (!s) return "未开启自动同步";
  if (s.paused) return s.syncing ? "暂停中…" : "已暂停";
  if (s.syncing) return "同步中…";
  if (s.error) return `监听异常：${s.error}`;
  if (s.watching) return "自动同步监听中";
  return "未开启自动同步";
});
const statusClass = computed(() => {
  const s = currentStatus.value;
  if (!activeTaskId.value) return "muted";
  if (s?.paused) return "warn";
  if (s?.error) return "warn";
  if (s?.watching) return "ok";
  return "muted";
});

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

function formatTime(ts: number): string {
  return new Date(ts * 1000).toLocaleString();
}

function formatReport(r: SyncReport): string {
  return `上传 ${r.uploaded}，下载 ${r.downloaded}，删除 ${r.deleted}，跳过 ${r.skipped}，冲突 ${r.conflicts}，失败 ${r.failed}`;
}

function directionLabelOf(v: string): string {
  return v === "remote_to_local"
    ? "网盘 → 本地"
    : v === "bidirectional"
      ? "双向同步"
      : "本地 → 网盘";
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

// ===== 同步任务 =====
function applyTask(t: SyncTask) {
  activeTaskId.value = t.id;
  taskName.value = t.name;
  localPath.value = t.local_path;
  remotePath.value = t.remote_path;
  direction.value = t.direction;
  conflictStrategy.value = t.conflict_strategy;
  autoSync.value = t.auto_sync;
  debounceSeconds.value = t.debounce_seconds;
  excludes.value = [...(t.excludes || [])];
  syncing.value = !!taskStatuses.value[t.id]?.syncing;
}

async function loadTasks() {
  try {
    const payload = await invoke<{
      tasks: SyncTask[];
      active_task_id: string | null;
      statuses: Record<string, WatcherStatus>;
    }>("list_tasks");
    tasks.value = payload.tasks;
    taskStatuses.value = payload.statuses || {};
    const active =
      payload.tasks.find((t) => t.id === payload.active_task_id) || payload.tasks[0];
    if (active) {
      applyTask(active);
    }
  } catch (e) {
    addLog(`加载同步任务失败: ${e}`);
  }
}

function buildTaskPayload(): SyncTask {
  const existing = tasks.value.find((t) => t.id === activeTaskId.value);
  return {
    id: activeTaskId.value,
    name: taskName.value.trim(),
    local_path: localPath.value,
    remote_path: remotePath.value,
    direction: direction.value,
    conflict_strategy: conflictStrategy.value,
    auto_sync: autoSync.value && direction.value !== "remote_to_local",
    debounce_seconds: debounceSeconds.value,
    excludes: [...excludes.value],
    last_sync_at: existing?.last_sync_at ?? null,
    last_result: existing?.last_result ?? null,
  };
}

async function saveCurrentTask(silent = false): Promise<SyncTask | null> {
  if (!localPath.value) {
    if (!silent) addLog("请先选择要同步的本地目录");
    return null;
  }
  try {
    const saved = await invoke<SyncTask>("save_task", { task: buildTaskPayload() });
    const idx = tasks.value.findIndex((t) => t.id === saved.id);
    if (idx >= 0) tasks.value[idx] = saved;
    else tasks.value.push(saved);
    activeTaskId.value = saved.id;
    taskName.value = saved.name;
    if (!silent) addLog(`已保存任务: ${saved.name}`);
    return saved;
  } catch (e) {
    addLog(`保存任务失败: ${e}`);
    return null;
  }
}

async function selectTask(id: string) {
  if (!id) return;
  const t = tasks.value.find((x) => x.id === id);
  if (!t) return;
  applyTask(t);
  progress.value = null;
  try {
    await invoke("set_active_task", { id: t.id });
  } catch (e) {
    addLog(`切换任务失败: ${e}`);
  }
  addLog(`已切换任务: ${t.name}`);
}

function newTask() {
  activeTaskId.value = "";
  taskName.value = "";
  localPath.value = "";
  remotePath.value = "";
  direction.value = "local_to_remote";
  conflictStrategy.value = "newer_wins";
  autoSync.value = false;
  debounceSeconds.value = 3;
  excludes.value = [];
  showExcludePicker.value = false;
  excludePickerRel.value = "";
  excludePickerDirs.value = [];
  progress.value = null;
  syncing.value = false;
  deleteArmed.value = false;
  invoke("set_active_task", { id: null }).catch(() => {});
  addLog("新建同步任务：填写配置后点击「保存任务」或「开始同步」");
}

async function deleteCurrentTask() {
  if (!activeTaskId.value) {
    newTask();
    return;
  }
  // 二次点击确认，避免误删
  if (!deleteArmed.value) {
    deleteArmed.value = true;
    if (deleteTimer) clearTimeout(deleteTimer);
    deleteTimer = window.setTimeout(() => {
      deleteArmed.value = false;
    }, 3000);
    return;
  }
  deleteArmed.value = false;
  if (deleteTimer) {
    clearTimeout(deleteTimer);
    deleteTimer = null;
  }
  const id = activeTaskId.value;
  const t = tasks.value.find((x) => x.id === id);
  try {
    await invoke("delete_task", { id });
    tasks.value = tasks.value.filter((x) => x.id !== id);
    const next = { ...taskStatuses.value };
    delete next[id];
    taskStatuses.value = next;
    addLog(`已删除任务: ${t?.name || ""}`);
    if (tasks.value.length > 0) {
      applyTask(tasks.value[0]);
      await invoke("set_active_task", { id: tasks.value[0].id }).catch(() => {});
    } else {
      newTask();
    }
  } catch (e) {
    addLog(`删除任务失败: ${e}`);
  }
}

// 自动同步开关 / 防抖时间变化时立即保存（触发后端启停监听器）
async function onAutoSyncChange() {
  if (!localPath.value) return;
  await saveCurrentTask(true);
}

// 切换为「网盘 → 本地」时关闭自动同步
watch(direction, async (val) => {
  if (val === "remote_to_local" && autoSync.value) {
    autoSync.value = false;
    if (activeTaskId.value) await saveCurrentTask(true);
  }
});

// ===== 排除目录勾选 =====
function excludeRelPath(name: string): string {
  return excludePickerRel.value ? `${excludePickerRel.value}/${name}` : name;
}

// 任一上级目录已被排除（勾选后代即可，无需重复排除）
function isAncestorExcluded(rel: string): boolean {
  const parts = rel.split("/");
  for (let i = 1; i < parts.length; i++) {
    if (excludes.value.includes(parts.slice(0, i).join("/"))) return true;
  }
  return false;
}

function isExcludedPath(rel: string): boolean {
  return excludes.value.includes(rel);
}

function toggleExclude(rel: string) {
  if (isAncestorExcluded(rel)) return;
  if (excludes.value.includes(rel)) {
    excludes.value = excludes.value.filter((x) => x !== rel);
  } else {
    // 排除上级后，移除已被覆盖的下级项
    excludes.value = [...excludes.value.filter((x) => !x.startsWith(rel + "/")), rel].sort();
  }
}

function removeExclude(rel: string) {
  excludes.value = excludes.value.filter((x) => x !== rel);
}

function excludePickerBreadcrumb(): { label: string; path: string }[] {
  const parts = [{ label: "本地根目录", path: "" }];
  if (excludePickerRel.value) {
    excludePickerRel.value.split("/").forEach((seg, i, arr) => {
      parts.push({ label: seg, path: arr.slice(0, i + 1).join("/") });
    });
  }
  return parts;
}

async function loadExcludeDirs() {
  excludePickerLoading.value = true;
  excludePickerError.value = "";
  try {
    excludePickerDirs.value = await invoke<string[]>("list_local_dirs", {
      root: localPath.value,
      rel: excludePickerRel.value,
    });
  } catch (e) {
    excludePickerError.value = `加载目录失败: ${e}`;
    excludePickerDirs.value = [];
  } finally {
    excludePickerLoading.value = false;
  }
}

async function openExcludePicker() {
  if (!localPath.value) {
    addLog("请先选择要同步的本地目录");
    return;
  }
  excludePickerRel.value = "";
  showExcludePicker.value = true;
  await loadExcludeDirs();
}

function enterExcludeDir(name: string) {
  excludePickerRel.value = excludeRelPath(name);
  loadExcludeDirs();
}

function jumpExcludePicker(path: string) {
  if (path === excludePickerRel.value) return;
  excludePickerRel.value = path;
  loadExcludeDirs();
}

function excludeGoUp() {
  if (!excludePickerRel.value) return;
  const idx = excludePickerRel.value.lastIndexOf("/");
  excludePickerRel.value = idx === -1 ? "" : excludePickerRel.value.slice(0, idx);
  loadExcludeDirs();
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
  // 同步前自动保存当前配置为任务
  const saved = await saveCurrentTask(true);
  if (!saved) return;
  // 若任务处于暂停状态，点击「开始同步」即重新启动任务（解除暂停并重置取消令牌）
  if (paused.value) {
    try {
      await invoke("resume_task", { taskId: saved.id });
    } catch (e) {
      addLog(`恢复任务失败: ${e}`);
    }
  }
  syncing.value = true;
  progress.value = null;
  const remoteDesc = saved.remote_path || "网盘根目录";
  addLog(`开始同步（${directionLabelOf(saved.direction)}）: ${saved.local_path} ↔ ${remoteDesc}`);
  try {
    const report = await invoke<SyncReport>("run_task_sync", { taskId: saved.id });
    addLog(`同步完成：${formatReport(report)}`);
    if (report.errors && report.errors.length > 0) {
      report.errors.forEach((e: string) => addLog(`错误: ${e}`));
    }
    const idx = tasks.value.findIndex((t) => t.id === saved.id);
    if (idx >= 0) {
      tasks.value[idx].last_sync_at = Math.floor(Date.now() / 1000);
      tasks.value[idx].last_result = formatReport(report);
    }
  } catch (e) {
    const msg = String(e);
    const cancelled = msg.includes("已暂停");
    addLog(cancelled ? "同步已暂停" : `同步失败: ${msg}`);
    const idx = tasks.value.findIndex((t) => t.id === saved.id);
    if (idx >= 0) {
      if (cancelled) {
        tasks.value[idx].last_result = "已暂停";
      } else {
        tasks.value[idx].last_sync_at = Math.floor(Date.now() / 1000);
        tasks.value[idx].last_result = `失败: ${msg}`;
      }
    }
  } finally {
    syncing.value = false;
    progress.value = null;
  }
}

// ===== 暂停 / 恢复同步 =====
async function pauseSync() {
  if (!activeTaskId.value) return;
  try {
    await invoke("pause_task", { taskId: activeTaskId.value });
    addLog("已暂停同步");
  } catch (e) {
    addLog(`暂停失败: ${e}`);
  }
}

// ===== 生命周期 =====
onMounted(async () => {
  await checkLogin();
  await loadTasks();

  // 监听同步进度事件（按当前任务过滤）
  const unlistenProgress = await listen<{
    task_id: string;
    current_path: string;
    done: number;
    total: number;
    action: string;
    transferred: number;
    file_size: number;
  }>("sync-progress", (event) => {
    if (event.payload.task_id !== activeTaskId.value) return;
    progress.value = {
      currentPath: event.payload.current_path,
      done: event.payload.done,
      total: event.payload.total,
      action: event.payload.action,
      transferred: event.payload.transferred,
      fileSize: event.payload.file_size,
    };
  });

  // 同步完成事件：更新任务结果；自动同步写入日志
  const unlistenFinished = await listen<{
    task_id: string;
    trigger: string;
    ok: boolean;
    cancelled: boolean;
    report: SyncReport | null;
    error: string | null;
    summary: string | null;
    last_sync_at: number | null;
  }>("sync-finished", (event) => {
    const p = event.payload;
    const t = tasks.value.find((x) => x.id === p.task_id);
    if (t) {
      if (!p.cancelled) t.last_sync_at = p.last_sync_at;
      t.last_result = p.cancelled
        ? "已暂停"
        : p.ok
          ? p.summary
          : `失败: ${p.error}`;
    }
    if (p.trigger === "auto") {
      if (p.cancelled) {
        addLog("[自动] 同步已暂停");
      } else if (p.ok) {
        addLog(`[自动] 同步完成：${p.summary || ""}`);
        p.report?.errors?.forEach((e) => addLog(`[自动] 错误: ${e}`));
      } else {
        addLog(`[自动] 同步失败: ${p.error}`);
      }
      if (p.task_id === activeTaskId.value) {
        progress.value = null;
      }
    }
  });

  // 任务状态事件：监听中 / 同步中 / 异常
  const unlistenStatus = await listen<{
    task_id: string;
    watching: boolean;
    syncing: boolean;
    paused: boolean;
    error: string | null;
  }>("task-status", (event) => {
    const p = event.payload;
    taskStatuses.value = {
      ...taskStatuses.value,
      [p.task_id]: {
        watching: p.watching,
        syncing: p.syncing,
        paused: p.paused,
        error: p.error,
      },
    };
    if (p.task_id === activeTaskId.value) {
      syncing.value = p.syncing;
    }
  });

  onUnmounted(() => {
    unlistenProgress();
    unlistenFinished();
    unlistenStatus();
    stopPolling();
    if (deleteTimer) clearTimeout(deleteTimer);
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
        <label>同步任务</label>
        <div class="task-row">
          <select
            class="select-input"
            :value="activeTaskId"
            @change="selectTask(($event.target as HTMLSelectElement).value)"
          >
            <option value="" disabled>{{ tasks.length ? "选择任务…" : "暂无保存的任务" }}</option>
            <option v-for="t in tasks" :key="t.id" :value="t.id">
              {{ t.name }}（{{ t.local_path }} ↔ {{ t.remote_path || "网盘根目录" }}）
            </option>
          </select>
          <button class="btn" @click="newTask">新建</button>
          <button class="btn" :class="{ danger: deleteArmed }" @click="deleteCurrentTask">
            {{ deleteArmed ? "确认删除？" : "删除" }}
          </button>
        </div>
        <div class="task-status-line">
          <span class="badge" :class="statusClass">{{ statusText }}</span>
          <span v-if="currentTask?.last_sync_at" class="hint">
            上次同步：{{ formatTime(currentTask.last_sync_at) }} · {{ currentTask.last_result }}
          </span>
          <span v-else-if="currentTask?.last_result" class="hint">
            {{ currentTask.last_result }}
          </span>
        </div>
      </div>

      <div class="field">
        <label>任务名称</label>
        <input v-model="taskName" class="text-input" placeholder="默认使用本地目录名" />
      </div>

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
          <label class="radio">
            <input type="radio" value="bidirectional" v-model="direction" />
            <span>双向同步（两端变更互相同步，删除会传播）</span>
          </label>
        </div>
      </div>

      <div v-if="direction === 'bidirectional'" class="field">
        <label>冲突处理策略</label>
        <select v-model="conflictStrategy" class="select-input">
          <option value="newer_wins">保留较新（按修改时间）</option>
          <option value="local_wins">本地优先</option>
          <option value="remote_wins">网盘优先</option>
          <option value="skip">跳过冲突（不做改动，下次再提示）</option>
        </select>
        <div class="hint">
          两端同时修改同一文件时按此策略处理；首次同步没有历史基线，两端同名但内容不同的文件也会按冲突处理。
        </div>
      </div>

      <div class="field">
        <label class="checkbox-label">
          <input
            type="checkbox"
            v-model="autoSync"
            :disabled="direction === 'remote_to_local'"
            @change="onAutoSyncChange"
          />
          <span>监听本地目录变化，自动同步</span>
        </label>
        <div v-if="autoSync && direction !== 'remote_to_local'" class="debounce-row">
          <span class="hint">变更停止</span>
          <input
            type="number"
            class="num-input"
            min="2"
            max="30"
            v-model.number="debounceSeconds"
            @change="onAutoSyncChange"
          />
          <span class="hint">秒后自动同步（2~30 秒）</span>
        </div>
        <div v-if="direction === 'remote_to_local'" class="hint">
          「网盘 → 本地」方向不支持自动同步
        </div>
        <div v-else class="hint">
          应用运行期间监听本地目录，新增/修改/删除文件在防抖后自动同步；只监听本地，不轮询网盘
        </div>
      </div>

      <div class="field">
        <label>排除子目录（可选）</label>
        <div class="exclude-box">
          <div v-if="excludes.length > 0" class="exclude-tags">
            <span v-for="ex in excludes" :key="ex" class="exclude-tag">
              <span class="exclude-tag-text" :title="ex">{{ ex }}</span>
              <button class="exclude-tag-remove" title="移除" @click="removeExclude(ex)">×</button>
            </span>
          </div>
          <span v-else class="exclude-empty">未排除任何目录</span>
          <button
            class="btn sm"
            :disabled="!localPath || syncing"
            @click="openExcludePicker"
          >
            选择排除目录…
          </button>
        </div>
        <div class="hint">
          排除的目录及其子树都不参与同步，也不触发自动同步
          <template v-if="excludes.length"> · 已排除 {{ excludes.length }} 个目录</template>
        </div>
      </div>

      <div class="btn-row">
        <button class="btn" :disabled="syncing || !localPath" @click="saveCurrentTask()">
          保存任务
        </button>
        <button
          class="btn primary big"
          :disabled="syncing || !loggedIn || !localPath"
          @click="startSync"
        >
          {{ syncing ? "同步中…" : "开始同步" }}
        </button>
        <button
          class="btn"
          :disabled="!syncing || !activeTaskId"
          title="停止本次同步（自动同步也会暂停），之后点「开始同步」可重新启动"
          @click="pauseSync"
        >
          暂停同步
        </button>
      </div>
      <div v-if="paused && !syncing" class="hint paused-hint">
        已暂停：本次同步已停止，自动同步已暂停；点击「开始同步」重新启动同步任务。
      </div>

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

    <!-- 排除目录选择模态框 -->
    <div v-if="showExcludePicker" class="modal-mask" @click.self="showExcludePicker = false">
      <div class="modal">
        <div class="modal-header">
          <h3>选择要排除的本地子目录</h3>
          <button class="modal-close" @click="showExcludePicker = false">×</button>
        </div>

        <!-- 面包屑 -->
        <div class="breadcrumb">
          <template v-for="(part, i) in excludePickerBreadcrumb()" :key="part.path">
            <span v-if="i > 0" class="crumb-sep">/</span>
            <button class="crumb" @click="jumpExcludePicker(part.path)">{{ part.label }}</button>
          </template>
        </div>

        <!-- 目录列表（勾选即排除） -->
        <div class="dir-list">
          <button v-if="excludePickerRel" class="dir-item up" @click="excludeGoUp">
            <span class="dir-icon">↩</span>
            <span class="dir-name">返回上级</span>
          </button>

          <div v-if="excludePickerLoading" class="dir-loading">加载中…</div>
          <div v-else-if="excludePickerError" class="dir-error">{{ excludePickerError }}</div>
          <template v-else>
            <div v-for="name in excludePickerDirs" :key="name" class="dir-item exclude-dir-item">
              <input
                type="checkbox"
                class="exclude-check"
                :checked="
                  isExcludedPath(excludeRelPath(name)) ||
                  isAncestorExcluded(excludeRelPath(name))
                "
                :disabled="isAncestorExcluded(excludeRelPath(name))"
                @change="toggleExclude(excludeRelPath(name))"
              />
              <span class="dir-icon">📁</span>
              <span class="dir-name" @click="enterExcludeDir(name)">{{ name }}</span>
              <span v-if="isAncestorExcluded(excludeRelPath(name))" class="exclude-covered">
                上级已排除
              </span>
              <button class="rename-btn" title="进入目录" @click="enterExcludeDir(name)">进入</button>
            </div>
            <div v-if="excludePickerDirs.length === 0" class="hint">该目录下没有子目录</div>
          </template>
        </div>

        <div class="modal-footer">
          <span class="cur-path">当前：{{ excludePickerRel || "本地根目录" }}</span>
          <div class="footer-btns">
            <button class="btn primary" @click="showExcludePicker = false">完成</button>
          </div>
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

.select-input {
  width: 100%;
  padding: 8px 12px;
  border: 1px solid #d0d0d0;
  border-radius: 8px;
  font-size: 14px;
  background: #fff;
  color: #333;
}

.select-input:focus {
  outline: none;
  border-color: #2563eb;
}

.task-row {
  display: flex;
  gap: 8px;
}

.task-row .select-input {
  flex: 1;
  min-width: 0;
}

.task-status-line {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 8px;
  margin-top: 8px;
}

.badge.muted {
  background: #eef0f3;
  color: #888;
}

.text-input {
  width: 100%;
  padding: 8px 12px;
  border: 1px solid #d0d0d0;
  border-radius: 8px;
  font-size: 14px;
}

.text-input:focus {
  outline: none;
  border-color: #2563eb;
}

.exclude-box {
  display: flex;
  align-items: flex-start;
  gap: 10px;
  flex-wrap: wrap;
  min-height: 42px;
  padding: 8px 10px;
  border: 1px solid #d0d0d0;
  border-radius: 8px;
  background: #fafbfc;
}

.exclude-tags {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
  flex: 1;
  min-width: 0;
}

.exclude-tag {
  display: inline-flex;
  align-items: center;
  gap: 2px;
  max-width: 100%;
  padding: 2px 4px 2px 9px;
  border-radius: 6px;
  background: #eef3ff;
  color: #1d4ed8;
  font-size: 13px;
}

.exclude-tag-text {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  max-width: 260px;
}

.exclude-tag-remove {
  border: none;
  background: transparent;
  color: #1d4ed8;
  cursor: pointer;
  font-size: 15px;
  line-height: 1;
  padding: 0 4px;
  border-radius: 4px;
}

.exclude-tag-remove:hover {
  background: #dbe6ff;
}

.exclude-empty {
  flex: 1;
  align-self: center;
  color: #999;
  font-size: 13px;
}

.exclude-dir-item {
  cursor: default;
}

.exclude-dir-item .dir-name {
  cursor: pointer;
}

.exclude-check {
  width: 16px;
  height: 16px;
  flex-shrink: 0;
  cursor: pointer;
  accent-color: #2563eb;
}

.exclude-check:disabled {
  cursor: not-allowed;
}

.exclude-covered {
  font-size: 12px;
  color: #999;
  flex-shrink: 0;
}

.checkbox-label {
  display: flex !important;
  align-items: center;
  gap: 8px;
  cursor: pointer;
  font-size: 14px !important;
  color: #333 !important;
  margin-bottom: 0 !important;
}

.debounce-row {
  display: flex;
  align-items: center;
  gap: 8px;
  margin: 8px 0 4px;
}

.num-input {
  width: 64px;
  padding: 5px 8px;
  border: 1px solid #d0d0d0;
  border-radius: 6px;
  font-size: 14px;
  text-align: center;
}

.btn-row {
  display: flex;
  gap: 8px;
  align-items: stretch;
}

.paused-hint {
  margin-top: 8px;
}

.btn-row .btn.primary.big {
  flex: 1;
}

.btn.danger {
  background: #d32f2f;
  border-color: #d32f2f;
  color: #fff;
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
  .text-input,
  .num-input,
  .select-input {
    background: #3a3b40;
    border-color: #555;
    color: #e8e8e8;
  }
  .checkbox-label {
    color: #e8e8e8 !important;
  }
  .badge.muted {
    background: #3a3b40;
    color: #999;
  }
  .btn.danger {
    background: #b71c1c;
    border-color: #b71c1c;
    color: #fff;
  }
}
</style>
