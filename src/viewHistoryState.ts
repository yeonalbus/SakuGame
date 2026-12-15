/**
 * 浏览历史状态：记录用户点开详情页的档案历史（localStorage 持久化，上限 100 条）。
 *
 * 口径：同一游戏重复点开时去重并置顶更新浏览时间，按新 → 旧排列。
 */
import { ref } from "vue";

export interface ViewHistoryEntry {
  gameId: number;
  viewedAt: number;
}

export const VIEW_HISTORY_LIMIT = 100;
const STORAGE_KEY = "saku.viewHistory";

function normalizeEntries(items: unknown[]): ViewHistoryEntry[] {
  const seen = new Set<number>();
  const result: ViewHistoryEntry[] = [];
  for (const item of items) {
    if (!item || typeof item !== "object") continue;
    const raw = item as Record<string, unknown>;
    const gameId = raw.gameId;
    const viewedAt = raw.viewedAt;
    if (
      typeof gameId !== "number" ||
      !Number.isInteger(gameId) ||
      gameId <= 0 ||
      typeof viewedAt !== "number" ||
      !Number.isFinite(viewedAt) ||
      viewedAt <= 0
    ) {
      continue;
    }
    if (seen.has(gameId)) continue;
    seen.add(gameId);
    result.push({ gameId, viewedAt });
    if (result.length >= VIEW_HISTORY_LIMIT) break;
  }
  return result;
}

function loadViewHistory(): ViewHistoryEntry[] {
  try {
    const raw = localStorage.getItem(STORAGE_KEY);
    if (!raw) return [];
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return normalizeEntries(parsed);
  } catch {
    return [];
  }
}

function persistViewHistory(next: ViewHistoryEntry[]) {
  viewHistory.value = next;
  try {
    localStorage.setItem(STORAGE_KEY, JSON.stringify(next));
  } catch {
    /* localStorage 不可用（隐私模式或配额满）时静默降级为内存历史 */
  }
}

/** 浏览历史（新 → 旧，最多 100 条，重复点开去重置顶） */
export const viewHistory = ref<ViewHistoryEntry[]>(loadViewHistory());

/** 记录一次详情页浏览（去重置顶，截断到 100 条） */
export function recordGameView(gameId: number) {
  if (!Number.isInteger(gameId) || gameId <= 0) return;
  const entry: ViewHistoryEntry = { gameId, viewedAt: Date.now() };
  const next = [entry, ...viewHistory.value.filter((h) => h.gameId !== gameId)].slice(
    0,
    VIEW_HISTORY_LIMIT,
  );
  persistViewHistory(next);
}

/** 移除单条浏览历史 */
export function removeViewHistory(gameId: number) {
  persistViewHistory(viewHistory.value.filter((h) => h.gameId !== gameId));
}

/** 清空全部浏览历史 */
export function clearViewHistory() {
  persistViewHistory([]);
}
