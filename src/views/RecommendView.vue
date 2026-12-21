<script setup lang="ts">
import { computed, onMounted, onUnmounted, reactive, ref, watch } from "vue";
import { convertFileSrc } from "@tauri-apps/api/core";
import type { UnlistenFn } from "@tauri-apps/api/event";
import catalog from "../../shared/catalog/catalog.json";
import { api, errorText, formatBytes, onTransferState } from "../api";
import DualStateFilterDropdown, {
  type DualFilterOption,
} from "../components/DualStateFilterDropdown.vue";
import EvictionRecommendDialog from "../components/EvictionRecommendDialog.vue";
import {
  UNCONFIGURED_LANGUAGE,
  UNCONFIGURED_LANGUAGE_LABEL,
  ageOptions,
  languageOptions,
  tagInLibrary,
  workTypeOptionGroups,
  yearOptions,
} from "../homeFilterState";
import type {
  ActiveCatalog,
  ActiveGroupInfo,
  DrawRecommendRequest,
  GameRow,
  RecommendCardItem,
  RecommendFilter,
  RecommendMode,
  RepositoryRow,
} from "../types";

const props = defineProps<{
  /** 当前是否停留在推荐页（App 用 v-show 保活，返回时保留抽卡结果与筛选） */
  active: boolean;
  /** 全库档案（用于推导筛选选项；与主页共用同一份数据源） */
  games: GameRow[];
  repositories: RepositoryRow[];
}>();

const emit = defineEmits<{
  open: [gameId: number];
  toast: [text: string, error?: boolean];
}>();

type DropdownKind = "workTypes" | "years" | "tags" | "langs" | "repos";

const COVER_GRADS = [
  "linear-gradient(135deg,#264673,#152033)",
  "linear-gradient(135deg,#4f3a65,#201a2b)",
  "linear-gradient(135deg,#662d37,#24161a)",
  "linear-gradient(135deg,#255754,#152728)",
  "linear-gradient(135deg,#4f4528,#221e14)",
  "linear-gradient(135deg,#355c3c,#19281c)",
];

function emptyFilter(): RecommendFilter {
  return {
    include_work_types: [],
    exclude_work_types: [],
    include_years: [],
    exclude_years: [],
    ages: [],
    include_tags: [],
    exclude_tags: [],
    include_languages: [],
    exclude_languages: [],
    include_repos: [],
    exclude_repos: [],
  };
}

function cloneFilter(f: RecommendFilter): RecommendFilter {
  return {
    include_work_types: [...f.include_work_types],
    exclude_work_types: [...f.exclude_work_types],
    include_years: [...f.include_years],
    exclude_years: [...f.exclude_years],
    ages: [...f.ages],
    include_tags: [...f.include_tags],
    exclude_tags: [...f.exclude_tags],
    include_languages: [...f.include_languages],
    exclude_languages: [...f.exclude_languages],
    include_repos: [...f.include_repos],
    exclude_repos: [...f.exclude_repos],
  };
}

function filterSignature(f: RecommendFilter): string {
  const norm = (arr: string[]) => [...arr].sort().join(",");
  return [
    norm(f.include_work_types),
    norm(f.exclude_work_types),
    norm(f.include_years),
    norm(f.exclude_years),
    norm(f.ages),
    norm(f.include_tags),
    norm(f.exclude_tags),
    norm(f.include_languages),
    norm(f.exclude_languages),
    norm(f.include_repos),
    norm(f.exclude_repos),
  ].join("|");
}

function countFilter(f: RecommendFilter): number {
  return (
    f.include_work_types.length +
    f.exclude_work_types.length +
    f.include_years.length +
    f.exclude_years.length +
    f.ages.length +
    f.include_tags.length +
    f.exclude_tags.length +
    f.include_languages.length +
    f.exclude_languages.length +
    f.include_repos.length +
    f.exclude_repos.length
  );
}

const mode = ref<RecommendMode>("instant");
const drawCount = ref(3);
const draftFilter = reactive<RecommendFilter>(emptyFilter());
const appliedFilter = ref<RecommendFilter>(emptyFilter());
const items = ref<RecommendCardItem[]>([]);
const poolTotal = ref(0);
const libraryTotal = ref(0);
const cooldownCount = ref(0);
const loaded = ref(false);
const busy = ref(false);
const openDropdown = ref<DropdownKind | null>(null);
const panelEl = ref<HTMLElement | null>(null);

// 缓存不足智能淘汰弹窗（搬运并游玩时衔接）
const evictOpen = ref(false);
const evictVersionId = ref<number | null>(null);
const evictGameName = ref("");

const dirty = computed(
  () => filterSignature(draftFilter) !== filterSignature(appliedFilter.value),
);
const activeFilterCount = computed(() => countFilter(draftFilter));
const modeDesc = computed(() =>
  mode.value === "instant"
    ? "即时模式：优先推荐「本机 SSD / 已缓存」免等待游戏与近期偏爱类型，对未缓存 HDD 搬运施加负权重"
    : "沉浸模式：弱化搬运体积负权重，重点挖掘「高口碑先验 + 吃灰未玩」的深度大作",
);

// ---------------------------------------------------------------------------
// 筛选选项推导（与主页一致：仅列库内实际出现过的值）
// ---------------------------------------------------------------------------

const ages = computed(() => ageOptions(props.games));

const workTypeDropdownOptions = computed<DualFilterOption[]>(() =>
  workTypeOptionGroups(props.games),
);

const yearDropdownOptions = computed<DualFilterOption[]>(() =>
  yearOptions(props.games).map((y) => ({ key: String(y), label: String(y) })),
);

const langDropdownOptions = computed<DualFilterOption[]>(() =>
  languageOptions(props.games).map((name) => ({
    key: name,
    label: name === UNCONFIGURED_LANGUAGE ? UNCONFIGURED_LANGUAGE_LABEL : name,
  })),
);

const repoDropdownOptions = computed<DualFilterOption[]>(() => {
  const out: DualFilterOption[] = [
    { key: "local", label: "本机 (SSD)" },
    { key: "cache", label: "缓存池" },
  ];
  for (const r of props.repositories) {
    out.push({ key: `repo:${r.id}`, label: r.name });
  }
  return out;
});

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

const tagNameMap = computed(() => {
  const map = new Map<string, string>();
  const dynamic = activeGroups.value;
  if (dynamic && dynamic.length > 0) {
    for (const group of dynamic) {
      for (const tag of group.tags) map.set(tag.id, tag.name);
    }
    return map;
  }
  for (const genre of STATIC_GENRES) map.set(genre.id, genre.name);
  return map;
});

function tagName(id: string): string {
  return tagNameMap.value.get(id) ?? id;
}

// ---------------------------------------------------------------------------
// 抽卡 / 计数
// ---------------------------------------------------------------------------

async function runDraw(commit: boolean, avoidCurrent: boolean) {
  if (busy.value) return;
  busy.value = true;
  try {
    if (commit) appliedFilter.value = cloneFilter(draftFilter);
    const req: DrawRecommendRequest = {
      mode: mode.value,
      count: drawCount.value,
      filter: cloneFilter(appliedFilter.value),
      exclude_game_ids: avoidCurrent ? items.value.map((i) => i.game_id) : [],
    };
    const res = await api.drawRecommendations(req);
    items.value = res.items;
    poolTotal.value = res.pool_total;
    libraryTotal.value = res.library_total;
    cooldownCount.value = res.cooldown_count;
    loaded.value = true;
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    busy.value = false;
  }
}

async function refreshCount() {
  try {
    const res = await api.countRecommendPool(cloneFilter(appliedFilter.value));
    poolTotal.value = res.pool_total;
    libraryTotal.value = res.library_total;
    cooldownCount.value = res.cooldown_count;
  } catch {
    /* 计数失败不打扰 */
  }
}

function onDrawClick() {
  if (dirty.value) void runDraw(true, false);
  else void runDraw(false, true);
}

function setMode(m: RecommendMode) {
  if (mode.value === m) return;
  mode.value = m;
  void runDraw(true, false);
}

function setDrawCount(n: number) {
  if (drawCount.value === n) return;
  drawCount.value = n;
  void runDraw(true, false);
}

function toggleAge(age: string) {
  draftFilter.ages = draftFilter.ages.includes(age)
    ? draftFilter.ages.filter((a) => a !== age)
    : [...draftFilter.ages, age];
}

function toggleDropdown(kind: DropdownKind) {
  openDropdown.value = openDropdown.value === kind ? null : kind;
}

function onResetFilter() {
  Object.assign(draftFilter, emptyFilter());
  appliedFilter.value = emptyFilter();
  openDropdown.value = null;
  void runDraw(false, false);
}

async function clearCooldown() {
  if (busy.value) return;
  busy.value = true;
  try {
    const cleared = await api.clearRecommendCooldown();
    emit("toast", cleared > 0 ? `已清空 ${cleared} 条冷却记录` : "当前没有冷却记录");
  } catch (e) {
    emit("toast", errorText(e), true);
    busy.value = false;
    return;
  }
  busy.value = false;
  await runDraw(false, false);
}

async function resetAll() {
  if (busy.value) return;
  Object.assign(draftFilter, emptyFilter());
  appliedFilter.value = emptyFilter();
  openDropdown.value = null;
  busy.value = true;
  try {
    await api.clearRecommendCooldown();
  } catch {
    /* 清空失败不阻断重置抽卡 */
  }
  busy.value = false;
  await runDraw(false, false);
}

async function dismissCard(item: RecommendCardItem) {
  if (busy.value) return;
  busy.value = true;
  try {
    await api.recordRecommendFeedback(item.game_id, mode.value, "dismissed");
    const remaining = items.value.filter((x) => x.game_id !== item.game_id);
    const need = Math.max(0, drawCount.value - remaining.length);
    if (need > 0) {
      const res = await api.drawRecommendations({
        mode: mode.value,
        count: need,
        filter: cloneFilter(appliedFilter.value),
        exclude_game_ids: [...remaining.map((x) => x.game_id), item.game_id],
      });
      items.value = [...remaining, ...res.items].slice(0, drawCount.value);
      poolTotal.value = res.pool_total;
      libraryTotal.value = res.library_total;
      cooldownCount.value = res.cooldown_count;
    } else {
      await refreshCount();
    }
    emit("toast", "已记录负反馈，该游戏已进入 7 天冷却期");
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    busy.value = false;
  }
}

function onDocMouseDown(e: MouseEvent) {
  if (!openDropdown.value) return;
  const el = panelEl.value;
  if (!el || !(e.target instanceof Node) || !el.contains(e.target)) {
    openDropdown.value = null;
  }
}

function onDocKeydown(e: KeyboardEvent) {
  if (e.key === "Escape") openDropdown.value = null;
}

// ---------------------------------------------------------------------------
// 卡片动作：直接启动 / 搬运并游玩（衔接淘汰弹窗）/ 详情 / 暂不感兴趣
// ---------------------------------------------------------------------------

function isReady(item: RecommendCardItem): boolean {
  return item.storage_kind === "ssd_local" || item.storage_kind === "hdd_cached";
}

function storageBadgeClass(kind: string): string {
  return kind === "ssd_local"
    ? "ready-ssd"
    : kind === "hdd_cached"
      ? "ready-cache"
      : "hdd-cold";
}

function storageBadgeText(item: RecommendCardItem): string {
  if (item.storage_kind === "ssd_local") return "本机 SSD · 即玩";
  if (item.storage_kind === "hdd_cached") return "已缓存 · 即玩";
  return `${item.repo_name} · 约 ${formatBytes(item.size_bytes)}`;
}

function coverGradient(id: number): string {
  return COVER_GRADS[Math.abs(id) % COVER_GRADS.length];
}

function coverCode(name: string): string {
  return name.trim().slice(0, 2).toUpperCase() || "?";
}

function subParts(item: RecommendCardItem): string[] {
  const parts: string[] = [];
  if (item.maker_name) parts.push(item.maker_name);
  if (item.work_type) parts.push(item.work_type);
  if (item.release_year != null) parts.push(String(item.release_year));
  if (item.languages.length > 0) parts.push(item.languages.join(" / "));
  return parts;
}

function reasonClass(tone: string): string {
  if (tone === "keep") return "ok";
  if (tone === "neg") return "gold";
  return "";
}

async function onCardAction(item: RecommendCardItem) {
  if (busy.value) return;
  if (isReady(item)) {
    try {
      await api.launchGame(item.game_id);
      void api.recordRecommendFeedback(item.game_id, mode.value, "launched").catch(() => {});
      emit("toast", `正在启动《${item.display_name}》`);
    } catch (e) {
      emit("toast", errorText(e), true);
    }
    return;
  }
  const vid = item.selected_version_id;
  if (vid == null) {
    emit("toast", "该游戏缺少可搬入的版本", true);
    return;
  }
  try {
    const pf = await api.preflightTransfer(vid);
    if (pf.ok) {
      await api.startTransfer(vid);
      emit("toast", `《${item.display_name}》已加入搬运队列，完成后即可游玩`);
      await refreshCount();
    } else if (pf.reason === "quota_exceeded" || pf.reason === "disk_exceeded") {
      evictVersionId.value = vid;
      evictGameName.value = item.display_name;
      evictOpen.value = true;
    } else {
      // 非空间原因：走原命令以保持后端报错口径
      await api.startTransfer(vid);
    }
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function onEvictDone() {
  const vid = evictVersionId.value;
  evictOpen.value = false;
  evictVersionId.value = null;
  if (vid == null) return;
  try {
    await api.startTransfer(vid);
    emit("toast", "已腾出空间，并已加入搬运队列");
  } catch (e) {
    emit("toast", errorText(e), true);
  }
  await refreshCount();
}

function closeEvict() {
  evictOpen.value = false;
  evictVersionId.value = null;
}

function openDetail(item: RecommendCardItem) {
  void api.recordRecommendFeedback(item.game_id, mode.value, "clicked").catch(() => {});
  emit("open", item.game_id);
}

// ---------------------------------------------------------------------------
// 生命周期（v-show 保活：进入推荐页才首次抽卡，返回时只刷新计数）
// ---------------------------------------------------------------------------

const unlisteners: UnlistenFn[] = [];

onMounted(async () => {
  document.addEventListener("mousedown", onDocMouseDown);
  document.addEventListener("keydown", onDocKeydown);
  void loadCatalog();
  unlisteners.push(
    await onTransferState((t) => {
      if (t && t.version_id != null) {
        for (const item of items.value) {
          if (item.selected_version_id !== t.version_id) continue;
          if (t.direction === "pull" && t.status === "done") item.storage_kind = "hdd_cached";
          if (t.direction === "writeback" && t.status === "done") item.storage_kind = "hdd_cold";
        }
      }
      if (props.active) void refreshCount();
    }),
  );
});

onUnmounted(() => {
  document.removeEventListener("mousedown", onDocMouseDown);
  document.removeEventListener("keydown", onDocKeydown);
  for (const off of unlisteners) off();
});

watch(
  () => props.active,
  (active) => {
    if (!active) {
      openDropdown.value = null;
      return;
    }
    if (!loaded.value) void runDraw(true, false);
    else void refreshCount();
  },
  { immediate: true },
);
</script>

<template>
  <div ref="panelEl" class="recv-page">
    <section class="recv-console">
      <div class="recv-console-head">
        <div class="recv-title-row">
          <h1>今天玩什么 · 智能抽卡推荐</h1>
          <span class="recv-pool-pill">候选池 {{ poolTotal }} / {{ libraryTotal }} 款</span>
          <span v-if="dirty" class="recv-dirty-pill">筛选已变更 · 点击抽卡生效</span>
        </div>
        <button
          type="button"
          class="sm ghost recv-reset-btn"
          :class="{ active: activeFilterCount > 0 }"
          :disabled="activeFilterCount === 0 || busy"
          @click="onResetFilter"
        >
          {{ activeFilterCount > 0 ? `重置筛选 (${activeFilterCount})` : "重置筛选" }}
        </button>
      </div>

      <div class="recv-filter-bar" @click="openDropdown = null">
        <DualStateFilterDropdown
          label="作品类型"
          :options="workTypeDropdownOptions"
          :include="draftFilter.include_work_types"
          :exclude="draftFilter.exclude_work_types"
          :open="openDropdown === 'workTypes'"
          searchable
          search-placeholder="搜索作品类型…"
          empty-text="库内暂无作品类型"
          footer-hint="按游戏 / 非游戏分组 · + 为 OR · - 即排除"
          @toggle-open="toggleDropdown('workTypes')"
          @close="openDropdown = null"
          @update:include="draftFilter.include_work_types = $event"
          @update:exclude="draftFilter.exclude_work_types = $event"
        />

        <DualStateFilterDropdown
          label="年份筛选"
          :options="yearDropdownOptions"
          :include="draftFilter.include_years"
          :exclude="draftFilter.exclude_years"
          :open="openDropdown === 'years'"
          empty-text="库内暂无发售年份"
          footer-hint="仅列库内实际年份 · + 为 OR · - 即排除"
          @toggle-open="toggleDropdown('years')"
          @close="openDropdown = null"
          @update:include="draftFilter.include_years = $event"
          @update:exclude="draftFilter.exclude_years = $event"
        />

        <DualStateFilterDropdown
          label="标签筛选"
          :options="tagDropdownOptions"
          :include="draftFilter.include_tags"
          :exclude="draftFilter.exclude_tags"
          :open="openDropdown === 'tags'"
          searchable
          search-placeholder="输入关键字过滤当前库内标签…"
          empty-text="当前库中没有可用标签"
          footer-hint="仅列库内标签 · + 为 AND · - 即排除"
          @toggle-open="toggleDropdown('tags')"
          @close="openDropdown = null"
          @update:include="draftFilter.include_tags = $event"
          @update:exclude="draftFilter.exclude_tags = $event"
        />

        <DualStateFilterDropdown
          label="版本语言"
          :options="langDropdownOptions"
          :include="draftFilter.include_languages"
          :exclude="draftFilter.exclude_languages"
          :open="openDropdown === 'langs'"
          align="right"
          empty-text="库内暂无版本语言"
          footer-hint="仅列有效版本语言 · + 为 OR · - 即排除"
          @toggle-open="toggleDropdown('langs')"
          @close="openDropdown = null"
          @update:include="draftFilter.include_languages = $event"
          @update:exclude="draftFilter.exclude_languages = $event"
        />

        <DualStateFilterDropdown
          label="仓库筛选"
          :options="repoDropdownOptions"
          :include="draftFilter.include_repos"
          :exclude="draftFilter.exclude_repos"
          :open="openDropdown === 'repos'"
          align="right"
          empty-text="暂无可用仓库"
          footer-hint="+ 为组内 OR（如 本机 + 缓存）· - 即排除 · 不选即全部"
          @toggle-open="toggleDropdown('repos')"
          @close="openDropdown = null"
          @update:include="draftFilter.include_repos = $event"
          @update:exclude="draftFilter.exclude_repos = $event"
        />

        <span class="filter-bar-divider" aria-hidden="true"></span>

        <div class="filter-inline-group">
          <span class="filter-inline-label">年龄标签</span>
          <button
            v-for="age in ages"
            :key="`age-${age}`"
            type="button"
            class="f-chip"
            :class="{ on: draftFilter.ages.includes(age) }"
            @click="toggleAge(age)"
          >
            {{ age }}
          </button>
          <span v-if="ages.length === 0" class="filter-empty-hint">暂无</span>
        </div>
      </div>

      <div class="recv-action-bar">
        <div class="recv-mode-desc">{{ modeDesc }}</div>
        <div class="recv-controls">
          <div class="recv-seg" title="切换推荐意图场景">
            <button
              type="button"
              class="recv-seg-btn"
              :class="{ active: mode === 'instant', instant: mode === 'instant' }"
              @click="setMode('instant')"
            >
              即时模式
            </button>
            <button
              type="button"
              class="recv-seg-btn"
              :class="{ active: mode === 'immersive', immersive: mode === 'immersive' }"
              @click="setMode('immersive')"
            >
              沉浸模式
            </button>
          </div>

          <div class="recv-seg" title="每次抽选卡片数量">
            <button
              v-for="n in [1, 3, 5]"
              :key="n"
              type="button"
              class="recv-seg-btn"
              :class="{ active: drawCount === n }"
              @click="setDrawCount(n)"
            >
              抽 {{ n }} 个
            </button>
          </div>

          <button
            type="button"
            class="primary recv-draw-btn"
            :class="{ 'dirty-cta': dirty }"
            :disabled="busy"
            @click="onDrawClick"
          >
            {{ dirty ? "应用筛选并抽卡" : "换一批 / 抽卡" }}
          </button>
        </div>
      </div>
    </section>

    <div class="recv-result-head">
      <div class="recv-result-left">
        <span v-if="loaded">已为你抽取 <b>{{ items.length }}</b> 款（MMR 多样性防撞车已启用）</span>
        <span v-else>{{ busy ? "正在为你抽卡…" : "尚未抽卡" }}</span>
      </div>
      <div class="recv-result-right">
        <span v-if="cooldownCount > 0">已冷却 {{ cooldownCount }} 款</span>
        <button
          v-if="cooldownCount > 0"
          type="button"
          class="xs ghost"
          :disabled="busy"
          @click="clearCooldown"
        >
          清空冷却
        </button>
      </div>
    </div>

    <div v-if="loaded && items.length === 0" class="recv-empty">
      <div>当前筛选条件或冷却后候选池为空</div>
      <button type="button" class="sm" :disabled="busy" @click="resetAll">
        重置筛选与冷却
      </button>
    </div>
    <div v-else-if="items.length > 0" class="recv-cards">
      <div
        v-for="(item, idx) in items"
        :key="`${item.game_id}-${idx}`"
        class="recv-card"
        :style="{ animationDelay: `${idx * 0.04}s` }"
      >
        <div
          class="recv-cover"
          :style="item.cover_path ? undefined : { background: coverGradient(item.game_id) }"
        >
          <img v-if="item.cover_path" class="recv-cover-img" :src="convertFileSrc(item.cover_path)" alt="" />
          <div v-else class="recv-cover-code">{{ coverCode(item.display_name) }}</div>
          <span class="recv-storage" :class="storageBadgeClass(item.storage_kind)">
            {{ storageBadgeText(item) }}
          </span>
          <span
            v-if="item.rating != null"
            class="recv-rating"
            :class="{ 'is-user': Boolean(item.rating_is_user) }"
            :title="
              item.rating_is_user
                ? `用户评分 ${item.rating.toFixed(2)}`
                : `社区评分 ${item.rating.toFixed(2)}`
            "
          >★ {{ item.rating.toFixed(1) }}</span>
        </div>
        <div class="recv-body">
          <h3 class="recv-card-title">{{ item.display_name }}</h3>
          <div v-if="subParts(item).length > 0" class="recv-sub">
            <template v-for="(part, pi) in subParts(item)" :key="pi">
              <span v-if="pi > 0">·</span>
              <span>{{ part }}</span>
            </template>
          </div>
          <div v-if="item.tags.length > 0" class="recv-tags">
            <span v-for="t in item.tags" :key="t" class="recv-tag">{{ tagName(t) }}</span>
          </div>
          <div v-if="item.reasons.length > 0" class="recv-reasons">
            <span
              v-for="(r, ri) in item.reasons"
              :key="ri"
              class="recv-reason"
              :class="reasonClass(r.tone)"
            >
              {{ r.label }}
            </span>
          </div>
        </div>
        <div class="recv-card-foot">
          <div class="recv-foot-left">
            <button v-if="isReady(item)" type="button" class="sm recv-ok-btn" :disabled="busy" @click="onCardAction(item)">
              直接启动
            </button>
            <button v-else type="button" class="sm primary" :disabled="busy" @click="onCardAction(item)">
              搬运并游玩
            </button>
            <button type="button" class="sm" :disabled="busy" @click="openDetail(item)">详情</button>
          </div>
          <button type="button" class="sm ghost" :disabled="busy" @click="dismissCard(item)">
            暂不感兴趣
          </button>
        </div>
      </div>
    </div>
    <div v-else class="recv-empty">
      <div>{{ busy ? "正在为你抽卡…" : "点击「换一批 / 抽卡」开始" }}</div>
    </div>

    <EvictionRecommendDialog
      v-if="evictOpen && evictVersionId != null"
      :open="true"
      :version-id="evictVersionId"
      :target-game-name="evictGameName"
      target-version-label=""
      @close="closeEvict"
      @done="onEvictDone"
      @toast="(text, error) => emit('toast', text, error)"
    />
  </div>
</template>
