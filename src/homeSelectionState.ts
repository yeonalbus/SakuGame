/**
 * v0.5.0：主页多选的模块级状态。
 *
 * 生命周期口径（2026-12-11 拍板）：
 *   - 切换筛选条件 / 搜索词：**保留已选累积**（方便跨条件分批选出后统一加入）；
 *   - 「全选当前」为**并集追加**，不清空既有跨条件累积，重复点击幂等；
 *   - 退出多选、切换侧边栏范围（HomeScope）、离开主页视图：清空并退出。
 */
import { computed, ref } from "vue";

/** 多选模式开关（工具栏按钮切换） */
export const selectionMode = ref(false);

/** 已选游戏 id 列表（跨筛选条件累积；退出多选 / 切换范围时清空） */
export const selectedGameIds = ref<number[]>([]);

/** 选中集合（O(1) 判定，供 GameCard 逐卡读取） */
export const selectedIdSet = computed(() => new Set(selectedGameIds.value));

export function isGameSelected(id: number): boolean {
  return selectedIdSet.value.has(id);
}

export function enterSelectionMode() {
  selectionMode.value = true;
}

/** 退出多选并清空已选 */
export function exitSelectionMode() {
  selectionMode.value = false;
  selectedGameIds.value = [];
}

export function toggleGameSelection(id: number) {
  const current = selectedGameIds.value;
  selectedGameIds.value = current.includes(id)
    ? current.filter((item) => item !== id)
    : [...current, id];
}

/** 全选当前可见：并集追加（已选保留，新 id 去重并入，重复点击幂等） */
export function selectAllVisible(ids: readonly number[]) {
  const merged = new Set(selectedGameIds.value);
  for (const id of ids) merged.add(id);
  selectedGameIds.value = [...merged];
}

/** 仅清空已选，不退出多选模式 */
export function clearSelection() {
  selectedGameIds.value = [];
}
