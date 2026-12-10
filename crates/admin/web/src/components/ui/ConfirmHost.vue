<script setup lang="ts">
import { AlertTriangle } from 'lucide-vue-next';
import { confirmState, resolveConfirm } from '@/lib/confirm';
import AppButton from './AppButton.vue';
</script>

<template>
  <Teleport to="body">
    <div
      v-if="confirmState.open"
      class="fixed inset-0 z-[70] flex items-center justify-center p-4"
      style="background: rgba(2, 6, 23, 0.65);"
      @click.self="resolveConfirm(false)"
    >
      <div
        class="w-full max-w-md rounded-xl border p-5"
        style="background: var(--surface); border-color: var(--border); box-shadow: var(--shadow);"
      >
        <div class="flex items-start gap-3">
          <div
            class="rounded-lg p-2 shrink-0"
            :style="{
              background: confirmState.danger ? 'var(--danger-soft)' : 'var(--warn-soft)',
              color: confirmState.danger ? 'var(--danger-text)' : 'var(--warn-text)',
            }"
          >
            <AlertTriangle class="h-5 w-5" />
          </div>
          <div class="min-w-0 flex-1">
            <h3 class="text-base font-semibold m-0">{{ confirmState.title }}</h3>
            <p class="text-sm mt-1.5 mb-0 leading-relaxed" style="color: var(--text-secondary);">
              {{ confirmState.message }}
            </p>
          </div>
        </div>
        <div class="flex justify-end gap-2 mt-5">
          <AppButton variant="secondary" @click="resolveConfirm(false)">
            {{ confirmState.cancelLabel }}
          </AppButton>
          <AppButton :variant="confirmState.danger ? 'danger' : 'primary'" @click="resolveConfirm(true)">
            {{ confirmState.confirmLabel }}
          </AppButton>
        </div>
      </div>
    </div>
  </Teleport>
</template>
