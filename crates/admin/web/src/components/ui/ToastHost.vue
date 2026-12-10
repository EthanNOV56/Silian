<script setup lang="ts">
import { AlertCircle, CheckCircle2, Info, X } from 'lucide-vue-next';
import { dismissToast, toasts } from '@/lib/toast';
</script>

<template>
  <div
    class="fixed right-4 bottom-4 z-[60] flex flex-col gap-2 max-w-sm w-[calc(100vw-2rem)] pointer-events-none"
  >
    <div
      v-for="item in toasts"
      :key="item.id"
      class="pointer-events-auto flex items-start gap-2.5 rounded-xl border px-3.5 py-2.5 text-sm"
      :style="{
        background: 'var(--surface)',
        boxShadow: 'var(--shadow)',
        borderColor:
          item.kind === 'error'
            ? 'var(--danger)'
            : item.kind === 'info'
              ? 'var(--accent)'
              : 'var(--ok)',
      }"
    >
      <AlertCircle
        v-if="item.kind === 'error'"
        class="h-4 w-4 shrink-0 mt-0.5"
        style="color: var(--danger-text);"
      />
      <Info
        v-else-if="item.kind === 'info'"
        class="h-4 w-4 shrink-0 mt-0.5"
        style="color: var(--accent-text);"
      />
      <CheckCircle2
        v-else
        class="h-4 w-4 shrink-0 mt-0.5"
        style="color: var(--ok-text);"
      />
      <span class="flex-1 text-xs leading-relaxed">{{ item.message }}</span>
      <button
        type="button"
        class="opacity-70 hover:opacity-100 cursor-pointer"
        style="background: transparent; border: 0; color: var(--text-muted);"
        aria-label="关闭通知"
        @click="dismissToast(item.id)"
      >
        <X class="h-3.5 w-3.5" />
      </button>
    </div>
  </div>
</template>
