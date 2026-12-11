/**
 * v0.5.0：收藏架侧栏排序的模块级持久状态与纯函数排序。
 *
 * 状态必须全应用共享（Sidebar 的列表顺序、管理弹窗的上移/下移、主页批量加入浮层的候选顺序
 * 都读同一份），持久化键 `saku.sidebar.collectionSort`。
 *
 * 排序口径（2026-12-11 拍板）：
 *   - `title`（默认）：标题自然序 + 中文拼音，`Intl.Collator("zh-CN", { numeric: true, sensitivity: "base" })`
 *   - `created_at`：创建时间最新在前
 *   - `manual`：数据库 `sort_order ASC, id ASC`（`reorder_collections` 维护）
 */
import { ref } from "vue";
import type { CollectionRow, CollectionSortMode } from "./types";

const STORAGE_KEY = "saku.sidebar.collectionSort";
const MODES: CollectionSortMode[] = ["title", "created_at", "manual"];

function isMode(value: unknown): value is CollectionSortMode {
  return typeof value === "string" && (MODES as string[]).includes(value);
}

/** 从 localStorage 恢复；缺失 / 非法 / 损坏一律回退默认 `title` */
function loadMode(): CollectionSortMode {
  try {
    const raw = localStorage.getItem(STORAGE_KEY);
    if (isMode(raw)) return raw;
  } catch {
    /* localStorage 不可用（隐私模式等）时静默降级为内存状态 */
  }
  return "title";
}

function persist(mode: CollectionSortMode) {
  try {
    localStorage.setItem(STORAGE_KEY, mode);
  } catch {
    /* 静默降级 */
  }
}

/** 全局收藏夹排序模式（响应式；侧边栏与管理弹窗共用） */
export const collectionSortMode = ref<CollectionSortMode>(loadMode());

export function setCollectionSortMode(mode: CollectionSortMode) {
  collectionSortMode.value = mode;
  persist(mode);
}

/** 循环切换：title → created_at → manual → title */
export function cycleCollectionSortMode(): CollectionSortMode {
  const index = MODES.indexOf(collectionSortMode.value);
  const next = MODES[(index + 1) % MODES.length];
  setCollectionSortMode(next);
  return next;
}

const collator = new Intl.Collator("zh-CN", { numeric: true, sensitivity: "base" });

/** 纯函数排序：复制新数组，不原地 mutate 入参；同值按 id 升序保证确定性 */
export function sortCollections(
  list: CollectionRow[],
  mode: CollectionSortMode = collectionSortMode.value,
): CollectionRow[] {
  const rows = [...list];
  rows.sort((a, b) => {
    switch (mode) {
      case "title": {
        const cmp = collator.compare(a.name, b.name);
        return cmp !== 0 ? cmp : a.id - b.id;
      }
      case "created_at": {
        // created_at 为 rfc3339 字符串，字典序即时间序；最新在前
        const cmp = a.created_at === b.created_at ? 0 : a.created_at < b.created_at ? 1 : -1;
        return cmp !== 0 ? cmp : a.id - b.id;
      }
      case "manual":
        return a.sort_order !== b.sort_order ? a.sort_order - b.sort_order : a.id - b.id;
    }
  });
  return rows;
}

/** 排序模式的中文短文案（侧边栏按钮 title 提示 / 管理弹窗说明用） */
export function collectionSortLabel(mode: CollectionSortMode): string {
  switch (mode) {
    case "title":
      return "标题";
    case "created_at":
      return "创建时间";
    case "manual":
      return "手动";
  }
}
