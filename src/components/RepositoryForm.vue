<script setup lang="ts">
import type { StorageType } from "../types";

export interface RepoFormState {
  name: string;
  drive: string;
  ip: string;
  host: string;
  storageType: StorageType;
}

defineProps<{
  form: RepoFormState;
  editing?: boolean;
  defaultNamePlaceholder?: string;
}>();

const emit = defineEmits<{
  submit: [];
  cancel: [];
  browseDrive: [];
}>();
</script>

<template>
  <div class="repo-form-body">
    <div v-if="editing" class="faint" style="margin-bottom: 8px">
      修改后点「保存修改」即可生效（留空仓库名称则默认显示盘符路径）
    </div>

    <div class="field">
      <label>仓库名称</label>
      <input
        v-model="form.name"
        :placeholder="defaultNamePlaceholder || '可选，留空默认显示盘符路径'"
      />
    </div>

    <div class="field">
      <label>盘符路径 *</label>
      <div class="path-input-row">
        <input v-model="form.drive" placeholder="例如 Z:\Game" />
        <button type="button" class="sm" @click="emit('browseDrive')">浏览…</button>
      </div>
    </div>

    <div class="field">
      <label>IP 路径</label>
      <input v-model="form.ip" placeholder="可选，例如 \\192.168.1.10\资源盘\Game" />
    </div>

    <div class="field">
      <label>主机名路径</label>
      <input v-model="form.host" placeholder="可选，例如 \\nas\资源盘\Game" />
    </div>

    <div class="field">
      <label>仓库类型</label>
      <div
        class="unit-switch"
        title="HDD：先搬运到缓存池再启动，保护仓库本体；SSD：原地直玩，不占用缓存池。建库后可改，但需先清空该仓库缓存并停止游戏。"
      >
        <button
          type="button"
          :class="{ active: form.storageType === 'hdd' }"
          @click="form.storageType = 'hdd'"
        >
          HDD（默认）
        </button>
        <button
          type="button"
          :class="{ active: form.storageType === 'ssd' }"
          @click="form.storageType = 'ssd'"
        >
          SSD
        </button>
      </div>
    </div>

    <div class="faint" style="margin: 4px 0 12px">
      盘符为必填；检测与扫描时按 盘符 → IP → 主机名 的可达性依次尝试。<br />
      HDD：先搬运到缓存池再启动，保护仓库本体；SSD：原地直玩，不占用缓存池。
      建库后可改类型，但需先清空该仓库缓存并停止游戏。
    </div>

    <div style="display: flex; gap: 8px">
      <button type="button" class="primary" @click="emit('submit')">
        {{ editing ? "保存修改" : "确认添加" }}
      </button>
      <button type="button" @click="emit('cancel')">
        {{ editing ? "取消编辑" : "取消" }}
      </button>
    </div>
  </div>
</template>
