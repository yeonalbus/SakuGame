<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { api, errorText, formatBytes } from "../api";
import { askConfirm } from "../confirm";
import type {
  AlterSummary,
  ExeCandidate,
  GameDetail,
  GameVersionRow,
  VersionState,
} from "../types";

const props = defineProps<{
  open: boolean;
  detail: GameDetail;
  /** 打开时优先定位的版本（缺省用库里选中的版本） */
  focusVersionId?: number | null;
}>();

const emit = defineEmits<{
  close: [];
  saved: [message: string];
  refresh: [];
  toast: [text: string, error?: boolean];
}>();

interface VerDraft {
  name: string;
  note: string;
  userPath: string;
  exeId: number | null;
}

interface NewVersionDraft {
  name: string;
  relPath: string;
  exes: ExeCandidate[];
  selected: string | null;
  scanning: boolean;
}

const titleDraft = ref("");
const codeDraft = ref("");
const drafts = ref<Record<number, VerDraft>>({});
const activeKey = ref("");
const newDraft = ref<NewVersionDraft | null>(null);
const saving = ref(false);

const states = ref<Record<number, VersionState>>({});
const alters = ref<Record<number, AlterSummary>>({});

const deepOpen = ref(false);
const deepCandidates = ref<ExeCandidate[]>([]);
const deepBusy = ref(false);

const versions = computed(() => props.detail.versions);

const activeVersion = computed<GameVersionRow | null>(() => {
  if (!activeKey.value.startsWith("v:")) return null;
  const id = Number(activeKey.value.slice(2));
  return versions.value.find((v) => v.id === id) ?? null;
});

const activeDraft = computed<VerDraft | null>(() =>
  activeVersion.value ? (drafts.value[activeVersion.value.id] ?? null) : null,
);

const activeAlter = computed<AlterSummary | undefined>(() =>
  activeVersion.value ? alters.value[activeVersion.value.id] : undefined,
);

const selectOptions = computed(() =>
  versions.value.map((v) => ({
    key: `v:${v.id}`,
    label: `${v.display_name}（${positionLabel(v)}）`,
  })),
);

const dirty = computed(() => {
  if (newDraft.value) return true;
  if (titleDraft.value.trim() !== props.detail.display_name) return true;
  if ((codeDraft.value.trim() || null) !== (props.detail.game_code ?? null)) return true;
  for (const v of versions.value) {
    const d = drafts.value[v.id];
    if (!d) continue;
    if (d.name.trim() !== v.display_name) return true;
    if ((d.note.trim() || null) !== (v.note ?? null)) return true;
    if (d.userPath.trim() !== (v.user_path ?? "")) return true;
    const cur = v.executables.find((e) => e.is_selected)?.id ?? null;
    if (d.exeId !== null && d.exeId !== cur) return true;
  }
  return false;
});

// ---------------------------------------------------------------------------
// 状态文案
// ---------------------------------------------------------------------------

function taskOf(v: GameVersionRow) {
  const t = states.value[v.id]?.task ?? null;
  if (!t) return null;
  if (t.status === "done" || t.status === "cancelled") return null;
  return t;
}

function positionLabel(v: GameVersionRow): string {
  const task = taskOf(v);
  if (task) return task.direction === "writeback" ? "回写中" : "搬运中";
  return states.value[v.id]?.cached ? "缓存池 SSD" : "仓库 HDD";
}

function isCached(v: GameVersionRow): boolean {
  return Boolean(states.value[v.id]?.cached);
}

function anchorStateText(s: AlterSummary | undefined): string {
  switch (s?.anchor_state) {
    case "ok":
      return "正常";
    case "missing":
      return "缺失";
    case "drift":
      return "与记录不一致";
    case "none":
      return "尚未建立";
    default:
      return "—";
  }
}

function userPathStateText(s: AlterSummary | undefined): string {
  switch (s?.user_path_state) {
    case "ok":
      return "已配置";
    case "unreachable":
      return "不可达";
    default:
      return "未配置";
  }
}

/** 相对版本目录的启动项路径（同目录时省略） */
function exeSubPath(e: { relative_path: string }): string {
  const v = activeVersion.value;
  const prefix = v ? `${v.relative_path}/` : "";
  return e.relative_path.startsWith(prefix) ? e.relative_path.slice(prefix.length) : e.relative_path;
}

// ---------------------------------------------------------------------------
// 初始化 / 同步
// ---------------------------------------------------------------------------

function buildDrafts(): Record<number, VerDraft> {
  const next: Record<number, VerDraft> = {};
  for (const v of versions.value) {
    next[v.id] = {
      name: v.display_name,
      note: v.note ?? "",
      userPath: v.user_path ?? "",
      exeId: v.executables.find((e) => e.is_selected)?.id ?? null,
    };
  }
  return next;
}

function initialKey(): string {
  const preferred = props.focusVersionId ?? props.detail.selected_version_id;
  const hit = versions.value.find((v) => v.id === preferred);
  if (hit) return `v:${hit.id}`;
  return versions.value.length ? `v:${versions.value[0].id}` : "";
}

function resetFromDetail() {
  titleDraft.value = props.detail.display_name;
  codeDraft.value = props.detail.game_code ?? "";
  drafts.value = buildDrafts();
  newDraft.value = null;
  activeKey.value = initialKey();
  alters.value = {};
  deepOpen.value = false;
  void reloadStates();
  if (activeVersion.value) void loadAlter(activeVersion.value.id);
}

/** 父组件 reload 后：补新版本、清已删版本，不覆盖用户正在编辑的草稿 */
function syncAfterRefresh() {
  for (const v of versions.value) {
    if (!drafts.value[v.id]) {
      drafts.value[v.id] = {
        name: v.display_name,
        note: v.note ?? "",
        userPath: v.user_path ?? "",
        exeId: v.executables.find((e) => e.is_selected)?.id ?? null,
      };
    }
  }
  for (const key of Object.keys(drafts.value)) {
    const id = Number(key);
    if (!versions.value.some((v) => v.id === id)) delete drafts.value[id];
  }
  alters.value = {};
  deepOpen.value = false;
  if (!newDraft.value && !activeVersion.value) activeKey.value = initialKey();
  void reloadStates();
  if (activeVersion.value) void loadAlter(activeVersion.value.id);
}

async function reloadStates() {
  try {
    const list = await api.getVersionStates(props.detail.id);
    const map: Record<number, VersionState> = {};
    for (const s of list) map[s.version_id] = s;
    states.value = map;
  } catch {
    /* 运行时状态取不到不阻塞编辑 */
  }
}

async function loadAlter(id: number) {
  if (alters.value[id]) return;
  try {
    const summary = await api.getAlterSummary(id);
    alters.value = { ...alters.value, [id]: summary };
  } catch {
    /* 摘要失败不打扰用户 */
  }
}

watch(
  () => props.open,
  (v) => {
    if (v) resetFromDetail();
  },
  { immediate: true },
);

watch(
  () => props.detail,
  () => {
    if (props.open) syncAfterRefresh();
  },
);

watch(activeVersion, (v) => {
  if (v) void loadAlter(v.id);
});

// ---------------------------------------------------------------------------
// 版本操作
// ---------------------------------------------------------------------------

function startNewDraft() {
  if (newDraft.value) {
    activeKey.value = "new";
    emit("toast", "已有未保存的新建版本草稿");
    return;
  }
  newDraft.value = {
    name: "",
    relPath: props.detail.relative_path,
    exes: [],
    selected: null,
    scanning: false,
  };
  activeKey.value = "new";
}

async function scanNewDraft() {
  const nd = newDraft.value;
  if (!nd || nd.scanning) return;
  const rel = nd.relPath.trim();
  if (!rel) {
    emit("toast", "请先填写版本目录（相对仓库根）", true);
    return;
  }
  nd.scanning = true;
  try {
    const list = await api.listExecutableCandidates(props.detail.repository_id, rel, 3);
    nd.exes = list;
    nd.selected = list[0]?.relative_path ?? null;
    if (list.length === 0) emit("toast", "该目录下没有找到可执行文件", true);
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    nd.scanning = false;
  }
}

function cancelNewDraft() {
  newDraft.value = null;
  activeKey.value = initialKey();
}

async function deleteActiveVersion() {
  const v = activeVersion.value;
  if (!v) return;
  const ok = await askConfirm(
    "删除版本",
    `将删除版本「${v.display_name}」并加入黑名单。\n\n这会丢弃该版本的可执行文件配置与备注，且重新扫描不会恢复（取消拉黑也不会）。`,
    { confirmText: "删除", danger: true },
  );
  if (!ok) return;
  try {
    await api.deleteVersion(v.id);
    emit("toast", "版本已删除并加入黑名单");
    activeKey.value = "";
    emit("refresh");
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function toggleDeepPanel() {
  const v = activeVersion.value;
  if (!v || deepBusy.value) return;
  if (deepOpen.value) {
    deepOpen.value = false;
    return;
  }
  deepBusy.value = true;
  try {
    const list = await api.listExecutableCandidates(props.detail.repository_id, v.relative_path, 4);
    const known = new Set(v.executables.map((e) => e.relative_path));
    deepCandidates.value = list.filter((c) => !known.has(c.relative_path));
    deepOpen.value = true;
    if (deepCandidates.value.length === 0) {
      emit("toast", "没有更深层的可执行文件可指定", true);
    }
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    deepBusy.value = false;
  }
}

async function chooseDeepExe(c: ExeCandidate) {
  const v = activeVersion.value;
  const d = activeDraft.value;
  if (!v || !d || deepBusy.value) return;
  deepBusy.value = true;
  try {
    const exeId = await api.addManualExecutable(v.id, c.relative_path);
    await api.setSelectedExecutable(v.id, exeId);
    d.exeId = exeId;
    deepOpen.value = false;
    emit("toast", "已添加并选中该可执行文件");
    emit("refresh");
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    deepBusy.value = false;
  }
}

async function browseUserPath() {
  const d = activeDraft.value;
  if (!d) return;
  try {
    const picked = await openDialog({
      directory: true,
      multiple: false,
      title: "选择用户路径（存档 / 配置文件目录）",
    });
    if (typeof picked === "string") d.userPath = picked;
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

// ---------------------------------------------------------------------------
// 保存 / 关闭
// ---------------------------------------------------------------------------

async function saveAll() {
  if (saving.value) return;
  const title = titleDraft.value.trim();
  if (!title) {
    emit("toast", "作品标题不能为空", true);
    return;
  }
  const code = codeDraft.value.trim() || null;
  const nd = newDraft.value;
  if (nd) {
    if (!nd.relPath.trim()) {
      emit("toast", "新建版本需先填写版本目录", true);
      return;
    }
    if (!nd.selected) {
      emit("toast", "新建版本需先扫描并选择启动项", true);
      return;
    }
  }

  saving.value = true;
  try {
    if (title !== props.detail.display_name || code !== (props.detail.game_code ?? null)) {
      await api.updateGame(props.detail.id, title, code, props.detail.cover_path);
    }

    if (nd && nd.selected) {
      await api.createManualVersion(
        props.detail.id,
        nd.relPath.trim(),
        nd.selected,
        nd.name.trim() || null,
      );
    }

    for (const v of versions.value) {
      const d = drafts.value[v.id];
      if (!d) continue;
      const name = d.name.trim() || v.display_name;
      const note = d.note.trim() || null;
      if (name !== v.display_name || note !== (v.note ?? null)) {
        await api.updateVersion(v.id, name, note);
      }
      if (d.userPath.trim() !== (v.user_path ?? "")) {
        await api.setVersionUserPath(v.id, d.userPath.trim() || null);
      }
      const cur = v.executables.find((e) => e.is_selected)?.id ?? null;
      if (d.exeId !== null && d.exeId !== cur) {
        await api.setSelectedExecutable(v.id, d.exeId);
      }
    }

    newDraft.value = null;
    emit("saved", nd ? "新建版本与档案配置已保存" : "档案与版本配置已保存");
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    saving.value = false;
  }
}

async function requestClose() {
  if (saving.value) return;
  if (dirty.value) {
    const ok = await askConfirm(
      "放弃更改",
      "有未保存的更改，关闭后这些改动会丢失。",
      { confirmText: "放弃更改", danger: true },
    );
    if (!ok) return;
  }
  emit("close");
}
</script>

<template>
  <div v-if="open" class="meta-mask earc-mask" @click.self="requestClose">
    <div class="earc-dialog">
      <div class="earc-head">
        <div class="earc-head-text">
          <h2 class="earc-title">编辑档案</h2>
          <div class="earc-sub">
            <span class="earc-code-chip" :class="{ 'is-empty': !(codeDraft || detail.game_code) }">
              {{ codeDraft || detail.game_code || "未知/暂无" }}
            </span>
            <span class="earc-sub-title">{{ titleDraft || detail.display_name }}</span>
          </div>
        </div>
        <button class="earc-close" title="关闭" @click="requestClose">×</button>
      </div>

      <div class="earc-body">
        <!-- 档案基本信息（本批仅编号 / 标题；基础信息页签随下一批补全） -->
        <div class="earc-grid2">
          <div>
            <label class="earc-label">作品编号</label>
            <input v-model="codeDraft" class="mono" placeholder="例如 RJ01522194" />
          </div>
          <div>
            <label class="earc-label">作品标题</label>
            <input v-model="titleDraft" placeholder="作品显示名（详情页与列表同步）" />
            <div
              v-if="detail.metadata?.title && detail.metadata.title !== titleDraft.trim()"
              class="faint earc-tip"
            >
              详情页当前显示 DLsite 原标题「{{ detail.metadata.title }}」；
              该字段与元数据标题的双向同步随「基础信息」页签接入
            </div>
          </div>
        </div>

        <div class="earc-sec-head">
          <span class="earc-sec-title">版本管理（{{ versions.length }}）</span>
          <div class="earc-sec-actions">
            <button class="sm" @click="startNewDraft">＋ 新建版本</button>
            <button class="sm danger" :disabled="!activeVersion" @click="deleteActiveVersion">
              🗑 删除版本
            </button>
          </div>
        </div>

        <div class="earc-ver-switch">
          <span class="faint">当前版本：</span>
          <select v-model="activeKey">
            <option v-for="o in selectOptions" :key="o.key" :value="o.key">{{ o.label }}</option>
            <option v-if="newDraft" value="new">新建版本（草稿 · 未保存）</option>
          </select>
        </div>

        <!-- 已有版本表单 -->
        <template v-if="activeVersion && activeDraft">
          <div class="earc-grid2">
            <div>
              <label class="earc-label">版本名称</label>
              <input v-model="activeDraft.name" placeholder="版本显示名" />
            </div>
            <div>
              <label class="earc-label">备注</label>
              <input v-model="activeDraft.note" placeholder="例如：已打 1.20 汉化补丁" />
            </div>

            <div>
              <div class="earc-label-row">
                <span class="earc-label">启动项</span>
                <button class="xs" :disabled="deepBusy" @click="toggleDeepPanel">
                  ＋ 指定可执行文件
                </button>
              </div>
              <div class="earc-exe-box">
                <label
                  v-for="e in activeVersion.executables"
                  :key="e.id"
                  class="earc-exe-item"
                  :class="{ selected: activeDraft.exeId === e.id, disabled: e.invalid }"
                >
                  <input
                    v-model="activeDraft.exeId"
                    type="radio"
                    :value="e.id"
                    :disabled="e.invalid"
                  />
                  <span class="earc-exe-name mono">{{ e.file_name }}</span>
                  <span class="earc-exe-path" :title="exeSubPath(e)">{{ exeSubPath(e) }}</span>
                  <span v-if="e.source === 'manual'" class="tag">手动</span>
                  <span v-if="e.invalid" class="tag off">失效</span>
                </label>
                <div v-if="activeVersion.executables.length === 0" class="earc-empty-guide">
                  未识别到可执行文件。<br />
                  可点击右上角「＋ 指定可执行文件」手工指定。
                </div>

                <div v-if="deepOpen" class="earc-deep-box">
                  <div class="earc-deep-head">
                    <span>更深层可执行文件候选（{{ deepCandidates.length }}）</span>
                    <button class="xs" @click="deepOpen = false">收起</button>
                  </div>
                  <button
                    v-for="c in deepCandidates"
                    :key="c.relative_path"
                    class="earc-deep-item"
                    :disabled="deepBusy"
                    @click="chooseDeepExe(c)"
                  >
                    <span class="mono">{{ c.file_name }}</span>
                    <span class="earc-deep-path" :title="c.relative_path">{{ c.relative_path }}</span>
                  </button>
                  <div v-if="deepCandidates.length === 0" class="faint">没有可指定的候选</div>
                </div>
              </div>
            </div>

            <div>
              <label class="earc-label">版本状态与路径（只读）</label>
              <div class="earc-info-card">
                <div class="earc-info-row">
                  <span class="k">所在位置</span>
                  <span class="v">
                    <span class="tag" :class="isCached(activeVersion) ? 'ok' : 'off'">
                      {{ positionLabel(activeVersion) }}
                    </span>
                  </span>
                </div>
                <div class="earc-info-row">
                  <span class="k">占用体积</span>
                  <span class="v mono">{{ formatBytes(activeVersion.size_bytes) }}</span>
                </div>
                <div class="earc-info-row">
                  <span class="k">相对路径</span>
                  <span class="v mono" :title="activeVersion.relative_path">
                    {{ activeVersion.relative_path }}
                  </span>
                </div>
                <div class="earc-info-row">
                  <span class="k">变更组锚点</span>
                  <span class="v">{{ anchorStateText(activeAlter) }}</span>
                </div>
                <div class="earc-info-row">
                  <span class="k">基线</span>
                  <span class="v">{{ activeAlter?.baseline_ready ? "已建立" : "未建立" }}</span>
                </div>
                <div class="earc-info-row">
                  <span class="k">变更组</span>
                  <span class="v">
                    BG {{ activeAlter?.bg_count ?? 0 }} · UD {{ activeAlter?.ud_count ?? 0 }} ·
                    {{ formatBytes(activeAlter?.bytes ?? 0) }}
                  </span>
                </div>
                <div v-if="activeVersion.status === 'missing'" class="earc-info-row">
                  <span class="k">目录状态</span>
                  <span class="v">仓库中已缺失</span>
                </div>
              </div>
            </div>
          </div>

          <div class="earc-full">
            <div class="earc-label-row">
              <span class="earc-label">
                用户路径（存档 / 配置文件目录，用于跨版本注入与回写）
              </span>
              <span class="tag" :class="activeDraft.userPath.trim() ? 'ok' : 'off'">
                {{ activeDraft.userPath.trim() ? "已配置" : "未配置" }}
              </span>
            </div>
            <div class="earc-path-row">
              <input
                v-model="activeDraft.userPath"
                class="mono"
                placeholder="未配置用户路径（例如 C:\Users\...\Saved Games\GameName）"
              />
              <button @click="browseUserPath">浏览…</button>
            </div>
            <div class="faint earc-tip">
              用户目录状态：{{ userPathStateText(activeAlter) }} ·
              搬运时注入变更组、移出缓存时回写存档都需要它
            </div>
          </div>
        </template>

        <!-- 新建版本草稿 -->
        <template v-else-if="newDraft">
          <div class="earc-draft-card">
            <div class="earc-grid2">
              <div>
                <label class="earc-label">版本名称</label>
                <input v-model="newDraft.name" placeholder="留空则用目录名" />
              </div>
              <div>
                <label class="earc-label">版本目录（相对仓库根，新建必填）</label>
                <div class="earc-path-row">
                  <input
                    v-model="newDraft.relPath"
                    class="mono"
                    placeholder="例如 RJ01522194/ExtraPatch"
                  />
                  <button :disabled="newDraft.scanning" @click="scanNewDraft">
                    {{ newDraft.scanning ? "扫描中…" : "扫描可执行文件" }}
                  </button>
                </div>
              </div>
            </div>

            <div class="earc-label">启动项（扫描后在下方选择）</div>
            <div class="earc-exe-box">
              <label
                v-for="c in newDraft.exes"
                :key="c.relative_path"
                class="earc-exe-item"
                :class="{ selected: newDraft.selected === c.relative_path }"
              >
                <input v-model="newDraft.selected" type="radio" :value="c.relative_path" />
                <span class="earc-exe-name mono">{{ c.file_name }}</span>
                <span class="earc-exe-path" :title="c.relative_path">{{ c.relative_path }}</span>
              </label>
              <div v-if="newDraft.exes.length === 0" class="earc-empty-guide">
                先填写版本目录并点击「扫描可执行文件」，再于此处选择启动项；
                点右下角「保存更改」正式入库。
              </div>
            </div>

            <div class="earc-draft-foot">
              <span class="faint">草稿态：点「保存更改」才会写入数据库</span>
              <button class="sm" @click="cancelNewDraft">放弃新建</button>
            </div>
          </div>
        </template>

        <div v-else class="earc-empty-guide">
          未识别到版本。可点击上方「＋ 新建版本」手工指定版本目录与启动项。
        </div>
      </div>

      <div class="earc-foot">
        <span class="earc-dirty" :class="{ dirty }">
          {{ dirty ? "● 有未保存的更改" : "所有更改均已同步" }}
        </span>
        <div class="earc-foot-btns">
          <button :disabled="saving" @click="requestClose">取消</button>
          <button class="primary" :disabled="saving" @click="saveAll">保存更改</button>
        </div>
      </div>
    </div>
  </div>
</template>
