<script setup lang="ts">
import { Loader2 } from 'lucide-vue-next';
import { computed } from 'vue';

const props = withDefaults(
  defineProps<{
    variant?: 'primary' | 'secondary' | 'danger' | 'success' | 'ghost';
    size?: 'sm' | 'md';
    loading?: boolean;
    disabled?: boolean;
    type?: 'button' | 'submit' | 'reset';
    block?: boolean;
  }>(),
  {
    variant: 'primary',
    size: 'md',
    loading: false,
    disabled: false,
    type: 'button',
    block: false,
  },
);

const isDisabled = computed(() => props.disabled || props.loading);

const variantStyle = computed(() => {
  switch (props.variant) {
    case 'secondary':
      return {
        background: 'var(--surface-elevated)',
        color: 'var(--text)',
        borderColor: 'var(--border-strong)',
      };
    case 'danger':
      return {
        background: 'var(--danger)',
        color: '#ffffff',
        borderColor: 'transparent',
      };
    case 'success':
      return {
        background: 'var(--ok)',
        color: '#ffffff',
        borderColor: 'transparent',
      };
    case 'ghost':
      return {
        background: 'transparent',
        color: 'var(--text-secondary)',
        borderColor: 'transparent',
      };
    default:
      return {
        background: 'var(--accent)',
        color: '#ffffff',
        borderColor: 'transparent',
      };
  }
});
</script>

<template>
  <button
    :type="type"
    :disabled="isDisabled"
    :style="variantStyle"
    :class="[
      'inline-flex items-center justify-center gap-1.5 rounded-lg border font-medium transition-opacity cursor-pointer select-none whitespace-nowrap',
      size === 'sm' ? 'px-2.5 py-1 text-xs' : 'px-3.5 py-1.5 text-sm',
      block ? 'w-full' : '',
      isDisabled ? 'opacity-55 cursor-not-allowed' : 'hover:opacity-90 active:opacity-80',
    ]"
  >
    <Loader2 v-if="loading" class="h-3.5 w-3.5 animate-spin shrink-0" />
    <slot />
  </button>
</template>
