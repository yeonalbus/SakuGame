<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, ref } from "vue";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { api, errorText, formatBytes, onTransferProgress, onTransferState } from "../api";
import { askConfirm } from "../confirm";
import WritebackDialog from "../components/WritebackDialog.vue";
import {
  consumeDrillReturn,
  saveDrillOrigin,
  setContainerScrollTop,
} from "../scrollMemory";
import type {
  TransferProgressEvent,
  TransferTaskView,
  VerifyFailureReason,
} from "../types";

const emit = defineEmits<{ toast: [text: string, error?: boolean]; open: [id: number] }>();

/** 全局并发通道（与后端 MAX_SLOTS 对齐） */
const MAX_SLOTS = 32;

const TABS: { key: string; label: string; dot: string }[] = [
  { key: "active", label: "搬运中", dot: "running" },
  { key: "queued", label: "排队中", dot: "queued" },
  { key: "paused", label: "暂停中", dot: "paused" },
  { key: "error", label: "出错", dot: "error" },
  { key: "done", label: "完成", dot: "done" },
];

const tasks = ref<TransferTaskView[]>([]);
const live = ref<Record<number, TransferProgressEvent>>({});
const current = ref<string>("active");
const busy = ref<Record<number, boolean>>({});
const bulkBusy = ref(false);

/** 勾选弹窗 */
const dialogTaskId = ref(0);
const dialogOpen = ref(false);

let unProgress: UnlistenFn | null = null;
let unState: UnlistenFn | null = null;

/** 「搬运中」页签含 waiting_confirm（回写待确认在方案里归在搬运中） */
function bucketOf(t: TransferTaskView): string {
  if (t.status === "running" || t.status === "waiting_confirm") return "active";
  return t.status;
}

const counts = computed(() => {
  const m: Record<string, number> = {};
  for (const t of tasks.value) {
    const b = bucketOf(t);
    m[b] = (m[b] ?? 0) + 1;
  }
  return m;
});

const totalCount = computed(() => tasks.value.length);
const activeCount = computed(() => counts.value.active ?? 0);
const list = computed(() => tasks.value.filter((t) => bucketOf(t) === current.value));

/** 并发池：仅统计真正占额度的任务（waiting_confirm 不占） */
const slotsUsed = computed(() =>
  tasks.value
    .filter((t) => t.status === "running")
    .reduce((sum, t) => sum + (t.concurrency || 0), 0),
);

const currentLabel = computed(
  () => TABS.find((t) => t.key === current.value)?.label ?? "",
);

/** 批量操作随页签变化 */
const bulkActions = computed<{ key: "pause" | "resume" | "retry" | "cancel"; label: string; primary?: boolean; danger?: boolean }[]>(() => {
  switch (current.value) {
    case "active":
      return [
        { key: "pause", label: "全部暂停" },
        { key: "cancel", label: "全部取消", danger: true },
      ];
    case "queued":
      return [{ key: "cancel", label: "全部取消", danger: true }];
    case "paused":
      return [
        { key: "resume", label: "全部恢复", primary: true },
        { key: "cancel", label: "全部取消", danger: true },
      ];
    case "error":
      return [
        { key: "retry", label: "全部重试", primary: true },
        { key: "cancel", label: "全部取消", danger: true },
      ];
    default:
      return [];
  }
});

function fmtEta(s: number | null) {
  if (s === null || s < 0) return "—";
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.floor(s / 60)}m${s % 60}s`;
  return `${Math.floor(s / 3600)}h${Math.floor((s % 3600) / 60)}m`;
}

function barOf(t: TransferTaskView) {
  const ev = live.value[t.task_id];
  const written = ev?.written_bytes ?? t.written_bytes;
  const total = ev?.total_bytes ?? t.total_bytes;
  const pct = total > 0 ? Math.min(100, (written / total) * 100) : 0;
  return { written, total, pct, speed: ev?.speed_bps ?? 0, eta: ev?.eta_secs ?? null };
}

/** 不可中断阶段（方案：提取 / 清理 / 注入 / 记录） */
function lockedStage(t: TransferTaskView) {
  if (t.direction === "archive") {
    // 入库仅在 writing 阶段支持暂停；verifying 之后（尤其 committing / cleaning）不可中断
    return t.stage !== "writing";
  }
  return (
    t.stage === "extract" ||
    t.stage === "clean" ||
    t.stage === "store" ||
    t.stage === "inject" ||
    t.stage === "baseline"
  );
}

/** 是否允许暂停：入库只在 writing 阶段允许（校验/落位/清理不可暂停） */
function canPause(t: TransferTaskView) {
  return !lockedStage(t);
}

/** 是否允许取消：入库仅在 writing / verifying 阶段允许，进入 committing 后不可取消 */
function canCancel(t: TransferTaskView) {
  if (t.direction === "archive") {
    return t.stage === "writing" || t.stage === "verifying";
  }
  return !lockedStage(t);
}

type StepState = "done" | "active" | "pending";

function pipelineOf(t: TransferTaskView): { key: string; label: string; state: StepState }[] {
  const def: [string, string][] =
    t.direction === "archive"
      ? [
          ["writing", "①写入"],
          ["verifying", "②校验"],
          ["committing", "③落位"],
          ["cleaning", t.cleanup_mode === "move_to_cache" ? "④入池" : "④清理"],
        ]
      : t.direction === "writeback"
        ? t.keep_cache
          ? [
              ["detect", "①检测"],
              ["extract", "②提取"],
              ["store", "③存储"],
            ]
          : [
              ["detect", "①检测"],
              ["extract", "②提取"],
              ["store", "③存储"],
              ["clean", "④清理"],
            ]
        : [
            ["transfer", "①传输"],
            ["inject", "②注入"],
            ["baseline", "③记录"],
          ];
  let idx = def.findIndex(([k]) => k === (t.stage ?? ""));
  if (t.direction === "writeback" && t.stage === "waiting_confirm") idx = 0;
  return def.map(([key, label], i) => {
    let state: StepState = "pending";
    if (t.status === "done") state = "done";
    else if (idx >= 0) {
      if (i < idx) state = "done";
      else if (i === idx) state = "active";
    }
    return { key, label, state };
  });
}

function failureReasonMeta(reason: VerifyFailureReason): {
  label: string;
  tone: "danger" | "warn" | "muted";
} {
  switch (reason) {
    case "av_blocked":
      return { label: "杀软拦截", tone: "danger" };
    case "missing":
      return { label: "缺失/疑似被删", tone: "danger" };
    case "access_denied":
      return { label: "权限拒绝", tone: "danger" };
    case "locked":
      return { label: "文件被占用", tone: "warn" };
    case "size_mismatch":
      return { label: "大小不一致", tone: "warn" };
    case "hash_mismatch":
      return { label: "内容不一致", tone: "warn" };
    case "unexpected_extra":
      return { label: "多余文件", tone: "muted" };
    case "io_error":
    default:
      return { label: "读取失败", tone: "danger" };
  }
}

/** v0.8.0：archive 任务阶段文案 / 状态说明 */
function archiveMessageOf(t: TransferTaskView): { text: string; tone: string } {
  if (t.status === "error") {
    if (t.failed_files.length > 0) {
      return {
        text: t.error || `校验失败（${t.failed_files.length} 个文件异常）`,
        tone: "err",
      };
    }
    return { text: t.error || "入库出错", tone: "err" };
  }
  if (t.status === "paused") return { text: "已暂停，可恢复继续", tone: "" };
  if (t.status === "done") {
    return {
      text: t.warning_message ? "已入库（有警告）" : "已入库至 HDD 仓库",
      tone: "ok",
    };
  }
  if (t.status === "queued") return { text: "等待调度", tone: "" };
  switch (t.stage) {
    case "writing": {
      const b = barOf(t);
      return {
        text: `${formatBytes(b.written)} / ${formatBytes(b.total)} · ${formatBytes(b.speed)}/s · 剩余 ${fmtEta(b.eta)}`,
        tone: "info",
      };
    }
    case "verifying":
      return { text: "正在校验文件…", tone: "info" };
    case "committing":
      return { text: "正在更新档案归属…", tone: "info" };
    case "cleaning":
      return {
        text:
          t.cleanup_mode === "move_to_cache"
            ? "正在移入缓存池并清理源目录…"
            : "正在清理 SSD 源目录…",
        tone: "info",
      };
    default:
      return { text: "等待入库调度", tone: "" };
  }
}

function messageOf(t: TransferTaskView): { text: string; tone: string } {
  if (t.direction === "archive") return archiveMessageOf(t);
  if (t.status === "waiting_confirm") {
    return {
      text: `检测到 ${t.total_files} 个变动文件，等待确认${t.keep_cache ? "同步" : "回写"}范围`,
      tone: "warn",
    };
  }
  if (t.status === "error") return { text: t.error || "出错", tone: "err" };
  if (t.status === "paused") return { text: "已暂停，可恢复续传", tone: "" };
  if (t.status === "done") {
    if (t.direction === "writeback") {
      if (t.keep_cache) {
        return {
          text: t.total_files === 0 ? "未检测到变动文件，无需同步" : "存档已同步至 HDD 仓库",
          tone: "ok",
        };
      }
      return { text: "变更组已回写并移出缓存", tone: "ok" };
    }
    return { text: "已搬运至缓存池", tone: "ok" };
  }
  if (t.status === "queued") return { text: "等待调度", tone: "" };
  switch (t.stage) {
    case "inject":
      return { text: "正在注入变更组文件（BG / UD）…", tone: "info" };
    case "baseline":
      return { text: "正在生成初始 mtime 记录…", tone: "info" };
    case "detect":
      return { text: "正在检测变更组（hash + mtime）…", tone: "info" };
    case "extract":
      return { text: "正在提取变更组到临时隔离区 .waiting…", tone: "info" };
    case "clean":
      return { text: "正在从缓存池安全移除游戏副本…", tone: "info" };
    case "store":
      return { text: "正在存储变更组到 SakuAlter…", tone: "info" };
    default: {
      const b = barOf(t);
      return {
        text: `${formatBytes(b.written)} / ${formatBytes(b.total)} · ${formatBytes(b.speed)}/s · 剩余 ${fmtEta(b.eta)}`,
        tone: "",
      };
    }
  }
}

async function load() {
  try {
    tasks.value = await api.listTransfers();
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function act(taskId: number, fn: () => Promise<unknown>) {
  busy.value[taskId] = true;
  try {
    await fn();
    await load();
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    busy.value[taskId] = false;
  }
}

const pause = (t: TransferTaskView) => act(t.task_id, () => api.pauseTransfer(t.task_id));
const resume = (t: TransferTaskView) => act(t.task_id, () => api.resumeTransfer(t.task_id));
const retry = (t: TransferTaskView) =>
  act(t.task_id, () =>
    t.direction === "archive"
      ? api.retryArchiveFailedFiles(t.task_id)
      : api.retryTransfer(t.task_id),
  );
const retryArchive = (t: TransferTaskView) =>
  act(t.task_id, () => api.retryArchiveFailedFiles(t.task_id));

/** archive 校验失败（failed_files 非空）时由卡片内「仅重试失败文件」区承担重试 / 取消 */
function hasArchiveFailedActions(t: TransferTaskView) {
  return t.direction === "archive" && t.status === "error" && t.failed_files.length > 0;
}

async function cancel(t: TransferTaskView) {
  const kind = t.direction === "writeback" ? "回写" : t.direction === "archive" ? "入库" : "搬运";
  const body =
    t.direction === "writeback"
      ? "不会丢弃存档变动，游戏仍保留在缓存池中。"
      : t.direction === "archive"
        ? "临时文件会被清理，不影响原有档案。"
        : "已复制的临时文件会被清理，不会影响仓库与缓存池。";
  const ok = await askConfirm(
    t.direction === "archive" ? "取消入库任务" : "取消任务",
    `将取消「${t.game_name}」的${kind}任务。\n\n` + body,
    { confirmText: "取消任务", danger: true },
  );
  if (!ok) return;
  await act(t.task_id, () => api.cancelTransfer(t.task_id));
}

/** waiting_confirm 的「暂缓」= 中止回写（任务停 paused，游戏与存档原样） */
async function hold(t: TransferTaskView) {
  await act(t.task_id, () => api.abortWriteback(t.task_id));
}

function openDialog(t: TransferTaskView) {
  dialogTaskId.value = t.task_id;
  dialogOpen.value = true;
}

async function bulk(action: "pause" | "resume" | "retry" | "cancel") {
  const targets = list.value.filter((t) => {
    if (action === "pause") return t.status === "running";
    if (action === "resume") return t.status === "paused";
    if (action === "retry") return t.status === "error";
    return true;
  });
  if (targets.length === 0 || bulkBusy.value) return;
  bulkBusy.value = true;
  let ok = 0;
  for (const t of targets) {
    try {
      if (action === "pause") await api.pauseTransfer(t.task_id);
      else if (action === "resume") await api.resumeTransfer(t.task_id);
      else if (action === "retry") {
        if (t.direction === "archive") await api.retryArchiveFailedFiles(t.task_id);
        else await api.retryTransfer(t.task_id);
      } else await api.cancelTransfer(t.task_id);
      ok += 1;
    } catch {
      /* 单条失败不阻塞其余 */
    }
  }
  bulkBusy.value = false;
  await load();
  emit("toast", `已处理 ${ok} / ${targets.length} 个任务`, ok !== targets.length);
}

/** v0.6.0：手动切页签属列表内容整体变化 → 滚动条置顶 */
function selectTab(key: string) {
  current.value = key;
  setContainerScrollTop("main", 0);
}

/** v0.6.0：进详情前记录 tab 与 .main 滚动位置，供「← 返回」恢复 */
function onOpenTask(id: number) {
  saveDrillOrigin("transfer", "main", current.value);
  emit("open", id);
}

onMounted(async () => {
  // v0.6.0：返回搬运页时恢复进入详情前的 tab（同步赋值，避免首帧闪到默认页签）
  const saved = consumeDrillReturn("transfer");
  if (saved?.transferTab) current.value = saved.transferTab;
  await load();
  await nextTick();
  // 任务列表渲染完成后恢复滚动位置；后续 onTransferState 触发的 load() 不再覆盖
  setContainerScrollTop("main", saved?.scrollTop ?? 0);
  unProgress = await onTransferProgress((p) => {
    live.value[p.task_id] = p;
    const cur = tasks.value.find((t) => t.task_id === p.task_id);
    if (cur && cur.status !== p.status) void load();
  });
  unState = await onTransferState(() => {
    void load();
  });
});

onUnmounted(() => {
  unProgress?.();
  unState?.();
});
</script>

<template>
  <div class="tv">
    <!-- 标题行 -->
    <div class="tv-head">
      <span class="tv-head-icon">
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"
          stroke-linecap="round" stroke-linejoin="round">
          <path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4" />
          <polyline points="7 10 12 15 17 10" />
          <line x1="12" y1="15" x2="12" y2="3" />
        </svg>
      </span>
      <h1>搬运任务</h1>
      <div class="tv-head-stats">
        <span>共 <b>{{ totalCount }}</b> 个任务 · 活动 <b>{{ activeCount }}</b></span>
        <span class="tv-refresh"><i class="tv-live" />实时更新</span>
      </div>
    </div>

    <!-- 状态页签 + 批量操作 -->
    <div class="tv-panel">
      <div class="tv-tabs-row">
        <div class="tv-tabs">
          <button
            v-for="t in TABS"
            :key="t.key"
            class="tv-tab"
            :class="{ active: current === t.key }"
            @click="selectTab(t.key)"
          >
            <i class="tv-dot" :class="t.dot" />
            {{ t.label }}
            <span class="tv-count">{{ counts[t.key] ?? 0 }}</span>
          </button>
        </div>
        <div class="tv-bulk">
          <button
            v-for="a in bulkActions"
            :key="a.key"
            :class="{ primary: a.primary, danger: a.danger }"
            :disabled="bulkBusy"
            @click="bulk(a.key)"
          >
            {{ a.label }}
          </button>
        </div>
      </div>
    </div>

    <!-- 并发池状态条（回运优先 · 阻塞复用暂停） -->
    <div class="tv-pool">
      <span>
        全局并发调度池：
        <b class="mono">已占 {{ slotsUsed }} / {{ MAX_SLOTS }}</b>
        <span class="faint">（优先级：回写 > 入库 > 搬运 · 待确认不占额度）</span>
      </span>
      <span class="faint">
        待确认任务点「选择文件」勾选回写范围
      </span>
    </div>

    <!-- 内容 -->
    <div class="tv-content">
      <div v-if="list.length === 0" class="tv-empty">
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6"
          stroke-linecap="round" stroke-linejoin="round">
          <path d="M3 7a2 2 0 0 1 2-2h4l2 2h6a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z" />
        </svg>
        <div class="tv-empty-title">「{{ currentLabel }}」下暂无任务</div>
        <div class="tv-empty-sub">切换上方页签查看其它状态。</div>
      </div>

      <div
        v-for="t in list"
        :key="t.task_id"
        class="tv-task"
        :class="{ wc: t.status === 'waiting_confirm' }"
      >
        <div class="tv-task-head" @click="onOpenTask(t.game_id)">
          <span
            class="tv-dir"
            :class="
              t.direction === 'writeback'
                ? t.keep_cache
                  ? 'sync'
                  : 'up'
                : t.direction === 'archive'
                  ? 'archive'
                  : 'down'
            "
          >
            {{
              t.direction === "writeback"
                ? t.keep_cache
                  ? "↑ 同步存档"
                  : "↑ 移出回写"
                : t.direction === "archive"
                  ? "⇥ 入库"
                  : "↓ 搬运"
            }}
          </span>
          <span class="tv-task-name">{{ t.game_name }}</span>
          <span class="tv-tag">{{ t.version_label }}</span>
          <span class="tv-tag repo">{{ t.repo_no }}</span>
          <span v-if="t.concurrency > 0 && t.status === 'running'" class="tv-conc mono">
            {{ t.total_files.toLocaleString() }} 文件 · 占 {{ t.concurrency }} 并发
          </span>
          <span class="tv-task-size">{{ formatBytes(t.total_bytes) }}</span>
        </div>

        <div class="tv-bar-row">
          <div
            class="tv-bar"
            :class="t.status === 'paused' ? 'paused' : t.status === 'error' ? 'error' : ''"
          >
            <i :style="{ width: barOf(t).pct + '%' }" />
          </div>
          <span class="tv-pct">
            {{ t.status === "waiting_confirm" ? "待确认" : barOf(t).pct.toFixed(1) + "%" }}
          </span>
          <div class="tv-row-actions">
            <template v-if="t.status === 'waiting_confirm'">
              <button :disabled="busy[t.task_id]" @click="openDialog(t)">选择文件</button>
              <button :disabled="busy[t.task_id]" @click="hold(t)">暂缓</button>
              <button class="danger" :disabled="busy[t.task_id]" @click="cancel(t)">取消</button>
            </template>
            <template
              v-else-if="
                t.status === 'running' && !canPause(t) && !canCancel(t)
              "
            >
              <button disabled>处理中...</button>
            </template>
            <template v-else>
              <button
                v-if="t.status === 'running' && canPause(t)"
                :disabled="busy[t.task_id]"
                @click="pause(t)"
              >
                暂停
              </button>
              <button
                v-if="t.status === 'paused'"
                :disabled="busy[t.task_id]"
                @click="resume(t)"
              >
                恢复
              </button>
              <button
                v-if="t.status === 'error' && !hasArchiveFailedActions(t)"
                :disabled="busy[t.task_id]"
                @click="retry(t)"
              >
                重试
              </button>
              <button
                v-if="t.status !== 'done' && canCancel(t) && !hasArchiveFailedActions(t)"
                class="danger"
                :disabled="busy[t.task_id]"
                @click="cancel(t)"
              >
                取消
              </button>
            </template>
          </div>
        </div>

        <div class="tv-meta">
          <span :class="messageOf(t).tone">{{ messageOf(t).text }}</span>
        </div>

        <div class="tv-steps">
          <span
            v-for="(s, i) in pipelineOf(t)"
            :key="s.key"
            class="tv-step"
            :class="s.state"
          >
            {{ s.label }}
            <span v-if="i < pipelineOf(t).length - 1" class="tv-step-arrow">→</span>
          </span>
        </div>

        <div v-if="t.status === 'error' && (t.failed_details?.length || t.failed_files.length)" class="tv-failed">
          <div v-if="t.failed_details?.length" class="tv-failed-list">
            <div
              v-for="item in t.failed_details.slice(0, 5)"
              :key="item.path"
              class="tv-failed-item"
              :title="item.detail || item.path"
            >
              <span class="tv-failed-badge" :class="failureReasonMeta(item.reason).tone">
                {{ failureReasonMeta(item.reason).label }}
              </span>
              <span class="tv-failed-path">{{ item.path }}</span>
            </div>
            <div v-if="t.failed_details.length > 5" class="tv-failed-more">
              等共 {{ t.failed_details.length }} 个文件，完整明细见 SakuLog
            </div>
          </div>
          <template v-else>
            失败文件：{{ t.failed_files.slice(0, 5).join("、") }}{{ t.failed_files.length > 5 ? " 等" : "" }}
          </template>
          <template v-if="hasArchiveFailedActions(t)">
            <div class="tv-failed-actions">
              <button :disabled="busy[t.task_id]" @click="retryArchive(t)">重试失败文件</button>
              <button class="danger" :disabled="busy[t.task_id]" @click="cancel(t)">
                放弃任务
              </button>
            </div>
          </template>
        </div>

        <div v-if="t.status === 'done' && t.warning_message" class="tv-warning">
          ⚠ {{ t.warning_message }}
        </div>
      </div>
    </div>

    <WritebackDialog
      :open="dialogOpen"
      :task-id="dialogTaskId"
      @close="dialogOpen = false"
      @confirmed="load"
      @toast="(text, error) => emit('toast', text, error)"
    />
  </div>
</template>
