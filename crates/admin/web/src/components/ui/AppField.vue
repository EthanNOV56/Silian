<script setup lang="ts">
defineProps<{
  label: string;
  hint?: string;
  span2?: boolean;
}>();
</script>

<template>
  <div :class="['flex flex-col gap-1 min-w-0', span2 ? 'sm:col-span-2' : '']">
    <label class="text-xs font-medium flex items-center justify-between gap-2" style="color: var(--text-secondary);">
      <span>{{ label }}</span>
      <span v-if="hint" class="text-[11px] font-normal" style="color: var(--text-muted);">
        {{ hint }}
      </span>
    </label>
    <slot />
  </div>
</template>
