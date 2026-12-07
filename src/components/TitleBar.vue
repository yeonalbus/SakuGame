<script setup lang="ts">
import { onMounted, onUnmounted, ref } from "vue";
import { getCurrentWindow } from "@tauri-apps/api/window";

const isMaximized = ref(false);
let unlistenResize: (() => void) | null = null;

async function syncMaximized() {
  try {
    isMaximized.value = await getCurrentWindow().isMaximized();
  } catch {
    // 非 Tauri 环境（纯浏览器预览）忽略
  }
}

async function minimizeWindow() {
  try {
    await getCurrentWindow().minimize();
  } catch {
    // 忽略
  }
}

async function toggleMaximizeWindow() {
  try {
    const win = getCurrentWindow();
    await win.toggleMaximize();
    isMaximized.value = await win.isMaximized();
  } catch {
    // 忽略
  }
}

async function closeWindow() {
  try {
    await getCurrentWindow().close();
  } catch {
    // 忽略
  }
}

onMounted(async () => {
  await syncMaximized();
  try {
    unlistenResize = await getCurrentWindow().onResized(() => {
      void syncMaximized();
    });
  } catch {
    // 忽略
  }
});

onUnmounted(() => {
  if (unlistenResize) {
    unlistenResize();
    unlistenResize = null;
  }
});
</script>

<template>
  <header class="topbar" data-tauri-drag-region>
    <div class="win-controls">
      <button
        type="button"
        class="win-btn"
        tabindex="-1"
        aria-label="最小化"
        title="最小化"
        @click="minimizeWindow"
      >
        <svg width="11" height="11" viewBox="0 0 11 11" aria-hidden="true">
          <path d="M1.5 5.5h8" stroke="currentColor" stroke-width="1" fill="none" />
        </svg>
      </button>

      <button
        type="button"
        class="win-btn"
        tabindex="-1"
        :aria-label="isMaximized ? '向下还原' : '最大化'"
        :title="isMaximized ? '向下还原' : '最大化'"
        @click="toggleMaximizeWindow"
      >
        <svg v-if="isMaximized" width="11" height="11" viewBox="0 0 11 11" aria-hidden="true">
          <path
            d="M3.5 3.5V1.5h6v6h-2M1.5 3.5h6v6h-6z"
            stroke="currentColor"
            stroke-width="1"
            fill="none"
          />
        </svg>
        <svg v-else width="11" height="11" viewBox="0 0 11 11" aria-hidden="true">
          <rect
            x="1.5"
            y="1.5"
            width="8"
            height="8"
            stroke="currentColor"
            stroke-width="1"
            fill="none"
          />
        </svg>
      </button>

      <button
        type="button"
        class="win-btn close"
        tabindex="-1"
        aria-label="关闭"
        title="关闭"
        @click="closeWindow"
      >
        <svg width="11" height="11" viewBox="0 0 11 11" aria-hidden="true">
          <path d="M2 2l7 7M9 2L2 9" stroke="currentColor" stroke-width="1" fill="none" />
        </svg>
      </button>
    </div>
  </header>
</template>
