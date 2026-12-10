<script setup lang="ts">
import { RefreshCw, Search } from 'lucide-vue-next';
import { onMounted, reactive, ref, watch } from 'vue';
import AppButton from '@/components/ui/AppButton.vue';
import AppCard from '@/components/ui/AppCard.vue';
import AppField from '@/components/ui/AppField.vue';
import EmptyState from '@/components/ui/EmptyState.vue';
import StatusBadge from '@/components/ui/StatusBadge.vue';
import { apiFetch, errorMessage, formatTs } from '@/lib/api';
import { useDirtyScope } from '@/lib/dirty';
import { toastError, toastSuccess } from '@/lib/toast';

interface ToolRegistryItem {
  name: string;
  side_effect: string;
  requires_feature?: string;
  mcp_server?: string;
  description: string;
}

interface ToolAuditRow {
  created_at: number;
  tool_name: string;
  via: string;
  status: string;
  http_status?: number;
  result_count: number;
  elapsed_ms: number;
  input_len: number;
  input_sha256?: string;
  result_hosts?: string[];
  reason?: string;
}

const loading = ref(false);
const saving = ref(false);
const loadingAudits = ref(false);

const runtimeMeta = ref<{
  provider_configured?: boolean;
  api_key_configured?: boolean;
  deliberate_tool_mode?: string;
  api_key_env?: string;
}>({});
const tools = ref<ToolRegistryItem[]>([]);
const audits = ref<ToolAuditRow[]>([]);
const lockedEndpoint = ref('-');
const lockedKeyEnv = ref('SEARCH_API_KEY');
const prevProvider = ref('deepseek');
const cfgMeta = ref('updated_by: -');

const form = reactive({
  enabled: true,
  ws_enabled: false,
  max_tool_steps_per_turn: 3,
  max_tool_calls_per_step: 4,
  max_results: 5,
  budget_chars: 4000,
  timeout_ms: 10000,
  total_timeout_ms: 20000,
  max_retries: 1,
  retry_backoff_ms: 500,
  person_cooldown_ms: 3000,
  turn_limit: 2,
  person_hourly_limit: 20,
  global_hourly_limit: 100,
});

const auditFilter = reactive({
  tool_name: '',
  status: '',
  via: '',
});

const snap = ref('');
const dirty = ref(false);
const dirtyScope = useDirtyScope('tools-cfg');

watch(
  form,
  () => {
    if (!snap.value) return;
    const d = JSON.stringify(form) !== snap.value;
    dirty.value = d;
    dirtyScope.setDirty(d);
  },
  { deep: true },
);

async function loadAudits(): Promise<void> {
  loadingAudits.value = true;
  try {
    const t = encodeURIComponent(auditFilter.tool_name.trim());
    const s = encodeURIComponent(auditFilter.status.trim());
    const v = encodeURIComponent(auditFilter.via);
    const res = await apiFetch<{ audits?: ToolAuditRow[] }>(
      `/api/admin/tools/audits?tool_name=${t}&status=${s}&via=${v}&limit=50`,
    );
    audits.value = res.audits ?? [];
  } catch (err) {
    if (errorMessage(err) !== 'unauthorized') {
      toastError(`查询工具审计失败：${errorMessage(err)}`);
    }
  } finally {
    loadingAudits.value = false;
  }
}

async function loadTools(): Promise<void> {
  loading.value = true;
  try {
    const res = await apiFetch<{
      runtime?: typeof runtimeMeta.value;
      tools?: ToolRegistryItem[];
      config?: {
        enabled?: boolean;
        max_tool_steps_per_turn?: number;
        max_tool_calls_per_step?: number;
        web_search?: Record<string, unknown>;
      };
      updated_by?: string;
      updated_at?: number;
    }>('/api/admin/tools');
    runtimeMeta.value = res.runtime ?? {};
    tools.value = res.tools ?? [];
    const c = res.config ?? {};
    const ws = c.web_search ?? {};
    form.enabled = c.enabled !== false;
    form.ws_enabled = Boolean(ws.enabled);
    form.max_tool_steps_per_turn = Number(c.max_tool_steps_per_turn ?? 3);
    form.max_tool_calls_per_step = Number(c.max_tool_calls_per_step ?? 4);
    form.max_results = Number(ws.max_results ?? 5);
    form.budget_chars = Number(ws.budget_chars ?? 4000);
    form.timeout_ms = Number(ws.timeout_ms ?? 10000);
    form.total_timeout_ms = Number(ws.total_timeout_ms ?? 20000);
    form.max_retries = Number(ws.max_retries ?? 1);
    form.retry_backoff_ms = Number(ws.retry_backoff_ms ?? 500);
    form.person_cooldown_ms = Number(ws.person_cooldown_ms ?? 3000);
    form.turn_limit = Number(ws.turn_limit ?? 2);
    form.person_hourly_limit = Number(ws.person_hourly_limit ?? 20);
    form.global_hourly_limit = Number(ws.global_hourly_limit ?? 100);
    prevProvider.value = typeof ws.provider === 'string' ? ws.provider : 'deepseek';
    lockedEndpoint.value = typeof ws.endpoint === 'string' ? ws.endpoint : 'https://api.deepseek.com/v1/tools/search';
    lockedKeyEnv.value = typeof ws.api_key_env === 'string' ? ws.api_key_env : 'SEARCH_API_KEY';
    cfgMeta.value = `updated_by: ${res.updated_by ?? 'default'} · ${formatTs(res.updated_at)}`;
    snap.value = JSON.stringify(form);
    dirty.value = false;
    dirtyScope.setDirty(false);
    await loadAudits();
  } catch (err) {
    if (errorMessage(err) !== 'unauthorized') {
      toastError(`加载工具运行时失败：${errorMessage(err)}`);
    }
  } finally {
    loading.value = false;
  }
}

async function saveToolsConfig(): Promise<void> {
  saving.value = true;
  try {
    await apiFetch('/api/admin/tools/config', {
      method: 'PUT',
      body: JSON.stringify({
        enabled: form.enabled,
        max_tool_steps_per_turn: Number(form.max_tool_steps_per_turn),
        max_tool_calls_per_step: Number(form.max_tool_calls_per_step),
        web_search: {
          enabled: form.ws_enabled,
          provider: prevProvider.value,
          endpoint: lockedEndpoint.value,
          api_key_env: lockedKeyEnv.value,
          timeout_ms: Number(form.timeout_ms),
          total_timeout_ms: Number(form.total_timeout_ms),
          max_results: Number(form.max_results),
          budget_chars: Number(form.budget_chars),
          max_retries: Number(form.max_retries),
          retry_backoff_ms: Number(form.retry_backoff_ms),
          person_cooldown_ms: Number(form.person_cooldown_ms),
          person_hourly_limit: Number(form.person_hourly_limit),
          global_hourly_limit: Number(form.global_hourly_limit),
          turn_limit: Number(form.turn_limit),
        },
      }),
    });
    toastSuccess('工具与搜索配置已保存');
    await loadTools();
  } catch (err) {
    toastError(`保存工具配置失败：${errorMessage(err)}`);
  } finally {
    saving.value = false;
  }
}

onMounted(() => {
  void loadTools();
});
</script>

<template>
  <div>
    <div class="flex justify-end mb-4">
      <AppButton variant="secondary" size="sm" :loading="loading" @click="loadTools">
        <RefreshCw class="h-3.5 w-3.5" />
        刷新工具状态
      </AppButton>
    </div>

    <AppCard title="已注册工具与运行态状态（零密钥）" subtitle="展示所有内置与 MCP 工具及其副作用分级">
      <div class="flex flex-wrap items-center gap-2 mb-3 text-xs">
        <StatusBadge :tone="runtimeMeta.provider_configured ? 'ok' : 'neutral'">
          {{ runtimeMeta.provider_configured ? '已配置 [providers.search]' : '使用默认搜索端点' }}
        </StatusBadge>
        <StatusBadge :tone="runtimeMeta.api_key_configured ? 'ok' : 'warn'">
          {{ runtimeMeta.api_key_configured ? '密钥已就绪' : '未检测到环境变量密钥' }}
        </StatusBadge>
        <span style="color: var(--text-secondary);">
          Deliberate 工具线协议：<code class="inline-code">{{ runtimeMeta.deliberate_tool_mode ?? 'json' }}</code>
        </span>
        <span style="color: var(--text-secondary);">
          搜索密钥变量：<code class="inline-code">{{ runtimeMeta.api_key_env ?? 'SEARCH_API_KEY' }}</code>
        </span>
      </div>

      <div v-if="tools.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>工具名</th>
              <th>副作用分级</th>
              <th>功能开关</th>
              <th>MCP Server</th>
              <th>说明</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="t in tools" :key="t.name">
              <td><code class="inline-code">{{ t.name }}</code></td>
              <td><StatusBadge tone="info">{{ t.side_effect }}</StatusBadge></td>
              <td>{{ t.requires_feature || '-' }}</td>
              <td>{{ t.mcp_server || 'builtin' }}</td>
              <td>{{ t.description }}</td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无已注册工具。" />
    </AppCard>

    <AppCard
      title="工具与 DeepSeek 搜索热配置"
      subtitle="Endpoint 与环境变量名启动锁定；步数、限流与超时参数可热生效"
      :dirty="dirty"
    >
      <template #actions>
        <StatusBadge>{{ cfgMeta }}</StatusBadge>
      </template>

      <div class="flex flex-wrap gap-2 mb-3">
        <label class="admin-checkbox"><input v-model="form.enabled" type="checkbox" /> 启用工具运行时</label>
        <label class="admin-checkbox"><input v-model="form.ws_enabled" type="checkbox" /> 启用 DeepSeek 网页搜索（web_search）</label>
      </div>

      <div class="grid grid-cols-2 sm:grid-cols-3 lg:grid-cols-4 gap-3 mb-3">
        <AppField label="单回合最大工具步数" hint="1..6">
          <input v-model.number="form.max_tool_steps_per_turn" type="number" min="1" max="6" class="admin-input" />
        </AppField>
        <AppField label="单步最大工具调用" hint="1..8">
          <input v-model.number="form.max_tool_calls_per_step" type="number" min="1" max="8" class="admin-input" />
        </AppField>
        <AppField label="默认返回条数" hint="1..10">
          <input v-model.number="form.max_results" type="number" min="1" max="10" class="admin-input" />
        </AppField>
        <AppField label="字符预算（chars）" hint="500..8000">
          <input v-model.number="form.budget_chars" type="number" min="500" max="8000" class="admin-input" />
        </AppField>
        <AppField label="单次超时（毫秒）">
          <input v-model.number="form.timeout_ms" type="number" min="1000" class="admin-input" />
        </AppField>
        <AppField label="总时限（毫秒）">
          <input v-model.number="form.total_timeout_ms" type="number" min="1000" class="admin-input" />
        </AppField>
        <AppField label="重试次数" hint="0..3">
          <input v-model.number="form.max_retries" type="number" min="0" max="3" class="admin-input" />
        </AppField>
        <AppField label="退避基准（毫秒）">
          <input v-model.number="form.retry_backoff_ms" type="number" min="0" class="admin-input" />
        </AppField>
        <AppField label="单人冷却（毫秒）">
          <input v-model.number="form.person_cooldown_ms" type="number" min="0" class="admin-input" />
        </AppField>
        <AppField label="单轮上限">
          <input v-model.number="form.turn_limit" type="number" min="1" class="admin-input" />
        </AppField>
        <AppField label="单人每小时上限">
          <input v-model.number="form.person_hourly_limit" type="number" min="1" class="admin-input" />
        </AppField>
        <AppField label="全局每小时上限">
          <input v-model.number="form.global_hourly_limit" type="number" min="1" class="admin-input" />
        </AppField>
      </div>

      <div
        class="rounded-lg border px-3 py-2 mb-3 flex flex-wrap gap-3 text-xs"
        style="background: var(--surface-elevated); border-color: var(--border); color: var(--text-muted);"
      >
        <span>锁定端点：<code class="inline-code">{{ lockedEndpoint }}</code></span>
        <span>密钥环境变量：<code class="inline-code">{{ lockedKeyEnv }}</code></span>
      </div>

      <AppButton :loading="saving" @click="saveToolsConfig">保存工具配置</AppButton>
    </AppCard>

    <AppCard title="工具调用审计" subtitle="无正文 / 无密钥 / 无完整 URL，仅保留摘要指纹与结果域名">
      <div class="grid grid-cols-1 sm:grid-cols-4 gap-2.5 mb-3">
        <input v-model="auditFilter.tool_name" class="admin-input" placeholder="工具名（如 web_search）" @keydown.enter="loadAudits" />
        <input v-model="auditFilter.status" class="admin-input" placeholder="状态（如 ok / denied_sensitive）" @keydown.enter="loadAudits" />
        <select v-model="auditFilter.via" class="admin-select">
          <option value="">全部入口</option>
          <option value="tool">tool</option>
          <option value="command">command</option>
        </select>
        <AppButton variant="secondary" :loading="loadingAudits" @click="loadAudits">
          <Search class="h-3.5 w-3.5" />
          查询审计
        </AppButton>
      </div>

      <div v-if="audits.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>时间</th>
              <th>工具</th>
              <th>入口</th>
              <th>状态</th>
              <th>HTTP</th>
              <th>条数 / 耗时</th>
              <th>入参长度 / SHA256</th>
              <th>结果域名</th>
              <th>原因</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="(a, idx) in audits" :key="idx">
              <td class="whitespace-nowrap">{{ formatTs(a.created_at) }}</td>
              <td><code class="inline-code">{{ a.tool_name }}</code></td>
              <td>{{ a.via }}</td>
              <td>
                <StatusBadge :tone="a.status === 'ok' ? 'ok' : a.status.startsWith('denied') ? 'warn' : 'err'">
                  {{ a.status }}
                </StatusBadge>
              </td>
              <td>{{ a.http_status ?? '-' }}</td>
              <td class="whitespace-nowrap">{{ a.result_count }} / {{ a.elapsed_ms }}ms</td>
              <td class="whitespace-nowrap">{{ a.input_len }} / <code class="inline-code">{{ (a.input_sha256 ?? '').slice(0, 12) }}</code></td>
              <td>{{ (a.result_hosts ?? []).join(', ') || '-' }}</td>
              <td>{{ a.reason || '-' }}</td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无工具调用审计记录。" />
    </AppCard>
  </div>
</template>
