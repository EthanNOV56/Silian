import { reactive } from 'vue';

export interface ConfirmOptions {
  title: string;
  message: string;
  confirmLabel?: string;
  cancelLabel?: string;
  danger?: boolean;
}

interface ConfirmState {
  open: boolean;
  title: string;
  message: string;
  confirmLabel: string;
  cancelLabel: string;
  danger: boolean;
  resolver: ((accepted: boolean) => void) | null;
}

export const confirmState = reactive<ConfirmState>({
  open: false,
  title: '',
  message: '',
  confirmLabel: '确认',
  cancelLabel: '取消',
  danger: false,
  resolver: null,
});

export function confirmAction(opts: ConfirmOptions): Promise<boolean> {
  if (confirmState.resolver) {
    confirmState.resolver(false);
    confirmState.resolver = null;
  }
  confirmState.open = true;
  confirmState.title = opts.title;
  confirmState.message = opts.message;
  confirmState.confirmLabel = opts.confirmLabel ?? (opts.danger ? '确认执行' : '确认');
  confirmState.cancelLabel = opts.cancelLabel ?? '取消';
  confirmState.danger = Boolean(opts.danger);
  return new Promise<boolean>((resolve) => {
    confirmState.resolver = resolve;
  });
}

export function resolveConfirm(accepted: boolean): void {
  const fn = confirmState.resolver;
  confirmState.open = false;
  confirmState.resolver = null;
  if (fn) {
    fn(accepted);
  }
}
