<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, reactive, ref } from "vue";
import { convertFileSrc } from "@tauri-apps/api/core";
import { open as openFileDialog } from "@tauri-apps/plugin-dialog";
import { openUrl } from "@tauri-apps/plugin-opener";
import { api, errorText } from "../api";
import { askConfirm } from "../confirm";
import { renderNoteBody } from "../noteMarkdown";
import MarkdownSubsetCard from "../components/MarkdownSubsetCard.vue";
import ImportImageUrlDialog from "../components/ImportImageUrlDialog.vue";
import type { GlobalNotePatch, GlobalNoteRow } from "../types";

const emit = defineEmits<{
  changed: [];
  toast: [text: string, error?: boolean];
}>();

const notes = ref<GlobalNoteRow[]>([]);
const loading = ref(true);
const searchQuery = ref("");
const filterMode = ref<"all" | "pinned">("all");
const defaultMdEnabled = ref(false);

// 新建 / 编辑弹窗状态
const editOpen = ref(false);
const editingId = ref<number | null>(null);
const saving = ref(false);
const importingImage = ref(false);
const urlImportOpen = ref(false);
const urlImportError = ref<string | null>(null);
const editorViewMode = ref<"write" | "preview">("write");
const initialSnapshot = ref("");
const titleInputEl = ref<HTMLInputElement | null>(null);
const draft = reactive<GlobalNotePatch>({
  title: "",
  body: "",
  markdown: false,
  pinned: false,
  image_path: null,
});

// 全文阅读弹窗 / Markdown 速查弹窗 / 图片灯箱
const readingNote = ref<GlobalNoteRow | null>(null);
const subsetHelpOpen = ref(false);
const lightboxSrc = ref<string | null>(null);

// ---------------------------------------------------------------------------
// 计算属性
// ---------------------------------------------------------------------------

const pinnedCount = computed(() => notes.value.filter((n) => n.pinned).length);

const filteredNotes = computed(() => {
  const q = searchQuery.value.trim().toLowerCase();
  return notes.value.filter((n) => {
    if (filterMode.value === "pinned" && !n.pinned) return false;
    if (!q) return true;
    return n.title.toLowerCase().includes(q) || n.body.toLowerCase().includes(q);
  });
});

function draftSnapshot(): string {
  return JSON.stringify({
    title: draft.title,
    body: draft.body,
    markdown: draft.markdown,
    pinned: draft.pinned,
    image_path: draft.image_path ?? null,
  });
}

const isEditDirty = computed(() => draftSnapshot() !== initialSnapshot.value);

const canSaveEdit = computed(() => {
  if (saving.value || importingImage.value) return false;
  const hasAnyContent =
    draft.title.trim().length > 0 ||
    draft.body.trim().length > 0 ||
    Boolean(draft.image_path);
  if (!hasAnyContent) return false;
  return editingId.value === null ? true : isEditDirty.value;
});

function formatTime(iso: string): string {
  if (!iso) return "";
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso.slice(0, 16).replace("T", " ");
  const pad = (v: number) => String(v).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

function imageSrcOf(path: string | null): string {
  return path ? convertFileSrc(path) : "";
}

// ---------------------------------------------------------------------------
// 数据加载与外部链接
// ---------------------------------------------------------------------------

async function loadNotes() {
  try {
    notes.value = await api.listGlobalNotes();
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    loading.value = false;
  }
}

async function loadMarkdownDefault() {
  try {
    defaultMdEnabled.value = await api.getMarkdownDefaultEnabled();
  } catch {
    defaultMdEnabled.value = false;
  }
}

function onNoteLinkClick(e: MouseEvent) {
  const anchor = (e.target as HTMLElement | null)?.closest?.(
    "a[data-external-url]",
  ) as HTMLAnchorElement | null;
  if (!anchor) return;
  e.preventDefault();
  e.stopPropagation();
  const url = anchor.dataset.externalUrl || anchor.getAttribute("href") || "";
  if (!/^https?:\/\//i.test(url)) return;
  void openUrl(url).catch((err) => emit("toast", errorText(err), true));
}

// ---------------------------------------------------------------------------
// 置顶 / 删除
// ---------------------------------------------------------------------------

async function togglePin(note: GlobalNoteRow) {
  try {
    const updated = await api.toggleGlobalNotePin(note.id, !note.pinned);
    await loadNotes();
    if (readingNote.value?.id === updated.id) {
      readingNote.value = updated;
    }
    emit("changed");
    emit("toast", updated.pinned ? "已置顶便签" : "已取消置顶");
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function requestDelete(note: GlobalNoteRow, onDeleted?: () => void) {
  const label = note.title.trim() || "无标题便签";
  const ok = await askConfirm(
    "删除便签",
    `确定要删除「${label}」吗？删除后不可恢复，关联配图也会一并清理。`,
    { confirmText: "确认删除", danger: true },
  );
  if (!ok) return;
  try {
    await api.deleteGlobalNote(note.id);
    if (readingNote.value?.id === note.id) readingNote.value = null;
    await loadNotes();
    emit("changed");
    emit("toast", "已删除便签");
    onDeleted?.();
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

// ---------------------------------------------------------------------------
// 新建 / 编辑弹窗
// ---------------------------------------------------------------------------

async function openEditModal(note: GlobalNoteRow | null) {
  await loadMarkdownDefault();
  if (note === null) {
    editingId.value = null;
    draft.title = "";
    draft.body = "";
    draft.markdown = defaultMdEnabled.value;
    draft.pinned = false;
    draft.image_path = null;
  } else {
    editingId.value = note.id;
    draft.title = note.title;
    draft.body = note.body;
    draft.markdown = note.markdown;
    draft.pinned = note.pinned;
    draft.image_path = note.image_path;
  }
  editorViewMode.value = "write";
  initialSnapshot.value = draftSnapshot();
  editOpen.value = true;
  void nextTick(() => titleInputEl.value?.focus());
}

async function tryCloseEditModal() {
  if (saving.value) return;
  if (isEditDirty.value) {
    const ok = await askConfirm(
      "放弃未保存的改动？",
      "当前便签有尚未保存的修改，关闭后将丢失这些改动。",
      { confirmText: "放弃改动", danger: true },
    );
    if (!ok) return;
  }
  editOpen.value = false;
}

function toggleDraftMarkdown() {
  draft.markdown = !draft.markdown;
  if (!draft.markdown) editorViewMode.value = "write";
}

async function pickNoteImage() {
  if (importingImage.value) return;
  try {
    const selected = await openFileDialog({
      multiple: false,
      title: "选择便签配图",
      filters: [{ name: "图片", extensions: ["png", "jpg", "jpeg", "webp", "gif", "bmp"] }],
    });
    if (!selected || typeof selected !== "string") return;
    importingImage.value = true;
    draft.image_path = await api.importGlobalNoteImage(selected);
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    importingImage.value = false;
  }
}

function openNoteUrlImport() {
  if (importingImage.value) return;
  urlImportError.value = null;
  urlImportOpen.value = true;
}

function closeNoteUrlImport() {
  if (importingImage.value) return;
  urlImportOpen.value = false;
  urlImportError.value = null;
}

async function submitNoteUrlImport(url: string) {
  if (importingImage.value) return;
  importingImage.value = true;
  urlImportError.value = null;
  try {
    draft.image_path = await api.importGlobalNoteImageFromUrl(url);
    urlImportOpen.value = false;
    emit("toast", "配图已导入");
  } catch (e) {
    urlImportError.value = errorText(e);
  } finally {
    importingImage.value = false;
  }
}

async function saveEditModal() {
  if (!canSaveEdit.value) return;
  saving.value = true;
  try {
    const payload: GlobalNotePatch = {
      title: draft.title.trim(),
      body: draft.body,
      markdown: draft.markdown,
      pinned: draft.pinned,
      image_path: draft.image_path ?? null,
    };
    if (editingId.value === null) {
      await api.createGlobalNote(payload);
      emit("toast", "已新建便签");
    } else {
      await api.updateGlobalNote(editingId.value, payload);
      emit("toast", "已保存便签");
    }
    editOpen.value = false;
    await loadNotes();
    emit("changed");
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    saving.value = false;
  }
}

// ---------------------------------------------------------------------------
// 全文阅读 & 键盘 Esc
// ---------------------------------------------------------------------------

function openReadModal(note: GlobalNoteRow, e: MouseEvent) {
  if ((e.target as HTMLElement | null)?.closest?.("a[data-external-url]")) return;
  readingNote.value = note;
}

function editFromRead() {
  const target = readingNote.value;
  readingNote.value = null;
  if (target) void openEditModal(target);
}

function onKeyDown(e: KeyboardEvent) {
  if (e.key !== "Escape") return;
  if (lightboxSrc.value) {
    lightboxSrc.value = null;
    return;
  }
  if (subsetHelpOpen.value) {
    subsetHelpOpen.value = false;
    return;
  }
  if (readingNote.value) {
    readingNote.value = null;
    return;
  }
  if (editOpen.value) {
    void tryCloseEditModal();
  }
}

onMounted(() => {
  void loadNotes();
  void loadMarkdownDefault();
  window.addEventListener("keydown", onKeyDown);
});

onUnmounted(() => {
  window.removeEventListener("keydown", onKeyDown);
});
</script>

<template>
  <div class="notes-page">
    <!-- 固定顶栏 -->
    <header class="notes-topbar">
      <div class="notes-title-group">
        <h1>便签</h1>
        <span class="notes-count-pill">
          共 <strong>{{ notes.length }}</strong> 条 · 置顶 <strong>{{ pinnedCount }}</strong>
        </span>
      </div>

      <div class="notes-toolbar">
        <div class="notes-search-box">
          <svg class="notes-search-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
            <circle cx="11" cy="11" r="7" />
            <path d="m20 20-3.5-3.5" />
          </svg>
          <input
            v-model="searchQuery"
            type="text"
            placeholder="搜索便签标题或正文…"
          />
          <button
            v-if="searchQuery"
            type="button"
            class="notes-search-clear"
            title="清空搜索"
            @click="searchQuery = ''"
          >
            ×
          </button>
        </div>

        <div class="notes-seg-group">
          <button
            type="button"
            class="notes-seg-btn"
            :class="{ active: filterMode === 'all' }"
            @click="filterMode = 'all'"
          >
            全部
          </button>
          <button
            type="button"
            class="notes-seg-btn"
            :class="{ active: filterMode === 'pinned' }"
            @click="filterMode = 'pinned'"
          >
            仅置顶
          </button>
        </div>

        <button type="button" class="primary" @click="openEditModal(null)">
          ＋ 新建便签
        </button>
      </div>
    </header>

    <!-- 独立滚动卡片墙 -->
    <div class="notes-scroll">
      <div v-if="loading" class="notes-empty">
        <p>正在加载便签…</p>
      </div>

      <div v-else-if="notes.length === 0" class="notes-empty">
        <div class="notes-empty-icon">
          <svg width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8">
            <path d="M15 3H6a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z" />
            <path d="M14 3v5h5" />
            <path d="M8 13h8M8 17h5" />
          </svg>
        </div>
        <h3>还没有任何便签</h3>
        <p>可以在这里随手记下版本命名规范、搜刮进度、工具备忘等库级信息，支持置顶、配图与 Markdown。</p>
        <button type="button" class="primary" @click="openEditModal(null)">
          ＋ 新建第一条便签
        </button>
      </div>

      <div v-else-if="filteredNotes.length === 0" class="notes-empty">
        <h3>没有匹配的便签</h3>
        <p>当前筛选或搜索关键词下暂无结果。</p>
        <button
          type="button"
          @click="
            searchQuery = '';
            filterMode = 'all';
          "
        >
          清空筛选
        </button>
      </div>

      <div v-else class="notes-grid">
        <article
          v-for="n in filteredNotes"
          :key="n.id"
          class="note-card"
          :class="{ pinned: n.pinned }"
        >
          <div class="note-card-head">
            <div class="note-title-wrap" @click="readingNote = n">
              <span v-if="n.pinned" class="note-pin-tag" title="已置顶">
                <svg width="14" height="14" viewBox="0 0 24 24" fill="currentColor">
                  <path d="M16 4a2 2 0 0 0-2-2h-4a2 2 0 0 0 0 4 1 1 0 0 1 1 1v3.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 7 15.24V16a1 1 0 0 0 1 1h3v5h2v-5h3a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 13 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 2-2z" />
                </svg>
              </span>
              <h3 class="note-title" :class="{ untitled: !n.title.trim() }">
                {{ n.title.trim() || "无标题便签" }}
              </h3>
            </div>

            <div class="note-card-actions">
              <button
                type="button"
                class="note-icon-btn pin-btn"
                :class="{ active: n.pinned }"
                :title="n.pinned ? '取消置顶' : '置顶'"
                @click="togglePin(n)"
              >
                <svg v-if="n.pinned" width="14" height="14" viewBox="0 0 24 24" fill="currentColor">
                  <path d="M16 4a2 2 0 0 0-2-2h-4a2 2 0 0 0 0 4 1 1 0 0 1 1 1v3.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 7 15.24V16a1 1 0 0 0 1 1h3v5h2v-5h3a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 13 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 2-2z" />
                </svg>
                <svg v-else width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
                  <path d="M12 17v5M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H8a2 2 0 0 0 0 4 1 1 0 0 1 1 1z" />
                </svg>
              </button>
              <button
                type="button"
                class="note-icon-btn"
                title="编辑"
                @click="openEditModal(n)"
              >
                <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
                  <path d="M12 20h9" />
                  <path d="M16.5 3.5a2.1 2.1 0 0 1 3 3L7 19l-4 1 1-4Z" />
                </svg>
              </button>
              <button
                type="button"
                class="note-icon-btn del-btn"
                title="删除"
                @click="requestDelete(n)"
              >
                <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
                  <path d="M3 6h18" />
                  <path d="M8 6V4h8v2" />
                  <path d="M19 6l-1 14H6L5 6" />
                </svg>
              </button>
            </div>
          </div>

          <div
            class="note-card-body"
            @click="(e) => { onNoteLinkClick(e); openReadModal(n, e); }"
          >
            <template v-if="!n.body.trim()">
              <span class="note-faint">（无正文内容）</span>
            </template>
            <div
              v-else-if="n.markdown"
              class="md-render-body"
              v-html="renderNoteBody(n.body)"
            />
            <div v-else class="note-plain">{{ n.body }}</div>
          </div>

          <div
            v-if="n.image_path"
            class="note-card-img-wrap"
            @click="lightboxSrc = imageSrcOf(n.image_path)"
          >
            <img :src="imageSrcOf(n.image_path)" alt="便签配图" />
            <span class="note-img-zoom-hint">点击放大</span>
          </div>

          <div class="note-card-foot">
            <span>更新于 {{ formatTime(n.updated_at) }}</span>
            <div class="note-foot-badges">
              <span v-if="n.image_path" class="note-plain-badge">配图</span>
              <span v-if="n.markdown" class="note-md-badge">MD</span>
              <span v-else class="note-plain-badge">纯文本</span>
            </div>
          </div>
        </article>
      </div>
    </div>

    <!-- 弹窗 1：新建 / 编辑便签 -->
    <div v-if="editOpen" class="note-modal-mask" v-mask-close="tryCloseEditModal">
      <div class="note-modal-dialog" role="dialog" aria-modal="true">
        <div class="note-modal-head">
          <div class="note-modal-head-left">
            <h2>{{ editingId === null ? "新建便签" : "编辑便签" }}</h2>
            <span v-if="isEditDirty" class="note-dirty-pill">未保存</span>
          </div>
          <button type="button" class="note-icon-btn" title="关闭" @click="tryCloseEditModal">
            ✕
          </button>
        </div>

        <div class="note-modal-body">
          <div>
            <div class="note-field-label">标题（可选）</div>
            <div class="note-field-row">
              <input
                ref="titleInputEl"
                v-model="draft.title"
                type="text"
                maxlength="80"
                placeholder="例如：版本命名规范、上次搜刮进度…"
              />
              <button
                type="button"
                class="note-pin-toggle"
                :class="{ active: draft.pinned }"
                @click="draft.pinned = !draft.pinned"
              >
                <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
                  <path d="M12 17v5M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H8a2 2 0 0 0 0 4 1 1 0 0 1 1 1z" />
                </svg>
                <span>{{ draft.pinned ? "已置顶" : "置顶" }}</span>
              </button>
            </div>
          </div>

          <div>
            <div class="note-editor-toolbar">
              <span class="note-field-label" style="margin: 0">正文内容</span>
              <div class="note-editor-tools-right">
                <div v-if="draft.markdown" class="notes-seg-group">
                  <button
                    type="button"
                    class="notes-seg-btn"
                    :class="{ active: editorViewMode === 'write' }"
                    @click="editorViewMode = 'write'"
                  >
                    编辑
                  </button>
                  <button
                    type="button"
                    class="notes-seg-btn"
                    :class="{ active: editorViewMode === 'preview' }"
                    @click="editorViewMode = 'preview'"
                  >
                    预览
                  </button>
                </div>

                <button
                  type="button"
                  class="sm note-md-toggle"
                  :class="{ active: draft.markdown }"
                  @click="toggleDraftMarkdown"
                >
                  {{ draft.markdown ? "Markdown：开" : "Markdown：关" }}
                </button>
                <button
                  type="button"
                  class="note-help-q"
                  title="查看支持的 Markdown 格式子集"
                  @click="subsetHelpOpen = true"
                >
                  ?
                </button>
              </div>
            </div>

            <textarea
              v-if="!(draft.markdown && editorViewMode === 'preview')"
              v-model="draft.body"
              v-textarea-height="'memo'"
              rows="9"
              placeholder="记录命名规范、搜刮进度、仓库迁移待办…（支持单回车换行）"
            />
            <div
              v-else
              class="note-preview-box md-render-body"
              @click="onNoteLinkClick"
            >
              <div v-if="draft.body.trim()" v-html="renderNoteBody(draft.body)" />
              <span v-else class="note-faint">（暂无内容可预览）</span>
            </div>
          </div>

          <div>
            <div class="note-field-label">配图（可选，点击缩略图可放大）</div>
            <div class="note-image-panel">
              <div
                v-if="draft.image_path"
                class="note-image-thumb"
                title="点击放大预览"
                @click="lightboxSrc = imageSrcOf(draft.image_path)"
              >
                <img :src="imageSrcOf(draft.image_path)" alt="配图缩略图" />
              </div>
              <div v-else class="note-image-empty">暂无配图</div>

              <div class="note-image-meta">
                <div class="note-image-hint">
                  {{
                    draft.image_path
                      ? "已附带 1 张配图（保存后同步更新，点击缩略图可放大）。"
                      : "未附带配图。支持导入本地图片（落盘至 SakuMeta\\Notes）。"
                  }}
                </div>
                <div class="note-image-btns">
                  <button
                    type="button"
                    class="img-icon-btn accent"
                    data-tip="本地导入"
                    aria-label="本地导入便签配图"
                    :disabled="importingImage"
                    @click="pickNoteImage"
                  >
                    <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/><path d="M12 11v6"/><path d="m9.5 13.5 2.5-2.5 2.5 2.5"/></svg>
                  </button>
                  <button
                    type="button"
                    class="img-icon-btn accent"
                    data-tip="在线图片"
                    aria-label="在线导入便签配图"
                    :disabled="importingImage"
                    @click="openNoteUrlImport"
                  >
                    <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9"/><path d="M3.6 9h16.8"/><path d="M3.6 15h16.8"/><path d="M12 3a14 14 0 0 1 0 18"/><path d="M12 3a14 14 0 0 0 0 18"/></svg>
                  </button>
                  <button
                    v-if="draft.image_path"
                    type="button"
                    class="img-icon-btn danger"
                    data-tip="移除配图"
                    aria-label="移除配图"
                    :disabled="importingImage"
                    @click="draft.image_path = null"
                  >
                    <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M3 6h18"/><path d="M8 6V4h8v2"/><path d="M19 6l-1 14a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2L5 6"/></svg>
                  </button>
                </div>
              </div>
            </div>
          </div>
        </div>

        <div class="note-modal-foot">
          <button
            v-if="editingId !== null"
            type="button"
            class="danger"
            :disabled="saving"
            @click="
              () => {
                const target = notes.find((x) => x.id === editingId);
                if (target) requestDelete(target, () => (editOpen = false));
              }
            "
          >
            删除便签
          </button>
          <div class="note-modal-foot-right">
            <button type="button" :disabled="saving" @click="tryCloseEditModal">取消</button>
            <button
              type="button"
              class="primary"
              :disabled="!canSaveEdit"
              @click="saveEditModal"
            >
              {{ saving ? "保存中…" : "保存" }}
            </button>
          </div>
        </div>
      </div>
    </div>

    <!-- 弹窗 2：全文阅读弹窗 -->
    <div v-if="readingNote" class="note-modal-mask" v-mask-close="() => (readingNote = null)">
      <div class="note-modal-dialog md" role="dialog" aria-modal="true">
        <div class="note-modal-head">
          <div class="note-modal-head-left">
            <span v-if="readingNote.pinned" class="note-pin-tag" title="已置顶">
              <svg width="15" height="15" viewBox="0 0 24 24" fill="currentColor">
                <path d="M16 4a2 2 0 0 0-2-2h-4a2 2 0 0 0 0 4 1 1 0 0 1 1 1v3.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 7 15.24V16a1 1 0 0 0 1 1h3v5h2v-5h3a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 13 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 2-2z" />
              </svg>
            </span>
            <h2>{{ readingNote.title.trim() || "无标题便签" }}</h2>
          </div>
          <button type="button" class="note-icon-btn" title="关闭" @click="readingNote = null">
            ✕
          </button>
        </div>

        <div class="note-modal-body">
          <div class="note-read-body" @click="onNoteLinkClick">
            <template v-if="!readingNote.body.trim()">
              <span class="note-faint">（无正文内容）</span>
            </template>
            <div
              v-else-if="readingNote.markdown"
              class="md-render-body"
              v-html="renderNoteBody(readingNote.body)"
            />
            <div v-else class="note-plain">{{ readingNote.body }}</div>
          </div>

          <div
            v-if="readingNote.image_path"
            class="note-read-img-wrap"
            @click="lightboxSrc = imageSrcOf(readingNote.image_path)"
          >
            <img :src="imageSrcOf(readingNote.image_path)" alt="便签配图" />
          </div>
        </div>

        <div class="note-modal-foot">
          <span class="note-faint" style="font-size: 12px">
            最后更新：{{ formatTime(readingNote.updated_at) }} ·
            {{ readingNote.markdown ? "Markdown" : "纯文本" }}
          </span>
          <div class="note-modal-foot-right">
            <button type="button" @click="togglePin(readingNote)">
              {{ readingNote.pinned ? "取消置顶" : "置顶" }}
            </button>
            <button type="button" class="primary" @click="editFromRead">编辑</button>
          </div>
        </div>
      </div>
    </div>

    <!-- 弹窗 3：Markdown 格式子集速查（与编辑页共用容器样式与 MarkdownSubsetCard） -->
    <Teleport to="body">
      <div
        v-if="subsetHelpOpen"
        class="md-modal-backdrop"
        role="dialog"
        aria-modal="true"
        aria-label="支持的 Markdown 格式子集"
        v-mask-close="() => (subsetHelpOpen = false)"
      >
        <div class="md-modal-card">
          <div class="md-modal-header">
            <div class="md-modal-title-group">
              <span class="md-modal-title">支持的 Markdown 格式子集</span>
              <span class="md-modal-tip">点击左侧语法胶囊可一键复制 · 小标题仅支持行内语法</span>
            </div>
            <button
              type="button"
              class="md-modal-close"
              title="关闭（Esc）"
              aria-label="关闭"
              @click="subsetHelpOpen = false"
            >
              ×
            </button>
          </div>
          <div class="md-modal-scroll">
            <MarkdownSubsetCard />
          </div>
        </div>
      </div>
    </Teleport>

    <!-- 弹窗 4：图片灯箱 -->
    <div v-if="lightboxSrc" class="note-lightbox-mask" v-mask-close="() => (lightboxSrc = null)">
      <button type="button" class="note-lightbox-close" title="关闭" @click="lightboxSrc = null">
        ✕
      </button>
      <img :src="lightboxSrc" alt="大图预览" />
    </div>

    <ImportImageUrlDialog
      :open="urlImportOpen"
      title="导入在线图片 · 全局便签配图"
      :busy="importingImage"
      :error="urlImportError"
      @close="closeNoteUrlImport"
      @submit="submitNoteUrlImport"
    />
  </div>
</template>

<style scoped>
.notes-page {
  display: flex;
  flex-direction: column;
  height: 100%;
  min-height: 0;
}

.notes-topbar {
  padding: 16px 22px 14px;
  border-bottom: 1px solid var(--border);
  background: rgba(28, 31, 38, 0.45);
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  flex-shrink: 0;
}

.notes-title-group {
  display: flex;
  align-items: center;
  gap: 10px;
}
.notes-title-group h1 {
  margin: 0;
  font-size: 18px;
  font-weight: 700;
}
.notes-count-pill {
  font-size: 12px;
  color: var(--text-dim);
  background: var(--bg-elev);
  border: 1px solid var(--border);
  padding: 2px 9px;
  border-radius: 999px;
}
.notes-count-pill strong {
  color: var(--text);
  font-weight: 600;
}

.notes-toolbar {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px;
}

.notes-search-box {
  position: relative;
  width: 240px;
}
.notes-search-box input {
  width: 100%;
  height: 32px;
  padding: 0 28px 0 30px;
  font-size: 12.5px;
  background: var(--bg-elev);
  border: 1px solid var(--border);
  border-radius: 8px;
  color: var(--text);
  outline: none;
}
.notes-search-box input:focus {
  border-color: var(--accent-dim);
}
.notes-search-icon {
  position: absolute;
  left: 9px;
  top: 50%;
  transform: translateY(-50%);
  width: 14px;
  height: 14px;
  color: var(--text-faint);
  pointer-events: none;
}
.notes-search-clear {
  position: absolute;
  right: 5px;
  top: 50%;
  transform: translateY(-50%);
  width: 20px;
  height: 20px;
  padding: 0;
  border: none;
  background: transparent;
  color: var(--text-faint);
  font-size: 14px;
  border-radius: 50%;
}
.notes-search-clear:hover {
  background: var(--bg-hover);
  color: var(--text);
}

.notes-seg-group {
  display: inline-flex;
  background: var(--bg-elev);
  border: 1px solid var(--border);
  border-radius: 8px;
  padding: 2px;
  gap: 2px;
}
.notes-seg-btn {
  border: none;
  background: transparent;
  color: var(--text-dim);
  font-size: 12px;
  padding: 4px 10px;
  border-radius: 6px;
  height: 26px;
}
.notes-seg-btn:hover {
  background: var(--bg-hover);
  color: var(--text);
}
.notes-seg-btn.active {
  background: var(--bg-active);
  color: var(--text);
  font-weight: 600;
}

.notes-scroll {
  flex: 1;
  min-height: 0;
  overflow-y: auto;
  padding: 18px 22px 28px;
}

.notes-grid {
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(300px, 1fr));
  gap: 14px;
  align-items: start;
}

.note-card {
  background: var(--bg-elev);
  border: 1px solid var(--border);
  border-radius: var(--radius);
  padding: 14px 15px 12px;
  display: flex;
  flex-direction: column;
  gap: 10px;
  transition: border-color 0.16s, transform 0.16s, box-shadow 0.16s;
}
.note-card:hover {
  border-color: #3d4554;
  transform: translateY(-1px);
  box-shadow: 0 8px 22px rgba(0, 0, 0, 0.28);
}
.note-card.pinned {
  border-color: rgba(229, 169, 60, 0.38);
  background: linear-gradient(180deg, rgba(229, 169, 60, 0.04) 0%, var(--bg-elev) 48px);
}
.note-card.pinned:hover {
  border-color: rgba(229, 169, 60, 0.62);
}

.note-card-head {
  display: flex;
  align-items: flex-start;
  justify-content: space-between;
  gap: 8px;
}
.note-title-wrap {
  flex: 1;
  min-width: 0;
  display: flex;
  align-items: center;
  gap: 6px;
  cursor: pointer;
}
.note-pin-tag {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  color: var(--gold);
  flex-shrink: 0;
}
.note-title {
  margin: 0;
  font-size: 14.5px;
  font-weight: 700;
  color: var(--text);
  line-height: 1.35;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.note-title.untitled {
  color: var(--text-faint);
  font-weight: 600;
  font-style: italic;
}

.note-card-actions {
  display: flex;
  align-items: center;
  gap: 2px;
  flex-shrink: 0;
  opacity: 0.72;
  transition: opacity 0.15s;
}
.note-card:hover .note-card-actions,
.note-card.pinned .note-card-actions {
  opacity: 1;
}

.note-icon-btn {
  width: 28px;
  height: 28px;
  padding: 0;
  border-radius: 7px;
  background: transparent;
  border-color: transparent;
  color: var(--text-dim);
}
.note-icon-btn:hover:not(:disabled) {
  background: var(--bg-hover);
  border-color: var(--border);
  color: var(--text);
}
.note-icon-btn.pin-btn.active {
  color: var(--gold);
  background: rgba(229, 169, 60, 0.12);
  border-color: rgba(229, 169, 60, 0.35);
}
.note-icon-btn.del-btn:hover:not(:disabled) {
  color: var(--danger);
  border-color: rgba(224, 92, 92, 0.38);
  background: rgba(224, 92, 92, 0.1);
}

.note-card-body {
  position: relative;
  max-height: 210px;
  overflow: hidden;
  cursor: pointer;
  font-size: 13px;
  line-height: 1.62;
  color: #d6dae2;
  mask-image: linear-gradient(to bottom, #000 84%, transparent 100%);
}
.note-plain {
  white-space: pre-wrap;
  word-break: break-word;
}
.note-faint {
  color: var(--text-faint);
}

.note-card-img-wrap {
  position: relative;
  border-radius: 8px;
  overflow: hidden;
  border: 1px solid var(--border);
  background: #101216;
  cursor: zoom-in;
  max-height: 148px;
}
.note-card-img-wrap img {
  display: block;
  width: 100%;
  height: 148px;
  object-fit: cover;
  transition: transform 0.2s;
}
.note-card-img-wrap:hover img {
  transform: scale(1.02);
}
.note-img-zoom-hint {
  position: absolute;
  right: 7px;
  bottom: 7px;
  font-size: 11px;
  padding: 2px 7px;
  border-radius: 6px;
  background: rgba(14, 16, 20, 0.78);
  border: 1px solid rgba(255, 255, 255, 0.12);
  color: var(--text-dim);
  pointer-events: none;
}

.note-card-foot {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  padding-top: 6px;
  border-top: 1px solid rgba(255, 255, 255, 0.05);
  font-size: 11.5px;
  color: var(--text-faint);
}
.note-foot-badges {
  display: flex;
  align-items: center;
  gap: 6px;
}
.note-md-badge {
  font-size: 10.5px;
  font-weight: 700;
  padding: 1px 6px;
  border-radius: 5px;
  background: rgba(91, 140, 255, 0.14);
  border: 1px solid rgba(91, 140, 255, 0.3);
  color: #9bb8ff;
}
.note-plain-badge {
  font-size: 10.5px;
  padding: 1px 6px;
  border-radius: 5px;
  background: rgba(255, 255, 255, 0.04);
  border: 1px solid var(--border);
  color: var(--text-faint);
}

.notes-empty {
  min-height: 420px;
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  text-align: center;
  gap: 10px;
  color: var(--text-dim);
  padding: 32px 16px;
}
.notes-empty-icon {
  width: 52px;
  height: 52px;
  border-radius: 14px;
  background: var(--bg-elev);
  border: 1px solid var(--border);
  display: flex;
  align-items: center;
  justify-content: center;
  color: var(--text-faint);
  margin-bottom: 4px;
}
.notes-empty h3 {
  margin: 0;
  font-size: 15px;
  color: var(--text);
}
.notes-empty p {
  margin: 0;
  font-size: 12.5px;
  color: var(--text-faint);
  max-width: 360px;
  line-height: 1.6;
}

/* 弹窗 */
.note-modal-mask {
  position: fixed;
  inset: 0;
  background: rgba(8, 10, 14, 0.72);
  backdrop-filter: blur(2px);
  display: flex;
  align-items: center;
  justify-content: center;
  padding: 20px;
  z-index: 100;
}
.note-modal-dialog {
  width: 100%;
  max-width: 720px;
  max-height: 88vh;
  background: var(--bg-elev);
  border: 1px solid #383f4e;
  border-radius: 12px;
  box-shadow: 0 22px 60px rgba(0, 0, 0, 0.65);
  display: flex;
  flex-direction: column;
  overflow: hidden;
}
.note-modal-dialog.md {
  max-width: 620px;
}

.note-modal-head {
  padding: 13px 18px;
  border-bottom: 1px solid var(--border);
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
}
.note-modal-head-left {
  display: flex;
  align-items: center;
  gap: 9px;
  min-width: 0;
}
.note-modal-head h2 {
  margin: 0;
  font-size: 15.5px;
  font-weight: 700;
}
.note-dirty-pill {
  font-size: 11px;
  font-weight: 600;
  color: #f4c15d;
  background: rgba(229, 169, 60, 0.12);
  border: 1px solid rgba(229, 169, 60, 0.38);
  padding: 1px 8px;
  border-radius: 999px;
}

.note-modal-body {
  flex: 1;
  overflow-y: auto;
  padding: 16px 18px;
  display: flex;
  flex-direction: column;
  gap: 14px;
}
.note-modal-body input[type="text"],
.note-modal-body textarea {
  font-family: inherit;
  font-size: 13px;
  color: var(--text);
  background: var(--bg);
  border: 1px solid var(--border);
  border-radius: 8px;
  padding: 7px 10px;
  outline: none;
  width: 100%;
}
.note-modal-body input[type="text"]:focus,
.note-modal-body textarea:focus {
  border-color: var(--accent-dim);
}
.note-modal-body textarea {
  resize: vertical;
  min-height: 72px;
  line-height: 1.65;
}

.note-modal-foot {
  padding: 12px 18px;
  border-top: 1px solid var(--border);
  background: rgba(20, 22, 26, 0.45);
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
}
.note-modal-foot-right {
  display: flex;
  align-items: center;
  gap: 8px;
  margin-left: auto;
}

.note-field-label {
  font-size: 12px;
  font-weight: 600;
  color: var(--text-dim);
  margin-bottom: 6px;
}
.note-field-row {
  display: flex;
  align-items: center;
  gap: 10px;
}
.note-pin-toggle {
  flex-shrink: 0;
  height: 34px;
  padding: 0 12px;
  font-size: 12.5px;
}
.note-pin-toggle.active {
  color: var(--gold);
  background: rgba(229, 169, 60, 0.12);
  border-color: rgba(229, 169, 60, 0.45);
}

.note-editor-toolbar {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  margin-bottom: 7px;
}
.note-editor-tools-right {
  display: flex;
  align-items: center;
  gap: 7px;
}
.note-md-toggle.active {
  background: rgba(91, 140, 255, 0.16);
  border-color: var(--accent);
  color: #b7cdff;
  font-weight: 600;
}
.note-help-q {
  width: 24px;
  height: 24px;
  padding: 0;
  border-radius: 50%;
  font-size: 12px;
  font-weight: 700;
  color: var(--text-dim);
}
.note-preview-box {
  min-height: 210px;
  max-height: 320px;
  overflow-y: auto;
  background: var(--bg);
  border: 1px solid var(--border);
  border-radius: 8px;
  padding: 11px 13px;
  font-size: 13px;
  line-height: 1.65;
}

.note-image-panel {
  background: var(--bg);
  border: 1px solid var(--border);
  border-radius: 8px;
  padding: 10px 12px;
  display: flex;
  align-items: center;
  gap: 12px;
  flex-wrap: wrap;
}
.note-image-thumb {
  width: 120px;
  height: 76px;
  border-radius: 6px;
  border: 1px solid var(--border);
  overflow: hidden;
  background: #101216;
  flex-shrink: 0;
  cursor: zoom-in;
}
.note-image-thumb img {
  width: 100%;
  height: 100%;
  object-fit: cover;
  display: block;
}
.note-image-empty {
  width: 120px;
  height: 76px;
  border-radius: 6px;
  border: 1px dashed #3a4150;
  display: flex;
  align-items: center;
  justify-content: center;
  font-size: 11.5px;
  color: var(--text-faint);
  flex-shrink: 0;
}
.note-image-meta {
  flex: 1;
  min-width: 180px;
  display: flex;
  flex-direction: column;
  gap: 6px;
}
.note-image-hint {
  font-size: 12px;
  color: var(--text-dim);
}
.note-image-btns {
  display: flex;
  flex-wrap: wrap;
  gap: 7px;
}

.note-read-body {
  font-size: 13.5px;
  line-height: 1.7;
  color: #dde1e9;
}
.note-read-img-wrap {
  border-radius: 8px;
  overflow: hidden;
  border: 1px solid var(--border);
  background: #101216;
  cursor: zoom-in;
  max-height: 300px;
}
.note-read-img-wrap img {
  display: block;
  width: 100%;
  max-height: 300px;
  object-fit: contain;
}

.note-lightbox-mask {
  position: fixed;
  inset: 0;
  background: rgba(5, 6, 9, 0.88);
  display: flex;
  align-items: center;
  justify-content: center;
  padding: 28px;
  z-index: 200;
  cursor: zoom-out;
}
.note-lightbox-mask img {
  max-width: 92vw;
  max-height: 88vh;
  border-radius: 8px;
  border: 1px solid #3c4352;
  box-shadow: 0 24px 72px rgba(0, 0, 0, 0.8);
  cursor: default;
}
.note-lightbox-close {
  position: fixed;
  top: 18px;
  right: 22px;
  width: 34px;
  height: 34px;
  padding: 0;
  border-radius: 50%;
  background: rgba(28, 31, 38, 0.9);
  border: 1px solid var(--border);
  color: var(--text);
  font-size: 16px;
}
</style>
