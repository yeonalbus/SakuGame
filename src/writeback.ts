import { api, errorKind } from "./api";
import { askChoice } from "./confirm";

export interface StartWritebackOutcome {
  taskId: number;
  effectiveKeepCache: boolean;
}

/**
 * 启动回写/同步检测；若缓存池目录彻底丢失（`cache_dir_missing`），
 * 弹出「取消 / 重试 / 回写并清除」三选一弹窗供用户决策。
 */
export async function startWritebackWithMissingFallback(
  versionId: number,
  keepCache: boolean,
  displayName: string,
): Promise<StartWritebackOutcome | null> {
  while (true) {
    try {
      const taskId = await api.startWriteback(versionId, keepCache, false);
      return { taskId, effectiveKeepCache: keepCache };
    } catch (e) {
      if (errorKind(e) !== "cache_dir_missing") {
        throw e;
      }
      const choice = await askChoice(
        "缓存池目录已丢失",
        `未在缓存池中找到「${displayName}」的目录，无法检测游戏本体改动。\n\n` +
          "• 重试：若你已恢复或改回目录，将重新尝试定位（支持按锚点自动找回）\n" +
          "• 取消：保持当前状态不变\n" +
          "• 回写并清除：仅检测外部用户目录（UD）中的存档改动，回写后重置为未缓存状态",
        {
          cancelText: "取消",
          secondaryText: "重试",
          confirmText: "回写并清除",
          danger: true,
        },
      );
      if (choice === "cancel") return null;
      if (choice === "secondary") continue;
      const taskId = await api.startWriteback(versionId, false, true);
      return { taskId, effectiveKeepCache: false };
    }
  }
}
