<script setup lang="ts">
import { RefreshCw, Search, Sparkles } from 'lucide-vue-next';
import { computed, onMounted, reactive, ref, watch } from 'vue';
import AppButton from '@/components/ui/AppButton.vue';
import AppCard from '@/components/ui/AppCard.vue';
import AppField from '@/components/ui/AppField.vue';
import EmptyState from '@/components/ui/EmptyState.vue';
import KpiGrid, { type KpiItem } from '@/components/ui/KpiGrid.vue';
import StatusBadge from '@/components/ui/StatusBadge.vue';
import { apiFetch, errorMessage, formatTs } from '@/lib/api';
import { useDirtyScope } from '@/lib/dirty';
import { toastError, toastSuccess } from '@/lib/toast';

interface ChannelDescriptor {
  id: string;
  kind: string;
  display_name: string;
}

interface ChannelAdminGroup {
  group_id: string;
  conversation: string;
  bot_role?: string;
  moderation_enabled?: boolean;
  member_count?: number;
}

interface ChannelAdminAudit {
  created_at: number;
  group_id: string;
  action_kind: string;
  via: string;
  requester_id?: string;
  target_id?: string;
  duration_sec?: number;
  status: string;
  reason?: string;
}

interface SocialFeedAudit {
  created_at: number;
  trigger_kind: string;
  status: string;
  tid?: string;
  content_preview?: string;
  review_reason?: string;
}

const loading = ref(false);
const savingAdmin = ref(false);
const savingFeed = ref(false);
const previewingFeed = ref(false);

const adminRawCfg = ref<Record<string, unknown>>({});
const feedRawCfg = ref<Record<string, unknown>>({});
const adminMeta = ref('updated_by: -');
const feedMeta = ref('updated_by: -');
const activeChannel = ref<ChannelDescriptor | null>(null);
const groups = ref<ChannelAdminGroup[]>([]);
const adminAudits = ref<ChannelAdminAudit[]>([]);
const feedAudits = ref<SocialFeedAudit[]>([]);
const feedStats = reactive({ today_published: 0, last_published_at: 0 as number | null });

const adminForm = reactive({
  permission_awareness_enabled: true,
  proactive_moderation_enabled: true,
  mute_window_ms: 600000,
  max_mutes_per_window: 6,
  default_mute_seconds: 60,
  max_mute_seconds: 86400,
});

const feedForm = reactive({
  enabled: false,
  dry_run: true,
  inject_recent_posts: true,
  auto_publish_enabled: false,
  require_review: true,
  llm_manage_enabled: true,
  inject_recent_posts_limit: 3,
  publishHoursText: '12, 21',
  daily_publish_limit: 1,
  min_publish_interval_ms: 21600000,
  action_timeout_ms: 15000,
});

const adminAuditFilter = reactive({ group_id: '', action_kind: '' });
const feedAuditStatus = ref('');
const previewTopic = ref('');
const previewOutput = ref('');

const adminSnap = ref('');
const feedSnap = ref('');
const adminDirty = ref(false);
const feedDirty = ref(false);
const adminDirtyScope = useDirtyScope('channel-admin-cfg');
const feedDirtyScope = useDirtyScope('social-feed-cfg');

watch(
  adminForm,
  () => {
    if (!adminSnap.value) return;
    const d = JSON.stringify(adminForm) !== adminSnap.value;
    adminDirty.value = d;
    adminDirtyScope.setDirty(d);
  },
  { deep: true },
);

watch(
  feedForm,
  () => {
    if (!feedSnap.value) return;
    const d = JSON.stringify(feedForm) !== feedSnap.value;
    feedDirty.value = d;
    feedDirtyScope.setDirty(d);
  },
  { deep: true },
);

const feedKpis = computed<KpiItem[]>(() => {
  const mode = feedForm.enabled ? (feedForm.dry_run ? '已开启 (dry_run)' : '已开启 (真实发布)') : '已关闭';
  const hours = parsePublishHours(feedForm.publishHoursText);
  return [
    { label: '今日已发布', value: `${feedStats.today_published} / ${feedForm.daily_publish_limit}` },
    { label: '最近发布时间', value: feedStats.last_published_at ? formatTs(feedStats.last_published_at) : '暂无' },
    { label: '运行模式', value: mode, tone: feedForm.enabled ? (feedForm.dry_run ? 'info' : 'ok') : 'neutral' },
    { label: '定时发布小时', value: hours.length ? `${hours.join(', ')} 点` : '未配置' },
  ];
});

function parsePublishHours(raw: string): number[] {
  return raw
    .split(/[,，\s]+/)
    .map((s) => s.trim())
    .filter(Boolean)
    .map((s) => Number(s))
    .filter((n) => Number.isInteger(n) && n >= 0 && n <= 23);
}

async function loadAdminAudits(): Promise<void> {
  const qs = new URLSearchParams({ limit: '50' });
  if (adminAuditFilter.group_id.trim()) qs.set('group_id', adminAuditFilter.group_id.trim());
  if (adminAuditFilter.action_kind.trim()) qs.set('action_kind', adminAuditFilter.action_kind.trim());
  const res = await apiFetch<{ audits?: ChannelAdminAudit[] }>(
    `/api/admin/channel-admin/audits?${qs.toString()}`,
  );
  adminAudits.value = res.audits ?? [];
}

async function loadFeedAudits(): Promise<void> {
  const qs = new URLSearchParams({ limit: '50' });
  if (feedAuditStatus.value) qs.set('status', feedAuditStatus.value);
  const res = await apiFetch<{ audits?: SocialFeedAudit[] }>(
    `/api/admin/social-feed/audits?${qs.toString()}`,
  );
  feedAudits.value = res.audits ?? [];
}

async function loadAll(): Promise<void> {
  loading.value = true;
  try {
    const [ca, sf] = await Promise.all([
      apiFetch<{
        config?: Record<string, unknown>;
        updated_by?: string;
        updated_at?: number;
        groups?: ChannelAdminGroup[];
        channel?: ChannelDescriptor | null;
      }>('/api/admin/channel-admin'),
      apiFetch<{
        config?: Record<string, unknown>;
        updated_by?: string;
        updated_at?: number;
        today_published?: number;
        last_published_at?: number | null;
      }>('/api/admin/social-feed'),
    ]);

    const caCfg = ca.config ?? {};
    adminRawCfg.value = JSON.parse(JSON.stringify(caCfg)) as Record<string, unknown>;
    adminForm.permission_awareness_enabled = Boolean(caCfg.permission_awareness_enabled);
    adminForm.proactive_moderation_enabled = Boolean(caCfg.proactive_moderation_enabled);
    adminForm.mute_window_ms = Number(caCfg.mute_window_ms ?? 600000);
    adminForm.max_mutes_per_window = Number(caCfg.max_mutes_per_window ?? 6);
    adminForm.default_mute_seconds = Number(caCfg.default_mute_seconds ?? 60);
    adminForm.max_mute_seconds = Number(caCfg.max_mute_seconds ?? 86400);
    adminMeta.value = `updated_by: ${ca.updated_by ?? '-'} · ${ca.updated_at ? formatTs(ca.updated_at) : '-'}`;
    activeChannel.value = ca.channel ?? null;
    groups.value = ca.groups ?? [];
    adminSnap.value = JSON.stringify(adminForm);
    adminDirty.value = false;
    adminDirtyScope.setDirty(false);

    const sfCfg = sf.config ?? {};
    feedRawCfg.value = JSON.parse(JSON.stringify(sfCfg)) as Record<string, unknown>;
    feedForm.enabled = Boolean(sfCfg.enabled);
    feedForm.dry_run = Boolean(sfCfg.dry_run);
    feedForm.inject_recent_posts = Boolean(sfCfg.inject_recent_posts);
    feedForm.auto_publish_enabled = Boolean(sfCfg.auto_publish_enabled);
    feedForm.require_review = Boolean(sfCfg.require_review);
    feedForm.llm_manage_enabled = Boolean(sfCfg.llm_manage_enabled);
    feedForm.inject_recent_posts_limit = Number(sfCfg.inject_recent_posts_limit ?? 3);
    feedForm.publishHoursText = Array.isArray(sfCfg.publish_hours)
      ? sfCfg.publish_hours.map((x) => String(x)).join(', ')
      : '';
    feedForm.daily_publish_limit = Number(sfCfg.daily_publish_limit ?? 1);
    feedForm.min_publish_interval_ms = Number(sfCfg.min_publish_interval_ms ?? 21600000);
    feedForm.action_timeout_ms = Number(sfCfg.action_timeout_ms ?? 15000);
    feedStats.today_published = sf.today_published ?? 0;
    feedStats.last_published_at = sf.last_published_at ?? null;
    feedMeta.value = `updated_by: ${sf.updated_by ?? '-'} · ${sf.updated_at ? formatTs(sf.updated_at) : '-'}`;
    feedSnap.value = JSON.stringify(feedForm);
    feedDirty.value = false;
    feedDirtyScope.setDirty(false);

    await Promise.all([loadAdminAudits(), loadFeedAudits()]);
  } catch (err) {
    if (errorMessage(err) !== 'unauthorized') {
      toastError(`加载通道群管与动态配置失败：${errorMessage(err)}`);
    }
  } finally {
    loading.value = false;
  }
}

async function saveChannelAdmin(): Promise<void> {
  savingAdmin.value = true;
  try {
    await apiFetch('/api/admin/channel-admin/config', {
      method: 'PUT',
      body: JSON.stringify({
        ...adminRawCfg.value,
        permission_awareness_enabled: adminForm.permission_awareness_enabled,
        proactive_moderation_enabled: adminForm.proactive_moderation_enabled,
        mute_window_ms: Number(adminForm.mute_window_ms),
        max_mutes_per_window: Number(adminForm.max_mutes_per_window),
        default_mute_seconds: Number(adminForm.default_mute_seconds),
        max_mute_seconds: Number(adminForm.max_mute_seconds),
      }),
    });
    toastSuccess('通道群管配置已保存并热生效');
    await loadAll();
  } catch (err) {
    toastError(`保存通道群管配置失败：${errorMessage(err)}`);
  } finally {
    savingAdmin.value = false;
  }
}

async function saveSocialFeed(): Promise<void> {
  savingFeed.value = true;
  try {
    await apiFetch('/api/admin/social-feed/config', {
      method: 'PUT',
      body: JSON.stringify({
        ...feedRawCfg.value,
        enabled: feedForm.enabled,
        dry_run: feedForm.dry_run,
        inject_recent_posts: feedForm.inject_recent_posts,
        inject_recent_posts_limit: Number(feedForm.inject_recent_posts_limit),
        auto_publish_enabled: feedForm.auto_publish_enabled,
        publish_hours: parsePublishHours(feedForm.publishHoursText),
        daily_publish_limit: Number(feedForm.daily_publish_limit),
        min_publish_interval_ms: Number(feedForm.min_publish_interval_ms),
        require_review: feedForm.require_review,
        llm_manage_enabled: feedForm.llm_manage_enabled,
        action_timeout_ms: Number(feedForm.action_timeout_ms),
      }),
    });
    toastSuccess('社交动态配置已保存并热生效');
    await loadAll();
  } catch (err) {
    toastError(`保存社交动态配置失败：${errorMessage(err)}`);
  } finally {
    savingFeed.value = false;
  }
}

async function previewSocialFeed(): Promise<void> {
  previewingFeed.value = true;
  previewOutput.value = '正在执行 Dry-Run 拟稿与复核预演...';
  try {
    const res = await apiFetch('/api/admin/social-feed/preview', {
      method: 'POST',
      body: JSON.stringify({ topic: previewTopic.value.trim() || null }),
    });
    previewOutput.value = JSON.stringify(res, null, 2);
    toastSuccess('社交动态预演完成（仅 Dry-Run，未真实外发）');
    await loadFeedAudits();
  } catch (err) {
    previewOutput.value = `预演失败：${errorMessage(err)}`;
    toastError(`预演失败：${errorMessage(err)}`);
  } finally {
    previewingFeed.value = false;
  }
}

onMounted(() => {
  void loadAll();
});
</script>

<template>
  <div>
    <div class="flex flex-wrap items-center justify-between gap-2 mb-4">
      <div class="flex items-center gap-2">
        <StatusBadge v-if="activeChannel" tone="info">
          {{ activeChannel.display_name }} · {{ activeChannel.id }}
        </StatusBadge>
      </div>
      <AppButton variant="secondary" size="sm" :loading="loading" @click="loadAll">
        <RefreshCw class="h-3.5 w-3.5" />
        刷新
      </AppButton>
    </div>

    <!-- 1. Channel Group Admin -->
    <AppCard
      title="1. 通道群管权限感知与主动禁言治理（[channel_admin]）"
      subtitle="配置滑动窗口限流与群内权限快照审计（适用于 OneBot v11 等支持群管的通道适配器）"
      :dirty="adminDirty"
    >
      <template #actions>
        <StatusBadge>{{ adminMeta }}</StatusBadge>
      </template>

      <div class="flex flex-wrap gap-2 mb-3">
        <label class="admin-checkbox"><input v-model="adminForm.permission_awareness_enabled" type="checkbox" /> 启用群内权限感知</label>
        <label class="admin-checkbox"><input v-model="adminForm.proactive_moderation_enabled" type="checkbox" /> 允许 AI 主动禁言治理</label>
      </div>

      <div class="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-3 mb-3">
        <AppField label="滑动窗口（毫秒）" hint="60000..3600000">
          <input v-model.number="adminForm.mute_window_ms" type="number" min="60000" max="3600000" class="admin-input" />
        </AppField>
        <AppField label="窗口内最大禁言次数" hint="1..20">
          <input v-model.number="adminForm.max_mutes_per_window" type="number" min="1" max="20" class="admin-input" />
        </AppField>
        <AppField label="默认禁言秒数" hint="1..86400">
          <input v-model.number="adminForm.default_mute_seconds" type="number" min="1" max="86400" class="admin-input" />
        </AppField>
        <AppField label="最大禁言秒数" hint="60..2592000">
          <input v-model.number="adminForm.max_mute_seconds" type="number" min="60" max="2592000" class="admin-input" />
        </AppField>
      </div>

      <div class="mb-4">
        <AppButton :loading="savingAdmin" @click="saveChannelAdmin">保存群管配置</AppButton>
      </div>

      <h4 class="text-xs font-semibold mb-2" style="color: var(--accent-text);">已同步群权限与功能门控快照</h4>
      <div v-if="groups.length" class="admin-table-wrap mb-4">
        <table class="admin-table">
          <thead>
            <tr>
              <th>群组 ID</th>
              <th>会话标识</th>
              <th>Bot 群内角色</th>
              <th>群管功能门控</th>
              <th>缓存成员数</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="g in groups" :key="g.group_id">
              <td><code class="inline-code">{{ g.group_id }}</code></td>
              <td><code class="inline-code">{{ g.conversation }}</code></td>
              <td><StatusBadge tone="info">{{ g.bot_role || 'unknown' }}</StatusBadge></td>
              <td><StatusBadge :tone="g.moderation_enabled ? 'ok' : 'neutral'">{{ g.moderation_enabled ? '已开启' : '关闭' }}</StatusBadge></td>
              <td>{{ g.member_count ?? 0 }}</td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="尚无已同步的群权限快照（群成员同步后自动展示）。" class="mb-4" />

      <h4 class="text-xs font-semibold mb-2" style="color: var(--accent-text);">群管操作审计</h4>
      <div class="grid grid-cols-1 sm:grid-cols-3 gap-2.5 mb-3">
        <input v-model="adminAuditFilter.group_id" class="admin-input" placeholder="按群组 ID 筛选（可选）" @keydown.enter="loadAdminAudits" />
        <input v-model="adminAuditFilter.action_kind" class="admin-input" placeholder="动作类型（mute / unmute / kick）" @keydown.enter="loadAdminAudits" />
        <AppButton variant="secondary" @click="loadAdminAudits">
          <Search class="h-3.5 w-3.5" />
          查询群管审计
        </AppButton>
      </div>
      <div v-if="adminAudits.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>时间</th>
              <th>群组 ID</th>
              <th>动作</th>
              <th>触发入口</th>
              <th>发起人 → 目标</th>
              <th>时长(秒)</th>
              <th>状态</th>
              <th>原因</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="(a, idx) in adminAudits" :key="idx">
              <td class="whitespace-nowrap">{{ formatTs(a.created_at) }}</td>
              <td><code class="inline-code">{{ a.group_id }}</code></td>
              <td><StatusBadge>{{ a.action_kind }}</StatusBadge></td>
              <td>{{ a.via }}</td>
              <td><code class="inline-code">{{ a.requester_id || '-' }}</code> → <code class="inline-code">{{ a.target_id || '-' }}</code></td>
              <td>{{ a.duration_sec ?? '-' }}</td>
              <td><StatusBadge :tone="a.status === 'ok' ? 'ok' : 'err'">{{ a.status }}</StatusBadge></td>
              <td>{{ a.reason || '-' }}</td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无群管执行审计记录。" />
    </AppCard>

    <!-- 2. Social Feed -->
    <AppCard
      title="2. 社交动态拟稿、审核与定时发布（[social_feed]）"
      subtitle="支持 Dry-Run 主题预演、自动定时发布限额与审计追踪"
      :dirty="feedDirty"
    >
      <template #actions>
        <StatusBadge>{{ feedMeta }}</StatusBadge>
      </template>

      <KpiGrid :items="feedKpis" />

      <div class="flex flex-wrap gap-2 mb-3">
        <label class="admin-checkbox"><input v-model="feedForm.enabled" type="checkbox" /> 启用动态模块</label>
        <label class="admin-checkbox"><input v-model="feedForm.dry_run" type="checkbox" /> 仅 Dry-Run 演练</label>
        <label class="admin-checkbox"><input v-model="feedForm.inject_recent_posts" type="checkbox" /> 注入近期动态上下文</label>
        <label class="admin-checkbox"><input v-model="feedForm.auto_publish_enabled" type="checkbox" /> 允许自动定时发布</label>
        <label class="admin-checkbox"><input v-model="feedForm.require_review" type="checkbox" /> 发布前强制复核</label>
        <label class="admin-checkbox"><input v-model="feedForm.llm_manage_enabled" type="checkbox" /> 允许模型工具管理动态</label>
      </div>

      <div class="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-5 gap-3 mb-3">
        <AppField label="注入近期动态条数" hint="1..5">
          <input v-model.number="feedForm.inject_recent_posts_limit" type="number" min="1" max="5" class="admin-input" />
        </AppField>
        <AppField label="定时发布本地小时" hint="0..23，逗号分隔">
          <input v-model="feedForm.publishHoursText" class="admin-input" placeholder="如 12, 21" />
        </AppField>
        <AppField label="每日发布上限" hint="1..5">
          <input v-model.number="feedForm.daily_publish_limit" type="number" min="1" max="5" class="admin-input" />
        </AppField>
        <AppField label="最小发布间隔（毫秒）" hint="1800000..86400000">
          <input v-model.number="feedForm.min_publish_interval_ms" type="number" min="1800000" max="86400000" class="admin-input" />
        </AppField>
        <AppField label="动作超时（毫秒）" hint="3000..60000">
          <input v-model.number="feedForm.action_timeout_ms" type="number" min="3000" max="60000" class="admin-input" />
        </AppField>
      </div>

      <div class="mb-4">
        <AppButton :loading="savingFeed" @click="saveSocialFeed">保存动态配置</AppButton>
      </div>

      <div
        class="rounded-lg border p-3.5 mb-4"
        style="background: var(--surface-elevated); border-color: var(--border);"
      >
        <h4 class="text-xs font-semibold mt-0 mb-2">Dry-Run 主题预演（只拟稿与复核，不真实外发）</h4>
        <div class="flex flex-wrap gap-2 mb-2.5">
          <input
            v-model="previewTopic"
            class="admin-input flex-1 min-w-[220px]"
            placeholder="输入可选动态主题（留空则按当前生活状态自动构思）"
            @keydown.enter="previewSocialFeed"
          />
          <AppButton variant="secondary" :loading="previewingFeed" @click="previewSocialFeed">
            <Sparkles class="h-3.5 w-3.5" />
            执行预演
          </AppButton>
        </div>
        <pre v-if="previewOutput" class="admin-pre max-h-[220px]">{{ previewOutput }}</pre>
      </div>

      <h4 class="text-xs font-semibold mb-2" style="color: var(--accent-text);">社交动态发布审计</h4>
      <div class="flex flex-wrap gap-2 mb-3">
        <select v-model="feedAuditStatus" class="admin-select !w-auto">
          <option value="">全部状态</option>
          <option value="published">published</option>
          <option value="dry_run">dry_run</option>
          <option value="rejected">rejected</option>
          <option value="failed">failed</option>
        </select>
        <AppButton variant="secondary" size="sm" @click="loadFeedAudits">查询动态审计</AppButton>
      </div>
      <div v-if="feedAudits.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>时间</th>
              <th>触发方式</th>
              <th>状态</th>
              <th>TID</th>
              <th>内容摘要</th>
              <th>复核说明</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="(a, idx) in feedAudits" :key="idx">
              <td class="whitespace-nowrap">{{ formatTs(a.created_at) }}</td>
              <td><StatusBadge>{{ a.trigger_kind }}</StatusBadge></td>
              <td>
                <StatusBadge :tone="a.status === 'published' ? 'ok' : a.status === 'rejected' || a.status === 'failed' ? 'err' : 'info'">
                  {{ a.status }}
                </StatusBadge>
              </td>
              <td><code class="inline-code">{{ a.tid || '-' }}</code></td>
              <td>{{ a.content_preview || '-' }}</td>
              <td>{{ a.review_reason || '-' }}</td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无社交动态拟稿或发布审计记录。" />
    </AppCard>
  </div>
</template>
