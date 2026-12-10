<script setup lang="ts">
defineProps<{
  title?: string;
  subtitle?: string;
  dirty?: boolean;
}>();
</script>

<template>
  <section
    class="rounded-xl border p-4 sm:p-5 mb-4"
    style="background: var(--surface); border-color: var(--border);"
  >
    <header
      v-if="title || $slots.actions"
      class="flex flex-wrap items-start justify-between gap-2 pb-3 mb-3 border-b"
      style="border-color: var(--border);"
    >
      <div class="min-w-0">
        <div class="flex items-center gap-2 flex-wrap">
          <h3 v-if="title" class="text-[15px] font-semibold m-0" style="color: var(--text);">
            {{ title }}
          </h3>
          <span
            v-if="dirty"
            class="inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[11px] font-medium border"
            style="background: var(--warn-soft); color: var(--warn-text); border-color: var(--warn);"
          >
            有未保存更改
          </span>
        </div>
        <p v-if="subtitle" class="text-xs mt-1 mb-0" style="color: var(--text-muted);">
          {{ subtitle }}
        </p>
      </div>
      <div v-if="$slots.actions" class="flex items-center gap-2 flex-wrap">
        <slot name="actions" />
      </div>
    </header>
    <slot />
  </section>
</template>
