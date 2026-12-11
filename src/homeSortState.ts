/**
 * v0.5.0：主页排序的模块级持久状态与纯函数排序引擎。
 *
 * 与 `homeFilterState.ts` 解耦：排序状态独立持久化（localStorage `saku.home.sort`），
 * 全库共用一个排序状态——切换仓库 / 缓存 / 全部范围、进入详情页返回均保持。
 *
 * 排序口径（已由珱垣拍板）：
 *   - 支持维度：编号 / 标题名 / 档案时间 / 发售日；默认 `编号 + 顺序`。
 *   - 顺延链固定为 `编号 → 标题名 → 档案时间 → 发售日 → 游戏 id 升序`，主维度跳过。
 *   - 缺失值永远沉底（无论顺序还是逆序）；逆序只反转主排序维度。
 */
import { reactive } from "vue";
import type { GameRow } from "./types";

// ---------------------------------------------------------------------------
// 状态与持久化
// ---------------------------------------------------------------------------

export type SortField = "code" | "title" | "archive_time" | "release_date";
export type SortDirection = "normal" | "reverse";

export interface SortState {
  field: SortField;
  direction: SortDirection;
}

const STORAGE_KEY = "saku.home.sort";
const DEFAULT_SORT: SortState = { field: "code", direction: "normal" };
const SORT_FIELDS: SortField[] = ["code", "title", "archive_time", "release_date"];
const SORT_DIRECTIONS: SortDirection[] = ["normal", "reverse"];

function isSortField(value: unknown): value is SortField {
  return typeof value === "string" && (SORT_FIELDS as string[]).includes(value);
}

function isSortDirection(value: unknown): value is SortDirection {
  return typeof value === "string" && (SORT_DIRECTIONS as string[]).includes(value);
}

/** 从 localStorage 恢复排序状态；缺失 / 非法 / 损坏一律回退默认 `编号 + 顺序` */
function loadSortState(): SortState {
  try {
    const raw = localStorage.getItem(STORAGE_KEY);
    if (!raw) return { ...DEFAULT_SORT };
    const parsed: unknown = JSON.parse(raw);
    if (typeof parsed !== "object" || parsed === null) return { ...DEFAULT_SORT };
    const { field, direction } = parsed as Record<string, unknown>;
    if (!isSortField(field) || !isSortDirection(direction)) return { ...DEFAULT_SORT };
    return { field, direction };
  } catch {
    return { ...DEFAULT_SORT };
  }
}

function persistSort(state: SortState) {
  try {
    localStorage.setItem(STORAGE_KEY, JSON.stringify(state));
  } catch {
    /* localStorage 不可用（隐私模式等）时静默降级为内存状态 */
  }
}

/** 全局排序状态（响应式；所有主页卡片墙共用） */
export const sortState = reactive<SortState>(loadSortState());

/** 整体设置排序（维度 + 方向） */
export function setSort(field: SortField, direction: SortDirection) {
  sortState.field = field;
  sortState.direction = direction;
  persistSort({ ...sortState });
}

/** 仅切换排序维度（方向保持当前值） */
export function setSortField(field: SortField) {
  sortState.field = field;
  persistSort({ ...sortState });
}

/** 在顺序 / 逆序之间切换（仅影响主维度） */
export function toggleSortDirection() {
  sortState.direction = sortState.direction === "normal" ? "reverse" : "normal";
  persistSort({ ...sortState });
}

// ---------------------------------------------------------------------------
// 编号解析（与方案 1.5 节口径一致）
// ---------------------------------------------------------------------------

/**
 * 编号键：
 *   - `kind: 0`：前缀 + 数字（如 `RJ440000` / `RJ01000297` / `BJ000123`，前导 0 自然兼容）
 *   - `kind: 1`：纯数字（如 Steam `4419990`）
 *   - `kind: 2`：自由文本（手填）
 *   - `null`：缺失值（沉底）
 */
type CodeKey =
  | { kind: 0; prefix: string; value: bigint }
  | { kind: 1; value: bigint }
  | { kind: 2; text: string }
  | null;

const PREFIXED_CODE = /^([A-Za-z]+)[-_]?0*(\d+)$/;
const DIGITS_CODE = /^0*(\d+)$/;

/** 编号取值：`game_code` 优先，为空回退 `meta_workno`（刮削编号兜底） */
function parseCodeKey(game: GameRow): CodeKey {
  const raw = (game.game_code || game.meta_workno || "").trim();
  if (!raw) return null;
  const prefixed = PREFIXED_CODE.exec(raw);
  if (prefixed) {
    return { kind: 0, prefix: prefixed[1].toUpperCase(), value: BigInt(prefixed[2]) };
  }
  const digits = DIGITS_CODE.exec(raw);
  if (digits) {
    return { kind: 1, value: BigInt(digits[1]) };
  }
  return { kind: 2, text: raw };
}

// ---------------------------------------------------------------------------
// 排序键预解析（避免比较阶段重复跑正则 / BigInt 构造）
// ---------------------------------------------------------------------------

interface SortKeys {
  code: CodeKey;
  title: string;
  archiveMinute: number | null;
  releaseKey: number | null;
}

function buildKeys(game: GameRow): SortKeys {
  return {
    code: parseCodeKey(game),
    title: game.display_name,
    archiveMinute:
      game.archive_time_secs === null || game.archive_time_secs === undefined
        ? null
        : Math.floor(game.archive_time_secs / 60),
    releaseKey: game.meta_release_date_key ?? null,
  };
}

function hasValue(field: SortField, keys: SortKeys): boolean {
  switch (field) {
    case "code":
      return keys.code !== null;
    case "title":
      return true; // display_name 在库中 NOT NULL
    case "archive_time":
      return keys.archiveMinute !== null;
    case "release_date":
      return keys.releaseKey !== null;
  }
}

// ---------------------------------------------------------------------------
// 比较器（返回 normal 方向的差值；调用方负责判断是否需要反向）
// ---------------------------------------------------------------------------

const collator = new Intl.Collator("zh-CN", { numeric: true, sensitivity: "base" });

function cmpBigInt(a: bigint, b: bigint): number {
  return a < b ? -1 : a > b ? 1 : 0;
}

function cmpNumber(a: number, b: number): number {
  return a < b ? -1 : a > b ? 1 : 0;
}

/** 有值项之间的编号比较（normal 方向：前缀字母升序、组内数字从大到小） */
function compareCode(a: CodeKey, b: CodeKey): number {
  if (a === null || b === null) return 0; // 缺失值由 compareByField 先行拦截
  if (a.kind !== b.kind) return a.kind - b.kind;
  switch (a.kind) {
    case 0:
      if (b.kind !== 0) return 0;
      if (a.prefix !== b.prefix) return a.prefix < b.prefix ? -1 : 1;
      // 同前缀组内数字从大到小（normal）
      return -cmpBigInt(a.value, b.value);
    case 1:
      // 纯数字 normal 同样从大到小
      return b.kind === 1 ? -cmpBigInt(a.value, b.value) : 0;
    case 2:
      return b.kind === 2 ? collator.compare(a.text, b.text) : 0;
  }
}

/**
 * 单维度比较（normal 方向）：
 * 任意一方缺失 → 有值方永远排前（缺失沉底），与正逆序无关。
 */
function compareByField(field: SortField, a: SortKeys, b: SortKeys): number {
  const aHas = hasValue(field, a);
  const bHas = hasValue(field, b);
  if (!aHas && !bHas) return 0;
  if (!aHas) return 1;
  if (!bHas) return -1;
  switch (field) {
    case "code":
      return compareCode(a.code, b.code);
    case "title":
      return collator.compare(a.title, b.title);
    case "archive_time":
      // normal：距今最近在前（大在前）
      return -cmpNumber(a.archiveMinute as number, b.archiveMinute as number);
    case "release_date":
      // normal：最新发售在前（大在前）
      return -cmpNumber(a.releaseKey as number, b.releaseKey as number);
  }
}

/** 顺延链（固定优先级；主维度跳过） */
const FALLBACK_CHAIN: SortField[] = ["code", "title", "archive_time", "release_date"];

// ---------------------------------------------------------------------------
// 排序入口
// ---------------------------------------------------------------------------

/**
 * 纯函数排序：复制新数组排序，不原地 mutate 入参。
 *
 * 规则：
 *   1. 主维度按当前方向比较（仅双方均有值时逆序才取反）；
 *   2. 主维度同值 / 同缺失时按顺延链比较（跳过主维度，且**始终 normal 方向**）；
 *   3. 仍相同则按 `game.id` 升序保证严格确定性。
 */
export function sortGames(list: GameRow[], state: SortState = sortState): GameRow[] {
  const rows = list.map((game) => ({ game, keys: buildKeys(game) }));
  const primary = state.field;
  const reverse = state.direction === "reverse";

  rows.sort((x, y) => {
    const primaryCmp = compareByField(primary, x.keys, y.keys);
    if (primaryCmp !== 0) {
      const bothHave = hasValue(primary, x.keys) && hasValue(primary, y.keys);
      return reverse && bothHave ? -primaryCmp : primaryCmp;
    }
    for (const field of FALLBACK_CHAIN) {
      if (field === primary) continue;
      const cmp = compareByField(field, x.keys, y.keys);
      if (cmp !== 0) return cmp;
    }
    return x.game.id - y.game.id;
  });

  return rows.map((row) => row.game);
}
