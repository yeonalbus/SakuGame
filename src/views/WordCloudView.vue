<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, ref, watch } from "vue";
import catalog from "../../shared/catalog/catalog.json";
import { api } from "../api";
import type { ActiveGroupInfo, GameRow } from "../types";

const props = defineProps<{
  games: GameRow[];
}>();

const emit = defineEmits<{
  jumpTag: [tagId: string];
}>();

const DEFAULT_COLOR = "#6ca4ff";
const CORE_GROUP_COLORS: Record<string, string> = {
  玩法与机制: "#6ca4ff",
  题材与世界观: "#a78bfa",
  美术与视角: "#5fd4c2",
  氛围与叙事: "#f0b86e",
  模式与特性: "#8da4be",
};

const HEX_COLOR_RE = /^#(?:[0-9a-fA-F]{3}|[0-9a-fA-F]{4}|[0-9a-fA-F]{6}|[0-9a-fA-F]{8})$/;

function resolveColor(raw: string | null | undefined, fallback: string): string {
  const trimmed = raw?.trim();
  return trimmed && HEX_COLOR_RE.test(trimmed) ? trimmed : fallback;
}

interface CatalogTagMeta {
  id: string;
  name: string;
  source: "core" | "plugin";
  /** 全部/本体视图图例键：本体按 5 大组，插件按 pluginId 聚合 */
  summaryLegendKey: string;
  summaryLegendLabel: string;
  /** 插件视图图例键：插件展开到每个具体子分组 */
  detailLegendKey: string;
  detailLegendLabel: string;
  groupLabel: string;
  sourceBadge: string | null;
  color: string;
}

interface LegendItem {
  key: string;
  label: string;
  source: "core" | "plugin";
  color: string;
  tagCount: number;
}

interface CloudTagItem extends CatalogTagMeta {
  count: number;
}

interface PlacedBox {
  x: number;
  y: number;
  w: number;
  h: number;
  drawX: number;
  drawY: number;
  tw: number;
  size: number;
  weight: number;
  baseAlpha: number;
  tag: CloudTagItem;
}

const activeGroups = ref<ActiveGroupInfo[] | null>(null);
const scope = ref<"all" | "core" | "plugin">("all");
const topN = ref<number>(80);
const focusedLegend = ref<string | null>(null);

const stageWrapEl = ref<HTMLElement | null>(null);
const canvasEl = ref<HTMLCanvasElement | null>(null);
const hoveredTag = ref<CloudTagItem | null>(null);
const tooltipPos = ref<{ left: number; top: number }>({ left: 0, top: 0 });

let placedBoxes: PlacedBox[] = [];
let resizeObserver: ResizeObserver | null = null;

// 回退静态公开词表（仅在 getActiveCatalog 异常时使用）
const STATIC_CORE_GROUPS = (catalog as { groups?: { core?: string[] } }).groups?.core ?? [];
const STATIC_GENRES = catalog.genres as {
  id: string;
  name: string;
  category: string;
  scope: string;
  is_extra_zone: boolean;
}[];

async function loadCatalog() {
  try {
    const data = await api.getActiveCatalog();
    activeGroups.value = data.groups && data.groups.length > 0 ? data.groups : null;
  } catch {
    activeGroups.value = null;
  }
}

/** 词表索引：只收录非 extra 的内置与已启用插件标签 */
const catalogIndex = computed(() => {
  const byId = new Map<string, CatalogTagMeta>();
  const summaryOrder: Omit<LegendItem, "tagCount">[] = [];
  const summarySeen = new Set<string>();
  const detailOrder: Omit<LegendItem, "tagCount">[] = [];
  const detailSeen = new Set<string>();

  const dynamic = activeGroups.value;
  if (dynamic && dynamic.length > 0) {
    for (const group of dynamic) {
      if (group.scope === "extra") continue;
      const isPlugin = Boolean(group.pluginId);
      const source: "core" | "plugin" = isPlugin ? "plugin" : "core";
      const summaryLegendKey = isPlugin ? `plugin:${group.pluginId}` : `core:${group.label}`;
      const summaryLegendLabel = isPlugin ? group.badge || group.pluginId || group.label : group.label;
      const detailLegendKey = isPlugin
        ? `plugin-group:${group.pluginId}:${group.label}`
        : `core:${group.label}`;
      const detailLegendLabel = group.label;

      const groupColor = isPlugin
        ? resolveColor(group.color, DEFAULT_COLOR)
        : CORE_GROUP_COLORS[group.label] ?? DEFAULT_COLOR;
      const summaryColor = isPlugin
        ? resolveColor(group.pluginColor ?? group.color, DEFAULT_COLOR)
        : groupColor;

      if (!summarySeen.has(summaryLegendKey)) {
        summarySeen.add(summaryLegendKey);
        summaryOrder.push({
          key: summaryLegendKey,
          label: summaryLegendLabel,
          source,
          color: summaryColor,
        });
      }
      if (isPlugin && !detailSeen.has(detailLegendKey)) {
        detailSeen.add(detailLegendKey);
        detailOrder.push({
          key: detailLegendKey,
          label: detailLegendLabel,
          source,
          color: groupColor,
        });
      }

      for (const tag of group.tags) {
        if (byId.has(tag.id)) continue;
        byId.set(tag.id, {
          id: tag.id,
          name: tag.name,
          source,
          summaryLegendKey,
          summaryLegendLabel,
          detailLegendKey,
          detailLegendLabel,
          groupLabel: group.label,
          sourceBadge: isPlugin ? group.badge || group.pluginId || null : null,
          color: groupColor,
        });
      }
    }
    return { byId, summaryOrder, detailOrder };
  }

  for (const groupName of STATIC_CORE_GROUPS) {
    const legendKey = `core:${groupName}`;
    const color = CORE_GROUP_COLORS[groupName] ?? DEFAULT_COLOR;
    if (!summarySeen.has(legendKey)) {
      summarySeen.add(legendKey);
      summaryOrder.push({ key: legendKey, label: groupName, source: "core", color });
    }
    for (const genre of STATIC_GENRES) {
      if (genre.category !== groupName || genre.scope === "extra" || genre.is_extra_zone) continue;
      if (byId.has(genre.id)) continue;
      byId.set(genre.id, {
        id: genre.id,
        name: genre.name,
        source: "core",
        summaryLegendKey: legendKey,
        summaryLegendLabel: groupName,
        detailLegendKey: legendKey,
        detailLegendLabel: groupName,
        groupLabel: groupName,
        sourceBadge: null,
        color,
      });
    }
  }
  return { byId, summaryOrder, detailOrder };
});

/** 统计全库标签频次（只收纳 meta_tag_ids，单游戏内去重） */
const libraryStats = computed(() => {
  const { byId } = catalogIndex.value;
  const counts = new Map<string, number>();
  let coveredGames = 0;

  for (const game of props.games) {
    const ids = game.meta_tag_ids;
    if (!ids || ids.length === 0) continue;
    let hitGame = false;
    const seenInGame = new Set<string>();
    for (const id of ids) {
      if (seenInGame.has(id) || !byId.has(id)) continue;
      seenInGame.add(id);
      counts.set(id, (counts.get(id) ?? 0) + 1);
      hitGame = true;
    }
    if (hitGame) coveredGames += 1;
  }

  const allTags: CloudTagItem[] = [];
  for (const [id, count] of counts.entries()) {
    const meta = byId.get(id);
    if (!meta) continue;
    allTags.push({ ...meta, count });
  }
  allTags.sort((a, b) => b.count - a.count || a.name.localeCompare(b.name, "zh-Hans-CN"));

  return {
    allTags,
    coveredGames,
    totalGames: props.games.length,
    hasPluginTags: allTags.some((t) => t.source === "plugin"),
  };
});

const visibleTags = computed(() => {
  const filtered = libraryStats.value.allTags.filter(
    (t) => scope.value === "all" || t.source === scope.value,
  );
  if (topN.value <= 0) return filtered;
  return filtered.slice(0, topN.value);
});

function tagLegendKey(tag: CatalogTagMeta): string {
  return scope.value === "plugin" ? tag.detailLegendKey : tag.summaryLegendKey;
}

const legendItems = computed<LegendItem[]>(() => {
  const { summaryOrder, detailOrder } = catalogIndex.value;
  const order = scope.value === "plugin" ? detailOrder : summaryOrder;
  const tagCountsByLegend = new Map<string, number>();
  for (const t of visibleTags.value) {
    const k = tagLegendKey(t);
    tagCountsByLegend.set(k, (tagCountsByLegend.get(k) ?? 0) + 1);
  }
  return order
    .filter((item) => (tagCountsByLegend.get(item.key) ?? 0) > 0)
    .map((item) => ({
      ...item,
      tagCount: tagCountsByLegend.get(item.key) ?? 0,
    }));
});

function hashStr(str: string): number {
  let h = 2166136261;
  for (let i = 0; i < str.length; i++) {
    h ^= str.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  return (h >>> 0) / 4294967295;
}

function computeWeightRatio(count: number, minC: number, maxC: number): number {
  if (maxC === minC) return 0.5;
  return (Math.log(count + 1) - Math.log(minC + 1)) / (Math.log(maxC + 1) - Math.log(minC + 1));
}

function layoutAndDraw() {
  const wrap = stageWrapEl.value;
  const canvas = canvasEl.value;
  if (!wrap || !canvas) return;

  const rect = wrap.getBoundingClientRect();
  const W = Math.max(320, Math.floor(rect.width));
  const H = Math.max(280, Math.floor(rect.height));
  const dpr = window.devicePixelRatio || 1;
  canvas.width = W * dpr;
  canvas.height = H * dpr;
  canvas.style.width = `${W}px`;
  canvas.style.height = `${H}px`;

  const ctx = canvas.getContext("2d");
  if (!ctx) return;

  const tags = visibleTags.value;
  if (tags.length === 0) {
    placedBoxes = [];
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, W, H);
    return;
  }

  const minC = tags[tags.length - 1].count;
  const maxC = tags[0].count;
  const cx = W / 2;
  const cy = H / 2;
  const aspect = Math.max(1.5, Math.min(2.15, (W / H) * 0.92));
  const padX = 4;
  const padY = 2.5;
  const fontFamily = '"Microsoft YaHei", "Segoe UI", system-ui, sans-serif';

  placedBoxes = [];
  for (const tag of tags) {
    const ratio = computeWeightRatio(tag.count, minC, maxC);
    const size = Math.round(13 + ratio * (36 - 13));
    const weight = size >= 19 ? 700 : 600;
    const baseAlpha = 0.58 + ratio * 0.42;

    ctx.font = `${weight} ${size}px ${fontFamily}`;
    const tw = ctx.measureText(tag.name).width;
    const th = size * 1.12;

    let placed: PlacedBox | null = null;
    const startAngle = hashStr(tag.id) * Math.PI * 2;
    const maxSteps = 2600;

    for (let step = 0; step < maxSteps; step++) {
      const angle = startAngle + step * 0.19;
      const r = 1.35 * Math.sqrt(step) * 2.35;
      const x = cx + Math.cos(angle) * r * aspect - tw / 2;
      const y = cy + Math.sin(angle) * r - th / 2;

      if (x < 14 || y < 12 || x + tw > W - 14 || y + th > H - 12) continue;

      const box = {
        x: x - padX,
        y: y - padY,
        w: tw + padX * 2,
        h: th + padY * 2,
      };

      let hit = false;
      for (let i = 0; i < placedBoxes.length; i++) {
        const b = placedBoxes[i];
        if (
          box.x < b.x + b.w &&
          box.x + box.w > b.x &&
          box.y < b.y + b.h &&
          box.y + box.h > b.y
        ) {
          hit = true;
          break;
        }
      }

      if (!hit) {
        placed = {
          ...box,
          drawX: x,
          drawY: y + size * 0.88,
          tw,
          size,
          weight,
          baseAlpha,
          tag,
        };
        break;
      }
    }
    if (placed) placedBoxes.push(placed);
  }

  paintCanvas();
}

function paintCanvas() {
  const wrap = stageWrapEl.value;
  const canvas = canvasEl.value;
  if (!wrap || !canvas) return;

  const rect = wrap.getBoundingClientRect();
  const W = Math.max(320, Math.floor(rect.width));
  const H = Math.max(280, Math.floor(rect.height));
  const dpr = window.devicePixelRatio || 1;
  const ctx = canvas.getContext("2d");
  if (!ctx) return;

  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, W, H);

  const fontFamily = '"Microsoft YaHei", "Segoe UI", system-ui, sans-serif';
  const focus = focusedLegend.value;
  const hovered = hoveredTag.value;

  for (const item of placedBoxes) {
    const isHover = hovered !== null && hovered.id === item.tag.id;
    const matchesFocus = !focus || tagLegendKey(item.tag) === focus;

    let alpha = item.baseAlpha;
    if (focus) {
      alpha = matchesFocus ? 1 : 0.15;
    }
    if (hovered) {
      alpha = isHover ? 1 : matchesFocus ? 0.25 : 0.1;
    }

    ctx.save();
    ctx.font = `${item.weight} ${item.size}px ${fontFamily}`;
    ctx.fillStyle = item.tag.color;
    ctx.globalAlpha = alpha;
    ctx.fillText(item.tag.name, item.drawX, item.drawY);

    if (isHover) {
      ctx.strokeStyle = item.tag.color;
      ctx.lineWidth = 1.6;
      ctx.beginPath();
      ctx.moveTo(item.drawX, item.drawY + 3);
      ctx.lineTo(item.drawX + item.tw, item.drawY + 3);
      ctx.stroke();
    }
    ctx.restore();
  }
}

function onCanvasMouseMove(e: MouseEvent) {
  const canvas = canvasEl.value;
  const wrap = stageWrapEl.value;
  if (!canvas || !wrap) return;

  const rect = canvas.getBoundingClientRect();
  const mx = e.clientX - rect.left;
  const my = e.clientY - rect.top;
  const hit =
    placedBoxes.find((b) => mx >= b.x && mx <= b.x + b.w && my >= b.y && my <= b.y + b.h) ?? null;

  const nextTag = hit?.tag ?? null;
  if (nextTag?.id !== hoveredTag.value?.id) {
    hoveredTag.value = nextTag;
    paintCanvas();
  }

  if (nextTag) {
    const wrapRect = wrap.getBoundingClientRect();
    let left = e.clientX - wrapRect.left + 14;
    let top = e.clientY - wrapRect.top - 52;
    if (left + 190 > wrapRect.width - 10) left = Math.max(10, wrapRect.width - 200);
    if (top < 10) top = e.clientY - wrapRect.top + 16;
    tooltipPos.value = { left, top };
  }
}

function onCanvasMouseLeave() {
  if (hoveredTag.value !== null) {
    hoveredTag.value = null;
    paintCanvas();
  }
}

function onCanvasClick() {
  if (hoveredTag.value) {
    emit("jumpTag", hoveredTag.value.id);
  }
}

function toggleLegend(key: string) {
  focusedLegend.value = focusedLegend.value === key ? null : key;
  paintCanvas();
}

const tooltipPercent = computed(() => {
  const tag = hoveredTag.value;
  const total = libraryStats.value.totalGames;
  if (!tag || total <= 0) return "0.0";
  return ((tag.count / total) * 100).toFixed(1);
});

watch(
  () => [libraryStats.value.hasPluginTags],
  ([hasPlugin]) => {
    if (!hasPlugin && scope.value === "plugin") {
      scope.value = "all";
    }
  },
);

watch(scope, () => {
  focusedLegend.value = null;
});

watch(visibleTags, async () => {
  if (
    focusedLegend.value &&
    !legendItems.value.some((item) => item.key === focusedLegend.value)
  ) {
    focusedLegend.value = null;
  }
  hoveredTag.value = null;
  await nextTick();
  layoutAndDraw();
});

onMounted(async () => {
  await loadCatalog();
  await nextTick();
  layoutAndDraw();

  if (stageWrapEl.value && typeof ResizeObserver !== "undefined") {
    resizeObserver = new ResizeObserver(() => {
      layoutAndDraw();
    });
    resizeObserver.observe(stageWrapEl.value);
  }
});

onUnmounted(() => {
  resizeObserver?.disconnect();
  resizeObserver = null;
});
</script>

<template>
  <div class="wordcloud-view">
    <div class="wc-header">
      <div class="wc-title-group">
        <h2 class="wc-title">标签词云</h2>
        <span class="wc-summary">
          共 {{ libraryStats.allTags.length }} 个标签 · 覆盖 {{ libraryStats.coveredGames }} /
          {{ libraryStats.totalGames }} 部库藏
        </span>
      </div>

      <div class="wc-controls">
        <div v-if="libraryStats.hasPluginTags" class="wc-segmented">
          <button
            type="button"
            class="wc-seg-btn"
            :class="{ active: scope === 'all' }"
            @click="scope = 'all'"
          >
            全部
          </button>
          <button
            type="button"
            class="wc-seg-btn"
            :class="{ active: scope === 'core' }"
            @click="scope = 'core'"
          >
            本体
          </button>
          <button
            type="button"
            class="wc-seg-btn"
            :class="{ active: scope === 'plugin' }"
            @click="scope = 'plugin'"
          >
            插件
          </button>
        </div>

        <label class="wc-top-label">
          <span>显示</span>
          <select v-model.number="topN" class="wc-top-select">
            <option :value="40">Top 40</option>
            <option :value="80">Top 80</option>
            <option :value="120">Top 120</option>
            <option :value="0">全部 ({{ libraryStats.allTags.length }})</option>
          </select>
        </label>
      </div>
    </div>

    <div v-if="libraryStats.allTags.length === 0" class="empty-box">
      <div class="big">库内暂无标签数据</div>
      <div class="desc">为游戏档案获取在线元数据或手动编辑标签后，这里会生成库藏标签词云</div>
    </div>

    <template v-else>
      <div ref="stageWrapEl" class="wc-stage">
        <canvas
          ref="canvasEl"
          class="wc-canvas"
          :style="{ cursor: hoveredTag ? 'pointer' : 'default' }"
          @mousemove="onCanvasMouseMove"
          @mouseleave="onCanvasMouseLeave"
          @click="onCanvasClick"
        />

        <div
          v-if="hoveredTag"
          class="wc-tooltip"
          :style="{ left: `${tooltipPos.left}px`, top: `${tooltipPos.top}px` }"
        >
          <div class="wc-tt-title">#{{ hoveredTag.name }}</div>
          <div class="wc-tt-sub">
            {{ hoveredTag.groupLabel }}
            <template v-if="hoveredTag.source === 'plugin' && hoveredTag.sourceBadge">
              · {{ hoveredTag.sourceBadge }}
            </template>
            · {{ hoveredTag.count }} 部 ({{ tooltipPercent }}%)
          </div>
        </div>
      </div>

      <div class="wc-footer">
        <div class="wc-legend">
          <button
            v-for="item in legendItems"
            :key="item.key"
            type="button"
            class="wc-legend-btn"
            :class="{
              active: focusedLegend === item.key,
              dimmed: focusedLegend !== null && focusedLegend !== item.key,
            }"
            @click="toggleLegend(item.key)"
          >
            <span class="wc-legend-dot" :style="{ background: item.color }" />
            <span>{{ item.label }}</span>
            <span v-if="item.source === 'plugin'" class="wc-legend-badge">插件</span>
          </button>
        </div>

        <div class="wc-hint">悬停看占比 · 点击标签直达主页筛选 · 点击图例可聚焦</div>
      </div>
    </template>
  </div>
</template>

<style scoped>
.wordcloud-view {
  display: flex;
  flex-direction: column;
  gap: 14px;
  height: 100%;
  min-height: 460px;
}

.wc-header {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding-bottom: 12px;
  border-bottom: 1px solid var(--border);
}

.wc-title-group {
  display: flex;
  align-items: baseline;
  gap: 12px;
  flex-wrap: wrap;
}

.wc-title {
  margin: 0;
  font-size: 18px;
  font-weight: 600;
  color: var(--text);
}

.wc-summary {
  font-size: 12px;
  color: var(--text-dim);
  font-variant-numeric: tabular-nums;
}

.wc-controls {
  display: flex;
  align-items: center;
  gap: 10px;
}

.wc-segmented {
  display: inline-flex;
  align-items: center;
  padding: 2px;
  border-radius: 8px;
  background: var(--bg-elev);
  border: 1px solid var(--border);
}

.wc-seg-btn {
  padding: 4px 10px;
  border: none;
  border-radius: 6px;
  background: transparent;
  color: var(--text-dim);
  font-size: 12px;
}

.wc-seg-btn:hover:not(:disabled) {
  background: transparent;
  color: var(--text);
}

.wc-seg-btn.active {
  background: var(--accent);
  color: #fff;
}

.wc-top-label {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  font-size: 12px;
  color: var(--text-dim);
}

.wc-top-select {
  padding: 5px 8px;
  border-radius: 8px;
  border: 1px solid var(--border);
  background: var(--bg-elev);
  color: var(--text);
  font-size: 12px;
  outline: none;
  cursor: pointer;
}

.wc-top-select:focus {
  border-color: var(--accent-dim);
}

.wc-stage {
  position: relative;
  flex: 1;
  min-height: 380px;
  border-radius: 12px;
  border: 1px solid var(--border);
  background: var(--bg);
  overflow: hidden;
}

.wc-canvas {
  display: block;
  width: 100%;
  height: 100%;
}

.wc-tooltip {
  position: absolute;
  z-index: 10;
  pointer-events: none;
  padding: 6px 10px;
  border-radius: 8px;
  border: 1px solid var(--border);
  background: rgba(20, 22, 26, 0.96);
  box-shadow: 0 8px 20px rgba(0, 0, 0, 0.45);
  white-space: nowrap;
}

.wc-tt-title {
  font-size: 12px;
  font-weight: 600;
  color: var(--text);
}

.wc-tt-sub {
  margin-top: 2px;
  font-size: 11px;
  color: var(--text-dim);
  font-variant-numeric: tabular-nums;
}

.wc-footer {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
}

.wc-legend {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 6px;
}

.wc-legend-btn {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  padding: 4px 8px;
  border-radius: 6px;
  border: 1px solid transparent;
  background: transparent;
  font-size: 12px;
  color: var(--text-dim);
  transition: opacity 0.15s, border-color 0.15s, background 0.15s;
}

.wc-legend-btn:hover:not(:disabled) {
  border-color: var(--border);
  background: var(--bg-elev);
  color: var(--text);
}

.wc-legend-btn.active {
  border-color: var(--accent-dim);
  background: var(--bg-elev);
  color: var(--text);
}

.wc-legend-btn.dimmed {
  opacity: 0.45;
}

.wc-legend-dot {
  width: 8px;
  height: 8px;
  border-radius: 50%;
  flex-shrink: 0;
}

.wc-legend-badge {
  padding: 0 4px;
  border-radius: 4px;
  background: var(--bg-elev);
  border: 1px solid var(--border);
  font-size: 10px;
  color: var(--text-faint);
}

.wc-hint {
  font-size: 12px;
  color: var(--text-faint);
}
</style>
