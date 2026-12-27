<script setup lang="ts">
import { ref, computed, nextTick, onMounted, onUnmounted, watch } from "vue";
import Hls from "hls.js";
import { convertFileSrc } from "@tauri-apps/api/core";
import { openUrl } from "@tauri-apps/plugin-opener";
import type { UnlistenFn } from "@tauri-apps/api/event";
import {
  api,
  errorText,
  formatBytes,
  onPlayState,
  onScanFinished,
  onTransferProgress,
  onTransferState,
} from "../api";
import { askConfirm } from "../confirm";
import { startWritebackWithMissingFallback } from "../writeback";
import { FALLBACK_OPTION, normalizeWorkType } from "../homeFilterState";
import { renderNoteBody, renderNoteHeading } from "../noteMarkdown";
import { setContainerScrollTop } from "../scrollMemory";
import ArchiveToHddDialog from "../components/ArchiveToHddDialog.vue";
import EditArchiveDialog from "../components/EditArchiveDialog.vue";
import EvictionRecommendDialog from "../components/EvictionRecommendDialog.vue";
import LaunchConfigDialog from "../components/LaunchConfigDialog.vue";
import MetadataDialog from "../components/MetadataDialog.vue";
import WritebackDialog from "../components/WritebackDialog.vue";
import type {
  ChangelogDisplayStyle,
  CollectionRow,
  GameDetail,
  GameDirectLinks,
  GameVersionRow,
  LauncherInfo,
  PlayStateEvent,
  PlayStatus,
  ProviderChangelogStyle,
  RepositoryRow,
  TransferProgressEvent,
  TransferTaskView,
  VersionState,
  VideoAvailability,
} from "../types";

const props = defineProps<{
  gameId: number;
  /** v0.5.0：全部收藏夹（透传编辑档案弹窗的「所属收藏夹」勾选） */
  collections?: CollectionRow[];
}>();
const emit = defineEmits<{
  back: [];
  changed: [];
  toast: [text: string, error?: boolean];
  /** v0.5.0：收藏归属已保存（App 走 reloadCollections 轻量刷新） */
  collectionsChanged: [];
  /** v0.6.0：点击标准标签 → 主页按标签筛选 */
  jumpTag: [tagId: string];
  /** v0.6.0：点击标准作品类型 → 主页按作品类型筛选 */
  jumpWorkType: [rawWorkType: string];
  /** v0.6.0：点击社团 / 系列名 → 主页按关键词搜索（不写入搜索历史） */
  jumpSearch: [keyword: string];
}>();

const detail = ref<GameDetail | null>(null);
const imgFailed = ref(false);
const rescanning = ref(false);

// 运行时状态（v2 搬运 / v2.1 回写）
const versionStates = ref<Record<number, VersionState>>({});
const liveProgress = ref<Record<number, TransferProgressEvent>>({});
const busyVersion = ref(0);

// 编辑档案弹窗（接管版本配置 / 新建 / 删除）
const editOpen = ref(false);
/** v0.7.0 v2：打开时停留的页签（「调整启动方式」直达插件配置；「去编辑」直达直达链接） */
const editTab = ref<"version" | "details" | "plugins">("version");
const editDetailSub = ref<"detail" | "changelog" | "notes" | "links">("detail");

// v0.6.0 v2：启动项专门小弹窗（已缓存但未配置启动项时取代编辑档案入口）
const launchOpen = ref(false);
const launchVersion = ref<GameVersionRow | null>(null);

// 区域 3：版本切换（v0.6.0：切换即写库，覆盖式串行队列保证最终落库值 = 最后一次点击）
const selectedVerId = ref(0);
const verMenuOpen = ref(false);

// 变更组勾选弹窗
const dialogOpen = ref(false);
const dialogTaskId = ref(0);

// v0.9.0：缓存池空间不足 · 智能淘汰推荐弹窗
const evictOpen = ref(false);
const evictVersionId = ref<number | null>(null);
const evictVersion = ref<GameVersionRow | null>(null);

// v0.8.0：SSD → HDD 入库弹窗与活跃入库任务（version_id 为 NULL，需按 game_id 追踪）
const archiveOpen = ref(false);
const archiveTask = ref<TransferTaskView | null>(null);

// v0.3.0：详情页元数据、灯箱与 Tab 状态
const metaDialogOpen = ref(false);
const activeTab = ref<"detail" | "changelog" | "notes" | "links">("detail");
const directLinks = ref<GameDirectLinks | null>(null);
const copiedKey = ref<string | null>(null);
let copiedTimer: number | null = null;

async function loadDirectLinks() {
  try {
    directLinks.value = await api.getGameDirectLinks(props.gameId);
  } catch {
    directLinks.value = null;
  }
}

async function openLinkDir(path: string | null | undefined) {
  if (!path) return;
  try {
    await api.openInExplorer(path);
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function openLinkUrl(url: string | null | undefined) {
  if (!url) return;
  try {
    await openUrl(url);
  } catch {
    emit("toast", "外链不可达，请检查网络代理设置", true);
  }
}

async function copyLinkText(val: string | null | undefined, key: string) {
  if (!val) return;
  try {
    await navigator.clipboard.writeText(val);
    copiedKey.value = key;
    if (copiedTimer !== null) window.clearTimeout(copiedTimer);
    copiedTimer = window.setTimeout(() => {
      if (copiedKey.value === key) copiedKey.value = null;
    }, 1200);
    emit("toast", `已复制：${val}`);
  } catch {
    emit("toast", "复制失败，请检查剪贴板权限", true);
  }
}
const activeMediaIdx = ref(0);
const videoPlaying = ref(false);
const videoStates = ref<VideoAvailability[]>([]);
const zoomImage = ref<{ src: string; label: string } | null>(null);
const thumbsTrackEl = ref<HTMLElement | null>(null);

function openZoom(src: string, label: string) {
  if (!src) return;
  zoomImage.value = { src, label };
}

function closeZoom() {
  zoomImage.value = null;
}
/** 已确认加载失败的视频封面地址（破图时自动降级到首帧 / 主封面） */
const failedPosters = ref<Set<string>>(new Set());

type LightboxItem =
  | {
      kind: "video";
      label: string;
      url: string;
      localPath: string | null;
      localOk: boolean;
      /** 视频专属封面：本地缩略图 → 远程缩略图 → null（走首帧兜底） */
      poster: string | null;
    }
  | { kind: "image"; label: string; src: string };

const meta = computed(() => detail.value?.metadata ?? null);
const hasMetadata = computed(() => Boolean(meta.value));
const isUserRating = computed(
  () => detail.value?.user_rating !== null && detail.value?.user_rating !== undefined,
);
const effectiveRating = computed<number | null>(
  () => detail.value?.user_rating ?? meta.value?.rating ?? null,
);
const ratingTooltip = computed(() => {
  const u = detail.value?.user_rating;
  const c = meta.value?.rating;
  if (u !== null && u !== undefined) {
    return c !== null && c !== undefined
      ? `用户评分 ${u.toFixed(2)}（社区评分 ${c.toFixed(2)}）`
      : `用户评分 ${u.toFixed(2)}`;
  }
  if (c !== null && c !== undefined) return `社区评分 ${c.toFixed(2)}`;
  return "暂无评分";
});

// ---------------------------------------------------------------------------
// v0.6.0 v2：我的随笔（独立于在线元数据，全空段落视为无内容）
// ---------------------------------------------------------------------------

const userNotes = computed(() => detail.value?.user_notes ?? []);

/** 只保留至少有一个非空字段的段落（标题 / 正文 / 配图任一） */
const validUserNotes = computed(() =>
  userNotes.value.filter(
    (sec) =>
      Boolean((sec.heading ?? "").trim()) || Boolean(sec.body.trim()) || sec.images.length > 0,
  ),
);

const hasUserNotes = computed(() => validUserNotes.value.length > 0);

/**
 * v0.6.0 v3：阅读态外链点击委托。
 * 命中随笔/更新日志渲染块中的 `a[data-external-url]` 时阻止默认跳转，改用系统浏览器打开（仅 http/https）。
 */
function onNoteLinkClick(e: MouseEvent) {
  const target = e.target;
  if (!(target instanceof Element)) return;
  const anchor = target.closest("a[data-external-url]");
  if (!anchor) return;
  e.preventDefault();
  const url = anchor.getAttribute("data-external-url") ?? "";
  if (!/^https?:\/\//i.test(url)) return;
  void openUrl(url).catch(() => {
    emit("toast", "外链不可达，请检查网络代理设置", true);
  });
}

// ---------------------------------------------------------------------------
// 更新说明展示样式（auto / compact / article）与展开状态
// ---------------------------------------------------------------------------

const changelogDisplayStyle = ref<ChangelogDisplayStyle>("auto");
const providerStyleMap = ref<Record<string, ProviderChangelogStyle>>({
  steam: "article",
});
const expandedChangelogs = ref<Set<number>>(new Set());

async function loadChangelogPreferences() {
  try {
    const [style, providers] = await Promise.all([
      api.getChangelogDisplayStyle().catch(() => "auto" as ChangelogDisplayStyle),
      api.getActiveProviders().catch(() => []),
    ]);
    changelogDisplayStyle.value = style;
    const map: Record<string, ProviderChangelogStyle> = { steam: "article" };
    for (const p of providers) {
      const pStyle: ProviderChangelogStyle = p.changelogStyle === "article" ? "article" : "compact";
      map[p.id] = pStyle;
      for (const sub of p.subSources ?? []) {
        map[sub.id] = sub.changelogStyle === "article" ? "article" : pStyle;
      }
    }
    providerStyleMap.value = map;
  } catch {
    /* 偏好加载失败不影响详情页展示 */
  }
}

const effectiveChangelogStyle = computed<ProviderChangelogStyle>(() => {
  if (changelogDisplayStyle.value === "compact") return "compact";
  if (changelogDisplayStyle.value === "article") return "article";
  const src = meta.value?.source ?? "";
  return providerStyleMap.value[src] ?? "compact";
});

function isChangelogExpanded(idx: number): boolean {
  return expandedChangelogs.value.has(idx);
}

function toggleChangelogItem(idx: number) {
  const next = new Set(expandedChangelogs.value);
  if (next.has(idx)) {
    next.delete(idx);
  } else {
    next.add(idx);
  }
  expandedChangelogs.value = next;
}

function expandAllChangelogs(expand: boolean) {
  if (!expand) {
    expandedChangelogs.value = new Set();
    return;
  }
  const len = meta.value?.changelog.length ?? 0;
  expandedChangelogs.value = new Set(Array.from({ length: len }, (_, i) => i));
}

function changelogPreviewText(raw: string): string {
  const flat = raw
    .replace(/^#{1,3}\s+/gm, "")
    .replace(/[`*_~]/g, "")
    .replace(/\s+/g, " ")
    .trim();
  return flat || "（暂无正文）";
}

// 随笔被清空后（无论从哪个入口触发刷新），停留在该 Tab 时自动回退
watch(hasUserNotes, (has) => {
  if (!has && activeTab.value === "notes") activeTab.value = "detail";
});

/** 直接使用后端按当前激活词表（core ∪ 已启用插件）解析好的展示标签，与首页卡片保持单一真源 */
const displayTags = computed(() => detail.value?.meta_tags ?? []);

// ---------------------------------------------------------------------------
// v0.6.0（目标四）：可点击元数据项 → 主页直达筛选 / 搜索
// ---------------------------------------------------------------------------

/** 带标准 `genre_id` 的展示标签（v0.6.0 新增；为空时回退 `displayTags` 只读展示） */
const tagItems = computed(() => detail.value?.meta_tag_items ?? []);
/** 作品类型是否可点击：仅标准值（非空且不落入「其他/未分类」桶） */
const workTypeClickable = computed(() => {
  const normalized = normalizeWorkType(meta.value?.work_type ?? null);
  return normalized !== null && normalized !== FALLBACK_OPTION;
});

function onClickWorkType() {
  if (!workTypeClickable.value) return;
  emit("jumpWorkType", meta.value?.work_type ?? "");
}

function onClickMaker() {
  const name = meta.value?.maker_name?.trim();
  if (!name) return;
  emit("jumpSearch", name);
}

function onClickSeries() {
  const name = meta.value?.series_name?.trim();
  if (!name) return;
  emit("jumpSearch", name);
}

/** 平台原始标签（只读；仅兜未归入统一词表的零散平台词） */
const rawTags = computed(() => meta.value?.raw_tags ?? []);
const lightboxItems = computed<LightboxItem[]>(() => {
  const items: LightboxItem[] = [];
  const m = meta.value;
  if (m) {
    // 多视频支持：全部 PV 都进灯箱与底部缩略图条
    m.videos.forEach((v, idx) => {
      const vCheck = videoStates.value.find((x) => x.url === v.url);
      items.push({
        kind: "video",
        label: v.title || (m.videos.length > 1 ? `PV ${idx + 1}` : "PV 宣传片"),
        url: v.url,
        localPath: v.local_path,
        localOk: vCheck ? vCheck.local_ok : Boolean(v.local_path),
        poster: v.thumb_local ? convertFileSrc(v.thumb_local) : v.thumb_url || null,
      });
    });
    const covPath = m.cover_local || detail.value?.cover_path;
    if (covPath) {
      items.push({ kind: "image", label: "高清主封面", src: convertFileSrc(covPath) });
    }
    m.samples.forEach((s, idx) => {
      const src = s.local_path ? convertFileSrc(s.local_path) : s.url;
      items.push({ kind: "image", label: `样本图 ${idx + 1}`, src });
    });
  } else if (detail.value?.cover_path && !imgFailed.value) {
    items.push({
      kind: "image",
      label: "封面",
      src: convertFileSrc(detail.value.cover_path),
    });
  }
  return items;
});

const currentLightbox = computed(() => lightboxItems.value[activeMediaIdx.value] ?? lightboxItems.value[0] ?? null);

const activeVideoSrc = computed(() => {
  const cur = currentLightbox.value;
  if (!cur || cur.kind !== "video") return null;
  if (cur.localPath && cur.localOk) return convertFileSrc(cur.localPath);
  return cur.url;
});

/** HLS 流媒体地址（WebView2 原生 <video> 不支持 .m3u8，需 hls.js 挂载） */
const isHls = computed(() => {
  const src = activeVideoSrc.value?.toLowerCase() ?? "";
  return src.includes(".m3u8");
});

/** 视频是否可内嵌播放（.mp4 / .webm / Tauri asset 协议，以及 HLS .m3u8 由 hls.js 挂载） */
const embeddableVideo = computed(() => {
  const src = activeVideoSrc.value;
  if (!src) return false;
  if (src.startsWith("asset:")) return true;
  if (isHls.value) return true;
  const lower = src.toLowerCase();
  return lower.includes(".mp4") || lower.includes(".webm");
});

/** 视频专属封面（加载失败时置空，自动降级到首帧 / 主封面） */
const videoPosterSrc = computed(() => {
  const cur = currentLightbox.value;
  if (!cur || cur.kind !== "video") return null;
  return posterOk(cur.poster) ? cur.poster : null;
});

/** 页面级兜底封面：元数据主封面本地文件 → 库中 cover_path */
const fallbackCoverSrc = computed(() => {
  const p = meta.value?.cover_local || detail.value?.cover_path;
  return p ? convertFileSrc(p) : null;
});

/** 首帧预览地址：无 # 时拼 #t=0.1，只抓元数据 + 首帧，不整段下载（HLS 不适用） */
const videoPreviewSrc = computed(() => {
  const src = activeVideoSrc.value;
  if (!src || !embeddableVideo.value || isHls.value) return null;
  return src.includes("#") ? src : `${src}#t=0.1`;
});

// v0.4.0：HLS 播放（hls.js 动态挂载 / 销毁）
const videoEl = ref<HTMLVideoElement | null>(null);
let hls: Hls | null = null;

function destroyHls() {
  if (hls) {
    hls.destroy();
    hls = null;
  }
}

async function startHls() {
  destroyHls();
  const src = activeVideoSrc.value;
  if (!src || !isHls.value) return;
  await nextTick();
  const el = videoEl.value;
  if (!el) return;
  if (Hls.isSupported()) {
    hls = new Hls({ maxBufferLength: 30 });
    hls.loadSource(src);
    hls.attachMedia(el);
    hls.on(Hls.Events.ERROR, (_evt, data) => {
      if (!data.fatal) return;
      destroyHls();
      videoPlaying.value = false;
      emit("toast", "在线流媒体加载失败（需联网 / 日区代理），已切换为封面预览", true);
    });
  } else if (el.canPlayType("application/vnd.apple.mpegurl")) {
    el.src = src;
  } else {
    videoPlaying.value = false;
    emit("toast", "当前环境不支持 HLS 播放，请使用「在浏览器中打开」", true);
  }
}

watch(
  () => [videoPlaying.value, activeVideoSrc.value] as const,
  ([playing, src]) => {
    if (playing && src && isHls.value) {
      void startHls();
    } else {
      destroyHls();
    }
  },
);

onUnmounted(() => destroyHls());

function posterOk(src: string | null | undefined): boolean {
  return Boolean(src && !failedPosters.value.has(src));
}

function onPosterError(src: string | null | undefined) {
  if (!src) return;
  const next = new Set(failedPosters.value);
  next.add(src);
  failedPosters.value = next;
}

const creatorRows = computed(() => {
  const m = meta.value;
  if (!m) return [] as Array<[string, string]>;
  const rows: Array<[string, string]> = [];
  if (m.creators.illust_by.length) rows.push(["原画", m.creators.illust_by.join(" / ")]);
  if (m.creators.scenario_by.length) rows.push(["脚本", m.creators.scenario_by.join(" / ")]);
  if (m.creators.voice_by.length) rows.push(["声优", m.creators.voice_by.join(" / ")]);
  if (m.creators.music_by.length) rows.push(["音乐", m.creators.music_by.join(" / ")]);
  if (m.age_category) rows.push(["年龄分级", m.age_category]);
  return rows;
});

function selectLightbox(i: number) {
  activeMediaIdx.value = i;
  videoPlaying.value = false;
  const cur = lightboxItems.value[i];
  if (cur && cur.kind === "video" && cur.localPath && !cur.localOk) {
    emit("toast", "本地视频资源缺失或损坏，已自动切换为外链兜底", true);
  }
  void nextTick(() => {
    const el = thumbsTrackEl.value?.children[i] as HTMLElement | undefined;
    el?.scrollIntoView({ behavior: "smooth", inline: "nearest", block: "nearest" });
  });
}

function stepLightbox(delta: number) {
  const n = lightboxItems.value.length;
  if (n <= 1) return;
  const next = (activeMediaIdx.value + delta + n) % n;
  selectLightbox(next);
}

function toggleVideoPlay() {
  const cur = currentLightbox.value;
  if (!cur || cur.kind !== "video") return;
  if (cur.localPath && !cur.localOk) {
    emit("toast", "本地视频资源缺失，已使用外链播放（若无法加载请检查网络代理设置）", true);
  }
  if (!embeddableVideo.value) {
    emit("toast", "该视频源不支持内嵌播放，请使用「在浏览器中打开」", true);
    return;
  }
  videoPlaying.value = !videoPlaying.value;
}

async function openVideoExternal(url: string) {
  try {
    await openUrl(url);
  } catch {
    emit("toast", "外链不可达，请检查网络代理设置", true);
  }
}

async function onMetaSaved(msg: string) {
  await load();
  emit("changed");
  emit("toast", msg);
}

async function onArchiveSaved(msg: string) {
  editOpen.value = false;
  await load();
  emit("changed");
  emit("toast", msg);
}

async function onArchiveRefresh() {
  await load();
  emit("changed");
}

/** v0.8.0：入库任务已入队 → 关闭弹窗、提示前往搬运页、刷新本地状态 */
async function onArchiveStarted() {
  archiveOpen.value = false;
  emit("toast", "已开始入库，可前往搬运页查看进度");
  await load();
  emit("changed");
}

/**
 * v0.8.0：入库完成后刷新当前详情页。
 * 重名归并会删除源档案行（并入目标 HDD 游戏），此时 getGame 失败 → 返回来源列表。
 */
async function reloadAfterArchiveDone() {
  try {
    const d = await api.getGame(props.gameId);
    detail.value = d;
    repoOffline.value = false;
    void loadRepoState();
    syncSelectedVer();
    await loadStates();
    await loadArchiveTask();
  } catch {
    emit("changed");
    emit("toast", "源档案已并入目标 HDD 游戏");
    emit("back");
  }
}

/** v0.6.0 v2：启动项弹窗关闭（取消 / × / 遮罩 / ESC 均走这里，本地暂存随之丢弃） */
function closeLaunchConfig() {
  launchOpen.value = false;
  launchVersion.value = null;
}

/** v0.6.0 v2：启动项已保存 → 刷新详情，主按钮随 hasLaunchItem 变为「▶ 启动游戏」 */
async function onLaunchConfigSaved() {
  closeLaunchConfig();
  await load();
  emit("changed");
}

let unlisten: UnlistenFn | null = null;
let unProgress: UnlistenFn | null = null;
let unState: UnlistenFn | null = null;
let unPlay: UnlistenFn | null = null;

const versions = computed(() => detail.value?.versions ?? []);

const currentVersion = computed<GameVersionRow | null>(
  () => versions.value.find((v) => v.id === selectedVerId.value) ?? versions.value[0] ?? null,
);

const currentTask = computed(() => {
  const v = currentVersion.value;
  return v ? taskOf(v) : null;
});

const currentCached = computed(() => {
  const v = currentVersion.value;
  return v ? Boolean(versionStates.value[v.id]?.cached) : false;
});

const currentProgress = computed(() => {
  const v = currentVersion.value;
  return v ? progressOf(v) : null;
});

// ---------------------------------------------------------------------------
// v0.7.0：仓库类型（本机 SSD 原地直玩 / HDD 缓存池）
// ---------------------------------------------------------------------------

/** 所属仓库为 SSD：不走缓存池，直接原地启动 */
const isSsdRepo = computed(() => detail.value?.repo_storage_type === "ssd");
/** 所属仓库当前是否离线（取最近一次探测结果，不主动触发探测） */
const repoOffline = ref(false);
/** 仓库列表（供入库弹窗选择 HDD 目标仓库）与所属仓库可达路径（跨盘判断） */
const repositories = ref<RepositoryRow[]>([]);
const repoResolvedPath = ref<string | null>(null);

/** v0.8.0：可作为入库目标的 HDD 仓库 */
const hddRepos = computed(() =>
  repositories.value.filter(
    (r) => r.storage_type === "hdd" && r.id !== detail.value?.repository_id,
  ),
);

async function loadRepoState() {
  const repoId = detail.value?.repository_id;
  if (repoId === undefined) return;
  try {
    const list = await api.listRepositories();
    repositories.value = list;
    const mine = list.find((r) => r.id === repoId);
    repoOffline.value = Boolean(mine?.is_offline);
    repoResolvedPath.value = mine?.resolved_path ?? null;
  } catch {
    // 仓库状态读取失败不阻断详情页，仅影响离线与入库入口提示
    repoOffline.value = false;
    repoResolvedPath.value = null;
  }
}

/** v0.8.0：当前档案的活跃入库任务（archive 无 version_id，按 game_id + 活跃状态判定） */
async function loadArchiveTask() {
  try {
    const list = await api.listTransfers();
    archiveTask.value =
      list.find(
        (t) =>
          t.direction === "archive" &&
          t.game_id === props.gameId &&
          (t.status === "queued" ||
            t.status === "running" ||
            t.status === "paused" ||
            t.status === "waiting_confirm"),
      ) ?? null;
  } catch {
    // 任务列表读取失败不影响详情页；入口按钮按无活跃任务处理，预检/命令仍会兜底
    archiveTask.value = null;
  }
}

/** v0.8.0：该档案下是否有版本处于启动中 / 游玩中（入库与启动互斥的前端判据） */
const gameRunning = computed(() => versions.value.some((v) => playBusyOf(v)));

/** 入库入口禁用原因（空串 = 可用） */
const archiveBlockReason = computed(() => {
  if (!isSsdRepo.value) return "";
  if (gameRunning.value) return "请先关闭正在运行的游戏";
  if (archiveTask.value) return "入库任务进行中";
  if (repoOffline.value) return "仓库未连接";
  if (versions.value.length === 0) return "没有可入库的版本";
  return "";
});

/** SSD 仓库的启动拦截原因（archive 另有独立「未就绪」口径） */
function ssdBlockReason(v: GameVersionRow): string | null {
  if (!isSsdRepo.value) return null;
  if (repoOffline.value) return "仓库未连接";
  if (v.status === "missing") return "版本目录已缺失";
  return null;
}

/** 主按钮悬停提示 */
function launchHint(v: GameVersionRow): string {
  if (archiveTask.value) return "该游戏正在移入 HDD 仓库，完成后再启动";
  const reason = ssdBlockReason(v);
  if (reason === "仓库未连接") return "仓库未连接：请检查该仓库的盘符 / IP / 主机名是否可达";
  if (reason === "版本目录已缺失") return "版本目录已缺失：请重扫该档案或检查仓库内目录";
  if (isSsdRepo.value || (!taskOf(v) && versionStates.value[v.id]?.cached)) {
    return canLaunch(v) ? "启动游戏" : "在启动配置中配置启动项";
  }
  return "";
}

/** 当前选中的启动项（即便已失效也返回，用于区分「未配置」与「已失效」） */
const selectedExe = computed(() => {
  const v = currentVersion.value;
  return v?.executables.find((e) => e.is_selected) ?? null;
});

const launchExe = computed(() => selectedExe.value?.file_name ?? "");
/** v0.6.0 v2：选中项已被重扫标记为失效（文件不在原处） */
const launchExeInvalid = computed(() => Boolean(selectedExe.value?.invalid));

// ---------------------------------------------------------------------------
// v0.7.0 v2：当前版本的启动方式摘要（非原生直启时提示实际链路）
// ---------------------------------------------------------------------------

/** 已启用插件提供的启动器（用于把 `<plugin_id>:<launcher_id>` 还原成可读名称） */
const launchers = ref<LauncherInfo[]>([]);

async function loadLaunchers() {
  try {
    launchers.value = await api.listActiveLaunchers();
  } catch {
    launchers.value = [];
  }
}

function launcherInfoOf(key: string): LauncherInfo | null {
  return launchers.value.find((l) => l.key === key) ?? null;
}

/** v0.7.0：启动区右侧迷你 Tab（概览 / 启动配置） */
const launchTab = ref<"overview" | "config">("overview");
watch(
  () => props.gameId,
  () => {
    launchTab.value = "overview";
  },
);

/** 左侧启动按钮旁的轻量启动方式徽标（原生直启时不展示） */
const launchModeBadge = computed(() => {
  const v = currentVersion.value;
  if (!v) return "";
  const mode = v.launch_mode ?? "direct";
  if (mode === "steam") return "via Steam";
  if (mode !== "plugins") return "";
  const ids = v.launcher_ids ?? [];
  if (ids.length === 0) return "via 插件";
  const infos = ids.map(launcherInfoOf).filter((x): x is LauncherInfo => Boolean(x));
  if (infos.length === 0) return "via 插件";
  const standalone = infos.find((l) => l.layer === "standalone");
  if (standalone) return `via ${standalone.label}`;
  const envs = infos.filter((l) => l.layer === "env");
  const hooks = infos.filter((l) => l.layer === "hook");
  return `via ${[...envs, ...hooks].map((l) => l.label).join(" + ")}`;
});

/** 「启动配置」Tab 是否需要红点提示（未配置且非 Steam 协议启动，或启动项已失效） */
const launchConfigNeedsAttn = computed(() =>
  Boolean(currentVersion.value && !canLaunch(currentVersion.value)),
);

const canEditLaunchExe = computed(() => {
  const v = currentVersion.value;
  if (!v || v.game_type === "archive") return false;
  return isSsdRepo.value || currentCached.value;
});

const editLaunchExeTitle = computed(() => {
  const v = currentVersion.value;
  if (!v) return "";
  if (v.game_type === "archive") return "压缩包型版本暂不支持配置启动项";
  if (!isSsdRepo.value && !currentCached.value) return "请先搬运到缓存池后再配置启动项";
  return "调整启动项";
});

function openLaunchConfigModal() {
  const v = currentVersion.value;
  if (!v || !canEditLaunchExe.value) return;
  launchVersion.value = v;
  launchOpen.value = true;
}

/**
 * 「启动游戏」按钮下方的启动方式摘要（克制一行）：空串 = 原生直启，无需提示。
 * 例：「将通过：LE + MTool 启动」/「将通过：Steam 启动」/「将通过：仅打开 MTool 主页」。
 */
const launchModeSummary = computed(() => {
  const v = currentVersion.value;
  if (!v) return "";
  const mode = v.launch_mode ?? "direct";
  if (mode === "steam") return "将通过：Steam 启动";
  if (mode !== "plugins") return "";
  const ids = v.launcher_ids ?? [];
  if (ids.length === 0) return "将通过：插件启动（尚未选择启动器）";
  const infos = ids.map(launcherInfoOf).filter((x): x is LauncherInfo => Boolean(x));
  if (infos.length === 0) return "将通过：插件启动（启动器已失效，请重新配置）";
  // 独立模式（如仅打开 MTool 主页）单独成链，不与 env/hook 组合
  const standalone = infos.find((l) => l.layer === "standalone");
  if (standalone) return `将通过：${standalone.label}`;
  // 与后端一致：env（外）→ hook（内）
  const envs = infos.filter((l) => l.layer === "env");
  const hooks = infos.filter((l) => l.layer === "hook");
  const ordered = [...envs, ...hooks];
  return `将通过：${ordered.map((l) => l.label).join(" + ")} 启动`;
});

// ---------------------------------------------------------------------------
// v0.5.0：游玩状态与统计（次数 / 累计时长）
// ---------------------------------------------------------------------------

/** 单个版本的游玩状态（后端会话未建立即 idle） */
function playStatusOf(v: GameVersionRow): PlayStatus {
  return versionStates.value[v.id]?.play_status ?? "idle";
}

/** 启动中 / 游玩中：禁用启动按钮与「移出缓存」 */
function playBusyOf(v: GameVersionRow): boolean {
  return playStatusOf(v) !== "idle";
}

const currentPlay = computed(() => {
  const v = currentVersion.value;
  return {
    status: v ? playStatusOf(v) : ("idle" as PlayStatus),
    busy: v ? playBusyOf(v) : false,
    count: v?.play_count ?? 0,
    secs: v?.play_duration_secs ?? 0,
  };
});

/** 统一格式：`{H}h{M}min{S}s`（未满 1 小时也补齐，保持口径一致） */
function formatPlayDuration(total: number): string {
  const secs = Math.max(0, Math.floor(total || 0));
  const h = Math.floor(secs / 3600);
  const m = Math.floor((secs % 3600) / 60);
  const s = secs % 60;
  return `${h}h${m}min${s}s`;
}

/** 游玩记录为空 = 从未通过 SakuGame 启动过 */
const currentPlayEmpty = computed(() => currentPlay.value.count === 0 && currentPlay.value.secs === 0);

/** 只刷新版本详情里的次数 / 时长，不重置灯箱与视频播放态 */
async function refreshVersionStats() {
  try {
    detail.value = await api.getGame(props.gameId);
  } catch {
    /* 统计刷新失败不打扰用户，下一轮事件会再刷 */
  }
}

async function onPlayStateEvent(ev: PlayStateEvent) {
  await loadStates();
  await refreshVersionStats();
  if (ev.reason === "timeout") emit("toast", "未检测到游戏进程", true);
}

/**
 * 是否有可用的启动项。
 * v0.6.0 v2：选中项已被重扫标记为失效时同样视为「待配置」，
/** 判断当前版本是否已满足启动条件（本地启动项有效，或已配置 Steam AppID） */
function canLaunch(v: GameVersionRow): boolean {
  if ((v.launch_mode ?? "direct") === "steam" && Boolean((v.steam_appid ?? "").trim())) {
    return true;
  }
  return hasLaunchItem(v);
}

/**
 * 是否已选好有效启动项（与 `launchConfigNeedsAttn` 同口径：排除已失效项，
 * 避免按钮停在「▶ 启动」却一点就启动失败。
 */
function hasLaunchItem(v: GameVersionRow) {
  return v.executables.some((e) => e.is_selected && !e.invalid);
}

// ---------------------------------------------------------------------------
// 数据加载
// ---------------------------------------------------------------------------

async function load() {
  try {
    const d = await api.getGame(props.gameId);
    detail.value = d;
    // 先复位离线态，避免切档案时沿用上一个仓库的判定
    repoOffline.value = false;
    void loadRepoState();
    activeMediaIdx.value = 0;
    videoPlaying.value = false;
    expandedChangelogs.value = new Set();
    void loadChangelogPreferences();
    if (d.metadata && d.metadata.videos.length > 0) {
      videoStates.value = await api.checkGameVideos(props.gameId).catch(() => []);
      if (videoStates.value.some((v) => v.local_path && !v.local_ok)) {
        emit("toast", "检测到本地视频资源缺失，将使用外链兜底", true);
      }
    } else {
      videoStates.value = [];
    }
    if (activeTab.value === "changelog" && !(d.metadata?.changelog?.length)) {
      activeTab.value = "detail";
    }
    // v0.6.0 v2：随笔清空（或仅剩全空段落）后隐藏 Tab 并回退
    if (activeTab.value === "notes" && !hasUserNotes.value) {
      activeTab.value = "detail";
    }
    syncSelectedVer();
    await loadStates();
    await loadArchiveTask();
    void loadDirectLinks();
    // v0.7.0 v2：启动方式摘要需要启动器展示名（插件停用也不阻断详情页）
    void loadLaunchers();
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

/** 保证区域 3 的视图版本始终有效（优先沿用库里的选中版本） */
function syncSelectedVer() {
  const list = versions.value;
  if (list.length === 0) {
    selectedVerId.value = 0;
    return;
  }
  if (list.some((v) => v.id === selectedVerId.value)) return;
  const preferred = detail.value?.selected_version_id;
  const hit = list.find((v) => v.id === preferred);
  selectedVerId.value = hit ? hit.id : list[0].id;
}

async function loadStates() {
  try {
    const states = await api.getVersionStates(props.gameId);
    const map: Record<number, VersionState> = {};
    for (const s of states) map[s.version_id] = s;
    versionStates.value = map;
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

// ---------------------------------------------------------------------------
// 版本状态（缓存池 SSD / 仓库 HDD / 执行中）
// ---------------------------------------------------------------------------

type Position = "ssd" | "hdd" | "busy";

/** 只返回"进行中"的任务；done / cancelled 视为无任务（否则主按钮会被卡住） */
function taskOf(v: GameVersionRow) {
  const task = versionStates.value[v.id]?.task ?? null;
  if (!task) return null;
  if (task.status === "done" || task.status === "cancelled") return null;
  return task;
}

function positionOf(v: GameVersionRow): Position {
  const task = taskOf(v);
  if (task && task.status !== "done" && task.status !== "cancelled") return "busy";
  // v0.7.0：SSD 仓库原地直玩——没有缓存池副本，但运行时同样算「本机就绪」
  if (isSsdRepo.value) return "ssd";
  if (versionStates.value[v.id]?.cached) return "ssd";
  return "hdd";
}

/** 执行中徽章文案 */
function busyTextOf(v: GameVersionRow): string {
  const task = taskOf(v);
  if (!task) return "";
  if (task.status === "queued") return "排队中";
  if (task.status === "paused") return "已暂停";
  if (task.status === "error") return "出错";
  if (task.status === "waiting_confirm") {
    return task.keep_cache ? "待确认同步" : "待确认回写";
  }
  const bar = progressOf(v);
  if (task.direction === "writeback") {
    if (task.keep_cache) {
      switch (task.stage) {
        case "detect":
          return "检测变动中";
        case "extract":
          return "提取同步文件中";
        case "store":
          return "同步存档中";
      }
      return "同步存档中";
    }
    switch (task.stage) {
      case "detect":
        return "检测变更组中";
      case "extract":
        return "提取变更组中";
      case "clean":
        return "移除缓存副本中";
      case "store":
        return "回写中";
    }
    return "回写中";
  }
  switch (task.stage) {
    case "inject":
      return "注入变更组中";
    case "baseline":
      return "生成初始记录中";
  }
  const pct = bar?.pct ?? 0;
  return pct >= 100 ? "收尾中" : `搬运中 ${pct.toFixed(0)}%`;
}

/** 下拉选项 / 卡片右侧徽章文案 */
function badgeText(v: GameVersionRow): string {
  if (v.game_type === "archive") return "压缩包";
  // v0.7.0：SSD 仓库原地直玩；HDD 已缓存才是「缓存池 SSD」
  if (isSsdRepo.value) return "本机 SSD";
  const pos = positionOf(v);
  if (pos === "busy") return busyTextOf(v);
  return pos === "ssd" ? "缓存池 SSD" : "仓库 HDD";
}

function progressOf(v: GameVersionRow) {
  const task = taskOf(v);
  if (!task) return null;
  const ev = liveProgress.value[task.task_id];
  const written = ev?.written_bytes ?? task.written_bytes;
  const total = ev?.total_bytes ?? task.total_bytes;
  const pct = total > 0 ? Math.min(100, (written / total) * 100) : 0;
  return { written, total, pct, speed: ev?.speed_bps ?? 0 };
}

/** 不可中断阶段（方案：注入 / 提取 / 清理 / 存储） */
function lockedStage(v: GameVersionRow) {
  const s = taskOf(v)?.stage;
  return s === "inject" || s === "baseline" || s === "extract" || s === "clean" || s === "store";
}

// ---------------------------------------------------------------------------
// 区域 3：版本切换与主操作
// ---------------------------------------------------------------------------

// v0.6.0：版本选择写入队列（覆盖式串行：同一时刻最多 1 个在飞，槽位只留最后一次点击）
let writeInFlight = false;
let pendingGameId: number | null = null;
let pendingVersionId: number | null = null;
let queueIdle: Promise<void> = Promise.resolve();
let resolveQueueIdle: (() => void) | null = null;

async function drainSelectionQueue() {
  if (writeInFlight) return;
  writeInFlight = true;
  try {
    while (pendingVersionId !== null && pendingGameId !== null) {
      const gameId = pendingGameId;
      const versionId = pendingVersionId;
      pendingGameId = null;
      pendingVersionId = null;
      try {
        await api.setSelectedVersion(gameId, versionId);
        // 不整页 load()：只本地同步库值，避免重置灯箱与视频播放态
        if (detail.value) detail.value.selected_version_id = versionId;
      } catch (e) {
        emit("toast", errorText(e), true);
        if (detail.value) {
          selectedVerId.value = detail.value.selected_version_id ?? selectedVerId.value;
        }
      }
    }
  } finally {
    writeInFlight = false;
    resolveQueueIdle?.();
    resolveQueueIdle = null;
  }
}

/** 入队一次版本选择写入；返回的 Promise 在队列彻底清空后 resolve（供启动前兜底等待） */
function enqueueSelectedVersion(gameId: number, versionId: number): Promise<void> {
  pendingGameId = gameId;
  pendingVersionId = versionId;
  if (!resolveQueueIdle) {
    queueIdle = new Promise<void>((resolve) => {
      resolveQueueIdle = resolve;
    });
  }
  void drainSelectionQueue();
  return queueIdle;
}

function selectVersion(id: number) {
  verMenuOpen.value = false;
  if (id === selectedVerId.value) return;
  selectedVerId.value = id;
  // 切换即持久化；失败回退由队列统一处理
  if (detail.value && detail.value.selected_version_id !== id) {
    void enqueueSelectedVersion(detail.value.id, id);
  }
}

function primaryLabel(v: GameVersionRow): string {
  const ps = playStatusOf(v);
  if (ps === "starting") return "启动中...";
  if (ps === "playing") return "游玩中";
  // v0.8.0 互斥：整游戏入库进行中禁止启动（由 archiveTask 事件驱动自动恢复）
  if (archiveTask.value) return "入库中…";
  if (v.game_type === "archive") return "未就绪";
  // v0.7.0：SSD 仓库原地直玩——无搬运/缓存态，直接给启动或拦截原因
  if (isSsdRepo.value) {
    const reason = ssdBlockReason(v);
    if (reason) return reason;
    return "▶ 启动";
  }
  const task = taskOf(v);
  if (task) {
    switch (task.status) {
      case "queued":
        return "排队中";
      case "running":
        return task.direction === "writeback" ? (task.keep_cache ? "同步中" : "回写中") : "搬运中";
      case "paused":
        return "继续";
      case "error":
        return "重试";
      case "waiting_confirm":
        return "待确认";
    }
  }
  if (versionStates.value[v.id]?.cached) {
    return "▶ 启动";
  }
  if (busyVersion.value === v.id) return "准备搬运中...";
  return "⬇ 搬运到缓存";
}

function primaryClass(v: GameVersionRow): string {
  if (archiveTask.value) return "primary";
  if (v.game_type === "archive") return "primary";
  if (isSsdRepo.value) {
    return !ssdBlockReason(v) && canLaunch(v) ? "launch-ok" : "primary";
  }
  if (taskOf(v)) return "primary";
  return versionStates.value[v.id]?.cached && canLaunch(v) ? "launch-ok" : "primary";
}

function primaryDisabled(v: GameVersionRow): boolean {
  if (v.game_type === "archive") return true;
  // v0.8.0 互斥：该游戏存在活跃入库任务时禁止启动（后端 launch_game 同口径兜底）
  if (archiveTask.value) return true;
  // 启动中 / 游玩中：锁定主按钮（等 play://state 事件解锁）
  if (playBusyOf(v)) return true;
  if (busyVersion.value === v.id) return true;
  // v0.7.0：SSD 仓库离线 / 版本目录缺失或未配置启动项时置灰
  if (isSsdRepo.value) return ssdBlockReason(v) !== null || !canLaunch(v);
  const task = taskOf(v);
  if (!task) return Boolean(versionStates.value[v.id]?.cached && !canLaunch(v));
  // 执行中 / 排队中一律禁用主按钮（暂停、取消由旁边次级按钮承担）
  if (task.status === "queued") return true;
  if (task.status === "running") return true;
  return false;
}

async function onPrimary(v: GameVersionRow) {
  if (primaryDisabled(v)) return;
  // v0.7.0：SSD 仓库不走搬运动作——直接原地启动
  if (isSsdRepo.value) {
    if (!canLaunch(v)) return;
    busyVersion.value = v.id;
    try {
      if (detail.value && detail.value.selected_version_id !== v.id) {
        await enqueueSelectedVersion(detail.value.id, v.id);
      }
      await api.launchGame(props.gameId);
      await loadStates();
    } catch (e) {
      emit("toast", errorText(e), true);
    } finally {
      busyVersion.value = 0;
    }
    return;
  }
  const task = taskOf(v);
  if (task) {
    if (task.status === "waiting_confirm") {
      openDialog(task.task_id);
      return;
    }
    if (task.status === "paused") return onResume(v);
    if (task.status === "error") return onRetry(v);
    return;
  }
  if (versionStates.value[v.id]?.cached) {
    if (!canLaunch(v)) return;
    busyVersion.value = v.id;
    try {
      // v0.6.0：切换时已立即写库，这里仅兜底补写（异常未同步时）；
      // 不再整页 load()，避免启动时重置灯箱与视频播放态
      if (detail.value && detail.value.selected_version_id !== v.id) {
        await enqueueSelectedVersion(detail.value.id, v.id);
      }
      await api.launchGame(props.gameId);
      // 后端已把该版本置为 starting 并推送事件；这里立刻拉一次，避免事件早于渲染
      await loadStates();
    } catch (e) {
      emit("toast", errorText(e), true);
      void loadStates();
    } finally {
      busyVersion.value = 0;
    }
    return;
  }
  busyVersion.value = v.id;
  try {
    const pf = await api.preflightTransfer(v.id);
    if (pf.ok) {
      await api.startTransfer(v.id);
      emit("toast", "已开始搬运");
      await loadStates();
    } else if (pf.reason === "quota_exceeded" || pf.reason === "disk_exceeded") {
      evictVersionId.value = v.id;
      evictVersion.value = v;
      evictOpen.value = true;
    } else {
      // 非空间原因：保持原有的直接启动报错口径
      await api.startTransfer(v.id);
    }
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    busyVersion.value = 0;
  }
}

async function onPause(v: GameVersionRow) {
  const task = taskOf(v);
  if (!task) return;
  busyVersion.value = v.id;
  try {
    await api.pauseTransfer(task.task_id);
    await loadStates();
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    busyVersion.value = 0;
  }
}

async function onResume(v: GameVersionRow) {
  const task = taskOf(v);
  if (!task) return;
  busyVersion.value = v.id;
  try {
    await api.resumeTransfer(task.task_id);
    await loadStates();
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    busyVersion.value = 0;
  }
}

async function onRetry(v: GameVersionRow) {
  const task = taskOf(v);
  if (!task) return;
  busyVersion.value = v.id;
  try {
    await api.retryTransfer(task.task_id);
    await loadStates();
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    busyVersion.value = 0;
  }
}

async function onCancel(v: GameVersionRow) {
  const task = taskOf(v);
  if (!task) return;
  const label =
    task.direction === "writeback" ? (task.keep_cache ? "同步存档" : "移出回写") : "搬运";
  const ok = await askConfirm(
    "取消任务",
    `将取消「${v.display_name}」的${label}任务。\n\n` +
      (task.direction === "writeback"
        ? "不会丢弃存档变动，游戏仍保留在缓存池中。"
        : "已复制的临时文件会被清理，不会影响仓库与缓存池。"),
    { confirmText: "取消任务", danger: true },
  );
  if (!ok) return;
  busyVersion.value = v.id;
  try {
    await api.cancelTransfer(task.task_id);
    await loadStates();
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    busyVersion.value = 0;
  }
}

// ---------------------------------------------------------------------------
// 移出缓存 / 仅同步存档（v2.1：先检测再勾选回写）
// ---------------------------------------------------------------------------

const pendingSyncTaskId = ref<number | null>(null);

async function syncWritebackOf(v: GameVersionRow) {
  const ok = await askConfirm(
    "同步存档",
    `将检测「${v.display_name}」在缓存池中的变动（hash + mtime），让你勾选需要同步到 HDD 仓库 SakuAlter 的文件。\n\n同步完成后缓存池副本仍会保留。`,
    { confirmText: "开始检测" },
  );
  if (!ok) return;
  try {
    const out = await startWritebackWithMissingFallback(v.id, true, v.display_name);
    if (!out) return;
    const { taskId: tid, effectiveKeepCache } = out;
    if (effectiveKeepCache) pendingSyncTaskId.value = tid;
    await loadStates();
    emit("toast", effectiveKeepCache ? "已开始检测变动" : "已开始检测外部存档");
    window.setTimeout(async () => {
      if (effectiveKeepCache && pendingSyncTaskId.value !== tid) return;
      await loadStates();
      const t = versionStates.value[v.id]?.task;
      if (t?.task_id === tid && t.status === "waiting_confirm") {
        pendingSyncTaskId.value = null;
        openDialog(t.task_id);
      } else if (effectiveKeepCache && t?.task_id === tid && t.status === "done" && t.total_files === 0) {
        pendingSyncTaskId.value = null;
        emit("toast", "未检测到新增或修改的文件，无需回写");
      }
    }, 700);
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function removeCacheOf(v: GameVersionRow) {
  const ok = await askConfirm(
    "移出缓存",
    `将先检测「${v.display_name}」在缓存池中的变动（hash + mtime），再让你勾选需要回写到 SakuAlter 的文件，最后移除缓存副本。\n\n仓库本体不会被覆盖。`,
    { confirmText: "开始检测" },
  );
  if (!ok) return;
  try {
    const out = await startWritebackWithMissingFallback(v.id, false, v.display_name);
    if (!out) return;
    await loadStates();
    emit("toast", "已开始检测变更组");
    window.setTimeout(async () => {
      await loadStates();
      const t = versionStates.value[v.id]?.task;
      if (t?.status === "waiting_confirm") openDialog(t.task_id);
    }, 700);
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

function openDialog(taskId: number) {
  dialogTaskId.value = taskId;
  dialogOpen.value = true;
}

// ---------------------------------------------------------------------------
// v0.9.0：缓存池空间不足 → 智能淘汰弹窗 → 腾出后自动继续搬运
// ---------------------------------------------------------------------------

async function onEvictDone() {
  const vid = evictVersionId.value;
  evictOpen.value = false;
  evictVersionId.value = null;
  evictVersion.value = null;
  if (vid === null) return;
  try {
    await api.startTransfer(vid);
    emit("toast", "已开始搬运");
  } catch (e) {
    emit("toast", errorText(e), true);
  }
  await loadStates();
}

function closeEvict() {
  evictOpen.value = false;
  evictVersionId.value = null;
  evictVersion.value = null;
}

// ---------------------------------------------------------------------------
// 删除 / 重扫
// ---------------------------------------------------------------------------

async function removeGame() {
  if (!detail.value) return;
  // v0.7.0：先取缓存联动预览——运行中 / 在途任务直接拦截，池内有副本则醒目预警
  let cacheWarn = "";
  try {
    const pv = await api.getGameDeletePreview(detail.value.id);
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
    "删除档案",
    `将删除档案「${detail.value.display_name}」并加入黑名单。\n\n这会丢弃已填写的名称、编号、封面，以及其下所有版本的配置；重新扫描不会恢复（取消拉黑也不会）。` +
      cacheWarn,
    { confirmText: "删除档案", danger: true },
  );
  if (!ok) return;
  try {
    await api.deleteGame(detail.value.id);
    emit("changed");
    emit("toast", "档案已删除并加入黑名单");
    emit("back");
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function rescan() {
  if (!detail.value || rescanning.value) return;
  rescanning.value = true;
  try {
    await api.scanSingleGame(detail.value.id);
    emit("toast", "已开始重扫该档案");
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    rescanning.value = false;
  }
}

function openEditArchive() {
  editTab.value = "version";
  editDetailSub.value = "detail";
  editOpen.value = true;
}

/** v0.7.0 v2：从启动方式摘要直达「编辑档案 → 插件配置」页签 */
function openLaunchConfigTab() {
  editTab.value = "plugins";
  editDetailSub.value = "detail";
  editOpen.value = true;
}

/** 从「直达链接」Tab 直达「编辑档案 → 档案正文 → 直达链接」 */
function openEditLinksTab() {
  editTab.value = "details";
  editDetailSub.value = "links";
  editOpen.value = true;
}

// ---------------------------------------------------------------------------
// 生命周期
// ---------------------------------------------------------------------------

function onDocClick() {
  if (verMenuOpen.value) verMenuOpen.value = false;
}

// ---------------------------------------------------------------------------
// v0.6.0 v2：区域 3 第 2 行（语言胶囊 + 启动项）防挤占
// 左侧语言组在剩余空间内排布并在溢出时收拢为 +N，右侧启动项路径等宽省略号；
// 双侧各自保留合理宽度，互不挤没。
// ---------------------------------------------------------------------------

const launchSubRowEl = ref<HTMLElement | null>(null);
const launchLangGroupEl = ref<HTMLElement | null>(null);
/** 语言组中被截断的数量（>0 时在末尾渲染 +N 胶囊） */
const hiddenLangCount = ref(0);

async function fitLaunchSubRow() {
  hiddenLangCount.value = 0;
  await nextTick();
  const row = launchSubRowEl.value;
  const group = launchLangGroupEl.value;
  if (!row || !group) return;

  const langAvailable = Math.max(60, group.clientWidth);
  const pills = Array.from(
    group.querySelectorAll<HTMLElement>(".lang-pill:not(.is-more)"),
  );
  if (pills.length === 0) return;
  pills.forEach((p) => {
    p.style.display = "";
  });

  const gap = 5;
  let total = 0;
  const widths = pills.map((p, idx) => {
    const w = p.offsetWidth;
    total += w + (idx > 0 ? gap : 0);
    return w;
  });
  if (total <= langAvailable) return;

  const reserve = 40; // 预留 +N 胶囊及间距
  const limit = Math.max(0, langAvailable - reserve);
  let used = 0;
  let visible = 0;
  for (let i = 0; i < pills.length; i++) {
    const next = widths[i] + (i > 0 ? gap : 0);
    if (used + next <= limit) {
      used += next;
      visible++;
    } else {
      break;
    }
  }
  if (visible === 0) visible = 1;

  for (let i = visible; i < pills.length; i++) {
    pills[i].style.display = "none";
  }
  hiddenLangCount.value = pills.length - visible;
}

watch(currentVersion, () => void fitLaunchSubRow(), { immediate: true, flush: "post" });

let launchRowObserver: ResizeObserver | null = null;

watch(launchSubRowEl, (el, prev) => {
  if (prev) launchRowObserver?.unobserve(prev);
  if (el) {
    launchRowObserver?.observe(el);
    void fitLaunchSubRow();
  }
});

onMounted(async () => {
  if (typeof ResizeObserver !== "undefined") {
    launchRowObserver = new ResizeObserver(() => void fitLaunchSubRow());
    if (launchSubRowEl.value) launchRowObserver.observe(launchSubRowEl.value);
  }
  // v0.6.0：`.main` 与搬运页共享，可能残留搬运页滚动位置 → 详情页固定置顶
  setContainerScrollTop("main", 0);
  document.addEventListener("click", onDocClick);
  await load();
  unlisten = await onScanFinished(async (s) => {
    if (s.scope === "single" && detail.value && s.repository_id === detail.value.repository_id) {
      await load();
      emit("toast", `重扫完成：新增 ${s.added}，更新 ${s.updated}，缺失 ${s.missing}`);
    }
  });
  unProgress = await onTransferProgress((p) => {
    liveProgress.value[p.task_id] = p;
    const cur = Object.values(versionStates.value).find((s) => s.task?.task_id === p.task_id);
    if (cur && cur.task && cur.task.status !== p.status) void loadStates();
  });
  unState = await onTransferState((t) => {
    void loadArchiveTask();
    if (t && t.direction === "archive" && t.status === "done" && isSsdRepo.value) {
      void reloadAfterArchiveDone();
      return;
    }
    void loadStates().then(() => {
      if (t && pendingSyncTaskId.value === t.task_id) {
        if (t.status === "waiting_confirm") {
          pendingSyncTaskId.value = null;
          if (!dialogOpen.value) openDialog(t.task_id);
          return;
        }
        if (t.status === "done" && t.total_files === 0) {
          pendingSyncTaskId.value = null;
          emit("toast", "未检测到新增或修改的文件，无需回写");
          return;
        }
        if (t.status === "error" || t.status === "cancelled") {
          pendingSyncTaskId.value = null;
          return;
        }
      }
      if (dialogOpen.value) return;
      const mine = Object.values(versionStates.value).find(
        (s) => s.task?.status === "waiting_confirm",
      );
      if (mine?.task) openDialog(mine.task.task_id);
    });
  });
  unPlay = await onPlayState((ev) => void onPlayStateEvent(ev));
});

onUnmounted(() => {
  document.removeEventListener("click", onDocClick);
  launchRowObserver?.disconnect();
  launchRowObserver = null;
  unlisten?.();
  unProgress?.();
  unState?.();
  unPlay?.();
});
</script>

<template>
  <div v-if="!detail" class="empty">加载中…</div>
  <div v-else class="gdet">
    <!-- 1. 顶部操作导航栏 -->
    <div class="detail-topbar">
      <button class="gdet-back" @click="emit('back')">← 返回</button>
      <div class="detail-topbar-right">
        <button class="pill-meta-btn" @click="metaDialogOpen = true">⬇ 下载元数据</button>
        <button class="pill-edit-btn" @click="openEditArchive">✎ 编辑档案</button>
        <button :disabled="rescanning" @click="rescan">档案重扫</button>
        <button class="danger" @click="removeGame">删除档案</button>
      </div>
    </div>

    <!-- 2. 上方分区：左侧灯箱 + 右侧 1/2/3 固定占位区 -->
    <section class="gdet-hero-v3">
      <div class="gdet-lightbox">
        <div class="gdet-stage">
          <template v-if="currentLightbox">
            <template v-if="currentLightbox.kind === 'video'">
              <video
                v-if="videoPlaying && embeddableVideo"
                :key="activeVideoSrc || undefined"
                ref="videoEl"
                :src="isHls ? undefined : (activeVideoSrc || undefined)"
                :poster="videoPosterSrc || fallbackCoverSrc || undefined"
                controls
                autoplay
                class="gdet-stage-video"
                @error="emit('toast', '视频外链不可达或格式不支持，请检查网络代理设置或使用浏览器打开', true)"
              />
              <div v-else class="gdet-video-cover">
                <!-- 三级封面回退：视频专属缩略图 → 视频首帧 → 页级主封面 -->
                <img
                  v-if="videoPosterSrc"
                  :src="videoPosterSrc"
                  alt=""
                  class="gdet-stage-img"
                  @error="onPosterError(videoPosterSrc)"
                />
                <video
                  v-else-if="videoPreviewSrc"
                  :key="'prev-' + activeVideoSrc"
                  :src="videoPreviewSrc"
                  :poster="fallbackCoverSrc || undefined"
                  preload="metadata"
                  muted
                  playsinline
                  class="gdet-stage-video"
                  @error="emit('toast', '视频首帧不可达，已使用主封面兜底', true)"
                />
                <img
                  v-else-if="fallbackCoverSrc"
                  :src="fallbackCoverSrc"
                  alt=""
                  class="gdet-stage-img"
                />
                <button class="gdet-play-circle gdet-play-center" @click="toggleVideoPlay">▶</button>
                <!-- v0.4.0：HLS 在线流媒体（WebView2 需 hls.js 才能播放） -->
                <div
                  v-if="isHls && !videoPlaying"
                  style="position: absolute; left: 50%; bottom: 56px; transform: translateX(-50%); font-size: 12px; color: var(--text-faint); background: rgba(0, 0, 0, 0.55); padding: 3px 10px; border-radius: 6px; pointer-events: none;"
                >
                  在线流媒体（需联网）
                </div>
                <button
                  class="sm gdet-video-open"
                  @click.stop="openVideoExternal(currentLightbox.url)"
                >
                  在浏览器中打开
                </button>
                <span class="gdet-video-badge">
                  {{ currentLightbox.localPath && currentLightbox.localOk ? "本地视频" : "在线视频" }}
                </span>
              </div>
            </template>
            <template v-else>
              <img
                :src="currentLightbox.src"
                alt=""
                title="点击放大查看"
                class="gdet-stage-img"
                @click="openZoom(currentLightbox.src, currentLightbox.label)"
              />
            </template>
          </template>
          <div v-else class="gdet-stage-empty">
            <div style="font-weight: 600; margin-bottom: 6px;">{{ detail.display_name }}</div>
            <div class="faint" style="font-size: 12px;">暂无封面与样本图</div>
          </div>
        </div>

        <div v-if="lightboxItems.length > 0" class="gdet-thumb-bar">
          <button
            v-if="lightboxItems.length > 1"
            type="button"
            class="gdet-thumb-nav"
            title="上一张"
            @click="stepLightbox(-1)"
          >
            ‹
          </button>
          <div ref="thumbsTrackEl" class="gdet-thumbs">
            <div
              v-for="(item, idx) in lightboxItems"
              :key="idx"
              class="gdet-thumb"
              :class="{ active: idx === activeMediaIdx }"
              @click="selectLightbox(idx)"
            >
              <template v-if="item.kind === 'video'">
                <template v-if="item.poster && posterOk(item.poster)">
                  <img :src="item.poster" alt="" @error="onPosterError(item.poster)" />
                  <span class="gdet-thumb-play-badge">▶</span>
                </template>
                <div v-else class="gdet-thumb-video">▶</div>
              </template>
              <img v-else :src="item.src" alt="" />
            </div>
          </div>
          <button
            v-if="lightboxItems.length > 1"
            type="button"
            class="gdet-thumb-nav"
            title="下一张"
            @click="stepLightbox(1)"
          >
            ›
          </button>
        </div>
      </div>

      <div class="gdet-info-v3">
        <!-- 区域 1：标题 + 第一梯队 + 第二梯队（固定占位，不随内容塌缩） -->
        <div class="gdet-zone-1">
          <div class="gdet-title-line">
            <span class="gdet-code-pill" :class="{ 'is-empty': !(meta?.workno || detail.game_code) }">
              {{ meta?.workno || detail.game_code || "未知/暂无" }}
            </span>
            <span class="layout-pill" :class="detail.layout === 'compact' ? 'compact' : 'standard'">
              <i />
              {{ detail.layout === "compact" ? "紧凑" : "标准" }}
            </span>
            <h1 class="gdet-title" :title="meta?.title || detail.display_name || ''">
              {{ meta?.title || detail.display_name || "未知/暂无" }}
            </h1>
          </div>

          <div class="gdet-tier-primary">
            <div class="gdet-primary-top">
              <span
                class="gdet-type-badge"
                :class="{ 'is-empty': !meta?.work_type, 'gdet-clickable': workTypeClickable }"
                @click="onClickWorkType"
              >
                {{ meta?.work_type || "未知/暂无" }}
              </span>
              <span
                class="gdet-score-chip"
                :class="{ 'is-empty': effectiveRating === null, 'is-user': isUserRating }"
                :title="ratingTooltip"
              >
                ★ {{ effectiveRating !== null ? effectiveRating.toFixed(2) : "暂无评分" }}
              </span>
              <span v-if="meta?.release_date" class="gdet-date-chip">
                发售日：{{ meta.release_date }}
              </span>
            </div>
            <div class="gdet-tag-list">
              <span
                v-if="tagItems.length === 0 && displayTags.length === 0"
                class="gdet-tag-pill is-empty"
              >
                未知/暂无
              </span>
              <template v-else-if="tagItems.length > 0">
                <button
                  v-for="item in tagItems"
                  :key="item.id"
                  type="button"
                  class="gdet-tag-pill gdet-clickable"
                  @click="emit('jumpTag', item.id)"
                >
                  {{ item.name }}
                </button>
              </template>
              <span v-for="(t, i) in displayTags" v-else :key="i" class="gdet-tag-pill">{{ t }}</span>
            </div>
          </div>

          <!-- v0.4.0：平台原始标签（只读，默认折叠；不混入主页卡片与全局筛选池） -->
          <details v-if="rawTags.length > 0" class="gdet-raw-tags">
            <summary class="gdet-raw-tags-summary">平台原始标签（只读）· {{ rawTags.length }}</summary>
            <div class="gdet-tag-list gdet-raw-tags-list">
              <span v-for="(t, i) in rawTags" :key="i" class="gdet-tag-pill">{{ t }}</span>
            </div>
          </details>

          <div class="gdet-tier-secondary">
            <template v-if="meta?.maker_name || meta?.series_name">
              <div v-if="meta?.maker_name" class="gdet-kv">
                <span class="k">社团 / 品牌</span>
                <span class="v gdet-clickable" @click="onClickMaker">{{ meta.maker_name }}</span>
                <span v-if="meta.maker_id" class="id-sub">{{ meta.maker_id }}</span>
              </div>
              <div v-if="meta?.series_name" class="gdet-kv">
                <span class="k">所属系列</span>
                <span class="v gdet-clickable" @click="onClickSeries">{{ meta.series_name }}</span>
              </div>
            </template>
            <div v-else class="gdet-kv">
              <span class="k">社团 / 品牌</span>
              <span class="v" style="color: var(--text-faint);">未知/暂无</span>
            </div>
          </div>
        </div>

        <!-- 区域 2：制作人与分级（顶部横线分隔，固定占位） -->
        <div class="gdet-zone-2">
          <template v-if="creatorRows.length > 0">
            <div v-for="[k, v] in creatorRows" :key="k" class="row">
              <span class="k">{{ k }}</span>
              <span class="v" :title="v">{{ v }}</span>
            </div>
          </template>
          <div v-else class="empty-hint">
            暂无制作人与分级信息（点击右上角「⬇ 下载元数据」或「✎ 编辑档案」补充）
          </div>
        </div>

        <!-- 区域 3：启动操作区（左固定启动台 ｜ 右迷你 Tab 面板） -->
        <div class="gdet-zone-3">
          <div class="launch-card-box">
            <div v-if="currentVersion" class="launch-card-split">
              <!-- 左栏：版本切换 + 主操作按钮 -->
              <div class="launch-col-left">
                <div class="ver-select-wrap">
                  <button
                    type="button"
                    class="ver-select-btn"
                    :disabled="versions.length === 0"
                    @click.stop="verMenuOpen = !verMenuOpen"
                  >
                    <span class="ver-select-left">
                      <span class="vdot" :class="positionOf(currentVersion)" />
                      <span class="ver-name-text">
                        {{ currentVersion.display_name }}
                      </span>
                    </span>
                    <span class="ver-caret">▾</span>
                  </button>
                  <div class="ver-menu" :class="{ open: verMenuOpen }">
                    <button
                      v-for="v in versions"
                      :key="v.id"
                      type="button"
                      class="ver-opt"
                      :class="{ active: v.id === currentVersion.id }"
                      @click.stop="selectVersion(v.id)"
                    >
                      <span class="ver-select-left">
                        <span class="vdot" :class="positionOf(v)" />
                        <span class="ver-name-text">{{ v.display_name }}</span>
                      </span>
                      <span class="ver-opt-right">
                        <span class="ver-size">{{ formatBytes(v.size_bytes) }}</span>
                        <span class="vbadge-mini" :class="positionOf(v)">{{ badgeText(v) }}</span>
                      </span>
                    </button>
                    <div v-if="versions.length === 0" class="ver-menu-empty faint">未识别到版本</div>
                  </div>
                </div>

                <div class="launch-actions-row">
                  <button
                    type="button"
                    class="launch-main-btn"
                    :class="primaryClass(currentVersion)"
                    :disabled="primaryDisabled(currentVersion)"
                    :title="launchHint(currentVersion)"
                    @click="onPrimary(currentVersion)"
                  >
                    {{ primaryLabel(currentVersion) }}
                  </button>
                  <button
                    v-if="currentTask?.status === 'running' && !lockedStage(currentVersion)"
                    type="button"
                    :disabled="busyVersion === currentVersion.id"
                    @click="onPause(currentVersion)"
                  >
                    暂停
                  </button>
                  <button
                    v-if="currentTask && currentTask.status !== 'done'"
                    type="button"
                    class="danger"
                    :disabled="busyVersion === currentVersion.id"
                    @click="onCancel(currentVersion)"
                  >
                    取消
                  </button>
                  <!-- v0.7.0：本机 SSD 没有缓存池副本，不展示「回写」「移出」 -->
                  <template v-if="currentCached && !currentTask && !isSsdRepo">
                    <button
                      type="button"
                      title="只将变更的文件存入到HDD仓库中"
                      :disabled="currentPlay.busy || busyVersion === currentVersion.id"
                      @click="syncWritebackOf(currentVersion)"
                    >
                      回写
                    </button>
                    <button
                      type="button"
                      title="将游戏从缓存池中移除"
                      :disabled="currentPlay.busy || busyVersion === currentVersion.id"
                      @click="removeCacheOf(currentVersion)"
                    >
                      移出
                    </button>
                  </template>
                  <!-- v0.8.0：SSD 仓库档案 → HDD 整游戏入库 -->
                  <button
                    v-if="isSsdRepo"
                    type="button"
                    :title="archiveBlockReason || '将此档案移入 HDD 仓库'"
                    :disabled="Boolean(archiveBlockReason)"
                    @click="archiveOpen = true"
                  >
                    移入仓库
                  </button>
                  <span v-if="isSsdRepo && archiveBlockReason" class="archive-btn-reason">
                    {{ archiveBlockReason }}
                  </span>
                  <button
                    v-if="launchModeBadge"
                    type="button"
                    class="launch-mode-pill"
                    :title="`${launchModeSummary}（点击查看启动配置）`"
                    @click="launchTab = 'config'"
                  >
                    {{ launchModeBadge }}
                  </button>
                </div>
              </div>

              <!-- 右栏：迷你 Tab 面板 -->
              <div class="launch-col-right">
                <div class="launch-right-head">
                  <div class="launch-tabs">
                    <button
                      type="button"
                      class="launch-tab"
                      :class="{ active: launchTab === 'overview' }"
                      @click="launchTab = 'overview'"
                    >
                      概览
                    </button>
                    <button
                      type="button"
                      class="launch-tab"
                      :class="{ active: launchTab === 'config' }"
                      @click="launchTab = 'config'"
                    >
                      启动配置<span v-if="launchConfigNeedsAttn" class="launch-tab-dot" />
                    </button>
                  </div>
                  <div class="launch-top-status">
                    <span class="vbadge-mini" :class="positionOf(currentVersion)">
                      {{ badgeText(currentVersion) }}
                    </span>
                    <span>{{ formatBytes(currentVersion.size_bytes) }}</span>
                  </div>
                </div>

                <div class="launch-right-body">
                  <template v-if="launchTab === 'overview'">
                    <div ref="launchSubRowEl" class="launch-info-row">
                      <span class="launch-field-label">语言</span>
                      <div
                        v-if="(currentVersion.languages?.length ?? 0) > 0"
                        ref="launchLangGroupEl"
                        class="launch-lang-group"
                      >
                        <span
                          v-for="l in currentVersion.languages"
                          :key="l"
                          class="lang-pill"
                          :title="l"
                        >
                          {{ l }}
                        </span>
                        <span v-if="hiddenLangCount > 0" class="lang-pill is-more">
                          +{{ hiddenLangCount }}
                        </span>
                      </div>
                      <span v-else class="launch-field-empty">未标注</span>
                    </div>

                    <div class="launch-info-row is-between">
                      <div v-if="currentProgress" class="transfer-bar-row">
                        <div class="vbar"><i :style="{ width: currentProgress.pct + '%' }" /></div>
                        <span class="mono">
                          {{ formatBytes(currentProgress.written) }} / {{ formatBytes(currentProgress.total) }}
                        </span>
                      </div>
                      <template v-else>
                        <span v-if="launchExeInvalid" class="warn-text">启动项已失效</span>
                        <div class="launch-play-stats" :class="{ 'is-right': launchExeInvalid }">
                          <template v-if="currentPlayEmpty">
                            <span>游玩次数：未启动过</span>
                          </template>
                          <template v-else>
                            <span>游玩次数：{{ currentPlay.count }}</span>
                            <span>游玩时长：{{ formatPlayDuration(currentPlay.secs) }}</span>
                          </template>
                        </div>
                      </template>
                    </div>
                  </template>

                  <template v-else>
                    <div class="launch-info-row is-between">
                      <div class="launch-mode-inline">
                        <span class="launch-field-label">启动项</span>
                        <span
                          v-if="launchExe && !launchExeInvalid"
                          class="launch-exe-chip mono"
                          :title="launchExe"
                        >
                          {{ launchExe }}
                        </span>
                        <span v-else-if="launchExeInvalid" class="warn-text">启动项已失效</span>
                        <span v-else class="warn-text">未配置启动项</span>
                      </div>
                      <button
                        type="button"
                        class="xs"
                        :disabled="!canEditLaunchExe"
                        :title="editLaunchExeTitle"
                        @click="openLaunchConfigModal"
                      >
                        调整
                      </button>
                    </div>

                    <div class="launch-info-row is-between">
                      <div class="launch-mode-inline">
                        <span class="launch-field-label">方式</span>
                        <span class="lms-text" :title="launchModeSummary || '原生直接启动'">
                          {{ launchModeSummary ? launchModeSummary.replace(/^将通过：/, "") : "原生直接启动" }}
                        </span>
                      </div>
                      <button
                        type="button"
                        class="xs"
                        title="前往「编辑档案 → 插件配置」调整"
                        @click="openLaunchConfigTab"
                      >
                        调整
                      </button>
                    </div>
                  </template>
                </div>
              </div>
            </div>

            <div v-else class="launch-card-bottom">
              <button type="button" class="primary launch-main-btn" @click="openEditArchive">
                ＋ 新建版本
              </button>
              <span class="faint">未识别到版本：在「编辑档案」里指定版本目录与启动项</span>
            </div>
          </div>
        </div>
      </div>
    </section>

    <!-- 3. 下方分区 Tab 栏（版本管理已并入「编辑档案」弹窗） -->
    <div class="tabs">
      <button class="tab" :class="{ active: activeTab === 'detail' }" @click="activeTab = 'detail'">
        详情介绍
      </button>
      <button
        v-if="meta && meta.changelog.length > 0"
        class="tab"
        :class="{ active: activeTab === 'changelog' }"
        @click="activeTab = 'changelog'"
      >
        更新说明
      </button>
      <button
        v-if="hasUserNotes"
        class="tab"
        :class="{ active: activeTab === 'notes' }"
        @click="activeTab = 'notes'"
      >
        我的随笔
      </button>
      <button
        class="tab"
        :class="{ active: activeTab === 'links' }"
        @click="activeTab = 'links'"
      >
        直达链接
      </button>
    </div>

    <!-- Tab 1：详情介绍 -->
    <section v-if="activeTab === 'detail'" class="gdet-tab-panel">
      <div v-if="!hasMetadata || (meta?.details.length ?? 0) === 0" class="gdet-empty-guide">
        <div class="gdet-empty-title">暂无元数据</div>
        <div class="faint">点击获取按钮从在线数据源检索并下载详情介绍、官方标签与媒体资源。</div>
        <button class="primary" @click="metaDialogOpen = true">点击获取</button>
      </div>
      <div v-else class="gdet-detail-sections">
        <div
          v-for="(sec, idx) in meta?.details ?? []"
          :key="idx"
          class="gdet-detail-sec"
          :class="{ 'is-cont': !sec.heading }"
        >
          <h3 v-if="sec.heading">{{ sec.heading }}</h3>
          <p v-if="sec.body">{{ sec.body }}</p>
          <div v-for="(im, iIdx) in sec.images" :key="iIdx" class="gdet-inline-img-wrap">
            <img
              :src="im.local_path ? convertFileSrc(im.local_path) : im.url"
              alt=""
              title="点击放大查看"
              @click="openZoom(im.local_path ? convertFileSrc(im.local_path) : im.url, sec.heading || '详情配图')"
            />
          </div>
        </div>
      </div>
    </section>

    <!-- Tab 2：更新说明 -->
    <section v-else-if="activeTab === 'changelog'" class="gdet-tab-panel" @click="onNoteLinkClick">
      <div
        v-if="effectiveChangelogStyle === 'article' && (meta?.changelog.length ?? 0) > 0"
        class="gdet-clog-toolbar"
      >
        <span class="faint" style="font-size: 12px;">
          共 {{ meta?.changelog.length ?? 0 }} 条更新公告（点击标题展开阅读）
        </span>
        <div class="gdet-clog-toolbar-ops">
          <button type="button" class="sm" @click="expandAllChangelogs(true)">全部展开</button>
          <button type="button" class="sm" @click="expandAllChangelogs(false)">全部收起</button>
        </div>
      </div>

      <!-- 简明模式（compact）：全部直接展开 + 绿色版本胶囊 -->
      <template v-if="effectiveChangelogStyle === 'compact'">
        <div v-for="(c, idx) in meta?.changelog ?? []" :key="idx" class="gdet-changelog-item">
          <div class="gdet-changelog-head">
            <span v-if="c.version" class="gdet-ver-tag">{{ c.version }}</span>
            <span v-if="c.date" class="faint" style="font-size: 12px;">{{ c.date }}</span>
          </div>
          <div
            v-if="c.markdown && c.body"
            class="md-render-body"
            v-html="renderNoteBody(c.body)"
          ></div>
          <p v-else-if="c.body" class="gdet-changelog-body">{{ c.body }}</p>
          <div v-if="(c.images?.length ?? 0) > 0" class="gdet-clog-gallery">
            <div
              v-for="(im, iIdx) in c.images ?? []"
              :key="iIdx"
              class="gdet-clog-img-wrap"
            >
              <img
                :src="im.local_path ? convertFileSrc(im.local_path) : im.url"
                alt=""
                title="点击放大查看"
                @click="
                  openZoom(
                    im.local_path ? convertFileSrc(im.local_path) : im.url,
                    c.version || '更新日志配图',
                  )
                "
              />
            </div>
          </div>
        </div>
      </template>

      <!-- 公告模式（article）：全部默认折叠 + 加粗标题 + 摘要预览 + 2列配图网格 -->
      <template v-else>
        <div
          v-for="(c, idx) in meta?.changelog ?? []"
          :key="idx"
          class="gdet-changelog-item is-article"
        >
          <div
            class="gdet-clog-article-head"
            @click="toggleChangelogItem(idx)"
          >
            <div class="gdet-clog-article-meta">
              <span class="gdet-clog-article-title">{{ c.version || "更新公告" }}</span>
              <span v-if="c.date" class="faint mono" style="font-size: 12px;">{{ c.date }}</span>
              <span
                v-if="!isChangelogExpanded(idx) && (c.images?.length ?? 0) > 0"
                class="gdet-clog-img-pill"
              >
                🖼 {{ c.images?.length }}图
              </span>
            </div>
            <button type="button" class="xs gdet-clog-fold-btn">
              {{ isChangelogExpanded(idx) ? "收起 ▴" : "展开 ▾" }}
            </button>
          </div>

          <p
            v-if="!isChangelogExpanded(idx)"
            class="gdet-clog-preview"
            @click="toggleChangelogItem(idx)"
          >
            {{ changelogPreviewText(c.body) }}
          </p>

          <div v-else class="gdet-clog-article-body">
            <div
              v-if="c.markdown && c.body"
              class="md-render-body"
              v-html="renderNoteBody(c.body)"
            ></div>
            <p v-else-if="c.body" class="gdet-changelog-body">{{ c.body }}</p>
            <div v-if="(c.images?.length ?? 0) > 0" class="gdet-clog-gallery">
              <div
                v-for="(im, iIdx) in c.images ?? []"
                :key="iIdx"
                class="gdet-clog-img-wrap"
              >
                <img
                  :src="im.local_path ? convertFileSrc(im.local_path) : im.url"
                  alt=""
                  title="点击放大查看"
                  @click="
                    openZoom(
                      im.local_path ? convertFileSrc(im.local_path) : im.url,
                      c.version || '更新公告配图',
                    )
                  "
                />
              </div>
            </div>
          </div>
        </div>
      </template>
    </section>

    <!-- Tab 3：我的随笔（v0.6.0 v2；v0.6.0 v3 起按段落 md 开关渲染，外链走系统浏览器） -->
    <section v-else-if="activeTab === 'notes'" class="gdet-tab-panel">
      <div class="gdet-detail-sections" @click="onNoteLinkClick">
        <div
          v-for="(sec, idx) in validUserNotes"
          :key="idx"
          class="gdet-detail-sec"
          :class="{ 'is-cont': !sec.heading }"
        >
          <template v-if="sec.markdown">
            <h3 v-if="sec.heading" v-html="renderNoteHeading(sec.heading)"></h3>
            <div v-if="sec.body" class="md-render-body" v-html="renderNoteBody(sec.body)"></div>
          </template>
          <template v-else>
            <h3 v-if="sec.heading">{{ sec.heading }}</h3>
            <p v-if="sec.body">{{ sec.body }}</p>
          </template>
          <div v-for="(im, iIdx) in sec.images" :key="iIdx" class="gdet-inline-img-wrap">
            <img
              :src="im.local_path ? convertFileSrc(im.local_path) : im.url"
              alt=""
              title="点击放大查看"
              @click="
                openZoom(
                  im.local_path ? convertFileSrc(im.local_path) : im.url,
                  sec.heading || '随笔配图',
                )
              "
            />
          </div>
        </div>
      </div>
    </section>

    <!-- Tab 4：直达链接（本地目录 + 元数据来源 + 自定义网址） -->
    <section v-else class="gdet-tab-panel gdet-links-grid">
      <div class="gdet-links-card">
        <div class="gdet-links-card-head">
          <span class="gdet-links-card-title">本地目录</span>
          <span class="gdet-links-card-sub">点击路径直接打开文件管理器，右侧图标复制完整路径</span>
        </div>
        <div class="gdet-link-rows">
          <div class="gdet-link-row">
            <span class="gdet-link-label">档案资源目录</span>
            <div class="gdet-link-val-box">
              <button
                type="button"
                class="gdet-path-btn"
                :class="{ 'is-disabled': !directLinks?.meta_dir }"
                :disabled="!directLinks?.meta_dir"
                :title="directLinks?.meta_dir || '尚未生成（下载元数据或添加随笔配图后自动创建）'"
                @click="openLinkDir(directLinks?.meta_dir)"
              >
                <span class="gdet-path-text">
                  {{ directLinks?.meta_dir || "尚未生成（下载元数据或添加随笔配图后自动创建）" }}
                </span>
              </button>
              <button
                type="button"
                class="icon-btn gdet-copy-btn"
                :class="{ copied: copiedKey === 'meta' }"
                :disabled="!directLinks?.meta_dir"
                title="复制路径"
                @click="copyLinkText(directLinks?.meta_dir, 'meta')"
              >
                {{ copiedKey === "meta" ? "✓" : "❐" }}
              </button>
            </div>
          </div>

          <div class="gdet-link-row">
            <span class="gdet-link-label">游戏仓库根目录</span>
            <div class="gdet-link-val-box">
              <button
                type="button"
                class="gdet-path-btn"
                :class="{ 'is-disabled': !directLinks?.repo_root }"
                :disabled="!directLinks?.repo_root"
                :title="directLinks?.repo_root || (directLinks?.repo_online ? '目录不存在' : '仓库未连接')"
                @click="openLinkDir(directLinks?.repo_root)"
              >
                <span class="gdet-path-text">
                  {{
                    directLinks?.repo_root ||
                    (directLinks?.repo_online ? "目录不存在" : "仓库未连接")
                  }}
                </span>
              </button>
              <button
                type="button"
                class="icon-btn gdet-copy-btn"
                :class="{ copied: copiedKey === 'repo' }"
                :disabled="!directLinks?.repo_root"
                title="复制路径"
                @click="copyLinkText(directLinks?.repo_root, 'repo')"
              >
                {{ copiedKey === "repo" ? "✓" : "❐" }}
              </button>
            </div>
          </div>

          <div class="gdet-link-row is-versions">
            <span class="gdet-link-label">版本目录</span>
            <div v-if="(directLinks?.versions.length ?? 0) === 0" class="faint" style="font-size: 12.5px;">
              暂无版本目录
            </div>
            <div v-else class="gdet-ver-dir-block">
              <div
                v-for="v in directLinks?.versions ?? []"
                :key="v.version_id"
                class="gdet-ver-dir-item"
              >
                <span class="gdet-ver-dir-name" :title="v.display_name">{{ v.display_name }}</span>
                <div class="gdet-ver-dir-targets">
                  <div class="gdet-ver-target-pair">
                    <span class="gdet-scope-pill repo">仓库</span>
                    <button
                      type="button"
                      class="gdet-path-btn"
                      :class="{ 'is-disabled': !v.repo_path }"
                      :disabled="!v.repo_path"
                      :title="v.repo_path || (directLinks?.repo_online ? '目录缺失' : '仓库未连接')"
                      @click="openLinkDir(v.repo_path)"
                    >
                      <span class="gdet-path-text">
                        {{ v.repo_path || (directLinks?.repo_online ? "目录缺失" : "仓库未连接") }}
                      </span>
                    </button>
                    <button
                      type="button"
                      class="icon-btn gdet-copy-btn"
                      :class="{ copied: copiedKey === `vr-${v.version_id}` }"
                      :disabled="!v.repo_path"
                      title="复制路径"
                      @click="copyLinkText(v.repo_path, `vr-${v.version_id}`)"
                    >
                      {{ copiedKey === `vr-${v.version_id}` ? "✓" : "❐" }}
                    </button>
                  </div>

                  <div v-if="v.cache_path" class="gdet-ver-target-pair">
                    <span class="gdet-scope-pill cache">缓存</span>
                    <button
                      type="button"
                      class="gdet-path-btn"
                      :title="v.cache_path"
                      @click="openLinkDir(v.cache_path)"
                    >
                      <span class="gdet-path-text">{{ v.cache_path }}</span>
                    </button>
                    <button
                      type="button"
                      class="icon-btn gdet-copy-btn"
                      :class="{ copied: copiedKey === `vc-${v.version_id}` }"
                      title="复制路径"
                      @click="copyLinkText(v.cache_path, `vc-${v.version_id}`)"
                    >
                      {{ copiedKey === `vc-${v.version_id}` ? "✓" : "❐" }}
                    </button>
                  </div>
                </div>
              </div>
            </div>
          </div>
        </div>
      </div>

      <div class="gdet-links-card">
        <div class="gdet-links-card-head">
          <span class="gdet-links-card-title">网址条目</span>
          <span class="gdet-links-card-sub">点击网址使用系统默认浏览器打开</span>
        </div>
        <div class="gdet-link-rows">
          <div class="gdet-link-row">
            <span class="gdet-link-label">
              <span>元数据来源</span>
              <span class="earc-auto-pill" title="此条目由应用自动生成，无需配置">自动</span>
            </span>
            <div class="gdet-link-val-box">
              <button
                type="button"
                class="gdet-path-btn is-url"
                :class="{ 'is-disabled': !directLinks?.auto_source_url }"
                :disabled="!directLinks?.auto_source_url"
                :title="directLinks?.auto_source_url || '尚未下载在线元数据'"
                @click="openLinkUrl(directLinks?.auto_source_url)"
              >
                <span class="gdet-path-text">
                  {{ directLinks?.auto_source_url || "尚未下载在线元数据" }}
                </span>
              </button>
              <button
                type="button"
                class="icon-btn gdet-copy-btn"
                :class="{ copied: copiedKey === 'auto-url' }"
                :disabled="!directLinks?.auto_source_url"
                title="复制链接"
                @click="copyLinkText(directLinks?.auto_source_url, 'auto-url')"
              >
                {{ copiedKey === "auto-url" ? "✓" : "❐" }}
              </button>
            </div>
          </div>

          <div
            v-for="(item, idx) in directLinks?.custom_links ?? []"
            :key="idx"
            class="gdet-link-row"
          >
            <span class="gdet-link-label" :title="item.name">{{ item.name }}</span>
            <div class="gdet-link-val-box">
              <button
                type="button"
                class="gdet-path-btn is-url"
                :title="item.url"
                @click="openLinkUrl(item.url)"
              >
                <span class="gdet-path-text">{{ item.url }}</span>
              </button>
              <button
                type="button"
                class="icon-btn gdet-copy-btn"
                :class="{ copied: copiedKey === `cu-${idx}` }"
                title="复制链接"
                @click="copyLinkText(item.url, `cu-${idx}`)"
              >
                {{ copiedKey === `cu-${idx}` ? "✓" : "❐" }}
              </button>
            </div>
          </div>
        </div>
        <div class="gdet-links-foot">
          <span>如需新增或修改自定义网址，请在「✎ 编辑档案 → 档案正文 → 直达链接」中维护。</span>
          <button type="button" class="xs" @click="openEditLinksTab">去编辑</button>
        </div>
      </div>
    </section>
  </div>

  <!-- 4. 编辑档案弹窗（版本配置 / 新建 / 删除） -->
  <EditArchiveDialog
    v-if="editOpen && detail"
    :open="true"
    :detail="detail"
    :collections="collections ?? []"
    :initial-tab="editTab"
    :initial-detail-sub="editDetailSub"
    @close="editOpen = false"
    @saved="onArchiveSaved"
    @refresh="onArchiveRefresh"
    @toast="(text, error) => emit('toast', text, error)"
    @collections-changed="emit('collectionsChanged')"
  />

  <!-- 4.1 v0.6.0 v2 启动项专门小弹窗（纯暂存，保存才落库） -->
  <LaunchConfigDialog
    v-if="detail && launchVersion"
    :open="launchOpen"
    :detail="detail"
    :version="launchVersion"
    @close="closeLaunchConfig"
    @saved="onLaunchConfigSaved"
    @toast="(text, error) => emit('toast', text, error)"
  />

  <!-- 5. 变更组勾选弹窗 -->
  <WritebackDialog
    :open="dialogOpen"
    :task-id="dialogTaskId"
    @close="dialogOpen = false"
    @confirmed="loadStates"
    @toast="(text, error) => emit('toast', text, error)"
  />

  <!-- 5.1 v0.9.0：缓存池空间不足 · 智能淘汰推荐 -->
  <EvictionRecommendDialog
    v-if="evictOpen && evictVersion"
    :open="true"
    :version-id="evictVersion.id"
    :target-game-name="detail?.display_name ?? ''"
    :target-version-label="evictVersion.display_name"
    @close="closeEvict"
    @done="onEvictDone"
    @toast="(text, error) => emit('toast', text, error)"
  />

  <!-- 6. v0.3.0 下载元数据 / 冲突对比弹窗 -->
  <MetadataDialog
    :open="metaDialogOpen"
    :game-id="detail?.id ?? props.gameId"
    :initial-query="detail?.game_code || ''"
    @close="metaDialogOpen = false"
    @saved="onMetaSaved"
    @toast="(text, error) => emit('toast', text, error)"
  />

  <!-- 6.1 v0.8.0：SSD → HDD 整游戏入库配置弹窗 -->
  <ArchiveToHddDialog
    v-if="archiveOpen && detail"
    :open="true"
    :game-id="detail.id"
    :game-name="detail.display_name"
    :versions="versions"
    :hdd-repos="hddRepos"
    :ssd-repo-path="repoResolvedPath"
    :game-running="gameRunning"
    @close="archiveOpen = false"
    @started="onArchiveStarted"
    @toast="(text, error) => emit('toast', text, error)"
  />

  <!-- 7. v0.3.0 灯箱 / 详情配图全屏放大预览 -->
  <div
    v-if="zoomImage"
    class="meta-mask"
    v-mask-close="closeZoom"
  >
    <div class="gdet-zoom-box">
      <div class="gdet-zoom-head">
        <span>{{ zoomImage.label }}</span>
        <button class="sm" @click="closeZoom">关闭</button>
      </div>
      <img :src="zoomImage.src" alt="" class="gdet-zoom-img" />
    </div>
  </div>
</template>
