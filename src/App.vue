<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, ref, watch } from "vue";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { openUrl } from "@tauri-apps/plugin-opener";
import Sidebar from "./components/Sidebar.vue";
import TitleBar from "./components/TitleBar.vue";
import ConfirmDialog from "./components/ConfirmDialog.vue";
import HomeView from "./views/HomeView.vue";
import CollectionWallView from "./views/CollectionWallView.vue";
import GameDetailView from "./views/GameDetailView.vue";
import HistoryView from "./views/HistoryView.vue";
import RecommendView from "./views/RecommendView.vue";
import TransferView from "./views/TransferView.vue";
import SettingsView from "./views/SettingsView.vue";
import WordCloudView from "./views/WordCloudView.vue";
import NotesView from "./views/NotesView.vue";
import { api, errorText, onScanFinished, onTransferState, onTrayConfirmExit, onTrayNavigate } from "./api";
import { askConfirm } from "./confirm";
import { isPinnedInSidebar } from "./collectionPin";
import { jumpToSearchNoHistory, jumpToTagFilter, jumpToWorkTypeFilter } from "./homeFilterState";
import { recordGameView } from "./viewHistoryState";
import {
  clearScrollMemory,
  homeScopeKey,
  peekPendingReturnKey,
  registerScrollContainer,
  setContainerScrollTop,
} from "./scrollMemory";
import type {
  AppUpdateInfo,
  CollectionRow,
  GameRow,
  HomeScope,
  RepositoryRow,
  TransferTaskView,
  ViewKey,
} from "./types";

const view = ref<ViewKey>("home");
const selectedGameId = ref<number | null>(null);
/** v0.6.0：详情页来源（决定「← 返回」回到主页 / 搬运页 / 推荐页 / 历史页，以及侧栏高亮） */
const detailOrigin = ref<"home" | "transfer" | "recommend" | "history">("home");
/** v0.6.0：共享滚动容器 `.main`（搬运页 / 详情页滚动），注册给 scrollMemory */
const mainEl = ref<HTMLElement | null>(null);
const toast = ref<{ text: string; error: boolean } | null>(null);
let toastTimer: number | undefined;

// ---------------------------------------------------------------------------
// v0.5.0：全应用唯一数据源（仓库 + 全库档案），Sidebar / HomeView 一律走 props
// ---------------------------------------------------------------------------

const repositories = ref<RepositoryRow[]>([]);
const games = ref<GameRow[]>([]);
/** v0.5.0：收藏夹（侧边栏收藏架 / 主页收藏夹视图 / 编辑档案共用同一份数据） */
const collections = ref<CollectionRow[]>([]);
const notesCount = ref(0);
const transferTasks = ref<TransferTaskView[]>([]);
const loading = ref(true);

const SIDEBAR_MIN = 200;
const SIDEBAR_MAX = 320;
const SIDEBAR_DEFAULT = 240;
const SIDEBAR_STORAGE_KEY = "sakugame_sidebar_width";

function clampSidebarWidth(w: number): number {
  return Math.min(SIDEBAR_MAX, Math.max(SIDEBAR_MIN, Math.round(w)));
}

function applySidebarWidth(w: number) {
  document.documentElement.style.setProperty("--sidebar-w", `${clampSidebarWidth(w)}px`);
}

function loadSavedSidebarWidth(): number {
  try {
    const raw = localStorage.getItem(SIDEBAR_STORAGE_KEY);
    if (!raw) return SIDEBAR_DEFAULT;
    const n = Number(raw);
    return Number.isFinite(n) ? clampSidebarWidth(n) : SIDEBAR_DEFAULT;
  } catch {
    return SIDEBAR_DEFAULT;
  }
}

function onSidebarResize(width: number) {
  const clamped = clampSidebarWidth(width);
  applySidebarWidth(clamped);
  try {
    localStorage.setItem(SIDEBAR_STORAGE_KEY, String(clamped));
  } catch {
    /* 忽略本地存储写入失败 */
  }
}

const transferIndicator = computed<{
  tone: "idle" | "running" | "paused" | "danger";
  count: number;
  title: string;
}>(() => {
  const active = transferTasks.value.filter(
    (t) => t.status !== "done" && t.status !== "cancelled",
  );
  if (active.length === 0) {
    return { tone: "idle", count: 0, title: "搬运 · 空闲" };
  }
  const hasDanger = active.some((t) => t.status === "error" || t.status === "waiting_confirm");
  if (hasDanger) {
    return {
      tone: "danger",
      count: active.length,
      title: `搬运异常或待确认（${active.length} 个任务）`,
    };
  }
  const hasRunning = active.some((t) => t.status === "running" || t.status === "queued");
  if (hasRunning) {
    return {
      tone: "running",
      count: active.length,
      title: `搬运进行中（${active.length} 个任务）`,
    };
  }
  return {
    tone: "paused",
    count: active.length,
    title: `搬运已暂停（${active.length} 个任务）`,
  };
});

async function reloadTransferTasks() {
  try {
    transferTasks.value = await api.listTransfers();
  } catch {
    /* 搬运列表刷新失败不打断当前视图 */
  }
}
const homeScope = ref<HomeScope>({ kind: "all" });
/** 极简「新建收藏」弹窗 */
const createCollectionOpen = ref(false);
const createCollectionName = ref("");
const createCollectionBusy = ref(false);
const createCollectionInputEl = ref<HTMLInputElement | null>(null);
const unlisteners: UnlistenFn[] = [];

function openCreateCollectionModal() {
  createCollectionName.value = "";
  createCollectionOpen.value = true;
  void nextTick(() => createCollectionInputEl.value?.focus());
}

function closeCreateCollectionModal() {
  createCollectionOpen.value = false;
  createCollectionName.value = "";
}

async function submitCreateCollection() {
  if (createCollectionBusy.value) return;
  const name = createCollectionName.value.trim();
  if (!name) {
    showToast("名称不能为空", true);
    return;
  }
  createCollectionBusy.value = true;
  try {
    await api.createCollection(name);
    closeCreateCollectionModal();
    await reloadCollections();
    showToast(`已创建「${name}」`);
  } catch (e) {
    showToast(errorText(e), true);
  } finally {
    createCollectionBusy.value = false;
  }
}

/**
 * 侧栏徽章计数：全部 / 本机（SSD 原地直玩）/ 缓存（HDD 缓存池）/ 各仓库
 *
 * v0.7.0 口径：
 * - `local`：`repo_storage_type = 'ssd'` 且有效的档案（与 `list_games` 的 `status='ok'` 一致，另加防御）
 * - `cache`：严格限定 HDD 缓存池——`repo_storage_type = 'hdd' && has_cached_version`
 */
const counts = computed(() => {
  const byRepo: Record<number, number> = {};
  let cache = 0;
  let local = 0;
  for (const g of games.value) {
    byRepo[g.repository_id] = (byRepo[g.repository_id] ?? 0) + 1;
    if (g.repo_storage_type === "ssd" && g.status !== "missing") local += 1;
    if (g.repo_storage_type === "hdd" && g.has_cached_version) cache += 1;
  }
  return { all: games.value.length, local, cache, byRepo };
});

/**
 * v0.7.0：本机档案清零（最后一个 SSD 仓库被删 / 被改成 HDD）时，
 * 若正停留在「本机」范围则自动回退「全部」，避免落在空列表上。
 */
watch(
  () => counts.value.local,
  (n) => {
    if (n === 0 && homeScope.value.kind === "local") {
      homeScope.value = { kind: "all" };
    }
  },
);

/** 主页范围对应的侧栏高亮标识（未置顶收藏夹回落到「全部收藏」） */
function homeScopeActiveKey(scope: HomeScope): string {
  if (scope.kind === "repo") return `repo:${scope.repoId}`;
  if (scope.kind === "collection") {
    // 侧栏没有该收藏夹节点（未置顶或超出前 5 个）时高亮「全部收藏」
    return isPinnedInSidebar(collections.value, scope.collectionId)
      ? `collection:${scope.collectionId}`
      : "collections";
  }
  return scope.kind;
}

/**
 * 侧栏高亮标识：主页范围用 scope；详情页继承来源（搬运页进详情高亮「搬运」，
 * 主页/收藏夹进详情保持来源项）；其他视图用 ViewKey。
 */
const sidebarActive = computed(() => {
  if (view.value === "detail") {
    if (detailOrigin.value === "transfer") return "transfer";
    if (detailOrigin.value === "recommend") return "recommend";
    if (detailOrigin.value === "history") return "history";
    return homeScopeActiveKey(homeScope.value);
  }
  if (view.value === "home") return homeScopeActiveKey(homeScope.value);
  return view.value;
});

/** 当前激活的次级范围失效（仓库 / 收藏夹已被删除）时回退「全部」 */
function ensureScopeValid() {
  const scope = homeScope.value;
  if (scope.kind === "repo" && !repositories.value.some((r) => r.id === scope.repoId)) {
    homeScope.value = { kind: "all" };
  } else if (
    scope.kind === "collection" &&
    !collections.value.some((c) => c.id === scope.collectionId)
  ) {
    homeScope.value = { kind: "all" };
  }
}

async function reload() {
  try {
    const [repos, list, colls, notes] = await Promise.all([
      api.listRepositories(),
      api.listGames(null),
      api.listCollections(),
      api.listGlobalNotes(),
    ]);
    repositories.value = repos;
    games.value = list;
    collections.value = colls;
    notesCount.value = notes.length;
    ensureScopeValid();
  } catch (e) {
    showToast(errorText(e), true);
  } finally {
    loading.value = false;
  }
}

async function reloadNotesCount() {
  try {
    const notes = await api.listGlobalNotes();
    notesCount.value = notes.length;
  } catch {
    /* 计数刷新失败不打断当前视图 */
  }
}

/** 轻量刷新：仅拉收藏夹及其关系（增删关系 / 重命名 / 排序后调用，不重载游戏列表） */
async function reloadCollections() {
  try {
    collections.value = await api.listCollections();
    ensureScopeValid();
  } catch (e) {
    showToast(errorText(e), true);
  }
}

/**
 * v0.6.0 v3：轻量刷新全库档案（主页快捷下载元数据后调用）。
 * 只重拉 `list_games`，不重设 `homeScope` / 不碰滚动记忆 / 不显示整页加载态，
 * 因此搜索词、筛选、排序与滚动位置都保持不变。
 */
async function refreshGames() {
  try {
    games.value = await api.listGames(null);
  } catch (e) {
    showToast(errorText(e), true);
  }
}

function showToast(text: string, error = false) {
  toast.value = { text, error };
  window.clearTimeout(toastTimer);
  toastTimer = window.setTimeout(() => {
    toast.value = null;
  }, 3600);
}

// ---------------------------------------------------------------------------
// v0.7.0 v2：Git 版本更新检测（启动静默检查 + 克制提示条）
// ---------------------------------------------------------------------------

/** 检查到的新版本（null = 无更新 / 尚未返回 / 静默失败） */
const updateInfo = ref<AppUpdateInfo | null>(null);
/** 用户点了 × 关闭本次提示（不落盘，重启后重新提示） */
const updateBannerClosed = ref(false);
let updateTimer: number | undefined;

/**
 * 启动约 3s 后的静默检查：任何网络 / 代理 / 限流 / 超时错误一律吞掉，
 * 只在 `has_update === true` 时通过提示条打扰用户一次。
 */
async function silentCheckUpdate() {
  try {
    const info = await api.checkAppUpdate();
    if (info.has_update) updateInfo.value = info;
  } catch {
    /* 静默：离线、代理异常、GitHub 限流都不提示 */
  }
}

/** 用系统默认浏览器打开 Release 页面 */
async function openReleasePage() {
  const info = updateInfo.value;
  if (!info) return;
  try {
    await openUrl(info.release_url);
  } catch (e) {
    showToast(errorText(e), true);
  }
}

/** 视图对应的「列表页 key」；非列表页返回 null */
function targetListKey(next: ViewKey): string | null {
  if (next === "home") return homeScopeKey(homeScope.value);
  if (next === "collections" || next === "transfer") return next;
  return null;
}

/**
 * v0.6.0：进入列表页前的记忆处理。
 * - 非列表页（设置 / 推荐 / 详情）一律丢弃挂起记忆；
 * - 列表页之间：命中返回记忆时**不碰任何滚动容器**（交给目标视图
 *   `consumeDrillReturn` 恢复，避免恢复前一帧跳顶）；未命中（平级切换）则
 *   丢弃挂起记忆并把目标列表容器置顶。
 */
function prepareListEntry(next: ViewKey) {
  const key = targetListKey(next);
  if (key === null) {
    clearScrollMemory();
    if (next === "recommend" || next === "history" || next === "wordcloud") {
      setContainerScrollTop("main", 0);
    }
    return;
  }
  if (peekPendingReturnKey() !== key) {
    clearScrollMemory();
    if (key === "transfer") setContainerScrollTop("main", 0);
  }
}

function navigate(next: ViewKey) {
  prepareListEntry(next);
  view.value = next;
  if (next !== "detail") selectedGameId.value = null;
}

/** 侧栏点击「全部 / 缓存 / 仓库N」：切换次级范围并回到主页（平级切换，丢弃挂起记忆） */
function selectScope(scope: HomeScope) {
  const key = homeScopeKey(scope);
  if (peekPendingReturnKey() !== key) clearScrollMemory();
  homeScope.value = scope;
  view.value = "home";
  selectedGameId.value = null;
}

/**
 * v0.6.0：书架墙点进收藏夹 —— 属「列表 → 子页」下钻，**必须保留返回记忆**，
 * 故与 `selectScope` 分开（后者会把它当平级切换清空记忆）。
 */
function openCollection(id: number) {
  homeScope.value = { kind: "collection", collectionId: id };
  view.value = "home";
  selectedGameId.value = null;
}

function openGame(id: number, origin: "home" | "transfer" | "recommend" | "history" = "home") {
  recordGameView(id);
  detailOrigin.value = origin;
  selectedGameId.value = id;
  view.value = "detail";
}

/** 详情页「← 返回」：回到来源列表页（主页 / 搬运页），命中记忆则恢复原滚动位置 */
function closeDetail() {
  navigate(detailOrigin.value);
}

// ---------------------------------------------------------------------------
// v0.6.0（目标四）：详情页点击标签 / 作品类型 / 社团 / 系列 → 直达主页筛选或搜索
// ---------------------------------------------------------------------------

/** 直达主页：丢弃滚动记忆、次级范围回到「全部」并置顶展示新结果 */
function jumpToHome() {
  clearScrollMemory();
  homeScope.value = { kind: "all" };
  view.value = "home";
  selectedGameId.value = null;
}

function onJumpTag(tagId: string) {
  jumpToTagFilter(tagId);
  jumpToHome();
}

function onJumpWorkType(rawWorkType: string) {
  if (!jumpToWorkTypeFilter(rawWorkType)) return;
  jumpToHome();
}

function onJumpSearch(keyword: string) {
  jumpToSearchNoHistory(keyword);
  jumpToHome();
}

onMounted(async () => {
  applySidebarWidth(loadSavedSidebarWidth());
  registerScrollContainer("main", mainEl.value);
  await Promise.all([reload(), reloadTransferTasks()]);
  unlisteners.push(
    await onScanFinished(() => {
      void reload();
    }),
  );
  unlisteners.push(
    await onTransferState((t) => {
      void reloadTransferTasks();
      // 搬运完成 / 回写收尾（或 clean 后写回失败）会改变缓存状态，刷新「缓存」范围与计数
      if (!t || t.status === "done" || (t.direction === "writeback" && t.status === "error")) {
        void reload();
      }
    }),
  );
  unlisteners.push(
    await onTrayNavigate((target) => {
      navigate(target);
    }),
  );
  unlisteners.push(
    await onTrayConfirmExit(async (activeCount) => {
      const ok = await askConfirm(
        "确认退出 SakuGame",
        `当前有 ${activeCount} 项进行中或待确认的搬运任务，退出将中断后台调度。确定要退出吗？`,
        { confirmText: "确认退出", danger: true },
      );
      if (ok) {
        await api.confirmExitApp();
      }
    }),
  );
  // v0.7.0 v2：延迟 3s 静默检查更新，不阻塞首个可用帧
  updateTimer = window.setTimeout(() => void silentCheckUpdate(), 3000);
});

onUnmounted(() => {
  registerScrollContainer("main", null);
  window.clearTimeout(updateTimer);
  for (const off of unlisteners) off();
});
</script>

<template>
  <div class="app">
    <Sidebar
      :active="sidebarActive"
      :repositories="repositories"
      :collections="collections"
      :counts="counts"
      :notes-count="notesCount"
      :transfer-status="transferIndicator"
      @navigate="navigate"
      @select-scope="selectScope"
      @create-collection="openCreateCollectionModal"
      @resize-sidebar="onSidebarResize"
    />

    <!-- 自定义无边框标题栏 -->
    <TitleBar />

    <main
      ref="mainEl"
      class="main"
      :class="{ 'is-home': view === 'home' || view === 'collections' || view === 'notes' }"
    >
      <HomeView
        v-if="view === 'home'"
        :games="games"
        :scope="homeScope"
        :repositories="repositories"
        :collections="collections"
        :loading="loading"
        @open="(id) => openGame(id, 'home')"
        @toast="showToast"
        @collections-changed="reloadCollections"
        @refresh-games="refreshGames"
      />
      <CollectionWallView
        v-else-if="view === 'collections'"
        :collections="collections"
        :games="games"
        :loading="loading"
        @open-collection="openCollection"
        @create-collection="openCreateCollectionModal"
        @changed="reloadCollections"
        @toast="showToast"
      />
      <GameDetailView
        v-else-if="view === 'detail' && selectedGameId !== null"
        :game-id="selectedGameId"
        :collections="collections"
        @back="closeDetail"
        @jump-tag="onJumpTag"
        @jump-work-type="onJumpWorkType"
        @jump-search="onJumpSearch"
        @changed="reload"
        @toast="showToast"
        @collections-changed="reloadCollections"
      />
      <TransferView
        v-else-if="view === 'transfer'"
        @open="(id) => openGame(id, 'transfer')"
        @toast="showToast"
      />
      <SettingsView
        v-else-if="view === 'settings'"
        @toast="showToast"
        @changed="reload"
      />
      <HistoryView
        v-else-if="view === 'history'"
        :games="games"
        :loading="loading"
        @open="(id) => openGame(id, 'history')"
        @toast="showToast"
      />
      <WordCloudView
        v-else-if="view === 'wordcloud'"
        :games="games"
        @jump-tag="onJumpTag"
      />
      <NotesView
        v-else-if="view === 'notes'"
        @changed="reloadNotesCount"
        @toast="showToast"
      />
      <!-- v0.9.0：智能抽卡推荐页（v-show 保活：进详情再返回时不丢抽卡结果与筛选） -->
      <RecommendView
        v-show="view === 'recommend'"
        :active="view === 'recommend'"
        :games="games"
        :repositories="repositories"
        @open="(id) => openGame(id, 'recommend')"
        @toast="showToast"
      />
    </main>

    <!-- v0.7.0 v2：发现新版本的克制提示条（点击前往发布页，可关闭本次） -->
    <div v-if="updateInfo && !updateBannerClosed" class="update-banner">
      <button
        type="button"
        class="ub-main"
        :title="`前往 GitHub Release 查看 v${updateInfo.latest_version}`"
        @click="openReleasePage"
      >
        <span class="ub-dot" />
        <span class="ub-text">发现新版本 v{{ updateInfo.latest_version }}</span>
      </button>
      <button
        type="button"
        class="ub-close"
        title="关闭本次提示"
        @click="updateBannerClosed = true"
      >
        ×
      </button>
    </div>

    <div v-if="toast" class="toast" :class="{ error: toast.error }">{{ toast.text }}</div>

    <!-- v0.5.0：极简新建收藏弹窗 -->
    <div
      v-if="createCollectionOpen"
      class="simple-modal-mask"
      @click.self="closeCreateCollectionModal"
      @keydown.esc="closeCreateCollectionModal"
    >
      <div class="simple-modal">
        <h3 class="simple-modal-title">新建收藏</h3>
        <input
          ref="createCollectionInputEl"
          v-model="createCollectionName"
          type="text"
          maxlength="32"
          class="simple-modal-input"
          placeholder="收藏夹名称"
          @keydown.enter="submitCreateCollection"
        />
        <div class="simple-modal-footer">
          <button type="button" class="wall-btn" @click="closeCreateCollectionModal">取消</button>
          <button
            type="button"
            class="wall-btn primary"
            :disabled="createCollectionBusy"
            @click="submitCreateCollection"
          >
            确定
          </button>
        </div>
      </div>
    </div>

    <!-- 全局确认对话框（替代 window.confirm） -->
    <ConfirmDialog />
  </div>
</template>

<style scoped>
/* v0.7.0 v2：发现新版本提示条（贴左侧栏、避开右下 toast） */
.update-banner {
  position: fixed;
  left: calc(var(--sidebar-w, 200px) + 20px);
  bottom: 18px;
  z-index: 60;
  display: flex;
  align-items: center;
  padding: 4px 6px 4px 10px;
  border-radius: 999px;
  border: 1px solid rgba(91, 140, 255, 0.45);
  background: rgba(32, 37, 49, 0.96);
  box-shadow: 0 8px 22px rgba(0, 0, 0, 0.45);
  font-size: 12px;
  color: var(--text);
}

.ub-main {
  display: inline-flex;
  align-items: center;
  gap: 7px;
  padding: 2px 6px;
  border: none;
  border-radius: 999px;
  background: transparent;
  color: #b7cdff;
  font-size: 12px;
  cursor: pointer;
}

.ub-main:hover:not(:disabled) {
  background: rgba(91, 140, 255, 0.16);
  border-color: transparent;
  color: #d3e2ff;
}

.ub-dot {
  width: 6px;
  height: 6px;
  border-radius: 50%;
  background: var(--accent);
  box-shadow: 0 0 0 3px rgba(91, 140, 255, 0.18);
}

.ub-close {
  width: 20px;
  height: 20px;
  padding: 0;
  border: none;
  border-radius: 50%;
  background: transparent;
  color: var(--text-faint);
  font-size: 14px;
  line-height: 1;
}

.ub-close:hover:not(:disabled) {
  background: rgba(255, 255, 255, 0.08);
  border-color: transparent;
  color: var(--text);
}
</style>
