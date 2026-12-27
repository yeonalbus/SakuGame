<script setup lang="ts">
import { confirmState, resolveConfirm } from "../confirm";

function onMask() {
  resolveConfirm(false);
}
</script>

<template>
  <div v-if="confirmState" class="modal-mask" v-mask-close="onMask">
    <div class="modal">
      <div class="modal-title">{{ confirmState.title }}</div>
      <div class="modal-body">{{ confirmState.message }}</div>
      <div class="modal-actions">
        <button @click="resolveConfirm('cancel')">{{ confirmState.cancelText }}</button>
        <button
          v-if="confirmState.secondaryText"
          @click="resolveConfirm('secondary')"
        >
          {{ confirmState.secondaryText }}
        </button>
        <button
          :class="confirmState.danger ? 'danger-solid' : 'primary'"
          @click="resolveConfirm('confirm')"
        >
          {{ confirmState.confirmText }}
        </button>
      </div>
    </div>
  </div>
</template>
