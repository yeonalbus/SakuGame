<script setup lang="ts">
import { ref, computed, onMounted, onUpdated, onUnmounted, watch } from "vue";
import { convertFileSrc } from "@tauri-apps/api/core";
import type { GameRow } from "../types";

const props = defineProps<{
  game: GameRow;
  /** v0.5.0：多选模式（显示复选框，点击卡片切换选中而非进入详情） */
  selectable?: boolean;
  /** v0.5.0：当前是否已选中 */
  selected?: boolean;
}>();
const emit = defineEmits<{
  open: [id: number];
  toggleSelect: [id: number];
  /** v0.6.0 v3：快捷下载元数据（未获取档案的封面右下角按钮） */
  downloadMeta: [id: number];
  /** 主页卡片右键菜单 */
  contextmenu: [game: GameRow, ev: MouseEvent];
}>();

const tagsBoxEl = ref<HTMLElement | null>(null);
const imgFailed = ref(false);

const missing = computed(() => props.game.status === "missing");
const badge = computed(() => (props.game.game_code ? props.game.game_code : null));
const tags = computed(() => props.game.meta_tags ?? []);
const isUserRating = computed(
  () => props.game.user_rating !== null && props.game.user_rating !== undefined,
);
const effectiveRating = computed<number | null>(
  () => props.game.user_rating ?? props.game.meta_rating ?? null,
);
const ratingText = computed(() => {
  const r = effectiveRating.value;
  return r === null ? "0 分" : r.toFixed(2);
});
const hasRating = computed(() => effectiveRating.value !== null);
const ratingTooltip = computed(() => {
  const u = props.game.user_rating;
  const c = props.game.meta_rating;
  if (u !== null && u !== undefined) {
    return c !== null && c !== undefined
      ? `用户评分 ${u.toFixed(2)}（社区评分 ${c.toFixed(2)}）`
      : `用户评分 ${u.toFixed(2)}`;
  }
  if (c !== null && c !== undefined) return `社区评分 ${c.toFixed(2)}`;
  return "暂无评分";
});

const coverSrc = computed(() => {
  const path = props.game.meta_cover_path || props.game.cover_path;
  if (!path || imgFailed.value) return null;
  const base = convertFileSrc(path);
  return props.game.updated_at
    ? `${base}?v=${encodeURIComponent(props.game.updated_at)}`
    : base;
});

watch(
  () => [props.game.cover_path, props.game.meta_cover_path, props.game.updated_at],
  () => {
    imgFailed.value = false;
  },
);

/** 按真实容器宽度智能计算 2 行可容纳的 Tag 数量，并按获取顺序截断 */
function fitTags() {
  const box = tagsBoxEl.value;
  if (!box) return;
  const children = Array.from(box.children) as HTMLElement[];
  children.forEach((el) => {
    el.style.display = "";
  });
  if (tags.value.length === 0) return;

  const maxBottom = box.getBoundingClientRect().top + 48; // 2 行总高 22*2 + 4
  let hiding = false;
  for (const el of children) {
    if (hiding) {
      el.style.display = "none";
      continue;
    }
    const rect = el.getBoundingClientRect();
    if (rect.bottom > maxBottom + 1) {
      el.style.display = "none";
      hiding = true;
    }
  }
}

let resizeObserver: ResizeObserver | null = null;

onMounted(() => {
  fitTags();
  if (tagsBoxEl.value && typeof ResizeObserver !== "undefined") {
    resizeObserver = new ResizeObserver(() => fitTags());
    resizeObserver.observe(tagsBoxEl.value);
  }
});
onUpdated(fitTags);
onUnmounted(() => {
  resizeObserver?.disconnect();
});

function open() {
  if (props.selectable) {
    emit("toggleSelect", props.game.id);
    return;
  }
  if (missing.value) return;
  emit("open", props.game.id);
}
</script>

<template>
  <article
    class="card"
    :class="{ missing, selected: selectable && selected, selectable }"
    :title="missing ? '缺失：仓库中已找不到该游戏' : game.display_name"
    @click="open"
    @contextmenu.prevent="(e) => emit('contextmenu', game, e)"
  >
    <div class="cover">
      <img v-if="coverSrc" :src="coverSrc" alt="" @error="imgFailed = true" />
      <div v-else class="placeholder">{{ game.display_name }}</div>
      <span v-if="selectable" class="card-select-box" :class="{ on: selected }">
        <svg v-if="selected" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="3">
          <path d="m5 12 5 5 9-10" />
        </svg>
      </span>
      <span v-if="game.version_count > 1" class="version-badge">{{ game.version_count }} 版本</span>
      <span v-if="missing" class="missing-badge">路径缺失</span>
      <!-- v0.6.0 v3：未获取档案的快捷下载入口（多选模式 / 缺失档案隐藏；点击不冒泡到卡片） -->
      <button
        v-if="!game.meta_fetched && !selectable && !missing"
        type="button"
        class="card-meta-dl-btn"
        title="下载元数据"
        @click.stop="emit('downloadMeta', game.id)"
      >
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
          <path d="M12 3v11" />
          <path d="m7 9 5 5 5-5" />
          <path d="M4 19h16" />
        </svg>
      </button>
    </div>

    <div class="card-body">
      <div class="card-title-box">
        <span class="card-code-pill" :class="{ 'is-empty': !badge }">{{ badge || "暂无" }}</span>
        <span>{{ game.display_name }}</span>
      </div>

      <div ref="tagsBoxEl" class="card-tags-box">
        <span v-if="tags.length === 0" class="card-tag-pill is-empty">暂无</span>
        <span v-for="(t, i) in tags" v-else :key="i" class="card-tag-pill">{{ t }}</span>
      </div>

      <div class="card-rating-row">
        <span
          class="card-rating-score"
          :class="{ zero: !hasRating, 'is-user': isUserRating }"
          :title="ratingTooltip"
        >
          <span>★</span>
          <span>{{ ratingText }}</span>
        </span>
        <!-- v0.7.0：本机 SSD 与 HDD 缓存池角标互斥，绝不混用 -->
        <span
          v-if="game.repo_storage_type === 'ssd'"
          class="tag ok"
          title="本机 SSD：原地直玩，不占用缓存池"
        >
          本机
        </span>
        <span
          v-else-if="game.has_cached_version"
          class="tag"
          title="已缓存到 HDD 缓存池"
        >
          缓存
        </span>
      </div>
    </div>
  </article>
</template>
