<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, ref, watch } from "vue";
import GameCard from "../components/GameCard.vue";
import HomeFilterPanel from "../components/HomeFilterPanel.vue";
import HomeSearchBar from "../components/HomeSearchBar.vue";
import MetadataDialog from "../components/MetadataDialog.vue";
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
import type { CollectionRow, GameRow, HomeScope, RepositoryRow } from "../types";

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
});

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
      :scope="scope"
      @toast="(text, error) => emit('toast', text, error)"
      @collections-changed="emit('collectionsChanged')"
    >
      <HomeSearchBar />
    </HomeFilterPanel>

    <!-- 独立滚动区：空态与卡片墙在这里滚动，上方固定头部不参与滚动 -->
    <div class="home-scroll" ref="scrollEl">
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
  </div>
</template>
