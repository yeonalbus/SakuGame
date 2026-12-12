/**
 * v0.6.0：侧栏置顶收藏夹的唯一定义。
 *
 * 侧栏展示（`Sidebar.vue`）与详情页高亮判定（`App.vue`）必须使用同一套
 * `pinned` 过滤 + `sort_order, id` 排序 + 前 5 截断规则，否则第 6 个置顶收藏夹
 * 会出现「侧栏没有节点、高亮却指向它」的错位。
 */
import type { CollectionRow } from "./types";

/** 侧栏置顶收藏夹展示上限 */
export const COLLECTION_PIN_LIMIT = 5;

/** 侧栏实际展示的置顶收藏夹（按 sort_order、id 升序，最多 5 个） */
export function pinnedCollectionsOf(collections: CollectionRow[]): CollectionRow[] {
  return collections
    .filter((c) => c.pinned)
    .sort((a, b) => a.sort_order - b.sort_order || a.id - b.id)
    .slice(0, COLLECTION_PIN_LIMIT);
}

/** 某收藏夹是否在侧栏置顶列表中展示 */
export function isPinnedInSidebar(collections: CollectionRow[], id: number): boolean {
  return pinnedCollectionsOf(collections).some((c) => c.id === id);
}
