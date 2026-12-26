<script setup lang="ts">
import { nextTick, onBeforeUnmount, ref, watch } from "vue";

const props = withDefaults(
  defineProps<{
    open: boolean;
    title: string;
    busy?: boolean;
    error?: string | null;
  }>(),
  {
    busy: false,
    error: null,
  },
);

const emit = defineEmits<{
  close: [];
  submit: [url: string];
}>();

const urlText = ref("");
const localError = ref<string | null>(null);
const inputRef = ref<HTMLInputElement | null>(null);

watch(
  () => props.open,
  async (val) => {
    if (val) {
      urlText.value = "";
      localError.value = null;
      await nextTick();
      inputRef.value?.focus();
    }
  },
);

function handleClose() {
  if (props.busy) return;
  emit("close");
}

function handleSubmit() {
  if (props.busy) return;
  const trimmed = urlText.value.trim();
  if (!trimmed) {
    localError.value = "请输入图片网址";
    return;
  }
  if (!/^https?:\/\/\S+/i.test(trimmed)) {
    localError.value = "请输入有效的 http:// 或 https:// 图片网址";
    return;
  }
  localError.value = null;
  emit("submit", trimmed);
}

function onKeydown(e: KeyboardEvent) {
  if (!props.open) return;
  if (e.key === "Escape") {
    e.preventDefault();
    e.stopImmediatePropagation();
    handleClose();
  }
}

window.addEventListener("keydown", onKeydown, true);
onBeforeUnmount(() => {
  window.removeEventListener("keydown", onKeydown, true);
});
</script>

<template>
  <Teleport to="body">
    <div v-if="open" class="url-import-mask" v-mask-close="handleClose">
      <div class="url-import-modal" role="dialog" aria-modal="true">
        <div class="url-import-head">
          <h3>{{ title }}</h3>
          <button
            type="button"
            class="url-import-close"
            :disabled="busy"
            title="关闭"
            @click="handleClose"
          >
            ×
          </button>
        </div>

        <div class="url-import-body">
          <label class="url-import-label" for="url-import-input">图片网址</label>
          <input
            id="url-import-input"
            ref="inputRef"
            v-model="urlText"
            type="text"
            class="url-import-input"
            :disabled="busy"
            placeholder="https://cdnimg.hxcy.top/uploads/2026/11/..."
            @input="localError = null"
            @keydown.enter.prevent="handleSubmit"
          />
          <p class="url-import-hint">
            支持 http(s):// 图片链接（jpg / png / webp / gif / bmp，上限 20 MB），将按当前网络代理设置下载到本地
            <span class="mono">SakuMeta/</span> 目录。
          </p>
          <p v-if="localError || error" class="url-import-err">
            {{ localError || error }}
          </p>
        </div>

        <div class="url-import-foot">
          <button type="button" :disabled="busy" @click="handleClose">取消</button>
          <button type="button" class="primary" :disabled="busy" @click="handleSubmit">
            {{ busy ? "下载中…" : "下载并导入" }}
          </button>
        </div>
      </div>
    </div>
  </Teleport>
</template>
