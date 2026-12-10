<script setup lang="ts">
import {
  Activity,
  AlertTriangle,
  BellRing,
  BookOpen,
  Brain,
  ChevronLeft,
  ChevronRight,
  Cpu,
  Globe,
  Image as ImageIcon,
  LogOut,
  Menu,
  MessageSquareMore,
  Moon,
  Puzzle,
  Shield,
  SlidersHorizontal,
  Sparkles,
  Sun,
  Users,
  Wrench,
  X,
} from 'lucide-vue-next';
import { type Component, computed, ref } from 'vue';
import AppButton from '@/components/ui/AppButton.vue';
import { NAV_GROUPS, NAV_ITEMS, type TabId } from '@/lib/routes';
import { themeMode, toggleTheme } from '@/lib/theme';

export interface HealthSummary {
  providers_configured?: boolean;
  ready_for_chat?: boolean;
  degraded?: boolean;
  master_key_status?: string;
  degraded_reasons?: string[];
  schema_version?: number;
}

const props = defineProps<{
  activeTab: TabId;
  brandName: string;
  brandSub: string;
  health: HealthSummary | null;
  loggingOut: boolean;
}>();

const emit = defineEmits<{
  navigate: [tab: TabId];
  logout: [];
}>();

const COLLAPSE_KEY = 'silian_admin_sidebar_collapsed';
const collapsed = ref<boolean>(loadCollapsed());
const mobileOpen = ref(false);

function loadCollapsed(): boolean {
  try {
    return window.localStorage.getItem(COLLAPSE_KEY) === '1';
  } catch {
    return false;
  }
}

function toggleCollapsed(): void {
  collapsed.value = !collapsed.value;
  try {
    window.localStorage.setItem(COLLAPSE_KEY, collapsed.value ? '1' : '0');
  } catch {
    // Ignore storage restriction.
  }
}

const TAB_ICONS: Record<TabId, Component> = {
  overview: Activity,
  providers: Cpu,
  access: Shield,
  persona: Sparkles,
  memory: Brain,
  knowledge: BookOpen,
  social: Users,
  worldlife: Globe,
  proactive: BellRing,
  tools: Wrench,
  vision: ImageIcon,
  channels: MessageSquareMore,
  plugins: Puzzle,
  settings: SlidersHorizontal,
};

const currentNav = computed(() =>
  NAV_ITEMS.find((item) => item.id === props.activeTab) ?? NAV_ITEMS[0],
);

const groupedNav = computed(() =>
  NAV_GROUPS.map((group) => ({
    ...group,
    items: NAV_ITEMS.filter((item) => item.group === group.id),
  })),
);

const bannerInfo = computed(() => {
  const h = props.health;
  if (!h) return null;
  const needsSetup = h.providers_configured === false;
  const isDegraded = Boolean(h.degraded) || h.ready_for_chat === false;
  if (!needsSetup && !isDegraded) return null;
  const reasons = Array.isArray(h.degraded_reasons) ? h.degraded_reasons : [];
  if (needsSetup) {
    return {
      isError: false,
      title: '模型池尚未初始化（待初始化就绪态）',
      desc: '请前往「模型与网络」创建 Provider Source、Model Instance 并绑定 5 个核心角色路由；保存后无需重启立即生效。',
    };
  }
  return {
    isError: Boolean(h.degraded),
    title: `模型池处于降级状态（master_key: ${h.master_key_status ?? 'unknown'}）`,
    desc: reasons.length
      ? `降级原因：${reasons.join('；')}。请前往「模型与网络」修复受影响的 Source 密钥或路由绑定。`
      : '部分核心角色未就绪，请前往「模型与网络」检查配置。',
  };
});

function selectTab(tab: TabId): void {
  mobileOpen.value = false;
  emit('navigate', tab);
}
</script>

<template>
  <div class="min-h-screen flex" style="background: var(--bg);">
    <!-- Mobile backdrop -->
    <div
      v-if="mobileOpen"
      class="fixed inset-0 z-40 lg:hidden"
      style="background: rgba(2, 6, 23, 0.6);"
      @click="mobileOpen = false"
    />

    <!-- Sidebar -->
    <aside
      :class="[
        'fixed lg:sticky top-0 left-0 z-50 h-screen flex flex-col border-r transition-all duration-200 shrink-0',
        collapsed ? 'lg:w-[70px]' : 'lg:w-[244px]',
        mobileOpen ? 'translate-x-0 w-[260px]' : '-translate-x-full lg:translate-x-0',
      ]"
      style="background: var(--surface); border-color: var(--border);"
    >
      <!-- Brand -->
      <div
        class="h-14 px-3.5 flex items-center justify-between gap-2 border-b shrink-0"
        style="border-color: var(--border);"
      >
        <div class="min-w-0 flex items-center gap-2.5">
          <div
            class="h-8 w-8 rounded-lg flex items-center justify-center shrink-0 font-bold text-sm"
            style="background: var(--accent-soft); color: var(--accent-text); border: 1px solid var(--accent);"
          >
            S
          </div>
          <div v-if="!collapsed || mobileOpen" class="min-w-0">
            <div class="text-sm font-semibold truncate">{{ brandName }}</div>
            <div class="text-[11px] truncate" style="color: var(--text-muted);">{{ brandSub }}</div>
          </div>
        </div>
        <button
          type="button"
          class="hidden lg:inline-flex p-1.5 rounded-lg border cursor-pointer"
          style="background: var(--surface-elevated); border-color: var(--border); color: var(--text-secondary);"
          :title="collapsed ? '展开侧边栏' : '折叠侧边栏'"
          @click="toggleCollapsed"
        >
          <ChevronRight v-if="collapsed" class="h-3.5 w-3.5" />
          <ChevronLeft v-else class="h-3.5 w-3.5" />
        </button>
        <button
          type="button"
          class="lg:hidden p-1.5 rounded-lg border cursor-pointer"
          style="background: var(--surface-elevated); border-color: var(--border); color: var(--text-secondary);"
          aria-label="关闭导航"
          @click="mobileOpen = false"
        >
          <X class="h-4 w-4" />
        </button>
      </div>

      <!-- Grouped Navigation -->
      <nav class="flex-1 overflow-y-auto px-2.5 py-3 flex flex-col gap-3.5" aria-label="主导航">
        <div v-for="group in groupedNav" :key="group.id" class="flex flex-col gap-1">
          <div
            v-if="!collapsed || mobileOpen"
            class="px-2.5 text-[11px] font-semibold uppercase tracking-wider mb-0.5"
            style="color: var(--text-muted);"
          >
            {{ group.label }}
          </div>
          <button
            v-for="item in group.items"
            :key="item.id"
            type="button"
            :data-tab="item.id"
            :title="collapsed && !mobileOpen ? item.label : undefined"
            class="nav-btn w-full flex items-center gap-2.5 rounded-lg border px-2.5 py-2 text-left text-[13px] font-medium transition-colors cursor-pointer"
            :style="
              activeTab === item.id
                ? {
                    background: 'var(--accent-soft)',
                    borderColor: 'var(--accent)',
                    color: 'var(--accent-text)',
                  }
                : {
                    background: 'transparent',
                    borderColor: 'transparent',
                    color: 'var(--text-secondary)',
                  }
            "
            @click="selectTab(item.id)"
          >
            <component :is="TAB_ICONS[item.id]" class="h-4 w-4 shrink-0" />
            <span v-if="!collapsed || mobileOpen" class="truncate">{{ item.label }}</span>
          </button>
        </div>
      </nav>

      <!-- Sidebar Footer -->
      <div
        class="p-2.5 border-t flex flex-col gap-1.5 shrink-0"
        style="border-color: var(--border);"
      >
        <button
          type="button"
          class="w-full flex items-center gap-2.5 rounded-lg border px-2.5 py-2 text-xs font-medium cursor-pointer"
          style="background: var(--surface-elevated); border-color: var(--border); color: var(--text-secondary);"
          :title="themeMode === 'dark' ? '切换浅色模式' : '切换深色模式'"
          @click="toggleTheme"
        >
          <Sun v-if="themeMode === 'dark'" class="h-4 w-4 shrink-0" />
          <Moon v-else class="h-4 w-4 shrink-0" />
          <span v-if="!collapsed || mobileOpen">{{ themeMode === 'dark' ? '切换浅色模式' : '切换深色模式' }}</span>
        </button>
        <button
          type="button"
          :disabled="loggingOut"
          class="w-full flex items-center gap-2.5 rounded-lg border px-2.5 py-2 text-xs font-medium cursor-pointer"
          style="background: var(--surface-elevated); border-color: var(--border); color: var(--danger-text);"
          title="退出登录"
          @click="emit('logout')"
        >
          <LogOut class="h-4 w-4 shrink-0" />
          <span v-if="!collapsed || mobileOpen">{{ loggingOut ? '退出中...' : '退出登录' }}</span>
        </button>
      </div>
    </aside>

    <!-- Main area -->
    <div class="flex-1 min-w-0 flex flex-col">
      <!-- Topbar -->
      <header
        class="sticky top-0 z-30 h-14 px-4 sm:px-6 border-b flex items-center justify-between gap-3"
        style="background: var(--surface); border-color: var(--border);"
      >
        <div class="flex items-center gap-3 min-w-0">
          <button
            type="button"
            class="lg:hidden p-1.5 rounded-lg border cursor-pointer"
            style="background: var(--surface-elevated); border-color: var(--border); color: var(--text);"
            aria-label="打开导航菜单"
            @click="mobileOpen = true"
          >
            <Menu class="h-4 w-4" />
          </button>
          <div class="min-w-0">
            <h2 class="text-[15px] sm:text-base font-semibold m-0 truncate">
              {{ currentNav?.label ?? '总览与日志' }}
            </h2>
            <p class="text-[11px] m-0 truncate hidden sm:block" style="color: var(--text-muted);">
              {{ currentNav?.description ?? '' }}
            </p>
          </div>
        </div>
        <div class="flex items-center gap-2 shrink-0">
          <span
            v-if="health?.schema_version"
            class="hidden md:inline-flex items-center rounded-full border px-2 py-0.5 text-[11px]"
            style="background: var(--surface-elevated); border-color: var(--border); color: var(--text-muted);"
          >
            Schema v{{ health.schema_version }}
          </span>
        </div>
      </header>

      <!-- Main content -->
      <main class="flex-1 p-4 sm:p-6 max-w-[1440px] w-full mx-auto">
        <!-- Setup / degraded banner -->
        <div
          v-if="bannerInfo"
          role="alert"
          class="mb-4 rounded-xl border px-4 py-3 flex flex-wrap items-center justify-between gap-3"
          :style="
            bannerInfo.isError
              ? {
                  background: 'var(--danger-soft)',
                  borderColor: 'var(--danger)',
                }
              : {
                  background: 'var(--warn-soft)',
                  borderColor: 'var(--warn)',
                }
          "
        >
          <div class="flex items-start gap-2.5 min-w-0 flex-1">
            <AlertTriangle
              class="h-4 w-4 shrink-0 mt-0.5"
              :style="{ color: bannerInfo.isError ? 'var(--danger-text)' : 'var(--warn-text)' }"
            />
            <div class="min-w-0">
              <div class="text-sm font-semibold">{{ bannerInfo.title }}</div>
              <div class="text-xs mt-0.5" style="color: var(--text-secondary);">
                {{ bannerInfo.desc }}
              </div>
            </div>
          </div>
          <AppButton size="sm" @click="selectTab('providers')">前往配置模型与网络</AppButton>
        </div>

        <slot />
      </main>
    </div>
  </div>
</template>
