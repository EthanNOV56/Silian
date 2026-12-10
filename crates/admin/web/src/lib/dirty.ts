import { computed, onUnmounted, reactive } from 'vue';

const dirtySources = reactive<Record<string, boolean>>({});

export const hasUnsavedChanges = computed(() =>
  Object.values(dirtySources).some((v) => v),
);

export function setDirtyFlag(key: string, dirty: boolean): void {
  if (dirty) {
    dirtySources[key] = true;
  } else {
    delete dirtySources[key];
  }
}

export function clearAllDirtyFlags(): void {
  for (const key of Object.keys(dirtySources)) {
    delete dirtySources[key];
  }
}

export function useDirtyScope(key: string): { setDirty: (dirty: boolean) => void } {
  const setDirty = (dirty: boolean): void => {
    setDirtyFlag(key, dirty);
  };
  onUnmounted(() => {
    setDirtyFlag(key, false);
  });
  return { setDirty };
}
