import type { Directive } from "vue";

export type MaskCloseHandler = () => unknown;
export type MaskCloseDirective = Directive<HTMLElement, MaskCloseHandler | undefined>;

interface MaskCloseState {
  handler: MaskCloseHandler | undefined;
  downOnSelf: boolean;
  onPointerDown: (e: PointerEvent) => void;
  onPointerCancel: () => void;
  onClick: (e: MouseEvent) => void;
}

const stateMap = new WeakMap<HTMLElement, MaskCloseState>();

export const vMaskClose: MaskCloseDirective = {
  mounted(el, binding) {
    const state: MaskCloseState = {
      handler: binding.value,
      downOnSelf: false,
      onPointerDown(e: PointerEvent) {
        state.downOnSelf = e.button === 0 && e.target === el;
      },
      onPointerCancel() {
        state.downOnSelf = false;
      },
      onClick(e: MouseEvent) {
        const shouldClose = state.downOnSelf && e.target === el;
        state.downOnSelf = false;
        if (shouldClose) {
          state.handler?.();
        }
      },
    };

    stateMap.set(el, state);
    el.addEventListener("pointerdown", state.onPointerDown, { capture: true });
    el.addEventListener("pointercancel", state.onPointerCancel);
    el.addEventListener("click", state.onClick);
  },
  updated(el, binding) {
    const state = stateMap.get(el);
    if (state) {
      state.handler = binding.value;
    }
  },
  unmounted(el) {
    const state = stateMap.get(el);
    if (!state) return;
    el.removeEventListener("pointerdown", state.onPointerDown, true);
    el.removeEventListener("pointercancel", state.onPointerCancel);
    el.removeEventListener("click", state.onClick);
    stateMap.delete(el);
  },
};

declare module "vue" {
  export interface GlobalDirectives {
    vMaskClose: MaskCloseDirective;
  }
}
