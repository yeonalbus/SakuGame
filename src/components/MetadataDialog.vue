<script setup lang="ts">
import { ref, computed, watch, onMounted, onUnmounted } from "vue";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { api, errorText, onMetadataProgress } from "../api";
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

const phase = ref<DialogPhase>("search");
const keyword = ref("");
const searching = ref(false);
const searchState = ref<"idle" | "results" | "empty" | "error">("idle");
const searchError = ref("");
const results = ref<MetadataSearchItem[]>([]);

// Loading 态
const activeWorkno = ref("");
const progressText = ref("正在获取 DLsite 商品信息...");
const progressPct = ref(15);

// 冲突对比态
const sessionId = ref("");
const conflicts = ref<MetadataConflictField[]>([]);
const choices = ref<Record<string, "old" | "new">>({});
const expandedFolds = ref<Record<string, boolean>>({});
const resolving = ref(false);

let unlistenProgress: UnlistenFn | null = null;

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
  },
);

onMounted(async () => {
  unlistenProgress = await onMetadataProgress((ev: MetadataProgressEvent) => {
    if (ev.game_id !== props.gameId) return;
    progressText.value = ev.stage;
    progressPct.value = ev.total > 0 ? Math.min(100, Math.round((ev.done / ev.total) * 100)) : 20;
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
  searching.value = true;
  searchError.value = "";
  try {
    const items = await api.searchDlsiteMetadata(kw);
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
  activeWorkno.value = item.workno;
  progressText.value = "正在获取 DLsite 商品信息...";
  progressPct.value = 12;
  phase.value = "loading";

  try {
    const outcome = await api.fetchDlsiteMetadata(props.gameId, item.workno);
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
    }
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
  <div v-if="open" class="meta-mask" @click.self="handleMaskClick">
    <div class="meta-dialog">
      <div class="meta-dialog-head">
        <div class="meta-dialog-title">
          <span v-if="phase === 'search'">下载在线元数据</span>
          <span v-else-if="phase === 'loading'">元数据获取中</span>
          <span v-else>冲突检查与覆写确认</span>
          <span class="meta-source-pill">
            {{ phase === "search" ? "数据源：DLsite" : activeWorkno || "DLsite" }}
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
        <div class="meta-results-box">
          <div v-if="searching" class="meta-empty-tip">正在检索 DLsite...</div>
          <div v-else-if="searchState === 'idle'" class="meta-empty-tip">
            请在下方输入 DLsite 作品编号（如 RJ01452332 / VJ011095）或游戏关键词开始检索
          </div>
          <div v-else-if="searchState === 'empty'" class="meta-empty-tip">
            <div class="meta-tip-title">未找到匹配结果</div>
            <div>搜索不到内容，请检查关键词或确认代理地区是日区</div>
          </div>
          <div v-else-if="searchState === 'error'" class="meta-empty-tip error">
            <div class="meta-tip-title">网络请求失败</div>
            <div>{{ searchError }}</div>
          </div>
          <template v-else>
            <div
              v-for="item in results"
              :key="item.workno"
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
            placeholder="输入 DLsite 作品编号（RJ/VJ）或游戏关键词..."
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
