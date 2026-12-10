<script setup lang="ts">
import { Eye, EyeOff, KeyRound, Moon, ShieldCheck, Sun } from 'lucide-vue-next';
import { ref } from 'vue';
import AppButton from '@/components/ui/AppButton.vue';
import { apiFetch, errorMessage } from '@/lib/api';
import { themeMode, toggleTheme } from '@/lib/theme';

const emit = defineEmits<{
  authenticated: [];
}>();

const token = ref('');
const showToken = ref(false);
const loading = ref(false);
const errMsg = ref('');

async function submitLogin(): Promise<void> {
  errMsg.value = '';
  const trimmed = token.value.trim();
  if (!trimmed) {
    errMsg.value = '请输入 Admin Token';
    return;
  }
  loading.value = true;
  try {
    await apiFetch('/api/admin/auth/login', {
      method: 'POST',
      body: JSON.stringify({ token: trimmed }),
    });
    token.value = '';
    emit('authenticated');
  } catch (err) {
    errMsg.value = `登录失败：${errorMessage(err) === 'unauthorized' ? 'Token 无效' : errorMessage(err)}`;
  } finally {
    loading.value = false;
  }
}
</script>

<template>
  <div class="min-h-screen flex flex-col items-center justify-center p-6 relative" style="background: var(--bg);">
    <button
      type="button"
      class="fixed top-4 right-4 inline-flex items-center gap-1.5 px-3 py-1.5 rounded-lg border text-xs cursor-pointer"
      style="background: var(--surface); border-color: var(--border); color: var(--text-secondary);"
      @click="toggleTheme"
    >
      <Sun v-if="themeMode === 'dark'" class="h-3.5 w-3.5" />
      <Moon v-else class="h-3.5 w-3.5" />
      <span>{{ themeMode === 'dark' ? '浅色模式' : '深色模式' }}</span>
    </button>

    <div
      class="w-full max-w-md rounded-2xl border p-6 sm:p-7"
      style="background: var(--surface); border-color: var(--border); box-shadow: var(--shadow);"
    >
      <div class="flex items-center gap-3 mb-5">
        <div
          class="h-10 w-10 rounded-xl flex items-center justify-center border"
          style="background: var(--accent-soft); border-color: var(--accent); color: var(--accent-text);"
        >
          <KeyRound class="h-5 w-5" />
        </div>
        <div>
          <h1 class="text-lg font-semibold m-0">Silian 管理控制台</h1>
          <p class="text-xs m-0 mt-0.5" style="color: var(--text-muted);">
            Admin WebUI v2 · 本地回环与受控运维入口
          </p>
        </div>
      </div>

      <form class="flex flex-col gap-3.5" @submit.prevent="submitLogin">
        <div>
          <label for="login-token" class="block text-xs font-medium mb-1.5" style="color: var(--text-secondary);">
            Admin Token（SILIAN_ADMIN_TOKEN）
          </label>
          <div class="relative">
            <input
              id="login-token"
              v-model="token"
              :type="showToken ? 'text' : 'password'"
              class="admin-input pr-10"
              placeholder="请输入至少 16 字节 Admin Token"
              autocomplete="current-password"
              autofocus
            />
            <button
              type="button"
              class="absolute right-2 top-1/2 -translate-y-1/2 p-1 rounded cursor-pointer"
              style="background: transparent; border: 0; color: var(--text-muted);"
              :aria-label="showToken ? '隐藏 Token' : '显示 Token'"
              @click="showToken = !showToken"
            >
              <EyeOff v-if="showToken" class="h-4 w-4" />
              <Eye v-else class="h-4 w-4" />
            </button>
          </div>
        </div>

        <div
          v-if="errMsg"
          class="rounded-lg border px-3 py-2 text-xs"
          style="background: var(--danger-soft); border-color: var(--danger); color: var(--danger-text);"
        >
          {{ errMsg }}
        </div>

        <AppButton type="submit" :loading="loading" block>
          登录控制台
        </AppButton>
      </form>

      <div
        class="mt-5 pt-4 border-t flex items-start gap-2 text-xs leading-relaxed"
        style="border-color: var(--border); color: var(--text-muted);"
      >
        <ShieldCheck class="h-4 w-4 shrink-0 mt-0.5" style="color: var(--ok-text);" />
        <span>
          登录态由服务端 SQLite 持久化保存（HttpOnly Cookie，30 天滚动续期）。服务或浏览器重启后无需重复输入 Token；更换
          <code class="inline-code">SILIAN_ADMIN_TOKEN</code> 或点击退出后立即失效。
        </span>
      </div>
    </div>
  </div>
</template>
