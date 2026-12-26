<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, ref, watch } from "vue";
import { convertFileSrc } from "@tauri-apps/api/core";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { api, errorText } from "../api";
import { askConfirm } from "../confirm";
import ImportImageUrlDialog from "../components/ImportImageUrlDialog.vue";
import {
  collectionSortMode,
  setCollectionSortMode,
  sortCollections,
} from "../collectionSortState";
import {
  consumeDrillReturn,
  registerScrollContainer,
  saveDrillOrigin,
  setContainerScrollTop,
} from "../scrollMemory";
import type { CollectionRow, CollectionSortMode, GameRow } from "../types";

const props = defineProps<{
  collections: CollectionRow[];
  games: GameRow[];
  /** v0.6.0：全库档案是否仍在加载（决定滚动位置恢复时机） */
  loading?: boolean;
}>();

const emit = defineEmits<{
  openCollection: [id: number];
  createCollection: [];
  changed: [];
  toast: [text: string, error?: boolean];
}>();

const keyword = ref("");
const sortPanel = ref(false);
const busy = ref(false);
const failedCoverIds = ref<Record<number, string>>({});

// 重命名弹窗
const renameTarget = ref<CollectionRow | null>(null);
const renameDraft = ref("");
const renameInputEl = ref<HTMLInputElement | null>(null);

// 封面选择弹窗
const coverTarget = ref<CollectionRow | null>(null);
const urlImportOpen = ref(false);
const urlImportBusy = ref(false);
const urlImportError = ref<string | null>(null);

const gameById = computed(() => {
  const map = new Map<number, GameRow>();
  for (const g of props.games) map.set(g.id, g);
  return map;
});

const displayedCollections = computed(() => {
  const ordered = sortCollections(props.collections);
  const kw = keyword.value.trim().toLowerCase();
  if (!kw) return ordered;
  return ordered.filter((c) => c.name.toLowerCase().includes(kw));
});

const manualCollections = computed(() =>
  [...props.collections].sort((a, b) => a.sort_order - b.sort_order || a.id - b.id),
);

function rawCoverPathOf(c: CollectionRow): string | null {
  if (c.cover_path) return c.cover_path;
  for (const gid of c.game_ids) {
    const g = gameById.value.get(gid);
    if (!g) continue;
    const p = g.meta_cover_path || g.cover_path;
    if (p) return p;
  }
  return null;
}

function shelfCoverSrc(c: CollectionRow): string | null {
  const raw = rawCoverPathOf(c);
  if (!raw) return null;
  const versionKey = c.cover_path ? c.updated_at : raw;
  const src = `${convertFileSrc(raw)}?v=${encodeURIComponent(versionKey)}`;
  if (failedCoverIds.value[c.id] === src) return null;
  return src;
}

function markCoverFailed(id: number, src: string) {
  failedCoverIds.value = { ...failedCoverIds.value, [id]: src };
}

function onSortChange(ev: Event) {
  const mode = (ev.target as HTMLSelectElement).value as CollectionSortMode;
  setCollectionSortMode(mode);
}

async function moveManual(index: number, delta: number) {
  const list = manualCollections.value;
  const target = index + delta;
  if (target < 0 || target >= list.length || busy.value) return;
  const ids = list.map((c) => c.id);
  const [moved] = ids.splice(index, 1);
  ids.splice(target, 0, moved);
  busy.value = true;
  try {
    await api.reorderCollections(ids);
    if (collectionSortMode.value !== "manual") {
      setCollectionSortMode("manual");
    }
    emit("changed");
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    busy.value = false;
  }
}

async function togglePin(c: CollectionRow) {
  if (busy.value) return;
  busy.value = true;
  try {
    await api.setCollectionPinned(c.id, !c.pinned);
    emit("changed");
    emit("toast", !c.pinned ? "已置顶到侧栏" : "已取消置顶");
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    busy.value = false;
  }
}

function openRename(c: CollectionRow) {
  renameTarget.value = c;
  renameDraft.value = c.name;
  void nextTick(() => {
    renameInputEl.value?.focus();
    renameInputEl.value?.select();
  });
}

function closeRename() {
  renameTarget.value = null;
  renameDraft.value = "";
}

async function submitRename() {
  const target = renameTarget.value;
  if (!target || busy.value) return;
  const name = renameDraft.value.trim();
  if (!name) {
    emit("toast", "名称不能为空", true);
    return;
  }
  if (name === target.name) {
    closeRename();
    return;
  }
  busy.value = true;
  try {
    await api.renameCollection(target.id, name);
    closeRename();
    emit("changed");
    emit("toast", "已重命名");
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    busy.value = false;
  }
}

async function deleteShelf(c: CollectionRow) {
  if (busy.value) return;
  const ok = await askConfirm(
    "删除收藏夹",
    `确定删除收藏夹「${c.name}」？游戏档案不受影响。`,
    { confirmText: "删除", danger: true },
  );
  if (!ok) return;
  busy.value = true;
  try {
    await api.deleteCollection(c.id);
    emit("changed");
    emit("toast", `已删除「${c.name}」`);
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    busy.value = false;
  }
}

// ---------------------------------------------------------------------------
// 手动指定封面（SakuMeta\bookshelf）
// ---------------------------------------------------------------------------

const coverCandidateGames = computed(() => {
  const target = coverTarget.value;
  if (!target) return [];
  const out: { id: number; title: string; path: string; src: string }[] = [];
  for (const gid of target.game_ids) {
    const g = gameById.value.get(gid);
    if (!g) continue;
    const p = g.meta_cover_path || g.cover_path;
    if (!p) continue;
    out.push({
      id: g.id,
      title: g.display_name,
      path: p,
      src: `${convertFileSrc(p)}?v=${encodeURIComponent(g.updated_at)}`,
    });
  }
  return out;
});

function openCoverPicker(c: CollectionRow) {
  coverTarget.value = c;
}

function closeCoverPicker() {
  if (urlImportBusy.value) return;
  urlImportOpen.value = false;
  urlImportError.value = null;
  coverTarget.value = null;
}

function openUrlCoverImport() {
  if (!coverTarget.value || busy.value || urlImportBusy.value) return;
  urlImportError.value = null;
  urlImportOpen.value = true;
}

function closeUrlCoverImport() {
  if (urlImportBusy.value) return;
  urlImportOpen.value = false;
  urlImportError.value = null;
}

async function submitUrlCoverImport(url: string) {
  const target = coverTarget.value;
  if (!target || busy.value || urlImportBusy.value) return;
  urlImportBusy.value = true;
  busy.value = true;
  urlImportError.value = null;
  try {
    await api.setCollectionCoverFromUrl(target.id, url);
    urlImportOpen.value = false;
    coverTarget.value = null;
    emit("changed");
    emit("toast", "封面已更新");
  } catch (e) {
    urlImportError.value = errorText(e);
  } finally {
    urlImportBusy.value = false;
    busy.value = false;
  }
}

async function applyCoverFromPath(sourcePath: string) {
  const target = coverTarget.value;
  if (!target || busy.value) return;
  busy.value = true;
  try {
    await api.setCollectionCover(target.id, sourcePath);
    closeCoverPicker();
    emit("changed");
    emit("toast", "封面已更新");
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    busy.value = false;
  }
}

async function pickLocalCoverFile() {
  const target = coverTarget.value;
  if (!target || busy.value) return;
  try {
    const picked = await openDialog({
      multiple: false,
      title: "选择封面图片",
      filters: [{ name: "图片", extensions: ["jpg", "jpeg", "png", "webp", "gif", "bmp"] }],
    });
    if (!picked || typeof picked !== "string") return;
    await applyCoverFromPath(picked);
  } catch (e) {
    emit("toast", errorText(e), true);
  }
}

async function resetCover() {
  const target = coverTarget.value;
  if (!target || busy.value) return;
  busy.value = true;
  try {
    await api.clearCollectionCover(target.id);
    closeCoverPicker();
    emit("changed");
    emit("toast", "已恢复默认封面");
  } catch (e) {
    emit("toast", errorText(e), true);
  } finally {
    busy.value = false;
  }
}

function onKeydown(e: KeyboardEvent) {
  if (e.key === "Escape") {
    if (urlImportOpen.value) return;
    if (renameTarget.value) closeRename();
    else if (coverTarget.value) closeCoverPicker();
  }
}

// ---------------------------------------------------------------------------
// v0.6.0：书架墙滚动位置记忆（单步下钻返回）
// ---------------------------------------------------------------------------

const scrollEl = ref<HTMLElement | null>(null);
/** 首载时列表尚未渲染，等 loading 结束再恢复，否则 scrollTop 会被 clamp 到 0 */
let stopLoadingWatch: (() => void) | null = null;

function restoreWhenReady(top: number) {
  const apply = () => {
    void nextTick(() => setContainerScrollTop("wall", top));
  };
  if (!props.loading) {
    apply();
    return;
  }
  stopLoadingWatch = watch(
    () => props.loading,
    (loadingNow) => {
      if (!loadingNow) {
        stopLoadingWatch?.();
        stopLoadingWatch = null;
        apply();
      }
    },
  );
}

/** 点开收藏夹前记录书架墙滚动位置（App 侧 openCollection 保留下钻记忆） */
function onOpenCollection(id: number) {
  saveDrillOrigin("collections", "wall");
  emit("openCollection", id);
}

onMounted(() => {
  window.addEventListener("keydown", onKeydown);
  registerScrollContainer("wall", scrollEl.value);
  const saved = consumeDrillReturn("collections");
  restoreWhenReady(saved?.scrollTop ?? 0);
});

onUnmounted(() => {
  window.removeEventListener("keydown", onKeydown);
  registerScrollContainer("wall", null);
  stopLoadingWatch?.();
  stopLoadingWatch = null;
});
</script>

<template>
  <div class="wall-view">
    <div class="wall-header">
      <div class="wall-title-wrap">
        <h1 class="wall-title">全部收藏</h1>
        <span class="wall-count"><strong>{{ collections.length }}</strong> 个收藏夹</span>
      </div>

      <div class="wall-actions">
        <template v-if="!sortPanel">
          <input
            v-model="keyword"
            type="text"
            class="wall-search"
            placeholder="搜索收藏夹…"
          />
          <select
            class="wall-sort-select"
            :value="collectionSortMode"
            @change="onSortChange"
          >
            <option value="title">按标题</option>
            <option value="created_at">按创建时间</option>
            <option value="manual">手动顺序</option>
          </select>
        </template>

        <button
          v-if="collections.length > 1"
          type="button"
          class="wall-btn"
          :class="{ primary: sortPanel }"
          @click="sortPanel = !sortPanel"
        >
          {{ sortPanel ? "完成" : "调整顺序" }}
        </button>

        <button
          v-if="!sortPanel"
          type="button"
          class="wall-btn primary"
          @click="emit('createCollection')"
        >
          + 新建收藏
        </button>
      </div>
    </div>

    <div class="wall-scroll" ref="scrollEl">
      <div v-if="collections.length === 0" class="wall-empty">
        <div>暂无收藏夹</div>
        <button type="button" class="wall-btn primary" @click="emit('createCollection')">
          + 新建收藏
        </button>
      </div>

      <div v-else-if="sortPanel" class="wall-sort-list">
        <div v-for="(c, idx) in manualCollections" :key="c.id" class="wall-sort-row">
          <span class="wall-sort-idx">{{ idx + 1 }}</span>
          <div class="wall-sort-thumb">
            <img
              v-if="shelfCoverSrc(c)"
              :src="shelfCoverSrc(c)!"
              alt=""
              @error="markCoverFailed(c.id, shelfCoverSrc(c)!)"
            />
            <span v-else>{{ c.name.slice(0, 1) }}</span>
          </div>
          <span class="wall-sort-name" :title="c.name">{{ c.name }}</span>
          <span class="wall-sort-num">{{ c.game_ids.length }}</span>
          <div class="wall-sort-btns">
            <button
              type="button"
              class="wall-btn sm"
              :disabled="idx === 0 || busy"
              @click="moveManual(idx, -1)"
            >
              上移
            </button>
            <button
              type="button"
              class="wall-btn sm"
              :disabled="idx === manualCollections.length - 1 || busy"
              @click="moveManual(idx, 1)"
            >
              下移
            </button>
          </div>
        </div>
      </div>

      <div v-else-if="displayedCollections.length === 0" class="wall-empty">
        <div>没有匹配的收藏夹</div>
      </div>

      <div v-else class="wall-grid">
        <article
          v-for="c in displayedCollections"
          :key="c.id"
          class="shelf-card"
          :class="{ pinned: c.pinned }"
          @click="onOpenCollection(c.id)"
        >
          <div class="shelf-cover">
            <img
              v-if="shelfCoverSrc(c)"
              :src="shelfCoverSrc(c)!"
              alt=""
              @error="markCoverFailed(c.id, shelfCoverSrc(c)!)"
            />
            <span v-else class="shelf-cover-fallback">{{ c.name.slice(0, 1) }}</span>

            <span v-if="c.pinned" class="shelf-pin-flag" title="已置顶到侧栏">
              <svg viewBox="0 0 24 24" fill="currentColor" stroke="currentColor" stroke-width="2">
                <path d="M12 17v5" />
                <path d="M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H8a2 2 0 0 0 0 4 1 1 0 0 1 1 1z" />
              </svg>
            </span>

            <div class="shelf-hover-tools" @click.stop>
              <button
                type="button"
                class="shelf-icon-btn"
                title="设置封面"
                @click="openCoverPicker(c)"
              >
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
                  <rect x="3" y="3" width="18" height="18" rx="2" />
                  <circle cx="9" cy="9" r="2" />
                  <path d="m21 15-3.086-3.086a2 2 0 0 0-2.828 0L6 21" />
                </svg>
              </button>
              <button
                type="button"
                class="shelf-icon-btn"
                :class="{ active: c.pinned }"
                :title="c.pinned ? '取消置顶' : '置顶到侧栏'"
                @click="togglePin(c)"
              >
                <svg
                  viewBox="0 0 24 24"
                  :fill="c.pinned ? 'currentColor' : 'none'"
                  stroke="currentColor"
                  stroke-width="2"
                >
                  <path d="M12 17v5" />
                  <path d="M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H8a2 2 0 0 0 0 4 1 1 0 0 1 1 1z" />
                </svg>
              </button>
              <button
                type="button"
                class="shelf-icon-btn"
                title="重命名"
                @click="openRename(c)"
              >
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
                  <path d="M12 20h9" />
                  <path d="M16.5 3.5a2.1 2.1 0 0 1 3 3L7 19l-4 1 1-4z" />
                </svg>
              </button>
              <button
                type="button"
                class="shelf-icon-btn danger"
                title="删除"
                @click="deleteShelf(c)"
              >
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
                  <path d="M3 6h18" />
                  <path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6" />
                  <path d="M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2" />
                </svg>
              </button>
            </div>
          </div>

          <div class="shelf-info">
            <span class="shelf-name" :title="c.name">{{ c.name }}</span>
            <span class="shelf-num">{{ c.game_ids.length }}</span>
          </div>
        </article>
      </div>
    </div>

    <!-- 重命名弹窗 -->
    <div v-if="renameTarget" class="simple-modal-mask" v-mask-close="closeRename">
      <div class="simple-modal">
        <h3 class="simple-modal-title">重命名收藏夹</h3>
        <input
          ref="renameInputEl"
          v-model="renameDraft"
          type="text"
          maxlength="32"
          class="simple-modal-input"
          placeholder="收藏夹名称"
          @keydown.enter="submitRename"
        />
        <div class="simple-modal-footer">
          <button type="button" class="wall-btn" @click="closeRename">取消</button>
          <button type="button" class="wall-btn primary" :disabled="busy" @click="submitRename">
            确定
          </button>
        </div>
      </div>
    </div>

    <!-- 设置封面弹窗 -->
    <div v-if="coverTarget" class="simple-modal-mask" v-mask-close="closeCoverPicker">
      <div class="simple-modal wide">
        <h3 class="simple-modal-title">设置封面 · {{ coverTarget.name }}</h3>
        <div class="cover-picker-top">
          <span class="cover-picker-path">SakuMeta\bookshelf\</span>
          <div class="cover-picker-actions">
            <button
              v-if="coverTarget.cover_path"
              type="button"
              class="img-icon-btn"
              data-tip="恢复默认封面"
              aria-label="恢复默认封面"
              :disabled="busy"
              @click="resetCover"
            >
              <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M3 12a9 9 0 1 0 3-6.7L3 8"/><path d="M3 3v5h5"/></svg>
            </button>
            <button
              type="button"
              class="img-icon-btn accent"
              data-tip="本地导入"
              aria-label="本地导入封面"
              :disabled="busy"
              @click="pickLocalCoverFile"
            >
              <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/><path d="M12 11v6"/><path d="m9.5 13.5 2.5-2.5 2.5 2.5"/></svg>
            </button>
            <button
              type="button"
              class="img-icon-btn accent"
              data-tip="在线图片"
              aria-label="在线导入封面"
              :disabled="busy"
              @click="openUrlCoverImport"
            >
              <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9"/><path d="M3.6 9h16.8"/><path d="M3.6 15h16.8"/><path d="M12 3a14 14 0 0 1 0 18"/><path d="M12 3a14 14 0 0 0 0 18"/></svg>
            </button>
          </div>
        </div>

        <div v-if="coverCandidateGames.length === 0" class="cover-picker-empty">
          暂无可选游戏封面
        </div>
        <div v-else class="cover-picker-grid">
          <button
            v-for="item in coverCandidateGames"
            :key="item.id"
            type="button"
            class="cover-option"
            @click="applyCoverFromPath(item.path)"
          >
            <img :src="item.src" alt="" />
            <span>{{ item.title }}</span>
          </button>
        </div>

        <div class="simple-modal-footer">
          <button type="button" class="wall-btn" @click="closeCoverPicker">关闭</button>
        </div>
      </div>
    </div>

    <ImportImageUrlDialog
      :open="urlImportOpen"
      title="导入在线图片 · 收藏架封面"
      :busy="urlImportBusy"
      :error="urlImportError"
      @close="closeUrlCoverImport"
      @submit="submitUrlCoverImport"
    />
  </div>
</template>
