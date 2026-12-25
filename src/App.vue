<script setup lang="ts">
import { ref, computed, watch, nextTick, onMounted, onUnmounted } from "vue";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import { getVersion } from "@tauri-apps/api/app";
import { check as checkForUpdate, type Update } from "@tauri-apps/plugin-updater";
import { relaunch } from "@tauri-apps/plugin-process";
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

interface SyncHistoryFile {
  path: string;
  is_dir: boolean;
  action: string;
  status: string;
  size: number;
  error: string | null;
}

interface SyncHistoryEntry {
  id: string;
  task_id: string;
  task_name: string;
  local_path: string;
  remote_path: string;
  direction: string;
  trigger: string;
  started_at: number;
  finished_at: number;
  status: string;
  uploaded: number;
  downloaded: number;
  deleted: number;
  skipped: number;
  conflicts: number;
  failed: number;
  summary: string;
  error: string | null;
  files: SyncHistoryFile[];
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

// 当前页面：任务配置 / 执行监控 / 同步历史
const page = ref<"config" | "monitor" | "history">("config");
// 手动触发同步但后端尚未推送 syncing 状态的任务（避免按钮闪烁）
const manualSyncing = ref<Record<string, boolean>>({});

const currentTask = computed(
  () => tasks.value.find((t) => t.id === activeTaskId.value) || null
);
const currentStatus = computed<WatcherStatus | null>(
  () => taskStatuses.value[activeTaskId.value] || null
);
const paused = computed(() => !!currentStatus.value?.paused);

function isSyncing(id: string): boolean {
  return !!taskStatuses.value[id]?.syncing || !!manualSyncing.value[id];
}

const syncing = computed(() => isSyncing(activeTaskId.value));
const anySyncing = computed(() => tasks.value.some((t) => isSyncing(t.id)));

function statusTextOf(id: string): string {
  if (!id) return "未保存";
  const s = taskStatuses.value[id];
  const busy = isSyncing(id);
  if (s?.paused && !busy) return "已暂停";
  if (busy) return "同步中…";
  if (s?.error) return `监听异常：${s.error}`;
  if (s?.watching) return "监听中";
  return "未开启自动同步";
}

function statusClassOf(id: string): string {
  if (!id) return "muted";
  const s = taskStatuses.value[id];
  if (s?.paused) return "warn";
  if (s?.error) return "warn";
  if (isSyncing(id)) return "info";
  if (s?.watching) return "ok";
  return "muted";
}

const statusText = computed(() => statusTextOf(activeTaskId.value));
const statusClass = computed(() => statusClassOf(activeTaskId.value));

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

interface ProgressInfo {
  currentPath: string;
  done: number;
  total: number;
  action: string;
  transferred: number;
  fileSize: number;
}

// 每个任务各自的实时进度（支持同时观察多个任务）
const taskProgress = ref<Record<string, ProgressInfo>>({});
// 当前选中任务的进度
const progress = computed<ProgressInfo | null>(
  () => taskProgress.value[activeTaskId.value] || null
);

function clearTaskProgress(id: string) {
  if (!taskProgress.value[id]) return;
  const next = { ...taskProgress.value };
  delete next[id];
  taskProgress.value = next;
}

const logs = ref<string[]>([]);
const logsEl = ref<HTMLElement | null>(null);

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
  nextTick(() => {
    if (logsEl.value) logsEl.value.scrollTop = logsEl.value.scrollHeight;
  });
}

function clearLogs() {
  logs.value = [];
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

// ===== 同步历史 =====
const history = ref<SyncHistoryEntry[]>([]);
const historyLoading = ref(false);
const historyTaskFilter = ref("");
const historyStatusFilter = ref("");
const historyExpanded = ref<Record<string, boolean>>({});
const clearHistoryArmed = ref(false);
let clearHistoryTimer: number | null = null;

const pageTitle = computed(() =>
  page.value === "config" ? "任务配置" : page.value === "monitor" ? "执行监控" : "同步历史"
);
const pageDesc = computed(() =>
  page.value === "config"
    ? "管理同步任务：本地目录、网盘目录、同步方向与自动同步规则"
    : page.value === "monitor"
      ? "查看任务运行状态，开始 / 暂停同步并查看实时进度与日志"
      : "查看每次同步的时间、目录、方向、状态与文件明细"
);

const historyTaskOptions = computed(() => {
  const map = new Map<string, string>();
  for (const e of history.value) {
    if (e.task_id && !map.has(e.task_id)) map.set(e.task_id, e.task_name || "未命名任务");
  }
  return Array.from(map, ([id, name]) => ({ id, name }));
});

const filteredHistory = computed(() =>
  history.value.filter((e) => {
    if (historyTaskFilter.value && e.task_id !== historyTaskFilter.value) return false;
    if (historyStatusFilter.value && e.status !== historyStatusFilter.value) return false;
    return true;
  })
);

async function loadHistory() {
  if (!loggedIn.value) return;
  historyLoading.value = true;
  try {
    history.value = await invoke<SyncHistoryEntry[]>("list_sync_history", { limit: 200 });
  } catch (e) {
    addLog(`加载同步历史失败: ${e}`);
  } finally {
    historyLoading.value = false;
  }
}

function historyStatusLabel(status: string): string {
  return status === "success"
    ? "成功"
    : status === "partial"
      ? "部分失败"
      : status === "cancelled"
        ? "已暂停"
        : status === "failed"
          ? "失败"
          : status;
}

function historyStatusClass(status: string): string {
  return status === "success"
    ? "ok"
    : status === "partial"
      ? "warn"
      : status === "cancelled"
        ? "muted"
        : "danger";
}

function historyActionLabel(action: string): string {
  switch (action) {
    case "upload":
      return "上传";
    case "download":
      return "下载";
    case "delete_remote":
      return "删除远端";
    case "delete_local":
      return "删除本地";
    case "mkdir_remote":
      return "创建远端目录";
    case "mkdir_local":
      return "创建本地目录";
    case "conflict_keep_local":
      return "冲突→本地";
    case "conflict_keep_remote":
      return "冲突→远端";
    case "conflict_skip":
      return "冲突跳过";
    default:
      return action;
  }
}

function historyFileBadgeClass(status: string): string {
  return status === "failed" ? "danger" : status === "skipped" ? "muted" : "ok";
}

function toggleHistoryExpand(id: string) {
  historyExpanded.value = { ...historyExpanded.value, [id]: !historyExpanded.value[id] };
}

function formatDuration(start: number, end: number): string {
  const d = Math.max(0, end - start);
  if (d < 60) return `${d} 秒`;
  const m = Math.floor(d / 60);
  if (m < 60) return `${m} 分 ${d % 60} 秒`;
  return `${Math.floor(m / 60)} 小时 ${m % 60} 分`;
}

async function clearHistory() {
  if (!clearHistoryArmed.value) {
    clearHistoryArmed.value = true;
    if (clearHistoryTimer) clearTimeout(clearHistoryTimer);
    clearHistoryTimer = window.setTimeout(() => {
      clearHistoryArmed.value = false;
    }, 3000);
    return;
  }
  if (clearHistoryTimer) clearTimeout(clearHistoryTimer);
  clearHistoryArmed.value = false;
  try {
    await invoke("clear_sync_history");
    history.value = [];
    historyExpanded.value = {};
    addLog("已清空同步历史");
  } catch (e) {
    addLog(`清空同步历史失败: ${e}`);
  }
}

// ===== 版本与在线更新 =====
type UpdatePhase =
  | "idle"
  | "checking"
  | "latest"
  | "available"
  | "downloading"
  | "installing"
  | "ready"
  | "error";

const appVersion = ref("");
const showUpdateDialog = ref(false);
const updatePhase = ref<UpdatePhase>("idle");
const updateInfo = ref<{ version: string; body: string; date: string } | null>(null);
const updateError = ref("");
const updateErrorTitle = ref("检查更新失败");
const updateDownloaded = ref(0);
const updateTotal = ref(0);
const updateProgress = ref(0);
let pendingUpdate: Update | null = null;

const updateBusy = computed(
  () => updatePhase.value === "downloading" || updatePhase.value === "installing"
);

function formatUpdateDate(s: string): string {
  const d = new Date(s);
  if (Number.isNaN(d.getTime())) return s;
  return d.toLocaleString();
}

function friendlyUpdateError(msg: string): string {
  if (/valid release JSON|404|not found/i.test(msg)) {
    return "未找到可用的更新清单，可能尚未发布新版本，或当前网络无法访问 GitHub。";
  }
  if (/error sending request|timeout|timed out|dns|connect|network/i.test(msg)) {
    return "网络连接失败，请检查网络后重试。";
  }
  if (/signature|verify/i.test(msg)) {
    return `更新包校验失败：${msg}`;
  }
  return msg;
}

async function loadAppVersion() {
  try {
    appVersion.value = await getVersion();
  } catch {
    appVersion.value = "0.2.0";
  }
}

async function checkUpdate() {
  if (updatePhase.value === "checking" || updateBusy.value) return;
  updatePhase.value = "checking";
  updateError.value = "";
  updateInfo.value = null;
  updateProgress.value = 0;
  updateDownloaded.value = 0;
  updateTotal.value = 0;
  if (pendingUpdate) {
    pendingUpdate.close().catch(() => {});
    pendingUpdate = null;
  }
  try {
    const update = await checkForUpdate({ timeout: 15000 });
    if (!update) {
      updatePhase.value = "latest";
      return;
    }
    pendingUpdate = update;
    updateInfo.value = {
      version: update.version,
      body: update.body || "",
      date: update.date || "",
    };
    updatePhase.value = "available";
  } catch (e) {
    updateErrorTitle.value = "检查更新失败";
    updatePhase.value = "error";
    updateError.value = friendlyUpdateError(String(e));
  }
}

async function openUpdateDialog() {
  showUpdateDialog.value = true;
  if (
    updatePhase.value === "idle" ||
    updatePhase.value === "error" ||
    updatePhase.value === "latest"
  ) {
    await checkUpdate();
  }
}

function closeUpdateDialog() {
  if (updateBusy.value) return; // 下载/安装中不允许关闭
  showUpdateDialog.value = false;
}

async function installUpdate() {
  if (!pendingUpdate || updateBusy.value) return;
  updateError.value = "";
  updateDownloaded.value = 0;
  updateTotal.value = 0;
  updateProgress.value = 0;
  updatePhase.value = "downloading";
  try {
    await pendingUpdate.downloadAndInstall((event) => {
      if (event.event === "Started") {
        updateTotal.value = event.data.contentLength || 0;
      } else if (event.event === "Progress") {
        updateDownloaded.value += event.data.chunkLength;
        if (updateTotal.value > 0) {
          updateProgress.value = Math.min(
            100,
            (updateDownloaded.value / updateTotal.value) * 100
          );
        }
      } else if (event.event === "Finished") {
        updateProgress.value = 100;
        updatePhase.value = "installing";
      }
    });
    updatePhase.value = "ready";
    addLog(`更新 v${updateInfo.value?.version || ""} 已安装，等待重启应用`);
  } catch (e) {
    updateErrorTitle.value = "更新失败";
    updatePhase.value = "error";
    updateError.value = friendlyUpdateError(String(e));
  }
}

async function restartApp() {
  try {
    await relaunch();
  } catch (e) {
    addLog(`重启应用失败: ${e}`);
  }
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
  deleteArmed.value = false;
  applyTask(t);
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
    clearTaskProgress(id);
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
function setManualSyncing(id: string, on: boolean) {
  const next = { ...manualSyncing.value };
  if (on) next[id] = true;
  else delete next[id];
  manualSyncing.value = next;
}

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
  if (isSyncing(saved.id)) return;
  // 若任务处于暂停状态，点击「开始同步」即重新启动任务（解除暂停并重置取消令牌）
  if (taskStatuses.value[saved.id]?.paused) {
    try {
      await invoke("resume_task", { taskId: saved.id });
    } catch (e) {
      addLog(`恢复任务失败: ${e}`);
    }
  }
  setManualSyncing(saved.id, true);
  clearTaskProgress(saved.id);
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
    setManualSyncing(saved.id, false);
    clearTaskProgress(saved.id);
  }
}

// 保存配置并立即切到监控页执行
async function saveAndSync() {
  if (!localPath.value) {
    addLog("请先选择要同步的本地目录");
    return;
  }
  page.value = "monitor";
  await startSync();
}

// ===== 暂停 / 恢复同步 =====
async function pauseTaskById(id: string) {
  if (!id) return;
  try {
    await invoke("pause_task", { taskId: id });
    const t = tasks.value.find((x) => x.id === id);
    addLog(`已暂停同步${t ? `: ${t.name}` : ""}`);
  } catch (e) {
    addLog(`暂停失败: ${e}`);
  }
}

async function pauseSync() {
  await pauseTaskById(activeTaskId.value);
}

// ===== 生命周期 =====
onMounted(async () => {
  loadAppVersion();
  checkUpdate(); // 启动时静默检查一次，有更新会在侧边栏提示
  await checkLogin();
  await loadTasks();
  if (loggedIn.value) await loadHistory();

  // 监听同步进度事件（按任务分别记录，支持同时查看多个任务的进度）
  const unlistenProgress = await listen<{
    task_id: string;
    current_path: string;
    done: number;
    total: number;
    action: string;
    transferred: number;
    file_size: number;
  }>("sync-progress", (event) => {
    const p = event.payload;
    taskProgress.value = {
      ...taskProgress.value,
      [p.task_id]: {
        currentPath: p.current_path,
        done: p.done,
        total: p.total,
        action: p.action,
        transferred: p.transferred,
        fileSize: p.file_size,
      },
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
    clearTaskProgress(p.task_id);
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
    if (!p.syncing) clearTaskProgress(p.task_id);
  });

  // 同步历史更新事件：实时插入最新记录
  const unlistenHistory = await listen<SyncHistoryEntry>("sync-history-updated", (event) => {
    const entry = event.payload;
    history.value = [entry, ...history.value.filter((e) => e.id !== entry.id)].slice(0, 200);
  });

  // 切换到同步历史页时刷新一次
  const stopPageWatch = watch(page, (p) => {
    if (p === "history") loadHistory();
  });

  onUnmounted(() => {
    unlistenProgress();
    unlistenFinished();
    unlistenStatus();
    unlistenHistory();
    stopPageWatch();
    stopPolling();
    if (deleteTimer) clearTimeout(deleteTimer);
    if (clearHistoryTimer) clearTimeout(clearHistoryTimer);
  });
});
</script>

<template>
  <div class="app">
    <!-- 侧边栏 -->
    <aside class="sidebar">
      <div class="brand">
        <div class="brand-logo">qf</div>
        <div class="brand-text">
          <div class="brand-name">qfsync</div>
          <div class="brand-sub">115 网盘同步工具</div>
        </div>
      </div>

      <nav class="nav">
        <template v-if="loggedIn">
          <button
            class="nav-item"
            :class="{ active: page === 'config' }"
            @click="page = 'config'"
          >
            <span class="nav-icon">⚙</span>
            <span>任务配置</span>
          </button>
          <button
            class="nav-item"
            :class="{ active: page === 'monitor' }"
            @click="page = 'monitor'"
          >
            <span class="nav-icon">▶</span>
            <span>执行监控</span>
            <span v-if="anySyncing" class="nav-dot" title="有任务正在同步"></span>
          </button>
          <button
            class="nav-item"
            :class="{ active: page === 'history' }"
            @click="page = 'history'"
          >
            <span class="nav-icon">🕘</span>
            <span>同步历史</span>
          </button>
        </template>
        <template v-else>
          <button class="nav-item active">
            <span class="nav-icon">🔑</span>
            <span>扫码登录</span>
          </button>
        </template>
      </nav>

      <div class="sidebar-footer">
        <div class="sidebar-update">
          <div class="update-line">
            <span class="version-tag" title="当前版本">v{{ appVersion || "—" }}</span>
            <button
              class="link-btn"
              :disabled="updatePhase === 'checking'"
              @click="openUpdateDialog"
            >
              {{ updatePhase === "checking" ? "检查中…" : "检查更新" }}
            </button>
          </div>
          <button
            v-if="updatePhase === 'available' && updateInfo"
            class="update-avail"
            @click="openUpdateDialog"
          >
            <span class="update-avail-dot"></span>
            发现新版本 v{{ updateInfo.version }}
          </button>
          <button v-else-if="updatePhase === 'ready'" class="update-avail" @click="openUpdateDialog">
            <span class="update-avail-dot"></span>
            更新已就绪，重启生效
          </button>
        </div>
        <template v-if="loggedIn">
          <div class="account">
            <span class="avatar">115</span>
            <div class="account-info">
              <div class="account-name" :title="userId">{{ userId }}</div>
              <div class="account-sub">已登录</div>
            </div>
          </div>
          <button class="btn ghost sm" @click="logout">退出登录</button>
        </template>
        <template v-else>
          <div class="account">
            <span class="avatar muted">?</span>
            <div class="account-info">
              <div class="account-name">未登录</div>
              <div class="account-sub off">请先扫码登录</div>
            </div>
          </div>
        </template>
      </div>
    </aside>

    <!-- 主内容区 -->
    <main class="main">
      <!-- 未登录：登录页 -->
      <div v-if="!loggedIn" class="login-wrap">
        <section class="card login-card">
          <div class="login-badge">115</div>
          <h2>登录 115 网盘</h2>
          <p class="hint">使用 115 App 扫码登录，登录后即可配置同步任务并开始同步。</p>
          <button class="btn primary lg" @click="startQrLogin">生成登录二维码</button>

          <div v-if="qrImage" class="qr-box">
            <img :src="qrImage" alt="登录二维码" />
            <div class="qr-tip">
              <template v-if="qrStatus === ''">请用 115 App 扫码</template>
              <template v-else-if="qrStatus === 'scanned'">已扫码，请在手机上确认</template>
              <template v-else-if="qrStatus === 'expired'">
                <span class="warn-text">二维码已过期</span>
              </template>
            </div>
            <button v-if="qrStatus === 'expired'" class="btn ghost" @click="startQrLogin">
              重新生成
            </button>
          </div>
        </section>
      </div>

      <!-- 已登录：分页内容 -->
      <template v-else>
        <header class="page-header">
          <div>
            <h1>{{ pageTitle }}</h1>
            <p class="page-desc">{{ pageDesc }}</p>
          </div>
          <span v-if="page === 'config'" class="badge" :class="statusClass">{{ statusText }}</span>
        </header>

        <!-- ========== 页面一：任务配置 ========== -->
        <div v-if="page === 'config'" class="page-scroll">
          <!-- 任务列表 -->
          <section class="card">
            <div class="card-head">
              <h2>同步任务</h2>
              <button class="btn primary sm" @click="newTask">＋ 新建任务</button>
            </div>
            <div v-if="tasks.length || !activeTaskId" class="task-grid">
              <button
                v-for="t in tasks"
                :key="t.id"
                class="task-card"
                :class="{ active: t.id === activeTaskId }"
                @click="selectTask(t.id)"
              >
                <div class="task-card-top">
                  <span class="task-card-name">{{ t.name }}</span>
                  <span class="badge" :class="statusClassOf(t.id)">{{ statusTextOf(t.id) }}</span>
                </div>
                <div class="task-card-path" :title="t.local_path">{{ t.local_path }}</div>
                <div class="task-card-path" :title="t.remote_path">
                  ↔ {{ t.remote_path || "网盘根目录" }}
                </div>
                <div class="task-card-tags">
                  <span class="tag">{{ directionLabelOf(t.direction) }}</span>
                  <span v-if="t.auto_sync" class="tag">自动同步</span>
                </div>
              </button>

              <!-- 新建未保存的草稿卡片 -->
              <div v-if="!activeTaskId" class="task-card active draft">
                <div class="task-card-top">
                  <span class="task-card-name">{{ taskName || "新建任务" }}</span>
                  <span class="badge muted">未保存</span>
                </div>
                <div class="task-card-path">{{ localPath || "尚未选择本地目录" }}</div>
                <div class="task-card-path">↔ {{ remotePath || "网盘根目录" }}</div>
                <div class="task-card-tags">
                  <span class="tag">{{ directionLabelOf(direction) }}</span>
                  <span v-if="autoSync && direction !== 'remote_to_local'" class="tag">自动同步</span>
                </div>
              </div>
            </div>
            <div v-else class="empty">还没有同步任务，点击右上角「新建任务」开始配置</div>
          </section>

          <!-- 任务编辑表单 -->
          <section class="card">
            <div class="card-head">
              <h2>{{ activeTaskId ? "编辑任务" : "新建任务" }}</h2>
              <button
                v-if="activeTaskId"
                class="btn sm"
                :class="{ danger: deleteArmed }"
                @click="deleteCurrentTask"
              >
                {{ deleteArmed ? "确认删除？" : "删除任务" }}
              </button>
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
                <button class="btn" @click="openDirBrowser">浏览…</button>
              </div>
              <div class="hint">相对网盘根目录的路径，可点击「浏览」从网盘中选择</div>
            </div>

            <div class="field">
              <label>同步方向</label>
              <div class="direction-grid">
                <label
                  class="direction-option"
                  :class="{ active: direction === 'local_to_remote' }"
                >
                  <input type="radio" value="local_to_remote" v-model="direction" />
                  <span class="direction-text">
                    <span class="direction-title">本地 → 网盘</span>
                    <span class="direction-sub">单向备份</span>
                  </span>
                </label>
                <label
                  class="direction-option"
                  :class="{ active: direction === 'remote_to_local' }"
                >
                  <input type="radio" value="remote_to_local" v-model="direction" />
                  <span class="direction-text">
                    <span class="direction-title">网盘 → 本地</span>
                    <span class="direction-sub">单向恢复</span>
                  </span>
                </label>
                <label
                  class="direction-option"
                  :class="{ active: direction === 'bidirectional' }"
                >
                  <input type="radio" value="bidirectional" v-model="direction" />
                  <span class="direction-text">
                    <span class="direction-title">双向同步</span>
                    <span class="direction-sub">两端变更互相传播</span>
                  </span>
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
                    <button class="exclude-tag-remove" title="移除" @click="removeExclude(ex)">
                      ×
                    </button>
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

            <div class="form-actions">
              <button class="btn" :disabled="syncing || !localPath" @click="saveCurrentTask()">
                保存任务
              </button>
              <button class="btn primary" :disabled="syncing || !localPath" @click="saveAndSync">
                {{ syncing ? "同步中…" : "保存并开始同步" }}
              </button>
            </div>
          </section>
        </div>

        <!-- ========== 页面二：执行监控 ========== -->
        <div v-else-if="page === 'monitor'" class="page-scroll">
          <!-- 任务切换卡片（tab） -->
          <section class="card">
            <div class="card-head">
              <h2>同步任务</h2>
              <span class="hint">点击卡片切换任务</span>
            </div>
            <div v-if="tasks.length === 0" class="empty">
              暂无任务，请先到「任务配置」创建同步任务
            </div>
            <div v-else class="task-grid">
              <button
                v-for="t in tasks"
                :key="t.id"
                class="task-card"
                :class="{ active: t.id === activeTaskId }"
                @click="selectTask(t.id)"
              >
                <div class="task-card-top">
                  <span class="task-card-name">{{ t.name }}</span>
                  <span class="badge" :class="statusClassOf(t.id)">{{ statusTextOf(t.id) }}</span>
                </div>
                <div class="task-card-path" :title="t.local_path">{{ t.local_path }}</div>
                <div class="task-card-path" :title="t.remote_path">
                  ↔ {{ t.remote_path || "网盘根目录" }}
                </div>
                <div class="task-card-tags">
                  <span class="tag">{{ directionLabelOf(t.direction) }}</span>
                  <span v-if="t.auto_sync" class="tag">自动同步</span>
                </div>
                <div v-if="taskProgress[t.id]" class="card-progress">
                  <div class="progress-bar thin">
                    <div
                      class="progress-fill"
                      :style="{
                        width:
                          taskProgress[t.id].total > 0
                            ? (taskProgress[t.id].done / taskProgress[t.id].total) * 100 + '%'
                            : '0%',
                      }"
                    ></div>
                  </div>
                  <div class="card-progress-text">
                    {{ taskProgress[t.id].action }} {{ taskProgress[t.id].done }}/{{
                      taskProgress[t.id].total
                    }}
                    <template v-if="taskProgress[t.id].fileSize > 0">
                      · {{ formatSize(taskProgress[t.id].transferred) }}/{{
                        formatSize(taskProgress[t.id].fileSize)
                      }}
                    </template>
                  </div>
                </div>
                <div v-else-if="isSyncing(t.id)" class="card-progress-text">正在准备同步…</div>
              </button>
            </div>
          </section>

          <!-- 当前任务执行面板 -->
          <section class="card exec-card">
            <div class="exec-head">
              <div class="exec-title">
                <div class="exec-kicker">
                  <span class="exec-kicker-label">当前任务</span>
                  <span v-if="tasks.length > 1" class="exec-kicker-hint">
                    点击上方卡片可切换任务
                  </span>
                </div>
                <h2>{{ currentTask?.name || taskName || "新建任务" }}</h2>
                <div class="exec-paths">
                  <span class="path-chip" :title="localPath">{{ localPath || "未选择本地目录" }}</span>
                  <span class="arrow">↔</span>
                  <span class="path-chip" :title="remotePath">{{ remotePath || "网盘根目录" }}</span>
                </div>
              </div>
              <div class="exec-actions">
                <button
                  class="btn primary"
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
            </div>

            <div class="exec-status-line">
              <span class="badge" :class="statusClass">{{ statusText }}</span>
              <span class="tag">{{ directionLabelOf(direction) }}</span>
              <span v-if="autoSync && direction !== 'remote_to_local'" class="tag">
                自动同步 · 防抖 {{ debounceSeconds }}s
              </span>
              <span v-if="currentTask?.last_sync_at" class="hint">
                上次同步：{{ formatTime(currentTask.last_sync_at) }} · {{ currentTask.last_result }}
              </span>
              <span v-else-if="currentTask?.last_result" class="hint">
                {{ currentTask.last_result }}
              </span>
            </div>

            <div v-if="paused && !syncing" class="paused-hint">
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
                  <span>
                    {{ formatSize(progress.transferred) }} / {{ formatSize(progress.fileSize) }}
                  </span>
                </div>
              </div>
              <!-- 总体进度 -->
              <div class="progress-bar">
                <div
                  class="progress-fill"
                  :style="{
                    width: progress.total > 0 ? (progress.done / progress.total) * 100 + '%' : '0%',
                  }"
                ></div>
              </div>
              <div class="progress-text">
                <span>{{ progress.action }}: {{ progress.currentPath }}</span>
                <span>{{ progress.done }}/{{ progress.total }} 个文件</span>
              </div>
            </div>
            <div v-else-if="syncing" class="progress-idle">正在准备同步…</div>
          </section>

          <!-- 日志区 -->
          <section class="card">
            <div class="card-head">
              <h2>运行日志</h2>
              <button v-if="logs.length" class="btn ghost sm" @click="clearLogs">清空</button>
            </div>
            <div ref="logsEl" class="logs">
              <div v-for="(line, i) in logs" :key="i" class="log-line">{{ line }}</div>
              <div v-if="logs.length === 0" class="hint">暂无日志</div>
            </div>
          </section>
        </div>

        <!-- ========== 页面三：同步历史 ========== -->
        <div v-else class="page-scroll">
          <section class="card">
            <div class="card-head history-head">
              <div>
                <h2>同步记录</h2>
                <span class="hint">共 {{ history.length }} 条 · 保留最近 200 次同步</span>
              </div>
              <div class="history-tools">
                <select v-model="historyTaskFilter" class="history-select" title="按任务筛选">
                  <option value="">全部任务</option>
                  <option v-for="o in historyTaskOptions" :key="o.id" :value="o.id">
                    {{ o.name }}
                  </option>
                </select>
                <select v-model="historyStatusFilter" class="history-select" title="按状态筛选">
                  <option value="">全部状态</option>
                  <option value="success">成功</option>
                  <option value="partial">部分失败</option>
                  <option value="failed">失败</option>
                  <option value="cancelled">已暂停</option>
                </select>
                <button
                  class="btn ghost sm"
                  :disabled="historyLoading"
                  @click="loadHistory"
                >
                  {{ historyLoading ? "刷新中…" : "刷新" }}
                </button>
                <button
                  class="btn sm"
                  :class="{ danger: clearHistoryArmed }"
                  :disabled="history.length === 0"
                  @click="clearHistory"
                >
                  {{ clearHistoryArmed ? "确认清空？" : "清空记录" }}
                </button>
              </div>
            </div>

            <div v-if="historyLoading && history.length === 0" class="empty">正在加载同步历史…</div>
            <div v-else-if="history.length === 0" class="empty">
              暂无同步历史，执行一次同步后会自动记录在这里
            </div>
            <div v-else-if="filteredHistory.length === 0" class="empty">
              没有符合筛选条件的记录
            </div>
            <div v-else class="history-list">
              <article v-for="e in filteredHistory" :key="e.id" class="history-item">
                <div class="history-row" @click="toggleHistoryExpand(e.id)">
                  <div class="history-main">
                    <div class="history-line1">
                      <span class="badge" :class="historyStatusClass(e.status)">
                        {{ historyStatusLabel(e.status) }}
                      </span>
                      <span class="history-task">{{ e.task_name || "未命名任务" }}</span>
                      <span class="tag">{{ directionLabelOf(e.direction) }}</span>
                      <span class="tag">{{ e.trigger === "auto" ? "自动同步" : "手动同步" }}</span>
                      <span class="history-time">{{ formatTime(e.started_at) }}</span>
                      <span class="history-duration">
                        耗时 {{ formatDuration(e.started_at, e.finished_at) }}
                      </span>
                    </div>
                    <div class="history-paths">
                      <span class="path-chip" :title="e.local_path">{{ e.local_path }}</span>
                      <span class="arrow">↔</span>
                      <span class="path-chip" :title="e.remote_path">
                        {{ e.remote_path || "网盘根目录" }}
                      </span>
                    </div>
                    <div class="history-summary">
                      <span v-if="e.uploaded">上传 {{ e.uploaded }}</span>
                      <span v-if="e.downloaded">下载 {{ e.downloaded }}</span>
                      <span v-if="e.deleted">删除 {{ e.deleted }}</span>
                      <span v-if="e.skipped">跳过 {{ e.skipped }}</span>
                      <span v-if="e.conflicts">冲突 {{ e.conflicts }}</span>
                      <span v-if="e.failed" class="danger-text">失败 {{ e.failed }}</span>
                      <span
                        v-if="
                          !e.uploaded &&
                          !e.downloaded &&
                          !e.deleted &&
                          !e.skipped &&
                          !e.conflicts &&
                          !e.failed
                        "
                        class="hint"
                      >
                        {{ e.summary || "无变更" }}
                      </span>
                    </div>
                    <div v-if="e.error && e.status !== 'cancelled'" class="history-error">{{ e.error }}</div>
                  </div>
                  <div class="history-side">
                    <span class="history-files-count">{{ e.files.length }} 个变更</span>
                    <button class="btn ghost sm" type="button" @click.stop="toggleHistoryExpand(e.id)">
                      {{ historyExpanded[e.id] ? "收起" : "明细" }}
                    </button>
                  </div>
                </div>

                <div v-if="historyExpanded[e.id]" class="history-files">
                  <div v-if="e.files.length === 0" class="hint">本次同步没有文件级变更明细</div>
                  <div v-for="(f, i) in e.files" :key="i" class="history-file">
                    <span class="badge" :class="historyFileBadgeClass(f.status)">
                      {{ historyActionLabel(f.action) }}
                    </span>
                    <span class="history-file-path" :title="f.path">
                      {{ f.path }}<template v-if="f.is_dir">/</template>
                    </span>
                    <span v-if="f.size > 0" class="history-file-size">{{ formatSize(f.size) }}</span>
                    <span v-if="f.error" class="history-file-error" :title="f.error">{{ f.error }}</span>
                  </div>
                </div>
              </article>
            </div>
          </section>
        </div>
      </template>
    </main>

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
                  <button class="rename-btn" title="重命名" @click="startRename(entry.name)">
                    重命名
                  </button>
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

    <!-- 软件更新弹窗 -->
    <div v-if="showUpdateDialog" class="modal-mask" @click.self="closeUpdateDialog">
      <div class="modal update-modal">
        <div class="modal-header">
          <h3>软件更新</h3>
          <button class="modal-close" :disabled="updateBusy" @click="closeUpdateDialog">×</button>
        </div>

        <div class="update-body">
          <div class="update-versions">
            <div class="update-ver-item">
              <span class="update-ver-label">当前版本</span>
              <span class="update-ver-num">v{{ appVersion || "—" }}</span>
            </div>
            <template v-if="updateInfo && updatePhase !== 'checking'">
              <span class="update-ver-arrow">→</span>
              <div class="update-ver-item">
                <span class="update-ver-label">最新版本</span>
                <span class="update-ver-num primary">v{{ updateInfo.version }}</span>
              </div>
            </template>
          </div>

          <div v-if="updatePhase === 'checking'" class="update-status">
            <span class="spinner"></span>
            正在检查更新…
          </div>

          <div v-else-if="updatePhase === 'latest'" class="update-status ok">
            ✓ 当前已是最新版本
          </div>

          <template v-else-if="updatePhase === 'available'">
            <div class="update-status ok">发现新版本 v{{ updateInfo?.version }}</div>
            <div v-if="updateInfo?.date" class="update-date">
              发布时间：{{ formatUpdateDate(updateInfo.date) }}
            </div>
            <div v-if="updateInfo?.body" class="update-notes">
              <div class="update-notes-title">更新说明</div>
              <pre class="update-notes-body">{{ updateInfo.body }}</pre>
            </div>
            <div v-if="anySyncing" class="update-warn">
              有任务正在同步，建议等待同步完成后再安装更新。
            </div>
          </template>

          <template v-else-if="updatePhase === 'downloading' || updatePhase === 'installing'">
            <div class="update-status">
              <span v-if="updatePhase === 'downloading'" class="spinner"></span>
              {{
                updatePhase === "installing"
                  ? "正在安装更新…"
                  : updateTotal > 0
                    ? `正在下载更新… ${updateProgress.toFixed(0)}%`
                    : "正在下载更新…"
              }}
            </div>
            <div class="progress-bar update-progress-bar">
              <div class="progress-fill" :style="{ width: updateProgress + '%' }"></div>
            </div>
            <div class="update-bytes">
              {{ formatSize(updateDownloaded)
              }}<template v-if="updateTotal > 0"> / {{ formatSize(updateTotal) }}</template>
            </div>
          </template>

          <template v-else-if="updatePhase === 'ready'">
            <div class="update-status ok">✓ 更新已安装，重启应用后生效</div>
            <div class="update-warn">重启前请确认没有正在进行的同步任务。</div>
          </template>

          <div v-else-if="updatePhase === 'error'" class="update-error">
            <div class="update-error-title">{{ updateErrorTitle }}</div>
            <div class="update-error-detail">{{ updateError }}</div>
          </div>
        </div>

        <div class="modal-footer">
          <span class="cur-path"></span>
          <div class="footer-btns">
            <template v-if="updatePhase === 'available'">
              <button class="btn" @click="closeUpdateDialog">稍后</button>
              <button class="btn primary" @click="installUpdate">立即更新</button>
            </template>
            <template v-else-if="updatePhase === 'ready'">
              <button class="btn" @click="closeUpdateDialog">稍后重启</button>
              <button class="btn primary" @click="restartApp">重启应用</button>
            </template>
            <template v-else-if="updatePhase === 'error' || updatePhase === 'latest'">
              <button class="btn" @click="closeUpdateDialog">关闭</button>
              <button class="btn primary" @click="checkUpdate">重新检查</button>
            </template>
            <template v-else-if="updatePhase === 'checking'">
              <button class="btn" @click="closeUpdateDialog">关闭</button>
            </template>
            <template v-else>
              <button class="btn" disabled>更新中…</button>
            </template>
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
  font-synthesis: none;
  text-rendering: optimizeLegibility;
  -webkit-font-smoothing: antialiased;

  --bg: #f4f5f7;
  --surface: #ffffff;
  --surface-2: #f7f8fa;
  --border: #e3e5ea;
  --border-strong: #cfd3da;
  --text: #1a1a1a;
  --text-2: #555b66;
  --text-3: #8a8f98;
  --primary: #2563eb;
  --primary-hover: #1d4ed8;
  --primary-soft: #eef3ff;
  --primary-text: #1d4ed8;
  --danger: #d32f2f;
  --danger-bg: #fdecec;
  --danger-text: #c62828;
  --ok-bg: #e6f7e6;
  --ok-text: #2e7d32;
  --warn-bg: #fff3e0;
  --warn-text: #e65100;
  --muted-bg: #eef0f3;
  --muted-text: #888;
  --input-bg: #ffffff;
  --log-bg: #fafafa;
  --shadow: 0 1px 3px rgba(0, 0, 0, 0.06);
  --shadow-lg: 0 8px 30px rgba(0, 0, 0, 0.2);
  --mask: rgba(0, 0, 0, 0.4);
}

@media (prefers-color-scheme: dark) {
  :root {
    --bg: #1b1c1f;
    --surface: #25262a;
    --surface-2: #2e3035;
    --border: #36383d;
    --border-strong: #4a4d54;
    --text: #e8e8e8;
    --text-2: #b5b8bf;
    --text-3: #858a93;
    --primary: #3b82f6;
    --primary-hover: #2563eb;
    --primary-soft: #2a3550;
    --primary-text: #8ab4ff;
    --danger: #b71c1c;
    --danger-bg: #3a1e1e;
    --danger-text: #ff8a80;
    --ok-bg: #1e3a1e;
    --ok-text: #7ccf7c;
    --warn-bg: #3a2a10;
    --warn-text: #e8a04c;
    --muted-bg: #3a3b40;
    --muted-text: #999;
    --input-bg: #33353a;
    --log-bg: #1a1b1e;
    --shadow: 0 1px 3px rgba(0, 0, 0, 0.3);
    --shadow-lg: 0 8px 30px rgba(0, 0, 0, 0.5);
    --mask: rgba(0, 0, 0, 0.55);
  }
}

* {
  box-sizing: border-box;
}

html,
body,
#app {
  height: 100%;
}

body {
  margin: 0;
  background: var(--bg);
  color: var(--text);
}

button,
input,
select {
  font-family: inherit;
}

/* ===== 整体布局：侧边栏 + 主内容 ===== */
.app {
  display: flex;
  height: 100vh;
  overflow: hidden;
  background: var(--bg);
  color: var(--text);
}

.sidebar {
  width: 196px;
  flex-shrink: 0;
  display: flex;
  flex-direction: column;
  padding: 18px 12px 14px;
  background: var(--surface);
  border-right: 1px solid var(--border);
}

.brand {
  display: flex;
  align-items: center;
  gap: 10px;
  padding: 2px 6px 20px;
}

.brand-logo {
  width: 32px;
  height: 32px;
  border-radius: 9px;
  background: linear-gradient(135deg, #2563eb, #3b82f6);
  color: #fff;
  display: flex;
  align-items: center;
  justify-content: center;
  font-size: 13px;
  font-weight: 700;
  letter-spacing: 0.5px;
  flex-shrink: 0;
}

.brand-name {
  font-size: 16px;
  font-weight: 650;
  line-height: 1.2;
}

.brand-sub {
  font-size: 11px;
  color: var(--text-3);
  white-space: nowrap;
}

.nav {
  display: flex;
  flex-direction: column;
  gap: 4px;
  flex: 1;
  min-height: 0;
}

.nav-item {
  display: flex;
  align-items: center;
  gap: 10px;
  width: 100%;
  padding: 10px 12px;
  border: none;
  border-radius: 9px;
  background: transparent;
  color: var(--text-2);
  font-size: 14px;
  text-align: left;
  cursor: pointer;
  transition: background 0.15s, color 0.15s;
}

.nav-item:hover {
  background: var(--surface-2);
  color: var(--text);
}

.nav-item.active {
  background: var(--primary-soft);
  color: var(--primary-text);
  font-weight: 600;
}

.nav-icon {
  width: 18px;
  text-align: center;
  font-size: 14px;
  flex-shrink: 0;
}

.nav-dot {
  margin-left: auto;
  width: 8px;
  height: 8px;
  border-radius: 50%;
  background: var(--primary);
  animation: pulse 1.2s ease-in-out infinite;
}

@keyframes pulse {
  0%,
  100% {
    opacity: 1;
    transform: scale(1);
  }
  50% {
    opacity: 0.35;
    transform: scale(0.8);
  }
}

.sidebar-footer {
  border-top: 1px solid var(--border);
  padding-top: 12px;
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.sidebar-update {
  display: flex;
  flex-direction: column;
  gap: 6px;
  padding: 0 4px 2px;
}

.update-line {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
}

.version-tag {
  font-size: 12px;
  color: var(--text-3);
  font-variant-numeric: tabular-nums;
}

.link-btn {
  border: none;
  background: transparent;
  padding: 2px 4px;
  border-radius: 5px;
  color: var(--primary-text);
  font-size: 12px;
  cursor: pointer;
}

.link-btn:hover:not(:disabled) {
  background: var(--primary-soft);
}

.link-btn:disabled {
  color: var(--text-3);
  cursor: default;
}

.update-avail {
  display: flex;
  align-items: center;
  gap: 6px;
  width: 100%;
  border: 1px solid var(--primary);
  background: var(--primary-soft);
  color: var(--primary-text);
  font-size: 12px;
  padding: 5px 8px;
  border-radius: 7px;
  cursor: pointer;
  text-align: left;
}

.update-avail-dot {
  width: 6px;
  height: 6px;
  border-radius: 50%;
  background: var(--primary);
  flex-shrink: 0;
}

.account {
  display: flex;
  align-items: center;
  gap: 9px;
  padding: 0 4px;
  min-width: 0;
}

.avatar {
  width: 30px;
  height: 30px;
  border-radius: 50%;
  background: var(--primary-soft);
  color: var(--primary-text);
  display: flex;
  align-items: center;
  justify-content: center;
  font-size: 11px;
  font-weight: 700;
  flex-shrink: 0;
}

.avatar.muted {
  background: var(--muted-bg);
  color: var(--muted-text);
}

.account-info {
  min-width: 0;
}

.account-name {
  font-size: 13px;
  font-weight: 600;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.account-sub {
  font-size: 11px;
  color: var(--ok-text);
}

.account-sub.off {
  color: var(--text-3);
}

/* ===== 主内容区 ===== */
.main {
  flex: 1;
  min-width: 0;
  display: flex;
  flex-direction: column;
  overflow: hidden;
}

.page-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 16px;
  padding: 18px 24px 12px;
  flex-shrink: 0;
}

.page-header h1 {
  margin: 0;
  font-size: 20px;
  font-weight: 650;
  line-height: 1.3;
}

.page-desc {
  margin: 2px 0 0;
  font-size: 12px;
  color: var(--text-3);
}

.page-scroll {
  flex: 1;
  overflow-y: auto;
  padding: 4px 24px 24px;
}

/* ===== 卡片 ===== */
.card {
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 12px;
  padding: 18px 20px;
  margin-bottom: 14px;
  box-shadow: var(--shadow);
}

.card-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  margin-bottom: 14px;
}

.card-head h2 {
  margin: 0;
  font-size: 15px;
  font-weight: 650;
}

.hint {
  color: var(--text-3);
  font-size: 12.5px;
}

.empty {
  padding: 20px;
  text-align: center;
  color: var(--text-3);
  font-size: 13px;
  border: 1px dashed var(--border);
  border-radius: 9px;
}

/* ===== 按钮 ===== */
.btn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  gap: 6px;
  padding: 7px 14px;
  border-radius: 8px;
  border: 1px solid var(--border-strong);
  background: var(--surface);
  color: var(--text);
  cursor: pointer;
  font-size: 13px;
  line-height: 1.5;
  white-space: nowrap;
  transition: background 0.15s, border-color 0.15s, color 0.15s, opacity 0.15s;
}

.btn:hover:not(:disabled) {
  border-color: var(--text-3);
}

.btn:disabled {
  opacity: 0.5;
  cursor: not-allowed;
}

.btn.primary {
  background: var(--primary);
  border-color: var(--primary);
  color: #fff;
}

.btn.primary:hover:not(:disabled) {
  background: var(--primary-hover);
  border-color: var(--primary-hover);
}

.btn.ghost {
  background: transparent;
  border-color: transparent;
  color: var(--primary-text);
}

.btn.ghost:hover:not(:disabled) {
  background: var(--primary-soft);
  border-color: transparent;
}

.btn.danger {
  background: var(--danger);
  border-color: var(--danger);
  color: #fff;
}

.btn.sm {
  padding: 4px 10px;
  font-size: 12px;
  border-radius: 6px;
}

.btn.lg {
  padding: 10px 22px;
  font-size: 14px;
  font-weight: 500;
}

/* ===== 徽标 / 标签 ===== */
.badge {
  font-size: 11px;
  line-height: 1.7;
  padding: 1px 9px;
  border-radius: 20px;
  white-space: nowrap;
  flex-shrink: 0;
}

.badge.ok {
  background: var(--ok-bg);
  color: var(--ok-text);
}

.badge.warn {
  background: var(--warn-bg);
  color: var(--warn-text);
}

.badge.muted {
  background: var(--muted-bg);
  color: var(--muted-text);
}

.badge.info {
  background: var(--primary-soft);
  color: var(--primary-text);
}

.badge.danger {
  background: var(--danger-bg);
  color: var(--danger-text);
}

.tag {
  font-size: 11px;
  line-height: 1.7;
  padding: 1px 8px;
  border-radius: 20px;
  background: rgba(127, 127, 127, 0.14);
  color: var(--text-2);
  white-space: nowrap;
}

/* ===== 登录页 ===== */
.login-wrap {
  flex: 1;
  display: flex;
  align-items: center;
  justify-content: center;
  padding: 24px;
  overflow: auto;
}

.login-card {
  width: 100%;
  max-width: 380px;
  margin: 0;
  padding: 32px 28px;
  text-align: center;
}

.login-badge {
  width: 44px;
  height: 44px;
  margin: 0 auto 12px;
  border-radius: 12px;
  background: linear-gradient(135deg, #2563eb, #3b82f6);
  color: #fff;
  display: flex;
  align-items: center;
  justify-content: center;
  font-weight: 700;
  font-size: 15px;
}

.login-card h2 {
  margin: 0 0 6px;
  font-size: 18px;
  font-weight: 650;
}

.login-card .hint {
  margin: 0 0 18px;
  text-wrap: balance;
}

.qr-box {
  margin-top: 18px;
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 10px;
}

.qr-box img {
  border: 1px solid var(--border);
  border-radius: 8px;
}

.qr-tip {
  font-size: 13px;
  color: var(--text-2);
}

.warn-text {
  color: var(--danger);
}

/* ===== 任务卡片列表 ===== */
.task-grid {
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(210px, 1fr));
  gap: 10px;
}

.task-card {
  display: flex;
  flex-direction: column;
  gap: 5px;
  min-width: 0;
  padding: 11px 13px;
  border: 1px solid var(--border);
  border-radius: 10px;
  background: var(--surface-2);
  color: var(--text);
  text-align: left;
  cursor: pointer;
  transition: border-color 0.15s, background 0.15s, box-shadow 0.15s;
}

.task-card:hover {
  border-color: var(--border-strong);
}

.task-card.active {
  border-color: var(--primary);
  background: var(--primary-soft);
  box-shadow: inset 0 0 0 1px var(--primary);
}

.task-card.draft {
  border-style: dashed;
  cursor: default;
}

.task-card-top {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
}

.task-card-name {
  font-size: 13.5px;
  font-weight: 600;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.task-card-path {
  font-size: 12px;
  color: var(--text-3);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.task-card.active .task-card-path {
  color: var(--text-2);
}

.task-card-tags {
  display: flex;
  flex-wrap: wrap;
  gap: 5px;
  margin-top: 3px;
}

/* ===== 表单 ===== */
.field {
  margin-bottom: 16px;
}

.field > label {
  display: block;
  font-size: 13px;
  font-weight: 500;
  color: var(--text-2);
  margin-bottom: 6px;
}

.dir-row {
  display: flex;
  gap: 8px;
}

.dir-row input {
  flex: 1;
  min-width: 0;
  padding: 7px 12px;
  border: 1px solid var(--border-strong);
  border-radius: 8px;
  background: var(--input-bg);
  color: var(--text);
  font-size: 13.5px;
}

.text-input {
  width: 100%;
  padding: 7px 12px;
  border: 1px solid var(--border-strong);
  border-radius: 8px;
  background: var(--input-bg);
  color: var(--text);
  font-size: 13.5px;
}

.text-input:focus,
.select-input:focus,
.num-input:focus {
  outline: none;
  border-color: var(--primary);
  box-shadow: 0 0 0 3px var(--primary-soft);
}

.select-input {
  width: 100%;
  padding: 7px 12px;
  border: 1px solid var(--border-strong);
  border-radius: 8px;
  background: var(--input-bg);
  color: var(--text);
  font-size: 13.5px;
}

.direction-grid {
  display: grid;
  grid-template-columns: repeat(3, 1fr);
  gap: 8px;
}

.direction-option {
  display: flex !important;
  align-items: flex-start;
  gap: 8px;
  padding: 9px 11px;
  border: 1px solid var(--border-strong);
  border-radius: 9px;
  background: var(--surface);
  cursor: pointer;
  margin-bottom: 0 !important;
  font-weight: 400 !important;
  color: var(--text) !important;
  transition: border-color 0.15s, background 0.15s;
}

.direction-option:hover {
  border-color: var(--text-3);
}

.direction-option.active {
  border-color: var(--primary);
  background: var(--primary-soft);
}

.direction-option input {
  margin: 3px 0 0;
  accent-color: var(--primary);
  flex-shrink: 0;
}

.direction-text {
  display: flex;
  flex-direction: column;
  min-width: 0;
}

.direction-title {
  font-size: 13px;
  font-weight: 600;
  line-height: 1.4;
  white-space: nowrap;
}

.direction-sub {
  font-size: 11px;
  color: var(--text-3);
  line-height: 1.4;
}

.checkbox-label {
  display: flex !important;
  align-items: center;
  gap: 8px;
  cursor: pointer;
  font-size: 13.5px !important;
  font-weight: 400 !important;
  color: var(--text) !important;
  margin-bottom: 0 !important;
}

.checkbox-label input {
  accent-color: var(--primary);
  width: 15px;
  height: 15px;
}

.debounce-row {
  display: flex;
  align-items: center;
  gap: 8px;
  margin: 8px 0 4px;
}

.num-input {
  width: 62px;
  padding: 4px 8px;
  border: 1px solid var(--border-strong);
  border-radius: 6px;
  background: var(--input-bg);
  color: var(--text);
  font-size: 13.5px;
  text-align: center;
}

.exclude-box {
  display: flex;
  align-items: flex-start;
  gap: 10px;
  flex-wrap: wrap;
  min-height: 42px;
  padding: 8px 10px;
  border: 1px solid var(--border-strong);
  border-radius: 8px;
  background: var(--surface-2);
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
  background: var(--primary-soft);
  color: var(--primary-text);
  font-size: 12.5px;
}

.exclude-tag-text {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  max-width: 240px;
}

.exclude-tag-remove {
  border: none;
  background: transparent;
  color: var(--primary-text);
  cursor: pointer;
  font-size: 15px;
  line-height: 1;
  padding: 0 4px;
  border-radius: 4px;
}

.exclude-tag-remove:hover {
  background: rgba(127, 127, 127, 0.2);
}

.exclude-empty {
  flex: 1;
  align-self: center;
  color: var(--text-3);
  font-size: 12.5px;
}

.form-actions {
  display: flex;
  justify-content: flex-end;
  gap: 8px;
  padding-top: 4px;
}

/* ===== 执行监控 ===== */
.exec-head {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: 16px;
  flex-wrap: wrap;
}

.exec-title {
  min-width: 0;
}

.exec-kicker {
  display: flex;
  align-items: center;
  gap: 8px;
  margin-bottom: 4px;
}

.exec-kicker-label {
  font-size: 11px;
  font-weight: 600;
  letter-spacing: 0.4px;
  color: var(--primary-text);
  background: var(--primary-soft);
  padding: 0 7px;
  border-radius: 4px;
  line-height: 1.7;
}

.exec-kicker-hint {
  font-size: 11.5px;
  color: var(--text-3);
}

.exec-title h2 {
  margin: 0 0 7px;
  font-size: 17px;
  font-weight: 650;
}

.exec-paths {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 6px;
  font-size: 12px;
  color: var(--text-3);
}

.path-chip {
  max-width: 240px;
  padding: 1px 8px;
  border: 1px solid var(--border);
  border-radius: 6px;
  background: var(--surface-2);
  color: var(--text-2);
  font-family: "SF Mono", Monaco, Menlo, monospace;
  font-size: 11.5px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.arrow {
  color: var(--text-3);
}

.exec-actions {
  display: flex;
  gap: 8px;
  flex-shrink: 0;
}

.exec-actions .btn.primary {
  padding: 8px 18px;
  font-size: 13.5px;
  font-weight: 500;
}

.exec-status-line {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 8px;
  margin-top: 12px;
}

.paused-hint {
  margin-top: 10px;
  padding: 8px 12px;
  border-radius: 8px;
  background: var(--warn-bg);
  color: var(--warn-text);
  font-size: 12.5px;
}

.progress-box {
  margin-top: 16px;
  padding-top: 14px;
  border-top: 1px dashed var(--border);
}

.file-progress {
  margin-bottom: 12px;
  padding-bottom: 12px;
  border-bottom: 1px dashed var(--border);
}

.progress-bar {
  height: 8px;
  background: var(--muted-bg);
  border-radius: 4px;
  overflow: hidden;
}

.progress-fill {
  height: 100%;
  background: var(--primary);
  border-radius: 4px;
  transition: width 0.3s;
}

.progress-text {
  display: flex;
  justify-content: space-between;
  gap: 12px;
  margin-top: 6px;
  font-size: 12px;
  color: var(--text-3);
}

.progress-text span:first-child {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.progress-idle {
  margin-top: 14px;
  padding-top: 12px;
  border-top: 1px dashed var(--border);
  font-size: 12.5px;
  color: var(--text-3);
}

/* 监控页任务卡片内的进度 */
.card-progress {
  margin-top: 4px;
}

.card-progress-text {
  margin-top: 4px;
  font-size: 11px;
  color: var(--text-3);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}

/* 日志 */
/* ===== 同步历史 ===== */
.history-head {
  flex-wrap: wrap;
  align-items: flex-end;
}

.history-tools {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}

.history-select {
  height: 30px;
  padding: 0 26px 0 10px;
  border: 1px solid var(--border);
  border-radius: 7px;
  background: var(--input-bg);
  color: var(--text);
  font-size: 12.5px;
  font-family: inherit;
  cursor: pointer;
  max-width: 180px;
}

.history-select:focus {
  outline: none;
  border-color: var(--primary);
}

.history-list {
  display: flex;
  flex-direction: column;
  gap: 10px;
}

.history-item {
  border: 1px solid var(--border);
  border-radius: 10px;
  background: var(--surface-2);
  overflow: hidden;
}

.history-row {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: 12px;
  padding: 12px 14px;
  cursor: pointer;
}

.history-row:hover {
  background: rgba(127, 127, 127, 0.06);
}

.history-main {
  flex: 1;
  min-width: 0;
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.history-line1 {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 6px;
}

.history-task {
  font-size: 13.5px;
  font-weight: 650;
  color: var(--text);
}

.history-time {
  margin-left: auto;
  font-size: 12px;
  color: var(--text-2);
  font-variant-numeric: tabular-nums;
}

.history-duration {
  font-size: 12px;
  color: var(--text-3);
  font-variant-numeric: tabular-nums;
}

.history-paths {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 6px;
  font-size: 12px;
}

.history-summary {
  display: flex;
  flex-wrap: wrap;
  gap: 10px;
  font-size: 12px;
  color: var(--text-2);
  font-variant-numeric: tabular-nums;
}

.danger-text {
  color: var(--danger-text);
}

.history-error {
  font-size: 12px;
  color: var(--danger-text);
  word-break: break-word;
}

.history-side {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-shrink: 0;
}

.history-files-count {
  font-size: 12px;
  color: var(--text-3);
  white-space: nowrap;
  font-variant-numeric: tabular-nums;
}

.history-files {
  border-top: 1px dashed var(--border);
  padding: 8px 14px 10px;
  display: flex;
  flex-direction: column;
  gap: 5px;
  max-height: 260px;
  overflow-y: auto;
  background: var(--surface);
}

.history-file {
  display: flex;
  align-items: center;
  gap: 8px;
  font-size: 12px;
  min-width: 0;
}

.history-file-path {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: var(--text);
  font-family: "SF Mono", Monaco, Menlo, monospace;
  font-size: 11.5px;
}

.history-file-size {
  color: var(--text-3);
  font-variant-numeric: tabular-nums;
  flex-shrink: 0;
}

.history-file-error {
  color: var(--danger-text);
  flex-shrink: 0;
  max-width: 42%;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.logs {
  height: 220px;
  overflow-y: auto;
  padding: 10px 12px;
  border: 1px solid var(--border);
  border-radius: 8px;
  background: var(--log-bg);
  font-family: "SF Mono", Monaco, Menlo, monospace;
  font-size: 12px;
}

.log-line {
  color: var(--text-2);
  padding: 2px 0;
  word-break: break-all;
}

/* ===== 模态框 ===== */
/* 更新弹窗 */
.update-modal {
  max-width: 440px;
}

.update-body {
  padding: 18px 20px;
  display: flex;
  flex-direction: column;
  gap: 12px;
  overflow-y: auto;
}

.update-versions {
  display: flex;
  align-items: center;
  gap: 12px;
  padding: 12px 14px;
  border-radius: 10px;
  background: var(--surface-2);
  border: 1px solid var(--border);
}

.update-ver-item {
  display: flex;
  flex-direction: column;
  gap: 2px;
  flex: 1;
  min-width: 0;
}

.update-ver-label {
  font-size: 11px;
  color: var(--text-3);
}

.update-ver-num {
  font-size: 16px;
  font-weight: 650;
  font-variant-numeric: tabular-nums;
}

.update-ver-num.primary {
  color: var(--primary-text);
}

.update-ver-arrow {
  color: var(--text-3);
  font-size: 14px;
  flex-shrink: 0;
}

.update-status {
  display: flex;
  align-items: center;
  gap: 8px;
  font-size: 14px;
  color: var(--text-2);
}

.update-status.ok {
  color: var(--ok-text);
  font-weight: 600;
}

.spinner {
  width: 14px;
  height: 14px;
  border-radius: 50%;
  border: 2px solid var(--border-strong);
  border-top-color: var(--primary);
  animation: spin 0.8s linear infinite;
  flex-shrink: 0;
}

@keyframes spin {
  to {
    transform: rotate(360deg);
  }
}

.update-date {
  font-size: 12px;
  color: var(--text-3);
}

.update-notes {
  border: 1px solid var(--border);
  border-radius: 8px;
  overflow: hidden;
}

.update-notes-title {
  padding: 8px 12px;
  font-size: 12px;
  font-weight: 600;
  color: var(--text-2);
  background: var(--surface-2);
  border-bottom: 1px solid var(--border);
}

.update-notes-body {
  margin: 0;
  padding: 10px 12px;
  max-height: 180px;
  overflow-y: auto;
  font-family: inherit;
  font-size: 13px;
  line-height: 1.6;
  color: var(--text-2);
  white-space: pre-wrap;
  word-break: break-word;
}

.update-warn {
  font-size: 12px;
  color: var(--warn-text);
  background: var(--warn-bg);
  border-radius: 7px;
  padding: 8px 10px;
}

.update-progress-bar {
  margin-top: 2px;
}

.update-bytes {
  font-size: 12px;
  color: var(--text-3);
  font-variant-numeric: tabular-nums;
}

.update-error {
  display: flex;
  flex-direction: column;
  gap: 4px;
}

.update-error-title {
  font-size: 14px;
  font-weight: 600;
  color: var(--danger);
}

.update-error-detail {
  font-size: 12px;
  color: var(--text-2);
  word-break: break-word;
}

.modal-mask {
  position: fixed;
  inset: 0;
  background: var(--mask);
  display: flex;
  align-items: center;
  justify-content: center;
  z-index: 100;
}

.modal {
  background: var(--surface);
  color: var(--text);
  border-radius: 12px;
  width: 90%;
  max-width: 480px;
  max-height: 80vh;
  display: flex;
  flex-direction: column;
  overflow: hidden;
  box-shadow: var(--shadow-lg);
}

.modal-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 16px 20px;
  border-bottom: 1px solid var(--border);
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
  color: var(--text-3);
  padding: 0 4px;
}

.breadcrumb {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 4px;
  padding: 10px 20px;
  border-bottom: 1px solid var(--border);
  font-size: 13px;
}

.crumb-sep {
  color: var(--text-3);
}

.crumb {
  border: none;
  background: transparent;
  color: var(--primary-text);
  cursor: pointer;
  padding: 2px 4px;
  border-radius: 4px;
  font-size: 13px;
}

.crumb:hover {
  background: var(--primary-soft);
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
  color: var(--text);
  cursor: pointer;
  border-radius: 8px;
  text-align: left;
  font-size: 14px;
}

.dir-item:hover {
  background: var(--surface-2);
}

.dir-item.up {
  color: var(--text-3);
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
  border: 1px solid var(--border-strong);
  background: var(--surface);
  color: var(--text-2);
  cursor: pointer;
  font-size: 12px;
  padding: 2px 8px;
  border-radius: 4px;
  line-height: 1.5;
}

.rename-btn:hover {
  border-color: var(--primary);
  color: var(--primary-text);
  background: var(--primary-soft);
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
  min-width: 0;
  padding: 6px 10px;
  border: 1px solid var(--border-strong);
  border-radius: 6px;
  background: var(--input-bg);
  color: var(--text);
  font-size: 14px;
}

.new-dir-row {
  border-top: 1px solid var(--border);
  padding: 12px 20px;
}

.dir-loading,
.dir-error {
  padding: 20px;
  text-align: center;
  color: var(--text-3);
  font-size: 13px;
}

.dir-error {
  color: var(--danger);
}

.modal-footer {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 14px 20px;
  border-top: 1px solid var(--border);
}

.cur-path {
  flex: 1;
  font-size: 12px;
  color: var(--text-3);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.footer-btns {
  display: flex;
  gap: 8px;
}

/* 排除目录弹窗 */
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
  accent-color: var(--primary);
}

.exclude-check:disabled {
  cursor: not-allowed;
}

.exclude-covered {
  font-size: 12px;
  color: var(--text-3);
  flex-shrink: 0;
}

/* ===== 窄窗口适配 ===== */
@media (max-width: 760px) {
  .sidebar {
    width: 168px;
  }
  .page-header,
  .page-scroll {
    padding-left: 16px;
    padding-right: 16px;
  }
  .direction-grid {
    grid-template-columns: 1fr;
  }
  .history-tools {
    width: 100%;
  }
  .history-side {
    flex-direction: column;
    align-items: flex-end;
  }
}
</style>
