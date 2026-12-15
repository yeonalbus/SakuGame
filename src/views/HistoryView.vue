<script setup lang="ts">
import { computed } from "vue";
import GameCard from "../components/GameCard.vue";
import { askConfirm } from "../confirm";
import type { GameRow } from "../types";
import {
  VIEW_HISTORY_LIMIT,
  clearViewHistory,
  removeViewHistory,
  viewHistory,
} from "../viewHistoryState";

const props = defineProps<{
  games: GameRow[];
  loading: boolean;
}>();

const emit = defineEmits<{
  open: [id: number];
  toast: [text: string, error?: boolean];
}>();

interface ResolvedHistoryItem {
  game: GameRow;
  viewedAt: number;
  timeText: string;
}

interface HistoryGroup {
  key: string;
  label: string;
  items: ResolvedHistoryItem[];
}

const gameById = computed(() => {
  const map = new Map<number, GameRow>();
  for (const g of props.games) {
    map.set(g.id, g);
  }
  return map;
});

function pad2(n: number): string {
  return String(n).padStart(2, "0");
}

function formatShortTime(ts: number, bucket: "today" | "yesterday" | "week" | "older"): string {
  const d = new Date(ts);
  const hhmm = `${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
  if (bucket === "today") return hhmm;
  if (bucket === "yesterday") return `昨天 ${hhmm}`;
  return `${pad2(d.getMonth() + 1)}-${pad2(d.getDate())} ${hhmm}`;
}

const groups = computed<HistoryGroup[]>(() => {
  const now = new Date();
  const todayStart = new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime();
  const yesterdayStart = todayStart - 86_400_000;
  const weekStart = todayStart - 6 * 86_400_000;

  const buckets: Record<"today" | "yesterday" | "week" | "older", ResolvedHistoryItem[]> = {
    today: [],
    yesterday: [],
    week: [],
    older: [],
  };

  const map = gameById.value;
  for (const entry of viewHistory.value) {
    const game = map.get(entry.gameId);
    if (!game) continue;
    let bucket: "today" | "yesterday" | "week" | "older";
    if (entry.viewedAt >= todayStart) bucket = "today";
    else if (entry.viewedAt >= yesterdayStart) bucket = "yesterday";
    else if (entry.viewedAt >= weekStart) bucket = "week";
    else bucket = "older";

    buckets[bucket].push({
      game,
      viewedAt: entry.viewedAt,
      timeText: formatShortTime(entry.viewedAt, bucket),
    });
  }

  const defs: { key: keyof typeof buckets; label: string }[] = [
    { key: "today", label: "今天" },
    { key: "yesterday", label: "昨天" },
    { key: "week", label: "近 7 天" },
    { key: "older", label: "更早" },
  ];

  return defs
    .filter((d) => buckets[d.key].length > 0)
    .map((d) => ({
      key: d.key,
      label: d.label,
      items: buckets[d.key],
    }));
});

const totalCount = computed(() =>
  groups.value.reduce((sum, group) => sum + group.items.length, 0),
);

function onRemoveOne(gameId: number) {
  removeViewHistory(gameId);
}

async function onClearAll() {
  if (viewHistory.value.length === 0) return;
  const ok = await askConfirm(
    "清空浏览历史",
    `确定清空全部 ${totalCount.value} 条浏览记录吗？此操作仅清除本地浏览历史，不会影响游戏档案。`,
    { confirmText: "清空", danger: true },
  );
  if (!ok) return;
  clearViewHistory();
  emit("toast", "已清空浏览历史");
}
</script>

<template>
  <div class="history-view">
    <div class="history-header">
      <div class="history-title-row">
        <h2 class="history-title">浏览历史</h2>
        <span class="history-count-pill">已记录 {{ totalCount }} / {{ VIEW_HISTORY_LIMIT }}</span>
      </div>

      <button
        type="button"
        class="history-clear-btn"
        :disabled="totalCount === 0"
        @click="onClearAll"
      >
        清空历史
      </button>
    </div>

    <div v-if="loading" class="empty">加载中…</div>
    <div v-else-if="totalCount === 0" class="empty-box">
      <div class="big">暂无浏览历史</div>
      <div class="desc">打开任意游戏详情页后，这里会自动记录最近 {{ VIEW_HISTORY_LIMIT }} 条浏览历史</div>
    </div>

    <div v-else class="history-groups">
      <section v-for="group in groups" :key="group.key" class="history-group">
        <div class="history-group-head">
          <span class="history-group-label">{{ group.label }}</span>
          <span class="history-group-count">{{ group.items.length }}</span>
        </div>

        <div class="grid">
          <div v-for="item in group.items" :key="item.game.id" class="history-card-wrap">
            <div class="history-meta-row">
              <span class="history-time" :title="new Date(item.viewedAt).toLocaleString()">
                {{ item.timeText }}
              </span>
              <button
                type="button"
                class="history-remove-btn"
                title="从历史中移除"
                @click.stop="onRemoveOne(item.game.id)"
              >
                ×
              </button>
            </div>
            <GameCard :game="item.game" @open="(id) => emit('open', id)" />
          </div>
        </div>
      </section>
    </div>
  </div>
</template>

<style scoped>
.history-view {
  display: flex;
  flex-direction: column;
  gap: 18px;
}

.history-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding-bottom: 12px;
  border-bottom: 1px solid var(--border);
}

.history-title-row {
  display: flex;
  align-items: center;
  gap: 10px;
}

.history-title {
  margin: 0;
  font-size: 18px;
  font-weight: 600;
  color: var(--text);
}

.history-count-pill {
  padding: 2px 9px;
  border-radius: 999px;
  background: var(--bg-elev);
  border: 1px solid var(--border);
  font-size: 12px;
  color: var(--text-dim);
  font-variant-numeric: tabular-nums;
}

.history-clear-btn {
  padding: 6px 12px;
  font-size: 12px;
  color: var(--text-dim);
}

.history-clear-btn:hover:not(:disabled) {
  color: var(--danger);
  border-color: rgba(224, 92, 92, 0.45);
}

.history-groups {
  display: flex;
  flex-direction: column;
  gap: 24px;
}

.history-group {
  display: flex;
  flex-direction: column;
  gap: 12px;
}

.history-group-head {
  display: flex;
  align-items: center;
  gap: 8px;
}

.history-group-label {
  font-size: 13px;
  font-weight: 600;
  color: var(--text);
}

.history-group-count {
  padding: 1px 7px;
  border-radius: 999px;
  background: var(--bg-elev);
  border: 1px solid var(--border);
  font-size: 11px;
  color: var(--text-dim);
  font-variant-numeric: tabular-nums;
}

.history-card-wrap {
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.history-meta-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 0 2px;
  min-height: 20px;
}

.history-time {
  font-size: 11px;
  color: var(--text-faint);
  font-variant-numeric: tabular-nums;
}

.history-remove-btn {
  width: 20px;
  height: 20px;
  padding: 0;
  border: none;
  border-radius: 999px;
  background: transparent;
  color: var(--text-faint);
  font-size: 14px;
  line-height: 1;
  opacity: 0;
  transition: opacity 0.15s, background 0.15s, color 0.15s;
}

.history-card-wrap:hover .history-remove-btn,
.history-remove-btn:focus-visible {
  opacity: 1;
}

.history-remove-btn:hover:not(:disabled) {
  background: var(--bg-hover);
  color: var(--text);
}
</style>
