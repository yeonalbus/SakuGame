<script setup lang="ts">
import { computed, onMounted, ref } from "vue";
import { api, errorText } from "../api";
import { askConfirm } from "../confirm";
import type { MissingGameRow } from "../types";

const props = defineProps<{
  repoId: number;
  repoName: string;
}>();

const emit = defineEmits<{
  close: [];
  changed: [];
  toast: [text: string, error?: boolean];
}>();

const activeTab = ref<"missing" | "resolved">("missing");
const rows = ref<MissingGameRow[]>([]);
const loading = ref(false);
const busyId = ref<number | null>(null);

const missingRows = computed(() => rows.value.filter((r) => !r.missing_resolved));
const resolvedRows = computed(() => rows.value.filter((r) => r.missing_resolved));
const visibleRows = computed(() =>
  activeTab.value === "missing" ? missingRows.value : resolvedRows.value,
);

async function load() {
  loading.value = true;
  try {
    rows.value = await api.listMissingGames(props.repoId);
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    loading.value = false;
  }
}

async function toggleResolved(row: MissingGameRow) {
  if (busyId.value !== null) return;
  busyId.value = row.id;
  try {
    const next = !row.missing_resolved;
    await api.setMissingGameResolved(row.id, next);
    await load();
    emit("changed");
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    busyId.value = null;
  }
}

async function removeMissing(row: MissingGameRow) {
  if (busyId.value !== null) return;
  const label = row.game_code?.trim()
    ? `${row.game_code.trim()} ${row.display_name}`
    : row.display_name;
  const ok = await askConfirm(
    "删除失效记录",
    `确定要从数据库中永久删除「${label}」吗？\n\n此操作不可恢复（删除后不会加入黑名单，若原目录仍存在或日后放回，下次扫描可重新识别）。`,
    { confirmText: "确认删除", danger: true },
  );
  if (!ok) return;

  busyId.value = row.id;
  try {
    await api.deleteMissingGame(row.id);
    await load();
    emit("changed");
    emit("toast", "已删除失效记录");
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    busyId.value = null;
  }
}

onMounted(() => {
  void load();
});
</script>

<template>
  <div class="missing-dialog-mask" v-mask-close="() => emit('close')">
    <div class="missing-dialog">
      <div class="missing-dialog-head">
        <div>
          <div class="missing-dialog-title">失效文件夹</div>
          <div class="faint">{{ repoName }} · 仅展示游戏标识层目录已丢失的档案</div>
        </div>
        <button @click="emit('close')">关闭</button>
      </div>

      <div class="missing-tabs">
        <button
          class="missing-tab"
          :class="{ active: activeTab === 'missing' }"
          @click="activeTab = 'missing'"
        >
          失效（{{ missingRows.length }}）
        </button>
        <button
          class="missing-tab"
          :class="{ active: activeTab === 'resolved' }"
          @click="activeTab = 'resolved'"
        >
          已找回（{{ resolvedRows.length }}）
        </button>
      </div>

      <div class="missing-list">
        <div v-if="loading" class="faint missing-empty">加载中…</div>
        <div v-else-if="visibleRows.length === 0" class="faint missing-empty">
          {{ activeTab === "missing" ? "当前没有未处理的失效档案" : "暂无已找回的记录" }}
        </div>
        <div
          v-for="row in visibleRows"
          :key="row.id"
          class="missing-row"
          :class="{ resolved: row.missing_resolved }"
        >
          <div class="missing-row-info">
            <div class="missing-row-title">
              <span v-if="row.game_code && row.game_code.trim()" class="missing-code mono">
                {{ row.game_code.trim() }}
              </span>
              <span class="missing-name">{{ row.display_name }}</span>
            </div>
          </div>
          <div class="missing-row-actions">
            <button :disabled="busyId === row.id" @click="toggleResolved(row)">
              {{ row.missing_resolved ? "恢复" : "划线" }}
            </button>
            <button
              class="danger"
              :disabled="busyId === row.id"
              @click="removeMissing(row)"
            >
              删除
            </button>
          </div>
        </div>
      </div>
    </div>
  </div>
</template>
