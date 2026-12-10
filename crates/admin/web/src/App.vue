<script setup lang="ts">
import { type Component, computed, onMounted, onUnmounted, ref } from 'vue';
import AppShell, { type HealthSummary } from '@/components/layout/AppShell.vue';
import LoginView from '@/components/layout/LoginView.vue';
import ConfirmHost from '@/components/ui/ConfirmHost.vue';
import ToastHost from '@/components/ui/ToastHost.vue';
import { apiFetch, setUnauthorizedHandler } from '@/lib/api';
import { confirmAction } from '@/lib/confirm';
import { clearAllDirtyFlags, hasUnsavedChanges } from '@/lib/dirty';
import { parseHashTab, tabHash, type TabId } from '@/lib/routes';
import { applyTheme, themeMode } from '@/lib/theme';
import { toastInfo } from '@/lib/toast';
import AccessView from '@/views/AccessView.vue';
import KnowledgeView from '@/views/KnowledgeView.vue';
import MemoryView from '@/views/MemoryView.vue';
import OverviewView from '@/views/OverviewView.vue';
import PersonaView from '@/views/PersonaView.vue';
import PluginsView from '@/views/PluginsView.vue';
import ProactiveView from '@/views/ProactiveView.vue';
import ProvidersView from '@/views/ProvidersView.vue';
import ChannelNativeView from '@/views/ChannelNativeView.vue';
import SettingsView from '@/views/SettingsView.vue';
import SocialView from '@/views/SocialView.vue';
import ToolsView from '@/views/ToolsView.vue';
import VisionView from '@/views/VisionView.vue';
import WorldLifeView from '@/views/WorldLifeView.vue';

const authState = ref<'checking' | 'login' | 'ready'>('checking');
const activeTab = ref<TabId>(parseHashTab(window.location.hash));
const brandName = ref('Silian Console');
const brandSub = ref('instance: -');
const health = ref<HealthSummary | null>(null);
const loggingOut = ref(false);

const TAB_VIEWS: Record<TabId, Component> = {
  overview: OverviewView,
  providers: ProvidersView,
  access: AccessView,
  persona: PersonaView,
  memory: MemoryView,
  knowledge: KnowledgeView,
  social: SocialView,
  worldlife: WorldLifeView,
  proactive: ProactiveView,
  tools: ToolsView,
  vision: VisionView,
  channels: ChannelNativeView,
  plugins: PluginsView,
  settings: SettingsView,
};

const activeComponent = computed(() => TAB_VIEWS[activeTab.value]);

async function refreshHealth(): Promise<void> {
  try {
    const res = await fetch('/healthz', { credentials: 'same-origin' });
    if (res.ok) {
      const hz = (await res.json()) as HealthSummary;
      if (hz && typeof hz === 'object' && ('providers_configured' in hz || 'degraded' in hz)) {
        health.value = hz;
        return;
      }
    }
  } catch {
    // Fallback below.
  }
  try {
    const ov = await apiFetch<{ health?: HealthSummary }>('/api/admin/providers/overview');
    if (ov.health) {
      health.value = ov.health;
    }
  } catch {
    // Ignore when providers endpoint is unavailable.
  }
}

async function refreshBrandFromOverview(): Promise<void> {
  try {
    const ov = await apiFetch<{
      persona?: { display_name?: string };
      channel_route?: { instance?: string };
      live_connection?: { instance?: string };
    }>('/api/admin/overview');
    const pname = ov.persona?.display_name ?? 'Silian';
    const inst = ov.channel_route?.instance ?? ov.live_connection?.instance ?? 'local';
    brandName.value = `${pname} · Console`;
    brandSub.value = `instance: ${inst}`;
    document.title = `${pname} · Admin Console`;
  } catch {
    // Ignore when overview isn't needed yet.
  }
}

function handleBrandUpdate(payload: { name: string; instance: string }): void {
  brandName.value = `${payload.name} · Console`;
  brandSub.value = `instance: ${payload.instance}`;
  document.title = `${payload.name} · Admin Console`;
}

function handleHealthUpdate(h: HealthSummary): void {
  health.value = h;
}

async function navigateTo(tab: TabId): Promise<void> {
  if (tab === activeTab.value) return;
  if (hasUnsavedChanges.value) {
    const ok = await confirmAction({
      title: '放弃未保存更改？',
      message: '当前页面存在尚未保存的配置修改，切换页面将丢失这些草稿。确认离开吗？',
      confirmLabel: '放弃并离开',
      cancelLabel: '留在当前页',
      danger: true,
    });
    if (!ok) {
      const targetHash = tabHash(activeTab.value);
      if (window.location.hash !== targetHash) {
        window.history.replaceState(null, '', targetHash);
      }
      return;
    }
    clearAllDirtyFlags();
  }
  activeTab.value = tab;
  const targetHash = tabHash(tab);
  if (window.location.hash !== targetHash) {
    window.location.hash = targetHash;
  }
}

function onHashChange(): void {
  const next = parseHashTab(window.location.hash);
  if (next !== activeTab.value) {
    void navigateTo(next);
  }
}

async function enterApp(): Promise<void> {
  authState.value = 'ready';
  const current = parseHashTab(window.location.hash);
  activeTab.value = current;
  if (!window.location.hash) {
    window.history.replaceState(null, '', tabHash(current));
  }
  await refreshHealth();
  if (current !== 'overview') {
    void refreshBrandFromOverview();
  }
}

async function handleLogout(): Promise<void> {
  loggingOut.value = true;
  try {
    await fetch('/api/admin/auth/logout', {
      method: 'POST',
      credentials: 'same-origin',
    });
  } finally {
    loggingOut.value = false;
    clearAllDirtyFlags();
    authState.value = 'login';
    toastInfo('已退出登录');
  }
}

onMounted(async () => {
  applyTheme(themeMode.value);
  setUnauthorizedHandler(() => {
    clearAllDirtyFlags();
    authState.value = 'login';
  });
  window.addEventListener('hashchange', onHashChange);

  try {
    const res = await fetch('/api/admin/auth/status', { credentials: 'same-origin' });
    const data = (await res.json()) as { authenticated?: boolean };
    if (data.authenticated) {
      await enterApp();
    } else {
      authState.value = 'login';
    }
  } catch {
    authState.value = 'login';
  }
});

onUnmounted(() => {
  window.removeEventListener('hashchange', onHashChange);
});
</script>

<template>
  <div v-if="authState === 'checking'" class="min-h-screen flex items-center justify-center text-sm" style="color: var(--text-muted);">
    正在检查登录状态...
  </div>

  <LoginView v-else-if="authState === 'login'" @authenticated="enterApp" />

  <AppShell
    v-else
    :active-tab="activeTab"
    :brand-name="brandName"
    :brand-sub="brandSub"
    :health="health"
    :logging-out="loggingOut"
    @navigate="navigateTo"
    @logout="handleLogout"
  >
    <component
      :is="activeComponent"
      @brand-updated="handleBrandUpdate"
      @health-updated="handleHealthUpdate"
      @navigate="navigateTo"
    />
  </AppShell>

  <ToastHost />
  <ConfirmHost />
</template>
