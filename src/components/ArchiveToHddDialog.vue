<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { api, errorText, formatBytes } from "../api";
import EvictionRecommendDialog from "./EvictionRecommendDialog.vue";
import type { ArchivePreflightResult, GameVersionRow, RepositoryRow } from "../types";

const props = defineProps<{
  open: boolean;
  gameId: number;
  gameName: string;
  /** 当前档案版本列表（预检返回前先用它渲染保留版本单选） */
  versions: GameVersionRow[];
  /** 可用 HDD 仓库（调用方已过滤 storage_type === "hdd"） */
  hddRepos: RepositoryRow[];
  /** SSD 源仓库可达路径（用于判断与缓存池是否同盘） */
  ssdRepoPath?: string | null;
  /** v0.8.0 互斥：该档案任一版本处于启动中 / 游玩中（弹窗打开期间实时联动） */
  gameRunning: boolean;
}>();

const emit = defineEmits<{
  close: [];
  started: [];
  toast: [text: string, error?: boolean];
}>();

type CleanupMode = "delete" | "move_to_cache";

const targetRepoId = ref<number | null>(null);
const cleanupMode = ref<CleanupMode>("delete");
const keepVersionId = ref<number | null>(null);
const preflight = ref<ArchivePreflightResult | null>(null);
const preflightError = ref("");
const loadingPreflight = ref(false);
const busy = ref(false);
const cacheRoot = ref<string | null>(null);
let preflightSeq = 0;

// v0.9.0：缓存池空间不足 → 智能淘汰弹窗
const evictOpen = ref(false);
const evictTarget = ref<{ label: string; size: number } | null>(null);

/** 预检结果优先（后端权威版本列表），未返回前回退 props.versions */
const versionList = computed(() => {
  if (preflight.value) return preflight.value.versions;
  return props.versions.map((v) => ({
    version_id: v.id,
    version_label: v.display_name,
    size_bytes: v.size_bytes,
    relative_path: v.relative_path,
  }));
});

const keepPickerVisible = computed(
  () => cleanupMode.value === "move_to_cache" && versionList.value.length > 1,
);
const keepSingleVisible = computed(
  () => cleanupMode.value === "move_to_cache" && versionList.value.length === 1,
);
const keepEmptyVisible = computed(
  () => cleanupMode.value === "move_to_cache" && versionList.value.length === 0,
);

function driveOf(path: string | null | undefined): string | null {
  const m = /^([A-Za-z]):/.exec(path ?? "");
  return m ? m[1].toLowerCase() : null;
}

/** SSD 源与缓存池不同盘符 → 跨分区拷贝提示 */
const crossDrive = computed(() => {
  const a = driveOf(props.ssdRepoPath);
  const b = driveOf(cacheRoot.value);
  return Boolean(a && b && a !== b);
});

/** 空间不足类拦截（用于红色高亮可用空间与差额提示） */
const spaceBlocked = computed(() => {
  const p = preflight.value;
  return Boolean(p && !p.can_start && (p.block_reason ?? "").includes("空间不足"));
});

const canSubmit = computed(() => {
  if (!props.open || busy.value || loadingPreflight.value) return false;
  // 游玩中禁止发起入库（提交按钮同步禁用，关闭游戏后自动恢复）
  if (props.gameRunning) return false;
  if (targetRepoId.value === null) return false;
  const p = preflight.value;
  if (!p || !p.can_start) return false;
  if (cleanupMode.value === "move_to_cache") {
    if (!p.can_move_to_cache) return false;
    if (versionList.value.length === 0) return false;
    if (!versionList.value.some((v) => v.version_id === keepVersionId.value)) return false;
  }
  return true;
});

/** 缓存池容量类拦截（配额不足 / 卷可用空间不足）；其余原因（未配置、无版本）不归淘汰弹窗管 */
function isCacheCapacityShortage(reason: string | null | undefined): boolean {
  if (!reason) return false;
  return reason.includes("配额不足") || reason.includes("可用空间不足");
}

const cacheShortage = computed(
  () =>
    Boolean(preflight.value) &&
    !preflight.value?.can_move_to_cache &&
    isCacheCapacityShortage(preflight.value?.cache_disabled_reason),
);

/** 移入缓存池选项何时可选：容量充足，或仅差空间（可走智能清理腾出） */
const moveToCacheSelectable = computed(
  () =>
    Boolean(preflight.value) &&
    versionList.value.length > 0 &&
    (Boolean(preflight.value?.can_move_to_cache) || cacheShortage.value),
);

async function loadCacheRoot() {
  try {
    const [cfg] = await api.getCacheConfig();
    cacheRoot.value = cfg.root;
  } catch {
    cacheRoot.value = null;
  }
}

async function runPreflight() {
  const repoId = targetRepoId.value;
  if (repoId === null) {
    preflight.value = null;
    return;
  }
  const mySeq = ++preflightSeq;
  loadingPreflight.value = true;
  preflightError.value = "";
  try {
    const r = await api.preflightArchiveGame(props.gameId, repoId, keepVersionId.value);
    if (mySeq !== preflightSeq) return;
    preflight.value = r;
    const list = r.versions;
    if (list.length === 1) {
      if (keepVersionId.value !== list[0].version_id) {
        keepVersionId.value = list[0].version_id;
      }
    } else if (
      keepVersionId.value !== null &&
      !list.some((v) => v.version_id === keepVersionId.value)
    ) {
      keepVersionId.value = null;
    }
    if (
      !r.can_move_to_cache &&
      !isCacheCapacityShortage(r.cache_disabled_reason) &&
      cleanupMode.value === "move_to_cache"
    ) {
      cleanupMode.value = "delete";
    }
  } catch (e) {
    if (mySeq !== preflightSeq) return;
    preflight.value = null;
    preflightError.value = errorText(e);
  } finally {
    if (mySeq === preflightSeq) loadingPreflight.value = false;
  }
}

function init() {
  preflightSeq += 1;
  keepVersionId.value = props.versions.length === 1 ? props.versions[0].id : null;
  cleanupMode.value = "delete";
  targetRepoId.value = props.hddRepos.length > 0 ? props.hddRepos[0].id : null;
  preflight.value = null;
  preflightError.value = "";
  loadingPreflight.value = false;
  void loadCacheRoot();
  if (targetRepoId.value !== null) void runPreflight();
}

watch(
  () => [props.open, props.gameId] as const,
  ([open]) => {
    if (open) {
      init();
    } else {
      preflightSeq += 1;
      preflight.value = null;
      preflightError.value = "";
      loadingPreflight.value = false;
      evictOpen.value = false;
      evictTarget.value = null;
    }
  },
  { immediate: true },
);

watch(
  () => props.hddRepos,
  (repos) => {
    if (!props.open) return;
    if (targetRepoId.value === null && repos.length > 0) {
      targetRepoId.value = repos[0].id;
      void runPreflight();
    }
  },
);

function onTargetChange(raw: string) {
  const id = Number(raw);
  if (!Number.isFinite(id)) return;
  targetRepoId.value = id;
  keepVersionId.value = props.versions.length === 1 ? props.versions[0].id : null;
  void runPreflight();
}

function selectKeep(versionId: number) {
  if (keepVersionId.value === versionId) return;
  keepVersionId.value = versionId;
  void runPreflight();
}

function setCleanupMode(mode: CleanupMode) {
  if (cleanupMode.value === mode) return;
  if (mode === "move_to_cache" && !moveToCacheSelectable.value) return;
  cleanupMode.value = mode;
}

function openEvict() {
  if (busy.value) return;
  const v = versionList.value.find((x) => x.version_id === keepVersionId.value);
  if (!v) {
    emit("toast", "请先选择要保留入池的版本", true);
    return;
  }
  evictTarget.value = { label: v.version_label, size: v.size_bytes };
  evictOpen.value = true;
}

function closeEvict() {
  evictOpen.value = false;
  evictTarget.value = null;
}

async function onEvicted() {
  evictOpen.value = false;
  evictTarget.value = null;
  await runPreflight();
  if (preflight.value?.can_move_to_cache) {
    emit("toast", "已腾出所需空间，可以开始入库");
  } else {
    emit("toast", "缓存池空间仍不足，请继续清理或调整上限", true);
  }
}

function close() {
  if (busy.value) return;
  emit("close");
}

async function confirm() {
  if (!canSubmit.value || busy.value) return;
  const repoId = targetRepoId.value;
  if (repoId === null) return;
  const keep = cleanupMode.value === "move_to_cache" ? keepVersionId.value : null;
  busy.value = true;
  try {
    await api.startArchiveGame(props.gameId, repoId, cleanupMode.value, keep);
    emit("started");
  } catch (e) {
    emit("toast", errorText(e), true);
    void runPreflight();
  } finally {
    busy.value = false;
  }
}
</script>

<template>
  <div v-if="open" class="arc-mask" v-mask-close="close">
    <div class="arc-dialog">
      <header class="arc-head">
        <div>
          <h3>
            移入 HDD 仓库
            <span class="arc-sub">{{ gameName }}</span>
          </h3>
        </div>
        <button class="arc-x" title="关闭" :disabled="busy" @click="close">✕</button>
      </header>

      <div class="arc-body">
        <div v-if="gameRunning" class="arc-err">
          游戏运行中，请先关闭后再入库
        </div>
        <div v-if="hddRepos.length === 0" class="arc-err">
          暂无可用 HDD 仓库，请先在「设置 → 仓库」中添加
        </div>

        <template v-else>
          <div class="arc-field">
            <label class="arc-label">目标 HDD 仓库</label>
            <select
              class="arc-select"
              :value="targetRepoId ?? ''"
              :disabled="busy"
              @change="onTargetChange(($event.target as HTMLSelectElement).value)"
            >
              <option v-for="r in hddRepos" :key="r.id" :value="r.id">
                {{ r.name }} · {{ r.resolved_path || "路径未知" }}
              </option>
            </select>
          </div>

          <div v-if="loadingPreflight" class="arc-loading">正在预检目标仓库与容量…</div>

          <template v-else-if="preflight">
            <div class="arc-stats">
              <div class="arc-stat">
                <span>游戏总体积</span>
                <b>{{ formatBytes(preflight.game_bytes) }}</b>
              </div>
              <div class="arc-stat" :class="{ danger: spaceBlocked }">
                <span>目标仓库可用空间</span>
                <b>{{ formatBytes(preflight.target_free_bytes) }}</b>
              </div>
              <div v-if="preflight.pending_target_bytes > 0" class="arc-stat">
                <span>同仓库在途写入</span>
                <b>{{ formatBytes(preflight.pending_target_bytes) }}</b>
              </div>
            </div>

            <div v-if="!preflight.can_start" class="arc-err">{{ preflight.block_reason || "当前无法开始入库" }}</div>

            <div v-if="preflight.has_name_conflict" class="arc-note">
              目标仓库存在同名游戏，版本将自动追加后缀并入
            </div>
            <div v-if="preflight.target_is_compact" class="arc-note">
              目标仓库中的同名档案将自动转为标准目录结构
            </div>

            <div class="arc-field">
              <label class="arc-label">SSD 源目录处理方式</label>
              <label class="arc-radio" :class="{ active: cleanupMode === 'delete' }">
                <input
                  type="radio"
                  name="arc-cleanup"
                  :checked="cleanupMode === 'delete'"
                  :disabled="busy"
                  @change="setCleanupMode('delete')"
                />
                <div class="arc-radio-text">
                  <b>删除 SSD 源目录</b>
                  <span class="faint">需要时再从 HDD 搬运到缓存池</span>
                </div>
              </label>
              <label
                class="arc-radio"
                :class="{
                  active: cleanupMode === 'move_to_cache',
                  disabled: !moveToCacheSelectable,
                }"
              >
                <input
                  type="radio"
                  name="arc-cleanup"
                  :checked="cleanupMode === 'move_to_cache'"
                  :disabled="busy || !moveToCacheSelectable"
                  @change="setCleanupMode('move_to_cache')"
                />
                <div class="arc-radio-text">
                  <b>移入缓存池继续游玩</b>
                  <span class="faint">保留一个版本在缓存池，其余仅存 HDD</span>
                  <span v-if="crossDrive" class="arc-tip">
                    源目录与缓存池跨分区，迁移耗时较长
                  </span>
                </div>
              </label>
              <div
                v-if="!preflight.can_move_to_cache && preflight.cache_disabled_reason"
                class="arc-warn"
              >
                {{ preflight.cache_disabled_reason }}
              </div>
              <div v-if="cleanupMode === 'move_to_cache' && cacheShortage" class="arc-clean-entry">
                <button
                  type="button"
                  class="sm primary"
                  :disabled="busy || keepVersionId === null"
                  @click="openEvict"
                >
                  智能清理腾出空间
                </button>
                <span v-if="keepVersionId === null" class="arc-tip">请先选择要保留入池的版本</span>
              </div>
            </div>

            <div v-if="keepPickerVisible" class="arc-field">
              <label class="arc-label">保留到缓存池的版本</label>
              <div v-if="keepVersionId === null" class="arc-warn">请选择要保留入池的版本</div>
              <label
                v-for="v in versionList"
                :key="v.version_id"
                class="arc-radio"
                :class="{ active: keepVersionId === v.version_id }"
              >
                <input
                  type="radio"
                  name="arc-keep"
                  :checked="keepVersionId === v.version_id"
                  :disabled="busy"
                  @change="selectKeep(v.version_id)"
                />
                <div class="arc-radio-text">
                  <b>{{ v.version_label }}</b>
                  <span class="faint">{{ formatBytes(v.size_bytes) }} · {{ v.relative_path }}</span>
                </div>
              </label>
            </div>
            <div v-else-if="keepSingleVisible" class="arc-note">
              入池版本：{{ versionList[0].version_label }}（{{ formatBytes(versionList[0].size_bytes) }}）
            </div>
            <div v-else-if="keepEmptyVisible" class="arc-warn">该游戏没有可入池的版本</div>
          </template>

          <div v-else-if="preflightError" class="arc-err">{{ preflightError }}</div>
        </template>
      </div>

      <footer class="arc-foot">
        <div class="arc-actions">
          <button :disabled="busy" @click="close">取消</button>
          <button class="primary" :disabled="!canSubmit" @click="confirm">开始入库</button>
        </div>
      </footer>
    </div>
  </div>

  <EvictionRecommendDialog
    v-if="evictOpen && evictTarget"
    :open="true"
    :target-game-name="gameName"
    :target-version-label="evictTarget.label"
    :need-bytes="evictTarget.size"
    @close="closeEvict"
    @done="onEvicted"
    @toast="(text, error) => emit('toast', text, error)"
  />
</template>
