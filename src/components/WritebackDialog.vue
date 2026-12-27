<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { api, errorText, formatBytes } from "../api";
import type {
  AlterRef,
  CandidateFile,
  DetectedUserPathCandidate,
  VersionDetectedUserPaths,
  WritebackCandidates,
} from "../types";

const props = defineProps<{ taskId: number; open: boolean }>();
const emit = defineEmits<{
  close: [];
  confirmed: [];
  toast: [text: string, error?: boolean];
}>();

const plan = ref<WritebackCandidates | null>(null);
const detected = ref<VersionDetectedUserPaths | null>(null);
const chosenTarget = ref<Record<string, string>>({});
const loading = ref(false);
const busy = ref(false);
const checked = ref<Record<string, boolean>>({});
const collapsed = ref<Record<string, boolean>>({});

function keyOf(scope: string, rel: string) {
  return `${scope}::${rel}`;
}

async function load() {
  if (!props.open || !props.taskId) return;
  loading.value = true;
  try {
    const p = await api.getWritebackPlan(props.taskId);
    plan.value = p;
    if (p.user_path_state === "unset") {
      try {
        const det = await api.getVersionDetectedUserPaths(p.version_id);
        detected.value = det;
        const targets: Record<string, string> = {};
        for (const c of det.candidates) {
          targets[c.full_path] = c.full_path;
        }
        chosenTarget.value = targets;
      } catch {
        detected.value = null;
      }
    } else {
      detected.value = null;
    }
    const next: Record<string, boolean> = {};
    for (const f of p.files) {
      // 已入库且内容变更（required）不进勾选列表，确认时后端自动带上；
      // 其余是需要用户判别的未入库文件，默认全选（可取消）
      if (f.required) continue;
      next[keyOf(f.scope, f.rel_path)] = true;
    }
    checked.value = next;
  } catch (e) {
    emit("toast", errorText(e), true);
    emit("close");
  } finally {
    loading.value = false;
  }
}

watch(
  () => [props.open, props.taskId],
  () => {
    if (props.open) void load();
    else {
      plan.value = null;
      detected.value = null;
    }
  },
  { immediate: true },
);

/** 需要用户判别的候选：已入库且内容变更（required）不列出，回写时自动带上 */
const displayFiles = computed(() => (plan.value?.files ?? []).filter((f) => !f.required));

interface DirGroup {
  dir: string;
  files: CandidateFile[];
}

function groupsOf(scope: "bg" | "ud"): DirGroup[] {
  const map = new Map<string, CandidateFile[]>();
  for (const f of displayFiles.value) {
    if (f.scope !== scope) continue;
    const idx = f.rel_path.lastIndexOf("/");
    const dir = idx < 0 ? "." : f.rel_path.slice(0, idx);
    if (!map.has(dir)) map.set(dir, []);
    map.get(dir)!.push(f);
  }
  return [...map.entries()]
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([dir, files]) => ({ dir, files }));
}

const bgGroups = computed(() => groupsOf("bg"));
const udGroups = computed(() => groupsOf("ud"));
const hasFiles = computed(() => displayFiles.value.length > 0);
const isSyncOnly = computed(() => Boolean(plan.value?.keep_cache));
const requiredCount = computed(
  () => plan.value?.files.filter((f) => f.required).length ?? 0,
);

function isChecked(f: CandidateFile) {
  if (f.required) return true;
  return checked.value[keyOf(f.scope, f.rel_path)] !== false;
}

function toggleFile(f: CandidateFile) {
  if (f.required) return;
  const k = keyOf(f.scope, f.rel_path);
  checked.value = { ...checked.value, [k]: !isChecked(f) };
}

function dirState(g: DirGroup) {
  const list = g.files.filter((f) => !f.required);
  if (list.length === 0) return { all: true, none: false, locked: true };
  const on = list.filter((f) => checked.value[keyOf(f.scope, f.rel_path)] !== false).length;
  return { all: on === list.length, none: on === 0, locked: false };
}

function toggleDir(g: DirGroup) {
  const st = dirState(g);
  const target = st.locked ? true : !st.all;
  const next = { ...checked.value };
  for (const f of g.files) {
    if (f.required) continue;
    next[keyOf(f.scope, f.rel_path)] = target;
  }
  checked.value = next;
}

function scopeState(scope: "bg" | "ud") {
  const all = displayFiles.value.filter((f) => f.scope === scope);
  if (all.length === 0) return { all: false, none: true, locked: true };
  const on = all.filter((f) => checked.value[keyOf(f.scope, f.rel_path)] !== false).length;
  return { all: on === all.length, none: on === 0, locked: false };
}

function toggleScope(scope: "bg" | "ud") {
  const st = scopeState(scope);
  const target = st.locked ? true : !st.all;
  const next = { ...checked.value };
  for (const f of displayFiles.value) {
    if (f.scope !== scope) continue;
    next[keyOf(f.scope, f.rel_path)] = target;
  }
  checked.value = next;
}

function toggleDirCollapse(dir: string) {
  collapsed.value = { ...collapsed.value, [dir]: !collapsed.value[dir] };
}

const selection = computed<AlterRef[]>(() => {
  const out: AlterRef[] = [];
  for (const f of plan.value?.files ?? []) {
    if (isChecked(f)) out.push({ scope: f.scope, rel_path: f.rel_path });
  }
  return out;
});

const selectedBytes = computed(() => {
  let sum = 0;
  for (const f of plan.value?.files ?? []) if (isChecked(f)) sum += f.size_bytes;
  return sum;
});

function reasonText(f: CandidateFile) {
  const parts: string[] = [];
  if (f.reason.includes("hash")) parts.push("内容变更");
  if (f.reason.includes("mtime")) parts.push("mtime 变动");
  if (parts.length === 0 && f.reason.includes("new")) parts.push("未入库");
  return parts.join(" · ") || "变动";
}

async function adoptDetectedPath(cand: DetectedUserPathCandidate) {
  if (!plan.value || busy.value) return;
  const target = chosenTarget.value[cand.full_path] || cand.full_path;
  const versionId = plan.value.version_id;
  busy.value = true;
  try {
    await api.setVersionUserPath(versionId, target);
    // 等待后台调度器完成重新检测（回到 waiting_confirm）
    const deadline = Date.now() + 15000;
    let ready = false;
    while (Date.now() < deadline) {
      await new Promise((r) => setTimeout(r, 200));
      const t = await api.getVersionTransfer(versionId);
      if (!t || t.status === "waiting_confirm") {
        ready = true;
        break;
      }
    }
    emit("toast", ready ? "已设置用户路径并完成重检" : "已设置用户路径，正在等待重检");
    await load();
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    busy.value = false;
  }
}

async function openPath(path: string) {
  try {
    await api.openInExplorer(path);
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function ignoreDetectedTopDir(cand: DetectedUserPathCandidate) {
  if (!plan.value || busy.value) return;
  busy.value = true;
  try {
    await api.ignoreSaveWatchTopDir(cand.top_dir, plan.value.version_id);
    detected.value = await api.getVersionDetectedUserPaths(plan.value.version_id);
    emit("toast", `已将顶层目录「${cand.top_dir}」加入监听忽略名单`);
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    busy.value = false;
  }
}

async function confirm() {
  if (!plan.value || busy.value) return;
  busy.value = true;
  try {
    await api.confirmWriteback(props.taskId, selection.value);
    emit("toast", isSyncOnly.value ? "已确认同步存档" : "已确认回写");
    emit("confirmed");
    emit("close");
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    busy.value = false;
  }
}

async function cancel() {
  if (busy.value) return;
  busy.value = true;
  try {
    await api.abortWriteback(props.taskId);
    emit(
      "toast",
      isSyncOnly.value ? "已中止同步，游戏仍保留在缓存池" : "已中止回写，游戏仍保留在缓存池",
    );
    emit("close");
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    busy.value = false;
  }
}
</script>

<template>
  <div v-if="open" class="wb-mask">
    <div class="wb-dialog">
      <header class="wb-head">
        <div>
          <h3>
            {{ isSyncOnly ? "确认同步存档文件" : "确认变更组文件" }}
            <span v-if="plan" class="wb-sub">
              {{ plan.game_name }} · {{ plan.version_label }}
            </span>
          </h3>
          <p class="wb-hint">
            <template v-if="isSyncOnly">
              <template v-if="requiredCount > 0 && hasFiles">
                {{ requiredCount }} 个已入库文件内容已变更，将自动同步；请勾选需要额外存入 HDD 仓库 SakuAlter 的文件（缓存池副本将保留）。
              </template>
              <template v-else-if="requiredCount > 0">
                {{ requiredCount }} 个已入库文件内容已变更，确认后将直接同步至 HDD 仓库（缓存池副本将保留）。
              </template>
              <template v-else-if="hasFiles">
                请勾选需要同步到 HDD 仓库 SakuAlter 的文件（缓存池副本将保留）。
              </template>
              <template v-else>没有检测到需要同步的文件。</template>
            </template>
            <template v-else>
              <template v-if="requiredCount > 0 && hasFiles">
                {{ requiredCount }} 个已入库文件内容已变更，将自动回写；请勾选需要额外存入 SakuAlter 的文件。
              </template>
              <template v-else-if="requiredCount > 0">
                {{ requiredCount }} 个已入库文件内容已变更，确认后将直接回写。
              </template>
              <template v-else-if="hasFiles">请勾选需要存入 SakuAlter 的文件。</template>
              <template v-else-if="plan?.bg_missing">没有检测到需要回写的外部存档，确认后将直接重置为未缓存状态。</template>
              <template v-else>没有检测到需要回写的文件，确认后将直接移除缓存副本。</template>
            </template>
          </p>
        </div>
        <button class="wb-x" title="中止回写" @click="cancel">✕</button>
      </header>

      <div class="wb-body">
        <div v-if="loading" class="wb-empty">读取检测结果…</div>

        <template v-else-if="plan">
          <!-- 状态提示 -->
          <div v-if="plan.bg_missing" class="wb-warn">
            缓存池内游戏目录已丢失，本次仅检测外部用户目录（UD）变动；确认后将回写已选文件并重置为未缓存状态。
          </div>
          <template v-if="plan.user_path_state === 'unset'">
            <div v-if="detected && detected.candidates.length > 0" class="wb-detect-box">
              <div class="wb-detect-head">
                <strong>用户路径未配置 — 检测到以下疑似存档目录</strong>
                <span class="faint">可直接采纳为存档路径并立即重检回写清单</span>
              </div>
              <div
                v-for="cand in detected.candidates"
                :key="cand.full_path"
                class="wb-detect-item"
              >
                <div class="wb-detect-title">
                  <span class="tag">{{ cand.root_label }}</span>
                  <span v-if="cand.source === 'both'" class="tag ok">双重确认</span>
                  <span v-else-if="cand.source === 'fingerprint'" class="tag">引擎指纹</span>
                  <button
                    type="button"
                    class="mono wb-detect-rel link-path"
                    :title="`点击打开：${chosenTarget[cand.full_path] || cand.full_path}`"
                    @click="openPath(chosenTarget[cand.full_path] || cand.full_path)"
                  >
                    {{ cand.rel_path }}
                  </button>
                  <span v-if="cand.log_only" class="tag warn">仅检测到日志，可能无存档</span>
                  <span class="faint">
                    {{ cand.file_count }} 个文件 · {{ formatBytes(cand.total_bytes) }}
                  </span>
                </div>
                <div v-if="cand.sample_files.length > 0" class="wb-detect-samples faint mono">
                  样例：{{ cand.sample_files.slice(0, 4).join(", ") }}
                </div>
                <div v-if="cand.subdirs.length > 0" class="wb-detect-subdirs">
                  <label class="faint">目标层级：</label>
                  <select v-model="chosenTarget[cand.full_path]" class="wb-detect-select">
                    <option :value="cand.full_path">
                      整目录（{{ cand.rel_path }}）
                    </option>
                    <option
                      v-for="sub in cand.subdirs"
                      :key="sub.full_path"
                      :value="sub.full_path"
                    >
                      仅子目录 {{ sub.rel_path }}（{{ sub.file_count }} 项 · {{ formatBytes(sub.total_bytes) }}{{ sub.log_only ? " · 仅日志" : "" }}）
                    </option>
                  </select>
                </div>
                <div class="wb-detect-actions">
                  <button class="primary sm" :disabled="busy" @click="adoptDetectedPath(cand)">
                    设为存档路径并重检
                  </button>
                  <button class="sm" :disabled="busy" @click="ignoreDetectedTopDir(cand)">
                    忽略顶层目录「{{ cand.top_dir }}」
                  </button>
                </div>
              </div>
            </div>
            <div v-else-if="detected && detected.checked_at" class="wb-note">
              用户路径未配置；最近游玩期间未在常见用户目录检测到外部写入（存档可能位于游戏本体目录内）。
            </div>
            <div v-else class="wb-warn">
              用户路径未配置，本次不会追踪/回写用户目录存档（可能丢失存档）
            </div>
          </template>
          <div v-else-if="plan.user_path_state === 'unreachable'" class="wb-warn">
            用户路径不可达：{{ plan.user_path }}，已跳过用户目录检测
          </div>
          <div v-if="!plan.baseline_ready && !plan.bg_missing" class="wb-warn">
            该版本未建立 mtime 基线（v2.1 之前的旧缓存）：游戏本体内的变动无法检测，
            建议先取消并重新搬运一次（搬运会建立基线）。用户路径若已配置，本次仍会列出其全部文件。
          </div>
          <div v-if="requiredCount > 0" class="wb-note">
            {{ requiredCount }} 个已入库文件内容已变更，将自动回写（不在此列出）
          </div>
          <div v-if="plan.hidden_note" class="wb-note">{{ plan.hidden_note }}</div>

          <!-- 游戏本体 -->
          <div class="wb-group">
            <label class="wb-scope">
              <input
                type="checkbox"
                :checked="scopeState('bg').all"
                :disabled="bgGroups.length === 0"
                @change="toggleScope('bg')"
              />
              <span>游戏本体变动</span>
              <span class="faint">{{ bgGroups.reduce((n, g) => n + g.files.length, 0) }} 个文件</span>
            </label>
            <div v-if="bgGroups.length === 0" class="wb-empty-line">无变动</div>
            <div v-for="g in bgGroups" :key="'bg-' + g.dir" class="wb-dir">
              <label class="wb-dir-head">
                <input
                  type="checkbox"
                  :checked="dirState(g).all"
                  @change="toggleDir(g)"
                />
                <button class="wb-dir-name" type="button" @click="toggleDirCollapse('bg-' + g.dir)">
                  {{ g.dir === "." ? "（根目录）" : g.dir }}\
                  <span class="faint">{{ collapsed['bg-' + g.dir] ? "▸" : "▾" }}</span>
                </button>
              </label>
              <div v-if="!collapsed['bg-' + g.dir]" class="wb-files">
                <label v-for="f in g.files" :key="f.rel_path" class="wb-file">
                  <input
                    type="checkbox"
                    :checked="isChecked(f)"
                    :disabled="f.required"
                    @change="toggleFile(f)"
                  />
                  <span class="wb-file-name" :class="{ req: f.required }">
                    {{ f.rel_path.split("/").pop() }}
                  </span>
                  <span class="wb-file-meta">
                    <span v-if="f.required" class="wb-req">自动回写</span>
                    <span v-else>{{ reasonText(f) }}</span>
                    <span class="faint">{{ formatBytes(f.size_bytes) }}</span>
                  </span>
                </label>
              </div>
            </div>
          </div>

          <!-- 用户路径 -->
          <div class="wb-group">
            <label class="wb-scope">
              <input
                type="checkbox"
                :checked="scopeState('ud').all"
                :disabled="udGroups.length === 0"
                @change="toggleScope('ud')"
              />
              <span>用户路径变动</span>
              <span class="faint">
                <template v-if="plan.user_path_state === 'ok'">
                  {{ udGroups.reduce((n, g) => n + g.files.length, 0) }} 个文件
                </template>
                <template v-else>未配置 / 不可达</template>
              </span>
            </label>
            <div v-if="udGroups.length === 0" class="wb-empty-line">无变动</div>
            <div v-for="g in udGroups" :key="'ud-' + g.dir" class="wb-dir">
              <label class="wb-dir-head">
                <input type="checkbox" :checked="dirState(g).all" @change="toggleDir(g)" />
                <button class="wb-dir-name" type="button" @click="toggleDirCollapse('ud-' + g.dir)">
                  {{ g.dir === "." ? "（根目录）" : g.dir }}\
                  <span class="faint">{{ collapsed['ud-' + g.dir] ? "▸" : "▾" }}</span>
                </button>
              </label>
              <div v-if="!collapsed['ud-' + g.dir]" class="wb-files">
                <label v-for="f in g.files" :key="f.rel_path" class="wb-file">
                  <input
                    type="checkbox"
                    :checked="isChecked(f)"
                    :disabled="f.required"
                    @change="toggleFile(f)"
                  />
                  <span class="wb-file-name" :class="{ req: f.required }">
                    {{ f.rel_path.split("/").pop() }}
                  </span>
                  <span class="wb-file-meta">
                    <span v-if="f.required" class="wb-req">自动回写</span>
                    <span v-else>{{ reasonText(f) }}</span>
                    <span class="faint">{{ formatBytes(f.size_bytes) }}</span>
                  </span>
                </label>
              </div>
            </div>
          </div>

          <!-- 删除项 -->
          <div v-if="plan.deleted.length > 0" class="wb-deleted">
            <div class="wb-deleted-title">相对基线已删除（不参与回写）</div>
            <div v-for="d in plan.deleted.slice(0, 20)" :key="d" class="wb-deleted-item">
              {{ d }}
            </div>
            <div v-if="plan.deleted.length > 20" class="faint">
              … 共 {{ plan.deleted.length }} 项
            </div>
          </div>
        </template>
      </div>

      <footer class="wb-foot">
        <span class="faint">
          {{ isSyncOnly ? "未勾选的变动文件本次不会同步，仍保留在缓存池" : "未勾选的变动文件将随缓存清理丢弃" }}
          · 已选 {{ selection.length }} 个 / {{ formatBytes(selectedBytes) }}
        </span>
        <div class="wb-actions">
          <button :disabled="busy" @click="cancel">取消（保持中止）</button>
          <button class="primary" :disabled="busy || !plan" @click="confirm">
            {{ isSyncOnly ? "确认并同步存档" : "确认回写并移出" }}
          </button>
        </div>
      </footer>
    </div>
  </div>
</template>
