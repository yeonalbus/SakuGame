<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref } from "vue";
import type { UnlistenFn } from "@tauri-apps/api/event";
import Sidebar from "./components/Sidebar.vue";
import TitleBar from "./components/TitleBar.vue";
import ConfirmDialog from "./components/ConfirmDialog.vue";
import HomeView from "./views/HomeView.vue";
import GameDetailView from "./views/GameDetailView.vue";
import TransferView from "./views/TransferView.vue";
import SettingsView from "./views/SettingsView.vue";
import { api, errorText, onScanFinished, onTransferState } from "./api";
import type { GameRow, HomeScope, RepositoryRow, ViewKey } from "./types";

const view = ref<ViewKey>("home");
const selectedGameId = ref<number | null>(null);
const toast = ref<{ text: string; error: boolean } | null>(null);
let toastTimer: number | undefined;

// ---------------------------------------------------------------------------
// v0.5.0：全应用唯一数据源（仓库 + 全库档案），Sidebar / HomeView 一律走 props
// ---------------------------------------------------------------------------

const repositories = ref<RepositoryRow[]>([]);
const games = ref<GameRow[]>([]);
const loading = ref(true);
const homeScope = ref<HomeScope>({ kind: "all" });
const unlisteners: UnlistenFn[] = [];

/** 侧栏徽章计数：全部 / 缓存（有任一版本已缓存）/ 各仓库 */
const counts = computed(() => {
  const byRepo: Record<number, number> = {};
  let cache = 0;
  for (const g of games.value) {
    byRepo[g.repository_id] = (byRepo[g.repository_id] ?? 0) + 1;
    if (g.has_cached_version) cache += 1;
  }
  return { all: games.value.length, cache, byRepo };
});

/** 侧栏高亮标识：主页范围内用 scope，其他视图用 ViewKey */
const sidebarActive = computed(() => {
  if (view.value !== "home") return view.value;
  const scope = homeScope.value;
  return scope.kind === "repo" ? `repo:${scope.repoId}` : scope.kind;
});

async function reload() {
  try {
    const [repos, list] = await Promise.all([api.listRepositories(), api.listGames(null)]);
    repositories.value = repos;
    games.value = list;
    // 当前激活的仓库已被删除 → 自动回退到「全部」
    const scope = homeScope.value;
    if (scope.kind === "repo" && !repos.some((r) => r.id === scope.repoId)) {
      homeScope.value = { kind: "all" };
    }
  } catch (e) {
    showToast(errorText(e), true);
  } finally {
    loading.value = false;
  }
}

function showToast(text: string, error = false) {
  toast.value = { text, error };
  window.clearTimeout(toastTimer);
  toastTimer = window.setTimeout(() => {
    toast.value = null;
  }, 3600);
}

function navigate(next: ViewKey) {
  view.value = next;
  if (next !== "detail") selectedGameId.value = null;
}

/** 侧栏点击「全部 / 缓存 / 仓库N」：切换次级范围并回到主页 */
function selectScope(scope: HomeScope) {
  homeScope.value = scope;
  view.value = "home";
  selectedGameId.value = null;
}

function openGame(id: number) {
  selectedGameId.value = id;
  view.value = "detail";
}

onMounted(async () => {
  await reload();
  unlisteners.push(
    await onScanFinished(() => {
      void reload();
    }),
  );
  unlisteners.push(
    await onTransferState((t) => {
      // 搬运完成 / 回写收尾（或 clean 后写回失败）会改变缓存状态，刷新「缓存」范围与计数
      if (!t || t.status === "done" || (t.direction === "writeback" && t.status === "error")) {
        void reload();
      }
    }),
  );
});

onUnmounted(() => {
  for (const off of unlisteners) off();
});
</script>

<template>
  <div class="app">
    <Sidebar
      :active="sidebarActive"
      :repositories="repositories"
      :counts="counts"
      @navigate="navigate"
      @select-scope="selectScope"
    />

    <!-- 自定义无边框标题栏 -->
    <TitleBar />

    <main class="main" :class="{ 'is-home': view === 'home' }">
      <HomeView
        v-if="view === 'home'"
        :games="games"
        :scope="homeScope"
        :repositories="repositories"
        :loading="loading"
        @open="openGame"
        @toast="showToast"
      />
      <GameDetailView
        v-else-if="view === 'detail' && selectedGameId !== null"
        :game-id="selectedGameId"
        @back="navigate('home')"
        @changed="reload"
        @toast="showToast"
      />
      <TransferView v-else-if="view === 'transfer'" @open="openGame" @toast="showToast" />
      <SettingsView
        v-else-if="view === 'settings'"
        @toast="showToast"
        @changed="reload"
      />
      <section v-else-if="view === 'recommend' || view === 'ingest'" class="placeholder-view">
        <div class="view-header">
          <h1 class="view-title">{{ view === "recommend" ? "推荐" : "入库" }}</h1>
          <span class="view-sub">v0.5.0 v1 占位页面</span>
        </div>
        <div class="placeholder-page">
          <div class="big">待开发</div>
          <div class="desc">
            「{{ view === "recommend" ? "推荐" : "入库" }}」功能将在后续版本实现
          </div>
        </div>
      </section>
    </main>

    <div v-if="toast" class="toast" :class="{ error: toast.error }">{{ toast.text }}</div>

    <!-- 全局确认对话框（替代 window.confirm） -->
    <ConfirmDialog />
  </div>
</template>
