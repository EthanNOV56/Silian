<script setup lang="ts">
import { ChevronDown, ChevronRight, Copy, Pause, Play, RefreshCw } from 'lucide-vue-next';
import { computed, onMounted, onUnmounted, ref, watch } from 'vue';
import AppButton from '@/components/ui/AppButton.vue';
import AppCard from '@/components/ui/AppCard.vue';
import EmptyState from '@/components/ui/EmptyState.vue';
import KpiGrid, { type KpiItem } from '@/components/ui/KpiGrid.vue';
import StatusBadge from '@/components/ui/StatusBadge.vue';
import { apiFetch, errorMessage, formatTs } from '@/lib/api';
import type { TabId } from '@/lib/routes';
import { toastError, toastSuccess } from '@/lib/toast';

const emit = defineEmits<{
  'brand-updated': [payload: { name: string; instance: string }];
  navigate: [tab: TabId];
}>();

interface OverviewCounts {
  active_memories?: number;
  memory_vectors?: number;
  pending_access_requests?: number;
  actor_safety_entries?: number;
  total_turns?: number;
  pending_deliveries?: number;
  social_states?: number;
}

interface OverviewPayload {
  persona?: { display_name?: string };
  channel_route?: { instance?: string; state?: string };
  live_connection?: { connected?: boolean; peer_online?: boolean; generation?: number; instance?: string };
  counts?: OverviewCounts;
  providers?: Record<string, unknown>;
}

interface LogEntry {
  timestamp?: string;
  ts?: number | string;
  level?: string;
  target?: string;
  module?: string;
  message?: string;
  fields?: Record<string, unknown>;
  [k: string]: unknown;
}

interface AuditEntry {
  started_at?: number;
  role?: string;
  model?: string;
  outcome_kind?: string;
  review_reason?: string;
  latency_ms?: number;
  turn?: string;
}

interface DeliveryEntry {
  action?: string;
  state?: string;
  peer_kind?: string;
  peer_id?: string;
  receipt?: string;
  error_detail?: string;
  parts_summary?: { confirmed: number; total: number; pending: number; suppressed: number };
}

interface AnomalyEntry {
  at_ms?: number;
  kind?: string;
  detail?: string;
}

const loading = ref(false);
const logsLoading = ref(false);
const overview = ref<OverviewPayload>({});
const logs = ref<LogEntry[]>([]);
const audits = ref<AuditEntry[]>([]);
const deliveries = ref<DeliveryEntry[]>([]);
const anomalies = ref<AnomalyEntry[]>([]);

const logLevel = ref('');
const logModule = ref('');
const logQuery = ref('');
const pollIntervalSec = ref<number>(0);
const expandedLogs = ref<Set<number>>(new Set());
let pollTimer: number | null = null;

const kpis = computed<KpiItem[]>(() => {
  const c = overview.value.counts ?? {};
  const live = overview.value.live_connection;
  let connText = overview.value.channel_route?.state ?? '离线';
  let connTone: KpiItem['tone'] = 'warn';
  if (live?.connected) {
    if (live.peer_online === false) {
      connText = `WS已连 / 通道离线 (gen ${live.generation ?? 0})`;
      connTone = 'warn';
    } else {
      connText = `在线 (gen ${live.generation ?? 0})`;
      connTone = 'ok';
    }
  }
  return [
    { label: '连接状态', value: connText, tone: connTone },
    { label: '活跃记忆', value: c.active_memories ?? 0 },
    { label: '向量条数', value: c.memory_vectors ?? 0 },
    {
      label: '待审批来访',
      value: c.pending_access_requests ?? 0,
      tone: (c.pending_access_requests ?? 0) > 0 ? 'warn' : 'neutral',
    },
    { label: '安全风控条目', value: c.actor_safety_entries ?? 0 },
    { label: '总回合数', value: c.total_turns ?? 0 },
    { label: '待发动作', value: c.pending_deliveries ?? 0 },
    { label: '社交状态', value: c.social_states ?? 0 },
  ];
});

interface ProviderCardInfo {
  role: string;
  configured: boolean;
  model: string;
  protocol: string;
  extra: string;
}

const providerCards = computed<ProviderCardInfo[]>(() => {
  const raw = overview.value.providers;
  if (!raw || typeof raw !== 'object') return [];
  const entries: ProviderCardInfo[] = [];
  for (const [role, val] of Object.entries(raw)) {
    if (val && typeof val === 'object' && !Array.isArray(val)) {
      const obj = val as Record<string, unknown>;
      const model =
        typeof obj.model === 'string'
          ? obj.model
          : typeof obj.remote_model === 'string'
            ? obj.remote_model
            : typeof obj.model_id === 'string'
              ? obj.model_id
              : '-';
      const protocol =
        typeof obj.protocol === 'string'
          ? obj.protocol
          : typeof obj.provider === 'string'
            ? obj.provider
            : typeof obj.kind === 'string'
              ? obj.kind
              : '';
      const configured =
        obj.configured === false
          ? false
          : obj.enabled === false
            ? false
            : model !== '-' && model.length > 0;
      const extras: string[] = [];
      if (typeof obj.base_url === 'string' && obj.base_url) extras.push(obj.base_url);
      if (typeof obj.source_id === 'string' && obj.source_id) extras.push(`src: ${obj.source_id}`);
      if (typeof obj.timeout_ms === 'number') extras.push(`${obj.timeout_ms}ms`);
      entries.push({
        role,
        configured,
        model,
        protocol,
        extra: extras.join(' · '),
      });
    } else if (val !== null && val !== undefined) {
      entries.push({
        role,
        configured: Boolean(val),
        model: String(val),
        protocol: '',
        extra: '',
      });
    }
  }
  return entries;
});

function logEntryLevel(entry: LogEntry): string {
  const raw = entry.level ?? (typeof entry.fields?.level === 'string' ? entry.fields.level : '');
  return String(raw || 'INFO').toUpperCase();
}

function logLevelTone(level: string): 'err' | 'warn' | 'info' | 'neutral' {
  if (level.includes('ERR')) return 'err';
  if (level.includes('WARN')) return 'warn';
  if (level.includes('INFO')) return 'info';
  return 'neutral';
}

function logEntryTime(entry: LogEntry): string {
  if (typeof entry.timestamp === 'string' && entry.timestamp) return entry.timestamp;
  if (entry.ts) return formatTs(entry.ts);
  return '-';
}

function logEntryTarget(entry: LogEntry): string {
  return String(entry.target ?? entry.module ?? '-');
}

function logEntryMessage(entry: LogEntry): string {
  if (typeof entry.message === 'string' && entry.message) return entry.message;
  if (entry.fields && typeof entry.fields.message === 'string') return entry.fields.message;
  return JSON.stringify(entry);
}

function toggleLogExpand(idx: number): void {
  const next = new Set(expandedLogs.value);
  if (next.has(idx)) next.delete(idx);
  else next.add(idx);
  expandedLogs.value = next;
}

async function copyLogEntry(entry: LogEntry): Promise<void> {
  try {
    await navigator.clipboard.writeText(JSON.stringify(entry, null, 2));
    toastSuccess('已复制日志 JSON');
  } catch {
    toastError('复制失败，请检查浏览器剪贴板权限');
  }
}

async function copyAllLogs(): Promise<void> {
  try {
    await navigator.clipboard.writeText(logs.value.map((x) => JSON.stringify(x)).join('\n'));
    toastSuccess(`已复制 ${logs.value.length} 条日志`);
  } catch {
    toastError('复制失败');
  }
}

async function loadLogs(): Promise<void> {
  logsLoading.value = true;
  try {
    const p = new URLSearchParams();
    if (logLevel.value) p.set('level', logLevel.value);
    if (logModule.value.trim()) p.set('module', logModule.value.trim());
    if (logQuery.value.trim()) p.set('q', logQuery.value.trim());
    p.set('limit', '100');
    const r = await apiFetch<{ logs?: LogEntry[] }>(`/api/admin/logs?${p.toString()}`);
    logs.value = r.logs ?? [];
    expandedLogs.value = new Set();
  } catch (err) {
    if (errorMessage(err) !== 'unauthorized') {
      toastError(`查询日志失败：${errorMessage(err)}`);
    }
  } finally {
    logsLoading.value = false;
  }
}

async function loadOverview(): Promise<void> {
  loading.value = true;
  try {
    const [ov, aud, del, ano] = await Promise.all([
      apiFetch<OverviewPayload>('/api/admin/overview'),
      apiFetch<{ audits?: AuditEntry[] }>('/api/admin/audits?limit=30'),
      apiFetch<{ deliveries?: DeliveryEntry[] }>('/api/admin/deliveries?limit=20'),
      apiFetch<{ anomalies?: AnomalyEntry[] }>('/api/admin/anomalies?limit=20'),
    ]);
    overview.value = ov;
    audits.value = aud.audits ?? [];
    deliveries.value = del.deliveries ?? [];
    anomalies.value = ano.anomalies ?? [];
    emit('brand-updated', {
      name: ov.persona?.display_name ?? 'Silian',
      instance: ov.channel_route?.instance ?? ov.live_connection?.instance ?? 'local',
    });
    await loadLogs();
  } catch (err) {
    if (errorMessage(err) !== 'unauthorized') {
      toastError(`加载总览失败：${errorMessage(err)}`);
    }
  } finally {
    loading.value = false;
  }
}

function clearPollTimer(): void {
  if (pollTimer !== null) {
    window.clearInterval(pollTimer);
    pollTimer = null;
  }
}

watch(pollIntervalSec, (sec) => {
  clearPollTimer();
  if (sec > 0) {
    pollTimer = window.setInterval(() => {
      void loadLogs();
    }, sec * 1000);
  }
});

onMounted(() => {
  void loadOverview();
});

onUnmounted(() => {
  clearPollTimer();
});
</script>

<template>
  <div>
    <div class="flex items-center justify-between gap-2 mb-4 flex-wrap">
      <div class="text-xs" style="color: var(--text-muted);">
        自动分段回复配置已迁至「系统运行参数」，总览聚焦实时健康、日志与回执排查。
      </div>
      <div class="flex items-center gap-2">
        <AppButton variant="secondary" size="sm" @click="emit('navigate', 'settings')">
          前往系统运行参数
        </AppButton>
        <AppButton variant="secondary" size="sm" :loading="loading" @click="loadOverview">
          <RefreshCw class="h-3.5 w-3.5" />
          刷新总览
        </AppButton>
      </div>
    </div>

    <KpiGrid :items="kpis" />

    <!-- Model Role Summary Cards -->
    <AppCard title="模型角色配置摘要（零密钥）" subtitle="各角色当前生效的远端模型与端点概览">
      <template #actions>
        <AppButton variant="secondary" size="sm" @click="emit('navigate', 'providers')">
          管理模型与路由
        </AppButton>
      </template>
      <div v-if="providerCards.length" class="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-3 gap-3">
        <div
          v-for="card in providerCards"
          :key="card.role"
          class="rounded-lg border p-3 flex flex-col gap-1.5"
          style="background: var(--surface-elevated); border-color: var(--border);"
        >
          <div class="flex items-center justify-between gap-2">
            <code class="text-xs font-semibold">{{ card.role }}</code>
            <StatusBadge :tone="card.configured ? 'ok' : 'warn'">
              {{ card.configured ? '已配置' : '未就绪' }}
            </StatusBadge>
          </div>
          <div class="text-sm font-medium truncate" :title="card.model">{{ card.model }}</div>
          <div class="flex items-center gap-2 text-[11px] truncate" style="color: var(--text-muted);">
            <span v-if="card.protocol">{{ card.protocol }}</span>
            <span v-if="card.extra" class="truncate" :title="card.extra">{{ card.extra }}</span>
          </div>
        </div>
      </div>
      <EmptyState v-else text="暂无模型角色配置信息，请前往「模型与网络」完成初始化。" />
    </AppCard>

    <!-- Structured Logs with Level Colors, Polling, Expand & Copy -->
    <AppCard title="实时结构化日志排查" subtitle="支持按级别着色、点击展开完整字段、一键复制及定时轮询">
      <template #actions>
        <div class="flex items-center gap-2 flex-wrap">
          <div class="inline-flex items-center gap-1.5 text-xs" style="color: var(--text-secondary);">
            <Play v-if="pollIntervalSec > 0" class="h-3.5 w-3.5" style="color: var(--ok-text);" />
            <Pause v-else class="h-3.5 w-3.5" style="color: var(--text-muted);" />
            <select v-model.number="pollIntervalSec" class="admin-select !w-auto !py-1 !text-xs">
              <option :value="0">自动刷新：关</option>
              <option :value="3">每 3 秒</option>
              <option :value="5">每 5 秒</option>
              <option :value="10">每 10 秒</option>
            </select>
          </div>
          <AppButton variant="secondary" size="sm" :disabled="!logs.length" @click="copyAllLogs">
            <Copy class="h-3.5 w-3.5" />
            复制全部
          </AppButton>
        </div>
      </template>

      <div class="grid grid-cols-1 sm:grid-cols-12 gap-2.5 mb-3">
        <div class="sm:col-span-2">
          <select v-model="logLevel" class="admin-select" aria-label="日志级别">
            <option value="">全部级别</option>
            <option value="ERROR">ERROR</option>
            <option value="WARN">WARN</option>
            <option value="INFO">INFO</option>
            <option value="DEBUG">DEBUG</option>
          </select>
        </div>
        <div class="sm:col-span-3">
          <input
            v-model="logModule"
            class="admin-input"
            placeholder="模块（如 silian_kernel）"
            @keydown.enter="loadLogs"
          />
        </div>
        <div class="sm:col-span-5">
          <input
            v-model="logQuery"
            class="admin-input"
            placeholder="关键字 / turn_id"
            @keydown.enter="loadLogs"
          />
        </div>
        <div class="sm:col-span-2 flex">
          <AppButton :loading="logsLoading" block @click="loadLogs">查询日志</AppButton>
        </div>
      </div>

      <div
        v-if="logs.length"
        class="rounded-lg border overflow-hidden max-h-[420px] overflow-y-auto divide-y"
        style="background: var(--code-bg); border-color: var(--border);"
      >
        <div
          v-for="(entry, idx) in logs"
          :key="idx"
          class="text-xs font-mono"
          style="border-color: var(--border);"
        >
          <div
            class="flex items-start gap-2 px-3 py-2 cursor-pointer hover:opacity-95"
            @click="toggleLogExpand(idx)"
          >
            <component
              :is="expandedLogs.has(idx) ? ChevronDown : ChevronRight"
              class="h-3.5 w-3.5 shrink-0 mt-0.5"
              style="color: var(--text-muted);"
            />
            <StatusBadge :tone="logLevelTone(logEntryLevel(entry))">
              {{ logEntryLevel(entry) }}
            </StatusBadge>
            <span class="shrink-0 text-[11px]" style="color: var(--text-muted);">
              {{ logEntryTime(entry) }}
            </span>
            <span class="shrink-0 text-[11px]" style="color: var(--accent-text);">
              {{ logEntryTarget(entry) }}
            </span>
            <span class="flex-1 min-w-0 truncate" style="color: var(--text);">
              {{ logEntryMessage(entry) }}
            </span>
            <button
              type="button"
              class="shrink-0 p-1 rounded cursor-pointer"
              style="background: transparent; border: 0; color: var(--text-muted);"
              title="复制此条日志"
              @click.stop="copyLogEntry(entry)"
            >
              <Copy class="h-3 w-3" />
            </button>
          </div>
          <div v-if="expandedLogs.has(idx)" class="px-8 pb-2.5">
            <pre class="admin-pre !text-[11px]">{{ JSON.stringify(entry, null, 2) }}</pre>
          </div>
        </div>
      </div>
      <EmptyState v-else text="当前筛选条件下暂无日志记录。" />
    </AppCard>

    <!-- Model Audits -->
    <AppCard title="近期模型调用审计" subtitle="最近 30 条认知角色模型调用结果与延迟">
      <div v-if="audits.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>时间</th>
              <th>角色</th>
              <th>模型</th>
              <th>结果</th>
              <th>拦截原因</th>
              <th>耗时</th>
              <th>Turn</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="(a, idx) in audits" :key="idx">
              <td class="whitespace-nowrap">{{ formatTs(a.started_at) }}</td>
              <td><code class="inline-code">{{ a.role ?? '-' }}</code></td>
              <td><code class="inline-code">{{ a.model ?? '-' }}</code></td>
              <td>
                <StatusBadge :tone="a.outcome_kind === 'ok' ? 'ok' : 'warn'">
                  {{ a.outcome_kind ?? '-' }}
                </StatusBadge>
              </td>
              <td>{{ a.review_reason || '-' }}</td>
              <td class="whitespace-nowrap">{{ a.latency_ms ?? 0 }} ms</td>
              <td><code class="inline-code">{{ a.turn ?? '-' }}</code></td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无近期模型调用审计记录。" />
    </AppCard>

    <!-- Deliveries & Anomalies -->
    <AppCard title="出站回执与通道异常" subtitle="最近 20 条出站动作分片进度与通道异常记录">
      <h4 class="text-xs font-semibold mb-2 mt-0" style="color: var(--text-secondary);">出站回执</h4>
      <div v-if="deliveries.length" class="admin-table-wrap mb-4">
        <table class="admin-table">
          <thead>
            <tr>
              <th>Action</th>
              <th>状态</th>
              <th>分片进度</th>
              <th>目标</th>
              <th>回执 / 错误</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="(d, idx) in deliveries" :key="idx">
              <td><code class="inline-code">{{ d.action ?? '-' }}</code></td>
              <td>
                <StatusBadge :tone="d.state === 'confirmed' ? 'ok' : d.state === 'failed' ? 'err' : 'info'">
                  {{ d.state ?? '-' }}
                </StatusBadge>
              </td>
              <td class="whitespace-nowrap">
                {{
                  d.parts_summary
                    ? `${d.parts_summary.confirmed}/${d.parts_summary.total} (待发${d.parts_summary.pending}, 抑制${d.parts_summary.suppressed})`
                    : '-'
                }}
              </td>
              <td>{{ d.peer_kind ?? '' }}:{{ d.peer_id ?? '' }}</td>
              <td>{{ d.receipt || d.error_detail || '-' }}</td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无出站回执记录。" class="mb-4" />

      <h4 class="text-xs font-semibold mb-2 mt-0" style="color: var(--text-secondary);">通道异常</h4>
      <div v-if="anomalies.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>时间</th>
              <th>异常类型</th>
              <th>详情</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="(a, idx) in anomalies" :key="idx">
              <td class="whitespace-nowrap">{{ formatTs(a.at_ms) }}</td>
              <td><StatusBadge tone="warn">{{ a.kind ?? '-' }}</StatusBadge></td>
              <td>{{ a.detail ?? '-' }}</td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无通道异常记录。" />
    </AppCard>
  </div>
</template>
