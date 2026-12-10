<script setup lang="ts">
import { computed } from 'vue';

const props = withDefaults(
  defineProps<{
    tone?: 'neutral' | 'ok' | 'warn' | 'err' | 'info';
    title?: string;
  }>(),
  {
    tone: 'neutral',
  },
);

const badgeStyle = computed(() => {
  switch (props.tone) {
    case 'ok':
      return {
        background: 'var(--ok-soft)',
        color: 'var(--ok-text)',
        borderColor: 'var(--ok)',
      };
    case 'warn':
      return {
        background: 'var(--warn-soft)',
        color: 'var(--warn-text)',
        borderColor: 'var(--warn)',
      };
    case 'err':
      return {
        background: 'var(--danger-soft)',
        color: 'var(--danger-text)',
        borderColor: 'var(--danger)',
      };
    case 'info':
      return {
        background: 'var(--accent-soft)',
        color: 'var(--accent-text)',
        borderColor: 'var(--accent)',
      };
    default:
      return {
        background: 'var(--surface-elevated)',
        color: 'var(--text-secondary)',
        borderColor: 'var(--border)',
      };
  }
});
</script>

<template>
  <span
    :title="title"
    :style="badgeStyle"
    class="inline-flex items-center gap-1 rounded-full border px-2 py-0.5 text-[11px] font-medium whitespace-nowrap"
  >
    <slot />
  </span>
</template>
