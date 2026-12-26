<script setup lang="ts">
import { ref, computed, watch, onMounted, onUnmounted } from "vue";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { api, errorText, onMetadataProgress } from "../api";
import { askConfirm } from "../confirm";
import type {
  MetadataConflictChoice,
  MetadataConflictField,
  MetadataProgressEvent,
  MetadataSearchItem,
} from "../types";

const props = defineProps<{
  open: boolean;
  gameId: number;
  initialQuery?: string;
}>();

const emit = defineEmits<{
  close: [];
  saved: [message: string];
  toast: [text: string, error?: boolean];
}>();

type DialogPhase = "search" | "loading" | "conflict";

interface SourceOption {
  id: string;
  label: string;
  builtin: boolean;
  subSources: { id: string; badge: string }[];
  urlPatterns: string[];
  idPatterns: string[];
}

/** 内置数据源：仅 Steam；其他数据源由已启用扩展插件提供（规格 §2.4） */
const BUILTIN_SOURCES: SourceOption[] = [
  {
    id: "steam",
    label: "Steam",
    builtin: true,
    subSources: [],
    urlPatterns: [],
    idPatterns: [],
  },
];

const phase = ref<DialogPhase>("search");
const source = ref<string>("steam");
const sources = ref<SourceOption[]>([...BUILTIN_SOURCES]);
const keyword = ref("");
const searching = ref(false);
const searchState = ref<"idle" | "results" | "empty" | "error">("idle");
const searchError = ref("");
const results = ref<MetadataSearchItem[]>([]);
/** 子源筛选：`all` 或具体子源 id（插件 sub_sources） */
const subFilter = ref<string>("all");
/** Steam 日志抓取范围（从设置页读取默认值，弹窗内仅临时微调本次抓取） */
const tempSteamChangelogTypes = ref<number[]>([12, 13, 14]);
const STEAM_CHANGELOG_TYPE_OPTIONS: { id: number; label: string }[] = [
  { id: 14, label: "大型更新 (14)" },
  { id: 13, label: "常规更新 (13)" },
  { id: 12, label: "小型更新/补丁 (12)" },
  { id: 28, label: "开发者新闻 (28)" },
];

function toggleTempSteamType(id: number) {
  if (tempSteamChangelogTypes.value.includes(id)) {
    tempSteamChangelogTypes.value = tempSteamChangelogTypes.value.filter((x) => x !== id);
  } else {
    tempSteamChangelogTypes.value = [...tempSteamChangelogTypes.value, id];
  }
}

// Loading 态
const activeWorkno = ref("");
const progressText = ref("");
const progressPct = ref(15);
const downloadedBytes = ref(0);
const knownTotalBytes = ref(0);
const speedBps = ref(0);
const activeCount = ref(0);
const hasTransferStats = ref(false);

function formatTransferBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

function formatTransferSpeed(bps: number): string {
  if (bps <= 0) return "0 KB/s";
  if (bps < 1024 * 1024) return `${Math.round(bps / 1024)} KB/s`;
  return `${(bps / (1024 * 1024)).toFixed(1)} MB/s`;
}

// 冲突对比态
const sessionId = ref("");
const conflicts = ref<MetadataConflictField[]>([]);
const choices = ref<Record<string, "old" | "new">>({});
const expandedFolds = ref<Record<string, boolean>>({});
const resolving = ref(false);

let unlistenProgress: UnlistenFn | null = null;

/** 当前数据源（含子源定义） */
const activeSource = computed<SourceOption>(
  () => sources.value.find((s) => s.id === source.value) ?? sources.value[0],
);

/** 动态加载插件数据源（规格 §2.4：内置 Steam + 已启用插件 providers） */
async function loadPluginSources() {
  try {
    const providers = await api.getActiveProviders();
    const extras: SourceOption[] = providers.map((p) => ({
      id: p.id,
      label: p.label,
      builtin: false,
      subSources: p.subSources ?? [],
      urlPatterns: p.urlPatterns ?? [],
      idPatterns: p.idPatterns ?? [],
    }));
    sources.value = [...BUILTIN_SOURCES, ...extras];
  } catch {
    sources.value = [...BUILTIN_SOURCES];
  }
  if (!sources.value.some((s) => s.id === source.value)) {
    source.value = sources.value[0]?.id ?? "steam";
  }
}

function sourceLabelOf(itemSource: string): string {
  for (const s of sources.value) {
    if (s.id === itemSource || s.subSources.some((x) => x.id === itemSource)) return s.label;
  }
  return itemSource;
}

function badgeOf(item: MetadataSearchItem): string {
  for (const s of sources.value) {
    const sub = s.subSources.find((x) => x.id === item.source);
    if (sub) return `[${sub.badge}]`;
  }
  return "";
}

function compilePluginRegex(pattern: string): RegExp {
  if (pattern.includes("(?i)")) {
    return new RegExp(pattern.replace(/\(\?i\)/g, ""), "i");
  }
  return new RegExp(pattern);
}

/** 从粘贴内容识别数据源（规格 L3.2；内置仅 Steam 链接，插件源由 url_patterns / id_patterns 动态匹配） */
function detectSourceFromInput(text: string): string | null {
  if (/store\.steampowered\.com\/app\/\d+/.test(text)) return "steam";
  for (const s of sources.value) {
    if (s.builtin) continue;
    for (const pattern of [...s.urlPatterns, ...s.idPatterns]) {
      try {
        if (compilePluginRegex(pattern).test(text)) return s.id;
      } catch {
        /* 非法正则忽略，不阻塞识别 */
      }
    }
  }
  return null;
}

const filteredResults = computed(() => {
  const subs = activeSource.value?.subSources ?? [];
  if (subs.length === 0 || subFilter.value === "all") return results.value;
  return results.value.filter((r) => r.source === subFilter.value);
});

function switchSource(tab: string) {
  if (source.value === tab) return;
  source.value = tab;
  results.value = [];
  searchState.value = "idle";
  subFilter.value = "all";
  // 切换数据源时保留搜索框内容（规格 L2.1）
}

watch(
  () => props.open,
  (isOpen) => {
    if (!isOpen) return;
    phase.value = "search";
    keyword.value = props.initialQuery ?? "";
    searchState.value = "idle";
    searchError.value = "";
    results.value = [];
    conflicts.value = [];
    choices.value = {};
    expandedFolds.value = {};
    sessionId.value = "";
    subFilter.value = "all";
    // v0.4.0：先刷新插件数据源，再自动识别目录编号 / 清洗游戏名并预填（规格 L2.1.4 / §2.4）
    void (async () => {
      try {
        tempSteamChangelogTypes.value = await api.getSteamChangelogTypes();
      } catch {
        tempSteamChangelogTypes.value = [12, 13, 14];
      }
      await loadPluginSources();
      await bootstrapHint();
    })();
  },
);

async function bootstrapHint() {
  try {
    const hint = await api.detectGameSearchHint(props.gameId);
    if (!props.open) return;
    const suggested = hint.suggested_source;
    if (suggested && sources.value.some((s) => s.id === suggested)) {
      source.value = suggested;
    }
    keyword.value = hint.query;
    // 命中编号 → 精确直查；清洗后的游戏名 → 关键词搜索（后端按输入形态自动分流）
    if (hint.query.trim()) {
      void doSearch();
    }
  } catch {
    /* 识别失败不阻塞手动搜索 */
  }
}

onMounted(async () => {
  unlistenProgress = await onMetadataProgress((ev: MetadataProgressEvent) => {
    if (ev.game_id !== props.gameId) return;
    progressText.value = ev.stage;
    progressPct.value = ev.total > 0 ? Math.min(100, Math.round((ev.done / ev.total) * 100)) : 20;
    downloadedBytes.value = ev.downloaded_bytes ?? 0;
    knownTotalBytes.value = ev.known_total_bytes ?? 0;
    speedBps.value = ev.speed_bps ?? 0;
    activeCount.value = ev.active_count ?? 0;
    if (
      downloadedBytes.value > 0 ||
      knownTotalBytes.value > 0 ||
      activeCount.value > 0
    ) {
      hasTransferStats.value = true;
    }
  });
});

onUnmounted(() => {
  unlistenProgress?.();
});

const isLockedLoading = computed(() => phase.value === "loading");

function handleMaskClick() {
  if (isLockedLoading.value) return;
  if (phase.value === "conflict") {
    void cancelConflict();
    return;
  }
  emit("close");
}

async function doSearch() {
  const kw = keyword.value.trim();
  if (!kw || searching.value) return;
  const fromUrl = detectSourceFromInput(kw);
  if (fromUrl) switchSource(fromUrl);
  searching.value = true;
  searchError.value = "";
  try {
    const items = await api.searchMetadata(source.value, kw);
    results.value = items;
    searchState.value = items.length > 0 ? "results" : "empty";
  } catch (e) {
    searchState.value = "error";
    searchError.value = errorText(e);
  } finally {
    searching.value = false;
  }
}

async function pickResult(item: MetadataSearchItem) {
  const badge = badgeOf(item);
  activeWorkno.value = badge ? `${item.workno} ${badge}` : item.workno;
  progressText.value = `正在获取 ${sourceLabelOf(item.source)} 商品信息...`;
  progressPct.value = 12;
  downloadedBytes.value = 0;
  knownTotalBytes.value = 0;
  speedBps.value = 0;
  activeCount.value = 0;
  hasTransferStats.value = false;
  phase.value = "loading";

  try {
    const steamTypesArg = item.source === "steam" ? tempSteamChangelogTypes.value : null;
    let outcome = await api.fetchMetadata(
      props.gameId,
      item.source,
      item.workno,
      false,
      steamTypesArg,
    );
    // 跨主源（Steam 与插件数据源之间切换）：后端返回 needs_overwrite，确认后整条覆盖
    if (outcome.status === "needs_overwrite") {
      const ok = await askConfirm(
        "切换数据源将整条覆盖在线元数据",
        "当前档案已有其他数据源的在线元数据。确认后将清理旧的本地封面 / 样本图 / 视频缓存，写入新数据源的完整元数据。",
        { confirmText: "整条覆盖", danger: true },
      );
      if (!ok) {
        phase.value = "search";
        return;
      }
      outcome = await api.fetchMetadata(
        props.gameId,
        item.source,
        item.workno,
        true,
        steamTypesArg,
      );
    }
    if (outcome.status === "cancelled") {
      phase.value = "search";
      emit("toast", "已取消元数据下载");
      return;
    }
    if (outcome.status === "applied") {
      emit(
        "saved",
        outcome.auto_filled_count === 0 && outcome.skipped_same_count > 0
          ? "元数据与本地完全一致，已跳过重复下载"
          : "在线元数据已保存",
      );
      emit("close");
      return;
    }
    if (outcome.status === "conflict" && outcome.session_id) {
      sessionId.value = outcome.session_id;
      conflicts.value = outcome.conflicts;
      const map: Record<string, "old" | "new"> = {};
      for (const c of outcome.conflicts) {
        map[c.key] = "old"; // 默认选中原本内容
      }
      choices.value = map;
      phase.value = "conflict";
      return;
    }
    phase.value = "search";
  } catch (e) {
    phase.value = "search";
    emit("toast", errorText(e), true);
  }
}

async function cancelDownload() {
  try {
    await api.cancelMetadataFetch();
    progressText.value = "正在取消并清理暂存文件...";
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

function selectChoice(key: string, side: "old" | "new") {
  choices.value = { ...choices.value, [key]: side };
}

function toggleFold(key: string) {
  expandedFolds.value = { ...expandedFolds.value, [key]: !expandedFolds.value[key] };
}

async function confirmConflict() {
  if (!sessionId.value || resolving.value) return;
  resolving.value = true;
  try {
    const payload: MetadataConflictChoice[] = conflicts.value.map((c) => ({
      key: c.key,
      choice: choices.value[c.key] ?? "old",
    }));
    await api.resolveMetadataConflict(sessionId.value, payload);
    emit("saved", "已按选择保存元数据更改");
    emit("close");
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    resolving.value = false;
  }
}

async function cancelConflict() {
  if (sessionId.value) {
    try {
      await api.cancelMetadataConflict(sessionId.value);
    } catch {
      /* 清理失败不阻塞关闭 */
    }
  }
  emit("saved", "已保留原本内容，自动补全的空缺字段已保留");
  emit("close");
}
</script>

<template>
  <div v-if="open" class="meta-mask" v-mask-close="handleMaskClick">
    <div class="meta-dialog">
      <div class="meta-dialog-head">
        <div class="meta-dialog-title">
          <span v-if="phase === 'search'">下载在线元数据</span>
          <span v-else-if="phase === 'loading'">元数据获取中</span>
          <span v-else>冲突检查与覆写确认</span>
          <span class="meta-source-pill">
            {{
              phase === "search"
                ? "数据源：" + activeSource.label
                : activeWorkno || activeSource.label
            }}
          </span>
        </div>
        <button
          v-if="phase === 'search'"
          class="sm"
          @click="emit('close')"
        >
          关闭
        </button>
        <button
          v-else-if="phase === 'conflict'"
          class="sm"
          @click="cancelConflict"
        >
          ✕
        </button>
      </div>

      <!-- 1. 搜索态 -->
      <div v-if="phase === 'search'" class="meta-dialog-body">
        <div class="meta-source-tabs">
          <button
            v-for="s in sources"
            :key="s.id"
            type="button"
            class="meta-source-tab"
            :class="{ active: source === s.id }"
            :disabled="searching"
            @click="switchSource(s.id)"
          >
            {{ s.label }}
          </button>
        </div>

        <div v-if="source === 'steam'" class="meta-source-tip">
          Steam 搜索单次最多返回 10 条且受商店登记语种影响；若未命中可换中 / 英文名，或直接粘贴 Steam 链接 / AppID。
        </div>
        <div v-if="source === 'steam'" class="meta-filter-bar">
          <span class="meta-filter-label">日志范围</span>
          <button
            v-for="opt in STEAM_CHANGELOG_TYPE_OPTIONS"
            :key="opt.id"
            type="button"
            class="meta-filter-chip"
            :class="{ active: tempSteamChangelogTypes.includes(opt.id) }"
            :disabled="searching"
            @click="toggleTempSteamType(opt.id)"
          >
            {{ tempSteamChangelogTypes.includes(opt.id) ? "✓ " : "" }}{{ opt.label }}
          </button>
        </div>
        <div v-if="activeSource.subSources.length" class="meta-filter-bar">
          <span class="meta-filter-label">子源筛选</span>
          <button
            type="button"
            class="meta-filter-chip"
            :class="{ active: subFilter === 'all' }"
            @click="subFilter = 'all'"
          >
            全部
          </button>
          <button
            v-for="sub in activeSource.subSources"
            :key="sub.id"
            type="button"
            class="meta-filter-chip"
            :class="{ active: subFilter === sub.id }"
            @click="subFilter = sub.id"
          >
            仅 {{ sub.badge }}
          </button>
        </div>

        <div class="meta-results-box">
          <div v-if="searching" class="meta-empty-tip">正在检索 {{ activeSource.label }}...</div>
          <div v-else-if="searchState === 'idle'" class="meta-empty-tip">
            <template v-if="source === 'steam'">
              输入 Steam AppID（如 4419990）、商店链接或游戏关键词开始检索
            </template>
            <template v-else>
              输入作品编号、链接或关键词开始检索（数据源：{{ activeSource.label }}）
            </template>
          </div>
          <div v-else-if="searchState === 'empty'" class="meta-empty-tip">
            <div class="meta-tip-title">未找到匹配结果</div>
            <div>搜索不到内容，请检查关键词、编号或确认代理地区是日区</div>
          </div>
          <div v-else-if="searchState === 'error'" class="meta-empty-tip error">
            <div class="meta-tip-title">网络请求失败</div>
            <div>{{ searchError }}</div>
          </div>
          <template v-else>
            <div
              v-for="item in filteredResults"
              :key="item.source + ':' + item.workno"
              class="meta-result-item"
              @click="pickResult(item)"
            >
              <div class="meta-result-thumb">
                <img v-if="item.thumb_url" :src="item.thumb_url" alt="" />
                <span v-else>无图</span>
              </div>
              <div class="meta-result-info">
                <div class="meta-result-head">
                  <span class="meta-code-pill">{{ item.workno }}</span>
                  <span
                    v-if="badgeOf(item)"
                    class="meta-badge"
                  >
                    {{ badgeOf(item) }}
                  </span>
                  <span class="meta-result-title">{{ item.title }}</span>
                </div>
                <div class="meta-result-intro">
                  {{ item.intro || item.maker_name || "点击下载该作品元数据" }}
                </div>
              </div>
            </div>
          </template>
        </div>

        <form class="meta-search-bar" @submit.prevent="doSearch">
          <input
            v-model="keyword"
            type="text"
            placeholder="作品编号 / 作品链接 / 游戏关键词（粘贴任一平台链接会自动切源）"
            autofocus
          />
          <button type="submit" class="primary" :disabled="searching || !keyword.trim()">
            {{ searching ? "搜索中..." : "搜索" }}
          </button>
        </form>
      </div>

      <!-- 2. 下载中 Loading 态 -->
      <div v-else-if="phase === 'loading'" class="meta-dialog-body">
        <div class="meta-loading-panel">
          <div class="meta-spinner" />
          <div class="meta-loading-stage">{{ progressText }}</div>
          <div class="meta-progress-wrap">
            <div class="meta-progress-fill" :style="{ width: progressPct + '%' }" />
          </div>
          <div v-if="hasTransferStats" class="meta-loading-stats">
            <span>
              已下载 {{ formatTransferBytes(downloadedBytes) }}<template v-if="knownTotalBytes > downloadedBytes"> / {{ formatTransferBytes(knownTotalBytes) }}（已探明）</template>
            </span>
            <span>·</span>
            <span :class="{ 'meta-loading-stats-stalled': speedBps === 0 && activeCount > 0 }">
              速度 {{ formatTransferSpeed(speedBps) }}<template v-if="speedBps === 0 && activeCount > 0">（等待响应）</template>
            </span>
            <template v-if="activeCount > 0">
              <span>·</span>
              <span>{{ activeCount }} 项传输中</span>
            </template>
          </div>
          <div class="meta-loading-tip">
            正在写入 SakuMeta 暂存目录，获取期间请勿关闭窗口。如需中止请点击下方按钮。
          </div>
          <button class="danger" @click="cancelDownload">取消下载</button>
        </div>
      </div>

      <!-- 3. 冲突覆写对比态 -->
      <template v-else>
        <div class="meta-dialog-body">
          <div class="meta-conflict-hint">
            默认选中<strong>左侧原本内容</strong>；值完全相同的字段已静默跳过，本地空缺字段已自动填入。点击左/右卡片切换保留项：
          </div>
          <div class="meta-conflict-list">
            <div v-for="c in conflicts" :key="c.key" class="meta-conflict-row">
              <div class="meta-conflict-field">
                <span>{{ c.label }}</span>
                <span class="meta-conflict-picked">
                  当前保留：{{ (choices[c.key] ?? "old") === "old" ? "原本内容" : "新获取内容" }}
                </span>
              </div>
              <div class="meta-cols">
                <div
                  class="meta-choice-card"
                  :class="{ selected: (choices[c.key] ?? 'old') === 'old' }"
                  @click="selectChoice(c.key, 'old')"
                >
                  <div class="meta-choice-label">
                    <span>原本内容（默认）</span>
                    <span>{{ (choices[c.key] ?? "old") === "old" ? "✓ 已选中" : "点击选择" }}</span>
                  </div>
                  <div v-if="c.kind === 'tags'" class="meta-mini-tags">
                    <span v-for="t in c.old_tags" :key="t" class="meta-mini-tag">{{ t }}</span>
                  </div>
                  <div v-else-if="c.kind === 'media'" class="meta-media-preview">
                    <span>{{ c.old_display }}</span>
                  </div>
                  <template v-else-if="c.kind === 'fold'">
                    <div class="meta-fold-body" :class="{ expanded: expandedFolds[c.key] }">
                      {{ c.old_display }}
                    </div>
                    <button
                      type="button"
                      class="meta-fold-toggle"
                      @click.stop="toggleFold(c.key)"
                    >
                      {{ expandedFolds[c.key] ? "收起 ▲" : "展开对比详情 ▼" }}
                    </button>
                  </template>
                  <div v-else class="meta-choice-val">{{ c.old_display }}</div>
                </div>

                <div
                  class="meta-choice-card"
                  :class="{ selected: choices[c.key] === 'new' }"
                  @click="selectChoice(c.key, 'new')"
                >
                  <div class="meta-choice-label">
                    <span>新获取内容</span>
                    <span>{{ choices[c.key] === "new" ? "✓ 已选中" : "点击选择" }}</span>
                  </div>
                  <div v-if="c.kind === 'tags'" class="meta-mini-tags">
                    <span v-for="t in c.new_tags" :key="t" class="meta-mini-tag">{{ t }}</span>
                  </div>
                  <div v-else-if="c.kind === 'media'" class="meta-media-preview">
                    <span>{{ c.new_display }}</span>
                  </div>
                  <template v-else-if="c.kind === 'fold'">
                    <div class="meta-fold-body" :class="{ expanded: expandedFolds[c.key] }">
                      {{ c.new_display }}
                    </div>
                    <button
                      type="button"
                      class="meta-fold-toggle"
                      @click.stop="toggleFold(c.key)"
                    >
                      {{ expandedFolds[c.key] ? "收起 ▲" : "展开对比详情 ▼" }}
                    </button>
                  </template>
                  <div v-else class="meta-choice-val">{{ c.new_display }}</div>
                </div>
              </div>
            </div>
          </div>
        </div>
        <div class="meta-dialog-foot">
          <span class="meta-foot-note">取消将保留原本内容并丢弃冲突的新内容（空缺字段仍保留）</span>
          <div class="meta-foot-btns">
            <button @click="cancelConflict">取消</button>
            <button class="primary" :disabled="resolving" @click="confirmConflict">
              {{ resolving ? "保存中..." : "确认保存" }}
            </button>
          </div>
        </div>
      </template>
    </div>
  </div>
</template>

<style scoped>
.meta-source-tabs {
  display: flex;
  gap: 6px;
  padding: 2px 0 8px;
}

.meta-source-tab {
  font-size: 12px;
  padding: 5px 14px;
  border-radius: 8px;
  background: var(--bg);
  border: 1px solid var(--border);
  color: var(--text);
}

.meta-source-tab.active {
  background: var(--bg-active);
  border-color: var(--accent);
}

.meta-source-tip {
  font-size: 12px;
  color: var(--text-faint);
  padding: 0 2px 6px;
  line-height: 1.5;
}

.meta-filter-bar {
  display: flex;
  align-items: center;
  gap: 6px;
  padding: 0 2px 8px;
}

.meta-filter-label {
  font-size: 12px;
  color: var(--text-faint);
}

.meta-filter-chip {
  font-size: 12px;
  padding: 3px 10px;
  border-radius: 6px;
  background: var(--bg);
  border: 1px solid var(--border);
  color: var(--text);
}

.meta-filter-chip.active {
  background: var(--bg-active);
  border-color: var(--accent);
}

.meta-badge {
  font-size: 11px;
  padding: 1px 6px;
  border-radius: 5px;
  border: 1px solid var(--accent-dim);
  color: var(--accent);
}

.meta-badge.mono {
  border-color: var(--border);
  color: var(--text-faint);
}

.meta-loading-stats {
  display: flex;
  flex-wrap: wrap;
  justify-content: center;
  align-items: center;
  gap: 6px;
  font-size: 12px;
  color: var(--text-faint);
  font-variant-numeric: tabular-nums;
}

.meta-loading-stats-stalled {
  color: var(--warn, #e0a040);
}
</style>
