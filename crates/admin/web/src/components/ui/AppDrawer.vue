<script setup lang="ts">
import { X } from 'lucide-vue-next';
import { onMounted, onUnmounted } from 'vue';

const props = defineProps<{
  open: boolean;
  title: string;
  subtitle?: string;
}>();

const emit = defineEmits<{
  close: [];
}>();

function onKeydown(e: KeyboardEvent): void {
  if (props.open && e.key === 'Escape') {
    emit('close');
  }
}

onMounted(() => window.addEventListener('keydown', onKeydown));
onUnmounted(() => window.removeEventListener('keydown', onKeydown));
</script>

<template>
  <Teleport to="body">
    <div
      v-if="open"
      class="fixed inset-0 z-50 flex justify-end"
      style="background: rgba(2, 6, 23, 0.6);"
      @click.self="emit('close')"
    >
      <div
        class="h-full w-full max-w-xl flex flex-col border-l overflow-hidden"
        style="background: var(--surface); border-color: var(--border); box-shadow: var(--shadow);"
      >
        <div
          class="flex items-start justify-between gap-3 px-5 py-4 border-b"
          style="border-color: var(--border);"
        >
          <div class="min-w-0">
            <h3 class="text-base font-semibold m-0">{{ title }}</h3>
            <p v-if="subtitle" class="text-xs mt-1 mb-0" style="color: var(--text-muted);">
              {{ subtitle }}
            </p>
          </div>
          <button
            type="button"
            class="p-1.5 rounded-lg border cursor-pointer"
            style="background: var(--surface-elevated); border-color: var(--border); color: var(--text-secondary);"
            aria-label="关闭抽屉"
            @click="emit('close')"
          >
            <X class="h-4 w-4" />
          </button>
        </div>
        <div class="flex-1 overflow-y-auto px-5 py-4">
          <slot />
        </div>
        <div
          v-if="$slots.footer"
          class="px-5 py-3.5 border-t flex items-center justify-end gap-2 flex-wrap"
          style="border-color: var(--border); background: var(--surface-elevated);"
        >
          <slot name="footer" />
        </div>
      </div>
    </div>
  </Teleport>
</template>
