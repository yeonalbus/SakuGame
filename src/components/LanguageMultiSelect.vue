<script setup lang="ts">
/**
 * v0.6.0 v2 · 目标二：版本语言多选控件
 *
 * - 触发框固定单行 34px（与左侧版本名称输入框严格等高），超宽时隐藏多余胶囊并在末尾补 `+N`
 * - 下拉面板：默认 6 项（不可删除）+ 自定义项（带「自定义」微标与删除按钮）+ 底部新增输入行
 * - 自定义词表由父组件持有并传入，保证「现有版本」与「新建草稿」两个实例始终同一份
 * - 删除自定义语言会级联清除所有版本上的该语言，删除成功后 emit `language-deleted`
 *   由父组件同步剔除各草稿中的同名语言（避免脏状态误标）
 */
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { api, errorText } from "../api";
import { askConfirm } from "../confirm";

const props = defineProps<{
  /** 当前已选语言（v-model） */
  modelValue: string[];
  /** 全局自定义语言词表（不含默认 6 项） */
  customLanguages: string[];
}>();
const emit = defineEmits<{
  "update:modelValue": [value: string[]];
  /** 自定义词表已变更（新增 / 删除成功后的最新列表） */
  "custom-languages-change": [list: string[]];
  /** 某自定义语言已被删除（父组件据此从所有草稿中剔除） */
  "language-deleted": [name: string];
  toast: [text: string, error?: boolean];
}>();

const DEFAULT_LANGS = ["机翻", "AI", "汉化", "官中", "日文", "英文"];

const rootRef = ref<HTMLElement | null>(null);
const rowRef = ref<HTMLElement | null>(null);
const open = ref(false);
/** 触发框末尾的 `+N` 计数（0 = 全部放得下） */
const remainCount = ref(0);
const newName = ref("");
const addError = ref("");
const busy = ref(false);

const selectedSet = computed(() => new Set(props.modelValue));

function isCustom(name: string): boolean {
  return props.customLanguages.includes(name);
}

function toggle(name: string) {
  if (selectedSet.value.has(name)) {
    emit(
      "update:modelValue",
      props.modelValue.filter((l) => l !== name),
    );
  } else {
    emit("update:modelValue", [...props.modelValue, name]);
  }
  addError.value = "";
}

async function addCustom() {
  const name = newName.value.trim();
  if (!name) {
    addError.value = "语言名称不能为空";
    return;
  }
  if (
    DEFAULT_LANGS.some((d) => d.toLowerCase() === name.toLowerCase()) ||
    props.customLanguages.some((c) => c.toLowerCase() === name.toLowerCase())
  ) {
    addError.value = `「${name}」已存在`;
    return;
  }
  busy.value = true;
  try {
    const list = await api.addCustomLanguage(name);
    emit("custom-languages-change", list);
    // 新增后自动勾选到当前版本
    if (!props.modelValue.includes(name)) {
      emit("update:modelValue", [...props.modelValue, name]);
    }
    newName.value = "";
    addError.value = "";
  } catch (e) {
    addError.value = errorText(e);
  } finally {
    busy.value = false;
  }
}

async function removeCustom(name: string) {
  busy.value = true;
  try {
    const count = await api.countVersionsUsingLanguage(name);
    const ok = await askConfirm(
      "删除自定义语言",
      count > 0
        ? `当前有 ${count} 个版本正在使用「${name}」，删除将立即生效并从所有版本中一并清除。`
        : `确定删除自定义语言「${name}」？该操作对全局所有版本生效。`,
      { confirmText: "确认删除", danger: true },
    );
    if (!ok) return;
    const list = await api.deleteCustomLanguage(name);
    emit("custom-languages-change", list);
    emit("language-deleted", name);
    emit("toast", `已删除自定义语言：${name}`);
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    busy.value = false;
  }
}

// ---------------------------------------------------------------------------
// 单行溢出截断：超宽时隐藏多余胶囊并在末尾补 +N
// ---------------------------------------------------------------------------

async function fitPills() {
  remainCount.value = 0;
  await nextTick();
  const row = rowRef.value;
  if (!row) return;
  const pills = Array.from(
    row.querySelectorAll<HTMLElement>(".langsel-pill:not(.is-more)"),
  );
  if (pills.length === 0 || row.clientWidth <= 0) return;
  // 先全部恢复显示再测量，避免把上一轮隐藏状态带进本轮计算
  pills.forEach((p) => {
    p.style.display = "";
  });

  const gap = 5;
  let total = 0;
  const widths = pills.map((p, idx) => {
    const w = p.offsetWidth;
    total += w + (idx > 0 ? gap : 0);
    return w;
  });
  if (total <= row.clientWidth) return;

  const reserve = 42; // 预留 +N 胶囊及间距
  const limit = Math.max(0, row.clientWidth - reserve);
  let used = 0;
  let visible = 0;
  for (let i = 0; i < pills.length; i++) {
    const next = widths[i] + (i > 0 ? gap : 0);
    if (used + next <= limit) {
      used += next;
      visible++;
    } else {
      break;
    }
  }
  if (visible === 0) visible = 1; // 至少保留第 1 个（靠 max-width 省略）

  for (let i = visible; i < pills.length; i++) {
    pills[i].style.display = "none";
  }
  remainCount.value = pills.length - visible;
}

watch([() => props.modelValue, () => props.customLanguages], () => void fitPills(), {
  immediate: true,
});

// ---------------------------------------------------------------------------
// 外部点击关闭 / 宽度变化重算
// ---------------------------------------------------------------------------

function onDocMouseDown(e: MouseEvent) {
  if (!open.value) return;
  if (rootRef.value && !rootRef.value.contains(e.target as Node)) {
    open.value = false;
  }
}

let observer: ResizeObserver | null = null;

onMounted(() => {
  document.addEventListener("mousedown", onDocMouseDown);
  if (typeof ResizeObserver !== "undefined" && rootRef.value) {
    observer = new ResizeObserver(() => void fitPills());
    observer.observe(rootRef.value);
  }
});

onBeforeUnmount(() => {
  document.removeEventListener("mousedown", onDocMouseDown);
  observer?.disconnect();
  observer = null;
});
</script>

<template>
  <div ref="rootRef" class="langsel">
    <div
      class="langsel-trigger"
      :class="{ open }"
      :title="modelValue.length ? modelValue.join(' / ') : '选择版本语言'"
      @click="open = !open"
    >
      <span v-if="!modelValue.length" class="langsel-placeholder">
        选择版本语言（可多选）
      </span>
      <div v-else ref="rowRef" class="langsel-pills">
        <span
          v-for="l in modelValue"
          :key="l"
          class="langsel-pill"
          :class="{ 'is-custom': isCustom(l) }"
          :title="l"
        >
          {{ l }}
        </span>
        <span v-if="remainCount > 0" class="langsel-pill is-more">+{{ remainCount }}</span>
      </div>
      <span class="langsel-caret">▾</span>
    </div>

    <div v-if="open" class="langsel-dropdown" @click.stop>
      <div class="langsel-group-label">默认语言（不可删除）</div>
      <div class="langsel-options">
        <label v-for="l in DEFAULT_LANGS" :key="l" class="langsel-opt">
          <input type="checkbox" :checked="selectedSet.has(l)" @change="toggle(l)" />
          <span class="langsel-opt-name">{{ l }}</span>
        </label>
      </div>

      <template v-if="customLanguages.length">
        <div class="langsel-group-label">自定义语言（全局共享）</div>
        <div class="langsel-options">
          <label v-for="l in customLanguages" :key="l" class="langsel-opt">
            <input type="checkbox" :checked="selectedSet.has(l)" @change="toggle(l)" />
            <span class="langsel-opt-name">{{ l }}</span>
            <span class="langsel-opt-badge">自定义</span>
            <button
              type="button"
              class="langsel-opt-del"
              title="删除自定义语言"
              :disabled="busy"
              @click.prevent.stop="removeCustom(l)"
            >
              ×
            </button>
          </label>
        </div>
      </template>

      <div class="langsel-add-row">
        <input
          v-model="newName"
          placeholder="添加自定义语言，如 简中补丁"
          @keydown.enter.prevent="addCustom"
        />
        <button type="button" class="sm primary" :disabled="busy" @click="addCustom">
          添加
        </button>
      </div>
      <div v-if="addError" class="langsel-add-err">✕ {{ addError }}</div>
    </div>
  </div>
</template>
