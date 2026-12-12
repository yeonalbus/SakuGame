/**
 * v0.6.0：列表页滚动位置与「单步下钻返回」记忆。
 *
 * 容器架构（已核实 styles.css）：
 * - `main`：`App.vue` 的 `<main class="main">`，负责「搬运页」与「详情页」滚动；
 * - `home`：`HomeView.vue` 的 `.home-scroll`（主页各 scope）；
 * - `wall`：`CollectionWallView.vue` 的 `.wall-scroll`（全部收藏书架墙）。
 *
 * 记忆只保留单槽：下钻前写来源，目标列表页挂载时消费一次即清空，
 * 因此「列表 → 子页 → 返回」只回退一步，跨多层不保留外层位置。
 */
import type { HomeScope } from "./types";

export type ScrollContainerKind = "main" | "home" | "wall";

export interface DrillReturnState {
  /** 下钻来源列表页 key（home:* / collections / transfer） */
  fromKey: string;
  /** 进入子页前的 scrollTop */
  scrollTop: number;
  /** 搬运页专用：进入详情前的 tab */
  transferTab?: string;
}

const containers = new Map<ScrollContainerKind, HTMLElement>();
let pendingReturn: DrillReturnState | null = null;

/** 主页范围的稳定 key（只产出 `home:*`；`collections` / `transfer` 由调用方直接传字符串） */
export function homeScopeKey(scope: HomeScope): string {
  if (scope.kind === "repo") return `home:repo:${scope.repoId}`;
  if (scope.kind === "collection") return `home:collection:${scope.collectionId}`;
  return `home:${scope.kind}`;
}

/** 容器挂载时注册，卸载时传 `null` 注销 */
export function registerScrollContainer(
  kind: ScrollContainerKind,
  el: HTMLElement | null,
): void {
  if (el) containers.set(kind, el);
  else containers.delete(kind);
}

/** 安全设置已注册容器的 scrollTop（容器未注册时静默忽略） */
export function setContainerScrollTop(kind: ScrollContainerKind, top = 0): void {
  const el = containers.get(kind);
  if (el) el.scrollTop = top;
}

/** 下钻前记录来源页与当前滚动位置 */
export function saveDrillOrigin(
  fromKey: string,
  containerKind: ScrollContainerKind,
  transferTab?: string,
): void {
  pendingReturn = {
    fromKey,
    scrollTop: containers.get(containerKind)?.scrollTop ?? 0,
    transferTab,
  };
}

/**
 * 列表页挂载恢复时调用：
 * - 命中 `currentKey`：取出并清空后返回记录（「列表 → 子页 → 返回」只回退一步）；
 * - 未命中：**保留**挂起记录并返回 `null`。
 *
 * 未命中必须保留：收藏夹页（`home:collection:*`）本身也是列表页，若它把
 * 「全部收藏」的返回记录吃掉，「全部收藏 → 收藏夹 → 侧栏全部收藏」就永远无法恢复。
 * 平级切换该丢弃记忆的清理由 `App.vue` 的导航层（`prepareListEntry` / `selectScope`）统一负责。
 */
export function consumeDrillReturn(currentKey: string): DrillReturnState | null {
  const state = pendingReturn;
  if (!state || state.fromKey !== currentKey) return null;
  pendingReturn = null;
  return state;
}

/** 挂起的返回来源（供 App.vue 判断是否命中返回） */
export function peekPendingReturnKey(): string | null {
  return pendingReturn?.fromKey ?? null;
}

/** 丢弃挂起的返回记录（侧栏平级切换 / 直达筛选） */
export function clearScrollMemory(): void {
  pendingReturn = null;
}
