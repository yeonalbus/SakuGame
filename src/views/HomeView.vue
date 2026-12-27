<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, ref, watch } from "vue";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { api, errorText, onTransferState } from "../api";
import { askConfirm } from "../confirm";
import { startWritebackWithMissingFallback } from "../writeback";
import ArchiveToHddDialog from "../components/ArchiveToHddDialog.vue";
import GameCard from "../components/GameCard.vue";
import HomeFilterPanel from "../components/HomeFilterPanel.vue";
import HomeSearchBar from "../components/HomeSearchBar.vue";
import MetadataDialog from "../components/MetadataDialog.vue";
import WritebackDialog from "../components/WritebackDialog.vue";
import {
  activeQuery,
  appliedFilter,
  clearSearch,
  countActiveFilters,
  matchesPrimaryFilter,
  matchesScope,
  matchesSearch,
  resetFilter,
  splitKeywords,
} from "../homeFilterState";
import {
  exitSelectionMode,
  isGameSelected,
  selectionMode,
  toggleGameSelection,
} from "../homeSelectionState";
import { sortGames, sortState } from "../homeSortState";
import {
  consumeDrillReturn,
  homeScopeKey,
  registerScrollContainer,
  saveDrillOrigin,
  setContainerScrollTop,
} from "../scrollMemory";
import type {
  CollectionRow,
  GameDetail,
  GameDirectLinks,
  GameRow,
  GameVersionRow,
  HomeScope,
  RepositoryRow,
  VersionState,
} from "../types";

const props = defineProps<{
  /** 全库档案（由 App.vue 统一拉取，这里不再自行查库） */
  games: GameRow[];
  /** 次级筛选范围：全部 / 缓存 / 指定仓库 / 指定收藏夹 */
  scope: HomeScope;
  /** 仓库列表（范围文案用） */
  repositories?: RepositoryRow[];
  /** v0.5.0：收藏夹（收藏夹视图按 `game_ids` 过滤、范围文案用） */
  collections?: CollectionRow[];
  /** 全库档案是否仍在加载 */
  loading?: boolean;
}>();

const emit = defineEmits<{
  open: [id: number];
  toast: [text: string, error?: boolean];
  /** v0.5.0：批量增删收藏关系后请求 App 轻量刷新收藏夹 */
  collectionsChanged: [];
  /** v0.6.0 v3：快捷下载元数据后请求 App 轻量刷新全库档案 */
  refreshGames: [];
}>();

function filterByScope(list: GameRow[], scope: HomeScope): GameRow[] {
  // 仓库 / 收藏夹按归属关系过滤，其余（全部 / 本机 / 缓存）统一走 matchesScope 的口径
  if (scope.kind === "repo") return list.filter((g) => g.repository_id === scope.repoId);
  if (scope.kind === "collection") {
    const target = props.collections?.find((c) => c.id === scope.collectionId);
    if (!target) return [];
    const hit = new Set(target.game_ids);
    return list.filter((g) => hit.has(g.id));
  }
  return list.filter((g) => matchesScope(g, scope));
}

/** 当前范围文案 */
const scopeLabel = computed(() => {
  const scope = props.scope;
  if (scope.kind === "all") return "全部";
  if (scope.kind === "local") return "本机";
  if (scope.kind === "cache") return "缓存";
  if (scope.kind === "collection") {
    const target = props.collections?.find((c) => c.id === scope.collectionId);
    return target?.name ?? "收藏夹";
  }
  const repo = props.repositories?.find((r) => r.id === scope.repoId);
  return repo?.name ?? "仓库";
});

/** 计数胶囊分母：当前范围的档案总数（不含首级筛选与搜索，与样板口径一致） */
const scopeOnlyGames = computed(() => filterByScope(props.games, props.scope));

/** 第一层：首级筛选（全库生效，切换仓库不重算） */
const primaryFiltered = computed(() => props.games.filter((g) => matchesPrimaryFilter(g)));

/** 第二层：次级范围 */
const scopedGames = computed(() => filterByScope(primaryFiltered.value, props.scope));

/** 第三层：搜索词（空格分词 AND） */
const finalGames = computed(() => {
  const keywords = splitKeywords(activeQuery.value);
  if (keywords.length === 0) return scopedGames.value;
  return scopedGames.value.filter((g) => matchesSearch(g, keywords));
});

/** 第四层：排序（全库内存排序，切换排序零 IPC 延迟） */
const sortedGames = computed(() => sortGames(finalGames.value, sortState));

/** 当前可见档案 id（排序后，「全选当前」用） */
const visibleIds = computed(() => sortedGames.value.map((g) => g.id));

/** 收藏夹视图且该收藏夹为空（区别于「筛选无命中」的空态文案） */
const collectionEmpty = computed(() => {
  const scope = props.scope;
  if (scope.kind !== "collection") return false;
  const target = props.collections?.find((c) => c.id === scope.collectionId);
  return (target?.game_ids.length ?? 0) === 0;
});

const hasFilter = computed(() => countActiveFilters() > 0);
const hasQuery = computed(() => activeQuery.value.trim().length > 0);

// ---------------------------------------------------------------------------
// v0.6.0：滚动位置记忆（单步下钻返回）
// ---------------------------------------------------------------------------

const scrollEl = ref<HTMLElement | null>(null);
/** 首载 / 返回时列表可能仍在加载，等 loading 结束再恢复，否则 scrollTop 会被 clamp 到 0 */
let stopLoadingWatch: (() => void) | null = null;

function restoreWhenReady(top: number) {
  const apply = () => {
    void nextTick(() => setContainerScrollTop("home", top));
  };
  if (!props.loading) {
    apply();
    return;
  }
  stopLoadingWatch = watch(
    () => props.loading,
    (loadingNow) => {
      if (!loadingNow) {
        stopLoadingWatch?.();
        stopLoadingWatch = null;
        apply();
      }
    },
  );
}

onMounted(() => {
  registerScrollContainer("home", scrollEl.value);
  // 路径 A（v-if 重建：详情页 / 收藏夹页 / 搬运页返回主页）→ 消费一次下钻记忆
  const saved = consumeDrillReturn(homeScopeKey(props.scope));
  restoreWhenReady(saved?.scrollTop ?? 0);
  document.addEventListener("click", onGlobalClick);
  document.addEventListener("keydown", onGlobalKeydown);
  window.addEventListener("resize", closeCtxMenu);
  void onTransferState((t) => {
    if (t && pendingCtxWritebackId.value === t.task_id) {
      if (t.status === "waiting_confirm") {
        pendingCtxWritebackId.value = null;
        wbTaskId.value = t.task_id;
        wbDialogOpen.value = true;
      } else if (t.status === "done" && t.total_files === 0) {
        pendingCtxWritebackId.value = null;
        emit("toast", "未检测到新增或修改的文件，无需回写");
      } else if (t.status === "error" || t.status === "cancelled") {
        pendingCtxWritebackId.value = null;
      }
    }
    if (t && (t.status === "done" || t.status === "cancelled")) {
      emit("refreshGames");
    }
  }).then((fn) => {
    unlistenTransfer = fn;
  });
});

// ---------------------------------------------------------------------------
// 主页卡片右键菜单（主操作 / 收藏夹 / 打开目录 / 下载元数据 / 流转）
// ---------------------------------------------------------------------------

const ctxMenuEl = ref<HTMLElement | null>(null);
const ctxOpen = ref(false);
const ctxGame = ref<GameRow | null>(null);
const ctxPos = ref({ x: 0, y: 0 });
const ctxDetail = ref<GameDetail | null>(null);
const ctxLinks = ref<GameDirectLinks | null>(null);
const ctxStates = ref<Record<number, VersionState>>({});
const ctxSubKey = ref<"col" | "dir" | null>(null);
const ctxSubFlipLeft = ref(false);
const ctxRatingEditing = ref(false);
const ctxRatingInput = ref("");
const ctxRatingSaving = ref(false);
const ctxRatingInputEl = ref<HTMLInputElement | null>(null);
let ctxReqSeq = 0;
let subCloseTimer: number | null = null;
let unlistenTransfer: UnlistenFn | null = null;

// 右键触发的入库弹窗 / 回写弹窗状态
const archiveDialogOpen = ref(false);
const archiveDetail = ref<GameDetail | null>(null);
const archiveSsdPath = ref<string | null>(null);
const archiveRunning = ref(false);
const wbDialogOpen = ref(false);
const wbTaskId = ref(0);
const pendingCtxWritebackId = ref<number | null>(null);

const hddRepos = computed(() =>
  (props.repositories ?? []).filter((r) => r.storage_type === "hdd"),
);

function pickTargetVersion(d: GameDetail | null): GameVersionRow | null {
  if (!d || d.versions.length === 0) return null;
  if (d.selected_version_id) {
    const hit = d.versions.find((v) => v.id === d.selected_version_id);
    if (hit) return hit;
  }
  return d.versions[0];
}

function versionCanLaunch(v: GameVersionRow): boolean {
  if ((v.launch_mode ?? "direct") === "steam" && Boolean((v.steam_appid ?? "").trim())) {
    return true;
  }
  return v.executables.some((e) => e.is_selected && !e.invalid);
}

const ctxTargetVersion = computed(() => pickTargetVersion(ctxDetail.value));
const ctxVersionLink = computed(() => {
  const links = ctxLinks.value;
  if (!links) return null;
  const tv = ctxTargetVersion.value;
  if (tv) {
    const hit = links.versions.find((v) => v.version_id === tv.id);
    if (hit) return hit;
  }
  return links.versions[0] ?? null;
});
const ctxIsSsd = computed(() => ctxGame.value?.repo_storage_type === "ssd");
const ctxIsCached = computed(() => Boolean(ctxGame.value?.has_cached_version));
const ctxCanLaunch = computed(() => {
  const g = ctxGame.value;
  if (!g || g.status === "missing") return false;
  if (!ctxIsSsd.value && !ctxIsCached.value) return false;
  const tv = ctxTargetVersion.value;
  if (!tv) return true; // 详情未返回前允许点击，后端会兜底校验
  return versionCanLaunch(tv);
});

function openSubMenu(key: "col" | "dir") {
  if (subCloseTimer !== null) {
    window.clearTimeout(subCloseTimer);
    subCloseTimer = null;
  }
  ctxSubKey.value = key;
  const el = ctxMenuEl.value;
  if (el) {
    const rect = el.getBoundingClientRect();
    ctxSubFlipLeft.value = rect.right + 195 > window.innerWidth;
  }
}

function scheduleCloseSubMenu(key: "col" | "dir") {
  if (subCloseTimer !== null) window.clearTimeout(subCloseTimer);
  subCloseTimer = window.setTimeout(() => {
    if (ctxSubKey.value === key) ctxSubKey.value = null;
  }, 160);
}

function closeCtxMenu() {
  if (subCloseTimer !== null) {
    window.clearTimeout(subCloseTimer);
    subCloseTimer = null;
  }
  ctxOpen.value = false;
  ctxSubKey.value = null;
  ctxRatingEditing.value = false;
  ctxRatingInput.value = "";
  ctxRatingSaving.value = false;
  ctxGame.value = null;
}

function onGlobalClick(e: MouseEvent) {
  if (!ctxOpen.value) return;
  const el = ctxMenuEl.value;
  if (el && e.target instanceof Node && el.contains(e.target)) return;
  closeCtxMenu();
}

function onGlobalKeydown(e: KeyboardEvent) {
  if (e.key === "Escape" && ctxOpen.value) {
    if (ctxRatingEditing.value) {
      ctxRatingEditing.value = false;
      return;
    }
    closeCtxMenu();
  }
}

async function onCardContextMenu(game: GameRow, ev: MouseEvent) {
  if (selectionMode.value) return;
  ctxGame.value = game;
  ctxDetail.value = null;
  ctxLinks.value = null;
  ctxStates.value = {};
  ctxSubKey.value = null;
  ctxRatingEditing.value = false;
  ctxRatingInput.value = "";
  ctxRatingSaving.value = false;
  ctxOpen.value = true;
  ctxPos.value = { x: ev.clientX, y: ev.clientY };
  await nextTick();
  const el = ctxMenuEl.value;
  if (el) {
    const mw = el.offsetWidth || 205;
    const mh = el.offsetHeight || 260;
    ctxPos.value = {
      x: Math.max(8, Math.min(ev.clientX, window.innerWidth - mw - 12)),
      y: Math.max(8, Math.min(ev.clientY, window.innerHeight - mh - 12)),
    };
  }
  const seq = ++ctxReqSeq;
  try {
    const [d, links, states] = await Promise.all([
      api.getGame(game.id),
      api.getGameDirectLinks(game.id),
      api.getVersionStates(game.id),
    ]);
    if (seq !== ctxReqSeq || !ctxOpen.value) return;
    ctxDetail.value = d;
    ctxLinks.value = links;
    const map: Record<number, VersionState> = {};
    for (const s of states) map[s.version_id] = s;
    ctxStates.value = map;
  } catch {
    /* 详情预取失败不阻断基础菜单 */
  }
}

async function ctxLaunchGame() {
  const g = ctxGame.value;
  if (!g || !ctxCanLaunch.value) return;
  closeCtxMenu();
  try {
    await api.launchGame(g.id);
    emit("toast", `正在启动「${g.display_name}」`);
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function ctxPullToCache() {
  const g = ctxGame.value;
  if (!g) return;
  const d = ctxDetail.value ?? (await api.getGame(g.id).catch(() => null));
  closeCtxMenu();
  const ver = d?.versions.find((v) => v.id === d.selected_version_id && v.game_type !== "archive")
    ?? d?.versions.find((v) => v.game_type !== "archive")
    ?? null;
  if (!ver) {
    emit("toast", "未找到可搬运的非压缩包版本，请进入详情页检查", true);
    return;
  }
  try {
    const pf = await api.preflightTransfer(ver.id);
    if (pf.ok) {
      await api.startTransfer(ver.id);
      emit("toast", `已开始搬运「${g.display_name}」到缓存池`);
    } else if (pf.reason === "quota_exceeded" || pf.reason === "disk_exceeded") {
      emit("toast", "缓存池空间不足，请打开详情页进行智能清理腾出空间", true);
    } else {
      await api.startTransfer(ver.id);
    }
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

function ctxOpenDetail() {
  const g = ctxGame.value;
  if (!g) return;
  closeCtxMenu();
  onOpenCard(g.id);
}

async function openCtxRatingEditor() {
  const g = ctxGame.value;
  if (!g) return;
  ctxSubKey.value = null;
  ctxRatingInput.value =
    g.user_rating !== null && g.user_rating !== undefined ? String(g.user_rating) : "";
  ctxRatingEditing.value = true;
  await nextTick();
  ctxRatingInputEl.value?.focus();
  ctxRatingInputEl.value?.select();
}

function cancelCtxRating() {
  ctxRatingEditing.value = false;
}

async function submitCtxRating() {
  const g = ctxGame.value;
  if (!g || ctxRatingSaving.value) return;
  const raw = ctxRatingInput.value.trim();
  let val: number | null = null;
  if (raw) {
    const parsed = Number(raw);
    if (!Number.isFinite(parsed) || parsed < 0 || parsed > 5) {
      emit("toast", "用户评分需在 0 ~ 5 之间", true);
      await nextTick();
      ctxRatingInputEl.value?.focus();
      ctxRatingInputEl.value?.select();
      return;
    }
    val = parsed;
  }
  ctxRatingSaving.value = true;
  try {
    await api.setGameUserRating(g.id, val);
    closeCtxMenu();
    emit(
      "toast",
      val === null ? "已清除用户评分" : `已更新用户评分：${val.toFixed(2)}`,
    );
    emit("refreshGames");
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    ctxRatingSaving.value = false;
  }
}

async function ctxToggleCollection(col: CollectionRow) {
  const g = ctxGame.value;
  if (!g) return;
  const inCol = col.game_ids.includes(g.id);
  try {
    if (inCol) {
      await api.removeGamesFromCollection(col.id, [g.id]);
      emit("toast", `已从「${col.name}」移除`);
    } else {
      await api.addGamesToCollection(col.id, [g.id]);
      emit("toast", `已加入「${col.name}」`);
    }
    emit("collectionsChanged");
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function ctxOpenDir(path: string | null | undefined) {
  if (!path) return;
  closeCtxMenu();
  try {
    await api.openInExplorer(path);
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

function ctxDownloadMeta() {
  const g = ctxGame.value;
  if (!g) return;
  closeCtxMenu();
  onQuickDownloadMeta(g.id);
}

async function ctxOpenArchiveToHdd() {
  const g = ctxGame.value;
  if (!g) return;
  const d = ctxDetail.value ?? (await api.getGame(g.id).catch(() => null));
  const states = Object.keys(ctxStates.value).length > 0
    ? Object.values(ctxStates.value)
    : await api.getVersionStates(g.id).catch(() => [] as VersionState[]);
  closeCtxMenu();
  if (!d) {
    emit("toast", "读取档案详情失败", true);
    return;
  }
  const repo = (props.repositories ?? []).find((r) => r.id === d.repository_id);
  archiveDetail.value = d;
  archiveSsdPath.value = repo?.active_locator ?? null;
  archiveRunning.value = states.some((s) => s.play_status !== "idle");
  archiveDialogOpen.value = true;
}

async function ctxWriteback(keepCache: boolean) {
  const g = ctxGame.value;
  if (!g) return;
  const d = ctxDetail.value ?? (await api.getGame(g.id).catch(() => null));
  const states = Object.keys(ctxStates.value).length > 0
    ? ctxStates.value
    : Object.fromEntries(
        (await api.getVersionStates(g.id).catch(() => [] as VersionState[])).map((s) => [s.version_id, s]),
      );
  closeCtxMenu();
  if (!d) {
    emit("toast", "读取档案详情失败", true);
    return;
  }
  const cachedVer =
    (d.selected_version_id ? d.versions.find((v) => v.id === d.selected_version_id && states[v.id]?.cached) : null)
    ?? d.versions.find((v) => states[v.id]?.cached)
    ?? null;
  if (!cachedVer) {
    emit("toast", "未找到已缓存版本", true);
    return;
  }
  const ok = await askConfirm(
    keepCache ? "同步存档" : "移出缓存",
    keepCache
      ? `将检测「${cachedVer.display_name}」在缓存池中的变动，让你勾选需要同步到 HDD 仓库 SakuAlter 的文件（缓存池副本将保留）。`
      : `将先检测「${cachedVer.display_name}」在缓存池中的变动，再让你勾选需要回写到 SakuAlter 的文件，最后移除缓存副本。`,
    { confirmText: "开始检测" },
  );
  if (!ok) return;
  try {
    const out = await startWritebackWithMissingFallback(
      cachedVer.id,
      keepCache,
      cachedVer.display_name,
    );
    if (!out) return;
    const { taskId: tid, effectiveKeepCache } = out;
    if (effectiveKeepCache) pendingCtxWritebackId.value = tid;
    emit("toast", effectiveKeepCache ? "已开始检测变动" : "已开始检测变更组");
    window.setTimeout(async () => {
      if (effectiveKeepCache && pendingCtxWritebackId.value !== tid) return;
      const list = await api.listTransfers().catch(() => []);
      const hit = list.find((t) => t.task_id === tid);
      if (hit?.status === "waiting_confirm") {
        pendingCtxWritebackId.value = null;
        wbTaskId.value = hit.task_id;
        wbDialogOpen.value = true;
      } else if (effectiveKeepCache && hit?.status === "done" && hit.total_files === 0) {
        pendingCtxWritebackId.value = null;
        emit("toast", "未检测到新增或修改的文件，无需回写");
      }
    }, 700);
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

/** 点开卡片前记录来源与滚动位置，供详情页「← 返回」恢复 */
function onOpenCard(id: number) {
  saveDrillOrigin(homeScopeKey(props.scope), "home");
  emit("open", id);
}

// ---------------------------------------------------------------------------
// v0.6.0 v3：卡片快捷下载元数据（直接在本视图挂载 MetadataDialog）
// ---------------------------------------------------------------------------

const metaDialogOpen = ref(false);
const metaDialogGame = ref<GameRow | null>(null);

function onQuickDownloadMeta(id: number) {
  const target = props.games.find((g) => g.id === id);
  if (!target) return;
  metaDialogGame.value = target;
  metaDialogOpen.value = true;
}

function onMetaDialogSaved(message: string) {
  emit("toast", message);
}

/**
 * 弹窗的任何关闭路径（保存成功 / 取消 / 右上角关闭）都请求刷新档案：
 * `cancel_conflict` 在点「取消」时同样会把补全的空缺字段落库并改写 `source`，
 * 只监听 `saved` 会漏掉这部分状态变化。刷新由 App 轻量完成，
 * 不清空搜索词、不重置筛选与排序、不改变当前滚动位置。
 */
function onMetaDialogClose() {
  metaDialogOpen.value = false;
  metaDialogGame.value = null;
  emit("refreshGames");
}

// 路径 B（同实例切换：已在主页时侧栏平级切换 scope）→ 置顶
watch(
  () => props.scope,
  () => {
    exitSelectionMode();
    setContainerScrollTop("home", 0);
  },
);

// 列表内变更搜索词 / 首级筛选 / 排序 → 置顶
watch([activeQuery, () => ({ ...appliedFilter }), () => ({ ...sortState })], () => {
  void nextTick(() => setContainerScrollTop("home", 0));
});

// 离开主页视图（HomeView 由 v-if 控制，切视图即卸载）→ 注销容器并清空多选
onUnmounted(() => {
  registerScrollContainer("home", null);
  stopLoadingWatch?.();
  stopLoadingWatch = null;
  document.removeEventListener("click", onGlobalClick);
  document.removeEventListener("keydown", onGlobalKeydown);
  window.removeEventListener("resize", closeCtxMenu);
  unlistenTransfer?.();
  unlistenTransfer = null;
  closeCtxMenu();
  exitSelectionMode();
});
</script>

<template>
  <div class="home-view">
    <HomeFilterPanel
      :games="games"
      :scope-label="scopeLabel"
      :scoped-total="scopeOnlyGames.length"
      :filtered-count="finalGames.length"
      :visible-ids="visibleIds"
      :collections="collections ?? []"
      :repositories="repositories ?? []"
      :scope="scope"
      @toast="(text, error) => emit('toast', text, error)"
      @collections-changed="emit('collectionsChanged')"
    >
      <HomeSearchBar />
    </HomeFilterPanel>

    <!-- 独立滚动区：空态与卡片墙在这里滚动，上方固定头部不参与滚动 -->
    <div class="home-scroll" ref="scrollEl" @scroll.passive="closeCtxMenu">
      <div class="empty" v-if="loading">加载中…</div>
      <div class="empty" v-else-if="games.length === 0">
        还没有游戏档案<br /><span class="faint">到「设置 → 仓库管理」添加仓库路径并扫描</span>
      </div>
      <div class="empty-box" v-else-if="collectionEmpty">
        <div class="big">当前收藏夹暂无游戏</div>
        <div class="desc">
          在主页开启右上角「多选」，勾选游戏后点「加入收藏夹」即可把游戏收进这里
        </div>
      </div>
      <div class="empty-box" v-else-if="finalGames.length === 0">
        <div class="big">没有符合当前条件的游戏档案</div>
        <div class="desc">
          当前范围：{{ scopeLabel }} · 可尝试调整筛选条件、清空搜索或切回「全部」
        </div>
        <div class="home-empty-actions">
          <button v-if="hasFilter" type="button" @click="resetFilter()">重置筛选</button>
          <button v-if="hasQuery" type="button" @click="clearSearch()">清除搜索</button>
        </div>
      </div>
      <div class="grid" v-else>
        <GameCard
          v-for="g in sortedGames"
          :key="g.id"
          :game="g"
          :selectable="selectionMode"
          :selected="isGameSelected(g.id)"
          @open="onOpenCard"
          @toggle-select="toggleGameSelection"
          @download-meta="onQuickDownloadMeta"
          @contextmenu="onCardContextMenu"
        />
      </div>
    </div>

    <!-- v0.6.0 v3：快捷下载元数据弹窗。
         常驻挂载（不用 v-if）：MetadataDialog 靠 `open` 变化触发内部初始化（watch 非 immediate），
         若挂载即传 open=true 会跳过预填与自动识别；未选档案时 gameId 传 0 占位。 -->
    <MetadataDialog
      :open="metaDialogOpen"
      :game-id="metaDialogGame?.id ?? 0"
      :initial-query="metaDialogGame?.game_code || ''"
      @close="onMetaDialogClose"
      @saved="onMetaDialogSaved"
      @toast="(text, error) => emit('toast', text, error)"
    />

    <!-- 主页卡片右键上下文菜单 -->
    <div
      v-if="ctxOpen && ctxGame"
      ref="ctxMenuEl"
      class="home-ctx-menu"
      :style="{ left: `${ctxPos.x}px`, top: `${ctxPos.y}px` }"
      @contextmenu.prevent
    >
      <button
        v-if="ctxIsSsd || ctxIsCached"
        type="button"
        class="home-ctx-item"
        :class="{ disabled: !ctxCanLaunch }"
        :disabled="!ctxCanLaunch"
        @click="ctxLaunchGame"
      >
        <span class="home-ctx-left">
          <span class="home-ctx-ic">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <polygon points="6 4 20 12 6 20 6 4" />
            </svg>
          </span>
          启动游戏
        </span>
      </button>
      <button
        v-else
        type="button"
        class="home-ctx-item"
        :disabled="ctxGame.status === 'missing'"
        @click="ctxPullToCache"
      >
        <span class="home-ctx-left">
          <span class="home-ctx-ic">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4" />
              <polyline points="7 10 12 15 17 10" />
              <line x1="12" y1="15" x2="12" y2="3" />
            </svg>
          </span>
          搬运到缓存
        </span>
      </button>
      <div v-if="ctxRatingEditing" class="home-ctx-rating-inline" @click.stop>
        <input
          ref="ctxRatingInputEl"
          v-model="ctxRatingInput"
          type="text"
          inputmode="decimal"
          class="home-ctx-rating-input"
          :placeholder="
            ctxGame.meta_rating != null
              ? `0~5（社区 ${ctxGame.meta_rating.toFixed(2)}）`
              : '0 ~ 5（留空清除）'
          "
          :disabled="ctxRatingSaving"
          @keydown.enter.prevent="submitCtxRating"
          @keydown.esc.stop.prevent="cancelCtxRating"
        />
        <button
          type="button"
          class="home-ctx-rating-ok"
          title="保存评分"
          :disabled="ctxRatingSaving"
          @click="submitCtxRating"
        >
          ✓
        </button>
      </div>
      <button v-else type="button" class="home-ctx-item" @click.stop="openCtxRatingEditor">
        <span class="home-ctx-left">
          <span class="home-ctx-ic">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <polygon points="12 2 15.09 8.26 22 9.27 17 14.14 18.18 21.02 12 17.77 5.82 21.02 7 14.14 2 9.27 8.91 8.26 12 2" />
            </svg>
          </span>
          用户评分
        </span>
      </button>
      <button type="button" class="home-ctx-item" @click="ctxOpenDetail">
        <span class="home-ctx-left">
          <span class="home-ctx-ic">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z" />
              <polyline points="14 2 14 8 20 8" />
              <line x1="16" y1="13" x2="8" y2="13" />
              <line x1="16" y1="17" x2="8" y2="17" />
            </svg>
          </span>
          查看详情
        </span>
      </button>

      <div class="home-ctx-sep" />

      <div
        class="home-ctx-item home-ctx-has-sub"
        :class="{ 'sub-open': ctxSubKey === 'col', 'sub-left': ctxSubFlipLeft }"
        @mouseenter="openSubMenu('col')"
        @mouseleave="scheduleCloseSubMenu('col')"
        @click.stop="openSubMenu('col')"
      >
        <span class="home-ctx-left">
          <span class="home-ctx-ic">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <polygon points="12 2 15.09 8.26 22 9.27 17 14.14 18.18 21.02 12 17.77 5.82 21.02 7 14.14 2 9.27 8.91 8.26 12 2" />
            </svg>
          </span>
          加入收藏夹
        </span>
        <span class="home-ctx-arrow">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
            <polyline points="9 18 15 12 9 6" />
          </svg>
        </span>
        <div class="home-ctx-sub">
          <div v-if="(collections ?? []).length === 0" class="home-ctx-empty">暂无收藏夹</div>
          <button
            v-for="col in collections ?? []"
            :key="col.id"
            type="button"
            class="home-ctx-item"
            @click.stop="ctxToggleCollection(col)"
          >
            <span class="home-ctx-left">
              <span class="home-ctx-check">
                <svg
                  v-if="col.game_ids.includes(ctxGame.id)"
                  viewBox="0 0 24 24"
                  fill="none"
                  stroke="currentColor"
                  stroke-width="2.5"
                  stroke-linecap="round"
                  stroke-linejoin="round"
                >
                  <polyline points="20 6 9 17 4 12" />
                </svg>
              </span>
              <span>{{ col.name }}</span>
            </span>
          </button>
        </div>
      </div>

      <div
        class="home-ctx-item home-ctx-has-sub"
        :class="{ 'sub-open': ctxSubKey === 'dir', 'sub-left': ctxSubFlipLeft }"
        @mouseenter="openSubMenu('dir')"
        @mouseleave="scheduleCloseSubMenu('dir')"
        @click.stop="openSubMenu('dir')"
      >
        <span class="home-ctx-left">
          <span class="home-ctx-ic">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z" />
            </svg>
          </span>
          打开目录
        </span>
        <span class="home-ctx-arrow">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
            <polyline points="9 18 15 12 9 6" />
          </svg>
        </span>
        <div class="home-ctx-sub">
          <button
            v-if="ctxVersionLink?.cache_path"
            type="button"
            class="home-ctx-item"
            @click.stop="ctxOpenDir(ctxVersionLink.cache_path)"
          >
            <span class="home-ctx-left">版本缓存目录</span>
          </button>
          <button
            type="button"
            class="home-ctx-item"
            :class="{ disabled: !ctxVersionLink?.repo_path }"
            :disabled="!ctxVersionLink?.repo_path"
            @click.stop="ctxOpenDir(ctxVersionLink?.repo_path)"
          >
            <span class="home-ctx-left">版本仓库目录</span>
          </button>
          <button
            type="button"
            class="home-ctx-item"
            :class="{ disabled: !ctxLinks?.repo_root }"
            :disabled="!ctxLinks?.repo_root"
            @click.stop="ctxOpenDir(ctxLinks?.repo_root)"
          >
            <span class="home-ctx-left">游戏仓库根目录</span>
          </button>
          <button
            type="button"
            class="home-ctx-item"
            :class="{ disabled: !ctxLinks?.meta_dir }"
            :disabled="!ctxLinks?.meta_dir"
            @click.stop="ctxOpenDir(ctxLinks?.meta_dir)"
          >
            <span class="home-ctx-left">档案资源目录</span>
          </button>
        </div>
      </div>

      <button
        type="button"
        class="home-ctx-item"
        :disabled="ctxGame.status === 'missing'"
        @click="ctxDownloadMeta"
      >
        <span class="home-ctx-left">
          <span class="home-ctx-ic">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <path d="M12 3v12" />
              <polyline points="7 10 12 15 17 10" />
              <path d="M4 20h16" />
            </svg>
          </span>
          下载元数据
        </span>
      </button>

      <template v-if="ctxIsSsd">
        <div class="home-ctx-sep" />
        <button
          type="button"
          class="home-ctx-item highlight"
          :disabled="ctxGame.status === 'missing'"
          @click="ctxOpenArchiveToHdd"
        >
          <span class="home-ctx-left">
            <span class="home-ctx-ic">
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                <polyline points="17 1 21 5 17 9" />
                <path d="M3 11V9a4 4 0 0 1 4-4h14" />
                <path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4" />
              </svg>
            </span>
            移入仓库
          </span>
        </button>
      </template>
      <template v-else-if="ctxIsCached">
        <div class="home-ctx-sep" />
        <button type="button" class="home-ctx-item" @click="ctxWriteback(true)">
          <span class="home-ctx-left">
            <span class="home-ctx-ic">
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                <polyline points="17 11 12 6 7 11" />
                <line x1="12" y1="6" x2="12" y2="18" />
                <path d="M4 20h16" />
              </svg>
            </span>
            同步存档
          </span>
        </button>
        <button type="button" class="home-ctx-item danger" @click="ctxWriteback(false)">
          <span class="home-ctx-left">
            <span class="home-ctx-ic">
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                <polyline points="3 6 5 6 21 6" />
                <path d="M19 6l-1 14a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2L5 6" />
                <path d="M10 11v6" />
                <path d="M14 11v6" />
              </svg>
            </span>
            移出缓存
          </span>
        </button>
      </template>
    </div>

    <ArchiveToHddDialog
      v-if="archiveDialogOpen && archiveDetail"
      :open="true"
      :game-id="archiveDetail.id"
      :game-name="archiveDetail.display_name"
      :versions="archiveDetail.versions"
      :hdd-repos="hddRepos"
      :ssd-repo-path="archiveSsdPath"
      :game-running="archiveRunning"
      @close="archiveDialogOpen = false"
      @started="
        archiveDialogOpen = false;
        emit('refreshGames');
      "
      @toast="(text, error) => emit('toast', text, error)"
    />

    <WritebackDialog
      :open="wbDialogOpen"
      :task-id="wbTaskId"
      @close="wbDialogOpen = false"
      @confirmed="emit('refreshGames')"
      @toast="(text, error) => emit('toast', text, error)"
    />
  </div>
</template>
