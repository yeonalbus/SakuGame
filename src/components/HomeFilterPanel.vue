<script setup lang="ts">
import { computed, onMounted, onUnmounted, reactive, ref, watch } from "vue";
import catalog from "../../shared/catalog/catalog.json";
import { api, errorText } from "../api";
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
  workTypeOptions,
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
import type { ActiveCatalog, ActiveGroupInfo, CollectionRow, GameRow, HomeScope } from "../types";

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

function syncDraft() {
  draft.workTypes = [...appliedFilter.workTypes];
  draft.years = [...appliedFilter.years];
  draft.ages = [...appliedFilter.ages];
  draft.includeTags = [...appliedFilter.includeTags];
  draft.excludeTags = [...appliedFilter.excludeTags];
  draft.metaStatus = appliedFilter.metaStatus;
  draft.languages = [...appliedFilter.languages];
}

watch(filterPanelOpen, (open) => {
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

function onConfirm() {
  applyFilter(draft);
  filterPanelOpen.value = false;
}

function onReset() {
  draft.workTypes = [];
  draft.years = [];
  draft.ages = [];
  draft.includeTags = [];
  draft.excludeTags = [];
  draft.metaStatus = "all";
  draft.languages = [];
  resetFilter();
  filterPanelOpen.value = false;
}

// ---- 选项 ----

const workTypes = computed(() => workTypeOptions(props.games));
const years = computed(() => yearOptions(props.games));
const ages = computed(() => ageOptions(props.games));

function toggleIn<T>(list: T[], value: T): T[] {
  return list.includes(value) ? list.filter((v) => v !== value) : [...list, value];
}

// ---- v0.6.0 v3：元数据状态（单选可取消）与版本语言（下拉多选） ----

/** 「未配置语言」的展示文案；其余语言原样展示 */
function langLabel(name: string): string {
  return name === UNCONFIGURED_LANGUAGE ? UNCONFIGURED_LANGUAGE_LABEL : name;
}

function toggleMetaStatus(value: MetaStatusFilter) {
  draft.metaStatus = draft.metaStatus === value ? "all" : value;
}

const langs = computed(() => languageOptions(props.games));
const langOpen = ref(false);

function toggleLanguage(name: string) {
  draft.languages = toggleIn(draft.languages, name);
}

// ---------------------------------------------------------------------------
// 标签选择器（词表 = 内置静态词表 ∪ 已启用插件词表；只列库内出现过的标签）
// ---------------------------------------------------------------------------

const activeGroups = ref<ActiveGroupInfo[] | null>(null);
const tagOpen = ref(false);
const tagSearch = ref("");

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

interface TagView {
  id: string;
  name: string;
  aliases: string[];
}
interface TagGroupView {
  key: string;
  label: string;
  badge: string | null;
  r18: boolean;
  tags: TagView[];
}

async function loadCatalog() {
  try {
    const data: ActiveCatalog = await api.getActiveCatalog();
    activeGroups.value = data.groups && data.groups.length > 0 ? data.groups : null;
  } catch {
    activeGroups.value = null;
  }
}

/** 库内出现过的标签 id 集合 */
const libraryTagIds = computed(() => tagInLibrary(props.games));

/** 所有可见词条（用于 id → 名称映射） */
const tagNameById = computed(() => {
  const map = new Map<string, string>();
  for (const g of STATIC_GENRES) map.set(g.id, g.name);
  for (const group of activeGroups.value ?? []) {
    for (const tag of group.tags) map.set(tag.id, tag.name);
  }
  return map;
});

function tagName(id: string): string {
  return tagNameById.value.get(id) ?? id;
}

const tagGroups = computed<TagGroupView[]>(() => {
  const query = tagSearch.value.trim().toLowerCase();
  const lib = libraryTagIds.value;
  const hit = (tag: TagView) =>
    !query ||
    tag.name.toLowerCase().includes(query) ||
    tag.aliases.some((alias) => alias.toLowerCase().includes(query));

  const groups: TagGroupView[] = [];
  const dynamic = activeGroups.value;
  if (dynamic && dynamic.length > 0) {
    for (const group of dynamic) {
      if (group.scope === "extra") continue;
      groups.push({
        key: group.key,
        label: group.label,
        badge: group.badge ?? null,
        r18: group.scope === "r18",
        tags: group.tags
          .map((tag) => ({ id: tag.id, name: tag.name, aliases: tag.aliases ?? [] }))
          .filter((tag) => lib.has(tag.id) && hit(tag)),
      });
    }
  } else {
    // 回退：内置静态词表按 category 分组
    for (const name of [...(STATIC_GROUPS?.core ?? []), ...(STATIC_GROUPS?.r18 ?? [])]) {
      groups.push({
        key: name,
        label: name,
        badge: null,
        r18: STATIC_R18.has(name),
        tags: STATIC_GENRES.filter(
          (genre) =>
            genre.category === name &&
            genre.scope !== "extra" &&
            !genre.is_extra_zone &&
            lib.has(genre.id),
        )
          .map((genre) => ({ id: genre.id, name: genre.name, aliases: genre.aliases ?? [] }))
          .filter(hit),
      });
    }
  }
  return groups.filter((group) => group.tags.length > 0);
});

function isIncluded(id: string): boolean {
  return draft.includeTags.includes(id);
}

function isExcluded(id: string): boolean {
  return draft.excludeTags.includes(id);
}

/** 单标签 `+` / `-` 互斥，再次点击同侧即取消 */
function toggleTag(id: string, op: "inc" | "exc") {
  if (op === "inc") {
    draft.excludeTags = draft.excludeTags.filter((tagId) => tagId !== id);
    draft.includeTags = toggleIn(draft.includeTags, id);
  } else {
    draft.includeTags = draft.includeTags.filter((tagId) => tagId !== id);
    draft.excludeTags = toggleIn(draft.excludeTags, id);
  }
}

function clearTagPicks() {
  draft.includeTags = [];
  draft.excludeTags = [];
}

// ---------------------------------------------------------------------------
// 收起态胶囊摘要条
// ---------------------------------------------------------------------------

interface SummaryPill {
  key: string;
  label: string;
  remove: () => void;
}

function removeApplied(mutate: (next: AppliedFilter) => void) {
  const next: AppliedFilter = {
    workTypes: [...appliedFilter.workTypes],
    years: [...appliedFilter.years],
    ages: [...appliedFilter.ages],
    includeTags: [...appliedFilter.includeTags],
    excludeTags: [...appliedFilter.excludeTags],
    metaStatus: appliedFilter.metaStatus,
    languages: [...appliedFilter.languages],
  };
  mutate(next);
  applyFilter(next);
}

const summaryPills = computed<SummaryPill[]>(() => {
  const pills: SummaryPill[] = [];
  for (const value of appliedFilter.workTypes) {
    pills.push({
      key: `wt:${value}`,
      label: `类型: ${value}`,
      remove: () =>
        removeApplied((next) => {
          next.workTypes = next.workTypes.filter((v) => v !== value);
        }),
    });
  }
  for (const value of appliedFilter.years) {
    pills.push({
      key: `year:${value}`,
      label: `年份: ${value}`,
      remove: () =>
        removeApplied((next) => {
          next.years = next.years.filter((v) => v !== value);
        }),
    });
  }
  for (const value of appliedFilter.ages) {
    pills.push({
      key: `age:${value}`,
      label: `年龄: ${value}`,
      remove: () =>
        removeApplied((next) => {
          next.ages = next.ages.filter((v) => v !== value);
        }),
    });
  }
  for (const id of appliedFilter.includeTags) {
    pills.push({
      key: `inc:${id}`,
      label: `+ ${tagName(id)}`,
      remove: () =>
        removeApplied((next) => {
          next.includeTags = next.includeTags.filter((v) => v !== id);
        }),
    });
  }
  for (const id of appliedFilter.excludeTags) {
    pills.push({
      key: `exc:${id}`,
      label: `- ${tagName(id)}`,
      remove: () =>
        removeApplied((next) => {
          next.excludeTags = next.excludeTags.filter((v) => v !== id);
        }),
    });
  }
  // v0.6.0 v3：元数据状态与版本语言
  if (appliedFilter.metaStatus !== "all") {
    pills.push({
      key: `meta:${appliedFilter.metaStatus}`,
      label: appliedFilter.metaStatus === "unfetched" ? "元数据: 未获取" : "元数据: 已获取",
      remove: () =>
        removeApplied((next) => {
          next.metaStatus = "all";
        }),
    });
  }
  for (const name of appliedFilter.languages) {
    pills.push({
      key: `lang:${name}`,
      label: `语言: ${langLabel(name)}`,
      remove: () =>
        removeApplied((next) => {
          next.languages = next.languages.filter((v) => v !== name);
        }),
    });
  }
  return pills;
});

function resetAll() {
  draft.workTypes = [];
  draft.years = [];
  draft.ages = [];
  draft.includeTags = [];
  draft.excludeTags = [];
  draft.metaStatus = "all";
  draft.languages = [];
  resetFilter();
}

// ---------------------------------------------------------------------------
// v0.5.0：多选模式与批量操作
// ---------------------------------------------------------------------------

const addOpen = ref(false);
const addWrapEl = ref<HTMLElement | null>(null);
const newCollectionName = ref("");
const addError = ref("");
const addBusy = ref(false);
const removeBusy = ref(false);

/** 批量加入浮层的收藏夹候选（按当前侧栏排序顺序） */
const sortedCollections = computed(() => sortCollections(props.collections));

const selectedCount = computed(() => selectedGameIds.value.length);

function toggleSelectionMode() {
  if (selectionMode.value) {
    exitSelectionMode();
  } else {
    enterSelectionMode();
  }
}

/** 全选当前：并集追加（已选保留，重复点击幂等） */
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

/** 浮层内一步「新建收藏夹并加入」 */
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
    // 新建成功但加入失败时也要同步收藏夹列表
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
  if (!addOpen.value) return;
  const wrap = addWrapEl.value;
  if (wrap && e.target instanceof Node && wrap.contains(e.target)) return;
  addOpen.value = false;
}

function onDocKeydown(e: KeyboardEvent) {
  if (e.key === "Escape" && addOpen.value) addOpen.value = false;
}

onMounted(() => {
  void loadCatalog();
  document.addEventListener("mousedown", onDocMouseDown);
  document.addEventListener("keydown", onDocKeydown);
});

onUnmounted(() => {
  document.removeEventListener("mousedown", onDocMouseDown);
  document.removeEventListener("keydown", onDocKeydown);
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

    <!-- 展开面板：作品类型 → 年份筛选 → 年龄标签 → 标签筛选 -->
    <section v-if="filterPanelOpen" class="filter-panel">
      <div class="filter-row">
        <div class="filter-row-label">作品类型</div>
        <div class="filter-chips">
          <button
            v-for="value in workTypes"
            :key="`wt-${value}`"
            type="button"
            class="f-chip"
            :class="{ on: draft.workTypes.includes(value) }"
            @click="draft.workTypes = toggleIn(draft.workTypes, value)"
          >
            {{ value }}
          </button>
          <span v-if="workTypes.length === 0" class="filter-empty-hint">库内暂无作品类型</span>
        </div>
      </div>

      <div class="filter-row">
        <div class="filter-row-label">年份筛选</div>
        <div class="filter-chips">
          <button
            v-for="year in years"
            :key="`year-${year}`"
            type="button"
            class="f-chip"
            :class="{ on: draft.years.includes(year) }"
            @click="draft.years = toggleIn(draft.years, year)"
          >
            {{ year }}
          </button>
          <span v-if="years.length === 0" class="filter-empty-hint">库内暂无发售年份</span>
        </div>
      </div>

      <div class="filter-row">
        <div class="filter-row-label">年龄标签</div>
        <div class="filter-chips">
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
          <span v-if="ages.length === 0" class="filter-empty-hint">库内暂无年龄分级</span>
        </div>
      </div>

      <div class="filter-row">
        <div class="filter-row-label">元数据状态</div>
        <div class="filter-chips">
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
          <span class="filter-empty-hint">单选，再次点击取消</span>
        </div>
      </div>

      <div class="filter-row">
        <div class="filter-row-label">标签筛选</div>
        <div class="tag-picker-wrap">
          <button
            type="button"
            class="tag-trigger"
            :class="{ open: tagOpen }"
            role="combobox"
            :aria-expanded="tagOpen"
            @click="tagOpen = !tagOpen"
          >
            <div class="tag-trigger-pills">
              <span
                v-if="draft.includeTags.length === 0 && draft.excludeTags.length === 0"
                class="tag-placeholder"
                >点击选择标签（+ 包含 / - 排除）</span
              >
              <span v-for="id in draft.includeTags" :key="`inc-${id}`" class="tag-capsule include"
                >+ {{ tagName(id) }}
                <button type="button" class="tag-capsule-x" title="移除" @click.stop="toggleTag(id, 'inc')">
                  ×
                </button>
              </span>
              <span v-for="id in draft.excludeTags" :key="`exc-${id}`" class="tag-capsule exclude"
                >- {{ tagName(id) }}
                <button type="button" class="tag-capsule-x" title="移除" @click.stop="toggleTag(id, 'exc')">
                  ×
                </button>
              </span>
            </div>
            <span class="tag-trigger-caret">▾</span>
          </button>

          <div v-if="tagOpen" class="tag-popover open">
            <div class="tag-pop-head">
              <div class="tag-pop-search-box">
                <input
                  v-model="tagSearch"
                  placeholder="输入关键字过滤当前库内标签…"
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
                <span>+{{ draft.includeTags.length }} / -{{ draft.excludeTags.length }}</span>
                <button
                  type="button"
                  class="tag-pop-clear-btn"
                  :disabled="draft.includeTags.length === 0 && draft.excludeTags.length === 0"
                  @click="clearTagPicks"
                >
                  清空
                </button>
              </div>
            </div>

            <div class="tag-pop-scroll">
              <div v-for="group in tagGroups" :key="group.key" class="earc-tag-group">
                <div class="earc-tag-group-head">
                  <span>{{ group.label }}</span>
                  <span class="gcount">（{{ group.tags.length }}）</span>
                  <span v-if="group.badge" class="gscope">{{ group.badge }}</span>
                  <span v-else-if="group.r18" class="gscope">R18</span>
                </div>
                <div class="earc-tag-grid">
                  <span
                    v-for="tag in group.tags"
                    :key="tag.id"
                    class="tag-tri-item"
                    :class="{
                      'state-inc': isIncluded(tag.id),
                      'state-exc': isExcluded(tag.id),
                    }"
                  >
                    <span class="tag-tri-name">{{ tag.name }}</span>
                    <button
                      type="button"
                      class="tri-op plus"
                      :class="{ active: isIncluded(tag.id) }"
                      title="包含该标签（多个 + 取 AND）"
                      @click="toggleTag(tag.id, 'inc')"
                    >
                      +
                    </button>
                    <button
                      type="button"
                      class="tri-op minus"
                      :class="{ active: isExcluded(tag.id) }"
                      title="排除该标签（多个 - 取 NOT ANY）"
                      @click="toggleTag(tag.id, 'exc')"
                    >
                      −
                    </button>
                  </span>
                </div>
              </div>
              <div v-if="tagGroups.length === 0" class="earc-tag-empty">
                {{ tagSearch ? "没有匹配的标签，请换关键词" : "当前库中没有可用标签" }}
              </div>
            </div>

            <div class="tag-pop-foot">
              <span>仅列出当前库中出现的标签（+ 绿色全匹配 AND · - 红色排除）</span>
              <button type="button" class="primary xs" @click="tagOpen = false">完成</button>
            </div>
          </div>
        </div>
      </div>

      <div class="filter-row">
        <div class="filter-row-label">版本语言</div>
        <div class="lang-filter-wrap">
          <button
            type="button"
            class="lang-filter-trigger"
            :class="{ open: langOpen }"
            role="combobox"
            :aria-expanded="langOpen"
            @click="langOpen = !langOpen"
          >
            <div class="lang-filter-pills">
              <span v-if="draft.languages.length === 0" class="lang-filter-placeholder"
                >点击选择版本语言（可多选）</span
              >
              <span
                v-for="name in draft.languages"
                :key="`lang-${name}`"
                class="lang-filter-capsule"
              >
                {{ langLabel(name) }}
                <button
                  type="button"
                  class="lang-filter-capsule-x"
                  title="移除"
                  @click.stop="toggleLanguage(name)"
                >
                  ×
                </button>
              </span>
            </div>
            <span class="lang-filter-caret">▾</span>
          </button>

          <div v-if="langOpen" class="lang-filter-popover">
            <div class="lang-filter-head">
              <span>已选 {{ draft.languages.length }} 项 · 组内取 OR</span>
              <div class="lang-filter-head-actions">
                <button
                  type="button"
                  class="lang-filter-clear"
                  :disabled="draft.languages.length === 0"
                  @click="draft.languages = []"
                >
                  清空
                </button>
                <button type="button" class="primary xs" @click="langOpen = false">完成</button>
              </div>
            </div>
            <div class="lang-filter-list">
              <button
                v-for="name in langs"
                :key="`lang-opt-${name}`"
                type="button"
                class="lang-filter-item"
                :class="{ on: draft.languages.includes(name) }"
                @click="toggleLanguage(name)"
              >
                <span class="lang-filter-check">{{
                  draft.languages.includes(name) ? "✓" : ""
                }}</span>
                <span class="lang-filter-name">{{ langLabel(name) }}</span>
              </button>
              <div v-if="langs.length === 0" class="lang-filter-empty">库内暂无版本语言</div>
            </div>
            <div class="lang-filter-foot">
              <span>仅列出库内有效版本（status = 'ok'）出现过的语言</span>
            </div>
          </div>
        </div>
      </div>

      <div class="filter-footer">
        <span class="filter-footer-hint"
          >组内多选取 OR · 跨项取 AND · 首级筛选全库生效，切换左侧仓库不丢条件</span
        >
        <div class="filter-footer-actions">
          <button type="button" @click="onReset">重置</button>
          <button type="button" class="primary" @click="onConfirm">确认</button>
        </div>
      </div>
    </section>

    <!-- 收起态的生效条件摘要条 -->
    <div v-else-if="summaryPills.length > 0" class="active-bar">
      <span>已启用筛选：</span>
      <span v-for="pill in summaryPills" :key="pill.key" class="active-pill">
        {{ pill.label }}
        <button type="button" title="移除该条件" @click="pill.remove()">×</button>
      </span>
      <button type="button" class="active-bar-reset" @click="resetAll">重置筛选</button>
    </div>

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
