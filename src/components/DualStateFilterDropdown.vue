<script setup lang="ts">
import { computed, nextTick, ref, watch } from "vue";

export interface DualFilterOption {
  key: string;
  label: string;
  group?: string;
  badge?: string | null;
  r18?: boolean;
  count?: number;
  searchTerms?: string[];
}

interface OptionGroup {
  name: string;
  badge: string | null;
  r18: boolean;
  items: DualFilterOption[];
}

const props = withDefaults(
  defineProps<{
    label: string;
    options: DualFilterOption[];
    include: string[];
    exclude: string[];
    open: boolean;
    searchable?: boolean;
    searchPlaceholder?: string;
    emptyText?: string;
    footerHint?: string;
    align?: "left" | "right";
  }>(),
  {
    searchable: false,
    searchPlaceholder: "输入关键字搜索…",
    emptyText: "暂无可用选项",
    footerHint: "",
    align: "left",
  },
);

const emit = defineEmits<{
  toggleOpen: [];
  close: [];
  "update:include": [next: string[]];
  "update:exclude": [next: string[]];
}>();

const search = ref("");
const searchInputEl = ref<HTMLInputElement | null>(null);

watch(
  () => props.open,
  (isOpen) => {
    if (!isOpen) return;
    search.value = "";
    if (props.searchable) {
      void nextTick(() => searchInputEl.value?.focus());
    }
  },
);

const totalSelected = computed(() => props.include.length + props.exclude.length);
const hasExclude = computed(() => props.exclude.length > 0);
const badgeText = computed(() => {
  if (totalSelected.value === 0) return "";
  return hasExclude.value
    ? `+${props.include.length} -${props.exclude.length}`
    : `${props.include.length}`;
});

const filteredOptions = computed(() => {
  const q = search.value.trim().toLowerCase();
  if (!q) return props.options;
  return props.options.filter(
    (opt) =>
      opt.label.toLowerCase().includes(q) ||
      (opt.searchTerms?.some((t) => t.toLowerCase().includes(q)) ?? false),
  );
});

const hasGroups = computed(() => filteredOptions.value.some((opt) => Boolean(opt.group)));

const groupedOptions = computed<OptionGroup[]>(() => {
  const groups: OptionGroup[] = [];
  const byName = new Map<string, OptionGroup>();
  for (const opt of filteredOptions.value) {
    const name = opt.group ?? "其他";
    let group = byName.get(name);
    if (!group) {
      group = {
        name,
        badge: opt.badge ?? null,
        r18: Boolean(opt.r18),
        items: [],
      };
      byName.set(name, group);
      groups.push(group);
    }
    group.items.push(opt);
  }
  return groups;
});

function isIncluded(key: string): boolean {
  return props.include.includes(key);
}

function isExcluded(key: string): boolean {
  return props.exclude.includes(key);
}

function toggleOp(key: string, op: "inc" | "exc") {
  if (op === "inc") {
    const nextExc = props.exclude.filter((k) => k !== key);
    const nextInc = props.include.includes(key)
      ? props.include.filter((k) => k !== key)
      : [...props.include, key];
    if (nextExc.length !== props.exclude.length) emit("update:exclude", nextExc);
    emit("update:include", nextInc);
  } else {
    const nextInc = props.include.filter((k) => k !== key);
    const nextExc = props.exclude.includes(key)
      ? props.exclude.filter((k) => k !== key)
      : [...props.exclude, key];
    if (nextInc.length !== props.include.length) emit("update:include", nextInc);
    emit("update:exclude", nextExc);
  }
}

function clearAll() {
  emit("update:include", []);
  emit("update:exclude", []);
}
</script>

<template>
  <div class="df-wrap">
    <button
      type="button"
      class="df-trigger"
      :class="{ open, 'has-active': totalSelected > 0 }"
      role="combobox"
      :aria-expanded="open"
      @click.stop="emit('toggleOpen')"
    >
      <span>{{ label }}</span>
      <span v-if="totalSelected > 0" class="df-badge" :class="{ 'has-exc': hasExclude }">{{
        badgeText
      }}</span>
      <span class="df-caret">{{ open ? "▴" : "▾" }}</span>
    </button>

    <div
      v-if="open"
      class="df-popover"
      :class="{ 'align-right': align === 'right' }"
      @click.stop
      @mousedown.stop
    >
      <div class="df-head">
        <span>{{ label }} · +{{ include.length }} / -{{ exclude.length }}</span>
        <button
          type="button"
          class="df-clear-btn"
          :disabled="totalSelected === 0"
          @click="clearAll"
        >
          清空
        </button>
      </div>

      <div v-if="searchable" class="df-search">
        <input
          ref="searchInputEl"
          v-model="search"
          type="text"
          :placeholder="searchPlaceholder"
          autocomplete="off"
        />
        <button
          v-if="search"
          type="button"
          class="df-search-clear"
          title="清空搜索"
          @click="search = ''"
        >
          ×
        </button>
      </div>

      <div class="df-list">
        <template v-if="filteredOptions.length === 0">
          <div class="df-empty">{{ search ? "没有匹配的选项，请换关键词" : emptyText }}</div>
        </template>

        <template v-else-if="hasGroups">
          <div v-for="group in groupedOptions" :key="group.name" class="df-group">
            <div class="df-group-head">
              <span class="df-group-title">{{ group.name }}</span>
              <span class="df-group-meta">
                <span v-if="group.badge" class="df-group-badge">{{ group.badge }}</span>
                <span v-else-if="group.r18" class="df-group-badge">R18</span>
                <span>{{ group.items.length }}</span>
              </span>
            </div>
            <div v-for="opt in group.items" :key="opt.key" class="df-item">
              <span class="df-item-left">
                <span class="df-item-name">{{ opt.label }}</span>
                <span v-if="typeof opt.count === 'number'" class="df-item-count">{{
                  opt.count
                }}</span>
              </span>
              <div class="df-ops">
                <button
                  type="button"
                  class="df-op inc"
                  :class="{ active: isIncluded(opt.key) }"
                  title="包含"
                  @click="toggleOp(opt.key, 'inc')"
                >
                  +
                </button>
                <button
                  type="button"
                  class="df-op exc"
                  :class="{ active: isExcluded(opt.key) }"
                  title="排除"
                  @click="toggleOp(opt.key, 'exc')"
                >
                  −
                </button>
              </div>
            </div>
          </div>
        </template>

        <template v-else>
          <div v-for="opt in filteredOptions" :key="opt.key" class="df-item">
            <span class="df-item-left">
              <span class="df-item-name">{{ opt.label }}</span>
              <span v-if="typeof opt.count === 'number'" class="df-item-count">{{
                opt.count
              }}</span>
            </span>
            <div class="df-ops">
              <button
                type="button"
                class="df-op inc"
                :class="{ active: isIncluded(opt.key) }"
                title="包含"
                @click="toggleOp(opt.key, 'inc')"
              >
                +
              </button>
              <button
                type="button"
                class="df-op exc"
                :class="{ active: isExcluded(opt.key) }"
                title="排除"
                @click="toggleOp(opt.key, 'exc')"
              >
                −
              </button>
            </div>
          </div>
        </template>
      </div>

      <div class="df-foot">
        <span class="df-foot-hint">{{ footerHint }}</span>
        <button type="button" class="primary xs" @click="emit('close')">收起</button>
      </div>
    </div>
  </div>
</template>
