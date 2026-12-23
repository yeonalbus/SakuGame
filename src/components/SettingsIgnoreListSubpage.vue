<script setup lang="ts">
import { computed, nextTick, ref, watch } from "vue";
import type { BlocklistRow, SaveWatchBlacklistEntry } from "../types";

const props = defineProps<{
  mode: "blocklist" | "watch";
  blocklist: BlocklistRow[];
  watchEntries: SaveWatchBlacklistEntry[];
  busy?: boolean;
}>();

const emit = defineEmits<{
  back: [];
  unblock: [row: BlocklistRow];
  addWatch: [pattern: string];
  removeWatch: [pattern: string];
  resetWatch: [];
}>();

const searchQuery = ref("");
const sortMode = ref<"alpha" | "time">("alpha");
const isAddingRule = ref(false);
const addRuleDraft = ref("");
const addRuleError = ref("");
const inlineInputRef = ref<HTMLInputElement | null>(null);
const searchInputRef = ref<HTMLInputElement | null>(null);

watch(
  () => props.mode,
  () => {
    searchQuery.value = "";
    sortMode.value = "alpha";
    isAddingRule.value = false;
    addRuleDraft.value = "";
    addRuleError.value = "";
  },
);

function compareAlpha(a: string, b: string): number {
  return a.localeCompare(b, "en", { sensitivity: "base" });
}

function sortItems<T>(items: T[], getName: (x: T) => string, getTime: (x: T) => string): T[] {
  return [...items].sort((a, b) => {
    if (sortMode.value === "time") {
      const ta = getTime(a);
      const tb = getTime(b);
      if (ta !== tb) return tb.localeCompare(ta);
    }
    return compareAlpha(getName(a), getName(b));
  });
}

function formatShortTime(v: string): string {
  if (!v) return "—";
  const d = new Date(v);
  if (Number.isNaN(d.getTime())) return v.replace("T", " ").slice(0, 16);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

interface HighlightSegment {
  text: string;
  hit: boolean;
}

function splitHighlight(text: string, query: string): HighlightSegment[] {
  const q = query.trim();
  if (!q) return [{ text, hit: false }];
  const idx = text.toLowerCase().indexOf(q.toLowerCase());
  if (idx === -1) return [{ text, hit: false }];
  const out: HighlightSegment[] = [];
  if (idx > 0) out.push({ text: text.slice(0, idx), hit: false });
  out.push({ text: text.slice(idx, idx + q.length), hit: true });
  if (idx + q.length < text.length) out.push({ text: text.slice(idx + q.length), hit: false });
  return out;
}

function shortVersionName(path: string): string {
  const idx = path.indexOf("/");
  return idx >= 0 ? path.slice(idx + 1) : path;
}

// ---- 目录监听忽略名单（watch）数据 ----
const allUserWatch = computed(() => props.watchEntries.filter((e) => e.source === "user"));
const allDefaultWatch = computed(() => props.watchEntries.filter((e) => e.source === "default"));

const filteredUserWatch = computed(() => {
  const q = searchQuery.value.trim().toLowerCase();
  const list = q
    ? allUserWatch.value.filter((e) => e.pattern.toLowerCase().includes(q))
    : allUserWatch.value;
  return sortItems(
    list,
    (e) => e.pattern,
    (e) => e.added_at,
  );
});

const filteredDefaultWatch = computed(() => {
  const q = searchQuery.value.trim().toLowerCase();
  const list = q
    ? allDefaultWatch.value.filter((e) => e.pattern.toLowerCase().includes(q))
    : allDefaultWatch.value;
  return sortItems(
    list,
    (e) => e.pattern,
    (e) => e.added_at,
  );
});

// ---- 黑名单（blocklist）数据：保留 ABC/ 档案分组 ----
interface BlockGroup {
  key: string;
  latestAt: string;
  items: BlocklistRow[];
}

const filteredBlocklist = computed(() => {
  const q = searchQuery.value.trim().toLowerCase();
  if (!q) return props.blocklist;
  return props.blocklist.filter((r) => r.relative_path.toLowerCase().includes(q));
});

const blockGroups = computed<BlockGroup[]>(() => {
  const map = new Map<string, BlockGroup>();
  for (const row of filteredBlocklist.value) {
    const key =
      row.kind === "game"
        ? row.relative_path
        : (row.relative_path.split("/")[0] ?? row.relative_path);
    let group = map.get(key);
    if (!group) {
      group = { key, latestAt: row.created_at, items: [] };
      map.set(key, group);
    } else if (row.created_at > group.latestAt) {
      group.latestAt = row.created_at;
    }
    group.items.push(row);
  }
  const groups = sortItems(
    [...map.values()],
    (g) => g.key,
    (g) => g.latestAt,
  );
  for (const group of groups) {
    // 组内：档案置顶，版本在后；同类型内按当前排序规则排
    group.items.sort((a, b) => {
      if (a.kind !== b.kind) return a.kind === "game" ? -1 : 1;
      if (sortMode.value === "time" && a.created_at !== b.created_at) {
        return b.created_at.localeCompare(a.created_at);
      }
      return compareAlpha(a.relative_path, b.relative_path);
    });
  }
  return groups;
});

const matchSummary = computed(() => {
  const q = searchQuery.value.trim();
  if (props.mode === "watch") {
    const total = props.watchEntries.length;
    const matched = filteredUserWatch.value.length + filteredDefaultWatch.value.length;
    return q ? `匹配 ${matched} / ${total}` : `共 ${total} 条`;
  }
  const total = props.blocklist.length;
  const matched = filteredBlocklist.value.length;
  return q ? `匹配 ${matched} / ${total}` : `共 ${total} 条`;
});

const userCountBadge = computed(() => {
  const q = searchQuery.value.trim();
  if (props.mode === "watch") {
    return q
      ? `${filteredUserWatch.value.length} / ${allUserWatch.value.length} 条`
      : `${allUserWatch.value.length} 条`;
  }
  return q
    ? `${filteredBlocklist.value.length} / ${props.blocklist.length} 条`
    : `${props.blocklist.length} 条`;
});

const defaultCountBadge = computed(() => {
  const q = searchQuery.value.trim();
  return q
    ? `${filteredDefaultWatch.value.length} / ${allDefaultWatch.value.length} 条`
    : `${allDefaultWatch.value.length} 条`;
});

function clearSearch() {
  searchQuery.value = "";
  void nextTick(() => searchInputRef.value?.focus());
}

function openAddRule() {
  isAddingRule.value = true;
  addRuleDraft.value = "";
  addRuleError.value = "";
  void nextTick(() => inlineInputRef.value?.focus());
}

function cancelAddRule() {
  isAddingRule.value = false;
  addRuleDraft.value = "";
  addRuleError.value = "";
}

function submitAddRule() {
  if (props.busy) return;
  const val = addRuleDraft.value.trim();
  if (!val) {
    addRuleError.value = "请输入文件夹名称或通配前缀";
    void nextTick(() => inlineInputRef.value?.focus());
    return;
  }
  const exists = props.watchEntries.some((e) => e.pattern.toLowerCase() === val.toLowerCase());
  if (exists) {
    addRuleError.value = `规则「${val}」已存在于名单中`;
    void nextTick(() => inlineInputRef.value?.focus());
    return;
  }
  emit("addWatch", val);
  cancelAddRule();
}
</script>

<template>
  <div class="subpage-shell">
    <div class="subpage-header">
      <div class="subpage-header-left">
        <button type="button" class="subpage-back-btn" @click="emit('back')">
          <svg
            width="14"
            height="14"
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="2"
            stroke-linecap="round"
            stroke-linejoin="round"
          >
            <path d="m15 18-6-6 6-6" />
          </svg>
          <span>返回常规</span>
        </button>
        <h3 class="subpage-title">
          {{ mode === "watch" ? "用户目录监听忽略名单（顶层目录）" : "黑名单" }}
        </h3>
      </div>
      <div v-if="mode === 'watch'">
        <button type="button" class="sm danger" :disabled="busy" @click="emit('resetWatch')">
          恢复默认
        </button>
      </div>
    </div>

    <p v-if="mode === 'watch'" class="subpage-desc">
      游玩期自动监听用户目录时，命中这里顶层文件夹名的事件会被直接忽略（大小写不敏感，支持结尾
      <code>*</code> 前缀通配，如 <code>MToolClient_*</code>）。
    </p>
    <p v-else class="subpage-desc">
      删除的档案与版本会保留在这里，避免下次扫描重复判定。取消拉黑会<strong>立即恢复</strong>（档案
      → 主页；版本 → 所属档案），但已丢弃的手填数据（名称 / 编号 / 封面 / 版本配置）不会恢复。
    </p>

    <div class="subpage-toolbar">
      <div class="subpage-search-wrap">
        <svg
          class="subpage-search-icon"
          width="14"
          height="14"
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          stroke-width="2"
          stroke-linecap="round"
          stroke-linejoin="round"
        >
          <circle cx="11" cy="11" r="7" />
          <path d="m20 20-3.5-3.5" />
        </svg>
        <input
          ref="searchInputRef"
          v-model="searchQuery"
          type="text"
          class="subpage-search-input"
          :placeholder="
            mode === 'watch'
              ? '搜索规则关键词（例如 MTool、Tencent、Temp）...'
              : '搜索已拉黑的档案或版本路径...'
          "
        />
        <div class="subpage-search-meta">
          <span class="subpage-search-count">{{ matchSummary }}</span>
          <button
            v-if="searchQuery"
            type="button"
            class="subpage-search-clear"
            title="清空搜索"
            @click="clearSearch"
          >
            <svg
              width="11"
              height="11"
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              stroke-width="2.2"
              stroke-linecap="round"
            >
              <path d="M18 6 6 18M6 6l12 12" />
            </svg>
          </button>
        </div>
      </div>

      <div class="unit-switch" role="group" aria-label="排序方式">
        <button
          type="button"
          :class="{ active: sortMode === 'alpha' }"
          @click="sortMode = 'alpha'"
        >
          字母序 A→Z
        </button>
        <button
          type="button"
          :class="{ active: sortMode === 'time' }"
          @click="sortMode = 'time'"
        >
          添加时间 最新
        </button>
      </div>
    </div>

    <!-- 分区 1：用户添加（始终位于默认上方） -->
    <div class="partition-box">
      <div class="partition-head">
        <div class="partition-head-left">
          <span class="partition-title">用户添加</span>
          <span class="partition-badge user">{{ userCountBadge }}</span>
        </div>
        <span v-if="mode === 'watch'" class="faint">
          点击下方条目行内添加规则，避免与搜索框误触
        </span>
      </div>

      <!-- 监听忽略名单：用户添加区（保持显示，顶部挂单层平铺「+ 添加规则」） -->
      <div v-if="mode === 'watch'" class="flat-list">
        <button
          v-if="!isAddingRule"
          type="button"
          class="add-rule-row"
          :disabled="busy"
          @click="openAddRule"
        >
          <span class="add-rule-row-left">
            <span class="add-rule-plus">
              <svg
                width="12"
                height="12"
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                stroke-width="2.4"
                stroke-linecap="round"
              >
                <path d="M12 5v14M5 12h14" />
              </svg>
            </span>
            <span>添加规则</span>
          </span>
          <span class="faint">输入顶层目录名或前缀通配（如 MToolClient_*）</span>
        </button>

        <div v-else class="add-rule-editor">
          <input
            ref="inlineInputRef"
            v-model="addRuleDraft"
            type="text"
            class="mono"
            placeholder="输入顶层文件夹名或前缀（例如 MToolClient_*）"
            :disabled="busy"
            @keydown.enter.prevent="submitAddRule"
            @keydown.esc.prevent="cancelAddRule"
          />
          <button
            type="button"
            class="primary sm"
            :disabled="busy"
            @click="submitAddRule"
          >
            确认添加
          </button>
          <button type="button" class="sm" :disabled="busy" @click="cancelAddRule">
            取消
          </button>
          <div v-if="addRuleError" class="add-rule-error">{{ addRuleError }}</div>
        </div>

        <div v-if="filteredUserWatch.length === 0" class="subpage-empty-row">
          {{
            searchQuery.trim()
              ? "用户添加区无匹配规则"
              : "暂无用户添加规则，可点击上方「添加规则」"
          }}
        </div>

        <div v-for="item in filteredUserWatch" :key="item.pattern" class="flat-item">
          <div class="flat-item-main">
            <span class="mono rule-name">
              <template v-for="(seg, idx) in splitHighlight(item.pattern, searchQuery)" :key="idx">
                <mark v-if="seg.hit" class="subpage-hl">{{ seg.text }}</mark>
                <template v-else>{{ seg.text }}</template>
              </template>
            </span>
            <span v-if="item.pattern.endsWith('*')" class="rule-wildcard-tag">前缀通配</span>
          </div>
          <div class="flat-item-right">
            <span class="subpage-item-time" title="添加时间">
              {{ formatShortTime(item.added_at) }}
            </span>
            <button
              type="button"
              class="subpage-remove-btn"
              title="移除"
              :disabled="busy"
              @click="emit('removeWatch', item.pattern)"
            >
              <svg
                width="13"
                height="13"
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                stroke-width="2"
                stroke-linecap="round"
              >
                <path d="M18 6 6 18M6 6l12 12" />
              </svg>
            </button>
          </div>
        </div>
      </div>

      <!-- 黑名单：保留 ABC/ 档案分组结构 -->
      <template v-else>
        <div v-if="blockGroups.length === 0" class="flat-list">
          <div class="subpage-empty-row">
            {{ searchQuery.trim() ? "未找到匹配的黑名单条目" : "黑名单为空" }}
          </div>
        </div>

        <div v-for="g in blockGroups" :key="g.key" class="block-group">
          <div class="block-group-head">
            <span class="block-group-name mono">
              <template v-for="(seg, idx) in splitHighlight(g.key, searchQuery)" :key="idx">
                <mark v-if="seg.hit" class="subpage-hl">{{ seg.text }}</mark>
                <template v-else>{{ seg.text }}</template>
              </template>/
            </span>
            <span class="faint">{{ g.items.length }} 条</span>
          </div>
          <div v-for="row in g.items" :key="row.id" class="block-row">
            <span class="tag" :class="row.kind === 'game' ? 'ok' : ''">
              {{ row.kind === "game" ? "档案" : "版本" }}
            </span>
            <span class="mono block-path" :title="row.relative_path">
              <template
                v-for="(seg, idx) in splitHighlight(
                  row.kind === 'game' ? row.relative_path : shortVersionName(row.relative_path),
                  searchQuery,
                )"
                :key="idx"
              >
                <mark v-if="seg.hit" class="subpage-hl">{{ seg.text }}</mark>
                <template v-else>{{ seg.text }}</template>
              </template>
            </span>
            <span class="subpage-item-time">{{ formatShortTime(row.created_at) }}</span>
            <button type="button" class="sm" @click="emit('unblock', row)">取消拉黑</button>
          </div>
        </div>
      </template>
    </div>

    <!-- 分区 2：默认（仅监听忽略名单显示；黑名单无默认数据时不显示） -->
    <div v-if="mode === 'watch'" class="partition-box">
      <div class="partition-head">
        <div class="partition-head-left">
          <span class="partition-title">默认</span>
          <span class="partition-badge">{{ defaultCountBadge }}</span>
        </div>
        <span class="faint">内置规则（历史缺失时间按本次启动时间初始化）</span>
      </div>
      <div class="flat-list">
        <div v-if="filteredDefaultWatch.length === 0" class="subpage-empty-row">
          {{
            searchQuery.trim()
              ? "默认区无匹配规则"
              : "默认规则为空（可点击右上角「恢复默认」）"
          }}
        </div>
        <div v-for="item in filteredDefaultWatch" :key="item.pattern" class="flat-item">
          <div class="flat-item-main">
            <span class="mono rule-name">
              <template v-for="(seg, idx) in splitHighlight(item.pattern, searchQuery)" :key="idx">
                <mark v-if="seg.hit" class="subpage-hl">{{ seg.text }}</mark>
                <template v-else>{{ seg.text }}</template>
              </template>
            </span>
            <span v-if="item.pattern.endsWith('*')" class="rule-wildcard-tag">前缀通配</span>
          </div>
          <div class="flat-item-right">
            <span class="subpage-item-time" title="初始化时间">
              {{ formatShortTime(item.added_at) }}
            </span>
            <button
              type="button"
              class="subpage-remove-btn"
              title="移除"
              :disabled="busy"
              @click="emit('removeWatch', item.pattern)"
            >
              <svg
                width="13"
                height="13"
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                stroke-width="2"
                stroke-linecap="round"
              >
                <path d="M18 6 6 18M6 6l12 12" />
              </svg>
            </button>
          </div>
        </div>
      </div>
    </div>
  </div>
</template>
