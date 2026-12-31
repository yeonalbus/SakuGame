<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { convertFileSrc } from "@tauri-apps/api/core";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { api, errorText, formatBytes } from "../api";
import { askConfirm } from "../confirm";
import { renderNoteBody, renderNoteHeading } from "../noteMarkdown";
import LanguageMultiSelect from "./LanguageMultiSelect.vue";
import MarkdownSubsetCard from "./MarkdownSubsetCard.vue";
import ImportImageUrlDialog from "./ImportImageUrlDialog.vue";
import catalog from "../../shared/catalog/catalog.json";
import type {
  ActiveGroupInfo,
  AlterSummary,
  CollectionRow,
  DetectedUserPathCandidate,
  ExecutableRow,
  ExeCandidate,
  GameCustomLink,
  GameDetail,
  GameDirectLinks,
  GameMetadataPatch,
  GameVersionRow,
  LauncherInfo,
  LaunchMode,
  MetadataDetailSection,
  PlayStatus,
  UserPathProbeResult,
  VersionState,
} from "../types";

const props = defineProps<{
  open: boolean;
  detail: GameDetail;
  /** 打开时优先定位的版本（缺省用库里选中的版本） */
  focusVersionId?: number | null;
  /** v0.5.0：全部收藏夹（「所属收藏夹」勾选候选） */
  collections?: CollectionRow[];
  /** v0.7.0 v2：打开时默认停留的页签（详情页「调整启动方式」直达插件配置） */
  initialTab?: MetaTab;
  /** 打开「档案正文」时默认停留的子页签 */
  initialDetailSub?: "detail" | "changelog" | "notes" | "links";
}>();

const emit = defineEmits<{
  close: [];
  saved: [message: string];
  refresh: [];
  toast: [text: string, error?: boolean];
  /** v0.5.0：收藏归属保存成功（App 走 reloadCollections 轻量刷新） */
  collectionsChanged: [];
}>();

// ---------------------------------------------------------------------------
// 类型
// ---------------------------------------------------------------------------

interface VerDraft {
  name: string;
  note: string;
  userPath: string;
  exeId: number | null;
  /** v0.5.0：游玩次数（字符串草稿，保存时校验非负整数） */
  playCount: string;
  /** v0.5.0：游玩时长三件套（时 / 分 / 秒） */
  playHours: string;
  playMins: string;
  playSecs: string;
  /** 是否由用户手动编辑过游玩次数或时长（防止后台刷新后旧草稿覆盖新统计） */
  playStatsTouched: boolean;
  /** v0.6.0 v2：版本语言（多选；空数组 = 未配置语言） */
  langs: string[];
  /** v0.7.0 v2：版本启动方式（direct 原生直启 / steam 内置 Steam / plugins 插件启动器链） */
  launchMode: LaunchMode;
  /** v0.7.0 v2：插件启动器组合（`<plugin_id>:<launcher_id>` 列表） */
  launcherIds: string[];
  /** v0.7.0 v2：Steam AppID（空串 = 留空保存，启动时回退元数据 workno） */
  steamAppid: string;
}

interface NewVersionDraft {
  name: string;
  relPath: string;
  exes: ExeCandidate[];
  selected: string | null;
  scanning: boolean;
  /** v0.6.0 v2：新建版本时一并落库的语言 */
  langs: string[];
}

interface DetailImageDraft {
  url: string;
  localPath: string | null;
}

interface DetailSectionDraft {
  heading: string;
  body: string;
  images: DetailImageDraft[];
  open: boolean;
  /** v0.6.0 v3：该段是否启用 Markdown 渲染（仅「我的随笔」可用；「详情介绍」恒为 false） */
  markdown: boolean;
  /** v0.6.0 v3：编辑态（true = 输入框；false = 渲染态）；折叠时强制 false */
  editing: boolean;
}

interface ChangelogDraft {
  version: string;
  date: string;
  body: string;
  markdown: boolean;
  images: DetailImageDraft[];
  open: boolean;
  editing: boolean;
}

interface MetaForm {
  workno: string;
  title: string;
  workType: string;
  ageCategory: string;
  seriesName: string;
  makerName: string;
  makerId: string;
  releaseDate: string;
  rating: string;
  tags: string[];
  illust: string;
  scenario: string;
  voice: string;
  music: string;
  details: DetailSectionDraft[];
  changelog: ChangelogDraft[];
  coverLocal: string | null;
  coverUrl: string | null;
  samples: DetailImageDraft[];
}

type MetaTab = "version" | "basic" | "details" | "media" | "plugins";

const IMAGE_EXTS = ["jpg", "jpeg", "png", "webp", "gif", "bmp"];

// ---------------------------------------------------------------------------
// 状态
// ---------------------------------------------------------------------------

const activeMtab = ref<MetaTab>("version");
const detailSub = ref<"detail" | "changelog" | "notes" | "links">("detail");

/** 直达链接（自动条目只读预览 + 自定义网址编辑） */
const directLinksData = ref<GameDirectLinks | null>(null);
const linksDraft = ref<GameCustomLink[]>([]);
const linksSnapshot = ref("[]");

function serializeLinks(list: GameCustomLink[]): string {
  return JSON.stringify(list.map((it) => ({ name: it.name, url: it.url })));
}

const linksDirty = computed(() => serializeLinks(linksDraft.value) !== linksSnapshot.value);

/** 用户评分独立草稿（存 games.user_rating，不触碰元数据记录） */
const userRatingDraft = ref("");
const userRatingSnapshot = ref("");
const userRatingDirty = computed(
  () => userRatingDraft.value.trim() !== userRatingSnapshot.value.trim(),
);

function resetUserRatingDraft() {
  const val =
    props.detail.user_rating === null || props.detail.user_rating === undefined
      ? ""
      : String(props.detail.user_rating);
  userRatingDraft.value = val;
  userRatingSnapshot.value = val;
}

async function loadDirectLinks() {
  try {
    const res = await api.getGameDirectLinks(props.detail.id);
    directLinksData.value = res;
    linksDraft.value = res.custom_links.map((it) => ({ ...it }));
    linksSnapshot.value = serializeLinks(linksDraft.value);
  } catch {
    directLinksData.value = null;
    linksDraft.value = [];
    linksSnapshot.value = "[]";
  }
}

function addCustomLinkRow() {
  linksDraft.value.push({ name: "", url: "" });
}

function removeCustomLinkRow(idx: number) {
  linksDraft.value.splice(idx, 1);
}

/**
 * v0.6.0 v2：我的随笔（独立于 metaDraft 存储与保存）。
 * 与「详情介绍」共用同一套分段手风琴模板，但走 `update_game_user_notes` 独立落库，
 * 因此未下载过元数据的档案也能写，且重新下载元数据不会覆盖。
 */
const notesDraft = ref<DetailSectionDraft[]>([]);
const notesSnapshot = ref("");

const drafts = ref<Record<number, VerDraft>>({});
const activeKey = ref("");
const newDraft = ref<NewVersionDraft | null>(null);
const saving = ref(false);

/**
 * v0.6.0 v2：全局自定义语言词表。
 * 由弹窗统一加载并传给两个多选实例，保证「现有版本」与「新建草稿」始终同一份。
 */
const customLanguages = ref<string[]>([]);

const states = ref<Record<number, VersionState>>({});
const alters = ref<Record<number, AlterSummary>>({});
const probeOpen = ref(false);
const probeBusy = ref(false);
const probeResult = ref<UserPathProbeResult | null>(null);

const deepOpen = ref(false);
const deepCandidates = ref<ExeCandidate[]>([]);
const deepBusy = ref(false);

/** 手动指定抽屉（0.3.0：启动项可以是任意扩展名的版本目录内文件） */
const manualOpen = ref(false);
const manualPath = ref("");
const manualError = ref("");
const manualOk = ref("");
const exeBusy = ref(false);

/** 草稿态的手动指定输入 */
const draftManualPath = ref("");

const metaDraft = ref<MetaForm>(emptyMetaForm());
const metaBasicSnapshot = ref("");
const metaHeavySnapshot = ref("");

const versions = computed(() => props.detail.versions);

/** v0.7.0：所属仓库为 SSD（原地直玩）——缓存池相关配置与文案全部隐藏 */
const isSsdRepo = computed(() => props.detail.repo_storage_type === "ssd");

const activeVersion = computed<GameVersionRow | null>(() => {
  if (!activeKey.value.startsWith("v:")) return null;
  const id = Number(activeKey.value.slice(2));
  return versions.value.find((v) => v.id === id) ?? null;
});

const activeDraft = computed<VerDraft | null>(() =>
  activeVersion.value ? (drafts.value[activeVersion.value.id] ?? null) : null,
);

const activeAlter = computed<AlterSummary | undefined>(() =>
  activeVersion.value ? alters.value[activeVersion.value.id] : undefined,
);

const selectOptions = computed(() =>
  versions.value.map((v) => ({
    key: `v:${v.id}`,
    label: `${v.display_name}（${positionLabel(v)}）`,
  })),
);

// ---------------------------------------------------------------------------
// v0.5.0：游玩次数 / 游玩时长（草稿 + 校验 + 运行中锁定）
// ---------------------------------------------------------------------------

/** 秒 → 时 / 分 / 秒（草稿字符串） */
function splitPlayDuration(total: number): { h: string; m: string; s: string } {
  const secs = Math.max(0, Math.floor(total || 0));
  return {
    h: String(Math.floor(secs / 3600)),
    m: String(Math.floor((secs % 3600) / 60)),
    s: String(secs % 60),
  };
}

/** 将版本最新游玩次数与时长写入草稿 */
function applyPlayStatsToDraft(d: VerDraft, v: GameVersionRow) {
  const split = splitPlayDuration(v.play_duration_secs);
  d.playCount = String(v.play_count ?? 0);
  d.playHours = split.h;
  d.playMins = split.m;
  d.playSecs = split.s;
}

/** 版本行 → 草稿（名称 / 备注 / 用户路径 / 启动项 / 游玩统计 / 语言 / 启动方式） */
function buildVerDraft(v: GameVersionRow): VerDraft {
  const d = splitPlayDuration(v.play_duration_secs);
  return {
    name: v.display_name,
    note: v.note ?? "",
    userPath: v.user_path ?? "",
    exeId: v.executables.find((e) => e.is_selected)?.id ?? null,
    playCount: String(v.play_count ?? 0),
    playHours: d.h,
    playMins: d.m,
    playSecs: d.s,
    playStatsTouched: false,
    langs: [...(v.languages ?? [])],
    launchMode: v.launch_mode ?? "direct",
    launcherIds: [...(v.launcher_ids ?? [])],
    steamAppid: v.steam_appid ?? "",
  };
}

/** 非负整数解析：空值按 0；负数 / 小数 / 字母等非法输入返回 null */
function parseNonNegInt(raw: string): number | null {
  const s = raw.trim();
  if (!s) return 0;
  if (!/^\d+$/.test(s)) return null;
  const n = Number(s);
  return Number.isSafeInteger(n) ? n : null;
}

/** 校验游玩数据草稿：非法时返回错误文案，合法时返回 (次数, 秒) */
function playStatsOf(d: VerDraft): { count: number; secs: number } | { error: string } {
  const count = parseNonNegInt(d.playCount);
  const h = parseNonNegInt(d.playHours);
  const m = parseNonNegInt(d.playMins);
  const s = parseNonNegInt(d.playSecs);
  if (count === null || h === null || m === null || s === null) {
    return { error: "游玩次数与时 / 分 / 秒必须为非负整数" };
  }
  if (m >= 60 || s >= 60) {
    return { error: "游玩时长的分 / 秒需小于 60（时无上限）" };
  }
  return { count, secs: h * 3600 + m * 60 + s };
}

/** 单个版本的游玩状态（后端会话未建立即 idle） */
function playStatusOfVersion(v: GameVersionRow): PlayStatus {
  return states.value[v.id]?.play_status ?? "idle";
}

/** 当前版本是否处于「启动中 / 游玩中」（此时禁用游玩数据编辑） */
const activePlayStatus = computed<PlayStatus>(() => {
  const v = activeVersion.value;
  return v ? playStatusOfVersion(v) : "idle";
});
const playEditLocked = computed(() => activePlayStatus.value !== "idle");
const playEditLockHint = computed(() =>
  activePlayStatus.value === "playing" ? "游玩中不可编辑" : "启动中不可编辑",
);

const versionDirty = computed(() => {
  if (newDraft.value) return true;
  for (const v of versions.value) {
    const d = drafts.value[v.id];
    if (!d) continue;
    if (d.name.trim() !== v.display_name) return true;
    if ((d.note.trim() || null) !== (v.note ?? null)) return true;
    if (d.userPath.trim() !== (v.user_path ?? "")) return true;
    if (langKey(d.langs) !== langKey(v.languages)) return true;
    if (d.launchMode !== (v.launch_mode ?? "direct")) return true;
    if (launcherKey(d.launcherIds) !== launcherKey(v.launcher_ids)) return true;
    if (d.launchMode === "steam" && (d.steamAppid.trim() || null) !== (v.steam_appid ?? null)) {
      return true;
    }
    const cur = v.executables.find((e) => e.is_selected)?.id ?? null;
    if (d.exeId !== null && d.exeId !== cur) return true;
    // 启动中 / 游玩中：统计由后台计时接管，草稿差异不算脏（也禁止保存）；仅当用户手动编辑过才计入脏标记
    if (d.playStatsTouched && playStatusOfVersion(v) === "idle") {
      const stats = playStatsOf(d);
      if ("error" in stats) return true;
      if (stats.count !== v.play_count || stats.secs !== v.play_duration_secs) return true;
    }
  }
  return false;
});

const metaBasicDirty = computed(
  () => serializeBasicMeta(metaDraft.value) !== metaBasicSnapshot.value,
);
const metaHeavyDirty = computed(
  () => serializeHeavyMeta(metaDraft.value) !== metaHeavySnapshot.value,
);
const metaDirty = computed(() => metaBasicDirty.value || metaHeavyDirty.value);

/** v0.6.0 v2：我的随笔独立脏标记（不并入 metaDirty，保存走独立命令） */
const notesDirty = computed(
  () => serializeSections(notesDraft.value) !== notesSnapshot.value,
);

// ---------------------------------------------------------------------------
// v0.5.0：所属收藏夹（多对多勾选，随「保存更改」一并提交）
// ---------------------------------------------------------------------------

/** 收藏夹候选（props 可缺省） */
const collectionOptions = computed(() => props.collections ?? []);

const collectionDraft = ref<number[]>([]);
const collectionSnapshot = ref<number[]>([]);

const collectionDirty = computed(() => {
  if (collectionDraft.value.length !== collectionSnapshot.value.length) return true;
  const picked = new Set(collectionDraft.value);
  return collectionSnapshot.value.some((id) => !picked.has(id));
});

/** 弹窗打开时从全局收藏夹数据反查当前游戏所属关系（只认有效档案关系） */
function initCollectionsFromProps() {
  const own = collectionOptions.value
    .filter((c) => c.game_ids.includes(props.detail.id))
    .map((c) => c.id);
  collectionDraft.value = [...own];
  collectionSnapshot.value = [...own];
}

function toggleCollection(id: number) {
  const current = collectionDraft.value;
  collectionDraft.value = current.includes(id)
    ? current.filter((item) => item !== id)
    : [...current, id];
}

const dirty = computed(
  () =>
    versionDirty.value ||
    metaDirty.value ||
    collectionDirty.value ||
    notesDirty.value ||
    linksDirty.value ||
    userRatingDirty.value,
);

// ---------------------------------------------------------------------------
// 启动项（0.3.0）
// ---------------------------------------------------------------------------

/** 当前是否停在「新建版本」草稿上（删除 / 放弃按钮与校验都以它为准） */
const isDraftActive = computed(() => activeKey.value === "new" && Boolean(newDraft.value));

const launchItems = computed(() => activeVersion.value?.executables ?? []);

/** 压缩包型版本：仓库里只有压缩包，搬运解压前没有可指定的启动项 */
const launchLocked = computed(() => activeVersion.value?.game_type === "archive");

/** 手动新建、目录内没有直属 .exe 的版本（自动扫描不会识别它） */
const launchNoExe = computed(() => {
  const v = activeVersion.value;
  if (!v || v.source !== "manual") return false;
  return !v.executables.some((e) => extOf(e.file_name) === "exe");
});

/** 编辑态下"当前启动项"（draft 里的选中，保存后才落库） */
const launchSelItem = computed(() => {
  const d = activeDraft.value;
  if (!d) return null;
  return launchItems.value.find((e) => e.id === d.exeId) ?? null;
});

// ---------------------------------------------------------------------------
// v0.7.0 v2：版本启动方式与插件包装（第 5 页签「插件配置」）
// ---------------------------------------------------------------------------

/** 已启用插件提供的启动器（空 = 未安装任何启动器插件） */
const launchers = ref<LauncherInfo[]>([]);

async function loadLaunchers() {
  try {
    launchers.value = await api.listActiveLaunchers();
  } catch {
    launchers.value = [];
  }
}

/** 压缩包型版本：搬运解压前不可配置启动方式与插件包装 */
const launchCfgLocked = computed(() => launchLocked.value);

/** 启动器分层徽章文案（协议 §3.1） */
function layerLabel(layer: string): string {
  if (layer === "env") return "环境层 · 外";
  if (layer === "hook") return "注入层 · 内";
  return "独立模式 · 互斥";
}

/** 启动器展示信息（插件被禁用 / 已卸载时返回 null，链路预览里会显性提示失效） */
function launcherInfoOf(key: string): LauncherInfo | null {
  return launchers.value.find((l) => l.key === key) ?? null;
}

function launcherChecked(key: string): boolean {
  const d = activeDraft.value;
  return Boolean(d && d.launchMode === "plugins" && d.launcherIds.includes(key));
}

/** 未配置路径（`required_config` 缺项）的启动器禁止勾选 */
function launcherDisabled(l: LauncherInfo): boolean {
  return launchCfgLocked.value || !l.configured;
}

/**
 * 勾选 / 取消勾选启动器（防呆互斥）：
 * - `standalone` 勾选时清空其他项，且其他项勾选时会把 `standalone` 踢掉；
 * - `hook` 层最多 1 个（后勾替换前勾）；
 * - 全部取消后自动回落到原生直启。
 */
function toggleLauncher(l: LauncherInfo) {
  const d = activeDraft.value;
  if (!d || launchCfgLocked.value || !l.configured) return;
  if (launcherChecked(l.key)) {
    d.launcherIds = d.launcherIds.filter((k) => k !== l.key);
    if (d.launcherIds.length === 0) d.launchMode = "direct";
    return;
  }
  d.launchMode = "plugins";
  if (l.layer === "standalone") {
    d.launcherIds = [l.key];
    return;
  }
  const next = d.launcherIds.filter((k) => {
    const def = launcherInfoOf(k);
    if (!def || def.layer === "standalone") return false;
    if (l.layer === "hook" && def.layer === "hook") return false;
    return true;
  });
  next.push(l.key);
  d.launcherIds = next;
}

/** 未配置路径的卡片：提示前往设置页补全（卡片本身已禁用勾选） */
function onLauncherCardClick(l: LauncherInfo) {
  if (launchCfgLocked.value || l.configured) return;
  emit(
    "toast",
    `「${l.label}」尚未配置：${l.missingConfigKeys.join("、")}，请前往「设置 → 扩展插槽」补全`,
    true,
  );
}

/** 内置 Steam 勾选：与所有插件启动器互斥 */
function onSteamToggle(checked: boolean) {
  const d = activeDraft.value;
  if (!d || launchCfgLocked.value) return;
  if (checked) {
    d.launchMode = "steam";
    d.launcherIds = [];
  } else if (d.launchMode === "steam") {
    d.launchMode = "direct";
  }
}

/** 恢复原生直启（清空启动方式与启动器组合） */
function resetLaunchDirect() {
  const d = activeDraft.value;
  if (!d) return;
  d.launchMode = "direct";
  d.launcherIds = [];
}

function gotoVersionTab() {
  activeMtab.value = "version";
}

/** 元数据 workno（Steam 元数据抓取时即 AppID） */
const metadataWorkno = computed(() => (props.detail.metadata?.workno ?? "").trim());

/** Steam AppID 留空时的继承提示 */
const steamAppidHint = computed(() => {
  const d = activeDraft.value;
  if (!d || d.steamAppid.trim()) return "";
  return metadataWorkno.value
    ? `留空将自动继承元数据 AppID：${metadataWorkno.value}`
    : "留空时需已有 Steam 元数据提供 AppID";
});

/** 链路预览节点 */
interface ChainNode {
  text: string;
  kind: "env" | "hook" | "standalone" | "exe" | "plain";
}

/** 实时执行链路预览（env → hook → exe，与后端 `resolve_launcher_chain` 同口径） */
const chainPreview = computed<{ nodes: ChainNode[]; meta: string }>(() => {
  const d = activeDraft.value;
  if (!d || !activeVersion.value) return { nodes: [], meta: "" };
  const exeName = launchSelItem.value?.file_name ?? "游戏启动项";
  if (launchCfgLocked.value) {
    return { nodes: [{ text: "压缩包未就绪（已锁定）", kind: "plain" }], meta: "—" };
  }
  if (d.launchMode === "steam") {
    const appid = d.steamAppid.trim();
    return {
      nodes: [{ text: `steam://rungameid/${appid || "<未填 AppID>"}`, kind: "standalone" }],
      meta: "超时 120s · 按版本目录计时",
    };
  }
  if (d.launchMode !== "plugins" || d.launcherIds.length === 0) {
    return {
      nodes: [{ text: `${exeName}（原生直启）`, kind: "exe" }],
      meta: "超时 45s · 工作目录 exe_dir",
    };
  }
  const infos = d.launcherIds
    .map(launcherInfoOf)
    .filter((x): x is LauncherInfo => Boolean(x));
  if (infos.length === 0) {
    return { nodes: [{ text: "启动器已失效", kind: "plain" }], meta: "请重新勾选启动器" };
  }
  const standalone = infos.find((l) => l.layer === "standalone");
  if (standalone) {
    return {
      nodes: [{ text: `${standalone.label}（独立模式）`, kind: "standalone" }],
      meta: `${standalone.monitorMode === "none" ? "不计时" : `超时 ${standalone.startTimeoutSecs}s`} · 工作目录 ${standalone.cwd}`,
    };
  }
  const envs = infos.filter((l) => l.layer === "env");
  const hooks = infos.filter((l) => l.layer === "hook");
  const ordered = [...envs, ...hooks];
  const nodes: ChainNode[] = ordered.map((l) => ({
    text: l.label,
    kind: l.layer === "env" ? "env" : "hook",
  }));
  nodes.push({ text: exeName, kind: "exe" });
  const timeout = Math.max(45, ...ordered.map((l) => l.startTimeoutSecs || 45));
  const hookToolDir = ordered.find((l) => l.layer === "hook" && l.cwd === "tool_dir");
  const cwd = hookToolDir ? "tool_dir" : ordered[ordered.length - 1]?.cwd || "exe_dir";
  return { nodes, meta: `自动排层 · 超时 ${timeout}s · 工作目录 ${cwd}` };
});

/** 启动器组合比对键（order 无关，仅勾选集合变化才算脏） */
function launcherKey(list: string[] | null | undefined): string {
  return [...(list ?? [])].filter(Boolean).sort().join("\u0001");
}

// ---------------------------------------------------------------------------
// v0.4.0：统一语义词表（公开 5 大组 + R18 6 组；女性向 extra 彻底隐藏）
// Phase C：运行时从 get_active_catalog 读取（core ∪ 已启用插件词表），失败回退内置静态 JSON。
// ---------------------------------------------------------------------------

interface GenreMeta {
  id: string;
  name: string;
  category: string;
  extra: boolean;
  r18: boolean;
  aliases: string[];
}

interface UiGroup {
  key: string;
  label: string;
  r18: boolean;
  badge: string | null;
  items: GenreMeta[];
}

const AGE_OPTIONS: string[] = (catalog.age_categories as { name: string }[]).map((a) => a.name);
const AGE_OPTION_SET = new Set(AGE_OPTIONS);

const WORK_TYPES = (catalog.work_types as { code: string; name: string; is_game: boolean }[]).map(
  (w) => ({ code: w.code, name: w.name, isGame: w.is_game }),
);
const WORK_TYPE_NAMES = new Set(WORK_TYPES.map((w) => w.name));
const GAME_WORK_TYPES = WORK_TYPES.filter((w) => w.isGame);
const OTHER_WORK_TYPES = WORK_TYPES.filter((w) => !w.isGame);

/** 内置静态词表（运行时词表不可用时的兜底） */
const STATIC_GENRES: GenreMeta[] = (
  catalog.genres as {
    id: string;
    name: string;
    category: string;
    scope: string;
    is_extra_zone: boolean;
    aliases: string[];
  }[]
).map((g) => ({
  id: g.id,
  name: g.name,
  category: g.category,
  extra: g.scope === "extra" || g.is_extra_zone,
  r18: g.scope === "r18",
  aliases: g.aliases ?? [],
}));
const STATIC_GROUPS = (catalog as { groups?: { core?: string[]; r18?: string[] } }).groups;
const STATIC_CORE_GROUPS = STATIC_GROUPS?.core ?? [];
const STATIC_R18_GROUPS = STATIC_GROUPS?.r18 ?? [];
const STATIC_R18_SET = new Set(STATIC_R18_GROUPS);

/** 运行时激活词表（含插件词条与分组徽章） */
const activeGroups = ref<ActiveGroupInfo[] | null>(null);

async function loadActiveCatalog() {
  try {
    const data = await api.getActiveCatalog();
    activeGroups.value = data.groups && data.groups.length > 0 ? data.groups : null;
  } catch {
    activeGroups.value = null;
  }
}

function groupsToMeta(groups: ActiveGroupInfo[]): UiGroup[] {
  return groups
    .filter((g) => g.scope !== "extra" && g.tags.length > 0)
    .map((g) => ({
      key: g.key,
      label: g.label,
      r18: g.scope === "r18",
      badge: g.badge ?? null,
      items: g.tags.map((t) => ({
        id: t.id,
        name: t.name,
        category: g.key,
        extra: false,
        r18: g.scope === "r18",
        aliases: t.aliases ?? [],
      })),
    }));
}

const uiGroups = computed<UiGroup[]>(() => {
  const groups = activeGroups.value;
  if (groups && groups.length > 0) return groupsToMeta(groups);
  return [...STATIC_CORE_GROUPS, ...STATIC_R18_GROUPS]
    .map((name) => ({
      key: name,
      label: name,
      r18: STATIC_R18_SET.has(name),
      badge: null,
      items: STATIC_GENRES.filter((g) => !g.extra && g.category === name),
    }))
    .filter((g) => g.items.length > 0);
});

/** 全部可见词条（extra 不进任何可见集合） */
const visibleGenres = computed<GenreMeta[]>(() =>
  uiGroups.value.flatMap((g) => g.items),
);
const genreById = computed(() => new Map(visibleGenres.value.map((g) => [g.id, g])));

const tagSearch = ref("");
const tagOpen = ref(false);
const tagWrapEl = ref<HTMLElement | null>(null);
/** 分组折叠态：默认全部折叠，搜索时强制展开命中组 */
const groupOpen = ref<Record<string, boolean>>({});

const searchHits = computed<Set<string> | null>(() => {
  const q = tagSearch.value.trim().toLowerCase();
  if (!q) return null;
  const hit = new Set<string>();
  for (const g of visibleGenres.value) {
    if (g.name.toLowerCase().includes(q) || g.aliases.some((a) => a.toLowerCase().includes(q))) {
      hit.add(g.id);
    }
  }
  return hit;
});

const tagGroups = computed(() => {
  const hits = searchHits.value;
  if (hits) {
    return [
      {
        key: "search",
        label: `搜索结果（${hits.size}）`,
        r18: false,
        badge: null as string | null,
        items: visibleGenres.value.filter((g) => hits.has(g.id)),
        forcedOpen: true,
      },
    ];
  }
  return uiGroups.value.map((g) => ({ ...g, forcedOpen: false }));
});

function isGroupOpen(key: string, forced: boolean): boolean {
  return forced || Boolean(groupOpen.value[key]);
}

function toggleGroup(key: string) {
  groupOpen.value = { ...groupOpen.value, [key]: !groupOpen.value[key] };
}

const selectedTagSet = computed(() => new Set(metaDraft.value.tags));

const pickedCountByGroup = computed(() => {
  const map = new Map<string, number>();
  const sel = selectedTagSet.value;
  for (const g of tagGroups.value) {
    let n = 0;
    for (const item of g.items) {
      if (sel.has(item.id)) n++;
    }
    map.set(g.key, n);
  }
  return map;
});

/** UI 可见已选标签（extra 存量 ID 只在底层保留，不展示） */
const selectedTags = computed(() =>
  metaDraft.value.tags
    .map((id) => ({ id, meta: genreById.value.get(id) }))
    .filter((t): t is { id: string; meta: GenreMeta } => t.meta !== undefined && !t.meta.extra)
    .map((t) => ({ id: t.id, name: t.meta.name })),
);

const triggerPills = computed(() => selectedTags.value.slice(0, 3));
const overflowCount = computed(() => Math.max(0, selectedTags.value.length - 3));
const coreGroupCount = computed(() => uiGroups.value.filter((g) => !g.r18).length);
const r18GroupCount = computed(() => uiGroups.value.filter((g) => g.r18).length);
const hasR18Groups = computed(() => r18GroupCount.value > 0);
const footHint = computed(() =>
  hasR18Groups.value
    ? `公开通用词表（${coreGroupCount.value} 组）+ R18 扩展词表（${r18GroupCount.value} 组）`
    : `公开通用词表（${coreGroupCount.value} 组）`,
);

function toggleTagOpen() {
  tagOpen.value = !tagOpen.value;
  if (tagOpen.value) tagSearch.value = "";
}

/** 清空：只清当前可见标签；extra 及未加载/已禁用的扩展词条 ID 原位保留 */
function clearVisibleTags() {
  metaDraft.value.tags = metaDraft.value.tags.filter((id) => {
    const g = genreById.value.get(id);
    return !g || g.extra;
  });
}

/** v0.6.0 v3：随笔 Markdown 语法速查居中弹层开关 */
const mdHintOpen = ref(false);

watch(
  () => props.open,
  (open) => {
    if (!open) mdHintOpen.value = false;
  },
);

function onDocKeyDown(event: KeyboardEvent) {
  if (mdHintOpen.value && event.key === "Escape") {
    event.preventDefault();
    event.stopPropagation();
    mdHintOpen.value = false;
  }
}

function onDocMouseDown(event: MouseEvent) {
  if (!tagOpen.value) return;
  const el = tagWrapEl.value;
  if (el && !el.contains(event.target as Node)) tagOpen.value = false;
}

onMounted(() => {
  document.addEventListener("mousedown", onDocMouseDown);
  window.addEventListener("keydown", onDocKeyDown, true);
});
onBeforeUnmount(() => {
  document.removeEventListener("mousedown", onDocMouseDown);
  window.removeEventListener("keydown", onDocKeyDown, true);
});

function toggleTag(id: string) {
  const tags = metaDraft.value.tags;
  const idx = tags.indexOf(id);
  if (idx >= 0) tags.splice(idx, 1);
  else tags.push(id);
}

function setAgeCategory(value: string) {
  metaDraft.value.ageCategory = value;
}

// ---------------------------------------------------------------------------
// 元数据表单
// ---------------------------------------------------------------------------

function emptyMetaForm(): MetaForm {
  return {
    workno: "",
    title: "",
    workType: "",
    ageCategory: "",
    seriesName: "",
    makerName: "",
    makerId: "",
    releaseDate: "",
    rating: "",
    tags: [],
    illust: "",
    scenario: "",
    voice: "",
    music: "",
    details: [],
    changelog: [],
    coverLocal: null,
    coverUrl: null,
    samples: [],
  };
}

function buildMetaForm(): MetaForm {
  const m = props.detail.metadata;
  const base = emptyMetaForm();
  if (!m) {
    base.title = props.detail.display_name;
    base.workno = props.detail.game_code ?? "";
    return base;
  }
  base.workno = m.workno ?? props.detail.game_code ?? "";
  base.title = m.title ?? props.detail.display_name;
  // v0.4.0：作品类型 / 年龄分级严格约束在有限集内，历史非法值（自由手敲）直接置空待重选
  base.workType = m.work_type && WORK_TYPE_NAMES.has(m.work_type) ? m.work_type : "";
  base.ageCategory = m.age_category && AGE_OPTION_SET.has(m.age_category) ? m.age_category : "";
  base.seriesName = m.series_name ?? "";
  base.makerName = m.maker_name ?? "";
  base.makerId = m.maker_id ?? "";
  base.releaseDate = m.release_date ?? "";
  base.rating = m.rating === null || m.rating === undefined ? "" : String(m.rating);
  // 保留全部已有标签 ID（含 R18 扩展词条及未启用插件的存量 ID），避免异步词表未就绪时误删
  base.tags = [...m.tags];
  base.illust = m.creators.illust_by.join(" / ");
  base.scenario = m.creators.scenario_by.join(" / ");
  base.voice = m.creators.voice_by.join(" / ");
  base.music = m.creators.music_by.join(" / ");
  base.details = m.details.map((sec, idx) => ({
    heading: sec.heading ?? "",
    body: sec.body,
    images: sec.images.map((im) => ({ url: im.url, localPath: im.local_path })),
    open: idx === 0,
    // 「详情介绍」不参与 Markdown 渲染：开关恒为 false、始终编辑态
    markdown: false,
    editing: true,
  }));
  base.changelog = m.changelog.map((c) => ({
    version: c.version ?? "",
    date: c.date ?? "",
    body: c.body,
    markdown: Boolean(c.markdown),
    images: (c.images ?? []).map((im) => ({ url: im.url, localPath: im.local_path })),
    open: false,
    editing: false,
  }));
  base.coverLocal = m.cover_local;
  base.coverUrl = m.cover_url;
  base.samples = m.samples.map((s) => ({ url: s.url, localPath: s.local_path }));
  return base;
}

/** 基础信息脏检查序列化（高频输入时避免序列化长篇 details / changelog / samples） */
function serializeBasicMeta(form: MetaForm): string {
  return JSON.stringify({
    workno: form.workno,
    title: form.title,
    workType: form.workType,
    ageCategory: form.ageCategory,
    seriesName: form.seriesName,
    makerName: form.makerName,
    makerId: form.makerId,
    releaseDate: form.releaseDate,
    rating: form.rating,
    tags: form.tags,
    illust: form.illust,
    scenario: form.scenario,
    voice: form.voice,
    music: form.music,
  });
}

/** 详情与媒体脏检查序列化（排除手风琴展开态） */
function serializeHeavyMeta(form: MetaForm): string {
  return JSON.stringify({
    details: form.details.map((d) => ({ heading: d.heading, body: d.body, images: d.images })),
    changelog: form.changelog.map((c) => ({
      version: c.version,
      date: c.date,
      body: c.body,
      markdown: c.markdown,
      images: c.images,
    })),
    coverLocal: form.coverLocal,
    coverUrl: form.coverUrl,
    samples: form.samples,
  });
}

function resetMetaForm() {
  metaDraft.value = buildMetaForm();
  metaBasicSnapshot.value = serializeBasicMeta(metaDraft.value);
  metaHeavySnapshot.value = serializeHeavyMeta(metaDraft.value);
}

/** 「我的随笔」草稿：从 `detail.user_notes` 构建（与元数据 details 完全独立） */
function buildNotesDraft(): DetailSectionDraft[] {
  return (props.detail.user_notes ?? []).map((sec) => ({
    heading: sec.heading ?? "",
    body: sec.body,
    images: sec.images.map((im) => ({ url: im.url, localPath: im.local_path })),
    open: false,
    markdown: sec.markdown === true,
    editing: false,
  }));
}

/** 段落脏检查序列化（排除手风琴展开态与编辑态） */
function serializeSections(list: DetailSectionDraft[]): string {
  return JSON.stringify(
    list.map((s) => ({
      heading: s.heading,
      body: s.body,
      images: s.images,
      // v0.6.0 v3：md 开关必须参与脏检查，否则切换胶囊不会置脏、点保存不落库
      markdown: s.markdown,
    })),
  );
}

function resetNotesDraft() {
  notesDraft.value = buildNotesDraft();
  notesSnapshot.value = serializeSections(notesDraft.value);
}

// ---- v0.6.0 v3：随笔 Markdown 渲染（默认开关 + 段落三态） ----

/** 「Markdown 渲染默认开关」：仅作用于新建段落；读取失败按关闭处理 */
const markdownDefaultEnabled = ref(false);

async function loadMarkdownDefault() {
  try {
    markdownDefaultEnabled.value = await api.getMarkdownDefaultEnabled();
  } catch {
    markdownDefaultEnabled.value = false;
  }
}

/** md 胶囊：只切换渲染方式，绝不改写 heading / body 原文 */
function toggleSectionMarkdown(sec: { markdown: boolean; editing: boolean }) {
  sec.markdown = !sec.markdown;
  // 关闭渲染后回到编辑态，让原文立即可见
  if (!sec.markdown) sec.editing = true;
}

/** 折叠头点击收口：收起时强制退出编辑态（否则下次展开会直接进编辑态而非渲染态） */
function toggleSection(sec: { open: boolean; editing: boolean }) {
  sec.open = !sec.open;
  if (!sec.open) sec.editing = false;
}

/** 渲染态点击 → 切到编辑态，并聚焦该段正文输入框（优先 textarea） */
function startEditSection(e: MouseEvent, sec: { editing: boolean }) {
  sec.editing = true;
  const host = (e.currentTarget as HTMLElement | null)?.closest(".earc-acc-card");
  void nextTick(() => {
    const field =
      host?.querySelector<HTMLElement>("textarea") ?? host?.querySelector<HTMLElement>("input");
    field?.focus();
  });
}

/**
 * 段落失焦 → 恢复渲染态。
 * 焦点仍落在同一张段落卡片内（小标题 ↔ 正文、md 胶囊、操作按钮）时不退出编辑态，避免误闪烁。
 */
function onSectionFocusout(e: FocusEvent, sec: { editing: boolean }) {
  const next = e.relatedTarget as Node | null;
  if (next instanceof Element && next.closest(".earc-acc-card")) return;
  sec.editing = false;
}

/** 随笔草稿 → 落库结构（全空段落也原样保留，由详情页按「全空视为无内容」过滤） */
function notesForSave(): MetadataDetailSection[] {
  return notesDraft.value.map((s) => ({
    heading: s.heading.trim() || null,
    body: s.body,
    images: s.images.map((im) => ({ url: im.url ?? "", local_path: im.localPath ?? null })),
    markdown: s.markdown,
  }));
}

function splitList(text: string): string[] {
  return text
    .split("/")
    .map((s) => s.trim())
    .filter(Boolean);
}

// ---------------------------------------------------------------------------
// 详情段落 / 更新日志
// ---------------------------------------------------------------------------

function preview(text: string): string {
  const flat = text.replace(/\s+/g, " ").trim();
  return flat || "（暂无正文）";
}

/**
 * 当前子页签对应的段落数组：「详情介绍」与「我的随笔」共用同一套手风琴模板，
 * 仅数据源与配图导入命令不同（随笔走独立媒体目录）。
 */
const sectionList = computed<DetailSectionDraft[]>(() =>
  detailSub.value === "notes" ? notesDraft.value : metaDraft.value.details,
);

function toggleAllDetails(open: boolean) {
  sectionList.value.forEach((d) => {
    d.open = open;
    // 收起时同步退出编辑态（与单段折叠口径一致）
    if (!open) d.editing = false;
  });
}

function moveDetail(index: number, delta: number) {
  const list = sectionList.value;
  const target = index + delta;
  if (target < 0 || target >= list.length) return;
  const [item] = list.splice(index, 1);
  list.splice(target, 0, item);
}

function removeDetail(index: number) {
  sectionList.value.splice(index, 1);
}

function addDetailBlock() {
  const isNotes = detailSub.value === "notes";
  sectionList.value.push({
    heading: "",
    body: "",
    images: [],
    open: true,
    editing: true,
    // 新建随笔段落取「默认开关」当前值；「详情介绍」始终纯文本
    markdown: isNotes ? markdownDefaultEnabled.value : false,
  });
}

function addChangelogBlock() {
  metaDraft.value.changelog.unshift({
    version: "",
    date: "",
    body: "",
    markdown: markdownDefaultEnabled.value,
    images: [],
    open: true,
    editing: true,
  });
  detailSub.value = "changelog";
}

function toggleAllChangelogs(open: boolean) {
  metaDraft.value.changelog.forEach((c) => {
    c.open = open;
    if (!open) c.editing = false;
  });
}

function moveChangelog(index: number, delta: number) {
  const list = metaDraft.value.changelog;
  const target = index + delta;
  if (target < 0 || target >= list.length) return;
  const [item] = list.splice(index, 1);
  list.splice(target, 0, item);
}

function removeChangelog(index: number) {
  metaDraft.value.changelog.splice(index, 1);
}

function sortChangelogsByDateDesc() {
  metaDraft.value.changelog.sort((a, b) => {
    const da = a.date.trim();
    const db = b.date.trim();
    if (!da && !db) return 0;
    if (!da) return 1;
    if (!db) return -1;
    return db.localeCompare(da);
  });
}

async function addChangelogImg(index: number) {
  const c = metaDraft.value.changelog[index];
  if (!c) return;
  try {
    const picked = await openDialog({
      multiple: false,
      title: "选择日志配图",
      filters: [{ name: "图片", extensions: IMAGE_EXTS }],
    });
    if (typeof picked !== "string") return;
    const localPath = await api.importGameMetaImage(props.detail.id, picked, "changelog");
    c.images.push({ url: "", localPath });
    c.open = true;
    emit("toast", "日志配图已导入（保存更改后生效）");
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

function removeChangelogImg(changelogIndex: number, imageIndex: number) {
  const c = metaDraft.value.changelog[changelogIndex];
  if (!c) return;
  c.images.splice(imageIndex, 1);
}

function imgSrc(im: DetailImageDraft): string {
  if (im.localPath) return convertFileSrc(im.localPath);
  return im.url;
}

async function addDetailImg(index: number) {
  const sec = sectionList.value[index];
  if (!sec) return;
  const isNotes = detailSub.value === "notes";
  try {
    const picked = await openDialog({
      multiple: false,
      title: isNotes ? "选择随笔配图" : "选择段落配图",
      filters: [{ name: "图片", extensions: IMAGE_EXTS }],
    });
    if (typeof picked !== "string") return;
    // 随笔配图落到独立目录 SakuMeta/<repo>/user_notes/<uuid>/images/，
    // 元数据媒体清理不会误删；详情介绍配图仍走在线元数据媒体目录。
    const localPath = isNotes
      ? await api.importUserNoteImage(props.detail.id, picked)
      : await api.importGameMetaImage(props.detail.id, picked, "detail");
    sec.images.push({ url: "", localPath });
    sec.open = true;
    emit("toast", isNotes ? "随笔配图已导入（保存更改后生效）" : "配图已导入（保存更改后生效）");
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

function removeDetailImg(sectionIndex: number, imageIndex: number) {
  const sec = sectionList.value[sectionIndex];
  if (!sec) return;
  sec.images.splice(imageIndex, 1);
}

// ---------------------------------------------------------------------------
// 封面与图集
// ---------------------------------------------------------------------------

const mediaBusy = ref(false);

type UrlImportTarget =
  | { kind: "cover" }
  | { kind: "sample" }
  | { kind: "detail"; index: number; isNotes: boolean }
  | { kind: "changelog"; index: number };

const urlImportTarget = ref<UrlImportTarget | null>(null);
const urlImportBusy = ref(false);
const urlImportError = ref<string | null>(null);

const urlImportTitle = computed(() => {
  const t = urlImportTarget.value;
  if (!t) return "导入在线图片";
  if (t.kind === "cover") return "导入在线图片 · 主封面";
  if (t.kind === "sample") return "导入在线图片 · 样本预览图";
  if (t.kind === "changelog") return "导入在线图片 · 日志配图";
  return t.isNotes ? "导入在线图片 · 随笔配图" : "导入在线图片 · 段落配图";
});

function openUrlImport(target: UrlImportTarget) {
  if (mediaBusy.value || urlImportBusy.value) return;
  urlImportError.value = null;
  urlImportTarget.value = target;
}

function closeUrlImport() {
  if (urlImportBusy.value) return;
  urlImportTarget.value = null;
  urlImportError.value = null;
}

async function submitUrlImport(url: string) {
  const target = urlImportTarget.value;
  if (!target || urlImportBusy.value) return;
  urlImportBusy.value = true;
  mediaBusy.value = true;
  urlImportError.value = null;
  try {
    if (target.kind === "cover") {
      const localPath = await api.importGameMetaImageFromUrl(props.detail.id, url, "cover");
      metaDraft.value.coverLocal = localPath;
      metaDraft.value.coverUrl = null;
      urlImportTarget.value = null;
      emit("toast", "已更换主封面（保存更改后生效）");
    } else if (target.kind === "sample") {
      const localPath = await api.importGameMetaImageFromUrl(props.detail.id, url, "sample");
      metaDraft.value.samples.push({ url: "", localPath });
      urlImportTarget.value = null;
      emit("toast", "已添加样本图（保存更改后生效）");
    } else if (target.kind === "changelog") {
      const localPath = await api.importGameMetaImageFromUrl(props.detail.id, url, "changelog");
      const c = metaDraft.value.changelog[target.index];
      if (c) {
        c.images.push({ url: "", localPath });
        c.open = true;
      }
      urlImportTarget.value = null;
      emit("toast", "日志配图已导入（保存更改后生效）");
    } else {
      const sec = target.isNotes
        ? notesDraft.value[target.index]
        : metaDraft.value.details[target.index];
      const localPath = target.isNotes
        ? await api.importUserNoteImageFromUrl(props.detail.id, url)
        : await api.importGameMetaImageFromUrl(props.detail.id, url, "detail");
      if (sec) {
        sec.images.push({ url: "", localPath });
        sec.open = true;
      }
      urlImportTarget.value = null;
      emit("toast", target.isNotes ? "随笔配图已导入（保存更改后生效）" : "配图已导入（保存更改后生效）");
    }
  } catch (e) {
    urlImportError.value = errorText(e);
  } finally {
    urlImportBusy.value = false;
    mediaBusy.value = false;
  }
}

/** 样本图只显示本地已落盘的文件（远程地址在灯箱里可用，但这里不加载外链） */
function sampleSrc(sample: DetailImageDraft): string {
  return sample.localPath ? convertFileSrc(sample.localPath) : "";
}

const coverSrc = computed(() => {
  const local = metaDraft.value.coverLocal;
  if (local) return convertFileSrc(local);
  return metaDraft.value.coverUrl ?? "";
});

const coverSourceText = computed(() => {
  if (metaDraft.value.coverLocal) return "本地图片";
  if (metaDraft.value.coverUrl) return "远程（下载元数据）";
  return "无";
});

async function pickImage(title: string): Promise<string | null> {
  const picked = await openDialog({
    multiple: false,
    title,
    filters: [{ name: "图片", extensions: IMAGE_EXTS }],
  });
  return typeof picked === "string" ? picked : null;
}

async function pickCover() {
  if (mediaBusy.value) return;
  try {
    const picked = await pickImage("选择主封面");
    if (!picked) return;
    mediaBusy.value = true;
    const localPath = await api.importGameMetaImage(props.detail.id, picked, "cover");
    metaDraft.value.coverLocal = localPath;
    metaDraft.value.coverUrl = null;
    emit("toast", "已更换主封面（保存更改后生效）");
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    mediaBusy.value = false;
  }
}

function clearCover() {
  metaDraft.value.coverLocal = null;
  metaDraft.value.coverUrl = null;
}

async function setSampleAsCover(index: number) {
  const sample = metaDraft.value.samples[index];
  if (!sample || mediaBusy.value) return;
  if (!sample.localPath) {
    emit("toast", "该样本图未下载到本地，无法设为封面（可先下载元数据）", true);
    return;
  }
  try {
    mediaBusy.value = true;
    const localPath = await api.importGameMetaImage(props.detail.id, sample.localPath, "cover");
    metaDraft.value.coverLocal = localPath;
    metaDraft.value.coverUrl = null;
    emit("toast", `已将 #${index + 1} 设为主封面`);
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    mediaBusy.value = false;
  }
}

async function addSampleImage() {
  if (mediaBusy.value) return;
  try {
    const picked = await pickImage("选择样本预览图");
    if (!picked) return;
    mediaBusy.value = true;
    const localPath = await api.importGameMetaImage(props.detail.id, picked, "sample");
    metaDraft.value.samples.push({ url: "", localPath });
    emit("toast", "已添加样本图（保存更改后生效）");
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    mediaBusy.value = false;
  }
}

function removeSample(index: number) {
  metaDraft.value.samples.splice(index, 1);
}

// ---------------------------------------------------------------------------
// 版本状态文案
// ---------------------------------------------------------------------------

function taskOf(v: GameVersionRow) {
  const t = states.value[v.id]?.task ?? null;
  if (!t) return null;
  if (t.status === "done" || t.status === "cancelled") return null;
  return t;
}

function positionLabel(v: GameVersionRow): string {
  const task = taskOf(v);
  if (task) return task.direction === "writeback" ? "回写中" : "搬运中";
  // v0.7.0：SSD 仓库原地直玩，不参与缓存池搬运
  if (isSsdRepo.value) return "本机 SSD";
  return states.value[v.id]?.cached ? "缓存池 SSD" : "仓库 HDD";
}

function isCached(v: GameVersionRow): boolean {
  return Boolean(states.value[v.id]?.cached);
}

function anchorStateText(s: AlterSummary | undefined): string {
  switch (s?.anchor_state) {
    case "ok":
      return "正常";
    case "missing":
      return "缺失";
    case "drift":
      return "与记录不一致";
    case "none":
      return "尚未建立";
    default:
      return "—";
  }
}

/** 相对版本目录的启动项路径（同目录时省略） */
function exeSubPath(e: { relative_path: string }): string {
  const v = activeVersion.value;
  const prefix = v ? `${v.relative_path}/` : "";
  return e.relative_path.startsWith(prefix) ? e.relative_path.slice(prefix.length) : e.relative_path;
}

// ---------------------------------------------------------------------------
// 启动项辅助（0.3.0）
// ---------------------------------------------------------------------------

const KIND_LABELS: Record<string, string> = {
  exe: "EXE",
  bat: "BAT",
  cmd: "CMD",
  lnk: "LNK",
  html: "HTML",
  htm: "HTML",
  jar: "JAR",
  swf: "SWF",
  url: "URL",
  ps1: "PS1",
  vbs: "VBS",
  py: "PY",
  com: "COM",
  msi: "MSI",
};

/** 扩展名（小写，不含点） */
function extOf(name: string): string {
  const dot = name.lastIndexOf(".");
  return dot < 0 ? "" : name.slice(dot + 1).toLowerCase();
}

function extLabel(name: string): string {
  return KIND_LABELS[extOf(name)] ?? "FILE";
}

function isExeName(name: string): boolean {
  return extOf(name) === "exe";
}

/** 相对版本目录的目录部分（直属文件返回空串） */
function exeDir(e: { relative_path: string }): string {
  const sub = exeSubPath(e);
  const idx = sub.lastIndexOf("/");
  return idx < 0 ? "" : sub.slice(0, idx + 1);
}

/** 启动方式口径：.exe 不额外提示 */
function launchModeHint(name: string): string {
  const ext = extOf(name);
  if (ext === "bat" || ext === "cmd") return "脚本启动项 · 运行时会弹出控制台窗口";
  if (ext === "") return "";
  if (ext === "exe") return "";
  return "非常规启动项 · 将交由系统默认程序打开";
}

function toggleManual() {
  manualOpen.value = !manualOpen.value;
  if (manualOpen.value) deepOpen.value = false;
  manualError.value = "";
  manualOk.value = "";
}

/**
 * 把输入框内容规范化为「相对版本目录」的路径。
 * - 相对路径：按版本目录拼接
 * - 版本目录内的绝对路径：自动裁掉前缀
 * - 越界（含 .. 或不在版本目录下）：报错
 */
function normalizeLaunchPath(raw: string, versionRel: string): { path?: string; error?: string } {
  let s = raw.trim().replace(/\\/g, "/");
  if (!s) return { error: "请输入文件路径" };
  if (s.includes("..")) return { error: "不能指向版本目录之外（路径里含 ..）" };

  const rel = versionRel.replace(/\/+$/, "");
  const relLower = rel.toLowerCase();
  const lower = s.toLowerCase();

  const hasDrive = /^[a-z]:\//i.test(s);
  const withRelPrefix = lower.startsWith(`${relLower}/`);
  const embedsRel = lower.includes(`/${relLower}/`);
  if (hasDrive || withRelPrefix || embedsRel) {
    const marker = `/${relLower}/`;
    const at = lower.indexOf(marker);
    if (at >= 0) {
      s = s.slice(at + marker.length);
    } else if (withRelPrefix) {
      s = s.slice(rel.length + 1);
    } else {
      return { error: "该路径不在当前版本目录内，无法作为启动项" };
    }
  }

  s = s.replace(/^\/+/, "");
  if (!s) return { error: "请输入版本目录内的文件路径" };
  return { path: `${rel}/${s}` };
}

/** 添加（或复用）手动指定的启动项，并设为当前启动项 */
async function addManualLaunch() {
  const v = activeVersion.value;
  const d = activeDraft.value;
  if (!v || !d || exeBusy.value) return;
  manualError.value = "";
  manualOk.value = "";

  const result = normalizeLaunchPath(manualPath.value, v.relative_path);
  if (!result.path) {
    manualError.value = result.error ?? "路径无效";
    return;
  }

  exeBusy.value = true;
  try {
    const exist = launchItems.value.find(
      (e) => e.relative_path.toLowerCase() === result.path!.toLowerCase(),
    );
    if (exist) {
      await api.setSelectedExecutable(v.id, exist.id);
      d.exeId = exist.id;
      manualOk.value = `该文件已在候选列表，已切换为当前启动项：${exist.file_name}`;
    } else {
      const id = await api.addManualExecutable(v.id, result.path);
      await api.setSelectedExecutable(v.id, id);
      d.exeId = id;
      const name = result.path.split("/").pop() ?? result.path;
      manualOk.value = `已添加并选中：${name}`;
      manualPath.value = "";
    }
    emit("refresh");
  } catch (e) {
    manualError.value = errorText(e);
  } finally {
    exeBusy.value = false;
  }
}

/** 浏览…：用系统文件对话框选一个版本目录内的文件，填成相对路径 */
async function browseLaunchFile() {
  const v = activeVersion.value;
  if (!v) return;
  try {
    const picked = await openDialog({ multiple: false, title: "选择启动项文件" });
    if (typeof picked !== "string") return;
    const rel = normalizeLaunchPath(picked, v.relative_path);
    if (!rel.path) {
      manualError.value = rel.error ?? "路径无效";
      return;
    }
    manualPath.value = rel.path;
    manualError.value = "";
    manualOk.value = "已填入相对路径，点「添加」完成指定";
  } catch (e) {
    manualError.value = errorText(e);
  }
}

/** 移除手动指定的启动项（扫描候选由重扫维护，不提供删除） */
async function removeManualExe(e: ExecutableRow) {
  const v = activeVersion.value;
  const d = activeDraft.value;
  if (!v || !d || exeBusy.value) return;
  exeBusy.value = true;
  try {
    await api.deleteManualExecutable(v.id, e.id);
    if (d.exeId === e.id) d.exeId = null;
    manualOk.value = `已移除手动启动项：${e.file_name}`;
    manualError.value = "";
    emit("refresh");
    emit("toast", `已移除 ${e.file_name}`);
  } catch (err) {
    emit("toast", errorText(err), true);
  } finally {
    exeBusy.value = false;
  }
}

/** 草稿态：候选相对草稿目录的路径 */
function draftSubPath(c: { relative_path: string }): string {
  const nd = newDraft.value;
  const rel = nd?.relPath.trim().replace(/\/+$/, "") ?? "";
  if (!rel) return c.relative_path;
  const prefix = `${rel}/`;
  return c.relative_path.startsWith(prefix) ? c.relative_path.slice(prefix.length) : c.relative_path;
}

function draftDir(c: { relative_path: string }): string {
  const sub = draftSubPath(c);
  const idx = sub.lastIndexOf("/");
  return idx < 0 ? "" : sub.slice(0, idx + 1);
}

/** 草稿态：手动指定启动项（保存时由 create_manual_version 校验存在性） */
function addDraftManual() {
  const nd = newDraft.value;
  if (!nd) return;
  const result = normalizeLaunchPath(draftManualPath.value, nd.relPath);
  if (!result.path) {
    emit("toast", result.error ?? "路径无效", true);
    return;
  }
  nd.selected = result.path;
  draftManualPath.value = "";
  emit("toast", "已指定为启动项（保存更改后入库）");
}

// ---------------------------------------------------------------------------
// 初始化 / 同步
// ---------------------------------------------------------------------------

function buildDrafts(): Record<number, VerDraft> {
  const next: Record<number, VerDraft> = {};
  for (const v of versions.value) {
    next[v.id] = buildVerDraft(v);
  }
  return next;
}

function initialKey(): string {
  const preferred = props.focusVersionId ?? props.detail.selected_version_id;
  const hit = versions.value.find((v) => v.id === preferred);
  if (hit) return `v:${hit.id}`;
  return versions.value.length ? `v:${versions.value[0].id}` : "";
}

// ---------------------------------------------------------------------------
// v0.6.0 v2：版本语言（全局自定义词表 + 各版本草稿）
// ---------------------------------------------------------------------------

async function loadCustomLanguages() {
  try {
    customLanguages.value = await api.getCustomLanguages();
  } catch {
    customLanguages.value = [];
  }
}

function onCustomLanguagesChange(list: string[]) {
  customLanguages.value = list;
}

/**
 * 自定义语言已被删除（后端已级联清除所有版本上的该语言）。
 * 这里原地剔除各草稿里的同名语言，再让父组件重拉档案：
 * `syncAfterRefresh` 只补新版本 / 清已删版本，不会覆盖用户正在编辑的草稿，
 * 因此既保证脏基线对齐，又不会冲掉未保存的版本名 / 备注等编辑。
 */
function onLanguageDeleted(name: string) {
  for (const d of Object.values(drafts.value)) {
    d.langs = d.langs.filter((l) => l !== name);
  }
  if (newDraft.value) {
    newDraft.value.langs = newDraft.value.langs.filter((l) => l !== name);
  }
  emit("refresh");
}

/** 语言集合比对键：忽略顺序与空白，避免仅调整顺序就被判成脏 */
function langKey(list: string[] | null | undefined): string {
  return [...(list ?? [])]
    .map((l) => l.trim())
    .filter(Boolean)
    .sort()
    .join("\u0001");
}

function resetFromDetail() {
  activeMtab.value = props.initialTab ?? "version";
  detailSub.value = props.initialDetailSub ?? "detail";
  drafts.value = buildDrafts();
  newDraft.value = null;
  activeKey.value = initialKey();
  alters.value = {};
  deepOpen.value = false;
  manualOpen.value = false;
  manualPath.value = "";
  manualError.value = "";
  manualOk.value = "";
  draftManualPath.value = "";
  resetMetaForm();
  resetUserRatingDraft();
  resetNotesDraft();
  void loadDirectLinks();
  void loadMarkdownDefault();
  initCollectionsFromProps();
  void loadCustomLanguages();
  void loadLaunchers();
  void reloadStates();
  probeOpen.value = false;
  probeResult.value = null;
  if (activeVersion.value) {
    void loadAlter(activeVersion.value.id);
  }
}

/** 父组件 reload 后：补新版本、清已删版本，不覆盖用户正在编辑的草稿 */
function syncAfterRefresh() {
  for (const v of versions.value) {
    const existing = drafts.value[v.id];
    if (!existing) {
      drafts.value[v.id] = buildVerDraft(v);
    } else if (!existing.playStatsTouched) {
      applyPlayStatsToDraft(existing, v);
    }
  }
  for (const key of Object.keys(drafts.value)) {
    const id = Number(key);
    if (!versions.value.some((v) => v.id === id)) delete drafts.value[id];
  }
  alters.value = {};
  deepOpen.value = false;
  probeOpen.value = false;
  probeResult.value = null;
  if (!newDraft.value && !activeVersion.value) activeKey.value = initialKey();
  void reloadStates();
  if (activeVersion.value) {
    void loadAlter(activeVersion.value.id);
  }
}

async function reloadStates() {
  try {
    const list = await api.getVersionStates(props.detail.id);
    const map: Record<number, VersionState> = {};
    for (const s of list) {
      map[s.version_id] = s;
      // 若版本已进入启动中/游玩中，复位手动修改标记以防退出后旧草稿冲掉新统计
      if (s.play_status !== "idle" && drafts.value[s.version_id]) {
        drafts.value[s.version_id].playStatsTouched = false;
      }
    }
    states.value = map;
  } catch {
    /* 运行时状态取不到不阻塞编辑 */
  }
}

async function loadAlter(id: number) {
  if (alters.value[id]) return;
  try {
    const summary = await api.getAlterSummary(id);
    alters.value = { ...alters.value, [id]: summary };
  } catch {
    /* 摘要失败不打扰用户 */
  }
}

async function runAutoProbe() {
  const v = activeVersion.value;
  if (!v || isSsdRepo.value || probeBusy.value) return;
  probeBusy.value = true;
  try {
    probeResult.value = await api.probeVersionUserPaths(v.id);
    probeOpen.value = true;
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    probeBusy.value = false;
  }
}

function toggleAutoProbe() {
  if (probeOpen.value) {
    probeOpen.value = false;
    return;
  }
  void runAutoProbe();
}

async function openDetectedPath(path: string) {
  try {
    await api.openInExplorer(path);
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function ignoreDetectedInEdit(versionId: number, cand: DetectedUserPathCandidate) {
  try {
    await api.ignoreSaveWatchTopDir(cand.top_dir, versionId);
    emit("toast", `已将顶层目录「${cand.top_dir}」加入监听忽略名单`);
    if (probeOpen.value) {
      probeResult.value = await api.probeVersionUserPaths(versionId);
    }
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

watch(
  () => props.open,
  (v) => {
    if (v) {
      void loadActiveCatalog();
      resetFromDetail();
    }
  },
  { immediate: true },
);

watch(
  () => props.detail,
  () => {
    if (props.open) syncAfterRefresh();
  },
);

watch(activeVersion, (v) => {
  probeOpen.value = false;
  probeResult.value = null;
  if (v) {
    void loadAlter(v.id);
  }
});

// ---------------------------------------------------------------------------
// 版本操作
// ---------------------------------------------------------------------------

function startNewDraft() {
  if (newDraft.value) {
    activeKey.value = "new";
    emit("toast", "已有未保存的新建版本草稿");
    return;
  }
  newDraft.value = {
    name: "",
    relPath: props.detail.relative_path,
    exes: [],
    selected: null,
    scanning: false,
    langs: [],
  };
  activeKey.value = "new";
}

async function scanNewDraft() {
  const nd = newDraft.value;
  if (!nd || nd.scanning) return;
  const rel = nd.relPath.trim();
  if (!rel) {
    emit("toast", "请先填写版本目录（相对仓库根）", true);
    return;
  }
  nd.scanning = true;
  try {
    const list = await api.listExecutableCandidates(props.detail.repository_id, rel, 3);
    nd.exes = list;
    // 0.3.0：脚本与本体同时存在时默认选中 .exe，避免辅助脚本抢掉游戏本体
    const firstExe = list.find((c) => isExeName(c.file_name));
    nd.selected = (firstExe ?? list[0])?.relative_path ?? null;
    if (list.length === 0) {
      emit("toast", "该目录下没有找到可启动的文件（.exe / .bat / .cmd）", true);
    } else if (firstExe) {
      emit("toast", `扫描完成：${list.length} 个候选，已默认选中 ${firstExe.file_name}`);
    }
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    nd.scanning = false;
  }
}

function cancelNewDraft() {
  newDraft.value = null;
  activeKey.value = initialKey();
}

async function deleteActiveVersion() {
  if (isDraftActive.value) {
    cancelNewDraft();
    return;
  }
  const v = activeVersion.value;
  if (!v) return;
  // v0.7.0：先取缓存联动预览——运行中 / 在途任务直接拦截，池内有副本则醒目预警
  let cacheWarn = "";
  try {
    const pv = await api.getVersionDeletePreview(v.id);
    if (pv.is_playing || pv.active_task_count > 0) {
      emit("toast", "当前游戏正在运行或存在搬运/回写任务，请先停止后再删除", true);
      return;
    }
    if (pv.cached_version_count > 0) {
      cacheWarn =
        `\n\n⚠ 会联动清理掉缓存池中的文件（共 ${pv.cached_version_count} 个版本，` +
        `约 ${formatBytes(pv.cached_bytes)}），可能会导致存档、补丁缺失。`;
    }
  } catch (e) {
    emit("toast", errorText(e), true);
    return;
  }
  const ok = await askConfirm(
    "删除版本",
    `将删除版本「${v.display_name}」并加入黑名单。\n\n这会丢弃该版本的启动项配置与备注，且重新扫描不会恢复（取消拉黑也不会）。` +
      cacheWarn,
    { confirmText: "删除", danger: true },
  );
  if (!ok) return;
  try {
    await api.deleteVersion(v.id);
    emit("toast", "版本已删除并加入黑名单");
    activeKey.value = "";
    emit("refresh");
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function toggleDeepPanel() {
  const v = activeVersion.value;
  if (!v || deepBusy.value) return;
  if (deepOpen.value) {
    deepOpen.value = false;
    return;
  }
  manualOpen.value = false;
  deepBusy.value = true;
  try {
    const list = await api.listExecutableCandidates(props.detail.repository_id, v.relative_path, 4);
    const known = new Set(v.executables.map((e) => e.relative_path));
    deepCandidates.value = list.filter((c) => !known.has(c.relative_path));
    deepOpen.value = true;
    if (deepCandidates.value.length === 0) {
      emit("toast", "没有更深层的可启动文件可指定", true);
    }
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    deepBusy.value = false;
  }
}

async function chooseDeepExe(c: ExeCandidate) {
  const v = activeVersion.value;
  const d = activeDraft.value;
  if (!v || !d || deepBusy.value) return;
  deepBusy.value = true;
  try {
    const exeId = await api.addManualExecutable(v.id, c.relative_path);
    await api.setSelectedExecutable(v.id, exeId);
    d.exeId = exeId;
    deepOpen.value = false;
    emit("toast", `已添加并选中 ${c.file_name}`);
    emit("refresh");
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    deepBusy.value = false;
  }
}

async function browseUserPath() {
  const d = activeDraft.value;
  if (!d) return;
  try {
    const picked = await openDialog({
      directory: true,
      multiple: false,
      title: "选择用户路径（存档 / 配置文件目录）",
    });
    if (typeof picked === "string") d.userPath = picked;
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

// ---------------------------------------------------------------------------
// 保存 / 关闭
// ---------------------------------------------------------------------------

async function saveMeta() {
  const form = metaDraft.value;
  const title = form.title.trim();
  if (!title) {
    emit("toast", "作品标题不能为空", true);
    throw new Error("invalid");
  }
  let rating: number | null = null;
  if (form.rating.trim()) {
    const parsed = Number(form.rating.trim());
    if (!Number.isFinite(parsed) || parsed < 0 || parsed > 5) {
      emit("toast", "社区评分需在 0 ~ 5 之间", true);
      throw new Error("invalid");
    }
    rating = parsed;
  }
  const patch: GameMetadataPatch = {
    title,
    workno: form.workno.trim() || null,
    work_type: form.workType.trim() || null,
    age_category: form.ageCategory.trim() || null,
    series_name: form.seriesName.trim() || null,
    maker_name: form.makerName.trim() || null,
    maker_id: form.makerId.trim() || null,
    release_date: form.releaseDate.trim() || null,
    rating,
    tags: form.tags,
    creators: {
      illust_by: splitList(form.illust),
      scenario_by: splitList(form.scenario),
      voice_by: splitList(form.voice),
      music_by: splitList(form.music),
    },
    details: form.details.map((sec) => ({
      heading: sec.heading.trim() || null,
      body: sec.body,
      images: sec.images.map((im) => ({ url: im.url, local_path: im.localPath })),
    })),
    changelog: form.changelog.map((c) => ({
      version: c.version.trim() || null,
      date: c.date.trim() || null,
      body: c.body,
      markdown: c.markdown,
      images: c.images.map((im) => ({ url: im.url, local_path: im.localPath })),
    })),
    cover_local: form.coverLocal,
    cover_url: form.coverUrl,
    samples: form.samples.map((s) => ({ url: s.url, local_path: s.localPath })),
  };
  await api.updateGameMetadata(props.detail.id, patch);
}

async function saveAll() {
  if (saving.value) return;
  const nd = newDraft.value;
  if (nd) {
    if (!nd.relPath.trim()) {
      emit("toast", "新建版本需先填写版本目录", true);
      return;
    }
    if (!nd.selected) {
      emit("toast", "新建版本需先扫描并选择启动项", true);
      return;
    }
  }

  // v0.5.0：先校验全部版本的游玩数据（非法即拦截保存，不做半截写入）
  for (const v of versions.value) {
    const d = drafts.value[v.id];
    if (!d) continue;
    // 未手动修改或启动中 / 游玩中由后台计时接管，不走手动保存
    if (!d.playStatsTouched || playStatusOfVersion(v) !== "idle") continue;
    const stats = playStatsOf(d);
    if ("error" in stats) {
      emit("toast", `${v.display_name}：${stats.error}`, true);
      return;
    }
  }

  // v0.7.0 v2：启动方式草稿校验（插件启动方式必须至少勾选 1 个启动器）
  for (const v of versions.value) {
    const d = drafts.value[v.id];
    if (!d) continue;
    if (d.launchMode === "plugins" && d.launcherIds.length === 0) {
      emit("toast", `${v.display_name}：插件启动方式需至少勾选 1 个启动器`, true);
      return;
    }
  }

  // 用户评分校验（非空时需在 0 ~ 5 之间）
  let parsedUserRating: number | null = null;
  if (userRatingDirty.value && userRatingDraft.value.trim()) {
    const parsed = Number(userRatingDraft.value.trim());
    if (!Number.isFinite(parsed) || parsed < 0 || parsed > 5) {
      emit("toast", "用户评分需在 0 ~ 5 之间", true);
      return;
    }
    parsedUserRating = parsed;
  }

  saving.value = true;
  const collectionChangedNow = collectionDirty.value;
  const notesChangedNow = notesDirty.value;
  const linksChangedNow = linksDirty.value;
  const userRatingChangedNow = userRatingDirty.value;
  try {
    if (metaDirty.value) {
      await saveMeta();
    }

    if (userRatingChangedNow) {
      await api.setGameUserRating(props.detail.id, parsedUserRating);
      const nextText = parsedUserRating === null ? "" : String(parsedUserRating);
      userRatingDraft.value = nextText;
      userRatingSnapshot.value = nextText;
    }

    // v0.6.0 v2：我的随笔独立落库 —— 不触碰 game_metadata，未下载元数据也能保存
    if (notesChangedNow) {
      await api.updateGameUserNotes(props.detail.id, notesForSave());
      notesSnapshot.value = serializeSections(notesDraft.value);
    }

    if (linksChangedNow) {
      const savedLinks = await api.updateGameCustomLinks(props.detail.id, linksDraft.value);
      linksDraft.value = savedLinks.map((it) => ({ ...it }));
      linksSnapshot.value = serializeLinks(linksDraft.value);
    }

    // v0.5.0：收藏归属（先删后插覆盖设置；成功后更新快照清除脏标记）
    if (collectionChangedNow) {
      await api.setGameCollections(props.detail.id, [...collectionDraft.value]);
      collectionSnapshot.value = [...collectionDraft.value];
      emit("collectionsChanged");
    }

    if (nd && nd.selected) {
      await api.createManualVersion(
        props.detail.id,
        nd.relPath.trim(),
        nd.selected,
        nd.name.trim() || null,
        nd.langs,
      );
    }

    for (const v of versions.value) {
      const d = drafts.value[v.id];
      if (!d) continue;
      const name = d.name.trim() || v.display_name;
      const note = d.note.trim() || null;
      // v0.6.0 v2：语言变更也走同一次 updateVersion，避免「名称已改、语言没写」的半成功
      const langsChanged = langKey(d.langs) !== langKey(v.languages);
      if (name !== v.display_name || note !== (v.note ?? null) || langsChanged) {
        await api.updateVersion(v.id, name, note, d.langs);
      }
      if (d.userPath.trim() !== (v.user_path ?? "")) {
        await api.setVersionUserPath(v.id, d.userPath.trim() || null);
      }
      // v0.7.0 v2：启动方式 / 启动器组合 / Steam AppID（仅变更时落库）
      const launchModeNow = d.launchMode;
      const launchModeChanged = launchModeNow !== (v.launch_mode ?? "direct");
      const launcherChanged = launcherKey(d.launcherIds) !== launcherKey(v.launcher_ids);
      const appidChanged =
        launchModeNow === "steam" && (d.steamAppid.trim() || null) !== (v.steam_appid ?? null);
      if (launchModeChanged || launcherChanged || appidChanged) {
        await api.setVersionLaunchConfig(
          v.id,
          launchModeNow,
          launchModeNow === "plugins" ? [...d.launcherIds] : [],
          d.steamAppid.trim() || null,
        );
      }
      const cur = v.executables.find((e) => e.is_selected)?.id ?? null;
      if (d.exeId !== null && d.exeId !== cur) {
        await api.setSelectedExecutable(v.id, d.exeId);
      }
      const stats = playStatsOf(d);
      if (
        d.playStatsTouched &&
        playStatusOfVersion(v) === "idle" &&
        !("error" in stats) &&
        (stats.count !== v.play_count || stats.secs !== v.play_duration_secs)
      ) {
        await api.updateVersionPlayStats(v.id, stats.count, stats.secs);
      }
    }

    newDraft.value = null;
    const parts: string[] = [];
    if (metaDirty.value) parts.push("档案元数据");
    if (userRatingChangedNow) parts.push("用户评分");
    if (notesChangedNow) parts.push("我的随笔");
    if (collectionChangedNow) parts.push("收藏归属");
    if (nd) parts.push("新建版本");
    if (versionDirty.value) parts.push("版本配置");
    emit("saved", parts.length ? `已保存：${parts.join(" / ")}` : "没有需要保存的更改");
  } catch (e) {
    if (e instanceof Error && e.message === "invalid") return;
    emit("toast", errorText(e), true);
  } finally {
    saving.value = false;
  }
}

async function requestClose() {
  if (saving.value) return;
  if (dirty.value) {
    const ok = await askConfirm(
      "放弃更改",
      "有未保存的更改，关闭后这些改动会丢失。",
      { confirmText: "放弃更改", danger: true },
    );
    if (!ok) return;
  }
  emit("close");
}
</script>

<template>
  <div v-if="open" class="meta-mask earc-mask" v-mask-close="requestClose">
    <div class="earc-dialog">
      <div class="earc-head">
        <div class="earc-head-text">
          <h2 class="earc-title">编辑档案</h2>
          <div class="earc-sub">
            <span class="earc-code-chip" :class="{ 'is-empty': !metaDraft.workno }">
              {{ metaDraft.workno || "未知/暂无" }}
            </span>
            <span class="earc-sub-title">{{ metaDraft.title || detail.display_name }}</span>
            <span v-if="metaDirty" class="earc-edit-dot" title="基础信息有未保存的更改">●</span>
          </div>
        </div>
        <button class="earc-close" title="关闭" @click="requestClose">×</button>
      </div>

      <!-- 顶层 5 个页签 -->
      <div class="earc-tabs">
        <button
          class="earc-mtab"
          :class="{ active: activeMtab === 'version' }"
          @click="activeMtab = 'version'"
        >
          版本管理（{{ versions.length }}）
        </button>
        <button
          class="earc-mtab"
          :class="{ active: activeMtab === 'basic' }"
          @click="activeMtab = 'basic'"
        >
          基础信息
        </button>
        <button
          class="earc-mtab"
          :class="{ active: activeMtab === 'details' }"
          @click="activeMtab = 'details'"
        >
          档案正文
        </button>
        <button
          class="earc-mtab"
          :class="{ active: activeMtab === 'media' }"
          @click="activeMtab = 'media'"
        >
          封面与图集
        </button>
        <button
          class="earc-mtab"
          :class="{ active: activeMtab === 'plugins' }"
          @click="activeMtab = 'plugins'"
        >
          插件配置
        </button>
        <span class="earc-mtab-hint">
          {{ detail.metadata ? `元数据来源：${detail.metadata.source}` : "尚未下载元数据（可手动填写）" }}
        </span>
      </div>

      <div class="earc-body">
        <!-- ==================== 页签 1：版本管理 ==================== -->
        <template v-if="activeMtab === 'version'">
          <div class="earc-sec-head">
            <span class="earc-sec-title">版本管理</span>
            <div class="earc-sec-actions">
              <button class="sm" @click="startNewDraft">＋ 新建版本</button>
              <button
                class="sm danger"
                :disabled="!activeVersion && !isDraftActive"
                @click="deleteActiveVersion"
              >
                {{ isDraftActive ? "放弃新建" : "🗑 删除版本" }}
              </button>
            </div>
          </div>

          <div class="earc-ver-switch">
            <span class="faint">当前版本：</span>
            <select v-model="activeKey">
              <option v-for="o in selectOptions" :key="o.key" :value="o.key">{{ o.label }}</option>
              <option v-if="newDraft" value="new">新建版本（草稿 · 未保存）</option>
            </select>
          </div>

          <div v-if="activeVersion && activeDraft" class="earc-form-stack">
            <div class="earc-grid2">
              <div>
                <label class="earc-label">版本名称</label>
                <input v-model="activeDraft.name" placeholder="版本显示名" />
              </div>
              <div>
                <label class="earc-label">版本语言（可多选 · 全局词表）</label>
                <LanguageMultiSelect
                  v-model="activeDraft.langs"
                  :custom-languages="customLanguages"
                  @custom-languages-change="onCustomLanguagesChange"
                  @language-deleted="onLanguageDeleted"
                  @toast="(text, error) => emit('toast', text, error)"
                />
              </div>
            </div>

            <!-- v0.5.0：游玩次数 / 游玩时长（挂在版本上，随版本保留；运行中禁用编辑） -->
            <div class="earc-grid2">
              <div>
                <label class="earc-label">游玩次数</label>
                <input
                  v-model="activeDraft.playCount"
                  class="mono"
                  inputmode="numeric"
                  placeholder="0"
                  :disabled="playEditLocked"
                  @input="activeDraft.playStatsTouched = true"
                />
              </div>
              <div>
                <label class="earc-label">游玩时长（时 / 分 / 秒）</label>
                <div class="earc-hms-row">
                  <div class="earc-hms-cell">
                    <input
                      v-model="activeDraft.playHours"
                      inputmode="numeric"
                      placeholder="0"
                      :disabled="playEditLocked"
                      @input="activeDraft.playStatsTouched = true"
                    />
                    <span class="earc-hms-unit">时</span>
                  </div>
                  <div class="earc-hms-cell">
                    <input
                      v-model="activeDraft.playMins"
                      inputmode="numeric"
                      placeholder="0"
                      :disabled="playEditLocked"
                      @input="activeDraft.playStatsTouched = true"
                    />
                    <span class="earc-hms-unit">分</span>
                  </div>
                  <div class="earc-hms-cell">
                    <input
                      v-model="activeDraft.playSecs"
                      inputmode="numeric"
                      placeholder="0"
                      :disabled="playEditLocked"
                      @input="activeDraft.playStatsTouched = true"
                    />
                    <span class="earc-hms-unit">秒</span>
                  </div>
                </div>
              </div>
            </div>
            <div v-if="playEditLocked" class="faint earc-tip earc-play-lock">
              {{ playEditLockHint }}（避免与后台计时互相覆写）
            </div>

            <!-- 第 3 行：启动项 | 用户路径 -->
            <div class="earc-grid2" :class="{ 'earc-grid-single': isSsdRepo }">
            <div class="earc-launch-sec">
              <div class="earc-launch-head">
                <span class="earc-launch-title">
                  <span>启动项</span>
                  <span class="earc-launch-count">
                    {{ launchItems.length ? `（${launchItems.length} 个候选 · 单选）` : "" }}
                  </span>
                  <span class="earc-help" tabindex="0">
                    ?
                    <span class="earc-help-pop">
                      版本判定只认版本目录直属的 <code>.exe</code>（过排除名单）或压缩包；
                      <code>.bat</code> / <code>.cmd</code> 与非常规文件只作启动项，不参与版本识别。
                    </span>
                  </span>
                </span>
                <div class="earc-launch-actions">
                  <button
                    class="xs"
                    :class="{ 'is-open': deepOpen }"
                    :disabled="launchLocked"
                    @click="toggleDeepPanel"
                  >
                    ＋ 深层文件
                  </button>
                  <button
                    class="xs"
                    :class="{ 'is-open': manualOpen }"
                    :disabled="launchLocked"
                    @click="toggleManual"
                  >
                    ＋ 手动指定
                  </button>
                </div>
              </div>

              <div v-if="launchLocked" class="earc-inline-note">
                该版本为压缩包型，搬运解压后再指定启动项。
              </div>
              <div v-else-if="launchNoExe" class="earc-inline-note">
                该版本目录内没有直属 .exe —— 自动扫描不会把它识别为版本，此版本仅以手动新建形式存在。
              </div>

              <div class="earc-exe-box">
                <label
                  v-for="e in launchItems"
                  :key="e.id"
                  class="earc-exe-item"
                  :class="{ selected: activeDraft.exeId === e.id, disabled: e.invalid }"
                >
                  <input
                    v-model="activeDraft.exeId"
                    type="radio"
                    :value="e.id"
                    :disabled="e.invalid"
                  />
                  <span class="earc-type-tag" :class="extOf(e.file_name)">
                    {{ extLabel(e.file_name) }}
                  </span>
                  <span
                    class="earc-exe-name mono"
                    :title="`${exeSubPath(e)}（${formatBytes(e.size_bytes)}）`"
                  >
                    {{ e.file_name }}
                  </span>
                  <span class="earc-exe-path" :title="e.relative_path">
                    {{ exeDir(e) || "直属" }}
                  </span>
                  <span v-if="e.source === 'manual'" class="earc-src-tag">手动</span>
                  <span v-if="activeDraft.exeId === e.id" class="earc-cur-tag">当前</span>
                  <span v-if="e.invalid" class="earc-off-tag">失效</span>
                  <button
                    v-if="e.source === 'manual' && !e.invalid"
                    class="earc-exe-del"
                    title="移除该手动启动项"
                    :disabled="exeBusy"
                    @click.prevent.stop="removeManualExe(e)"
                  >
                    ×
                  </button>
                </label>
                <div v-if="launchItems.length === 0" class="earc-empty-guide">
                  还没有可用候选。<br />
                  可点右上角「＋ 手动指定」直接指定，或用「＋ 深层文件」递归扫描。
                </div>
              </div>

              <div v-if="launchSelItem && launchSelItem.invalid" class="earc-sel-note warn">
                当前启动项「{{ launchSelItem.file_name }}」已不在版本目录内，启动会失败，请重新指定。
              </div>
              <div
                v-else-if="launchSelItem && launchModeHint(launchSelItem.file_name)"
                class="earc-sel-note"
              >
                {{ launchModeHint(launchSelItem.file_name) }}
              </div>
              <div v-else-if="!launchSelItem && launchItems.length" class="earc-sel-note warn">
                尚未选择启动项：详情页启动按钮将不可用。
              </div>

              <!-- 手动指定抽屉 -->
              <div v-if="manualOpen" class="earc-manual-drawer">
                <div class="earc-manual-head">
                  <span class="earc-manual-title">
                    <span class="earc-manual-dot"></span>手动指定启动项
                    <span class="earc-label-sub">（不限扩展名）</span>
                  </span>
                  <button class="xs" @click="toggleManual">收起</button>
                </div>
                <div class="earc-path-row">
                  <input
                    v-model="manualPath"
                    class="mono"
                    placeholder="相对版本目录，如 tools\launcher.bat；粘贴版本目录内的绝对路径会自动裁剪"
                    @keydown.enter.prevent="addManualLaunch"
                  />
                  <button :disabled="exeBusy" @click="browseLaunchFile">浏览…</button>
                  <button class="primary" :disabled="exeBusy" @click="addManualLaunch">
                    添加
                  </button>
                </div>
                <div class="earc-manual-hint">
                  文件必须真实存在于该版本目录内；越界或拼错会被拦下，不会静默落库。
                </div>
                <div v-if="manualError" class="earc-manual-error">
                  <span>✕</span><span>{{ manualError }}</span>
                </div>
                <div v-else-if="manualOk" class="earc-manual-ok">
                  <span>✓</span><span>{{ manualOk }}</span>
                </div>
              </div>

              <!-- 深层候选抽屉 -->
              <div v-if="deepOpen" class="earc-deep-box">
                <div class="earc-deep-head">
                  <span>深层候选（{{ deepCandidates.length }}）· {{ activeVersion.relative_path }}</span>
                  <button class="xs" @click="deepOpen = false">收起</button>
                </div>
                <button
                  v-for="c in deepCandidates"
                  :key="c.relative_path"
                  class="earc-deep-item"
                  :disabled="deepBusy"
                  @click="chooseDeepExe(c)"
                >
                  <span class="earc-type-tag" :class="extOf(c.file_name)">
                    {{ extLabel(c.file_name) }}
                  </span>
                  <span class="mono">{{ c.file_name }}</span>
                  <span class="earc-deep-path" :title="c.relative_path">{{ exeSubPath(c) }}</span>
                </button>
                <div v-if="deepCandidates.length === 0" class="earc-deep-empty">
                  没有更深层的候选（递归 4 层内未找到 .exe / .bat / .cmd）
                </div>
                <div class="earc-deep-foot">
                  扫描 .exe / .bat / .cmd，递归 ≤4 层，不过排除名单（兜底用，安装器 / 卸载器会一并列出）。
                </div>
              </div>
            </div>

            <!-- 用户路径（v0.7.0：本机 SSD 无搬运 / 回写，隐藏该配置） -->
            <div v-if="!isSsdRepo">
              <div class="earc-label-row">
                <span class="earc-label">用户路径</span>
                <div class="earc-userpath-actions">
                  <span class="tag" :class="activeDraft.userPath.trim() ? 'ok' : 'off'">
                    {{ activeDraft.userPath.trim() ? "已配置" : "未配置" }}
                  </span>
                  <button
                    type="button"
                    class="xs"
                    :class="{ 'is-open': probeOpen }"
                    :disabled="probeBusy"
                    @click="toggleAutoProbe"
                  >
                    {{ probeBusy ? "探测中…" : "＋ 自动探测" }}
                  </button>
                </div>
              </div>
              <div class="earc-path-row">
                <input
                  v-model="activeDraft.userPath"
                  class="mono"
                  placeholder="未配置用户路径（例如 C:\Users\...\Saved Games\GameName）"
                />
                <button @click="browseUserPath">浏览…</button>
              </div>
              <div v-if="probeOpen" class="earc-detect-list">
                <div class="earc-probe-head">
                  <span class="faint">
                    自动探测结果
                    <template v-if="probeResult?.engine_name">
                      · {{ probeResult.engine_name }}
                    </template>
                  </span>
                  <div class="earc-probe-head-btns">
                    <button
                      class="xs"
                      type="button"
                      :disabled="probeBusy"
                      @click="runAutoProbe"
                    >
                      {{ probeBusy ? "探测中…" : "重新探测" }}
                    </button>
                    <button class="xs" type="button" @click="probeOpen = false">收起</button>
                  </div>
                </div>
                <template v-if="probeResult && probeResult.candidates.length > 0">
                  <div
                    v-for="cand in probeResult.candidates"
                    :key="cand.full_path"
                    class="earc-detect-row"
                  >
                    <span class="tag">{{ cand.root_label }}</span>
                    <span v-if="cand.source === 'both'" class="tag ok">双重确认</span>
                    <span v-else-if="cand.source === 'fingerprint'" class="tag">引擎指纹</span>
                    <button
                      type="button"
                      class="mono earc-detect-path link-path"
                      :title="`点击打开：${cand.full_path}`"
                      @click="openDetectedPath(cand.full_path)"
                    >
                      {{ cand.rel_path }}
                    </button>
                    <span v-if="cand.log_only" class="tag warn">仅日志</span>
                    <span class="faint">{{ cand.file_count }}项</span>
                    <button
                      class="sm"
                      type="button"
                      @click="activeDraft.userPath = cand.full_path"
                    >
                      填入
                    </button>
                    <button
                      class="sm"
                      type="button"
                      @click="ignoreDetectedInEdit(activeVersion.id, cand)"
                    >
                      忽略
                    </button>
                  </div>
                </template>
                <div
                  v-else-if="probeResult?.save_in_game_dir"
                  class="earc-probe-in-game"
                >
                  存档文件位于游戏文件夹中，无需额外配置用户目录
                </div>
                <div v-else class="faint earc-probe-empty">
                  {{ probeResult?.message || "没有检测到可疑目录，可能不存在或没有存档过" }}
                </div>
              </div>
            </div>
            </div>

            <!-- 第 4 行：备注（通栏） -->
            <div>
              <label class="earc-label">备注</label>
              <input v-model="activeDraft.note" placeholder="例如：已打 1.20 汉化补丁" />
            </div>

            <!-- 版本状态（只读网格） -->
            <div>
              <label class="earc-label">版本状态（只读）</label>
              <div class="earc-meta-grid">
                <div class="earc-meta-cell">
                  <span class="k">版本来源</span>
                  <span class="v">
                    <span class="tag" :class="activeVersion.source === 'manual' ? 'ok' : 'off'">
                      {{ activeVersion.source === "manual" ? "手动新建" : "扫描" }}
                    </span>
                  </span>
                </div>
                <div class="earc-meta-cell">
                  <span class="k">所在位置</span>
                  <span class="v">
                    <span
                      class="tag"
                      :class="isCached(activeVersion) || isSsdRepo ? 'ok' : 'off'"
                    >
                      {{ positionLabel(activeVersion) }}
                    </span>
                  </span>
                </div>
                <div class="earc-meta-cell">
                  <span class="k">占用体积</span>
                  <span class="v mono">{{ formatBytes(activeVersion.size_bytes) }}</span>
                </div>
                <div class="earc-meta-cell">
                  <span class="k">相对路径</span>
                  <span class="v mono earc-path-text" :title="activeVersion.relative_path">
                    {{ activeVersion.relative_path }}
                  </span>
                </div>
                <div class="earc-meta-cell">
                  <span class="k">锚点{{ isSsdRepo ? "" : " / 基线" }}</span>
                  <span class="v">
                    {{ anchorStateText(activeAlter) }}
                    <template v-if="!isSsdRepo">
                      · {{ activeAlter?.baseline_ready ? "已建立" : "未建立" }}
                    </template>
                  </span>
                </div>
                <!-- v0.7.0：变更组是缓存池搬运 / 回写的产物，本机 SSD 不展示 -->
                <div v-if="!isSsdRepo" class="earc-meta-cell">
                  <span class="k">变更组</span>
                  <span class="v mono">
                    BG {{ activeAlter?.bg_count ?? 0 }} · UD {{ activeAlter?.ud_count ?? 0 }} ·
                    {{ formatBytes(activeAlter?.bytes ?? 0) }}
                  </span>
                </div>
              </div>
              <div v-if="activeVersion.status === 'missing'" class="faint earc-tip">
                该版本目录在仓库中已缺失。
              </div>
            </div>
          </div>

          <template v-else-if="newDraft">
            <div class="earc-draft-card">
              <div class="earc-grid2">
                <div>
                  <label class="earc-label">版本名称</label>
                  <input v-model="newDraft.name" placeholder="留空则用目录名" />
                </div>
                <div>
                  <label class="earc-label">版本语言（可多选 · 全局词表）</label>
                  <LanguageMultiSelect
                    v-model="newDraft.langs"
                    :custom-languages="customLanguages"
                    @custom-languages-change="onCustomLanguagesChange"
                    @language-deleted="onLanguageDeleted"
                    @toast="(text, error) => emit('toast', text, error)"
                  />
                </div>
              </div>

              <div>
                <label class="earc-label">版本目录（相对仓库根，新建必填）</label>
                <div class="earc-path-row">
                  <input
                    v-model="newDraft.relPath"
                    class="mono"
                    placeholder="例如 ABC00000001/ExtraPatch"
                  />
                  <button :disabled="newDraft.scanning" @click="scanNewDraft">
                    {{ newDraft.scanning ? "扫描中…" : "扫描启动项" }}
                  </button>
                </div>
              </div>

              <div class="earc-launch-head">
                <span class="earc-launch-title">
                  <span>启动项</span>
                  <span class="earc-launch-count">
                    {{ newDraft.exes.length ? `（${newDraft.exes.length} 个候选 · 单选）` : "" }}
                  </span>
                </span>
              </div>
              <div class="earc-exe-box">
                <label
                  v-for="c in newDraft.exes"
                  :key="c.relative_path"
                  class="earc-exe-item"
                  :class="{ selected: newDraft.selected === c.relative_path }"
                >
                  <input v-model="newDraft.selected" type="radio" :value="c.relative_path" />
                  <span class="earc-type-tag" :class="extOf(c.file_name)">
                    {{ extLabel(c.file_name) }}
                  </span>
                  <span
                    class="earc-exe-name mono"
                    :title="`${draftSubPath(c)}（${formatBytes(c.size_bytes)}）`"
                  >
                    {{ c.file_name }}
                  </span>
                  <span class="earc-exe-path">{{ draftDir(c) || "直属" }}</span>
                  <span v-if="newDraft.selected === c.relative_path" class="earc-cur-tag">
                    当前
                  </span>
                </label>
                <div v-if="newDraft.exes.length === 0" class="earc-empty-guide">
                  先填写版本目录并点击「扫描启动项」，候选（.exe / .bat / .cmd）会出现在这里；<br />
                  也可在下方手动指定。点右下角「保存更改」正式入库。
                </div>
              </div>

              <div class="earc-manual-head">
                <span class="earc-manual-title">
                  <span class="earc-manual-dot"></span>手动指定启动项
                  <span class="earc-label-sub">（不限扩展名，保存时校验存在）</span>
                </span>
              </div>
              <div class="earc-path-row">
                <input
                  v-model="draftManualPath"
                  class="mono"
                  placeholder="相对版本目录，如 tools\launcher.bat"
                  @keydown.enter.prevent="addDraftManual"
                />
                <button :disabled="!newDraft.relPath.trim()" @click="addDraftManual">指定</button>
              </div>

              <div class="earc-draft-foot">
                <span class="faint">草稿态：点「保存更改」才会写入数据库</span>
                <button class="sm" @click="cancelNewDraft">放弃新建</button>
              </div>
            </div>
          </template>

          <div v-else class="earc-empty-guide">
            未识别到版本。可点击上方「＋ 新建版本」手工指定版本目录与启动项。
          </div>
        </template>

        <!-- ==================== 页签 2：基础信息 ==================== -->
        <template v-else-if="activeMtab === 'basic'">
          <div class="earc-grid2">
            <div>
              <label class="earc-label">作品编号</label>
              <input v-model="metaDraft.workno" class="mono" placeholder="例如 ABC00000001" />
            </div>
            <div>
              <label class="earc-label">作品标题</label>
              <input v-model="metaDraft.title" placeholder="详情页与列表同步显示" />
            </div>

            <div>
              <label class="earc-label">
                <span>作品类型</span>
                <span class="earc-label-sub">官方规范 25 选 1</span>
              </label>
              <select v-model="metaDraft.workType">
                <option value="">未设置</option>
                <optgroup label="游戏">
                  <option v-for="w in GAME_WORK_TYPES" :key="w.code" :value="w.name">{{ w.name }}</option>
                </optgroup>
                <optgroup label="其他分类">
                  <option v-for="w in OTHER_WORK_TYPES" :key="w.code" :value="w.name">{{ w.name }}</option>
                </optgroup>
              </select>
            </div>
            <div>
              <label class="earc-label">
                <span>标签</span>
                <span class="earc-label-sub">已选 {{ selectedTags.length }}</span>
              </label>
              <div class="tag-select-wrap" ref="tagWrapEl">
                <button
                  type="button"
                  class="tag-trigger"
                  :class="{ open: tagOpen }"
                  role="combobox"
                  :aria-expanded="tagOpen"
                  @click="toggleTagOpen"
                >
                  <div class="tag-trigger-pills">
                    <span v-if="selectedTags.length === 0" class="tag-placeholder">未选择标签</span>
                    <span v-for="t in triggerPills" :key="t.id" class="tag-pill-inline">
                      <span>{{ t.name }}</span>
                      <button type="button" class="tag-pill-x" title="移除" @click.stop="toggleTag(t.id)">
                        ×
                      </button>
                    </span>
                    <span v-if="overflowCount > 0" class="tag-overflow-badge">+{{ overflowCount }}</span>
                  </div>
                  <span class="tag-trigger-caret">▾</span>
                </button>

                <div v-if="tagOpen" class="tag-popover open">
                  <div class="tag-pop-head">
                    <div class="tag-pop-search-box">
                      <input
                        v-model="tagSearch"
                        placeholder="搜索标签名 / 别名（如 魂类、像素、回合制、科幻）"
                        autocomplete="off"
                      />
                      <button
                        v-if="tagSearch"
                        type="button"
                        class="tag-pop-search-clear"
                        title="清空搜索"
                        @click="tagSearch = ''"
                      >
                        ×
                      </button>
                    </div>
                    <div class="tag-pop-meta">
                      <span>已选 {{ selectedTags.length }}</span>
                      <button
                        type="button"
                        class="tag-pop-clear-btn"
                        :disabled="selectedTags.length === 0"
                        @click="clearVisibleTags"
                      >
                        清空
                      </button>
                    </div>
                  </div>

                  <div class="tag-pop-scroll">
                    <div v-for="grp in tagGroups" :key="grp.key" class="earc-tag-group">
                      <button type="button" class="earc-tag-group-head" @click="toggleGroup(grp.key)">
                        <span>{{ isGroupOpen(grp.key, grp.forcedOpen) ? "▾" : "▸" }} {{ grp.label }}</span>
                        <span class="gcount">（{{ grp.items.length }}）</span>
                        <span v-if="grp.badge" class="gscope">{{ grp.badge }}</span>
                        <span v-else-if="grp.r18" class="gscope">R18 插槽</span>
                        <span v-if="(pickedCountByGroup.get(grp.key) ?? 0) > 0" class="gpicked">
                          已选 {{ pickedCountByGroup.get(grp.key) }}
                        </span>
                      </button>
                      <div v-if="isGroupOpen(grp.key, grp.forcedOpen)" class="earc-tag-grid">
                        <button
                          v-for="g in grp.items"
                          :key="g.id"
                          type="button"
                          class="earc-tag-chip"
                          :class="{ on: selectedTagSet.has(g.id) }"
                          :title="`ID ${g.id}`"
                          @click="toggleTag(g.id)"
                        >
                          {{ g.name }}
                        </button>
                      </div>
                    </div>
                    <div v-if="tagGroups.every((g) => g.items.length === 0)" class="earc-tag-empty">
                      没有匹配的标签，请换关键词
                    </div>
                  </div>

                  <div class="tag-pop-foot">
                    <span>{{ footHint }}</span>
                    <button type="button" class="xs primary" @click="tagOpen = false">完成</button>
                  </div>
                </div>
              </div>
            </div>

            <div>
              <label class="earc-label">
                <span>年龄分级</span>
                <span class="earc-label-sub">严格 3 选 1</span>
              </label>
              <div class="earc-seg-row">
                <button
                  v-for="opt in AGE_OPTIONS"
                  :key="opt"
                  type="button"
                  class="earc-seg"
                  :class="{ active: metaDraft.ageCategory === opt }"
                  @click="setAgeCategory(opt)"
                >
                  {{ opt }}
                </button>
                <button
                  type="button"
                  class="earc-seg"
                  :class="{ active: !metaDraft.ageCategory }"
                  @click="setAgeCategory('')"
                >
                  未设置
                </button>
              </div>
            </div>
            <div>
              <label class="earc-label">所属系列名</label>
              <input v-model="metaDraft.seriesName" placeholder="没有可留空" />
            </div>

            <div>
              <label class="earc-label">社团 / 品牌名</label>
              <input v-model="metaDraft.makerName" />
            </div>
            <div>
              <label class="earc-label">社团 / 品牌 ID</label>
              <input v-model="metaDraft.makerId" class="mono" />
            </div>

            <div>
              <label class="earc-label">画师 / 原画</label>
              <input v-model="metaDraft.illust" placeholder="多个用 / 分隔" />
            </div>
            <div>
              <label class="earc-label">脚本</label>
              <input v-model="metaDraft.scenario" placeholder="多个用 / 分隔" />
            </div>

            <div>
              <label class="earc-label">声优</label>
              <input v-model="metaDraft.voice" placeholder="多个用 / 分隔" />
            </div>
            <div>
              <label class="earc-label">音乐</label>
              <input v-model="metaDraft.music" placeholder="多个用 / 分隔" />
            </div>

            <div>
              <label class="earc-label">发售日</label>
              <input v-model="metaDraft.releaseDate" class="mono" placeholder="YYYY-MM-DD" />
            </div>
            <div class="earc-rating-pair">
              <div>
                <label class="earc-label">
                  <span>社区评分</span>
                </label>
                <input v-model="metaDraft.rating" class="mono" placeholder="0.00 ~ 5.00" />
              </div>
              <div>
                <label class="earc-label">
                  <span>用户评分</span>
                </label>
                <input v-model="userRatingDraft" class="mono" placeholder="0.00 ~ 5.00" />
              </div>
            </div>

            <!-- v0.5.0：所属收藏夹（整行；随「保存更改」一并提交） -->
            <div class="earc-collections">
              <label class="earc-label">
                <span>所属收藏夹</span>
                <span v-if="collectionOptions.length > 0" class="earc-label-sub">
                  已选 {{ collectionDraft.length }} 个
                </span>
              </label>
              <div v-if="collectionOptions.length === 0" class="earc-collections-empty">
                暂无收藏夹，可在侧边栏「收藏架」中新建
              </div>
              <div v-else class="earc-collections-pills">
                <button
                  v-for="c in collectionOptions"
                  :key="c.id"
                  type="button"
                  class="earc-collection-pill"
                  :class="{ on: collectionDraft.includes(c.id) }"
                  @click="toggleCollection(c.id)"
                >
                  {{ c.name }}
                </button>
              </div>
            </div>
          </div>
        </template>

        <!-- ==================== 页签 3：档案正文（详情介绍 / 更新日志 / 我的随笔） ==================== -->
        <template v-else-if="activeMtab === 'details'">
          <div class="earc-sub-bar">
            <div class="earc-sub-tabs">
              <button
                class="earc-stab"
                :class="{ active: detailSub === 'detail' }"
                @click="detailSub = 'detail'"
              >
                详情介绍（{{ metaDraft.details.length }} 段）
              </button>
              <button
                class="earc-stab"
                :class="{ active: detailSub === 'changelog' }"
                @click="detailSub = 'changelog'"
              >
                更新日志（{{ metaDraft.changelog.length }} 条）
              </button>
              <button
                class="earc-stab"
                :class="{ active: detailSub === 'notes' }"
                @click="detailSub = 'notes'"
              >
                我的随笔（{{ notesDraft.length }} 段）
              </button>
              <button
                class="earc-stab"
                :class="{ active: detailSub === 'links' }"
                @click="detailSub = 'links'"
              >
                直达链接（{{ linksDraft.length }} 条）
              </button>
            </div>
            <div class="earc-sub-actions">
              <template v-if="detailSub === 'detail' || detailSub === 'notes'">
                <button class="sm" @click="toggleAllDetails(true)">全部展开</button>
                <button class="sm" @click="toggleAllDetails(false)">全部收起</button>
                <button class="sm primary" @click="addDetailBlock">＋ 添加段落</button>
              </template>
              <template v-else-if="detailSub === 'changelog'">
                <button class="sm" @click="toggleAllChangelogs(true)">全部展开</button>
                <button class="sm" @click="toggleAllChangelogs(false)">全部收起</button>
                <button
                  class="sm"
                  title="按日期新到旧排序，未填写日期的条目沉底"
                  @click="sortChangelogsByDateDesc"
                >
                  按日期倒序
                </button>
                <button class="sm primary" @click="addChangelogBlock">＋ 添加更新记录</button>
              </template>
              <template v-else>
                <button class="sm primary" @click="addCustomLinkRow">＋ 添加网址</button>
              </template>
            </div>
          </div>

          <div v-if="detailSub === 'notes'" class="earc-note-banner">
            <span class="dot" />
            <span>
              「我的随笔」独立于在线元数据存储，重新下载元数据不会被覆盖；未下载元数据的档案也可随时书写。
            </span>
          </div>

          <!-- 直达链接子页签（自动生成条目置灰只读 + 自定义网址编辑） -->
          <div v-if="detailSub === 'links'" class="earc-links-panel">
            <div class="earc-links-sec">
              <div class="earc-links-sec-head">
                <span>自动生成条目（只读）</span>
                <span class="faint">悬浮条目查看说明</span>
              </div>
              <div class="earc-auto-list">
                <div class="earc-auto-item" title="此条目由应用自动生成，无需配置">
                  <span class="earc-auto-k">档案资源目录</span>
                  <span class="earc-auto-v mono">{{ directLinksData?.meta_dir || "尚未生成" }}</span>
                  <span class="earc-auto-pill">自动</span>
                </div>
                <div class="earc-auto-item" title="此条目由应用自动生成，无需配置">
                  <span class="earc-auto-k">游戏仓库根目录</span>
                  <span class="earc-auto-v mono">
                    {{
                      directLinksData?.repo_online
                        ? (directLinksData.repo_root || "目录不存在")
                        : "仓库未连接"
                    }}
                  </span>
                  <span class="earc-auto-pill">自动</span>
                </div>
                <div class="earc-auto-item" title="此条目由应用自动生成，无需配置">
                  <span class="earc-auto-k">版本目录</span>
                  <span class="earc-auto-v mono">
                    已自动关联 {{ directLinksData?.versions.length ?? versions.length }} 个版本目录（跟随版本管理）
                  </span>
                  <span class="earc-auto-pill">自动</span>
                </div>
                <div class="earc-auto-item" title="此条目由应用自动生成，无需配置">
                  <span class="earc-auto-k">元数据来源</span>
                  <span class="earc-auto-v mono">
                    {{ directLinksData?.auto_source_url || "每次下载在线元数据后自动更新" }}
                  </span>
                  <span class="earc-auto-pill">自动</span>
                </div>
              </div>
            </div>

            <div class="earc-links-sec">
              <div class="earc-links-sec-head">
                <span>自定义网址条目</span>
              </div>
              <div v-if="linksDraft.length === 0" class="earc-empty-guide">
                暂无自定义网址，点击右上角「＋ 添加网址」新增常用攻略、补丁发布页等外链。
              </div>
              <div v-else class="earc-custom-url-list">
                <div v-for="(item, idx) in linksDraft" :key="idx" class="earc-custom-url-row">
                  <input
                    v-model="item.name"
                    placeholder="条目名称（如：攻略 Wiki）"
                  />
                  <input
                    v-model="item.url"
                    placeholder="https://..."
                  />
                  <button type="button" class="sm danger" @click="removeCustomLinkRow(idx)">
                    删除
                  </button>
                </div>
              </div>
            </div>
          </div>

          <!-- 详情介绍 / 我的随笔：共用同一套可折叠段落卡片 + 段落配图 -->
          <div v-else-if="detailSub !== 'changelog'" class="earc-acc-list">
            <div
              v-for="(sec, i) in sectionList"
              :key="i"
              class="earc-acc-card"
              :class="{ 'is-open': sec.open }"
            >
              <div class="earc-acc-head" @click="toggleSection(sec)">
                <span class="earc-acc-caret">{{ sec.open ? "▾" : "▸" }}</span>
                <span class="earc-acc-idx">#{{ i + 1 }}</span>
                <span class="earc-acc-title" :class="{ 'is-empty': !sec.heading.trim() }">
                  {{ sec.heading.trim() || "（无标题段落）" }}
                </span>
                <span class="earc-acc-preview">{{ preview(sec.body) }}</span>
                <span v-if="sec.images.length > 0" class="earc-acc-img-badge">
                  🖼 {{ sec.images.length }}图
                </span>
                <div class="earc-acc-ops" @click.stop>
                  <button class="xs" :disabled="i === 0" @click="moveDetail(i, -1)">↑</button>
                  <button
                    class="xs"
                    :disabled="i === sectionList.length - 1"
                    @click="moveDetail(i, 1)"
                  >
                    ↓
                  </button>
                  <button class="xs danger" @click="removeDetail(i)">删除</button>
                  <!-- v0.6.0 v3：仅在「我的随笔」子页显示 Markdown 段落开关与语法提示 -->
                  <span v-if="detailSub === 'notes'" class="md-hint-wrap">
                    <button
                      type="button"
                      class="md-toggle-pill"
                      :class="{ on: sec.markdown }"
                      :title="
                        sec.markdown
                          ? '当前段落启用 Markdown 渲染（点击关闭，原文符号不会丢失）'
                          : '当前段落关闭 Markdown 渲染（点击开启）'
                      "
                      @click="toggleSectionMarkdown(sec)"
                    >
                      md
                    </button>
                    <button
                      type="button"
                      class="md-hint-trigger"
                      title="查看支持的 Markdown 语法"
                      aria-label="Markdown 语法说明"
                      @click.stop="mdHintOpen = true"
                    >
                      ?
                    </button>
                  </span>
                </div>
              </div>

              <div v-if="sec.open" class="earc-acc-body" @focusout="onSectionFocusout($event, sec)">
                <!-- v0.6.0 v3 展开-渲染态：开 md 且非编辑时只读展示渲染结果（点击进入编辑） -->
                <div
                  v-if="sec.markdown && !sec.editing"
                  class="md-render-preview"
                  title="点击进入编辑"
                  @click.prevent="startEditSection($event, sec)"
                >
                  <div
                    v-if="sec.heading.trim()"
                    class="md-render-heading"
                    v-html="renderNoteHeading(sec.heading)"
                  ></div>
                  <div
                    v-if="sec.body.trim()"
                    class="md-render-body"
                    v-html="renderNoteBody(sec.body)"
                  ></div>
                  <div v-if="!sec.heading.trim() && !sec.body.trim()" class="md-render-empty">
                    点击此处编辑段落内容…
                  </div>
                </div>

                <!-- 展开-编辑态（未开 md 的段落恒为此态） -->
                <template v-else>
                  <div>
                    <label class="earc-label">段落小标题（可留空）</label>
                    <input
                      v-model="sec.heading"
                      placeholder="例如：■あらすじ（留空表示无标题续接段落）"
                    />
                  </div>
                  <div>
                    <label class="earc-label">正文内容</label>
                    <textarea
                      v-model="sec.body"
                      v-textarea-height="detailSub === 'notes' ? 'notes' : 'detail'"
                      rows="4"
                      placeholder="输入段落正文…"
                    />
                  </div>
                </template>

                <div>
                  <label class="earc-label">
                    {{
                      detailSub === "notes"
                        ? "段落配图（随本段一起展示在「我的随笔」中）"
                        : "段落配图（随本段一起展示在详情介绍中）"
                    }}
                  </label>
                  <div class="earc-img-strip">
                    <div
                      v-for="(im, j) in sec.images"
                      :key="j"
                      class="earc-img-wrap"
                      :title="im.localPath || im.url"
                    >
                      <img v-if="imgSrc(im)" :src="imgSrc(im)" alt="" />
                      <div v-else class="earc-img-empty">无图</div>
                      <button class="earc-img-del" title="移除配图" @click="removeDetailImg(i, j)">
                        ×
                      </button>
                    </div>
                    <div class="img-strip-split">
                      <button
                        type="button"
                        :title="detailSub === 'notes' ? '本地导入随笔配图' : '本地导入段落配图'"
                        :disabled="mediaBusy"
                        @click="addDetailImg(i)"
                      >
                        <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/><path d="M12 11v6"/><path d="m9.5 13.5 2.5-2.5 2.5 2.5"/></svg>
                      </button>
                      <button
                        type="button"
                        :title="detailSub === 'notes' ? '在线导入随笔配图' : '在线导入段落配图'"
                        :disabled="mediaBusy"
                        @click="openUrlImport({ kind: 'detail', index: i, isNotes: detailSub === 'notes' })"
                      >
                        <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9"/><path d="M3.6 9h16.8"/><path d="M3.6 15h16.8"/><path d="M12 3a14 14 0 0 1 0 18"/><path d="M12 3a14 14 0 0 0 0 18"/></svg>
                      </button>
                    </div>
                  </div>
                </div>
              </div>
            </div>

            <div v-if="sectionList.length === 0" class="earc-empty-guide">
              <template v-if="detailSub === 'notes'">
                还没有随笔段落。点右上角「＋ 添加段落」，记录游玩评测、攻略备忘与本地截图吧。
              </template>
              <template v-else>
                还没有详情段落。点右上角「＋ 添加段落」开始录入，或先到「下载元数据」抓取。
              </template>
            </div>
          </div>

          <!-- 更新日志：与「详情介绍 / 我的随笔」同款手风琴卡片 + 调序 + md + 配图 -->
          <div v-else class="earc-acc-list">
            <div
              v-for="(c, i) in metaDraft.changelog"
              :key="i"
              class="earc-acc-card"
              :class="{ 'is-open': c.open }"
            >
              <div class="earc-acc-head" @click="toggleSection(c)">
                <span class="earc-acc-caret">{{ c.open ? "▾" : "▸" }}</span>
                <span class="earc-acc-idx">#{{ i + 1 }}</span>
                <span class="earc-acc-title" :class="{ 'is-empty': !c.version.trim() }">
                  {{ c.version.trim() || "（未填版本/标题）" }}
                </span>
                <span v-if="c.date.trim()" class="earc-clog-date mono">{{ c.date.trim() }}</span>
                <span class="earc-acc-preview">{{ preview(c.body) }}</span>
                <span v-if="c.images.length > 0" class="earc-acc-img-badge">
                  🖼 {{ c.images.length }}图
                </span>
                <div class="earc-acc-ops" @click.stop>
                  <button class="xs" :disabled="i === 0" @click="moveChangelog(i, -1)">↑</button>
                  <button
                    class="xs"
                    :disabled="i === metaDraft.changelog.length - 1"
                    @click="moveChangelog(i, 1)"
                  >
                    ↓
                  </button>
                  <button class="xs danger" @click="removeChangelog(i)">删除</button>
                  <span class="md-hint-wrap">
                    <button
                      type="button"
                      class="md-toggle-pill"
                      :class="{ on: c.markdown }"
                      :title="
                        c.markdown
                          ? '当前日志启用 Markdown 渲染（点击关闭，原文符号不会丢失）'
                          : '当前日志关闭 Markdown 渲染（点击开启）'
                      "
                      @click="toggleSectionMarkdown(c)"
                    >
                      md
                    </button>
                    <button
                      type="button"
                      class="md-hint-trigger"
                      title="查看支持的 Markdown 语法"
                      aria-label="Markdown 语法说明"
                      @click.stop="mdHintOpen = true"
                    >
                      ?
                    </button>
                  </span>
                </div>
              </div>

              <div v-if="c.open" class="earc-acc-body" @focusout="onSectionFocusout($event, c)">
                <div
                  v-if="c.markdown && !c.editing"
                  class="md-render-preview"
                  title="点击进入编辑"
                  @click.prevent="startEditSection($event, c)"
                >
                  <div v-if="c.version.trim()" class="earc-clog-preview-head">
                    <span>{{ c.version.trim() }}</span>
                    <span v-if="c.date.trim()" class="faint mono">{{ c.date.trim() }}</span>
                  </div>
                  <div
                    v-if="c.body.trim()"
                    class="md-render-body"
                    v-html="renderNoteBody(c.body)"
                  ></div>
                  <div v-else class="md-render-empty">点击此处编辑更新说明…</div>
                </div>

                <template v-else>
                  <div class="earc-clog-head">
                    <input
                      v-model="c.version"
                      placeholder="版本号或公告标题（如 Ver1.10 / Major Update v2.4）"
                    />
                    <input
                      v-model="c.date"
                      class="mono"
                      placeholder="日期（如 2026-01-31）"
                    />
                  </div>
                  <div>
                    <label class="earc-label">更新说明内容</label>
                    <textarea
                      v-model="c.body"
                      v-textarea-height="'changelog'"
                      rows="6"
                      placeholder="输入更新说明内容…"
                    />
                  </div>
                </template>

                <div>
                  <label class="earc-label">日志配图（随本条更新说明展示）</label>
                  <div class="earc-img-strip">
                    <div
                      v-for="(im, j) in c.images"
                      :key="j"
                      class="earc-img-wrap"
                      :title="im.localPath || im.url"
                    >
                      <img v-if="imgSrc(im)" :src="imgSrc(im)" alt="" />
                      <div v-else class="earc-img-empty">无图</div>
                      <button class="earc-img-del" title="移除配图" @click="removeChangelogImg(i, j)">
                        ×
                      </button>
                    </div>
                    <div class="img-strip-split">
                      <button
                        type="button"
                        title="本地导入日志配图"
                        :disabled="mediaBusy"
                        @click="addChangelogImg(i)"
                      >
                        <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/><path d="M12 11v6"/><path d="m9.5 13.5 2.5-2.5 2.5 2.5"/></svg>
                      </button>
                      <button
                        type="button"
                        title="在线导入日志配图"
                        :disabled="mediaBusy"
                        @click="openUrlImport({ kind: 'changelog', index: i })"
                      >
                        <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9"/><path d="M3.6 9h16.8"/><path d="M3.6 15h16.8"/><path d="M12 3a14 14 0 0 1 0 18"/><path d="M12 3a14 14 0 0 0 0 18"/></svg>
                      </button>
                    </div>
                  </div>
                </div>
              </div>
            </div>

            <div v-if="metaDraft.changelog.length === 0" class="earc-empty-guide">
              还没有更新记录。点右上角「＋ 添加更新记录」开始录入，或先到「下载元数据」抓取。
            </div>
          </div>
        </template>

        <!-- ==================== 页签 4：封面与图集 ==================== -->
        <template v-else-if="activeMtab === 'media'">
          <label class="earc-label">主封面</label>
          <div class="earc-media-cover-box">
            <div class="earc-media-cover-preview" :class="{ 'is-empty': !coverSrc }">
              <img v-if="coverSrc" :src="coverSrc" alt="" />
              <span v-else>暂无主封面</span>
            </div>
            <div class="earc-media-cover-side">
              <div class="earc-media-cover-desc">
                首页卡片与详情页灯箱首图共用同一张主封面；选择本地图片后会复制进
                <span class="mono">SakuMeta/</span> 目录统一管理。<br />
                当前来源：<b>{{ coverSourceText }}</b>
              </div>
              <div class="earc-media-cover-actions">
                <button
                  type="button"
                  class="img-icon-btn accent"
                  data-tip="本地导入封面"
                  aria-label="本地导入封面"
                  :disabled="mediaBusy"
                  @click="pickCover"
                >
                  <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/><path d="M12 11v6"/><path d="m9.5 13.5 2.5-2.5 2.5 2.5"/></svg>
                </button>
                <button
                  type="button"
                  class="img-icon-btn accent"
                  data-tip="在线图片"
                  aria-label="在线导入封面"
                  :disabled="mediaBusy"
                  @click="openUrlImport({ kind: 'cover' })"
                >
                  <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9"/><path d="M3.6 9h16.8"/><path d="M3.6 15h16.8"/><path d="M12 3a14 14 0 0 1 0 18"/><path d="M12 3a14 14 0 0 0 0 18"/></svg>
                </button>
                <button
                  type="button"
                  class="img-icon-btn danger"
                  data-tip="移除封面"
                  aria-label="移除封面"
                  :disabled="!coverSrc || mediaBusy"
                  @click="clearCover"
                >
                  <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M3 6h18"/><path d="M8 6V4h8v2"/><path d="M19 6l-1 14a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2L5 6"/></svg>
                </button>
              </div>
            </div>
          </div>

          <div class="earc-sub-bar">
            <label class="earc-label" style="margin: 0;">
              样本预览图（{{ metaDraft.samples.length }} 张）
            </label>
            <div style="display: flex; align-items: center; gap: 8px;">
              <button
                type="button"
                class="img-icon-btn accent"
                data-tip="本地导入样本图"
                aria-label="本地导入样本图"
                :disabled="mediaBusy"
                @click="addSampleImage"
              >
                <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/><path d="M12 11v6"/><path d="m9.5 13.5 2.5-2.5 2.5 2.5"/></svg>
              </button>
              <button
                type="button"
                class="img-icon-btn accent"
                data-tip="在线图片"
                aria-label="在线导入样本图"
                :disabled="mediaBusy"
                @click="openUrlImport({ kind: 'sample' })"
              >
                <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9"/><path d="M3.6 9h16.8"/><path d="M3.6 15h16.8"/><path d="M12 3a14 14 0 0 1 0 18"/><path d="M12 3a14 14 0 0 0 0 18"/></svg>
              </button>
            </div>
          </div>

          <div class="earc-sample-grid">
            <div v-for="(s, i) in metaDraft.samples" :key="i" class="earc-sample-card">
              <img v-if="sampleSrc(s)" :src="sampleSrc(s)" alt="" />
              <div v-else class="earc-sample-empty">
                {{ s.url ? "远程图（未下载）" : "无图" }}
              </div>
              <span class="earc-sample-idx">#{{ i + 1 }}</span>
              <div class="earc-sample-hover">
                <button
                  class="xs primary"
                  :disabled="!s.localPath || mediaBusy"
                  :title="s.localPath ? '设为主封面' : '该图未落盘，无法设为封面'"
                  @click="setSampleAsCover(i)"
                >
                  设为封面
                </button>
                <button class="xs danger" title="移除该图" @click="removeSample(i)">×</button>
              </div>
            </div>
          </div>

          <div class="earc-media-foot-note">
            注：PV 宣传视频与官方缩略图暂不在此手动编辑，仍由「下载元数据」维护。
          </div>
        </template>

        <!-- ==================== 页签 5：插件配置（v0.7.0 v2） ==================== -->
        <template v-else-if="activeMtab === 'plugins'">
          <!-- 复用「版本管理」的当前版本选择器（同一个 activeKey 状态） -->
          <div class="earc-ver-switch">
            <span class="faint">当前版本：</span>
            <select v-model="activeKey">
              <option v-for="o in selectOptions" :key="o.key" :value="o.key">{{ o.label }}</option>
              <option v-if="newDraft" value="new">新建版本（草稿 · 未保存）</option>
            </select>
          </div>

          <div v-if="isDraftActive" class="earc-inline-note">
            新建版本的草稿尚未保存，请先在「版本管理」保存版本，再回来配置启动方式。
          </div>

          <template v-else-if="activeVersion && activeDraft">
            <!-- 当前启动项只读上下文条 -->
            <div class="exe-ctx-strip">
              <div class="exe-ctx-left">
                <span>当前启动项：</span>
                <span class="earc-type-tag">{{
                  launchSelItem ? extOf(launchSelItem.file_name) : "未指定"
                }}</span>
                <span
                  class="mono exe-ctx-name"
                  :title="launchSelItem ? launchSelItem.relative_path : ''"
                >
                  {{ launchSelItem ? launchSelItem.file_name : "可在「版本管理」指定" }}
                </span>
              </div>
              <button class="xs" @click="gotoVersionTab">前往版本管理修改</button>
            </div>

            <!-- 核心区块：启动方式与插件包装 -->
            <div class="lm-card" :class="{ locked: launchCfgLocked }">
              <div class="lm-sec-head">
                <span class="lm-sec-title">
                  启动方式与插件包装
                  <span class="help-dot" tabindex="0"
                    >?
                    <span class="help-pop">
                      • 不勾选任何项 = 原生直启
                      {{ launchSelItem?.file_name ?? "游戏启动项" }}。<br />
                      • 可多选外层环境（如 LE）与注入层（如 MTool），主程序会自动按
                      <b>环境层（外）→ 注入层（内）→ 游戏本体</b>
                      顺序串联，无需手动排序。<br />
                      • 「通过 Steam 启动」与「独立模式」插件会与其他项互斥。
                    </span>
                  </span>
                </span>
                <button
                  v-if="!launchCfgLocked && activeDraft.launchMode !== 'direct'"
                  class="xs"
                  @click="resetLaunchDirect"
                >
                  恢复原生直启
                </button>
              </div>

              <div v-if="launchCfgLocked" class="lm-lock-note">
                当前版本为压缩包型（未就绪），暂不可配置启动方式与插件包装。
              </div>

              <div class="lm-group-label">
                <span>主程序内置</span>
                <span>不勾选任何项时默认原生直启</span>
              </div>

              <label
                class="lm-option standalone"
                :class="{
                  checked: activeDraft.launchMode === 'steam',
                  disabled: launchCfgLocked,
                }"
              >
                <input
                  type="checkbox"
                  :checked="activeDraft.launchMode === 'steam'"
                  :disabled="launchCfgLocked"
                  @change="onSteamToggle(($event.target as HTMLInputElement).checked)"
                />
                <div class="lm-opt-body">
                  <div class="lm-opt-top">
                    <span class="lm-opt-name">通过 Steam 启动</span>
                    <span class="layer-badge standalone">独立协议 · 互斥</span>
                  </div>
                  <div class="lm-opt-desc">
                    调用 <code>steam://rungameid/&lt;AppID&gt;</code>
                    由 Steam 客户端拉起（解决 Steamworks DRM 闪退，启动等待放宽至 120s）。
                  </div>
                  <div
                    v-if="activeDraft.launchMode === 'steam'"
                    class="steam-subrow"
                    @click.stop
                  >
                    <div class="steam-input-line">
                      <span class="steam-input-label">Steam AppID：</span>
                      <input
                        v-model="activeDraft.steamAppid"
                        class="mono"
                        type="text"
                        placeholder="如 123456"
                        @click.stop
                      />
                      <span v-if="steamAppidHint" class="steam-meta-hint">{{ steamAppidHint }}</span>
                    </div>
                    <div v-if="!isSsdRepo" class="steam-hdd-warn">
                      ⚠ 当前位于 HDD 仓库：Steam 客户端仅会从本机 Steam 库目录启动，不会运行缓存池里的副本。
                    </div>
                  </div>
                </div>
              </label>

              <div class="lm-group-label">
                <span>已启用启动器插件（可组合勾选）</span>
                <span>来源：SakuPlugin/</span>
              </div>

              <div v-if="launchers.length" class="lm-grid">
                <label
                  v-for="l in launchers"
                  :key="l.key"
                  class="lm-option"
                  :class="[
                    l.layer,
                    { checked: launcherChecked(l.key), disabled: launcherDisabled(l) },
                  ]"
                  :title="
                    l.configured
                      ? l.description
                      : `缺少配置：${l.missingConfigKeys.join('、')}（前往「设置 → 扩展插槽」补全）`
                  "
                  @click="onLauncherCardClick(l)"
                >
                  <input
                    type="checkbox"
                    :checked="launcherChecked(l.key)"
                    :disabled="launcherDisabled(l)"
                    @change="toggleLauncher(l)"
                  />
                  <div class="lm-opt-body">
                    <div class="lm-opt-top">
                      <span class="lm-opt-name">{{ l.label }}</span>
                      <span class="layer-badge" :class="l.layer">{{ layerLabel(l.layer) }}</span>
                      <span v-if="!l.configured" class="cfg-pill warn">未配置路径</span>
                      <span v-else class="cfg-pill ok"><span class="dot-ok" />已就绪</span>
                    </div>
                    <div class="lm-opt-desc">{{ l.description || l.pluginName }}</div>
                  </div>
                </label>
              </div>
              <div v-else class="lm-empty">
                <span>
                  暂未检测到已启用的启动器插件，可在「设置 → 扩展插槽」安装 Locale Emulator /
                  MTool 等插件。
                </span>
              </div>

              <!-- 底部实时执行链路预览 -->
              <div class="chain-preview">
                <div class="chain-left">
                  <span class="chain-label">执行链路：</span>
                  <template v-for="(n, i) in chainPreview.nodes" :key="i">
                    <span v-if="i > 0" class="chain-arrow">→</span>
                    <span class="chain-node" :class="n.kind">{{ n.text }}</span>
                  </template>
                </div>
                <div class="chain-meta">{{ chainPreview.meta }}</div>
              </div>
            </div>
          </template>

          <div v-else class="earc-empty-guide">
            尚未识别到版本：先在「版本管理」新建或扫描版本，再回来配置启动方式。
          </div>
        </template>
      </div>

      <div class="earc-foot">
        <span class="earc-dirty" :class="{ dirty }">
          {{ dirty ? "● 有未保存的更改" : "所有更改均已同步" }}
        </span>
        <div class="earc-foot-btns">
          <button :disabled="saving" @click="requestClose">取消</button>
          <button class="primary" :disabled="saving" @click="saveAll">保存更改</button>
        </div>
      </div>
    </div>

    <Teleport to="body">
      <div
        v-if="mdHintOpen"
        class="md-modal-backdrop"
        role="dialog"
        aria-modal="true"
        aria-label="支持的 Markdown 格式子集"
        v-mask-close="() => (mdHintOpen = false)"
      >
        <div class="md-modal-card">
          <div class="md-modal-header">
            <div class="md-modal-title-group">
              <span class="md-modal-title">支持的 Markdown 格式子集</span>
              <span class="md-modal-tip">点击左侧语法胶囊可一键复制 · 小标题仅支持行内语法</span>
            </div>
            <button
              type="button"
              class="md-modal-close"
              title="关闭（Esc）"
              aria-label="关闭"
              @click="mdHintOpen = false"
            >
              ×
            </button>
          </div>
          <div class="md-modal-scroll">
            <MarkdownSubsetCard />
          </div>
        </div>
      </div>
    </Teleport>

    <ImportImageUrlDialog
      :open="urlImportTarget !== null"
      :title="urlImportTitle"
      :busy="urlImportBusy"
      :error="urlImportError"
      @close="closeUrlImport"
      @submit="submitUrlImport"
    />
  </div>
</template>
