import { reactive } from 'vue';

export type ToastKind = 'success' | 'error' | 'info';

export interface ToastItem {
  id: number;
  message: string;
  kind: ToastKind;
}

let seq = 1;
export const toasts = reactive<ToastItem[]>([]);

export function pushToast(message: string, kind: ToastKind = 'success', durationMs?: number): void {
  const id = seq++;
  toasts.push({ id, message, kind });
  const ttl = durationMs ?? (kind === 'error' ? 4500 : 2800);
  window.setTimeout(() => {
    dismissToast(id);
  }, ttl);
}

export function dismissToast(id: number): void {
  const idx = toasts.findIndex((t) => t.id === id);
  if (idx >= 0) {
    toasts.splice(idx, 1);
  }
}

export function toastSuccess(message: string): void {
  pushToast(message, 'success');
}

export function toastError(message: string): void {
  pushToast(message, 'error');
}

export function toastInfo(message: string): void {
  pushToast(message, 'info');
}
