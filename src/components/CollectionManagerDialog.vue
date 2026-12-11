<script setup lang="ts">
/**
 * v0.5.0：收藏架管理弹窗（新建 / 行内重命名 / 上移下移 / 删除）。
 *
 * 列表固定按「手动顺序」（sort_order, id）展示——上移 / 下移的语义基准，
 * 与侧边栏当前排序模式无关；首次点击上移 / 下移时若排序不是 manual 会自动切换并提示。
 */
import { computed, nextTick, ref, watch } from "vue";
import { api, errorText } from "../api";
import { askConfirm } from "../confirm";
import {
  collectionSortMode,
  setCollectionSortMode,
  sortCollections,
} from "../collectionSortState";
import type { CollectionRow } from "../types";

const props = defineProps<{
  open: boolean;
  collections: CollectionRow[];
}>();

const emit = defineEmits<{
  "update:open": [open: boolean];
  changed: [];
  toast: [text: string, error?: boolean];
}>();

const newName = ref("");
const createBusy = ref(false);
const createError = ref("");
const newNameEl = ref<HTMLInputElement | null>(null);

/** 弹窗内列表固定按手动顺序展示（上移 / 下移的语义基准） */
const manualOrdered = computed(() => sortCollections(props.collections, "manual"));

const editingId = ref<number | null>(null);
const editName = ref("");
const dialogEl = ref<HTMLElement | null>(null);

const moveBusyId = ref(0);
const deleteBusyId = ref(0);

watch(
  () => props.open,
  async (open) => {
    if (!open) return;
    newName.value = "";
    createError.value = "";
    editingId.value = null;
    await nextTick();
    newNameEl.value?.focus();
  },
);

function close() {
  emit("update:open", false);
}

async function onCreate() {
  const name = newName.value.trim();
  if (!name) {
    createError.value = "请输入收藏夹名称";
    return;
  }
  if (createBusy.value) return;
  createBusy.value = true;
  createError.value = "";
  try {
    await api.createCollection(name);
    newName.value = "";
    emit("changed");
    emit("toast", `已创建收藏夹「${name}」`);
    newNameEl.value?.focus();
  } catch (e) {
    createError.value = errorText(e);
  } finally {
    createBusy.value = false;
  }
}

function startRename(c: CollectionRow) {
  editingId.value = c.id;
  editName.value = c.name;
  void nextTick(() => {
    // v-for 内的模板 ref 会被收集成数组，这里用容器查询定位唯一的行内输入框
    dialogEl.value?.querySelector<HTMLInputElement>(".cm-rename-input")?.focus();
  });
}

function cancelRename() {
  editingId.value = null;
  editName.value = "";
}

async function commitRename(c: CollectionRow) {
  const name = editName.value.trim();
  if (!name) {
    emit("toast", "收藏夹名称不能为空", true);
    return;
  }
  if (name === c.name) {
    cancelRename();
    return;
  }
  try {
    await api.renameCollection(c.id, name);
    cancelRename();
    emit("changed");
    emit("toast", `已重命名为「${name}」`);
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function move(c: CollectionRow, delta: -1 | 1) {
  if (moveBusyId.value) return;
  const ids = manualOrdered.value.map((row) => row.id);
  const index = ids.indexOf(c.id);
  const target = index + delta;
  if (index < 0 || target < 0 || target >= ids.length) return;
  ids.splice(index, 1);
  ids.splice(target, 0, c.id);
  // 侧边栏当前不是手动排序时，上移/下移无视觉意义 → 自动切到手动并提示
  if (collectionSortMode.value !== "manual") {
    setCollectionSortMode("manual");
    emit("toast", "已切换为手动排序");
  }
  moveBusyId.value = c.id;
  try {
    await api.reorderCollections(ids);
    emit("changed");
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    moveBusyId.value = 0;
  }
}

async function onDelete(c: CollectionRow) {
  if (deleteBusyId.value) return;
  const ok = await askConfirm(
    "删除收藏夹",
    `确定删除收藏夹「${c.name}」吗？\n仅删除收藏夹与关联记录，不会删除游戏文件与档案。`,
    { confirmText: "删除", danger: true },
  );
  if (!ok) return;
  deleteBusyId.value = c.id;
  try {
    await api.deleteCollection(c.id);
    emit("changed");
    emit("toast", `已删除收藏夹「${c.name}」`);
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    deleteBusyId.value = 0;
  }
}
</script>

<template>
  <div v-if="open" class="modal-mask" @click.self="close">
    <div ref="dialogEl" class="modal collection-manager">
      <div class="modal-title">收藏架管理</div>

      <div class="cm-create-row">
        <input
          ref="newNameEl"
          v-model="newName"
          maxlength="32"
          placeholder="输入收藏夹名称，回车创建"
          @keydown.enter.prevent="onCreate"
        />
        <button type="button" class="primary" :disabled="createBusy" @click="onCreate">
          新建
        </button>
      </div>
      <div v-if="createError" class="cm-error">{{ createError }}</div>

      <div v-if="manualOrdered.length === 0" class="cm-empty">
        还没有收藏夹。新建后可在主页勾选游戏批量加入。
      </div>
      <div v-else class="cm-list">
        <div v-for="(c, index) in manualOrdered" :key="c.id" class="cm-item">
          <template v-if="editingId === c.id">
            <input
              v-model="editName"
              class="cm-rename-input"
              maxlength="32"
              @keydown.enter.prevent="commitRename(c)"
              @keydown.esc.prevent="cancelRename"
              @blur="cancelRename"
            />
            <button type="button" class="primary" @mousedown.prevent @click="commitRename(c)">
              确定
            </button>
          </template>
          <template v-else>
            <button type="button" class="cm-name" title="点击重命名" @click="startRename(c)">
              {{ c.name }}
            </button>
            <span class="cm-count">{{ c.game_ids.length }} 个游戏</span>
            <div class="cm-item-actions">
              <button
                type="button"
                class="cm-move"
                title="上移"
                :disabled="index === 0 || moveBusyId !== 0"
                @click="move(c, -1)"
              >
                ↑
              </button>
              <button
                type="button"
                class="cm-move"
                title="下移"
                :disabled="index === manualOrdered.length - 1 || moveBusyId !== 0"
                @click="move(c, 1)"
              >
                ↓
              </button>
              <button
                type="button"
                class="cm-danger"
                :disabled="deleteBusyId !== 0"
                @click="onDelete(c)"
              >
                删除
              </button>
            </div>
          </template>
        </div>
      </div>

      <div class="cm-foot">
        <span>上移 / 下移会自动切换为「手动排序」；删除只影响收藏夹，不影响游戏档案与本地文件。</span>
        <button type="button" @click="close">完成</button>
      </div>
    </div>
  </div>
</template>
