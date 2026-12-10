<script setup lang="ts">
defineProps<{
  text: string;
}>();
</script>

<template>
  <div
    class="rounded-lg border border-dashed px-4 py-6 text-center text-xs"
    style="border-color: var(--border-strong); color: var(--text-muted); background: var(--surface-elevated);"
  >
    {{ text }}
  </div>
</template>
