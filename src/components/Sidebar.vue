<script setup lang="ts">
import { computed, ref, watch } from "vue";
import {
  collectionSortLabel,
  collectionSortMode,
  cycleCollectionSortMode,
  sortCollections,
} from "../collectionSortState";
import type { CollectionRow, HomeScope, RepositoryRow } from "../types";

const props = defineProps<{
  /** 当前高亮项：`all` | `cache` | `repo:<id>` | `collection:<id>` | `transfer` | `settings` | `recommend` | `ingest` */
  active: string;
  repositories: RepositoryRow[];
  /** v0.5.0：收藏夹列表（排序由 collectionSortState 统一管理，与批量加入浮层共用） */
  collections?: CollectionRow[];
  /** 侧栏徽章计数（由 App.vue 统一计算） */
  counts: { all: number; cache: number; byRepo: Record<number, number> };
}>();

const emit = defineEmits<{
  navigate: [key: "transfer" | "settings" | "recommend" | "ingest"];
  selectScope: [scope: HomeScope];
  /** 打开收藏架管理弹窗（标题行「管理」按钮） */
  openCollectionManager: [];
  /** 无收藏夹时点「+ 新建收藏夹」：也走同一个管理弹窗（弹窗顶部新建行聚焦） */
  createCollection: [];
}>();

/** 仓库折叠：前 2 个常显，第 3 个起折叠进「... 展开其余 N 个」 */
const extraExpanded = ref(false);

const visibleRepos = computed(() => props.repositories.slice(0, 2));
const extraRepos = computed(() => props.repositories.slice(2));

// 仓库数降到 2 个以内时复位折叠态，避免残留「已展开」状态
watch(
  () => props.repositories.length,
  (n) => {
    if (n <= 2) extraExpanded.value = false;
  },
);

function scopeBadgeOf(repoId: number): number {
  return props.counts.byRepo[repoId] ?? 0;
}

// ---------------------------------------------------------------------------
// v0.5.0：收藏架（前 5 个常显，第 6 个起折叠）
// ---------------------------------------------------------------------------

const COLLECTION_VISIBLE_LIMIT = 5;
const collectionExtraExpanded = ref(false);

/** 当前排序模式下的收藏夹顺序（标题 / 创建时间 / 手动） */
const sortedCollections = computed(() => sortCollections(props.collections ?? []));
const visibleCollections = computed(() => sortedCollections.value.slice(0, COLLECTION_VISIBLE_LIMIT));
const extraCollections = computed(() => sortedCollections.value.slice(COLLECTION_VISIBLE_LIMIT));

watch(
  () => props.collections?.length ?? 0,
  (n) => {
    if (n <= COLLECTION_VISIBLE_LIMIT) collectionExtraExpanded.value = false;
  },
);

function onCycleCollectionSort() {
  cycleCollectionSortMode();
}
</script>

<template>
  <aside class="sidebar">
    <div class="brand" data-tauri-drag-region>SakuGame</div>

    <div class="sidebar-scroll">
      <div class="nav-section first">仓库</div>

      <div class="nav-heading">
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
          <path d="M3 10.5 12 3l9 7.5V20a1 1 0 0 1-1 1h-5v-6H9v6H4a1 1 0 0 1-1-1z" />
        </svg>
        <span>主页</span>
      </div>

      <div class="nav-tree">
        <button
          type="button"
          class="nav-item"
          :class="{ active: active === 'all' }"
          @click="emit('selectScope', { kind: 'all' })"
        >
          <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <rect x="3" y="3" width="7" height="7" rx="1.5" />
            <rect x="14" y="3" width="7" height="7" rx="1.5" />
            <rect x="3" y="14" width="7" height="7" rx="1.5" />
            <rect x="14" y="14" width="7" height="7" rx="1.5" />
          </svg>
          <span class="nav-label">全部</span>
          <span class="nav-badge">{{ counts.all }}</span>
        </button>

        <button
          type="button"
          class="nav-item"
          :class="{ active: active === 'cache' }"
          @click="emit('selectScope', { kind: 'cache' })"
        >
          <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <path d="M13 2 3 14h9l-1 8 10-12h-9z" />
          </svg>
          <span class="nav-label">缓存</span>
          <span class="nav-badge">{{ counts.cache }}</span>
        </button>

        <button
          v-for="r in visibleRepos"
          :key="r.id"
          type="button"
          class="nav-item"
          :class="{ active: active === `repo:${r.id}` }"
          :title="r.name"
          @click="emit('selectScope', { kind: 'repo', repoId: r.id })"
        >
          <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z" />
          </svg>
          <span class="nav-label">{{ r.name }}</span>
          <span class="nav-badge">{{ scopeBadgeOf(r.id) }}</span>
        </button>

        <div v-if="extraRepos.length > 0" class="repo-extra" :class="{ collapsed: !extraExpanded }">
          <button
            v-for="r in extraRepos"
            :key="r.id"
            type="button"
            class="nav-item"
            :class="{ active: active === `repo:${r.id}` }"
            :title="r.name"
            @click="emit('selectScope', { kind: 'repo', repoId: r.id })"
          >
            <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
              <path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z" />
            </svg>
            <span class="nav-label">{{ r.name }}</span>
            <span class="nav-badge">{{ scopeBadgeOf(r.id) }}</span>
          </button>
        </div>

        <button
          v-if="extraRepos.length > 0"
          type="button"
          class="nav-toggle"
          :class="{ expanded: extraExpanded }"
          @click="extraExpanded = !extraExpanded"
        >
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <path d="m6 9 6 6 6-6" />
          </svg>
          <span>{{ extraExpanded ? "收起仓库" : `... 展开其余 ${extraRepos.length} 个` }}</span>
        </button>
      </div>

      <!-- v0.5.0：收藏架（标题行右侧排序切换 + 管理；无收藏夹时显示轻量引导，不设常驻新建行） -->
      <div class="nav-section has-actions">
        <span>收藏架</span>
        <span class="nav-section-rule"></span>
        <div class="nav-section-actions">
          <button
            type="button"
            class="nav-icon-btn"
            :title="`排序：${collectionSortLabel(collectionSortMode)}（点击切换）`"
            @click="onCycleCollectionSort"
          >
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
              <path d="M7 4v16m0 0-3-3m3 3 3-3" />
              <path d="M17 20V4m0 0-3 3m3-3 3 3" />
            </svg>
          </button>
          <button
            type="button"
            class="nav-icon-btn"
            title="管理收藏夹"
            @click="emit('openCollectionManager')"
          >
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
              <path d="M4 20h4l10-10-4-4L4 16z" />
              <path d="m14 6 4 4" />
            </svg>
          </button>
        </div>
      </div>

      <div class="nav-tree">
        <template v-if="sortedCollections.length > 0">
          <button
            v-for="c in visibleCollections"
            :key="c.id"
            type="button"
            class="nav-item"
            :class="{ active: active === `collection:${c.id}` }"
            :title="c.name"
            @click="emit('selectScope', { kind: 'collection', collectionId: c.id })"
          >
            <svg
              class="nav-icon"
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              stroke-width="2"
            >
              <path d="M6 3h12a1 1 0 0 1 1 1v17l-7-4-7 4V4a1 1 0 0 1 1-1z" />
            </svg>
            <span class="nav-label">{{ c.name }}</span>
            <span class="nav-badge">{{ c.game_ids.length }}</span>
          </button>

          <div
            v-if="extraCollections.length > 0"
            class="repo-extra"
            :class="{ collapsed: !collectionExtraExpanded }"
          >
            <button
              v-for="c in extraCollections"
              :key="c.id"
              type="button"
              class="nav-item"
              :class="{ active: active === `collection:${c.id}` }"
              :title="c.name"
              @click="emit('selectScope', { kind: 'collection', collectionId: c.id })"
            >
              <svg
                class="nav-icon"
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                stroke-width="2"
              >
                <path d="M6 3h12a1 1 0 0 1 1 1v17l-7-4-7 4V4a1 1 0 0 1 1-1z" />
              </svg>
              <span class="nav-label">{{ c.name }}</span>
              <span class="nav-badge">{{ c.game_ids.length }}</span>
            </button>
          </div>

          <button
            v-if="extraCollections.length > 0"
            type="button"
            class="nav-toggle"
            :class="{ expanded: collectionExtraExpanded }"
            @click="collectionExtraExpanded = !collectionExtraExpanded"
          >
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
              <path d="m6 9 6 6 6-6" />
            </svg>
            <span>{{ collectionExtraExpanded ? "收起收藏夹" : `... 展开其余 ${extraCollections.length} 个` }}</span>
          </button>
        </template>

        <button
          v-else
          type="button"
          class="nav-item nav-item-dashed"
          title="新建收藏夹"
          @click="emit('createCollection')"
        >
          <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <path d="M12 5v14M5 12h14" />
          </svg>
          <span class="nav-label">新建收藏夹</span>
        </button>
      </div>

      <div class="nav-section">工具</div>

      <button
        type="button"
        class="nav-item"
        :class="{ active: active === 'recommend' }"
        @click="emit('navigate', 'recommend')"
      >
        <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
          <path d="M12 3l2.2 4.8L19 10l-4.8 2.2L12 17l-2.2-4.8L5 10l4.8-2.2z" />
        </svg>
        <span class="nav-label">推荐</span>
        <span class="wip-pill">v2+</span>
      </button>

      <button
        type="button"
        class="nav-item"
        :class="{ active: active === 'ingest' }"
        @click="emit('navigate', 'ingest')"
      >
        <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
          <path d="M12 3v12m0 0-4-4m4 4 4-4" />
          <path d="M4 17v2a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-2" />
        </svg>
        <span class="nav-label">入库</span>
        <span class="wip-pill">v2+</span>
      </button>
    </div>

    <div class="sidebar-bottom">
      <div class="nav-section">系统</div>

      <button
        type="button"
        class="nav-item"
        :class="{ active: active === 'transfer' }"
        @click="emit('navigate', 'transfer')"
      >
        <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
          <path d="M7 16V4m0 0-4 4m4-4 4 4" />
          <path d="M17 8v12m0 0 4-4m-4 4-4-4" />
        </svg>
        <span class="nav-label">搬运</span>
      </button>

      <button
        type="button"
        class="nav-item"
        :class="{ active: active === 'settings' }"
        @click="emit('navigate', 'settings')"
      >
        <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
          <circle cx="12" cy="12" r="3" />
          <path
            d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09a1.65 1.65 0 0 0-1-1.51 1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09a1.65 1.65 0 0 0 1.51-1 1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33h.01a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82v.01a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"
          />
        </svg>
        <span class="nav-label">设置</span>
      </button>
    </div>
  </aside>
</template>
