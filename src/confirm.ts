// 应用内确认对话框（替代 window.confirm：系统弹窗样式不可控，且在 WebView 下行为不一致）
import { ref } from "vue";

export type ChoiceResult = "cancel" | "secondary" | "confirm";

export interface ConfirmRequest {
  title: string;
  message: string;
  cancelText: string;
  secondaryText?: string;
  confirmText: string;
  danger: boolean;
  resolve: (result: ChoiceResult) => void;
}

export const confirmState = ref<ConfirmRequest | null>(null);

export interface ConfirmOptions {
  confirmText?: string;
  cancelText?: string;
  danger?: boolean;
}

export interface ChoiceOptions {
  cancelText?: string;
  secondaryText: string;
  confirmText: string;
  danger?: boolean;
}

/** 弹出确认框；返回 Promise<boolean>（确定 = true，取消 / 关闭 = false） */
export function askConfirm(
  title: string,
  message: string,
  options: ConfirmOptions = {},
): Promise<boolean> {
  // 已有未决的确认框：先按取消处理，避免 Promise 永久挂起
  if (confirmState.value) {
    confirmState.value.resolve("cancel");
  }
  return new Promise<boolean>((resolve) => {
    confirmState.value = {
      title,
      message,
      cancelText: options.cancelText ?? "取消",
      confirmText: options.confirmText ?? "确定",
      danger: options.danger ?? false,
      resolve: (res) => resolve(res === "confirm"),
    };
  });
}

/** 弹出三选一对话框（取消 / 中间操作 / 确认） */
export function askChoice(
  title: string,
  message: string,
  options: ChoiceOptions,
): Promise<ChoiceResult> {
  if (confirmState.value) {
    confirmState.value.resolve("cancel");
  }
  return new Promise<ChoiceResult>((resolve) => {
    confirmState.value = {
      title,
      message,
      cancelText: options.cancelText ?? "取消",
      secondaryText: options.secondaryText,
      confirmText: options.confirmText,
      danger: options.danger ?? false,
      resolve,
    };
  });
}

export function resolveConfirm(result: boolean | ChoiceResult) {
  const pending = confirmState.value;
  confirmState.value = null;
  if (!pending) return;
  if (typeof result === "boolean") {
    pending.resolve(result ? "confirm" : "cancel");
  } else {
    pending.resolve(result);
  }
}
