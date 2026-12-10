<script setup lang="ts">
import { Code2, FileSliders, Plus, RefreshCw, Search, Trash2 } from 'lucide-vue-next';
import { onMounted, reactive, ref, watch } from 'vue';
import AppButton from '@/components/ui/AppButton.vue';
import AppCard from '@/components/ui/AppCard.vue';
import AppField from '@/components/ui/AppField.vue';
import EmptyState from '@/components/ui/EmptyState.vue';
import StatusBadge from '@/components/ui/StatusBadge.vue';
import { apiFetch, errorMessage, formatTs } from '@/lib/api';
import { confirmAction } from '@/lib/confirm';
import { useDirtyScope } from '@/lib/dirty';
import { toastError, toastSuccess } from '@/lib/toast';

interface PluginItem {
  id: string;
  kind: string;
  transport: string;
  status: string;
  pid?: number | null;
  restart_count?: number;
  tools?: unknown[];
  commands?: unknown[];
  last_error?: string;
  enabled?: boolean;
  context_hook_enabled?: boolean;
  requires_feature?: string | null;
  timeout_ms?: number;
  context_timeout_ms?: number;
  tick_interval_ms?: number;
  settings?: Record<string, unknown>;
}

interface PluginAuditRow {
  created_at: number;
  plugin_id: string;
  event: string;
  status: string;
  elapsed_ms: number;
  detail: string;
}

interface SettingKvRow {
  key: string;
  valueType: 'string' | 'number' | 'boolean' | 'json';
  value: string;
}

const loading = ref(false);
const saving = ref(false);
const busyOp = ref<string | null>(null);

const plugins = ref<PluginItem[]>([]);
const audits = ref<PluginAuditRow[]>([]);
const selectedPluginId = ref('');

const settingsMode = ref<'form' | 'json'>('form');
const kvRows = ref<SettingKvRow[]>([]);
const settingsJsonText = ref('{}');
const settingsJsonErr = ref('');

const editForm = reactive({
  enabled: true,
  context_hook_enabled: false,
  requires_feature: '',
  timeout_ms: 10000,
  context_timeout_ms: 1500,
  tick_interval_ms: 0,
});

const auditFilter = reactive({ plugin_id: '', event: '' });

const editSnap = ref('');
const editDirty = ref(false);
const dirtyScope = useDirtyScope('plugin-cfg');

function objectToKvRows(obj: Record<string, unknown>): SettingKvRow[] {
  return Object.entries(obj).map(([key, val]) => {
    if (typeof val === 'boolean') {
      return { key, valueType: 'boolean', value: val ? 'true' : 'false' };
    }
    if (typeof val === 'number') {
      return { key, valueType: 'number', value: String(val) };
    }
    if (typeof val === 'string') {
      return { key, valueType: 'string', value: val };
    }
    return { key, valueType: 'json', value: JSON.stringify(val) };
  });
}

function kvRowsToObject(rows: SettingKvRow[]): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const row of rows) {
    const k = row.key.trim();
    if (!k) continue;
    if (row.valueType === 'boolean') {
      out[k] = row.value === 'true';
    } else if (row.valueType === 'number') {
      const n = Number(row.value);
      if (!Number.isFinite(n)) throw new Error(`键 ${k} 的数字值非法：${row.value}`);
      out[k] = n;
    } else if (row.valueType === 'json') {
      out[k] = JSON.parse(row.value || 'null');
    } else {
      out[k] = row.value;
    }
  }
  return out;
}

function hydrateEditor(id: string): void {
  const p = plugins.value.find((x) => x.id === id);
  if (!p) return;
  editForm.enabled = Boolean(p.enabled);
  editForm.context_hook_enabled = Boolean(p.context_hook_enabled);
  editForm.requires_feature = p.requires_feature ?? '';
  editForm.timeout_ms = p.timeout_ms ?? 10000;
  editForm.context_timeout_ms = p.context_timeout_ms ?? 1500;
  editForm.tick_interval_ms = p.tick_interval_ms ?? 0;
  const sObj = p.settings ?? {};
  kvRows.value = objectToKvRows(sObj);
  settingsJsonText.value = JSON.stringify(sObj, null, 2);
  settingsJsonErr.value = '';
  editSnap.value = serializeEditor();
  editDirty.value = false;
  dirtyScope.setDirty(false);
}

function serializeEditor(): string {
  return JSON.stringify({
    f: editForm,
    mode: settingsMode.value,
    kv: kvRows.value,
    raw: settingsJsonText.value,
  });
}

watch(
  [editForm, kvRows, settingsJsonText],
  () => {
    if (!editSnap.value) return;
    const d = serializeEditor() !== editSnap.value;
    editDirty.value = d;
    dirtyScope.setDirty(d);
  },
  { deep: true },
);

function switchSettingsMode(next: 'form' | 'json'): void {
  if (next === settingsMode.value) return;
  settingsJsonErr.value = '';
  if (next === 'json') {
    try {
      const obj = kvRowsToObject(kvRows.value);
      settingsJsonText.value = JSON.stringify(obj, null, 2);
      settingsMode.value = 'json';
    } catch (err) {
      settingsJsonErr.value = errorMessage(err);
    }
  } else {
    try {
      const parsed: unknown = JSON.parse(settingsJsonText.value || '{}');
      if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
        settingsJsonErr.value = 'settings 须为合法 JSON 对象';
        return;
      }
      kvRows.value = objectToKvRows(parsed as Record<string, unknown>);
      settingsMode.value = 'form';
    } catch (err) {
      settingsJsonErr.value = `JSON 格式错误，无法切回表单：${errorMessage(err)}`;
    }
  }
}

function addKvRow(): void {
  kvRows.value.push({ key: '', valueType: 'string', value: '' });
}

function removeKvRow(idx: number): void {
  kvRows.value.splice(idx, 1);
}

async function loadAudits(): Promise<void> {
  const p = new URLSearchParams({ limit: '50' });
  if (auditFilter.plugin_id.trim()) p.set('plugin_id', auditFilter.plugin_id.trim());
  if (auditFilter.event) p.set('event', auditFilter.event);
  const d = await apiFetch<{ audits?: PluginAuditRow[] }>(`/api/admin/plugins/audits?${p.toString()}`);
  audits.value = d.audits ?? [];
}

async function loadPlugins(): Promise<void> {
  loading.value = true;
  try {
    const d = await apiFetch<{ plugins?: PluginItem[] }>('/api/admin/plugins');
    plugins.value = d.plugins ?? [];
    if (!selectedPluginId.value || !plugins.value.some((p) => p.id === selectedPluginId.value)) {
      selectedPluginId.value = plugins.value[0]?.id ?? '';
    }
    if (selectedPluginId.value) {
      hydrateEditor(selectedPluginId.value);
    }
    await loadAudits();
  } catch (err) {
    if (errorMessage(err) !== 'unauthorized') {
      toastError(`加载插件列表失败：${errorMessage(err)}`);
    }
  } finally {
    loading.value = false;
  }
}

async function savePluginConfig(): Promise<void> {
  const id = selectedPluginId.value;
  if (!id) {
    toastError('无可编辑插件');
    return;
  }
  settingsJsonErr.value = '';
  let settings: Record<string, unknown> = {};
  try {
    if (settingsMode.value === 'form') {
      settings = kvRowsToObject(kvRows.value);
    } else {
      const parsed: unknown = JSON.parse(settingsJsonText.value || '{}');
      if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
        throw new Error('settings 须为合法 JSON 对象');
      }
      settings = parsed as Record<string, unknown>;
    }
  } catch (err) {
    settingsJsonErr.value = errorMessage(err);
    toastError(`settings 校验失败：${errorMessage(err)}`);
    return;
  }

  saving.value = true;
  try {
    await apiFetch(`/api/admin/plugins/${encodeURIComponent(id)}/config`, {
      method: 'PUT',
      body: JSON.stringify({
        enabled: editForm.enabled,
        requires_feature: editForm.requires_feature.trim() || null,
        timeout_ms: Number(editForm.timeout_ms) || 10000,
        context_hook_enabled: editForm.context_hook_enabled,
        context_timeout_ms: Number(editForm.context_timeout_ms) || 1500,
        tick_interval_ms: Number(editForm.tick_interval_ms) || 0,
        settings,
      }),
    });
    toastSuccess('插件配置已保存并热生效');
    await loadPlugins();
  } catch (err) {
    toastError(`保存插件配置失败：${errorMessage(err)}`);
  } finally {
    saving.value = false;
  }
}

async function pluginOp(id: string, op: 'start' | 'stop' | 'restart'): Promise<void> {
  if (op === 'stop') {
    const ok = await confirmAction({
      title: `停止插件「${id}」？`,
      message: '停止后该插件提供的工具与命令将暂不可用（不影响通道连接态）。',
      confirmLabel: '确认停止',
      danger: true,
    });
    if (!ok) return;
  }
  busyOp.value = `${id}:${op}`;
  try {
    await apiFetch(`/api/admin/plugins/${encodeURIComponent(id)}/${op}`, { method: 'POST' });
    toastSuccess(`插件 ${id} 已执行 ${op}`);
    await loadPlugins();
  } catch (err) {
    toastError(`执行失败：${errorMessage(err)}`);
  } finally {
    busyOp.value = null;
  }
}

function statusTone(st: string): 'ok' | 'err' | 'warn' {
  if (st === 'running') return 'ok';
  if (st === 'circuit_open' || st === 'failed') return 'err';
  return 'warn';
}

onMounted(() => {
  void loadPlugins();
});
</script>

<template>
  <div>
    <div class="flex justify-end mb-4">
      <AppButton variant="secondary" size="sm" :loading="loading" @click="loadPlugins">
        <RefreshCw class="h-3.5 w-3.5" />
        刷新插件状态
      </AppButton>
    </div>

    <AppCard title="已挂载插件与 Sidecar 实例" subtitle="支持单插件热启停与热重启，不中断通道连接态">
      <div v-if="plugins.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>ID</th>
              <th>类型 / 传输</th>
              <th>状态</th>
              <th>PID</th>
              <th>重启次数</th>
              <th>工具 / 命令</th>
              <th>最近错误</th>
              <th>操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="p in plugins" :key="p.id">
              <td><code class="inline-code">{{ p.id }}</code></td>
              <td>{{ p.kind }} / {{ p.transport }}</td>
              <td><StatusBadge :tone="statusTone(p.status)">{{ p.status }}</StatusBadge></td>
              <td>{{ p.pid ?? '-' }}</td>
              <td>{{ p.restart_count ?? 0 }}</td>
              <td>T:{{ (p.tools ?? []).length }} / C:{{ (p.commands ?? []).length }}</td>
              <td class="max-w-[260px] break-words">{{ p.last_error || '-' }}</td>
              <td>
                <div class="flex flex-wrap gap-1.5">
                  <AppButton variant="secondary" size="sm" :loading="busyOp === `${p.id}:restart`" @click="pluginOp(p.id, 'restart')">
                    热重启
                  </AppButton>
                  <AppButton variant="success" size="sm" :loading="busyOp === `${p.id}:start`" @click="pluginOp(p.id, 'start')">
                    启动
                  </AppButton>
                  <AppButton variant="danger" size="sm" :loading="busyOp === `${p.id}:stop`" @click="pluginOp(p.id, 'stop')">
                    停止
                  </AppButton>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="当前实例未配置插件（零开销模式）。" />
    </AppCard>

    <AppCard
      title="单插件安全参数热更新"
      subtitle="启动期锁定的 command / endpoint / env_allowlist / host_caps 不可在此修改；settings 支持键值表单与原始 JSON 双模式"
      :dirty="editDirty"
    >
      <template #actions>
        <div
          class="inline-flex rounded-lg border p-0.5"
          style="background: var(--surface-elevated); border-color: var(--border);"
        >
          <button
            type="button"
            class="inline-flex items-center gap-1 rounded-md px-2.5 py-1 text-xs font-medium cursor-pointer"
            :style="
              settingsMode === 'form'
                ? { background: 'var(--accent)', color: '#ffffff' }
                : { background: 'transparent', color: 'var(--text-secondary)' }
            "
            @click="switchSettingsMode('form')"
          >
            <FileSliders class="h-3.5 w-3.5" />
            键值表单
          </button>
          <button
            type="button"
            class="inline-flex items-center gap-1 rounded-md px-2.5 py-1 text-xs font-medium cursor-pointer"
            :style="
              settingsMode === 'json'
                ? { background: 'var(--accent)', color: '#ffffff' }
                : { background: 'transparent', color: 'var(--text-secondary)' }
            "
            @click="switchSettingsMode('json')"
          >
            <Code2 class="h-3.5 w-3.5" />
            原始 JSON
          </button>
        </div>
      </template>

      <div v-if="plugins.length">
        <div class="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-5 gap-3 mb-3">
          <AppField label="选择插件">
            <select
              v-model="selectedPluginId"
              class="admin-select"
              @change="hydrateEditor(selectedPluginId)"
            >
              <option v-for="p in plugins" :key="p.id" :value="p.id">
                {{ p.id }} ({{ p.transport }})
              </option>
            </select>
          </AppField>
          <AppField label="功能门控（requires_feature）" hint="可选">
            <input v-model="editForm.requires_feature" class="admin-input" placeholder="如 divination" />
          </AppField>
          <AppField label="RPC 超时（毫秒）">
            <input v-model.number="editForm.timeout_ms" type="number" min="100" class="admin-input" />
          </AppField>
          <AppField label="L4 钩子超时（毫秒）">
            <input v-model.number="editForm.context_timeout_ms" type="number" min="100" class="admin-input" />
          </AppField>
          <AppField label="Tick 间隔（毫秒）" hint="0 = 关闭">
            <input v-model.number="editForm.tick_interval_ms" type="number" min="0" class="admin-input" />
          </AppField>
        </div>

        <div class="flex flex-wrap gap-2 mb-3">
          <label class="admin-checkbox"><input v-model="editForm.enabled" type="checkbox" /> 启用插件</label>
          <label class="admin-checkbox"><input v-model="editForm.context_hook_enabled" type="checkbox" /> 开启 L4 上下文钩子</label>
        </div>

        <div
          v-if="settingsJsonErr"
          class="mb-3 rounded-lg border px-3 py-2 text-xs"
          style="background: var(--danger-soft); border-color: var(--danger); color: var(--danger-text);"
        >
          {{ settingsJsonErr }}
        </div>

        <div v-if="settingsMode === 'form'" class="mb-3">
          <div class="flex items-center justify-between mb-2">
            <span class="text-xs font-medium" style="color: var(--text-secondary);">插件自定义参数（settings）</span>
            <AppButton variant="secondary" size="sm" @click="addKvRow">
              <Plus class="h-3.5 w-3.5" />
              添加参数
            </AppButton>
          </div>
          <div v-if="kvRows.length" class="flex flex-col gap-2">
            <div v-for="(row, idx) in kvRows" :key="idx" class="grid grid-cols-1 sm:grid-cols-12 gap-2 items-center">
              <input v-model="row.key" class="admin-input sm:col-span-4" placeholder="参数键名" />
              <select v-model="row.valueType" class="admin-select sm:col-span-2">
                <option value="string">文本</option>
                <option value="number">数字</option>
                <option value="boolean">布尔</option>
                <option value="json">JSON</option>
              </select>
              <select v-if="row.valueType === 'boolean'" v-model="row.value" class="admin-select sm:col-span-5">
                <option value="true">true</option>
                <option value="false">false</option>
              </select>
              <input v-else v-model="row.value" class="admin-input sm:col-span-5" placeholder="参数值" />
              <div class="sm:col-span-1 flex justify-end">
                <AppButton variant="ghost" size="sm" aria-label="删除参数" @click="removeKvRow(idx)">
                  <Trash2 class="h-3.5 w-3.5" style="color: var(--danger-text);" />
                </AppButton>
              </div>
            </div>
          </div>
          <div v-else class="text-xs" style="color: var(--text-muted);">当前 settings 为空对象，可点击「添加参数」或切换原始 JSON。</div>
        </div>

        <div v-else class="mb-3">
          <textarea v-model="settingsJsonText" class="admin-textarea !min-h-[150px]" placeholder='{"key":"value"}' />
        </div>

        <AppButton :loading="saving" @click="savePluginConfig">保存并热生效</AppButton>
      </div>
      <EmptyState v-else text="无可供热更新配置的插件。" />
    </AppCard>

    <AppCard title="插件生命周期与 Host 回调审计" subtitle="零正文 / 零密钥">
      <div class="grid grid-cols-1 sm:grid-cols-3 gap-2.5 mb-3">
        <input v-model="auditFilter.plugin_id" class="admin-input" placeholder="plugin_id（可选）" @keydown.enter="loadAudits" />
        <select v-model="auditFilter.event" class="admin-select">
          <option value="">全部事件</option>
          <option value="start">start</option>
          <option value="stop">stop</option>
          <option value="restart">restart</option>
          <option value="crash">crash</option>
          <option value="circuit_open">circuit_open</option>
          <option value="command">command</option>
          <option value="context_hook">context_hook</option>
          <option value="host_callback">host_callback</option>
          <option value="config_update">config_update</option>
        </select>
        <AppButton variant="secondary" @click="loadAudits">
          <Search class="h-3.5 w-3.5" />
          查询审计
        </AppButton>
      </div>

      <div v-if="audits.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>时间</th>
              <th>插件</th>
              <th>事件</th>
              <th>状态</th>
              <th>耗时</th>
              <th>详情</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="(a, idx) in audits" :key="idx">
              <td class="whitespace-nowrap">{{ formatTs(a.created_at) }}</td>
              <td><code class="inline-code">{{ a.plugin_id }}</code></td>
              <td><StatusBadge tone="info">{{ a.event }}</StatusBadge></td>
              <td><StatusBadge :tone="a.status === 'ok' ? 'ok' : 'warn'">{{ a.status }}</StatusBadge></td>
              <td class="whitespace-nowrap">{{ a.elapsed_ms }} ms</td>
              <td>{{ a.detail }}</td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无插件审计记录。" />
    </AppCard>
  </div>
</template>
