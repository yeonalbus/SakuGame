<script setup lang="ts">
import { computed, onUnmounted, ref, watch } from "vue";
import { pinnedCollectionsOf } from "../collectionPin";
import type { CollectionRow, HomeScope, RepositoryRow } from "../types";

export interface SidebarTransferStatus {
  tone: "idle" | "running" | "paused" | "danger";
  count: number;
  title: string;
}

const props = defineProps<{
  /** 当前高亮项：`all` | `local` | `cache` | `repo:<id>` | `collection:<id>` | `collections` | `transfer` | `settings` | `recommend` | `history` | `wordcloud` | `notes` */
  active: string;
  repositories: RepositoryRow[];
  /** v0.5.0：收藏夹列表（侧栏仅展示已置顶，最多 5 个） */
  collections?: CollectionRow[];
  /** 侧栏徽章计数（由 App.vue 统一计算） */
  counts: { all: number; local: number; cache: number; byRepo: Record<number, number> };
  /** v1.0.0：全局便签总数 */
  notesCount?: number;
  /** 顶部搬运状态胶囊 */
  transferStatus?: SidebarTransferStatus;
}>();

const emit = defineEmits<{
  navigate: [
    key: "collections" | "transfer" | "settings" | "recommend" | "history" | "wordcloud" | "notes",
  ];
  selectScope: [scope: HomeScope];
  createCollection: [];
  resizeSidebar: [width: number];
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

const totalCollectionsCount = computed(() => props.collections?.length ?? 0);
const pinnedCollections = computed(() => pinnedCollectionsOf(props.collections ?? []));

// ---- 侧栏右边缘拖拽调宽 ----
const resizing = ref(false);

function onWindowMouseMove(e: MouseEvent) {
  if (!resizing.value) return;
  emit("resizeSidebar", e.clientX);
}

function stopResize() {
  if (!resizing.value) return;
  resizing.value = false;
  window.removeEventListener("mousemove", onWindowMouseMove);
  window.removeEventListener("mouseup", stopResize);
}

function startResize(e: MouseEvent) {
  e.preventDefault();
  resizing.value = true;
  window.addEventListener("mousemove", onWindowMouseMove);
  window.addEventListener("mouseup", stopResize);
}

function resetWidth() {
  emit("resizeSidebar", 240);
}

onUnmounted(() => {
  stopResize();
});
</script>

<template>
  <aside class="sidebar">
    <div
      class="sidebar-resizer"
      :class="{ dragging: resizing }"
      title="拖拽调整侧栏宽度（双击恢复默认）"
      @mousedown="startResize"
      @dblclick="resetWidth"
    />

    <div class="brand" data-tauri-drag-region>
      <span class="brand-title" data-tauri-drag-region>SakuGame</span>
      <div class="brand-actions">
        <button
          type="button"
          class="brand-icon-btn"
          :class="{ active: active === 'settings' }"
          title="设置"
          aria-label="设置"
          @click="emit('navigate', 'settings')"
        >
          <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <circle cx="12" cy="12" r="3" />
            <path
              d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09a1.65 1.65 0 0 0-1-1.51 1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09a1.65 1.65 0 0 0 1.51-1 1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33h.01a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82v.01a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"
            />
          </svg>
        </button>

        <button
          type="button"
          class="brand-transfer-pill"
          :class="[transferStatus?.tone ?? 'idle', { active: active === 'transfer' }]"
          :title="transferStatus?.title ?? '搬运'"
          aria-label="搬运"
          @click="emit('navigate', 'transfer')"
        >
          <span class="brand-transfer-dot" />
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <path d="M7 16V4m0 0-4 4m4-4 4 4" />
            <path d="M17 8v12m0 0 4-4m-4 4-4-4" />
          </svg>
          <span v-if="(transferStatus?.count ?? 0) > 0" class="brand-transfer-count">
            {{ transferStatus?.count }}
          </span>
        </button>
      </div>
    </div>

    <div class="sidebar-scroll">
      <div class="nav-section first">仓库</div>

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

      <!-- v0.7.0：本机（SSD 原地直玩）——零计数时整体隐藏，不占视觉重心 -->
      <button
        v-if="counts.local > 0"
        type="button"
        class="nav-item"
        :class="{ active: active === 'local' }"
        title="本机 SSD 档案（原地直玩，不占用缓存池）"
        @click="emit('selectScope', { kind: 'local' })"
      >
        <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
          <rect x="3" y="4" width="18" height="12" rx="2" />
          <path d="M8 20h8m-4-4v4" />
        </svg>
        <span class="nav-label">本机</span>
        <span class="nav-badge">{{ counts.local }}</span>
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

      <!-- 收藏：扁平化左对齐 -->
      <div class="nav-section">收藏</div>

      <button
        type="button"
        class="nav-item"
        :class="{ active: active === 'collections' }"
        @click="emit('navigate', 'collections')"
      >
        <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
          <path d="M4 19.5v-15A2.5 2.5 0 0 1 6.5 2H20v20H6.5a2.5 2.5 0 0 1 0-5H20" />
        </svg>
        <span class="nav-label">全部收藏</span>
        <span class="nav-badge">{{ totalCollectionsCount }}</span>
      </button>

      <button
        type="button"
        class="nav-create-btn"
        @click="emit('createCollection')"
      >
        + 新建收藏
      </button>

      <template v-if="pinnedCollections.length > 0">
        <button
          v-for="c in pinnedCollections"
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
      </template>

      <div v-else class="pin-empty-hint">暂无置顶收藏</div>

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
      </button>

      <button
        type="button"
        class="nav-item"
        :class="{ active: active === 'history' }"
        @click="emit('navigate', 'history')"
      >
        <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
          <circle cx="12" cy="12" r="9" />
          <path d="M12 7v5l3 2" />
        </svg>
        <span class="nav-label">历史</span>
      </button>

      <button
        type="button"
        class="nav-item"
        :class="{ active: active === 'wordcloud' }"
        @click="emit('navigate', 'wordcloud')"
      >
        <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
          <path d="M7 18a4.5 4.5 0 0 1-.4-8.98A5.5 5.5 0 0 1 17.3 7.5 4 4 0 0 1 18 15.5H7z" />
        </svg>
        <span class="nav-label">词云</span>
      </button>

      <button
        type="button"
        class="nav-item"
        :class="{ active: active === 'notes' }"
        @click="emit('navigate', 'notes')"
      >
        <svg class="nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
          <path d="M15 3H6a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z" />
          <path d="M14 3v5h5" />
          <path d="M8 13h8M8 17h5" />
        </svg>
        <span class="nav-label">便签</span>
        <span v-if="(notesCount ?? 0) > 0" class="nav-badge">{{ notesCount }}</span>
      </button>
    </div>
  </aside>
</template>
