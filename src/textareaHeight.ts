import type { Directive } from "vue";

export type TextareaHeightBucket = "detail" | "notes" | "changelog" | "memo";
export type TextareaHeightDirective = Directive<HTMLTextAreaElement, TextareaHeightBucket>;

const STORAGE_PREFIX = "saku.textareaHeight.";
const MIN_HEIGHT = 72;

const memoryHeights = new Map<TextareaHeightBucket, number>();

function loadHeight(bucket: TextareaHeightBucket): number | null {
  try {
    const raw = localStorage.getItem(STORAGE_PREFIX + bucket);
    if (raw !== null) {
      const n = Number(raw);
      if (Number.isFinite(n) && n >= MIN_HEIGHT) {
        const rounded = Math.round(n);
        memoryHeights.set(bucket, rounded);
        return rounded;
      }
    }
  } catch {
    /* localStorage 不可用（隐私模式等）时静默降级为内存状态 */
  }
  return memoryHeights.get(bucket) ?? null;
}

function saveHeight(bucket: TextareaHeightBucket, height: number) {
  if (!Number.isFinite(height)) return;
  const rounded = Math.round(height);
  if (rounded < MIN_HEIGHT) return;
  memoryHeights.set(bucket, rounded);
  try {
    localStorage.setItem(STORAGE_PREFIX + bucket, String(rounded));
  } catch {
    /* 静默降级 */
  }
}

interface TextareaHeightState {
  bucket: TextareaHeightBucket;
  onMouseDown: (e: MouseEvent) => void;
  activeMouseUp: (() => void) | null;
}

const stateMap = new WeakMap<HTMLTextAreaElement, TextareaHeightState>();

export const vTextareaHeight: TextareaHeightDirective = {
  mounted(el, binding) {
    const saved = loadHeight(binding.value);
    if (saved !== null) {
      el.style.height = `${saved}px`;
    }

    const state: TextareaHeightState = {
      bucket: binding.value,
      activeMouseUp: null,
      onMouseDown(e: MouseEvent) {
        if (e.button !== 0) return;
        const startStyleHeight = el.style.height;
        const startOffsetHeight = el.offsetHeight;

        if (state.activeMouseUp) {
          window.removeEventListener("mouseup", state.activeMouseUp);
          state.activeMouseUp = null;
        }

        const onMouseUp = () => {
          state.activeMouseUp = null;
          if (el.style.height !== startStyleHeight || el.offsetHeight !== startOffsetHeight) {
            const px = parseFloat(el.style.height);
            const h = Number.isFinite(px) ? px : el.offsetHeight;
            saveHeight(state.bucket, h);
          }
        };

        state.activeMouseUp = onMouseUp;
        window.addEventListener("mouseup", onMouseUp, { once: true });
      },
    };

    stateMap.set(el, state);
    el.addEventListener("mousedown", state.onMouseDown);
  },
  updated(el, binding) {
    const state = stateMap.get(el);
    if (!state) return;
    if (binding.value !== state.bucket) {
      state.bucket = binding.value;
      const saved = loadHeight(binding.value);
      el.style.height = saved !== null ? `${saved}px` : "";
    }
  },
  unmounted(el) {
    const state = stateMap.get(el);
    if (!state) return;
    el.removeEventListener("mousedown", state.onMouseDown);
    if (state.activeMouseUp) {
      window.removeEventListener("mouseup", state.activeMouseUp);
      state.activeMouseUp = null;
    }
    stateMap.delete(el);
  },
};

declare module "vue" {
  export interface GlobalDirectives {
    vTextareaHeight: TextareaHeightDirective;
  }
}
