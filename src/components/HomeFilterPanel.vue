<script setup lang="ts">
import type { UnlistenFn } from "@tauri-apps/api/event";
import { computed, onMounted, onUnmounted, reactive, ref, watch } from "vue";
import catalog from "../../shared/catalog/catalog.json";
import { api, errorText, onScanFailed, onScanFinished, onScanProgress } from "../api";
import DualStateFilterDropdown, { type DualFilterOption } from "./DualStateFilterDropdown.vue";
import HomeSortControl from "./HomeSortControl.vue";
import {
  UNCONFIGURED_LANGUAGE,
  UNCONFIGURED_LANGUAGE_LABEL,
  ageOptions,
  appliedFilter,
  applyFilter,
  countActiveFilters,
  emptyFilter,
  filterPanelOpen,
  languageOptions,
  resetFilter,
  tagInLibrary,
  workTypeOptionGroups,
  yearOptions,
  type AppliedFilter,
  type MetaStatusFilter,
} from "../homeFilterState";
import {
  clearSelection,
  enterSelectionMode,
  exitSelectionMode,
  selectAllVisible,
  selectedGameIds,
  selectionMode,
} from "../homeSelectionState";
import { sortCollections } from "../collectionSortState";
import type {
  ActiveCatalog,
  ActiveGroupInfo,
  CollectionRow,
  GameRow,
  HomeScope,
  RepositoryRow,
} from "../types";

const props = defineProps<{
  /** 全库档案（用于推导可选项与库内标签集合） */
  games: GameRow[];
  /** 次级范围文案（全部 / 缓存 / 仓库名 / 收藏夹名） */
  scopeLabel: string;
  /** 次级范围内的档案总数（计数胶囊分母） */
  scopedTotal: number;
  /** 三层过滤后的命中数（计数胶囊分子） */
  filteredCount: number;
  /** v0.5.0：当前可见档案 id（首级筛选 → 范围 → 搜索 → 排序后），「全选当前」用 */
  visibleIds: number[];
  /** v0.5.0：收藏夹候选（批量加入浮层） */
  collections: CollectionRow[];
  /** v0.5.0：当前次级范围（判断是否收藏夹视图，控制「移出当前收藏夹」） */
  scope: HomeScope;
  /** 全部仓库列表（用于主页「扫描」按钮显示名称） */
  repositories?: RepositoryRow[];
}>();

const emit = defineEmits<{
  toast: [text: string, error?: boolean];
  /** 批量增删关系后请求 App 轻量刷新收藏夹（徽章 / 视图同步） */
  collectionsChanged: [];
}>();

// ---------------------------------------------------------------------------
// 草稿（打开面板时从已生效条件同步；确认后才写回 appliedFilter）
// ---------------------------------------------------------------------------

const draft = reactive<AppliedFilter>(emptyFilter());
const openDropdown = ref<"workTypes" | "years" | "tags" | "langs" | null>(null);
const filterPanelEl = ref<HTMLElement | null>(null);

function syncDraft() {
  draft.includeWorkTypes = [...appliedFilter.includeWorkTypes];
  draft.excludeWorkTypes = [...appliedFilter.excludeWorkTypes];
  draft.includeYears = [...appliedFilter.includeYears];
  draft.excludeYears = [...appliedFilter.excludeYears];
  draft.ages = [...appliedFilter.ages];
  draft.includeTags = [...appliedFilter.includeTags];
  draft.excludeTags = [...appliedFilter.excludeTags];
  draft.metaStatus = appliedFilter.metaStatus;
  draft.includeLanguages = [...appliedFilter.includeLanguages];
  draft.excludeLanguages = [...appliedFilter.excludeLanguages];
}

watch(filterPanelOpen, (open) => {
  openDropdown.value = null;
  if (open) syncDraft();
});

// v0.6.0：面板展开期间外部（详情页直达筛选）改写 appliedFilter 时同步草稿，
// 否则此时点「确认」会用过期草稿把直达条件覆盖回旧值
watch(appliedFilter, syncDraft, { deep: true });

const activeCount = computed(() => countActiveFilters(appliedFilter));

function togglePanel() {
  if (!filterPanelOpen.value) syncDraft();
  filterPanelOpen.value = !filterPanelOpen.value;
}

function toggleDropdown(kind: "workTypes" | "years" | "tags" | "langs") {
  openDropdown.value = openDropdown.value === kind ? null : kind;
}

function onConfirm() {
  applyFilter(draft);
  openDropdown.value = null;
  filterPanelOpen.value = false;
}

function onReset() {
  Object.assign(draft, emptyFilter());
  openDropdown.value = null;
  resetFilter();
  filterPanelOpen.value = false;
}

// ---------------------------------------------------------------------------
// 各维度选项推导（均来自库内真实数据）
// ---------------------------------------------------------------------------

function toggleIn<T>(list: T[], value: T): T[] {
  return list.includes(value) ? list.filter((v) => v !== value) : [...list, value];
}

function langLabel(name: string): string {
  return name === UNCONFIGURED_LANGUAGE ? UNCONFIGURED_LANGUAGE_LABEL : name;
}

function toggleMetaStatus(value: MetaStatusFilter) {
  draft.metaStatus = draft.metaStatus === value ? "all" : value;
}

const ages = computed(() => ageOptions(props.games));

const workTypeDropdownOptions = computed<DualFilterOption[]>(() =>
  workTypeOptionGroups(props.games),
);

const yearDropdownOptions = computed<DualFilterOption[]>(() =>
  yearOptions(props.games).map((y) => ({
    key: String(y),
    label: String(y),
  })),
);

const includeYearKeys = computed({
  get: () => draft.includeYears.map(String),
  set: (keys: string[]) => {
    draft.includeYears = keys.map(Number).filter((n) => !Number.isNaN(n));
  },
});

const excludeYearKeys = computed({
  get: () => draft.excludeYears.map(String),
  set: (keys: string[]) => {
    draft.excludeYears = keys.map(Number).filter((n) => !Number.isNaN(n));
  },
});

const langDropdownOptions = computed<DualFilterOption[]>(() =>
  languageOptions(props.games).map((name) => ({
    key: name,
    label: langLabel(name),
  })),
);

// ---- 标签词表（内置静态词表 ∪ 已启用插件词表；只列库内出现过的标签） ----

const activeGroups = ref<ActiveGroupInfo[] | null>(null);

const STATIC_GROUPS = (catalog as { groups?: { core?: string[]; r18?: string[] } }).groups;
const STATIC_R18 = new Set(STATIC_GROUPS?.r18 ?? []);
const STATIC_GENRES = catalog.genres as {
  id: string;
  name: string;
  category: string;
  scope: string;
  is_extra_zone: boolean;
  aliases: string[];
}[];

async function loadCatalog() {
  try {
    const data: ActiveCatalog = await api.getActiveCatalog();
    activeGroups.value = data.groups && data.groups.length > 0 ? data.groups : null;
  } catch {
    activeGroups.value = null;
  }
}

const libraryTagIds = computed(() => tagInLibrary(props.games));

const tagDropdownOptions = computed<DualFilterOption[]>(() => {
  const lib = libraryTagIds.value;
  const result: DualFilterOption[] = [];
  const dynamic = activeGroups.value;

  if (dynamic && dynamic.length > 0) {
    for (const group of dynamic) {
      if (group.scope === "extra") continue;
      for (const tag of group.tags) {
        if (!lib.has(tag.id)) continue;
        result.push({
          key: tag.id,
          label: tag.name,
          group: group.label,
          badge: group.badge ?? null,
          r18: group.scope === "r18",
          searchTerms: tag.aliases ?? [],
        });
      }
    }
    return result;
  }

  for (const name of [...(STATIC_GROUPS?.core ?? []), ...(STATIC_GROUPS?.r18 ?? [])]) {
    for (const genre of STATIC_GENRES) {
      if (
        genre.category === name &&
        genre.scope !== "extra" &&
        !genre.is_extra_zone &&
        lib.has(genre.id)
      ) {
        result.push({
          key: genre.id,
          label: genre.name,
          group: name,
          r18: STATIC_R18.has(name),
          searchTerms: genre.aliases ?? [],
        });
      }
    }
  }
  return result;
});

// ---------------------------------------------------------------------------
// v0.5.0：多选模式与批量操作
// ---------------------------------------------------------------------------

const addOpen = ref(false);
const addWrapEl = ref<HTMLElement | null>(null);
const newCollectionName = ref("");
const addError = ref("");
const addBusy = ref(false);
const removeBusy = ref(false);

const sortedCollections = computed(() => sortCollections(props.collections));
const selectedCount = computed(() => selectedGameIds.value.length);

function toggleSelectionMode() {
  if (selectionMode.value) {
    exitSelectionMode();
  } else {
    enterSelectionMode();
  }
}

function onSelectAllVisible() {
  selectAllVisible(props.visibleIds);
}

function onClearSelection() {
  clearSelection();
}

async function onAddTo(c: CollectionRow) {
  if (selectedCount.value === 0 || addBusy.value) return;
  addBusy.value = true;
  try {
    const added = await api.addGamesToCollection(c.id, [...selectedGameIds.value]);
    addOpen.value = false;
    emit("collectionsChanged");
    emit(
      "toast",
      added > 0 ? `已加入「${c.name}」${added} 项` : `所选游戏已在「${c.name}」中`,
    );
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    addBusy.value = false;
  }
}

async function onCreateAndAdd() {
  const name = newCollectionName.value.trim();
  if (!name) {
    addError.value = "请输入收藏夹名称";
    return;
  }
  if (selectedCount.value === 0 || addBusy.value) return;
  addBusy.value = true;
  addError.value = "";
  try {
    const created = await api.createCollection(name);
    const added = await api.addGamesToCollection(created.id, [...selectedGameIds.value]);
    newCollectionName.value = "";
    addOpen.value = false;
    emit("collectionsChanged");
    emit("toast", `已新建「${created.name}」并加入 ${added} 项`);
  } catch (e) {
    addError.value = errorText(e);
    emit("collectionsChanged");
  } finally {
    addBusy.value = false;
  }
}

async function onRemoveFromCurrent() {
  if (props.scope.kind !== "collection" || selectedCount.value === 0 || removeBusy.value) return;
  const collectionId = props.scope.collectionId;
  const target = props.collections.find((c) => c.id === collectionId);
  removeBusy.value = true;
  try {
    const removed = await api.removeGamesFromCollection(collectionId, [...selectedGameIds.value]);
    emit("collectionsChanged");
    emit("toast", `已从「${target?.name ?? "当前收藏夹"}」移出 ${removed} 项`);
    clearSelection();
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    removeBusy.value = false;
  }
}

function onDocMouseDown(e: MouseEvent) {
  if (openDropdown.value) {
    const panel = filterPanelEl.value;
    if (!panel || !(e.target instanceof Node) || !panel.contains(e.target)) {
      openDropdown.value = null;
    }
  }
  if (addOpen.value) {
    const wrap = addWrapEl.value;
    if (!wrap || !(e.target instanceof Node) || !wrap.contains(e.target)) {
      addOpen.value = false;
    }
  }
}

function onDocKeydown(e: KeyboardEvent) {
  if (e.key !== "Escape") return;
  if (openDropdown.value) {
    openDropdown.value = null;
  } else if (addOpen.value) {
    addOpen.value = false;
  }
}

// ---- 主页仓库扫描 ----
const scanning = ref(false);
const scanStarting = ref(false);
const scanUnlisteners: UnlistenFn[] = [];

const showScanBtn = computed(
  () => props.scope.kind === "all" || props.scope.kind === "repo",
);

async function syncScanStatus() {
  try {
    const p = await api.scanStatus();
    scanning.value = p?.phase === "scanning" || p?.phase === "paused";
  } catch {
    /* 忽略 */
  }
}

async function onTriggerScan() {
  if (scanning.value || scanStarting.value) return;
  scanStarting.value = true;
  try {
    if (props.scope.kind === "all") {
      const count = await api.startScanAll();
      scanning.value = true;
      emit("toast", `开始串行扫描全部 ${count} 个仓库`);
    } else if (props.scope.kind === "repo") {
      const repoId = props.scope.repoId;
      const repoName =
        props.repositories?.find((r) => r.id === repoId)?.name ?? `仓库 #${repoId}`;
      await api.startScan(repoId);
      scanning.value = true;
      emit("toast", `开始扫描「${repoName}」`);
    }
  } catch (e) {
    emit("toast", errorText(e), true);
    await syncScanStatus();
  } finally {
    scanStarting.value = false;
  }
}

onMounted(async () => {
  void loadCatalog();
  document.addEventListener("mousedown", onDocMouseDown);
  document.addEventListener("keydown", onDocKeydown);
  await syncScanStatus();
  scanUnlisteners.push(
    await onScanProgress(() => {
      scanning.value = true;
    }),
  );
  scanUnlisteners.push(
    await onScanFinished((s) => {
      const repoName =
        props.repositories?.find((r) => r.id === s.repository_id)?.name ??
        `仓库 #${s.repository_id}`;
      emit(
        "toast",
        `扫描完成（${repoName}）：新增 ${s.added}，更新 ${s.updated}，缺失 ${s.missing}`,
      );
      void syncScanStatus();
    }),
  );
  scanUnlisteners.push(
    await onScanFailed((p) => {
      emit("toast", p.message, true);
      void syncScanStatus();
    }),
  );
});

onUnmounted(() => {
  document.removeEventListener("mousedown", onDocMouseDown);
  document.removeEventListener("keydown", onDocKeydown);
  scanUnlisteners.forEach((fn) => fn());
});
</script>

<template>
  <div class="home-toolbar">
    <slot />

    <div class="toolbar-right">
      <span class="result-count"
        >{{ scopeLabel }} · <strong>{{ filteredCount }}</strong> / {{ scopedTotal }}</span
      >
      <HomeSortControl />
      <button
        v-if="showScanBtn"
        type="button"
        class="filter-trigger-btn scan-trigger"
        :class="{ 'has-active': scanning, 'is-scanning': scanning }"
        :disabled="scanning || scanStarting"
        :title="
          scope.kind === 'all'
            ? '按序串行扫描全部仓库'
            : '扫描当前仓库'
        "
        @click="onTriggerScan"
      >
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
          <path d="M21 12a9 9 0 0 0-9-9 9.75 9.75 0 0 0-6.74 2.74L3 8" />
          <path d="M3 3v5h5" />
          <path d="M3 12a9 9 0 0 0 9 9 9.75 9.75 0 0 0 6.74-2.74L21 16" />
          <path d="M16 16h5v5" />
        </svg>
        <span>{{ scanning ? "扫描中" : "扫描" }}</span>
      </button>
      <button
        type="button"
        class="filter-trigger-btn multi-trigger"
        :class="{ 'has-active': selectionMode }"
        title="多选模式：勾选多个档案后批量加入收藏夹"
        @click="toggleSelectionMode"
      >
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
          <rect x="3" y="3" width="7" height="7" rx="1.5" />
          <rect x="14" y="3" width="7" height="7" rx="1.5" />
          <rect x="3" y="14" width="7" height="7" rx="1.5" />
          <path d="m14 17 2.5 2.5L21 15" />
        </svg>
        <span>多选</span>
        <span v-if="selectedCount > 0" class="filter-count-dot">{{ selectedCount }}</span>
      </button>
      <button
        type="button"
        class="filter-trigger-btn"
        :class="{ open: filterPanelOpen, 'has-active': activeCount > 0 }"
        @click="togglePanel"
      >
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
          <path d="M3 5h18l-7 8v5l-4 2v-7z" />
        </svg>
        <span>筛选</span>
        <span v-if="activeCount > 0" class="filter-count-dot">{{ activeCount }}</span>
      </button>
    </div>

    <!-- 展开面板：方案 A 紧凑一行（双态下拉 + 平铺有限集），无摘要条 -->
    <section
      v-if="filterPanelOpen"
      ref="filterPanelEl"
      class="filter-panel"
      @click="openDropdown = null"
    >
      <div class="filter-compact-bar">
        <DualStateFilterDropdown
          label="作品类型"
          :options="workTypeDropdownOptions"
          :include="draft.includeWorkTypes"
          :exclude="draft.excludeWorkTypes"
          :open="openDropdown === 'workTypes'"
          searchable
          search-placeholder="搜索作品类型…"
          empty-text="库内暂无作品类型"
          footer-hint="按游戏 / 非游戏分组 · + 为 OR · - 即排除"
          @toggle-open="toggleDropdown('workTypes')"
          @close="openDropdown = null"
          @update:include="draft.includeWorkTypes = $event"
          @update:exclude="draft.excludeWorkTypes = $event"
        />

        <DualStateFilterDropdown
          label="年份"
          :options="yearDropdownOptions"
          :include="includeYearKeys"
          :exclude="excludeYearKeys"
          :open="openDropdown === 'years'"
          empty-text="库内暂无发售年份"
          footer-hint="仅列库内实际年份 · + 为 OR · - 即排除"
          @toggle-open="toggleDropdown('years')"
          @close="openDropdown = null"
          @update:include="includeYearKeys = $event"
          @update:exclude="excludeYearKeys = $event"
        />

        <DualStateFilterDropdown
          label="标签"
          :options="tagDropdownOptions"
          :include="draft.includeTags"
          :exclude="draft.excludeTags"
          :open="openDropdown === 'tags'"
          searchable
          search-placeholder="输入关键字过滤当前库内标签…"
          empty-text="当前库中没有可用标签"
          footer-hint="仅列库内标签 · + 为 AND · - 即排除"
          @toggle-open="toggleDropdown('tags')"
          @close="openDropdown = null"
          @update:include="draft.includeTags = $event"
          @update:exclude="draft.excludeTags = $event"
        />

        <DualStateFilterDropdown
          label="版本语言"
          :options="langDropdownOptions"
          :include="draft.includeLanguages"
          :exclude="draft.excludeLanguages"
          :open="openDropdown === 'langs'"
          align="right"
          empty-text="库内暂无版本语言"
          footer-hint="仅列有效版本语言 · + 为 OR · - 即排除"
          @toggle-open="toggleDropdown('langs')"
          @close="openDropdown = null"
          @update:include="draft.includeLanguages = $event"
          @update:exclude="draft.excludeLanguages = $event"
        />

        <span class="filter-bar-divider" aria-hidden="true"></span>

        <div class="filter-inline-group">
          <span class="filter-inline-label">年龄</span>
          <button
            v-for="age in ages"
            :key="`age-${age}`"
            type="button"
            class="f-chip"
            :class="{ on: draft.ages.includes(age) }"
            @click="draft.ages = toggleIn(draft.ages, age)"
          >
            {{ age }}
          </button>
          <span v-if="ages.length === 0" class="filter-empty-hint">暂无</span>
        </div>

        <span class="filter-bar-divider" aria-hidden="true"></span>

        <div class="filter-inline-group">
          <span class="filter-inline-label">元数据</span>
          <button
            type="button"
            class="f-chip"
            :class="{ on: draft.metaStatus === 'unfetched' }"
            @click="toggleMetaStatus('unfetched')"
          >
            未获取
          </button>
          <button
            type="button"
            class="f-chip"
            :class="{ on: draft.metaStatus === 'fetched' }"
            @click="toggleMetaStatus('fetched')"
          >
            已获取
          </button>
        </div>
      </div>

      <div class="filter-footer">
        <span class="filter-footer-hint"
          >组内 + 为 OR（标签为 AND）· 命中 - 即排除 · 首级筛选全库生效，切换左侧仓库不丢条件</span
        >
        <div class="filter-footer-actions">
          <button type="button" @click="onReset">重置</button>
          <button type="button" class="primary" @click="onConfirm">确认</button>
        </div>
      </div>
    </section>

    <!-- v0.5.0：多选批量操作条（整行，位于工具栏与滚动区之间） -->
    <div v-if="selectionMode" class="multi-bar">
      <span class="multi-count">已选 <strong>{{ selectedCount }}</strong> 项</span>
      <button type="button" class="multi-link" @click="onSelectAllVisible">
        全选当前 ({{ visibleIds.length }})
      </button>
      <button
        type="button"
        class="multi-link"
        :disabled="selectedCount === 0"
        @click="onClearSelection"
      >
        清空选择
      </button>
      <span class="multi-divider" aria-hidden="true"></span>

      <div ref="addWrapEl" class="multi-add-wrap">
        <button
          type="button"
          class="multi-add-btn"
          :disabled="selectedCount === 0 || addBusy"
          @click="addOpen = !addOpen"
        >
          加入收藏夹 ▾
        </button>
        <div v-if="addOpen" class="multi-add-pop">
          <div v-if="sortedCollections.length === 0" class="multi-add-empty">
            还没有收藏夹，可在下方一步新建并加入
          </div>
          <button
            v-for="c in sortedCollections"
            :key="c.id"
            type="button"
            class="multi-add-item"
            :disabled="addBusy"
            @click="onAddTo(c)"
          >
            <span class="multi-add-name">{{ c.name }}</span>
            <span class="multi-add-badge">{{ c.game_ids.length }}</span>
          </button>
          <div class="multi-add-new">
            <input
              v-model="newCollectionName"
              maxlength="32"
              placeholder="新建收藏夹并加入"
              @keydown.enter.prevent="onCreateAndAdd"
            />
            <button type="button" :disabled="addBusy" @click="onCreateAndAdd">加入</button>
          </div>
          <div v-if="addError" class="multi-add-error">{{ addError }}</div>
        </div>
      </div>

      <button
        v-if="scope.kind === 'collection'"
        type="button"
        class="multi-remove"
        :disabled="selectedCount === 0 || removeBusy"
        @click="onRemoveFromCurrent"
      >
        移出当前收藏夹
      </button>

      <button type="button" class="multi-done" @click="exitSelectionMode()">完成</button>
    </div>
  </div>
</template>
