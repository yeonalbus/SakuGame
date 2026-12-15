/**
 * v0.5.0：主页搜索 / 筛选的模块级持久状态。
 *
 * 放在模块级（而非组件内）的原因：主页 → 详情页 → 返回、或切换仓库范围时，
 * 搜索词与首级筛选都不该丢失。三层状态彼此独立：
 *   1. 次级范围（HomeScope，由 App.vue 持有）
 *   2. 首级筛选（appliedFilter，全库生效）
 *   3. 搜索词（activeQuery）
 */
import { reactive, ref } from "vue";
import catalog from "../shared/catalog/catalog.json";
import type { GameRow, HomeScope } from "./types";

// ---------------------------------------------------------------------------
// 词表归一（前端内置静态词表，与 Rust 侧 core_catalog() 是同一份 JSON）
// ---------------------------------------------------------------------------

type WorkTypeEntry = { code: string; name: string; is_game: boolean };
const WORK_TYPES = catalog.work_types as WorkTypeEntry[];
const WORK_TYPE_BY_NAME = new Set(WORK_TYPES.map((w) => w.name));
const WORK_TYPE_BY_CODE = new Map(WORK_TYPES.map((w) => [w.code.toUpperCase(), w.name]));

const AGE_NAMES = (catalog.age_categories as { code: number; name: string }[]).map((a) => a.name);
const AGE_SET = new Set(AGE_NAMES);

/** 归一失败（历史手敲 / 插件写入的非标值）统一归入此桶 */
export const FALLBACK_OPTION = "其他/未分类";

/** 作品类型归一：标准中文名直用 → 短码转中文名 → 仅剩非标值 */
export function normalizeWorkType(raw: string | null): string | null {
  if (!raw) return null;
  const value = raw.trim();
  if (!value) return null;
  if (WORK_TYPE_BY_NAME.has(value)) return value;
  return WORK_TYPE_BY_CODE.get(value.toUpperCase()) ?? FALLBACK_OPTION;
}

/** 年龄分级归一：仅 `全年龄` / `R15` / `R18` 为合法值 */
export function normalizeAge(raw: string | null): string | null {
  if (!raw) return null;
  const value = raw.trim();
  if (!value) return null;
  return AGE_SET.has(value) ? value : FALLBACK_OPTION;
}

// ---------------------------------------------------------------------------
// 首级筛选（作用于全库）
// ---------------------------------------------------------------------------

/** v0.6.0 v3：「版本语言」筛选里代表「未配置语言」的哨兵值（展示文案见 `UNCONFIGURED_LANGUAGE_LABEL`） */
export const UNCONFIGURED_LANGUAGE = "__UNCONFIGURED__";
/** v0.6.0 v3：`UNCONFIGURED_LANGUAGE` 的展示文案 */
export const UNCONFIGURED_LANGUAGE_LABEL = "未配置语言";

/**
 * v0.6.0 v3：版本语言词表的固定顺序（与 `components/LanguageMultiSelect.vue` 的 `DEFAULT_LANGS` 同序）。
 * 词表外的自定义语言按库内出现顺序追加在尾部。
 */
const DEFAULT_LANGUAGE_ORDER = ["机翻", "AI", "汉化", "官中", "日文", "英文"];

/** v0.6.0 v3：「元数据状态」筛选（`all` = 未启用） */
export type MetaStatusFilter = "all" | "unfetched" | "fetched";

export interface AppliedFilter {
  includeWorkTypes: string[];
  excludeWorkTypes: string[];
  includeYears: number[];
  excludeYears: number[];
  ages: string[];
  includeTags: string[];
  excludeTags: string[];
  /** v0.6.0 v3：元数据获取状态（单选；`all` 表示不筛选） */
  metaStatus: MetaStatusFilter;
  /** v0.6.0 v3 / v0.9.0：版本语言（`+` 组内 OR / `-` 排除；可含 `UNCONFIGURED_LANGUAGE`） */
  includeLanguages: string[];
  excludeLanguages: string[];
}

export function emptyFilter(): AppliedFilter {
  return {
    includeWorkTypes: [],
    excludeWorkTypes: [],
    includeYears: [],
    excludeYears: [],
    ages: [],
    includeTags: [],
    excludeTags: [],
    metaStatus: "all",
    includeLanguages: [],
    excludeLanguages: [],
  };
}

/** 已生效的首级筛选（与仓库范围、搜索词互相独立） */
export const appliedFilter = reactive<AppliedFilter>(emptyFilter());

/** 用新条件整体替换已生效筛选 */
export function applyFilter(next: AppliedFilter) {
  appliedFilter.includeWorkTypes = [...next.includeWorkTypes];
  appliedFilter.excludeWorkTypes = [...next.excludeWorkTypes];
  appliedFilter.includeYears = [...next.includeYears];
  appliedFilter.excludeYears = [...next.excludeYears];
  appliedFilter.ages = [...next.ages];
  appliedFilter.includeTags = [...next.includeTags];
  appliedFilter.excludeTags = [...next.excludeTags];
  appliedFilter.metaStatus = next.metaStatus;
  appliedFilter.includeLanguages = [...next.includeLanguages];
  appliedFilter.excludeLanguages = [...next.excludeLanguages];
}

/** 清空首级筛选（不影响搜索词与仓库范围） */
export function resetFilter() {
  applyFilter(emptyFilter());
}

/** 生效条件总条数（筛选按钮角标） */
export function countActiveFilters(f: AppliedFilter = appliedFilter): number {
  return (
    f.includeWorkTypes.length +
    f.excludeWorkTypes.length +
    f.includeYears.length +
    f.excludeYears.length +
    f.ages.length +
    f.includeTags.length +
    f.excludeTags.length +
    (f.metaStatus !== "all" ? 1 : 0) +
    f.includeLanguages.length +
    f.excludeLanguages.length
  );
}

// ---------------------------------------------------------------------------
// 搜索
// ---------------------------------------------------------------------------

/** 输入框草稿 */
export const searchDraft = ref("");
/** 已生效的搜索词（按 Enter / 点「搜索」后才生效） */
export const activeQuery = ref("");
/** 筛选面板展开态 */
export const filterPanelOpen = ref(false);

const HISTORY_KEY = "saku.home.searchHistory";
const HISTORY_LIMIT = 10;

function loadHistory(): string[] {
  try {
    const raw = localStorage.getItem(HISTORY_KEY);
    if (!raw) return [];
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return parsed
      .filter((item): item is string => typeof item === "string" && item.trim().length > 0)
      .slice(0, HISTORY_LIMIT);
  } catch {
    return [];
  }
}

function persistHistory(next: string[]) {
  searchHistory.value = next;
  try {
    localStorage.setItem(HISTORY_KEY, JSON.stringify(next));
  } catch {
    /* localStorage 不可用（隐私模式等）时静默降级为内存历史 */
  }
}

/** 搜索历史（新→旧，最多 10 条，重复项去重置顶） */
export const searchHistory = ref<string[]>(loadHistory());

export function pushHistory(raw: string) {
  const query = raw.trim();
  if (!query) return;
  persistHistory([query, ...searchHistory.value.filter((h) => h !== query)].slice(0, HISTORY_LIMIT));
}

export function removeHistory(raw: string) {
  persistHistory(searchHistory.value.filter((h) => h !== raw));
}

export function clearHistory() {
  persistHistory([]);
}

/** 提交搜索：空输入视为清除搜索 */
export function submitSearch(raw: string) {
  const query = raw.trim();
  searchDraft.value = query;
  activeQuery.value = query;
  if (query) pushHistory(query);
}

/** 仅清空搜索（不动首级筛选与仓库范围） */
export function clearSearch() {
  searchDraft.value = "";
  activeQuery.value = "";
}

// ---------------------------------------------------------------------------
// v0.6.0：详情页点击元数据 → 直达主页（完全覆盖旧条件、不写搜索历史、不改排序）
// ---------------------------------------------------------------------------

/** 点击标准标签 → 仅保留该标签的首级筛选（多个标签取 AND，这里只放一个） */
export function jumpToTagFilter(tagId: string) {
  clearSearch();
  applyFilter({ ...emptyFilter(), includeTags: [tagId] });
  filterPanelOpen.value = false;
}

/**
 * 点击作品类型 → 仅保留该类型的首级筛选。
 * 非标准值（空 / 归入「其他/未分类」桶）不可直达，返回 `false` 且不改动任何条件。
 */
export function jumpToWorkTypeFilter(rawWorkType: string): boolean {
  const normalized = normalizeWorkType(rawWorkType);
  if (normalized === null || normalized === FALLBACK_OPTION) return false;
  clearSearch();
  applyFilter({ ...emptyFilter(), includeWorkTypes: [normalized] });
  filterPanelOpen.value = false;
  return true;
}

/** 点击社团 / 系列名 → 关键词搜索（覆盖旧筛选与旧搜索，且不写入搜索历史） */
export function jumpToSearchNoHistory(keyword: string) {
  const query = keyword.trim();
  if (!query) return;
  resetFilter();
  searchDraft.value = query;
  activeQuery.value = query;
  filterPanelOpen.value = false;
}

/** 空格分词（AND）；空串返回空数组 */
export function splitKeywords(query: string): string[] {
  return query
    .trim()
    .toLowerCase()
    .split(/\s+/)
    .filter(Boolean);
}

/**
 * v0.7.0：主页「范围」口径（侧栏 / 筛选器 / 计数胶囊共用同一实现，避免口径漂移）
 *
 * - `all`：全部有效档案
 * - `cache`：**严格限定 HDD 缓存池**——SSD 仓库的档案永远不算「已缓存」
 * - `local`：本机 SSD 档案（原地直玩，不占用缓存池）
 * - `repo` / `collection`：归属关系由调用方按仓库 id / 收藏夹成员处理
 */
export function matchesScope(game: GameRow, scope: HomeScope): boolean {
  if (scope.kind === "cache") {
    return game.repo_storage_type === "hdd" && game.has_cached_version;
  }
  if (scope.kind === "local") {
    return game.repo_storage_type === "ssd" && game.status !== "missing";
  }
  return true;
}

/**
 * 搜索匹配：每个关键词做不区分大小写的包含匹配，命中以下**任意字段**即算该词命中。
 *
 * 主字段：作品编号 / 标题 / 品牌名 / 品牌 ID / 所属系列名 / 原画 / 脚本 / 声优 / 音乐；
 * 兜底字段：档案显示名 / 编号（未刮削元数据的档案也能搜到）。
 */
export function matchesSearch(game: GameRow, keywords: string[]): boolean {
  if (keywords.length === 0) return true;
  const creators = game.meta_creators;
  const fields: string[] = [];
  const push = (value: string | null | undefined) => {
    if (value && value.trim()) fields.push(value.toLowerCase());
  };
  push(game.meta_workno);
  push(game.meta_title);
  push(game.meta_maker_name);
  push(game.meta_maker_id);
  push(game.meta_series_name);
  push(creators?.illust_by.join(" "));
  push(creators?.scenario_by.join(" "));
  push(creators?.voice_by.join(" "));
  push(creators?.music_by.join(" "));
  push(game.display_name);
  push(game.game_code);
  return keywords.every((kw) => fields.some((field) => field.includes(kw)));
}

/**
 * 首级筛选匹配：维度之间 AND，同维度多值 OR（标签 `+` 取 AND、`-` 取 NOT ANY）。
 * 任一维度生效时，缺少该维度元数据的档案（字段为 null）自然被排除。
 */
export function matchesPrimaryFilter(game: GameRow, f: AppliedFilter = appliedFilter): boolean {
  if (f.includeWorkTypes.length > 0 || f.excludeWorkTypes.length > 0) {
    const wt = normalizeWorkType(game.meta_work_type);
    if (f.includeWorkTypes.length > 0 && (!wt || !f.includeWorkTypes.includes(wt))) return false;
    if (f.excludeWorkTypes.length > 0 && wt && f.excludeWorkTypes.includes(wt)) return false;
  }
  if (f.includeYears.length > 0 || f.excludeYears.length > 0) {
    const year = game.meta_release_year;
    if (f.includeYears.length > 0 && (year === null || !f.includeYears.includes(year))) return false;
    if (f.excludeYears.length > 0 && year !== null && f.excludeYears.includes(year)) return false;
  }
  if (f.ages.length > 0) {
    const value = normalizeAge(game.meta_age_category);
    if (!value || !f.ages.includes(value)) return false;
  }
  for (const id of f.includeTags) {
    if (!game.meta_tag_ids.includes(id)) return false;
  }
  for (const id of f.excludeTags) {
    if (game.meta_tag_ids.includes(id)) return false;
  }
  // v0.6.0 v3：元数据状态（口径见 `meta_fetched`；历史数据降级为「未获取」）
  if (f.metaStatus === "unfetched" && game.meta_fetched) return false;
  if (f.metaStatus === "fetched" && !game.meta_fetched) return false;
  // v0.6.0 v3 / v0.9.0：版本语言（`+` 组内 OR / `-` 排除）；「未配置语言」= 没有任何有效版本配置语言
  if (f.includeLanguages.length > 0 || f.excludeLanguages.length > 0) {
    const langs = game.version_languages ?? [];
    const matchLang = (token: string) =>
      token === UNCONFIGURED_LANGUAGE ? langs.length === 0 : langs.includes(token);
    if (f.includeLanguages.length > 0 && !f.includeLanguages.some(matchLang)) return false;
    if (f.excludeLanguages.length > 0 && f.excludeLanguages.some(matchLang)) return false;
  }
  return true;
}

// ---------------------------------------------------------------------------
// 选项推导（仅列出当前库中实际出现过的值）
// ---------------------------------------------------------------------------

/** 作品类型选项：按词表顺序，非标桶垫底 */
export function workTypeOptions(games: GameRow[]): string[] {
  const seen = new Set<string>();
  for (const game of games) {
    const value = normalizeWorkType(game.meta_work_type);
    if (value) seen.add(value);
  }
  const ordered = WORK_TYPES.map((w) => w.name).filter((name) => seen.has(name));
  return seen.has(FALLBACK_OPTION) ? [...ordered, FALLBACK_OPTION] : ordered;
}

export interface WorkTypeGroupedOption {
  key: string;
  label: string;
  group: string;
  count: number;
}

/** 作品类型分组选项（游戏类 / 非游戏类 + 库内计数），供双态下拉消费 */
export function workTypeOptionGroups(games: GameRow[]): WorkTypeGroupedOption[] {
  const counts = new Map<string, number>();
  for (const game of games) {
    const value = normalizeWorkType(game.meta_work_type);
    if (value) counts.set(value, (counts.get(value) ?? 0) + 1);
  }
  const result: WorkTypeGroupedOption[] = [];
  for (const w of WORK_TYPES) {
    const count = counts.get(w.name);
    if (count) {
      result.push({
        key: w.name,
        label: w.name,
        group: w.is_game ? "游戏类" : "非游戏类",
        count,
      });
    }
  }
  const fallbackCount = counts.get(FALLBACK_OPTION);
  if (fallbackCount) {
    result.push({
      key: FALLBACK_OPTION,
      label: FALLBACK_OPTION,
      group: "非游戏类",
      count: fallbackCount,
    });
  }
  return result;
}

/** 年份选项：降序 */
export function yearOptions(games: GameRow[]): number[] {
  const seen = new Set<number>();
  for (const game of games) {
    if (game.meta_release_year !== null) seen.add(game.meta_release_year);
  }
  return [...seen].sort((a, b) => b - a);
}

/** 年龄选项：白名单顺序 + 非标桶 */
export function ageOptions(games: GameRow[]): string[] {
  const seen = new Set<string>();
  for (const game of games) {
    const value = normalizeAge(game.meta_age_category);
    if (value) seen.add(value);
  }
  const ordered = AGE_NAMES.filter((name) => seen.has(name));
  return seen.has(FALLBACK_OPTION) ? [...ordered, FALLBACK_OPTION] : ordered;
}

/** 某标签是否在当前库中出现过（标签筛选只列库内标签） */
export function tagInLibrary(games: GameRow[]): Set<string> {
  const ids = new Set<string>();
  for (const game of games) {
    for (const id of game.meta_tag_ids) ids.add(id);
  }
  return ids;
}

/**
 * v0.6.0 v3：版本语言候选（仅列库内出现过的语言）
 *
 * 顺序：语言词表固定序 → 词表外自定义语言按出现顺序 → 「未配置语言」垫底。
 * 「未配置语言」命中 `version_languages.length === 0` 的档案：既包含「有效版本都没配语言」，
 * 也包含「没有任何 `status='ok'` 有效版本」的档案（两者不做区分）。
 */
export function languageOptions(games: GameRow[]): string[] {
  const seen: string[] = [];
  for (const game of games) {
    for (const raw of game.version_languages ?? []) {
      const name = raw.trim();
      if (name && !seen.includes(name)) seen.push(name);
    }
  }
  const ordered = [
    ...DEFAULT_LANGUAGE_ORDER.filter((name) => seen.includes(name)),
    ...seen.filter((name) => !DEFAULT_LANGUAGE_ORDER.includes(name)),
  ];
  if (games.length > 0) ordered.push(UNCONFIGURED_LANGUAGE);
  return ordered;
}
