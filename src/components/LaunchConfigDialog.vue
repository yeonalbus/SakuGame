<script setup lang="ts">
/**
 * v0.6.0 v2 · 目标一：启动项专门小弹窗
 *
 * 语义约定（与编辑档案里的「点即落库」不同）：
 * - 弹窗内切换选中项、通过「＋ 深层文件」「＋ 手动指定」新增候选，全部只在本地暂存；
 * - 取消 / × / 遮罩 / ESC 直接丢弃暂存，不写库；
 * - 点「保存更改」时**只提交最终选中的那 1 项**：已入库项直接 setSelectedExecutable，
 *   暂存项先 addManualExecutable 拿到 id 再 setSelectedExecutable；
 * - 保存成功后由父组件刷新详情并关闭，绝不自动启动游戏。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { api, errorText, formatBytes } from "../api";
import type { ExeCandidate, GameDetail, GameVersionRow } from "../types";

const props = defineProps<{
  open: boolean;
  detail: GameDetail;
  version: GameVersionRow;
}>();
const emit = defineEmits<{
  close: [];
  saved: [];
  toast: [text: string, error?: boolean];
}>();

/**
 * 弹窗内候选的统一视图模型。
 * `key` 是本地唯一键：已入库候选 `db:<exeId>`，本地暂存候选 `staged:<seq>`。
 */
interface Candidate {
  key: string;
  relativePath: string;
  fileName: string;
  sizeBytes: number;
  /** 已入库候选的数据库 id；暂存项为 null（保存时才落库拿 id） */
  dbId: number | null;
  source: "scan" | "manual";
  invalid: boolean;
  staged: boolean;
}

const candidates = ref<Candidate[]>([]);
const selectedKey = ref<string | null>(null);
const stagedSeq = ref(0);

const deepOpen = ref(false);
const deepBusy = ref(false);
const deepCandidates = ref<ExeCandidate[]>([]);

const manualOpen = ref(false);
const manualPath = ref("");
const manualError = ref("");
const manualOk = ref("");

const saving = ref(false);

const selectedItem = computed(
  () => candidates.value.find((c) => c.key === selectedKey.value) ?? null,
);
const canSave = computed(
  () => !saving.value && !!selectedItem.value && !selectedItem.value.invalid,
);
const hasStaged = computed(() => candidates.value.some((c) => c.staged));

/** 顶栏副标题：作品编号 / 名称（元数据优先，回落到档案自身字段） */
const gameCode = computed(
  () => props.detail.metadata?.workno || props.detail.game_code || "未知/暂无",
);
const gameTitle = computed(
  () => props.detail.metadata?.title || props.detail.display_name || "未知/暂无",
);

// ---------------------------------------------------------------------------
// 初始化 / 关闭
// ---------------------------------------------------------------------------

function resetFromVersion() {
  candidates.value = props.version.executables.map((e) => ({
    key: `db:${e.id}`,
    relativePath: e.relative_path,
    fileName: e.file_name,
    sizeBytes: e.size_bytes,
    dbId: e.id,
    source: e.source,
    invalid: e.invalid,
    staged: false,
  }));
  // 当前已选中的项（即便已失效也保留选中，用于提示与禁用保存）
  const current = props.version.executables.find((e) => e.is_selected);
  selectedKey.value = current ? `db:${current.id}` : null;
  stagedSeq.value = 0;
  deepOpen.value = false;
  deepBusy.value = false;
  deepCandidates.value = [];
  manualOpen.value = false;
  manualPath.value = "";
  manualError.value = "";
  manualOk.value = "";
  saving.value = false;
}

watch(
  () => [props.open, props.version.id] as const,
  ([open]) => {
    if (open) resetFromVersion();
  },
  { immediate: true },
);

/** 取消：暂存全部丢弃，不写库 */
function cancel() {
  if (saving.value) return;
  emit("close");
}

function onKeydown(e: KeyboardEvent) {
  if (e.key === "Escape" && props.open) {
    e.stopPropagation();
    cancel();
  }
}

onMounted(() => document.addEventListener("keydown", onKeydown));
onBeforeUnmount(() => document.removeEventListener("keydown", onKeydown));

// ---------------------------------------------------------------------------
// 候选选择 / 暂存
// ---------------------------------------------------------------------------

function select(c: Candidate) {
  if (c.invalid) return;
  selectedKey.value = c.key;
  manualError.value = "";
  manualOk.value = "";
}

/** 仅允许移除本地暂存项；已入库项要删请回「编辑档案」 */
function canRemove(c: Candidate): boolean {
  return c.staged;
}

function removeCandidate(c: Candidate) {
  candidates.value = candidates.value.filter((item) => item.key !== c.key);
  if (selectedKey.value === c.key) selectedKey.value = null;
}

function addStaged(relPath: string, fileName: string, sizeBytes: number) {
  const key = `staged:${++stagedSeq.value}`;
  candidates.value.push({
    key,
    relativePath: relPath,
    fileName,
    sizeBytes,
    dbId: null,
    source: "manual",
    invalid: false,
    staged: true,
  });
  selectedKey.value = key;
}

// ---------------------------------------------------------------------------
// ＋ 深层文件
// ---------------------------------------------------------------------------

async function toggleDeep() {
  deepOpen.value = !deepOpen.value;
  if (!deepOpen.value) return;
  manualOpen.value = false;
  deepBusy.value = true;
  try {
    const list = await api.listExecutableCandidates(
      props.detail.repository_id,
      props.version.relative_path,
      4,
    );
    // 已入库有效候选与本地暂存候选参与过滤，避免同一文件重复列出；
    // 失效项不占位——文件可能已恢复，需允许重新指定（保存时后端会复位 invalid）
    const known = new Set(
      candidates.value.filter((c) => !c.invalid).map((c) => c.relativePath.toLowerCase()),
    );
    deepCandidates.value = list.filter((c) => !known.has(c.relative_path.toLowerCase()));
  } catch (e) {
    emit("toast", errorText(e), true);
    deepCandidates.value = [];
  } finally {
    deepBusy.value = false;
  }
}

function chooseDeep(c: ExeCandidate) {
  addStaged(c.relative_path, c.file_name, c.size_bytes);
  deepOpen.value = false;
  manualError.value = "";
  manualOk.value = "";
  emit("toast", `已暂存 ${c.file_name}（点「保存更改」后落库）`);
}

// ---------------------------------------------------------------------------
// ＋ 手动指定
// ---------------------------------------------------------------------------

function toggleManual() {
  manualOpen.value = !manualOpen.value;
  if (manualOpen.value) deepOpen.value = false;
  manualError.value = "";
  manualOk.value = "";
}

/**
 * 把输入内容规范化为「相对仓库根」的路径（与后端 add_manual_executable 要求一致）。
 * - 相对路径：按版本目录拼接
 * - 版本目录内的绝对路径：自动裁掉前缀
 * - 越界（含 .. 或不在版本目录下）：报错
 */
function normalizeLaunchPath(raw: string, versionRel: string): { path?: string; error?: string } {
  let s = raw.trim().replace(/\\/g, "/");
  if (!s) return { error: "请输入文件路径" };
  if (s.includes("..")) return { error: "不能指向版本目录之外（路径里含 ..）" };

  const rel = versionRel.replace(/\/+$/, "");
  const relLower = rel.toLowerCase();
  const lower = s.toLowerCase();

  const hasDrive = /^[a-z]:\//i.test(s);
  const withRelPrefix = lower.startsWith(`${relLower}/`);
  const embedsRel = lower.includes(`/${relLower}/`);
  if (hasDrive || withRelPrefix || embedsRel) {
    const marker = `/${relLower}/`;
    const at = lower.indexOf(marker);
    if (at >= 0) {
      s = s.slice(at + marker.length);
    } else if (withRelPrefix) {
      s = s.slice(rel.length + 1);
    } else {
      return { error: "该路径不在当前版本目录内，无法作为启动项" };
    }
  }

  s = s.replace(/^\/+/, "");
  if (!s) return { error: "请输入版本目录内的文件路径" };
  return { path: `${rel}/${s}` };
}

async function browseFile() {
  try {
    const picked = await openDialog({ multiple: false, title: "选择启动项文件" });
    if (typeof picked !== "string") return;
    const rel = normalizeLaunchPath(picked, props.version.relative_path);
    if (!rel.path) {
      manualError.value = rel.error ?? "路径无效";
      manualOk.value = "";
      return;
    }
    manualPath.value = rel.path;
    manualError.value = "";
    manualOk.value = "已填入相对路径，点「添加」完成指定";
  } catch (e) {
    manualError.value = errorText(e);
    manualOk.value = "";
  }
}

/** 手动指定：只做路径合法性校验并暂存，不写库（文件存在性由保存时的后端校验兜底） */
function addManual() {
  manualError.value = "";
  manualOk.value = "";
  const result = normalizeLaunchPath(manualPath.value, props.version.relative_path);
  if (!result.path) {
    manualError.value = result.error ?? "路径无效";
    return;
  }
  const existed = candidates.value.find(
    (c) => c.relativePath.toLowerCase() === result.path!.toLowerCase(),
  );
  if (existed && !existed.invalid) {
    selectedKey.value = existed.key;
    manualOk.value = `该文件已在候选列表，已切换为选中：${existed.fileName}`;
    manualPath.value = "";
    return;
  }
  // 命中失效项时同样暂存：保存那一刻 add_manual_executable 会把该行 invalid 复位
  const fileName = result.path.split("/").pop() ?? result.path;
  addStaged(result.path, fileName, 0);
  manualPath.value = "";
  manualOk.value = existed
    ? `已暂存「${fileName}」，保存后将复活该失效启动项`
    : `已暂存「${fileName}」并设为选中`;
}

// ---------------------------------------------------------------------------
// 保存
// ---------------------------------------------------------------------------

async function save() {
  const item = selectedItem.value;
  if (!item || item.invalid || saving.value) return;
  saving.value = true;
  try {
    // 只提交最终选中的那一项：暂存项才落库，其余试挑过的暂存项直接丢弃
    let exeId = item.dbId;
    if (exeId === null) {
      exeId = await api.addManualExecutable(props.version.id, item.relativePath);
    }
    await api.setSelectedExecutable(props.version.id, exeId);
    emit("toast", `已保存启动项：${item.fileName}`);
    emit("saved");
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    saving.value = false;
  }
}

// ---------------------------------------------------------------------------
// 展示辅助
// ---------------------------------------------------------------------------

function extOf(name: string): string {
  const idx = name.lastIndexOf(".");
  return idx >= 0 ? name.slice(idx + 1).toLowerCase() : "";
}

function extLabel(name: string): string {
  const ext = extOf(name);
  if (ext === "exe") return "EXE";
  if (ext === "bat") return "BAT";
  if (ext === "cmd") return "CMD";
  return ext ? ext.toUpperCase().slice(0, 4) : "FILE";
}

/** 相对版本目录的父目录；直属时返回空串 */
function subDirOf(relativePath: string): string {
  const norm = relativePath.replace(/\\/g, "/");
  const prefix = `${props.version.relative_path.replace(/\/+$/, "")}/`;
  const sub = norm.toLowerCase().startsWith(prefix.toLowerCase())
    ? norm.slice(prefix.length)
    : norm;
  const idx = sub.lastIndexOf("/");
  return idx > 0 ? sub.slice(0, idx) : "";
}

/** 文件名悬浮提示：完整相对路径 + 已知文件大小 */
function nameTitle(c: Candidate): string {
  return c.sizeBytes > 0 ? `${c.relativePath}（${formatBytes(c.sizeBytes)}）` : c.relativePath;
}

const selNote = computed<{ text: string; warn: boolean } | null>(() => {
  const item = selectedItem.value;
  if (item?.invalid) {
    return {
      text: `原启动项「${item.fileName}」已失效，请重新选择一个有效启动项后再保存。`,
      warn: true,
    };
  }
  if (!item && candidates.value.length > 0) {
    return { text: "尚未选择启动项：请选择上方候选或新增启动项后保存。", warn: true };
  }
  if (!item) return null;
  const ext = extOf(item.fileName);
  if (ext === "bat" || ext === "cmd") {
    return {
      text: "脚本型启动项将通过系统命令解释器启动，关闭弹窗不会提前写入库。",
      warn: false,
    };
  }
  if (ext !== "exe") {
    return { text: "非常规启动项将交由系统默认打开。", warn: false };
  }
  return null;
});

const footStatus = computed(() => {
  const item = selectedItem.value;
  if (!item || item.invalid) return "请先选择一个有效的启动项";
  return hasStaged.value
    ? `已暂存新候选，点保存将落库「${item.fileName}」`
    : `将保存「${item.fileName}」为当前版本启动项`;
});
</script>

<template>
  <div v-if="open" class="meta-mask lcfg-mask" v-mask-close="cancel">
    <div class="lcfg-dialog" role="dialog" aria-modal="true" aria-labelledby="lcfgTitle">
      <div class="lcfg-head">
        <div class="lcfg-head-text">
          <h2 id="lcfgTitle" class="lcfg-title">配置启动项</h2>
          <div class="lcfg-sub">
            <span class="lcfg-ver-chip">
              <span class="lcfg-ver-dot" />
              <span>当前版本：<strong>{{ version.display_name }}</strong></span>
            </span>
            <span class="lcfg-game-meta mono">{{ gameCode }} · {{ gameTitle }}</span>
          </div>
        </div>
        <button type="button" class="lcfg-close" title="取消并关闭" @click="cancel">×</button>
      </div>

      <div class="lcfg-body">
        <div class="earc-launch-head">
          <span class="earc-launch-title">
            <span>启动项选择</span>
            <span class="earc-launch-count">
              {{ candidates.length ? `（${candidates.length} 个候选 · 单选）` : "" }}
            </span>
            <span class="earc-help" tabindex="0">
              ?
              <span class="earc-help-pop">
                弹窗内切换选中与新增候选仅本地暂存，点「保存更改」才写库；
                取消 / ESC / 点遮罩直接丢弃，不会改动原有配置。
              </span>
            </span>
          </span>
          <div class="earc-launch-actions">
            <button
              type="button"
              class="xs"
              :class="{ 'is-open': deepOpen }"
              :disabled="deepBusy"
              @click="toggleDeep"
            >
              ＋ 深层文件
            </button>
            <button
              type="button"
              class="xs"
              :class="{ 'is-open': manualOpen }"
              @click="toggleManual"
            >
              ＋ 手动指定
            </button>
          </div>
        </div>

        <div class="earc-exe-box">
          <label
            v-for="c in candidates"
            :key="c.key"
            class="earc-exe-item"
            :class="{ selected: selectedKey === c.key, disabled: c.invalid }"
          >
            <input
              type="radio"
              name="lcfg-exe"
              :checked="selectedKey === c.key"
              :disabled="c.invalid"
              @change="select(c)"
            />
            <span class="earc-type-tag" :class="extOf(c.fileName)">
              {{ extLabel(c.fileName) }}
            </span>
            <span class="earc-exe-name mono" :title="nameTitle(c)">{{ c.fileName }}</span>
            <span class="earc-exe-path" :title="c.relativePath">
              {{ subDirOf(c.relativePath) || "直属" }}
            </span>
            <span v-if="c.staged" class="lcfg-staged-tag">待保存</span>
            <span v-else-if="c.source === 'manual'" class="earc-src-tag">手动</span>
            <span v-if="selectedKey === c.key && !c.invalid" class="earc-cur-tag">已选</span>
            <span v-if="c.invalid" class="earc-off-tag">失效</span>
            <button
              v-if="canRemove(c)"
              type="button"
              class="earc-exe-del"
              title="移除该未保存候选"
              @click.prevent.stop="removeCandidate(c)"
            >
              ×
            </button>
          </label>
          <div v-if="candidates.length === 0" class="earc-empty-guide">
            当前版本没有可用候选。<br />
            可点右上角「＋ 深层文件」递归扫描，或用「＋ 手动指定」添加任意文件。
          </div>
        </div>

        <div v-if="selNote" class="earc-sel-note" :class="{ warn: selNote.warn }">
          {{ selNote.text }}
        </div>

        <!-- ＋ 手动指定抽屉 -->
        <div v-if="manualOpen" class="earc-manual-drawer">
          <div class="earc-manual-head">
            <span class="earc-manual-title">
              <span class="earc-manual-dot" />手动指定启动项
              <span class="earc-label-sub">（不限扩展名）</span>
            </span>
            <button type="button" class="xs" @click="toggleManual">收起</button>
          </div>
          <div class="earc-path-row">
            <input
              v-model="manualPath"
              class="mono"
              placeholder="相对版本目录，如 tools\launcher.bat；粘贴版本目录内的绝对路径会自动裁剪"
              @keydown.enter.prevent="addManual"
            />
            <button type="button" @click="browseFile">浏览…</button>
            <button type="button" class="primary" @click="addManual">添加</button>
          </div>
          <div class="earc-manual-hint">
            这里只做路径合法性校验并暂存；文件是否存在、落库与否都在点「保存更改」时才校验。
          </div>
          <div v-if="manualError" class="earc-manual-error">
            <span>✕</span><span>{{ manualError }}</span>
          </div>
          <div v-else-if="manualOk" class="earc-manual-ok">
            <span>✓</span><span>{{ manualOk }}</span>
          </div>
        </div>

        <!-- ＋ 深层文件抽屉 -->
        <div v-if="deepOpen" class="earc-deep-box">
          <div class="earc-deep-head">
            <span>深层候选（{{ deepCandidates.length }}）· {{ version.relative_path }}</span>
            <button type="button" class="xs" @click="deepOpen = false">收起</button>
          </div>
          <button
            v-for="c in deepCandidates"
            :key="c.relative_path"
            type="button"
            class="earc-deep-item"
            :disabled="deepBusy"
            @click="chooseDeep(c)"
          >
            <span class="earc-type-tag" :class="extOf(c.file_name)">
              {{ extLabel(c.file_name) }}
            </span>
            <span class="mono">{{ c.file_name }}</span>
            <span class="earc-deep-path" :title="c.relative_path">
              {{ c.relative_path }}
            </span>
          </button>
          <div v-if="deepCandidates.length === 0" class="earc-deep-empty">
            没有更深层的可添加候选（递归 4 层内未找到 .exe / .bat / .cmd，或已全部在列表中）
          </div>
          <div class="earc-deep-foot">
            扫描 .exe / .bat / .cmd，递归 ≤4 层，不过排除名单（兜底用，安装器 / 卸载器会一并列出）。
          </div>
        </div>
      </div>

      <div class="lcfg-foot">
        <span class="lcfg-foot-status">{{ footStatus }}</span>
        <div class="lcfg-foot-actions">
          <button type="button" :disabled="saving" @click="cancel">取消</button>
          <button type="button" class="primary" :disabled="!canSave" @click="save">
            {{ saving ? "保存中…" : "保存更改" }}
          </button>
        </div>
      </div>
    </div>
  </div>
</template>
