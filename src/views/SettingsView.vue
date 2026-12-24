<script setup lang="ts">
import { ref, reactive, computed, onMounted, onUnmounted } from "vue";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { getVersion } from "@tauri-apps/api/app";
import { open as openDialog, save as saveDialog } from "@tauri-apps/plugin-dialog";
import { openUrl } from "@tauri-apps/plugin-opener";
import { api, errorText, formatBytes, onScanFailed, onScanFinished, onScanProgress } from "../api";
import MissingGamesDialog from "../components/MissingGamesDialog.vue";
import RepositoryForm from "../components/RepositoryForm.vue";
import SettingsIgnoreListSubpage from "../components/SettingsIgnoreListSubpage.vue";
import { askConfirm } from "../confirm";
import type {
  AppPathsInfo,
  AppUpdateInfo,
  BlocklistRow,
  CacheUsage,
  NewRepository,
  PluginInfo,
  PluginPythonStatus,
  PluginSettingDef,
  RepositoryRow,
  SaveWatchBlacklistEntry,
  ScanProgress,
  StorageType,
} from "../types";

const emit = defineEmits<{ toast: [text: string, error?: boolean]; changed: [] }>();

type SettingsTab = "repos" | "general" | "network" | "plugins" | "about";
const tab = ref<SettingsTab>("repos");
const generalSubpage = ref<null | "blocklist" | "watch">(null);

function switchTab(next: SettingsTab) {
  tab.value = next;
  generalSubpage.value = null;
}

function openGeneralSubpage(sub: "blocklist" | "watch") {
  generalSubpage.value = sub;
  if (sub === "blocklist") {
    void loadBlocklist();
  } else {
    void loadSaveWatchBlacklist();
  }
}

// ---- v0.6.0 v3：常规（界面偏好） ----
/** 「Markdown 渲染默认开关」：仅作用于新建的随笔段落 */
const markdownDefaultEnabled = ref(false);
const closeToTrayEnabled = ref(true);
const changelogDisplayStyle = ref<"auto" | "compact" | "article">("auto");
const steamChangelogTypes = ref<number[]>([12, 13, 14]);
const generalSaving = ref(false);

const CHANGELOG_STYLE_OPTIONS: { value: "auto" | "compact" | "article"; label: string }[] = [
  { value: "auto", label: "智能" },
  { value: "compact", label: "简明" },
  { value: "article", label: "公告" },
];

const STEAM_CHANGELOG_TYPE_OPTIONS: { id: number; label: string }[] = [
  { id: 14, label: "大型更新 (14)" },
  { id: 13, label: "常规更新 (13)" },
  { id: 12, label: "小型更新/补丁 (12)" },
  { id: 28, label: "开发者新闻 (28)" },
];

async function loadGeneral() {
  try {
    const [md, tray, clStyle, clTypes] = await Promise.all([
      api.getMarkdownDefaultEnabled(),
      api.getCloseToTray(),
      api.getChangelogDisplayStyle(),
      api.getSteamChangelogTypes(),
    ]);
    markdownDefaultEnabled.value = md;
    closeToTrayEnabled.value = tray;
    changelogDisplayStyle.value = clStyle;
    steamChangelogTypes.value = clTypes;
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function onChangelogStyleChange(style: "auto" | "compact" | "article") {
  if (generalSaving.value || changelogDisplayStyle.value === style) return;
  const prev = changelogDisplayStyle.value;
  generalSaving.value = true;
  changelogDisplayStyle.value = style;
  try {
    changelogDisplayStyle.value = await api.setChangelogDisplayStyle(style);
    const label = CHANGELOG_STYLE_OPTIONS.find((x) => x.value === style)?.label ?? style;
    emit("toast", `更新说明展示样式已切换为「${label}」`);
  } catch (err) {
    changelogDisplayStyle.value = prev;
    emit("toast", errorText(err), true);
  } finally {
    generalSaving.value = false;
  }
}

async function toggleSteamChangelogType(typeId: number) {
  if (generalSaving.value) return;
  const prev = [...steamChangelogTypes.value];
  const exists = prev.includes(typeId);
  const next = exists ? prev.filter((x) => x !== typeId) : [...prev, typeId];
  generalSaving.value = true;
  steamChangelogTypes.value = next;
  try {
    steamChangelogTypes.value = await api.setSteamChangelogTypes(next);
  } catch (err) {
    steamChangelogTypes.value = prev;
    emit("toast", errorText(err), true);
  } finally {
    generalSaving.value = false;
  }
}

async function onMarkdownDefaultChange(e: Event) {
  if (generalSaving.value) return;
  const next = (e.target as HTMLInputElement).checked;
  generalSaving.value = true;
  try {
    markdownDefaultEnabled.value = await api.setMarkdownDefaultEnabled(next);
    emit("toast", next ? "已开启 Markdown 渲染默认开关" : "已关闭 Markdown 渲染默认开关");
  } catch (err) {
    // 写入失败时回滚复选框显示，避免与后端状态不一致
    markdownDefaultEnabled.value = !next;
    emit("toast", errorText(err), true);
  } finally {
    generalSaving.value = false;
  }
}

async function onCloseToTrayChange(e: Event) {
  if (generalSaving.value) return;
  const next = (e.target as HTMLInputElement).checked;
  generalSaving.value = true;
  try {
    closeToTrayEnabled.value = await api.setCloseToTray(next);
    emit("toast", next ? "关闭窗口时将最小化到系统托盘" : "关闭窗口时将直接退出程序");
  } catch (err) {
    closeToTrayEnabled.value = !next;
    emit("toast", errorText(err), true);
  } finally {
    generalSaving.value = false;
  }
}

// ---- v0.3.0：网络与代理配置 ----
const proxyMode = ref<"manual" | "system">("manual");
const proxyAddr = ref("127.0.0.1:7897");
const savedProxyMode = ref<"manual" | "system">("manual");
const savedProxyAddr = ref("127.0.0.1:7897");
const downloadVideo = ref(false);
// v0.4.0：允许自签证书（兼容 SteamTools 等加速器）
const allowInsecureTls = ref(false);
const networkSaving = ref(false);

const proxyDirty = computed(
  () =>
    proxyMode.value !== savedProxyMode.value ||
    (proxyMode.value === "manual" &&
      (proxyAddr.value.trim() || "127.0.0.1:7897") !== savedProxyAddr.value),
);

async function loadNetwork() {
  try {
    const cfg = await api.getNetworkConfig();
    const mode = cfg.proxy_mode === "system" ? "system" : "manual";
    const addr = cfg.proxy_addr || "127.0.0.1:7897";
    proxyMode.value = mode;
    proxyAddr.value = addr;
    savedProxyMode.value = mode;
    savedProxyAddr.value = addr;
    downloadVideo.value = cfg.download_video;
    allowInsecureTls.value = cfg.allow_insecure_tls;
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function saveNetwork() {
  if (networkSaving.value || !proxyDirty.value) return;
  networkSaving.value = true;
  const nextAddr = proxyAddr.value.trim() || "127.0.0.1:7897";
  try {
    await api.setNetworkConfig({
      proxy_mode: proxyMode.value,
      proxy_addr: nextAddr,
      download_video: downloadVideo.value,
      allow_insecure_tls: allowInsecureTls.value,
    });
    proxyAddr.value = nextAddr;
    savedProxyMode.value = proxyMode.value;
    savedProxyAddr.value = nextAddr;
    emit("toast", "代理配置已保存");
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    networkSaving.value = false;
  }
}

async function onDownloadVideoChange(e: Event) {
  if (networkSaving.value) return;
  const next = (e.target as HTMLInputElement).checked;
  downloadVideo.value = next;
  networkSaving.value = true;
  try {
    await api.setNetworkConfig({
      proxy_mode: savedProxyMode.value,
      proxy_addr: savedProxyAddr.value,
      download_video: next,
      allow_insecure_tls: allowInsecureTls.value,
    });
    emit("toast", next ? "已开启：下载视频资源到本地" : "已关闭：仅存储视频外链");
  } catch (err) {
    downloadVideo.value = !next;
    emit("toast", errorText(err), true);
  } finally {
    networkSaving.value = false;
  }
}

async function onAllowInsecureTlsChange(e: Event) {
  if (networkSaving.value) return;
  const next = (e.target as HTMLInputElement).checked;
  allowInsecureTls.value = next;
  networkSaving.value = true;
  try {
    await api.setNetworkConfig({
      proxy_mode: savedProxyMode.value,
      proxy_addr: savedProxyAddr.value,
      download_video: downloadVideo.value,
      allow_insecure_tls: next,
    });
    emit("toast", next ? "已开启：允许自签证书" : "已关闭：严格校验证书");
  } catch (err) {
    allowInsecureTls.value = !next;
    emit("toast", errorText(err), true);
  } finally {
    networkSaving.value = false;
  }
}
// ---- v0.4.0：扩展插槽 ----
const plugins = ref<PluginInfo[]>([]);
const pluginPython = ref<PluginPythonStatus | null>(null);
const pluginBusy = ref(false);
const pluginConfigs = reactive<Record<string, Record<string, unknown>>>({});
const openDrawer = reactive<Record<string, "config" | "log" | null>>({});
const pluginLogs = reactive<Record<string, string | null>>({});
const customPyOpen = ref(false);
const customPyValue = ref("");
const pwdVisible = reactive<Record<string, boolean>>({});

function applyPluginList(list: PluginInfo[]) {
  plugins.value = list;
  for (const p of list) {
    pluginConfigs[p.id] = { ...(p.config ?? {}) };
  }
}

async function loadPlugins(scan = false, refreshPython = false) {
  if (pluginBusy.value) return;
  pluginBusy.value = true;
  try {
    const [list, py] = await Promise.all([
      scan ? api.scanPlugins() : api.listPlugins(),
      refreshPython || !pluginPython.value
        ? api.pluginPythonStatus(refreshPython)
        : Promise.resolve(pluginPython.value),
    ]);
    applyPluginList(list);
    pluginPython.value = py;
    customPyValue.value = py?.custom ? py.program : "";
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    pluginBusy.value = false;
  }
}

async function enterPluginsTab() {
  switchTab("plugins");
  await loadPlugins(false, false);
}

async function rescanPlugins() {
  await loadPlugins(true, true);
  emit("toast", `已重新扫描：${plugins.value.length} 个插件`);
}

async function togglePlugin(p: PluginInfo) {
  if (pluginBusy.value) return;
  pluginBusy.value = true;
  try {
    applyPluginList(await api.setPluginEnabled(p.id, !p.enabled));
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    pluginBusy.value = false;
  }
}

function configValue(p: PluginInfo, key: string): unknown {
  const saved = pluginConfigs[p.id];
  if (saved && key in saved) return saved[key];
  return p.settingsSchema.find((f) => f.key === key)?.default;
}

function setConfigValue(p: PluginInfo, key: string, value: unknown) {
  pluginConfigs[p.id] = { ...(pluginConfigs[p.id] ?? {}), [key]: value };
}

/**
 * v0.7.0 v2：`type === "file"` 设置项的文件选择（协议 §4）。
 * `file_filters` 非空时按其扩展名过滤，选中后回填绝对路径；手动输入仍可用。
 */
async function browsePluginFile(p: PluginInfo, field: PluginSettingDef) {
  try {
    const current = String(configValue(p, field.key) ?? "").trim();
    const picked = await openDialog({
      multiple: false,
      directory: false,
      defaultPath: current || undefined,
      filters: field.file_filters?.length
        ? [{ name: "可执行文件", extensions: field.file_filters }]
        : undefined,
    });
    const path = Array.isArray(picked) ? picked[0] : picked;
    if (typeof path === "string" && path) setConfigValue(p, field.key, path);
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function savePluginConfig(p: PluginInfo) {
  try {
    await api.setPluginConfig(p.id, pluginConfigs[p.id] ?? {});
    openDrawer[p.id] = null;
    emit("toast", `已保存「${p.name}」的配置`);
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

function togglePluginDrawer(p: PluginInfo, kind: "config" | "log") {
  const next = openDrawer[p.id] === kind ? null : kind;
  openDrawer[p.id] = next;
  if (next === "log") {
    void api
      .getPluginLogs(p.id)
      .then((text) => {
        pluginLogs[p.id] = text ?? "";
      })
      .catch((e) => emit("toast", errorText(e), true));
  }
}

async function openPluginDir() {
  try {
    await api.openPluginDir();
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function applyCustomPython() {
  try {
    await api.setPluginPythonPath(customPyValue.value.trim());
    const py = await api.pluginPythonStatus(true);
    pluginPython.value = py;
    customPyValue.value = py?.custom ? py.program : "";
    emit(
      "toast",
      customPyValue.value.trim() ? "已应用自定义 Python 路径" : "已恢复自动探测 Python",
    );
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

const pluginSummary = computed(() => {
  const enabled = plugins.value.filter((p) => p.enabled);
  return {
    enabled: enabled.length,
    sources: enabled.reduce((n, p) => n + p.providers.length, 0),
    tags: enabled.reduce((n, p) => n + (p.catalog?.tags ?? 0), 0),
  };
});

const repos = ref<RepositoryRow[]>([]);
const blocklist = ref<BlocklistRow[]>([]);
const saveWatchBlacklist = ref<SaveWatchBlacklistEntry[]>([]);
const saveWatchBlacklistBusy = ref(false);
const progress = ref<ScanProgress | null>(null);
const version = ref("");
const showCreateForm = ref(false);
const busy = ref(false);
const missingDialogRepo = ref<{ id: number; name: string } | null>(null);

// ---- v0.7.0 v2：Git 版本更新检测（关于页手动检查）----
const updateChecking = ref(false);
const updateResult = ref<AppUpdateInfo | null>(null);
const updateError = ref("");

async function checkAppUpdate() {
  if (updateChecking.value) return;
  updateChecking.value = true;
  updateError.value = "";
  try {
    updateResult.value = await api.checkAppUpdate();
  } catch (e) {
    updateResult.value = null;
    updateError.value = errorText(e);
  } finally {
    updateChecking.value = false;
  }
}

const ISSUES_URL = "https://github.com/yeonalbus/SakuGame/issues";

/** 用系统默认浏览器打开 GitHub Issues 问题反馈页面 */
async function openIssuesPage() {
  try {
    await openUrl(ISSUES_URL);
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

/** 用系统默认浏览器打开最新 Release 页面 */
async function openReleasePage() {
  const url = updateResult.value?.release_url;
  if (!url) return;
  try {
    await openUrl(url);
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

/** 最近一次扫描的可见性告警明细 */
const lastWarnings = ref<{
  root_loose_files: number;
  truncated_with_version_dirs: number;
  enum_failed: number;
  anchor_failed: number;
} | null>(null);

const form = reactive({
  name: "",
  drive: "",
  ip: "",
  host: "",
  /** v0.7.0：仓库类型（hdd 走缓存池搬运后启动；ssd 原地直玩） */
  storageType: "hdd" as StorageType,
});
/** 正在编辑的仓库 id（null = 新建） */
const editingRepoId = ref<number | null>(null);
const unlisteners: UnlistenFn[] = [];

// ---- v2：缓存池 ----
const cacheRoot = ref("");
const cacheQuotaValue = ref(10);
const cacheUnit = ref<"MB" | "GB">("GB");
const cacheUsage = ref<CacheUsage | null>(null);
const savedCacheRoot = ref("");
const savedCacheQuotaBytes = ref(10 * 1024 * 1024 * 1024);
/** 有缓存或在途任务时只锁「路径」；容量随时可改（受缩容/扩容校验约束） */
const cachePathLocked = ref(false);

const cacheQuotaBytes = computed(() =>
  cacheUnit.value === "GB"
    ? Math.round(cacheQuotaValue.value * 1024 * 1024 * 1024)
    : Math.round(cacheQuotaValue.value * 1024 * 1024),
);
const cacheDirty = computed(
  () =>
    cacheRoot.value.trim() !== savedCacheRoot.value ||
    cacheQuotaBytes.value !== savedCacheQuotaBytes.value,
);
const cachePct = computed(() => {
  const u = cacheUsage.value;
  if (!u || u.quota_bytes <= 0) return 0;
  return Math.min(100, (u.used_bytes / u.quota_bytes) * 100);
});

/** 可设容量范围：下限 = 已用（缩容），上限 = 已用 + 物理可用（扩容） */
const quotaRange = computed(() => {
  const u = cacheUsage.value;
  if (!u || !u.disk_total_bytes) return null;
  return {
    min: u.used_bytes,
    max: u.used_bytes + Math.max(0, u.available_bytes),
  };
});

const quotaInvalid = computed(() => {
  const r = quotaRange.value;
  if (!r) return false;
  const q = cacheQuotaBytes.value;
  return q < r.min || q > r.max;
});

async function loadCache() {
  try {
    const [cfg, usage] = await api.getCacheConfig();
    const rootVal = cfg.root ?? "";
    cacheRoot.value = rootVal;
    savedCacheRoot.value = rootVal.trim();
    savedCacheQuotaBytes.value = cfg.quota_bytes;
    cacheUsage.value = usage;
    const gb = cfg.quota_bytes / 1024 / 1024 / 1024;
    if (Number.isInteger(gb) && gb >= 1) {
      cacheUnit.value = "GB";
      cacheQuotaValue.value = gb;
    } else {
      cacheUnit.value = "MB";
      cacheQuotaValue.value = Math.round(cfg.quota_bytes / 1024 / 1024);
    }
    // 有缓存或有在途任务时锁定路径（后端仍会二次校验）
    cachePathLocked.value = usage.used_bytes > 0;
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function saveCache() {
  const root = cacheRoot.value.trim() || null;
  const quota = cacheQuotaBytes.value;
  if (!Number.isFinite(quota) || quota <= 0) {
    emit("toast", "容量必须为正整数", true);
    return;
  }
  try {
    await api.setCacheConfig(root, quota);
    await loadCache();
    emit("toast", "缓存池配置已保存");
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

const scanning = computed(
  () => progress.value?.phase === "scanning" || progress.value?.phase === "paused",
);
const paused = computed(() => progress.value?.phase === "paused");
const pct = computed(() => {
  const p = progress.value;
  if (!p || !p.total) return 0;
  return Math.min(100, Math.round((p.done / p.total) * 100));
});
const warningTotal = computed(() => {
  const w = lastWarnings.value;
  if (!w) return 0;
  return w.root_loose_files + w.truncated_with_version_dirs + w.enum_failed + w.anchor_failed;
});

async function loadRepos() {
  try {
    repos.value = await api.listRepositories();
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function loadBlocklist() {
  try {
    blocklist.value = await api.listBlocklist();
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function loadSaveWatchBlacklist() {
  try {
    saveWatchBlacklist.value = await api.getSaveWatchBlacklist();
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function addWatchBlacklistPattern(rawPattern: string) {
  const raw = rawPattern.trim();
  if (!raw || saveWatchBlacklistBusy.value) return;
  saveWatchBlacklistBusy.value = true;
  try {
    saveWatchBlacklist.value = await api.addSaveWatchBlacklistPattern(raw);
    emit("toast", `已添加监听忽略规则「${raw}」`);
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    saveWatchBlacklistBusy.value = false;
  }
}

async function removeWatchBlacklistPattern(pattern: string) {
  if (saveWatchBlacklistBusy.value) return;
  saveWatchBlacklistBusy.value = true;
  try {
    saveWatchBlacklist.value = await api.removeSaveWatchBlacklistPattern(pattern);
    emit("toast", `已移除监听忽略规则「${pattern}」`);
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    saveWatchBlacklistBusy.value = false;
  }
}

async function resetWatchBlacklist() {
  if (saveWatchBlacklistBusy.value) return;
  const ok = await askConfirm(
    "恢复默认监听忽略名单",
    "将清空所有「用户添加」规则，并重新恢复全部内置默认目录规则。此操作不可撤销，确定继续吗？",
    { confirmText: "确认恢复默认", danger: true },
  );
  if (!ok) return;
  saveWatchBlacklistBusy.value = true;
  try {
    saveWatchBlacklist.value = await api.resetSaveWatchBlacklist();
    emit("toast", "已恢复默认用户目录监听忽略名单");
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    saveWatchBlacklistBusy.value = false;
  }
}

async function refreshProgress() {
  try {
    progress.value = await api.scanStatus();
  } catch {
    /* 忽略 */
  }
}

async function scan(repo: RepositoryRow) {
  try {
    busy.value = true;
    lastWarnings.value = null;
    await api.startScan(repo.id);
    await refreshProgress();
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    busy.value = false;
  }
}

async function pause() {
  try {
    await api.pauseScan();
    await refreshProgress();
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function resume() {
  try {
    await api.resumeScan();
    await refreshProgress();
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function cancel() {
  try {
    await api.cancelScan();
    progress.value = null;
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function unblock(row: BlocklistRow) {
  try {
    const outcome = await api.unblock(row.id);
    await loadBlocklist();
  await loadSaveWatchBlacklist();
    emit("toast", outcome.message, false);
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

function lastSegment(path: string): string {
  const trimmed = path.replace(/[\\/]+$/, "");
  const idx = Math.max(trimmed.lastIndexOf("\\"), trimmed.lastIndexOf("/"));
  return idx >= 0 ? trimmed.slice(idx + 1) : trimmed;
}

/** v0.7.0：从现有仓库回填表单（就地编辑流程） */
function startEdit(repo: RepositoryRow) {
  if (editingRepoId.value === repo.id) {
    resetRepoForm();
    return;
  }
  const locatorOf = (kind: string) =>
    repo.locators.find((l) => l.kind === kind)?.path_template ?? "";
  const drive = locatorOf("drive");
  form.name = repo.name === drive ? "" : repo.name;
  form.drive = drive;
  form.ip = locatorOf("ip");
  form.host = locatorOf("host");
  form.storageType = repo.storage_type;
  showCreateForm.value = false;
  editingRepoId.value = repo.id;
}

function resetRepoForm() {
  form.name = "";
  form.drive = "";
  form.ip = "";
  form.host = "";
  form.storageType = "hdd";
  editingRepoId.value = null;
  showCreateForm.value = false;
}

function toggleCreateForm() {
  if (showCreateForm.value) {
    resetRepoForm();
  } else {
    resetRepoForm();
    showCreateForm.value = true;
  }
}

async function browseDirectory(currentPath: string): Promise<string | null> {
  try {
    const picked = await openDialog({
      multiple: false,
      directory: true,
      defaultPath: currentPath.trim() || undefined,
    });
    const path = Array.isArray(picked) ? picked[0] : picked;
    return typeof path === "string" && path ? path : null;
  } catch (e) {
    emit("toast", errorText(e), true);
    return null;
  }
}

async function browseCacheRoot() {
  if (cachePathLocked.value) return;
  const picked = await browseDirectory(cacheRoot.value);
  if (picked) cacheRoot.value = picked;
}

async function browseRepoDrive() {
  const picked = await browseDirectory(form.drive);
  if (picked) form.drive = picked;
}

async function submitRepo() {
  const drive = form.drive.trim();
  if (!drive) {
    emit("toast", "盘符路径为必填项", true);
    return;
  }
  const locators: NewRepository["locators"] = [{ kind: "drive", path_template: drive }];
  if (form.ip.trim()) locators.push({ kind: "ip", path_template: form.ip.trim() });
  if (form.host.trim()) locators.push({ kind: "host", path_template: form.host.trim() });

  const customName = form.name.trim();
  const payload: NewRepository = {
    name: customName || null,
    relative_root: lastSegment(drive),
    locators,
    storage_type: form.storageType,
  };
  const editingId = editingRepoId.value;
  if (editingId !== null) {
    // v0.7.0：切换仓库类型会改变整个存储管理逻辑，提交前二次确认
    const before = repos.value.find((r) => r.id === editingId);
    if (before && before.storage_type !== form.storageType) {
      const ok = await askConfirm(
        "更改仓库类型",
        "更改仓库类型将切换存储管理逻辑，请确认后继续。",
        { confirmText: "确认更改" },
      );
      if (!ok) return;
    }
    try {
      await api.updateRepository(editingId, payload);
      resetRepoForm();
      await loadRepos();
      emit("changed");
      emit("toast", "仓库已更新");
    } catch (e) {
      // 被后端硬约束拦截（已缓存 / 在途任务 / 运行中游戏）时原样展示原因
      emit("toast", errorText(e), true);
    }
    return;
  }
  try {
    await api.addRepository(payload);
    resetRepoForm();
    await loadRepos();
    // v0.5.0：通知 App.vue 重拉仓库 + 全库档案（侧栏与主页同步刷新）
    emit("changed");
    emit("toast", "仓库已添加");
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function removeRepo(repo: RepositoryRow) {
  let extra = "";
  let blocked = false;
  try {
    const pv = await api.getRepositoryDeletePreview(repo.id);
    if (pv.active_task_count > 0) {
      emit("toast", "该仓库还有搬运任务，请先取消任务再删除", true);
      blocked = true;
    } else if (pv.storage_type === "ssd") {
      // v0.7.0：本机 SSD 原地直玩，不涉及缓存池副本，提示只说明删元数据
      extra = "\n\n该仓库为本机 SSD（原地直玩）：仅移除库内档案与元数据，不删除磁盘上的游戏源文件。";
    } else if (pv.cache_count > 0) {
      extra =
        `\n\n该仓库有 ${pv.cache_count} 个游戏在缓存池中（占用 ${formatBytes(pv.cache_bytes)}），` +
        `删除仓库会一并清理这些池内文件。`;
    }
  } catch {
    /* 预览失败不阻塞删除流程 */
  }
  if (blocked) return;
  const ok = await askConfirm(
    "删除仓库",
    `将删除仓库「${repo.name}」。\n\n` +
      `该仓库下所有档案与版本都会被一并删除（含手填的名称、编号、封面），` +
      `且不进入黑名单；重新添加后需要重新扫描。` +
      extra,
    { confirmText: "删除仓库", danger: true },
  );
  if (!ok) return;
  try {
    await api.deleteRepository(repo.id);
    await loadRepos();
    await loadBlocklist();
  await loadSaveWatchBlacklist();
    await loadCache();
    // v0.5.0：通知 App.vue 重拉仓库 + 全库档案（删除当前激活仓库时自动回退「全部」）
    emit("changed");
    emit("toast", "仓库已删除");
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function checkRepo(repo: RepositoryRow) {
  try {
    const updated = await api.checkRepository(repo.id);
    await loadRepos();
    emit(
      "toast",
      updated.is_offline
        ? "仓库不可达，请检查网络配置"
        : `可达：${updated.resolved_path ?? updated.name}`,
      updated.is_offline,
    );
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

// ---------------------------------------------------------------------------
// v0.5.0：仓库路径 / 应用路径点击直达
// ---------------------------------------------------------------------------

const appPaths = ref<AppPathsInfo | null>(null);

async function loadAppPaths() {
  try {
    appPaths.value = await api.getAppPaths();
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

/** `select = true` 时在文件管理器中定位并高亮目标（`.db` 文件用） */
async function openAppPath(key: keyof AppPathsInfo, select: boolean) {
  const paths = appPaths.value;
  if (!paths) return;
  try {
    await api.openInExplorer(paths[key], select);
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

const backingUpDb = ref(false);

async function exportDbBackup() {
  if (backingUpDb.value) return;
  const today = new Date().toISOString().slice(0, 10);
  let picked: string | null = null;
  try {
    picked = await saveDialog({
      title: "导出数据库安全备份",
      defaultPath: `sakugame-backup-${today}.db`,
      filters: [{ name: "SQLite 数据库", extensions: ["db"] }],
    });
  } catch (e) {
    emit("toast", errorText(e), true);
    return;
  }
  if (!picked) return;
  backingUpDb.value = true;
  try {
    const bytes = await api.backupDatabase(picked);
    emit("toast", `数据库备份已导出（${formatBytes(bytes)}）`);
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    backingUpDb.value = false;
  }
}

/**
 * 仓库当前可达根路径。
 *
 * `list_repositories` 的 `resolved_path` 只是 active_locator 对应的 path_template、从不探测，
 * 新加或未点过「检测」的仓库为 null —— 此时回退到首个定位项，并标注「未检测」。
 */
function repoRootPath(repo: RepositoryRow): string | null {
  const resolved = repo.resolved_path?.trim();
  if (resolved) return resolved;
  const first = repo.locators[0]?.path_template?.trim();
  return first ? first : null;
}

async function openRepoRoot(repo: RepositoryRow) {
  try {
    await api.openRepositoryPath(repo.id);
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

function fmtTime(v: string | null): string {
  if (!v) return "—";
  const d = new Date(v);
  if (Number.isNaN(d.getTime())) return v;
  return d.toLocaleString();
}

onMounted(async () => {
  await loadRepos();
  await loadBlocklist();
  await loadSaveWatchBlacklist();
  await loadCache();
  await loadNetwork();
  await loadGeneral();
  await refreshProgress();
  void loadAppPaths();
  version.value = await getVersion().catch(() => "0.1.0");
  unlisteners.push(
    await onScanProgress((p) => {
      progress.value = p;
    }),
  );
  unlisteners.push(
    await onScanFinished((s) => {
      progress.value = null;
      lastWarnings.value = {
        root_loose_files: s.root_loose_files,
        truncated_with_version_dirs: s.truncated_with_version_dirs,
        enum_failed: s.enum_failed,
        anchor_failed: s.anchor_failed,
      };
      void loadRepos();
      const scopeText = s.scope === "single" ? "（单档案）" : "";
      emit(
        "toast",
        `扫描完成${scopeText}：新增 ${s.added}，更新 ${s.updated}，缺失 ${s.missing}，警告 ${s.warning_count}`,
        false,
      );
    }),
  );
  unlisteners.push(
    await onScanFailed((p) => {
      progress.value = null;
      emit("toast", p.message, true);
    }),
  );
});

onUnmounted(() => {
  unlisteners.forEach((fn) => fn());
});
</script>

<template>
  <div class="settings-layout">
    <nav class="sub-nav">
      <button class="nav-item" :class="{ active: tab === 'repos' }" @click="switchTab('repos')">
        仓库管理
      </button>
      <button class="nav-item" :class="{ active: tab === 'general' }" @click="switchTab('general')">
        常规
      </button>
      <button class="nav-item" :class="{ active: tab === 'network' }" @click="switchTab('network')">
        网络
      </button>
      <button
        class="nav-item"
        :class="{ active: tab === 'plugins' }"
        @click="enterPluginsTab"
      >
        扩展插槽
      </button>
      <button class="nav-item" :class="{ active: tab === 'about' }" @click="switchTab('about')">
        关于
      </button>
    </nav>

    <div v-if="tab === 'general'" class="section">
      <template v-if="generalSubpage === null">
        <div class="settings-group">
          <h3>偏好设置</h3>
          <div class="net-form-grid settings-card">
            <div class="net-form-row">
              <span class="net-form-label">关闭窗口时</span>
              <div class="net-form-ctrl">
                <label class="net-switch">
                  <input
                    type="checkbox"
                    :checked="closeToTrayEnabled"
                    :disabled="generalSaving"
                    @change="onCloseToTrayChange"
                  />
                  <span class="net-slider" />
                </label>
                <span class="faint">
                  {{
                    closeToTrayEnabled
                      ? "最小化到系统托盘（默认）：隐藏前端窗口，后台继续搬运与游玩统计，可从右下角托盘图标唤起"
                      : "直接退出程序：点击右上角关闭按钮时结束进程（有活跃搬运任务时会先弹窗确认）"
                  }}
                </span>
              </div>
            </div>
            <div class="net-form-row">
              <span class="net-form-label">Markdown 渲染默认开关</span>
              <div class="net-form-ctrl">
                <label class="net-switch">
                  <input
                    type="checkbox"
                    :checked="markdownDefaultEnabled"
                    :disabled="generalSaving"
                    @change="onMarkdownDefaultChange"
                  />
                  <span class="net-slider" />
                </label>
                <span class="faint">
                  {{
                    markdownDefaultEnabled
                      ? "已开启：新建的随笔段落默认启用 Markdown 渲染（仅影响之后新建的段落，不回溯已保存内容）"
                      : "当前关闭（默认）：新建的随笔段落按纯文本展示，可在段落上单独开启 md"
                  }}
                </span>
              </div>
            </div>
            <div class="net-form-row">
              <span class="net-form-label">更新说明展示样式</span>
              <div class="net-form-ctrl">
                <div class="settings-seg">
                  <button
                    v-for="opt in CHANGELOG_STYLE_OPTIONS"
                    :key="opt.value"
                    type="button"
                    class="settings-seg-btn"
                    :class="{ active: changelogDisplayStyle === opt.value }"
                    :disabled="generalSaving"
                    @click="onChangelogStyleChange(opt.value)"
                  >
                    {{ opt.label }}
                  </button>
                </div>
                <span class="faint">
                  {{
                    changelogDisplayStyle === "auto"
                      ? "智能（默认）：按数据源自动匹配，简明源直接平铺，Steam 等长文公告源默认折叠"
                      : changelogDisplayStyle === "compact"
                        ? "简明：所有档案的更新说明默认全展开，版本标签以胶囊呈现"
                        : "公告：所有档案的更新说明默认折叠，以标题 + 摘要方式展示，点击展开阅读"
                  }}
                </span>
              </div>
            </div>
            <div class="net-form-row">
              <span class="net-form-label">Steam 更新日志范围</span>
              <div class="net-form-ctrl">
                <div class="settings-chip-group">
                  <button
                    v-for="opt in STEAM_CHANGELOG_TYPE_OPTIONS"
                    :key="opt.id"
                    type="button"
                    class="meta-filter-chip"
                    :class="{ active: steamChangelogTypes.includes(opt.id) }"
                    :disabled="generalSaving"
                    @click="toggleSteamChangelogType(opt.id)"
                  >
                    {{ steamChangelogTypes.includes(opt.id) ? "✓ " : "" }}{{ opt.label }}
                  </button>
                </div>
                <span class="faint">
                  默认抓取已勾选类型的最近 15 条 Steam 公告（全部取消则不抓取更新日志；下载元数据时可针对单次任务临时微调）
                </span>
              </div>
            </div>
          </div>
        </div>

        <div class="settings-group">
          <h3>过滤与忽略</h3>
          <div class="drill-list">
            <button type="button" class="drill-row" @click="openGeneralSubpage('blocklist')">
              <div class="drill-row-left">
                <span class="drill-row-title">黑名单</span>
                <span class="drill-row-desc">
                  管理已删除的档案与版本，防止下次扫描重复判定；取消拉黑后立即恢复
                </span>
              </div>
              <div class="drill-row-right">
                <span class="drill-count-pill">{{ blocklist.length }} 条</span>
                <svg
                  class="drill-chevron"
                  width="15"
                  height="15"
                  viewBox="0 0 24 24"
                  fill="none"
                  stroke="currentColor"
                  stroke-width="2"
                  stroke-linecap="round"
                  stroke-linejoin="round"
                >
                  <path d="m9 18 6-6-6-6" />
                </svg>
              </div>
            </button>

            <button type="button" class="drill-row" @click="openGeneralSubpage('watch')">
              <div class="drill-row-left">
                <span class="drill-row-title">用户目录监听忽略名单</span>
                <span class="drill-row-desc">
                  游玩期自动探测存档路径时忽略的顶层目录名（支持结尾 * 通配）
                </span>
              </div>
              <div class="drill-row-right">
                <span class="drill-count-pill">{{ saveWatchBlacklist.length }} 条</span>
                <svg
                  class="drill-chevron"
                  width="15"
                  height="15"
                  viewBox="0 0 24 24"
                  fill="none"
                  stroke="currentColor"
                  stroke-width="2"
                  stroke-linecap="round"
                  stroke-linejoin="round"
                >
                  <path d="m9 18 6-6-6-6" />
                </svg>
              </div>
            </button>
          </div>
        </div>
      </template>

      <SettingsIgnoreListSubpage
        v-else
        :mode="generalSubpage"
        :blocklist="blocklist"
        :watch-entries="saveWatchBlacklist"
        :busy="saveWatchBlacklistBusy"
        @back="generalSubpage = null"
        @unblock="unblock"
        @add-watch="addWatchBlacklistPattern"
        @remove-watch="removeWatchBlacklistPattern"
        @reset-watch="resetWatchBlacklist"
      />
    </div>

    <div v-else-if="tab === 'network'" class="section">
      <h3>网络</h3>
      <div class="net-form-grid">
        <div class="net-form-row">
          <span class="net-form-label">代理配置</span>
          <div class="net-form-ctrl">
            <div class="unit-switch">
              <button
                type="button"
                :class="{ active: proxyMode === 'manual' }"
                @click="proxyMode = 'manual'"
              >
                手动端口
              </button>
              <button
                type="button"
                :class="{ active: proxyMode === 'system' }"
                @click="proxyMode = 'system'"
              >
                跟随系统代理
              </button>
            </div>
            <input
              v-model="proxyAddr"
              type="text"
              class="net-proxy-input"
              :disabled="proxyMode === 'system'"
              placeholder="127.0.0.1:7897"
            />
            <span class="faint">
              {{
                proxyMode === "manual"
                  ? "默认 127.0.0.1:7897；用于在线元数据与媒体资源请求"
                  : "自动调用系统现有代理（适用于已开启 VPN 软件但未开 TUN 模式的环境）"
              }}
            </span>
          </div>
        </div>

        <div class="net-form-row">
          <span class="net-form-label">下载视频资源到本地</span>
          <div class="net-form-ctrl">
            <label class="net-switch">
              <input
                type="checkbox"
                :checked="downloadVideo"
                :disabled="networkSaving"
                @change="onDownloadVideoChange"
              />
              <span class="net-slider" />
            </label>
            <span class="faint">
              {{
                downloadVideo
                  ? "已开启：获取元数据时将视频下载到 SakuMeta，同时保留外链作为本地损坏时的兜底"
                  : "当前关闭（默认）：仅存储视频外链并在详情页内嵌播放"
              }}
            </span>
          </div>
        </div>

        <div class="net-form-row">
          <span class="net-form-label">允许自签证书（兼容加速器）</span>
          <div class="net-form-ctrl">
            <label class="net-switch">
              <input
                type="checkbox"
                :checked="allowInsecureTls"
                :disabled="networkSaving"
                @change="onAllowInsecureTlsChange"
              />
              <span class="net-slider" />
            </label>
            <span class="faint">
              {{
                allowInsecureTls
                  ? "已开启：爬虫请求将接受自签证书（SteamTools 等加速器会替换 HTTPS 证书）。仅影响元数据抓取，不影响其他网络行为。"
                  : "当前关闭（默认）。若开启 SteamTools 等加速器后抓取报 TLS 证书错误，再打开此项。"
              }}
            </span>
          </div>
        </div>

        <div class="save-action-row">
          <button
            class="primary"
            :disabled="networkSaving || !proxyDirty"
            @click="saveNetwork"
          >
            {{ networkSaving ? "保存中..." : "保存代理配置" }}
          </button>
          <span v-if="proxyDirty" class="dirty-hint">有未保存修改</span>
        </div>
      </div>
    </div>

    <div v-else-if="tab === 'repos'">
      <!-- v2：缓存池 -->
      <div class="section cache-section">
        <h3>缓存管理</h3>
        <div class="cache-row">
          <div class="cache-ring">
            <svg viewBox="0 0 36 36">
              <circle cx="18" cy="18" r="15.915" class="ring-bg" />
              <circle
                cx="18"
                cy="18"
                r="15.915"
                class="ring-fg"
                :style="{ strokeDasharray: cachePct + ' 100' }"
              />
            </svg>
            <div class="ring-text">{{ cachePct.toFixed(0) }}%</div>
          </div>
          <div class="cache-info">
            <div class="cache-line">
              已用 {{ formatBytes(cacheUsage?.used_bytes ?? 0) }} /
              {{ formatBytes(cacheUsage?.quota_bytes ?? 0) }}
            </div>
            <div class="faint">剩余配额 {{ formatBytes(cacheUsage?.free_bytes ?? 0) }}</div>
            <div class="faint">
              盘剩余 {{ formatBytes(cacheUsage?.disk_free_bytes ?? 0) }} · 安全线
              {{ formatBytes(cacheUsage?.safety_bytes ?? 0) }} · 可用
              {{ formatBytes(cacheUsage?.available_bytes ?? 0) }}
            </div>
          </div>
        </div>

        <div class="field">
          <label>缓存池路径</label>
          <div class="path-input-row">
            <input
              v-model="cacheRoot"
              :disabled="cachePathLocked"
              placeholder="例如 D:\SakuCache"
            />
            <button
              type="button"
              class="sm"
              :disabled="cachePathLocked"
              @click="browseCacheRoot"
            >
              浏览…
            </button>
          </div>
          <div v-if="cachePathLocked" class="faint">
            已有缓存或搬运任务，路径已锁定；请先清空缓存池再修改
          </div>
        </div>

        <div class="field">
          <label>容量</label>
          <div class="quota-row">
            <input
              v-model.number="cacheQuotaValue"
              type="number"
              min="1"
              step="1"
            />
            <div class="unit-switch">
              <button type="button" :class="{ active: cacheUnit === 'GB' }" @click="cacheUnit = 'GB'">GB</button>
              <button type="button" :class="{ active: cacheUnit === 'MB' }" @click="cacheUnit = 'MB'">MB</button>
            </div>
          </div>
          <div class="faint">
            默认 10 GB；缩容不低于已用，扩容后盘上至少留出盘总容量 10% 的余量
          </div>
          <div class="faint" v-if="quotaRange">
            可设范围：{{ formatBytes(quotaRange.min) }} ~ {{ formatBytes(quotaRange.max) }}
            <span v-if="quotaInvalid" class="error-text">（当前输入超出范围）</span>
          </div>
        </div>

        <div class="save-action-row">
          <button class="primary" :disabled="quotaInvalid || !cacheDirty" @click="saveCache">
            保存缓存池配置
          </button>
          <span v-if="cacheDirty && !quotaInvalid" class="dirty-hint">有未保存修改</span>
        </div>
      </div>

      <!-- 下栏：仓库路径（右上角极简扫描状态 + 仅扫描中展开进度条） -->
      <div class="section">
        <div class="repo-sec-head">
          <h3>仓库路径</h3>
          <span
            class="scan-status-pill"
            :class="paused ? 'paused' : progress ? 'running' : 'idle'"
            :title="progress ? progress.current || '扫描中' : '当前没有正在进行的扫描'"
          >
            <span class="scan-dot" />
            <template v-if="paused">已暂停 {{ pct }}%</template>
            <template v-else-if="progress">扫描中 {{ pct }}%</template>
            <template v-else>空闲</template>
          </span>
        </div>

        <div v-if="progress" class="progress-area">
          <div class="progress-row">
            <span>{{ progress.done }} / {{ progress.total }}</span>
            <span class="muted">
              {{ progress.scope === "single" ? "单档案重扫" : "已发现 " + progress.found_games + " 个" }}
            </span>
          </div>
          <div class="progress-bar"><i :style="{ width: pct + '%' }"></i></div>
          <div class="faint" style="margin-top: 6px">
            {{ progress.current || "准备中…" }}
          </div>
          <div style="display: flex; gap: 8px; margin-top: 12px">
            <button v-if="!paused" @click="pause">暂停</button>
            <button v-else @click="resume">继续</button>
            <button class="danger" @click="cancel">取消</button>
          </div>
        </div>

        <!-- 可见性告警明细 -->
        <div v-if="lastWarnings && warningTotal > 0" class="warn-box">
          <div class="warn-head">
            <div class="warn-title">上次扫描告警（{{ warningTotal }}）</div>
            <button
              type="button"
              class="warn-close-btn"
              title="收起告警"
              @click="lastWarnings = null"
            >
              <svg
                width="12"
                height="12"
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                stroke-width="2.2"
                stroke-linecap="round"
              >
                <path d="M18 6 6 18M6 6l12 12" />
              </svg>
            </button>
          </div>
          <div v-if="lastWarnings.root_loose_files" class="warn-line">
            · 仓库根目录下有 {{ lastWarnings.root_loose_files }} 个散落文件未被识别（请放入子目录）
          </div>
          <div v-if="lastWarnings.truncated_with_version_dirs" class="warn-line">
            · {{ lastWarnings.truncated_with_version_dirs }} 个目录因自身含直属 .exe 或压缩包被截断，其子目录未参与版本识别
          </div>
          <div v-if="lastWarnings.enum_failed" class="warn-line">
            · {{ lastWarnings.enum_failed }} 个目录枚举失败（权限 / 长路径 / 网络）
          </div>
          <div v-if="lastWarnings.anchor_failed" class="warn-line">
            · {{ lastWarnings.anchor_failed }} 个版本的 .SakuAnchor.json 写入失败（仓库只读 / 网络异常 / 权限），
            该版本将退回仓库定位方式寻找路径
          </div>
        </div>

        <div v-for="r in repos" :key="r.id" class="repo-item">
          <div class="repo-head">
            <div>
              <span class="tag" :class="r.is_offline ? 'off' : 'ok'">
                {{ r.is_offline ? "离线" : "已配置" }}
              </span>
              <button
                v-if="r.missing_count + r.missing_resolved_count > 0"
                type="button"
                class="missing-pill"
                :class="{ resolved: r.missing_count === 0 }"
                title="查看并管理已失效的游戏文件夹记录"
                @click="missingDialogRepo = { id: r.id, name: r.name }"
              >
                {{
                  r.missing_count > 0
                    ? `失效 ${r.missing_count}`
                    : `已找回 ${r.missing_resolved_count}`
                }}
              </button>
              <span class="muted" style="margin-left: 8px">{{ r.name }}</span>
              <!-- v0.7.0：仓库类型标识 -->
              <span
                class="tag"
                :class="r.storage_type === 'ssd' ? 'ok' : ''"
                style="margin-left: 6px"
                :title="
                  r.storage_type === 'ssd'
                    ? '本机 SSD：原地直玩，不占用缓存池'
                    : 'HDD：先搬运到缓存池再启动'
                "
              >
                {{ r.storage_type === "ssd" ? "本机 SSD" : "HDD" }}
              </span>
            </div>
            <div style="display: flex; gap: 6px">
              <button :disabled="scanning || busy" @click="scan(r)">扫描</button>
              <button @click="checkRepo(r)">检测</button>
              <button :disabled="scanning || busy" @click="startEdit(r)">
                {{ editingRepoId === r.id ? "收起编辑" : "编辑" }}
              </button>
              <button class="danger" :disabled="scanning" @click="removeRepo(r)">删除</button>
            </div>
          </div>
          <div class="repo-path">
            <button
              v-if="repoRootPath(r)"
              type="button"
              class="path-link mono"
              title="点击在文件管理器中打开仓库根目录"
              @click="openRepoRoot(r)"
            >
              {{ repoRootPath(r) }}
            </button>
            <span v-else class="faint">未配置路径</span>
            <span v-if="repoRootPath(r) && !r.resolved_path" class="faint">（未检测）</span>
            <div v-if="r.locators.length > 0" class="repo-locators mono">
              {{ r.locators.map((l) => l.path_template).join("  |  ") }}
            </div>
          </div>
          <div class="faint" style="margin-top: 4px">
            上次扫描：{{ fmtTime(r.last_scan_at) }}
          </div>

          <div v-if="editingRepoId === r.id" class="repo-inline-editor">
            <RepositoryForm
              :form="form"
              editing
              :default-name-placeholder="
                form.drive ? `留空默认显示 ${form.drive}` : '可选，留空默认显示盘符路径'
              "
              @submit="submitRepo"
              @cancel="resetRepoForm"
              @browse-drive="browseRepoDrive"
            />
          </div>
        </div>

        <div v-if="repos.length === 0" class="faint" style="padding: 12px 0">
          还没有配置仓库路径
        </div>

        <button
          class="primary"
          style="margin-top: 6px"
          @click="toggleCreateForm"
        >
          {{ showCreateForm ? "收起" : "添加路径" }}
        </button>

        <div v-if="showCreateForm" class="repo-item" style="margin-top: 12px">
          <RepositoryForm
            :form="form"
            :default-name-placeholder="
              form.drive ? `留空默认显示 ${form.drive}` : '可选，留空默认显示盘符路径'
            "
            @submit="submitRepo"
            @cancel="resetRepoForm"
            @browse-drive="browseRepoDrive"
          />
        </div>
      </div>
    </div>

    <div v-else-if="tab === 'plugins'">
      <div class="section">
        <div class="sec-head">
          <div>
            <h3 class="sec-title">扩展插槽</h3>
            <p class="sec-desc">
              插件放入 <code>SakuPlugin/</code> 后可提供额外词表与数据源；数据源通过 Python
              短进程 JSON CLI 执行，仅在搜索 / 抓取时临时拉起。静态词表类扩展不依赖 Python。
            </p>
          </div>
          <div class="sec-actions">
            <button type="button" class="sm" @click="openPluginDir">打开插件目录</button>
            <button type="button" class="sm primary" :disabled="pluginBusy" @click="rescanPlugins">
              {{ pluginBusy ? "扫描中..." : "重新扫描" }}
            </button>
          </div>
        </div>

        <div class="env-card" :class="{ warn: !pluginPython?.available }">
          <div class="env-top">
            <div class="env-status">
              <span class="dot" :class="pluginPython?.available ? 'ok' : 'warn'" />
              <div>
                <div>
                  {{
                    pluginPython?.available
                      ? `Python ${pluginPython.version} · ${
                          pluginPython.custom
                            ? "自定义路径"
                            : `系统默认（${pluginPython.program}）`
                        }`
                      : "未检测到 Python"
                  }}
                </div>
                <div class="env-sub">
                  {{
                    pluginPython?.available
                      ? "插件数据源通过短进程 JSON CLI 执行，仅在搜索或抓取时临时拉起"
                      : "静态词表类扩展仍可使用；需要 Python 才能使用插件数据源。可在下方指定解释器路径。"
                  }}
                </div>
              </div>
            </div>
            <button type="button" class="sm" @click="customPyOpen = !customPyOpen">
              {{ customPyOpen ? "收起" : "自定义路径" }}
            </button>
          </div>
          <div class="env-custom" :class="{ open: customPyOpen }">
            <input
              v-model="customPyValue"
              class="mono"
              type="text"
              placeholder="例如 C:\Python311\python.exe；留空恢复自动探测"
            />
            <button type="button" class="sm primary" @click="applyCustomPython">应用</button>
          </div>
        </div>

        <div class="summary-strip">
          <span>已启用 <b>{{ pluginSummary.enabled }}</b> / {{ plugins.length }} 个插件</span>
          <span>数据源 <b>{{ pluginSummary.sources }}</b> 个</span>
          <span>词表扩展 <b>+{{ pluginSummary.tags }}</b> 条</span>
        </div>

        <div class="plugin-list">
          <div
            v-for="p in plugins"
            :key="p.id"
            class="plugin-card"
            :class="p.enabled ? 'enabled' : 'disabled'"
          >
            <div class="plugin-main">
              <div class="plugin-info">
                <div class="plugin-title-row">
                  <span class="plugin-name">{{ p.name }}</span>
                  <span v-if="p.version" class="plugin-ver">v{{ p.version }}</span>
                  <span class="plugin-id mono">{{ p.id }}</span>
                  <span v-if="!p.enabled" class="cap-badge">已禁用</span>
                  <span v-if="p.error" class="cap-badge err" :title="p.error">加载失败</span>
                </div>
                <div class="plugin-desc">{{ p.error ?? p.description ?? "（无简介）" }}</div>
                <div class="cap-row">
                  <span v-if="p.providers.length" class="cap-badge src">
                    数据源：{{ p.providers.map((x) => x.label).join(" / ") }}
                  </span>
                  <span v-if="p.catalog" class="cap-badge cat">
                    词表扩展 +{{ p.catalog.tags }}
                  </span>
                  <span v-if="p.launchers?.length" class="cap-badge launch" title="可在「编辑档案 → 插件配置」中勾选">
                    启动器 ×{{ p.launchers.length }}
                  </span>
                  <span
                    v-if="p.saveDetectors?.length"
                    class="cap-badge"
                    title="用于游戏退出交叉验证与用户路径自动探测"
                  >
                    存档探测 ×{{ p.saveDetectors.length }}
                  </span>
                  <span v-if="p.catalog?.badge" class="cap-badge">{{ p.catalog.badge }}</span>
                </div>
              </div>
              <div class="plugin-right">
                <label
                  class="net-switch"
                  :title="p.enabled ? '点击禁用' : '点击启用'"
                >
                  <input
                    type="checkbox"
                    :checked="p.enabled"
                    :disabled="pluginBusy || Boolean(p.error)"
                    @change="togglePlugin(p)"
                  />
                  <span class="net-slider" />
                </label>
                <div class="plugin-tools">
                  <button
                    v-if="p.settingsSchema.length"
                    type="button"
                    class="xs"
                    @click="togglePluginDrawer(p, 'config')"
                  >
                    {{ openDrawer[p.id] === "config" ? "收起配置" : "配置" }}
                  </button>
                  <button type="button" class="xs" @click="togglePluginDrawer(p, 'log')">
                    {{ openDrawer[p.id] === "log" ? "收起日志" : "日志" }}
                  </button>
                </div>
              </div>
            </div>

            <!-- 配置抽屉：按 settings_schema 动态渲染 -->
            <div v-if="openDrawer[p.id] === 'config'" class="plugin-drawer open">
              <div class="schema-grid">
                <div
                  v-for="field in p.settingsSchema"
                  :key="field.key"
                  class="schema-field"
                  :class="{ full: field.type === 'boolean' || field.type === 'select' }"
                >
                  <div v-if="field.type === 'boolean'" class="bool-row">
                    <span>{{ field.label }}</span>
                    <label class="net-switch">
                      <input
                        type="checkbox"
                        :checked="Boolean(configValue(p, field.key))"
                        @change="setConfigValue(p, field.key, !configValue(p, field.key))"
                      />
                      <span class="net-slider" />
                    </label>
                  </div>
                  <template v-else-if="field.type === 'select'">
                    <label class="schema-label">{{ field.label }}</label>
                    <select
                      :value="String(configValue(p, field.key) ?? '')"
                      @change="
                        setConfigValue(
                          p,
                          field.key,
                          ($event.target as HTMLSelectElement).value,
                        )
                      "
                    >
                      <option
                        v-for="opt in field.options ?? []"
                        :key="opt.value"
                        :value="opt.value"
                      >
                        {{ opt.label || opt.value }}
                      </option>
                    </select>
                  </template>
                  <template v-else>
                    <label class="schema-label">{{ field.label }}</label>
                    <div class="pwd-wrap">
                      <input
                        class="mono"
                        :type="
                          field.type === 'password' && !pwdVisible[p.id + ':' + field.key]
                            ? 'password'
                            : 'text'
                        "
                        :placeholder="field.placeholder ?? ''"
                        :value="String(configValue(p, field.key) ?? '')"
                        @input="
                          setConfigValue(
                            p,
                            field.key,
                            ($event.target as HTMLInputElement).value,
                          )
                        "
                      />
                      <!-- v0.7.0 v2：file 设置项支持「浏览…」回填绝对路径 -->
                      <button
                        v-if="field.type === 'file'"
                        type="button"
                        class="xs"
                        :title="
                          field.file_filters?.length
                            ? `选择文件（${field.file_filters.join(' / ')}）`
                            : '选择文件'
                        "
                        @click="browsePluginFile(p, field)"
                      >
                        浏览…
                      </button>
                      <button
                        v-if="field.type === 'password'"
                        type="button"
                        class="xs"
                        @click="
                          pwdVisible[p.id + ':' + field.key] =
                            !pwdVisible[p.id + ':' + field.key]
                        "
                      >
                        {{ pwdVisible[p.id + ":" + field.key] ? "隐藏" : "显示" }}
                      </button>
                    </div>
                  </template>
                </div>
              </div>
              <div class="drawer-foot">
                <span class="drawer-hint">
                  配置仅保存在本机数据库 settings 表，调用插件时通过 stdin 透传
                </span>
                <button type="button" class="xs primary" @click="savePluginConfig(p)">
                  保存插件配置
                </button>
              </div>
            </div>

            <!-- 日志抽屉 -->
            <div v-if="openDrawer[p.id] === 'log'" class="plugin-drawer open">
              <div class="log-box">{{ pluginLogs[p.id] || "暂无执行记录" }}</div>
            </div>
          </div>

          <div v-if="plugins.length === 0" class="faint" style="padding: 8px 2px">
            未发现插件：将插件文件夹放入 SakuPlugin/ 后点击「重新扫描」。
          </div>
        </div>
      </div>
    </div>

    <div v-else>
      <div class="section">
        <h3>关于</h3>
        <div class="kv">
          <dt>版本号</dt>
          <dd>{{ version }}</dd>
          <dt>更新检查</dt>
          <dd>
            <div class="update-check-row">
              <button type="button" class="sm" :disabled="updateChecking" @click="checkAppUpdate">
                {{ updateChecking ? "检查中…" : "检查更新" }}
              </button>
              <span v-if="updateResult" class="update-check-result">
                <template v-if="updateResult.has_update">
                  发现新版本 v{{ updateResult.latest_version }}，
                  <button type="button" class="path-link" @click="openReleasePage">
                    前往下载
                  </button>
                </template>
                <template v-else>已是最新版本（v{{ updateResult.current_version }}）</template>
              </span>
              <span v-else-if="updateError" class="update-check-error" :title="updateError">
                {{ updateError }}
              </span>
            </div>
          </dd>
          <dt>SakuGame 数据库路径</dt>
          <dd>
            <div class="row-gap" style="flex-wrap: wrap;">
              <button
                v-if="appPaths"
                type="button"
                class="path-link mono"
                title="点击在文件管理器中打开并定位该文件"
                @click="openAppPath('db_path', true)"
              >
                {{ appPaths.db_path }}
              </button>
              <span v-else class="faint">获取中…</span>
              <button
                type="button"
                class="sm"
                :disabled="backingUpDb"
                title="使用 SQLite VACUUM INTO 导出完整干净的单文件备份（运行中安全可用）"
                @click="exportDbBackup"
              >
                {{ backingUpDb ? "导出中…" : "导出安全备份" }}
              </button>
            </div>
          </dd>
          <dt>SakuGame 插件库路径</dt>
          <dd>
            <button
              v-if="appPaths"
              type="button"
              class="path-link mono"
              title="点击在文件管理器中打开插件库目录"
              @click="openAppPath('plugin_dir', false)"
            >
              {{ appPaths.plugin_dir }}
            </button>
            <span v-else class="faint">获取中…</span>
          </dd>
          <dt>SakuGame 运行日志路径</dt>
          <dd>
            <button
              v-if="appPaths"
              type="button"
              class="path-link mono"
              title="点击在文件管理器中打开运行日志目录"
              @click="openAppPath('log_dir', false)"
            >
              {{ appPaths.log_dir }}
            </button>
            <span v-else class="faint">获取中…</span>
          </dd>
          <dt>SakuGame 本地元数据路径</dt>
          <dd>
            <button
              v-if="appPaths"
              type="button"
              class="path-link mono"
              title="点击在文件管理器中打开本地元数据目录"
              @click="openAppPath('meta_dir', false)"
            >
              {{ appPaths.meta_dir }}
            </button>
            <span v-else class="faint">获取中…</span>
          </dd>
          <dt>问题反馈</dt>
          <dd>
            <div class="update-check-row">
              <button type="button" class="sm" @click="openIssuesPage">
                前往 GitHub Issues 提交反馈
              </button>
              <span class="faint">反馈时建议附上版本号与 SakuLog 当日日志</span>
            </div>
          </dd>
        </div>
      </div>
    </div>

    <MissingGamesDialog
      v-if="missingDialogRepo"
      :repo-id="missingDialogRepo.id"
      :repo-name="missingDialogRepo.name"
      @close="missingDialogRepo = null"
      @changed="loadRepos"
      @toast="(text, err) => emit('toast', text, err)"
    />
  </div>
</template>

<style scoped>
/* v0.7.0 v2：关于页「更新检查」行 */
.update-check-row {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 10px;
}

.update-check-result {
  font-size: 12px;
  color: var(--text-dim);
}

.update-check-error {
  font-size: 12px;
  color: var(--danger);
  max-width: 460px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
</style>
