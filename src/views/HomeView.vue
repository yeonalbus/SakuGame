<script setup lang="ts">
import { computed } from "vue";
import GameCard from "../components/GameCard.vue";
import type { GameRow, HomeScope, RepositoryRow } from "../types";

const props = defineProps<{
  /** 全库档案（由 App.vue 统一拉取，这里不再自行查库） */
  games: GameRow[];
  /** 次级筛选范围：全部 / 缓存 / 指定仓库 */
  scope: HomeScope;
  /** 仓库列表（范围文案用；Phase 3 起也用于仓库/筛选选项） */
  repositories?: RepositoryRow[];
  /** 全库档案是否仍在加载 */
  loading?: boolean;
}>();

const emit = defineEmits<{ open: [id: number]; toast: [text: string, error?: boolean] }>();

/** 次级范围过滤：只决定「最终呈现范围」，不参与首级筛选 */
const scopedGames = computed(() => {
  const scope = props.scope;
  if (scope.kind === "all") return props.games;
  if (scope.kind === "cache") return props.games.filter((g) => g.has_cached_version);
  return props.games.filter((g) => g.repository_id === scope.repoId);
});

/** 当前范围文案（空态提示用） */
const scopeLabel = computed(() => {
  const scope = props.scope;
  if (scope.kind === "all") return "全部";
  if (scope.kind === "cache") return "缓存";
  const repo = props.repositories?.find((r) => r.id === scope.repoId);
  return repo?.name ?? "仓库";
});
</script>

<template>
  <div class="empty" v-if="loading">加载中…</div>
  <div class="empty" v-else-if="games.length === 0">
    还没有游戏档案<br /><span class="faint">到「设置 → 仓库管理」添加仓库路径并扫描</span>
  </div>
  <div class="empty" v-else-if="scopedGames.length === 0">
    <template v-if="scope.kind === 'cache'">
      「缓存」范围暂无内容<br /><span class="faint"
        >把仓库中的版本搬运到缓存池后，这里会显示对应档案</span
      >
    </template>
    <template v-else>
      「{{ scopeLabel }}」下还没有档案<br /><span class="faint"
        >换一个范围，或到「设置 → 仓库管理」扫描该仓库</span
      >
    </template>
  </div>
  <div class="grid" v-else>
    <GameCard v-for="g in scopedGames" :key="g.id" :game="g" @open="emit('open', $event)" />
  </div>
</template>
