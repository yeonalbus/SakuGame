<script setup lang="ts">
import { onMounted, onUnmounted, ref } from "vue";
import {
  clearHistory,
  clearSearch,
  removeHistory,
  searchDraft,
  searchHistory,
  submitSearch,
} from "../homeFilterState";

const wrapEl = ref<HTMLElement | null>(null);
const inputEl = ref<HTMLInputElement | null>(null);
const historyOpen = ref(false);

function onInput(event: Event) {
  searchDraft.value = (event.target as HTMLInputElement).value;
}

/** 唤起历史下拉（无历史时不打开） */
function openHistory() {
  historyOpen.value = searchHistory.value.length > 0;
}

/** 聚焦时若有历史则展开 */
function onFocus() {
  openHistory();
}

/** 已聚焦状态下再次点击输入框也要唤起（focus 事件不会重复触发） */
function onClickInput() {
  if (!historyOpen.value) openHistory();
}

/**
 * 点击历史：以空格拼接到当前输入末尾并保持聚焦。
 * 下拉**保持展开**，方便连续点选多条做增量拼接；收起只由「点击输入框以外」或 Esc 触发。
 */
function pickHistory(entry: string) {
  const current = searchDraft.value;
  searchDraft.value = current.trim() ? `${current.replace(/\s+$/, "")} ${entry}` : entry;
  openHistory();
  inputEl.value?.focus();
}

/** 提交搜索（Enter / 点「搜索」）：用户已发起搜索，收起下拉让出结果区 */
function submit() {
  submitSearch(searchDraft.value);
  historyOpen.value = false;
}

function onClear() {
  clearSearch();
  inputEl.value?.focus();
  openHistory();
}

function dropOne(entry: string) {
  removeHistory(entry);
  if (searchHistory.value.length === 0) historyOpen.value = false;
}

function dropAll() {
  clearHistory();
  historyOpen.value = false;
}

function onDocumentMouseDown(event: MouseEvent) {
  if (!historyOpen.value) return;
  const el = wrapEl.value;
  if (el && event.target instanceof Node && !el.contains(event.target)) {
    historyOpen.value = false;
  }
}

onMounted(() => {
  document.addEventListener("mousedown", onDocumentMouseDown);
});

onUnmounted(() => {
  document.removeEventListener("mousedown", onDocumentMouseDown);
});
</script>

<template>
  <div ref="wrapEl" class="search-wrap">
    <div class="search-box">
      <svg class="search-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
        <circle cx="11" cy="11" r="7" />
        <path d="m20 20-3.5-3.5" />
      </svg>
      <input
        ref="inputEl"
        class="search-input"
        :value="searchDraft"
        placeholder="搜索编号、标题、品牌、原画、脚本、声优、音乐…"
        autocomplete="off"
        @input="onInput"
        @focus="onFocus"
        @click="onClickInput"
        @keydown.enter.prevent="submit"
        @keydown.esc="historyOpen = false"
      />
      <button
        v-if="searchDraft"
        type="button"
        class="search-clear"
        title="清空搜索（不影响筛选与仓库范围）"
        @click="onClear"
      >
        <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2">
          <path d="M18 6 6 18M6 6l12 12" />
        </svg>
      </button>
      <button type="button" class="primary search-submit" @click="submit">搜索</button>
    </div>

    <div v-if="historyOpen && searchHistory.length > 0" class="history-dropdown open">
      <div class="history-head">
        <span>搜索历史（点击增量拼接 · 最多 10 条）</span>
        <button type="button" class="history-clear-all" @click="dropAll">清空历史</button>
      </div>
      <div class="history-list">
        <div
          v-for="entry in searchHistory"
          :key="entry"
          class="history-row"
          @mousedown.prevent="pickHistory(entry)"
        >
          <svg
            class="history-row-icon"
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="2"
          >
            <circle cx="12" cy="12" r="9" />
            <path d="M12 7v5l3 2" />
          </svg>
          <span class="history-row-text" :title="entry">{{ entry }}</span>
          <span class="history-row-tip">点击拼接</span>
          <button
            type="button"
            class="history-row-del"
            title="删除这条历史"
            @click.stop="dropOne(entry)"
          >
            ×
          </button>
        </div>
      </div>
    </div>
  </div>
</template>
