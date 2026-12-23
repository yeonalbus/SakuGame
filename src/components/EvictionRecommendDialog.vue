<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { convertFileSrc } from "@tauri-apps/api/core";
import { api, errorText } from "../api";
import WritebackDialog from "./WritebackDialog.vue";
import type {
  EvictionCandidate,
  EvictionFeedbackPayload,
  EvictionPlanResult,
} from "../types";

const props = withDefaults(
  defineProps<{
    open: boolean;
    /** 搬运入池场景：目标版本 id（优先于 needBytes） */
    versionId?: number | null;
    /** 入库入池场景：目标展示信息与需要腾出的字节数 */
    targetGameName?: string;
    targetVersionLabel?: string;
    needBytes?: number | null;
  }>(),
  {
    versionId: null,
    targetGameName: "",
    targetVersionLabel: "",
    needBytes: null,
  },
);

const emit = defineEmits<{
  /** 取消 / 关闭（不产生任何缓存清理，也不上报反馈） */
  close: [];
  /** 全部所选缓存项已清理（含回写完成），父级可继续原动作 */
  done: [];
  toast: [text: string, error?: boolean];
}>();

const GIB = 1024 ** 3;
const GRADS = [
  "linear-gradient(135deg,#2d4373,#1d263b)",
  "linear-gradient(135deg,#4f3a65,#231f33)",
  "linear-gradient(135deg,#662d37,#24181d)",
  "linear-gradient(135deg,#255754,#152728)",
  "linear-gradient(135deg,#355c3c,#1a2b1e)",
  "linear-gradient(135deg,#4f4528,#221e14)",
];

const plan = ref<EvictionPlanResult | null>(null);
const loading = ref(false);
const busy = ref(false);
const phase = ref("");
const errorMsg = ref("");
const checked = ref<Set<number>>(new Set());
const drawerOpen = ref(false);
const newCapGb = ref<number | string>("");

// 嵌套回写确认（有存档变更的缓存项）
const wbOpen = ref(false);
const wbTaskId = ref(0);
let wbResolve: ((ok: boolean) => void) | null = null;
let wbConfirmed = false;
let loadSeq = 0;

function fmtSize(bytes: number): string {
  const abs = Math.max(0, bytes);
  if (abs >= GIB) return `${(abs / GIB).toFixed(1)} GB`;
  if (abs >= 1024 ** 2) return `${(abs / 1024 ** 2).toFixed(1)} MB`;
  if (abs >= 1024) return `${(abs / 1024).toFixed(1)} KB`;
  return `${Math.round(abs)} B`;
}

function gradientOf(id: number): string {
  return GRADS[Math.abs(id) % GRADS.length];
}

function initialOf(name: string): string {
  return name.trim().slice(0, 2) || "?";
}

const candidates = computed<EvictionCandidate[]>(() => plan.value?.candidates ?? []);
const gapBytes = computed(() => plan.value?.gap_bytes ?? 0);
const freedBytes = computed(() =>
  candidates.value
    .filter((c) => checked.value.has(c.version_id))
    .reduce((sum, c) => sum + c.size_bytes, 0),
);
const enough = computed(() => gapBytes.value <= 0 || freedBytes.value >= gapBytes.value);
const progressPct = computed(() =>
  gapBytes.value <= 0
    ? 100
    : Math.min(100, Math.round((freedBytes.value / gapBytes.value) * 100)),
);
const progressClass = computed(() =>
  enough.value ? "ok" : plan.value?.need_expand ? "danger" : "",
);
const statusTone = computed(() =>
  gapBytes.value <= 0 ? "ok" : enough.value ? "ok" : plan.value?.need_expand ? "danger" : "warn",
);
const statusText = computed(() => {
  if (gapBytes.value <= 0) return "✓ 扩容后可用空间已充足，无需移出缓存即可直接搬运";
  if (enough.value) {
    return `✓ 已选释放 ${fmtSize(freedBytes.value)} / 需至少 ${fmtSize(gapBytes.value)}（已达标）`;
  }
  return `已选释放 ${fmtSize(freedBytes.value)} / 需至少 ${fmtSize(gapBytes.value)}（还差 ${fmtSize(gapBytes.value - freedBytes.value)}）`;
});

const recommendedSet = computed(
  () =>
    new Set(
      candidates.value
        .filter((c) => c.recommended && !c.busy_reason)
        .map((c) => c.version_id),
    ),
);
const recommendedCount = computed(() => recommendedSet.value.size);
const modified = computed(() => {
  const rec = recommendedSet.value;
  if (rec.size !== checked.value.size) return true;
  for (const id of rec) if (!checked.value.has(id)) return true;
  return false;
});

function sortCands(list: EvictionCandidate[]): EvictionCandidate[] {
  return [...list].sort(
    (a, b) => a.retention_score - b.retention_score || a.version_id - b.version_id,
  );
}

const columns = computed(() => [
  {
    key: "out",
    title: "建议移出（按保留价值由低到高）",
    empty: "暂无可移出的非保护期缓存",
    items: sortCands(candidates.value.filter((c) => !c.in_protect_period)),
  },
  {
    key: "in",
    title: "近期保护期（7 天内玩过，默认不推荐）",
    empty: "近期 7 天内暂无游玩过的缓存游戏",
    items: sortCands(candidates.value.filter((c) => c.in_protect_period)),
  },
]);

const alertBanner = computed<{ tone: "warn" | "danger"; text: string } | null>(() => {
  const p = plan.value;
  if (!p || p.gap_bytes <= 0) return null;
  if (p.need_expand) {
    const removableTotal = p.candidates
      .filter((c) => !c.busy_reason)
      .reduce((sum, c) => sum + c.size_bytes, 0);
    const remain = Math.max(0, p.gap_bytes - removableTotal);
    return {
      tone: "danger",
      text: `即使清空全部可移出缓存仍差 ${fmtSize(remain)}（缓存池上限 ${fmtSize(p.cache_cap_bytes)}），建议直接调大缓存池上限。`,
    };
  }
  if (p.protect_fallback_used) {
    return {
      tone: "warn",
      text: "保护期外可移出游戏合计仍不足缺口，已自动展开「近期保护期」并补选损失最小项，请确认。",
    };
  }
  return null;
});

const confirmLabel = computed(() =>
  gapBytes.value <= 0 && checked.value.size === 0 ? "直接开始搬运" : "移出所选并继续搬运",
);
const confirmDisabled = computed(
  () => busy.value || loading.value || !plan.value || Boolean(errorMsg.value) || !enough.value,
);

async function fetchPlan(): Promise<EvictionPlanResult> {
  if (props.versionId != null) return api.getEvictionPlan(props.versionId);
  return api.getEvictionPlanForBytes(
    props.targetGameName,
    props.targetVersionLabel,
    props.needBytes ?? 0,
  );
}

async function loadPlan(preserveChecked: boolean) {
  const seq = ++loadSeq;
  loading.value = true;
  errorMsg.value = "";
  try {
    const p = await fetchPlan();
    if (seq !== loadSeq) return;
    plan.value = p;
    const rec = new Set(
      p.candidates.filter((c) => c.recommended && !c.busy_reason).map((c) => c.version_id),
    );
    if (!preserveChecked) {
      checked.value = rec;
    } else {
      const ids = new Set(p.candidates.map((c) => c.version_id));
      checked.value = new Set([...checked.value].filter((id) => ids.has(id)));
    }
  } catch (e) {
    if (seq !== loadSeq) return;
    plan.value = null;
    errorMsg.value = errorText(e);
  } finally {
    if (seq === loadSeq) loading.value = false;
  }
}

watch(
  () =>
    [
      props.open,
      props.versionId,
      props.targetGameName,
      props.targetVersionLabel,
      props.needBytes,
    ] as const,
  ([open]) => {
    if (open) {
      drawerOpen.value = false;
      errorMsg.value = "";
      phase.value = "";
      busy.value = false;
      checked.value = new Set();
      void loadPlan(false);
    } else {
      loadSeq += 1;
      plan.value = null;
      checked.value = new Set();
      loading.value = false;
      drawerOpen.value = false;
    }
  },
  { immediate: true },
);

function toggleItem(c: EvictionCandidate) {
  if (busy.value || c.busy_reason) return;
  const next = new Set(checked.value);
  if (next.has(c.version_id)) next.delete(c.version_id);
  else next.add(c.version_id);
  checked.value = next;
}

function resetRecommended() {
  if (busy.value) return;
  checked.value = new Set(recommendedSet.value);
}

function defaultNewCapGb(): number {
  const p = plan.value;
  if (!p) return 0;
  const curGb = p.cache_cap_bytes / GIB;
  const needGb = p.need_bytes / GIB;
  return Math.max(Math.ceil(curGb + 30), Math.ceil(needGb + 20));
}

function toggleDrawer() {
  if (busy.value || !plan.value) return;
  drawerOpen.value = !drawerOpen.value;
  if (drawerOpen.value) newCapGb.value = defaultNewCapGb();
}

async function applyNewQuota() {
  if (!plan.value || busy.value) return;
  const gb = Number(newCapGb.value);
  if (!Number.isFinite(gb) || gb <= 0) {
    emit("toast", "请输入有效的缓存池上限（GB）", true);
    return;
  }
  const bytes = Math.round(gb * GIB);
  if (bytes <= plan.value.cache_cap_bytes) {
    emit("toast", "请输入大于当前上限的数值", true);
    return;
  }
  try {
    const [cfg] = await api.getCacheConfig();
    if (!cfg.root) {
      emit("toast", "未配置缓存池，无法调整上限", true);
      return;
    }
    await api.setCacheConfig(cfg.root, bytes);
    await loadPlan(false);
    const gap = plan.value?.gap_bytes ?? 0;
    if (gap <= 0) {
      emit("toast", `配额已更新至 ${fmtSize(bytes)}，当前可用空间已满足搬入需求，可直接继续`);
    } else {
      emit("toast", `配额已更新至 ${fmtSize(bytes)}，缺口已缩小至 ${fmtSize(gap)}`);
    }
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

function cancel() {
  if (busy.value) return;
  emit("close");
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => window.setTimeout(resolve, ms));
}

async function waitTaskStatus(
  taskId: number,
  wanted: string[],
  timeoutMs = 10 * 60 * 1000,
): Promise<string> {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    const tasks = await api.listTransfers();
    const t = tasks.find((x) => x.task_id === taskId);
    if (!t) return "missing";
    if (wanted.includes(t.status)) return t.status;
    if (["done", "cancelled", "error", "paused"].includes(t.status)) return t.status;
    if (Date.now() > deadline) throw new Error("等待搬运任务超时，请稍后在搬运页查看状态");
    await sleep(400);
  }
}

function openWritebackDialog(taskId: number): Promise<boolean> {
  return new Promise((resolve) => {
    wbConfirmed = false;
    wbTaskId.value = taskId;
    wbOpen.value = true;
    wbResolve = resolve;
  });
}

function onWbConfirmed() {
  wbConfirmed = true;
}

function onWbClose() {
  wbOpen.value = false;
  const resolve = wbResolve;
  wbResolve = null;
  if (resolve) resolve(wbConfirmed);
}

async function confirmEvict() {
  if (confirmDisabled.value) return;
  const p = plan.value;
  if (!p) return;
  const selectedIds = new Set(checked.value);
  const selected = p.candidates.filter(
    (c) => selectedIds.has(c.version_id) && !c.busy_reason,
  );
  if (gapBytes.value <= 0 && selected.length === 0) {
    emit("done");
    return;
  }
  busy.value = true;
  phase.value = "正在上报本次选择（在线权重微调）…";
  try {
    if (selected.length > 0) {
      const payload: EvictionFeedbackPayload = {
        recommended_ids: p.candidates.filter((c) => c.recommended).map((c) => c.version_id),
        selected_ids: selected.map((c) => c.version_id),
        candidate_features: p.candidates.map(
          (c) => [c.version_id, c.features] as [number, number[]],
        ),
      };
      await api.submitEvictionFeedback(payload);
    }
    for (const c of selected) {
      phase.value = `正在检测「${c.game_name}」的存档变更…`;
      const det = await api.detectCacheChanges(c.version_id);
      let hasDetectedUserPaths = false;
      if (det.files.length === 0 && det.user_path_state === "unset") {
        phase.value = `正在探测「${c.game_name}」的外部存档目录…`;
        try {
          const probe = await api.probeVersionUserPaths(c.version_id);
          hasDetectedUserPaths = probe.candidates.length > 0;
        } catch {
          // 探测失败不阻塞清理流程
        }
      }
      const userPathUnreachable = det.user_path_state === "unreachable";
      if (det.files.length === 0 && !hasDetectedUserPaths && !userPathUnreachable) {
        phase.value = `正在移出「${c.game_name}」的缓存副本…`;
        await api.removeCache(c.version_id);
        continue;
      }
      phase.value = `正在启动「${c.game_name}」的变更检测…`;
      const taskId = await api.startWriteback(c.version_id);
      const st = await waitTaskStatus(taskId, ["waiting_confirm"]);
      if (st !== "waiting_confirm") {
        throw new Error(`「${c.game_name}」的变更检测未完成（${st}）`);
      }
      const confirmed = await openWritebackDialog(taskId);
      if (!confirmed) throw new Error("已取消回写，后续项未处理");
      phase.value = `正在等待「${c.game_name}」回写完成…`;
      const fin = await waitTaskStatus(taskId, ["done"]);
      if (fin !== "done") throw new Error(`「${c.game_name}」回写未完成（${fin}）`);
    }
    emit("done");
  } catch (e) {
    emit("toast", errorText(e), true);
    void loadPlan(false);
  } finally {
    busy.value = false;
    phase.value = "";
  }
}
</script>

<template>
  <div v-if="open" class="ev-mask">
    <div class="ev-dialog">
      <header class="ev-head">
        <div class="ev-head-left">
          <h2 class="ev-title">缓存池空间不足 · 智能清理建议</h2>
          <span class="ev-badge">0-1 背包最小价值损失</span>
        </div>
        <button class="ev-close" title="关闭" :disabled="busy" @click="cancel">×</button>
      </header>

      <div class="ev-quota">
        <div class="ev-target-row">
          <div class="ev-target-name">
            准备搬入：<strong>{{ plan?.target_game_name || targetGameName || "—" }}</strong
            ><span v-if="plan?.target_version_label || targetVersionLabel" class="ev-target-ver">
              {{ plan?.target_version_label || targetVersionLabel }}</span
            >
          </div>
          <div v-if="plan" class="ev-nums">
            <span>需要 <b>{{ fmtSize(plan.need_bytes) }}</b></span>
            <span>当前可用 <b>{{ fmtSize(Math.max(0, plan.avail_bytes)) }}</b></span>
            <span
              >还差缺口
              <b :class="gapBytes <= 0 ? 'ev-ok-num' : 'ev-gap-num'">{{ fmtSize(gapBytes) }}</b></span
            >
          </div>
        </div>

        <div class="ev-progress-wrap">
          <div class="ev-progress-track">
            <div
              class="ev-progress-fill"
              :class="progressClass"
              :style="{ width: progressPct + '%' }"
            ></div>
          </div>
          <div class="ev-progress-meta">
            <div class="ev-status" :class="statusTone">
              <template v-if="loading">正在计算淘汰建议…</template>
              <template v-else-if="plan">{{ statusText }}</template>
            </div>
            <div v-if="plan" class="ev-algo-note">
              <span>{{
                modified
                  ? "已手动调整（本次选择将用于在线权重微调）"
                  : `算法已自动选中保留价值损失最小的 ${recommendedCount} 项`
              }}</span>
              <button v-if="modified" class="ev-btn ghost sm" :disabled="busy" @click="resetRecommended">
                恢复算法推荐
              </button>
            </div>
          </div>
        </div>

        <div v-if="alertBanner" class="ev-alert" :class="alertBanner.tone">
          {{ alertBanner.text }}
        </div>
        <div v-if="errorMsg" class="ev-alert danger">{{ errorMsg }}</div>
        <div v-if="busy && phase" class="ev-phase">{{ phase }}</div>
      </div>

      <div v-if="drawerOpen" class="ev-drawer">
        <div class="ev-drawer-info">
          当前配额上限：<strong>{{ fmtSize(plan?.cache_cap_bytes ?? 0) }}</strong>
          （缓存池卷剩余可用 <strong>{{ fmtSize(plan?.disk_free_bytes ?? 0) }}</strong>）
        </div>
        <div class="ev-drawer-controls">
          <label class="ev-drawer-label">新上限 (GB)：</label>
          <input v-model="newCapGb" type="number" min="1" step="5" :disabled="busy" />
          <button class="ev-btn primary sm" :disabled="busy" @click="applyNewQuota">应用上限并重算</button>
          <button class="ev-btn ghost sm" :disabled="busy" @click="drawerOpen = false">收起</button>
        </div>
      </div>

      <div v-if="plan" class="ev-list-split">
        <div v-for="col in columns" :key="col.key" class="ev-col">
          <div class="ev-col-head">
            <span>{{ col.title }}</span>
            <span class="ev-col-tag">{{ col.items.length }} 项</span>
          </div>
          <div class="ev-col-scroll">
            <div v-if="col.items.length === 0" class="ev-empty">{{ col.empty }}</div>
            <div
              v-for="c in col.items"
              :key="c.version_id"
              class="ev-row"
              :class="{ checked: checked.has(c.version_id), disabled: Boolean(c.busy_reason) || busy }"
              @click="toggleItem(c)"
            >
              <input
                class="ev-check"
                type="checkbox"
                :checked="checked.has(c.version_id)"
                :disabled="busy || Boolean(c.busy_reason)"
                @click.stop="toggleItem(c)"
              />
              <div
                class="ev-thumb"
                :style="c.cover_path ? undefined : { background: gradientOf(c.game_id) }"
              >
                <img v-if="c.cover_path" :src="convertFileSrc(c.cover_path)" alt="" />
                <span v-else>{{ initialOf(c.game_name) }}</span>
              </div>
              <div class="ev-main">
                <div class="ev-title-line">
                  <span class="ev-cand-title">{{ c.game_name }}</span>
                  <span class="ev-ver">{{ c.version_label }}</span>
                  <span v-if="c.recommended" class="ev-rec">算法推荐</span>
                  <span v-if="c.busy_reason" class="ev-busy">{{ c.busy_reason }}</span>
                </div>
                <div class="ev-reasons">
                  <span v-for="(r, idx) in c.reasons" :key="idx" class="ev-reason" :class="r.tone">{{ r.label }}</span>
                </div>
              </div>
              <div class="ev-size">{{ fmtSize(c.size_bytes) }}</div>
            </div>
          </div>
        </div>
      </div>
      <div v-else-if="loading" class="ev-loading">正在计算淘汰建议…</div>
      <div v-else class="ev-loading">{{ errorMsg || "暂无淘汰建议" }}</div>

      <footer class="ev-foot">
        <div class="ev-foot-left">
          <button
            class="ev-btn"
            :class="{ 'ev-highlight': plan?.need_expand && !enough }"
            :disabled="busy || !plan"
            @click="toggleDrawer"
          >
            调整缓存池上限
          </button>
          <span class="ev-safe">移出前自动检测 SakuAlter 存档变更，不会丢失进度</span>
        </div>
        <div class="ev-foot-right">
          <button class="ev-btn" :disabled="busy" @click="cancel">取消</button>
          <button class="ev-btn primary" :disabled="confirmDisabled" @click="confirmEvict">
            {{ confirmLabel }}
          </button>
        </div>
      </footer>
    </div>
  </div>

  <WritebackDialog
    v-if="wbOpen"
    :open="true"
    :task-id="wbTaskId"
    @close="onWbClose"
    @confirmed="onWbConfirmed"
    @toast="(text, error) => emit('toast', text, error)"
  />
</template>
