<script setup lang="ts">
import { computed, onMounted, reactive, ref, watch } from "vue";
import catalog from "../../shared/catalog/catalog.json";
import { api } from "../api";
import HomeSortControl from "./HomeSortControl.vue";
import {
  ageOptions,
  appliedFilter,
  applyFilter,
  countActiveFilters,
  emptyFilter,
  filterPanelOpen,
  resetFilter,
  tagInLibrary,
  workTypeOptions,
  yearOptions,
  type AppliedFilter,
} from "../homeFilterState";
import type { ActiveCatalog, ActiveGroupInfo, GameRow } from "../types";

const props = defineProps<{
  /** 全库档案（用于推导可选项与库内标签集合） */
  games: GameRow[];
  /** 次级范围文案（全部 / 缓存 / 仓库名） */
  scopeLabel: string;
  /** 次级范围内的档案总数（计数胶囊分母） */
  scopedTotal: number;
  /** 三层过滤后的命中数（计数胶囊分子） */
  filteredCount: number;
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
}

watch(filterPanelOpen, (open) => {
  if (open) syncDraft();
});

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
  return pills;
});

function resetAll() {
  draft.workTypes = [];
  draft.years = [];
  draft.ages = [];
  draft.includeTags = [];
  draft.excludeTags = [];
  resetFilter();
}

onMounted(() => {
  void loadCatalog();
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
  </div>
</template>
