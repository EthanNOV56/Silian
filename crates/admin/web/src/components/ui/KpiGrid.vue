<script setup lang="ts">
export interface KpiItem {
  label: string;
  value: string | number;
  sub?: string;
  tone?: 'neutral' | 'ok' | 'warn' | 'err' | 'info';
}

defineProps<{
  items: KpiItem[];
}>();

function valueColor(tone?: KpiItem['tone']): string {
  switch (tone) {
    case 'ok':
      return 'var(--ok-text)';
    case 'warn':
      return 'var(--warn-text)';
    case 'err':
      return 'var(--danger-text)';
    case 'info':
      return 'var(--accent-text)';
    default:
      return 'var(--text)';
  }
}
</script>

<template>
  <div class="grid grid-cols-2 sm:grid-cols-3 lg:grid-cols-4 gap-3 mb-4">
    <div
      v-for="item in items"
      :key="item.label"
      class="rounded-xl border px-3.5 py-3"
      style="background: var(--surface); border-color: var(--border);"
    >
      <div class="text-xs" style="color: var(--text-muted);">{{ item.label }}</div>
      <div
        class="text-lg font-semibold mt-1 break-words leading-snug"
        :style="{ color: valueColor(item.tone) }"
      >
        {{ item.value }}
      </div>
      <div v-if="item.sub" class="text-[11px] mt-0.5 truncate" style="color: var(--text-muted);">
        {{ item.sub }}
      </div>
    </div>
  </div>
</template>
