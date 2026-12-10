<script setup lang="ts">
import { Plus, RefreshCw, Zap } from 'lucide-vue-next';
import { computed, onMounted, reactive, ref, watch } from 'vue';
import type { HealthSummary } from '@/components/layout/AppShell.vue';
import AppButton from '@/components/ui/AppButton.vue';
import AppCard from '@/components/ui/AppCard.vue';
import AppDrawer from '@/components/ui/AppDrawer.vue';
import AppField from '@/components/ui/AppField.vue';
import EmptyState from '@/components/ui/EmptyState.vue';
import KpiGrid, { type KpiItem } from '@/components/ui/KpiGrid.vue';
import StatusBadge from '@/components/ui/StatusBadge.vue';
import { ApiError, apiFetch, errorMessage } from '@/lib/api';
import { confirmAction } from '@/lib/confirm';
import { useDirtyScope } from '@/lib/dirty';
import { toastError, toastInfo, toastSuccess } from '@/lib/toast';

const emit = defineEmits<{
  'health-updated': [health: HealthSummary];
}>();

interface ProviderSource {
  source_id: string;
  display_name: string;
  protocol: string;
  base_url: string;
  auth_mode: string;
  api_key_env?: string | null;
  api_key_hint?: string | null;
  secret_status?: string | null;
  proxy_mode: string;
  proxy_url?: string | null;
  allow_private_endpoint: boolean;
  allow_private_data: boolean;
  default_timeout_ms: number;
  custom_headers?: Record<string, string>;
  enabled: boolean;
}

interface ModelInstance {
  model_id: string;
  source_id: string;
  display_name: string;
  remote_model: string;
  capability: string;
  max_context_tokens: number;
  max_output_tokens: number;
  embedding_dimension: number;
  default_params?: Record<string, unknown>;
  enabled: boolean;
}

interface RoutingSlotRow {
  slot_key: string;
  binding_mode: string;
  model_id?: string | null;
  effective_model_id?: string | null;
  overrides?: Record<string, unknown>;
}

interface GlobalLimits {
  turn_timeout_ms: number;
  max_calls_per_turn: number;
  max_calls_per_run: number;
}

interface NetworkProxyConfig {
  default_proxy_mode: string;
  default_proxy_url: string;
  no_proxy: string;
  sidecar_forward_env: boolean;
  updated_by?: string;
}

interface ProvidersOverview {
  health?: HealthSummary;
  sources?: ProviderSource[];
  models?: ModelInstance[];
  routing?: RoutingSlotRow[];
  limits?: GlobalLimits;
  calls_used?: number;
  network?: NetworkProxyConfig;
}

interface TestResult {
  label: string;
  ok: boolean;
  status_code?: number;
  latency_ms?: number;
  proxy_used?: string;
  resolved_model?: string;
  error_code?: string;
  error_summary?: string;
}

const CORE_SLOTS = [
  { key: 'role.deliberate', label: 'Deliberate（思考与工具决策）' },
  { key: 'role.express', label: 'Express（人格化回复生成）' },
  { key: 'role.review', label: 'Review（回复质量与合规复核）' },
  { key: 'role.reflect', label: 'Reflect（记忆提炼与反思）' },
  { key: 'role.summarize', label: 'Summarize（摘要与通用文本）' },
] as const;

const AUX_SLOTS = [
  { key: 'aux.vision', label: 'Vision（图片理解）', caps: ['vision', 'omni'] },
  { key: 'aux.embedding', label: 'Embedding（记忆向量检索）', caps: ['embedding'] },
  { key: 'aux.rerank', label: 'Rerank（记忆重排）', caps: ['rerank'] },
  { key: 'aux.web_search', label: 'Web Search（自主网页搜索）', caps: ['web_search'] },
] as const;

const MEDIA_SLOTS = [
  { key: 'plugin.image_gen', label: 'Image Gen（绘图插件）', caps: ['image_gen'], inheritTarget: null },
  { key: 'media.omni', label: 'Media Omni（全模态统一入口）', caps: ['omni'], inheritTarget: null },
  { key: 'media.audio', label: 'Media Audio（语音理解）', caps: ['audio', 'omni'], inheritTarget: 'media.omni' },
  { key: 'media.video', label: 'Media Video（视频理解）', caps: ['video', 'omni'], inheritTarget: 'media.omni' },
] as const;

const SUBTASK_SLOTS = [
  { key: 'life.diary', label: '生活日记', inheritTarget: 'role.summarize' },
  { key: 'life.intentions', label: '每日意图', inheritTarget: 'role.summarize' },
  { key: 'life.meal_taste', label: '饮食偏好', inheritTarget: 'role.summarize' },
  { key: 'life.meal_parse', label: '餐食解析', inheritTarget: 'role.summarize' },
  { key: 'life.persona_evolve', label: '人格动态演进', inheritTarget: 'role.reflect' },
  { key: 'divination.interpret', label: '占卜解卦', inheritTarget: 'role.summarize' },
  { key: 'media.annotate', label: '媒体标注', inheritTarget: 'role.summarize' },
  { key: 'draw.scene_expand', label: '绘图场景扩写', inheritTarget: 'role.summarize' },
  { key: 'social_feed.draft', label: '动态草稿', inheritTarget: 'role.express' },
  { key: 'social_feed.review', label: '动态复核', inheritTarget: 'role.review' },
] as const;

const CAPABILITIES = [
  'chat',
  'vision',
  'embedding',
  'rerank',
  'web_search',
  'image_gen',
  'omni',
  'audio',
  'video',
] as const;

const loading = ref(false);
const savingSource = ref(false);
const savingModel = ref(false);
const savingRouting = ref(false);
const savingNetwork = ref(false);
const testingKey = ref<string | null>(null);

const health = ref<HealthSummary>({});
const sources = ref<ProviderSource[]>([]);
const models = ref<ModelInstance[]>([]);
const routingRows = ref<RoutingSlotRow[]>([]);
const latestTest = ref<TestResult | null>(null);
const modelTestResults = reactive<Record<string, TestResult>>({});

// Model filters
const filterSource = ref('');
const filterCap = ref('');

// Source Drawer
const sourceDrawerOpen = ref(false);
const editingSourceId = ref<string | null>(null);
const srcForm = reactive({
  source_id: '',
  display_name: '',
  protocol: 'openai_compatible',
  base_url: '',
  auth_mode: 'encrypted',
  api_key: '',
  api_key_hint: '',
  api_key_env: '',
  clear_api_key: false,
  proxy_mode: 'inherit',
  proxy_url: '',
  default_timeout_ms: 30000,
  allow_private_endpoint: false,
  allow_private_data: false,
  enabled: true,
  custom_headers: '{}',
});

// Model Drawer
const modelDrawerOpen = ref(false);
const editingModelId = ref<string | null>(null);
const modForm = reactive({
  model_id: '',
  source_id: '',
  display_name: '',
  remote_model: '',
  capability: 'chat',
  max_context_tokens: 0,
  max_output_tokens: 2048,
  embedding_dimension: 0,
  enabled: true,
  default_params: '{}',
});

// Routing Matrix draft
interface CoreSlotDraft {
  model_id: string;
  temperature: string;
  top_p: string;
  max_output_tokens: string;
  reasoning_effort: string;
  timeout_ms: string;
}

const coreDraft = reactive<Record<string, CoreSlotDraft>>({});
const auxDraft = reactive<Record<string, string>>({});
const mediaDraft = reactive<Record<string, string>>({});
const subtaskDraft = reactive<Record<string, { mode: string; model_id: string }>>({});

function coreEntry(key: string): CoreSlotDraft {
  const existing = coreDraft[key];
  if (existing) return existing;
  const created: CoreSlotDraft = {
    model_id: '',
    temperature: '',
    top_p: '',
    max_output_tokens: '',
    reasoning_effort: '',
    timeout_ms: '',
  };
  coreDraft[key] = created;
  return created;
}

function subtaskEntry(key: string): { mode: string; model_id: string } {
  const existing = subtaskDraft[key];
  if (existing) return existing;
  const created = { mode: 'inherit', model_id: '' };
  subtaskDraft[key] = created;
  return created;
}
const limitsDraft = reactive<GlobalLimits>({
  turn_timeout_ms: 60000,
  max_calls_per_turn: 12,
  max_calls_per_run: 0,
});
const callsUsed = ref(0);

// Network Proxy draft
const netDraft = reactive<NetworkProxyConfig>({
  default_proxy_mode: 'direct',
  default_proxy_url: '',
  no_proxy: '127.0.0.1,localhost,::1,host.docker.internal',
  sidecar_forward_env: true,
  updated_by: 'default',
});

const routingSnapshot = ref('');
const netSnapshot = ref('');
const routingDirty = ref(false);
const netDirty = ref(false);
const routingDirtyScope = useDirtyScope('providers-routing');
const netDirtyScope = useDirtyScope('providers-network');

function serializeRoutingState(): string {
  return JSON.stringify({
    core: coreDraft,
    aux: auxDraft,
    media: mediaDraft,
    sub: subtaskDraft,
    limits: limitsDraft,
  });
}

function serializeNetState(): string {
  return JSON.stringify({
    mode: netDraft.default_proxy_mode,
    url: netDraft.default_proxy_url,
    no_proxy: netDraft.no_proxy,
    fwd: netDraft.sidecar_forward_env,
  });
}

watch(
  [coreDraft, auxDraft, mediaDraft, subtaskDraft, limitsDraft],
  () => {
    if (!routingSnapshot.value) return;
    const isDirty = serializeRoutingState() !== routingSnapshot.value;
    routingDirty.value = isDirty;
    routingDirtyScope.setDirty(isDirty);
  },
  { deep: true },
);

watch(
  netDraft,
  () => {
    if (!netSnapshot.value) return;
    const isDirty = serializeNetState() !== netSnapshot.value;
    netDirty.value = isDirty;
    netDirtyScope.setDirty(isDirty);
  },
  { deep: true },
);

const healthKpis = computed<KpiItem[]>(() => {
  const h = health.value;
  const reasons = h.degraded_reasons?.length ? h.degraded_reasons.join(', ') : '无';
  return [
    {
      label: '模型池状态',
      value: h.providers_configured ? '已配置' : '待初始化',
      tone: h.providers_configured ? 'ok' : 'warn',
    },
    {
      label: '对话就绪',
      value: h.ready_for_chat ? '就绪' : '未就绪',
      tone: h.ready_for_chat ? 'ok' : 'warn',
    },
    {
      label: '运行健康',
      value: h.degraded ? '降级中' : '正常',
      tone: h.degraded ? 'err' : 'ok',
    },
    { label: 'Sources / Models', value: `${sources.value.length} / ${models.value.length}` },
    { label: 'Master Key', value: h.master_key_status ?? '-' },
    { label: '降级原因', value: reasons, tone: h.degraded ? 'err' : 'neutral' },
  ];
});

const filteredModels = computed(() =>
  models.value.filter((m) => {
    if (filterSource.value && m.source_id !== filterSource.value) return false;
    if (filterCap.value && m.capability !== filterCap.value) return false;
    return true;
  }),
);

function compatibleModels(caps: readonly string[]): ModelInstance[] {
  return models.value.filter((m) => caps.includes(m.capability));
}

function slotByKey(key: string): RoutingSlotRow | undefined {
  return routingRows.value.find((r) => r.slot_key === key);
}

function hydrateRoutingAndNetwork(ov: ProvidersOverview): void {
  const rows = ov.routing ?? [];
  routingRows.value = rows;
  for (const s of CORE_SLOTS) {
    const cur = rows.find((r) => r.slot_key === s.key);
    const ovMap = cur?.overrides ?? {};
    coreDraft[s.key] = {
      model_id: cur?.binding_mode === 'explicit' ? (cur.model_id ?? '') : '',
      temperature: ovMap.temperature !== undefined && ovMap.temperature !== null ? String(ovMap.temperature) : '',
      top_p: ovMap.top_p !== undefined && ovMap.top_p !== null ? String(ovMap.top_p) : '',
      max_output_tokens:
        ovMap.max_output_tokens !== undefined && ovMap.max_output_tokens !== null
          ? String(ovMap.max_output_tokens)
          : '',
      reasoning_effort: typeof ovMap.reasoning_effort === 'string' ? ovMap.reasoning_effort : '',
      timeout_ms: ovMap.timeout_ms !== undefined && ovMap.timeout_ms !== null ? String(ovMap.timeout_ms) : '',
    };
  }
  for (const s of AUX_SLOTS) {
    const cur = rows.find((r) => r.slot_key === s.key);
    auxDraft[s.key] = cur?.binding_mode === 'explicit' && cur.model_id ? cur.model_id : '__disabled__';
  }
  for (const s of MEDIA_SLOTS) {
    const cur = rows.find((r) => r.slot_key === s.key);
    let selected = s.inheritTarget ? '__inherit__' : '__disabled__';
    if (cur) {
      if (cur.binding_mode === 'explicit' && cur.model_id) selected = cur.model_id;
      else if (cur.binding_mode === 'inherit' && s.inheritTarget) selected = '__inherit__';
      else selected = '__disabled__';
    }
    mediaDraft[s.key] = selected;
  }
  for (const s of SUBTASK_SLOTS) {
    const cur = rows.find((r) => r.slot_key === s.key);
    subtaskDraft[s.key] = {
      mode: cur?.binding_mode ?? 'inherit',
      model_id: cur?.binding_mode === 'explicit' ? (cur.model_id ?? '') : '',
    };
  }
  const lim = ov.limits;
  limitsDraft.turn_timeout_ms = lim?.turn_timeout_ms ?? 60000;
  limitsDraft.max_calls_per_turn = lim?.max_calls_per_turn ?? 12;
  limitsDraft.max_calls_per_run = lim?.max_calls_per_run ?? 0;
  callsUsed.value = Number.isFinite(Number(ov.calls_used)) ? Number(ov.calls_used) : 0;

  const net = ov.network;
  netDraft.default_proxy_mode = net?.default_proxy_mode ?? 'direct';
  netDraft.default_proxy_url = net?.default_proxy_url ?? '';
  netDraft.no_proxy = net?.no_proxy ?? '127.0.0.1,localhost,::1,host.docker.internal';
  netDraft.sidecar_forward_env = net?.sidecar_forward_env !== false;
  netDraft.updated_by = net?.updated_by ?? 'default';

  routingSnapshot.value = serializeRoutingState();
  netSnapshot.value = serializeNetState();
  routingDirty.value = false;
  netDirty.value = false;
  routingDirtyScope.setDirty(false);
  netDirtyScope.setDirty(false);
}

function applyOverview(ov: ProvidersOverview): void {
  health.value = ov.health ?? {};
  sources.value = ov.sources ?? [];
  models.value = ov.models ?? [];
  hydrateRoutingAndNetwork(ov);
  if (ov.health) {
    emit('health-updated', ov.health);
  }
}

async function loadProviders(): Promise<void> {
  loading.value = true;
  try {
    const ov = await apiFetch<ProvidersOverview>('/api/admin/providers/overview');
    applyOverview(ov);
  } catch (err) {
    if (errorMessage(err) !== 'unauthorized') {
      toastError(`加载模型池失败：${errorMessage(err)}`);
    }
  } finally {
    loading.value = false;
  }
}

function openCreateSource(): void {
  editingSourceId.value = null;
  srcForm.source_id = '';
  srcForm.display_name = '';
  srcForm.protocol = 'openai_compatible';
  srcForm.base_url = '';
  srcForm.auth_mode = 'encrypted';
  srcForm.api_key = '';
  srcForm.api_key_hint = '';
  srcForm.api_key_env = '';
  srcForm.clear_api_key = false;
  srcForm.proxy_mode = 'inherit';
  srcForm.proxy_url = '';
  srcForm.default_timeout_ms = 30000;
  srcForm.allow_private_endpoint = false;
  srcForm.allow_private_data = false;
  srcForm.enabled = true;
  srcForm.custom_headers = '{}';
  sourceDrawerOpen.value = true;
}

function openEditSource(s: ProviderSource): void {
  editingSourceId.value = s.source_id;
  srcForm.source_id = s.source_id;
  srcForm.display_name = s.display_name;
  srcForm.protocol = s.protocol;
  srcForm.base_url = s.base_url;
  srcForm.auth_mode = s.auth_mode;
  srcForm.api_key = '';
  srcForm.api_key_hint = s.api_key_hint ?? '';
  srcForm.api_key_env = s.api_key_env ?? '';
  srcForm.clear_api_key = false;
  srcForm.proxy_mode = s.proxy_mode;
  srcForm.proxy_url = s.proxy_url ?? '';
  srcForm.default_timeout_ms = s.default_timeout_ms ?? 30000;
  srcForm.allow_private_endpoint = Boolean(s.allow_private_endpoint);
  srcForm.allow_private_data = Boolean(s.allow_private_data);
  srcForm.enabled = s.enabled !== false;
  srcForm.custom_headers = JSON.stringify(s.custom_headers ?? {}, null, 2);
  sourceDrawerOpen.value = true;
}

function buildSourcePayload(): Record<string, unknown> {
  let customHeaders: Record<string, unknown> = {};
  try {
    const parsed: unknown = JSON.parse(srcForm.custom_headers || '{}');
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
      throw new Error('custom_headers 必须是 JSON 对象');
    }
    customHeaders = parsed as Record<string, unknown>;
  } catch (e) {
    throw new Error(`自定义请求头 JSON 格式错误：${errorMessage(e)}`);
  }
  const rawKey = srcForm.api_key.trim();
  return {
    source_id: editingSourceId.value ?? srcForm.source_id.trim(),
    display_name: srcForm.display_name.trim(),
    protocol: srcForm.protocol,
    base_url: srcForm.base_url.trim(),
    auth_mode: srcForm.auth_mode,
    api_key_env: srcForm.auth_mode === 'env_ref' ? srcForm.api_key_env.trim() : null,
    api_key: srcForm.auth_mode === 'encrypted' && rawKey ? rawKey : null,
    clear_api_key: srcForm.auth_mode === 'encrypted' && editingSourceId.value ? srcForm.clear_api_key : false,
    proxy_mode: srcForm.proxy_mode,
    proxy_url: srcForm.proxy_mode === 'explicit' ? srcForm.proxy_url.trim() : null,
    allow_private_endpoint: srcForm.allow_private_endpoint,
    allow_private_data: srcForm.allow_private_data,
    default_timeout_ms: Number(srcForm.default_timeout_ms) || 30000,
    custom_headers: customHeaders,
    enabled: srcForm.enabled,
  };
}

async function saveSource(): Promise<void> {
  let body: Record<string, unknown>;
  try {
    body = buildSourcePayload();
  } catch (err) {
    toastError(errorMessage(err));
    return;
  }
  if (!body.source_id || !body.display_name || !body.base_url) {
    toastError('请填写 source_id、显示名称和 Base URL');
    return;
  }
  savingSource.value = true;
  try {
    if (editingSourceId.value) {
      await apiFetch(`/api/admin/providers/sources/${encodeURIComponent(editingSourceId.value)}`, {
        method: 'PUT',
        body: JSON.stringify(body),
      });
      toastSuccess(`Source ${String(body.source_id)} 已更新并热生效`);
    } else {
      await apiFetch('/api/admin/providers/sources', {
        method: 'POST',
        body: JSON.stringify(body),
      });
      toastSuccess(`Source ${String(body.source_id)} 已创建`);
    }
    sourceDrawerOpen.value = false;
    await loadProviders();
  } catch (err) {
    toastError(`保存 Source 失败：${errorMessage(err)}`);
  } finally {
    savingSource.value = false;
  }
}

async function deleteSource(s: ProviderSource): Promise<void> {
  const ok = await confirmAction({
    title: `删除 Source「${s.source_id}」？`,
    message: '删除后不可恢复。若其下仍挂靠 Model Instance，后端将拒绝删除并返回冲突提示。',
    confirmLabel: '确认删除',
    danger: true,
  });
  if (!ok) return;
  try {
    await apiFetch(`/api/admin/providers/sources/${encodeURIComponent(s.source_id)}`, { method: 'DELETE' });
    toastSuccess(`Source ${s.source_id} 已删除`);
    await loadProviders();
  } catch (err) {
    if (err instanceof ApiError && err.status === 409) {
      toastError(`无法删除 Source ${s.source_id}：其下仍挂靠 Model Instance，请先删除对应模型`);
    } else {
      toastError(`删除失败：${errorMessage(err)}`);
    }
  }
}

function openCreateModel(): void {
  editingModelId.value = null;
  modForm.model_id = '';
  modForm.source_id = sources.value[0]?.source_id ?? '';
  modForm.display_name = '';
  modForm.remote_model = '';
  modForm.capability = 'chat';
  modForm.max_context_tokens = 0;
  modForm.max_output_tokens = 2048;
  modForm.embedding_dimension = 0;
  modForm.enabled = true;
  modForm.default_params = '{}';
  modelDrawerOpen.value = true;
}

function openEditModel(m: ModelInstance): void {
  editingModelId.value = m.model_id;
  modForm.model_id = m.model_id;
  modForm.source_id = m.source_id;
  modForm.display_name = m.display_name;
  modForm.remote_model = m.remote_model;
  modForm.capability = m.capability;
  modForm.max_context_tokens = m.max_context_tokens ?? 0;
  modForm.max_output_tokens = m.max_output_tokens ?? 2048;
  modForm.embedding_dimension = m.embedding_dimension ?? 0;
  modForm.enabled = m.enabled !== false;
  modForm.default_params = JSON.stringify(m.default_params ?? {}, null, 2);
  modelDrawerOpen.value = true;
}

function buildModelPayload(): Record<string, unknown> {
  let defaultParams: Record<string, unknown> = {};
  try {
    const parsed: unknown = JSON.parse(modForm.default_params || '{}');
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
      throw new Error('default_params 必须是 JSON 对象');
    }
    defaultParams = parsed as Record<string, unknown>;
  } catch (e) {
    throw new Error(`默认参数 JSON 格式错误：${errorMessage(e)}`);
  }
  return {
    model_id: editingModelId.value ?? modForm.model_id.trim(),
    source_id: modForm.source_id.trim(),
    display_name: modForm.display_name.trim(),
    remote_model: modForm.remote_model.trim(),
    capability: modForm.capability,
    max_context_tokens: Number(modForm.max_context_tokens) || 0,
    max_output_tokens: Number(modForm.max_output_tokens) || 2048,
    embedding_dimension: Number(modForm.embedding_dimension) || 0,
    default_params: defaultParams,
    enabled: modForm.enabled,
  };
}

async function saveModel(): Promise<void> {
  let body: Record<string, unknown>;
  try {
    body = buildModelPayload();
  } catch (err) {
    toastError(errorMessage(err));
    return;
  }
  if (!body.model_id || !body.source_id || !body.display_name || !body.remote_model) {
    toastError('请填写 model_id、归属 Source、显示名称与远端模型名');
    return;
  }
  savingModel.value = true;
  try {
    if (editingModelId.value) {
      await apiFetch(`/api/admin/providers/models/${encodeURIComponent(editingModelId.value)}`, {
        method: 'PUT',
        body: JSON.stringify(body),
      });
      toastSuccess(`Model ${String(body.model_id)} 已更新并热生效`);
    } else {
      await apiFetch('/api/admin/providers/models', {
        method: 'POST',
        body: JSON.stringify(body),
      });
      toastSuccess(`Model ${String(body.model_id)} 已创建`);
    }
    modelDrawerOpen.value = false;
    await loadProviders();
  } catch (err) {
    toastError(`保存 Model 失败：${errorMessage(err)}`);
  } finally {
    savingModel.value = false;
  }
}

async function deleteModel(m: ModelInstance): Promise<void> {
  const ok = await confirmAction({
    title: `删除模型「${m.model_id}」？`,
    message: '删除后不可恢复。若仍被路由槽位引用，请先解除路由绑定。',
    confirmLabel: '确认删除',
    danger: true,
  });
  if (!ok) return;
  try {
    await apiFetch(`/api/admin/providers/models/${encodeURIComponent(m.model_id)}`, { method: 'DELETE' });
    toastSuccess(`Model ${m.model_id} 已删除`);
    await loadProviders();
  } catch (err) {
    if (err instanceof ApiError && err.status === 409) {
      toastError(`无法删除 Model ${m.model_id}：仍被路由槽位引用，请先解除路由绑定`);
    } else {
      toastError(`删除失败：${errorMessage(err)}`);
    }
  }
}

async function runProviderTest(
  key: string,
  label: string,
  payload: Record<string, unknown>,
  trackModelId?: string,
): Promise<void> {
  testingKey.value = key;
  toastInfo(`正在测试 ${label}...`);
  try {
    const res = await apiFetch<Omit<TestResult, 'label'>>('/api/admin/providers/test', {
      method: 'POST',
      body: JSON.stringify(payload),
    });
    const full: TestResult = { ...res, label };
    latestTest.value = full;
    if (trackModelId) {
      modelTestResults[trackModelId] = full;
    }
    if (res.ok) {
      toastSuccess(`${label} 连通正常 (${res.latency_ms ?? 0}ms)`);
    } else {
      toastError(`${label} 测试失败：${res.error_code ?? 'error'}`);
    }
  } catch (err) {
    toastError(`连通性测试异常：${errorMessage(err)}`);
  } finally {
    testingKey.value = null;
  }
}

async function testDraftSource(): Promise<void> {
  try {
    const draft = buildSourcePayload();
    if (!draft.source_id) draft.source_id = 'draft_source';
    if (!draft.display_name) draft.display_name = draft.source_id;
    await runProviderTest('draft-source', `草稿 Source (${String(draft.source_id)})`, {
      draft_source: draft,
    });
  } catch (err) {
    toastError(errorMessage(err));
  }
}

async function testDraftModel(): Promise<void> {
  try {
    const draftModel = buildModelPayload();
    if (!draftModel.model_id) draftModel.model_id = 'draft_model';
    if (!draftModel.display_name) draftModel.display_name = draftModel.model_id;
    await runProviderTest('draft-model', `草稿 Model (${String(draftModel.remote_model || draftModel.model_id)})`, {
      source_id: draftModel.source_id || null,
      draft_model: draftModel,
    });
  } catch (err) {
    toastError(errorMessage(err));
  }
}

async function saveRouting(): Promise<void> {
  const slots: Record<string, unknown>[] = [];
  const missingCore: string[] = [];

  for (const slot of CORE_SLOTS) {
    const draft = coreDraft[slot.key];
    const mid = draft?.model_id.trim() ?? '';
    if (!mid) {
      missingCore.push(slot.key);
      continue;
    }
    const prev = slotByKey(slot.key)?.overrides ?? {};
    const overrides: Record<string, unknown> = { ...prev };
    const setOptNum = (raw: string | undefined, field: string) => {
      const trimmed = (raw ?? '').trim();
      if (!trimmed) {
        delete overrides[field];
      } else {
        const n = Number(trimmed);
        if (Number.isFinite(n)) overrides[field] = n;
      }
    };
    setOptNum(draft?.temperature, 'temperature');
    setOptNum(draft?.top_p, 'top_p');
    setOptNum(draft?.max_output_tokens, 'max_output_tokens');
    setOptNum(draft?.timeout_ms, 'timeout_ms');
    if (draft?.reasoning_effort) overrides.reasoning_effort = draft.reasoning_effort;
    else delete overrides.reasoning_effort;

    slots.push({
      slot_key: slot.key,
      binding_mode: 'explicit',
      model_id: mid,
      overrides,
    });
  }

  for (const slot of AUX_SLOTS) {
    const val = auxDraft[slot.key] ?? '__disabled__';
    if (val === '__disabled__' || !val) {
      slots.push({ slot_key: slot.key, binding_mode: 'disabled', model_id: null, overrides: {} });
    } else {
      slots.push({ slot_key: slot.key, binding_mode: 'explicit', model_id: val, overrides: {} });
    }
  }

  for (const slot of MEDIA_SLOTS) {
    const val = mediaDraft[slot.key] ?? '__disabled__';
    if (val === '__inherit__') {
      slots.push({ slot_key: slot.key, binding_mode: 'inherit', model_id: null, overrides: {} });
    } else if (val === '__disabled__' || !val) {
      slots.push({ slot_key: slot.key, binding_mode: 'disabled', model_id: null, overrides: {} });
    } else {
      slots.push({ slot_key: slot.key, binding_mode: 'explicit', model_id: val, overrides: {} });
    }
  }

  for (const slot of SUBTASK_SLOTS) {
    const st = subtaskDraft[slot.key] ?? { mode: 'inherit', model_id: '' };
    if (st.mode === 'explicit') {
      if (!st.model_id.trim()) {
        toastError(`子任务槽位 ${slot.key} 选择了“指定模型”，请先选定模型`);
        return;
      }
      slots.push({ slot_key: slot.key, binding_mode: 'explicit', model_id: st.model_id.trim(), overrides: {} });
    } else {
      slots.push({ slot_key: slot.key, binding_mode: st.mode, model_id: null, overrides: {} });
    }
  }

  savingRouting.value = true;
  try {
    const overview = await apiFetch<ProvidersOverview>('/api/admin/providers/routing', {
      method: 'PUT',
      body: JSON.stringify({
        slots,
        limits: {
          turn_timeout_ms: Number(limitsDraft.turn_timeout_ms) || 60000,
          max_calls_per_turn: Number(limitsDraft.max_calls_per_turn) || 12,
          max_calls_per_run: Number.isFinite(Number(limitsDraft.max_calls_per_run))
            ? Math.max(0, Math.trunc(Number(limitsDraft.max_calls_per_run)))
            : 0,
        },
      }),
    });
    applyOverview(overview);
    if (missingCore.length) {
      toastInfo(`路由已保存（注意：仍有核心角色未绑定: ${missingCore.join(', ')}）`);
    } else {
      toastSuccess('路由矩阵与全局限额已保存并原子热切生效');
    }
  } catch (err) {
    toastError(`保存路由失败：${errorMessage(err)}`);
  } finally {
    savingRouting.value = false;
  }
}

async function saveNetwork(): Promise<void> {
  savingNetwork.value = true;
  try {
    const body = {
      default_proxy_mode: netDraft.default_proxy_mode,
      default_proxy_url: netDraft.default_proxy_mode === 'explicit' ? netDraft.default_proxy_url.trim() : '',
      no_proxy: netDraft.no_proxy.trim(),
      sidecar_forward_env: netDraft.sidecar_forward_env,
    };
    await apiFetch('/api/admin/network', {
      method: 'PUT',
      body: JSON.stringify(body),
    });
    toastSuccess('全局出站代理已保存并热生效');
    await loadProviders();
  } catch (err) {
    toastError(`保存全局代理失败：${errorMessage(err)}`);
  } finally {
    savingNetwork.value = false;
  }
}

onMounted(() => {
  void loadProviders();
});
</script>

<template>
  <div>
    <div class="flex items-center justify-end gap-2 mb-4">
      <AppButton variant="secondary" size="sm" :loading="loading" @click="loadProviders">
        <RefreshCw class="h-3.5 w-3.5" />
        刷新模型池
      </AppButton>
    </div>

    <KpiGrid :items="healthKpis" />

    <!-- Latest Connectivity Test Banner -->
    <div
      v-if="latestTest"
      class="mb-4 rounded-xl border px-4 py-3 text-xs"
      :style="
        latestTest.ok
          ? { background: 'var(--ok-soft)', borderColor: 'var(--ok)' }
          : { background: 'var(--danger-soft)', borderColor: 'var(--danger)' }
      "
    >
      <div class="flex flex-wrap items-center gap-2.5">
        <StatusBadge :tone="latestTest.ok ? 'ok' : 'err'">
          {{ latestTest.ok ? '连通成功' : '连通失败' }}
        </StatusBadge>
        <strong class="text-sm">{{ latestTest.label }}</strong>
        <span>HTTP: <code class="inline-code">{{ latestTest.status_code ?? '-' }}</code></span>
        <span>延迟: <code class="inline-code">{{ latestTest.latency_ms ?? 0 }} ms</code></span>
        <span>代理: <code class="inline-code">{{ latestTest.proxy_used ?? 'direct' }}</code></span>
        <span v-if="latestTest.resolved_model">
          模型: <code class="inline-code">{{ latestTest.resolved_model }}</code>
        </span>
      </div>
      <div v-if="!latestTest.ok" class="mt-1.5" style="color: var(--danger-text);">
        错误码：<code class="inline-code">{{ latestTest.error_code ?? 'error' }}</code> —
        {{ latestTest.error_summary ?? '请求失败' }}
      </div>
    </div>

    <!-- 1. Provider Sources -->
    <AppCard title="1. 服务商源（Provider Sources）" subtitle="密钥使用 Master Key AEAD 加密或环境变量引用，永不回显明文">
      <template #actions>
        <AppButton size="sm" @click="openCreateSource">
          <Plus class="h-3.5 w-3.5" />
          新建 Source
        </AppButton>
      </template>

      <div v-if="sources.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>source_id / 名称</th>
              <th>协议</th>
              <th>Base URL</th>
              <th>鉴权（脱敏）</th>
              <th>代理策略</th>
              <th>安全边界</th>
              <th>状态</th>
              <th>操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="s in sources" :key="s.source_id">
              <td>
                <code class="inline-code">{{ s.source_id }}</code>
                <div class="text-xs mt-0.5" style="color: var(--text-muted);">{{ s.display_name }}</div>
              </td>
              <td><code class="inline-code">{{ s.protocol }}</code></td>
              <td>
                <code class="inline-code break-all">{{ s.base_url }}</code>
                <div class="text-[11px] mt-0.5" style="color: var(--text-muted);">timeout: {{ s.default_timeout_ms }}ms</div>
              </td>
              <td>
                <div class="flex flex-wrap gap-1">
                  <StatusBadge v-if="s.auth_mode === 'env_ref'" tone="info">
                    env_ref: {{ s.api_key_env ?? '-' }}
                  </StatusBadge>
                  <StatusBadge v-else-if="s.auth_mode === 'encrypted'" tone="ok">
                    encrypted: {{ s.api_key_hint ?? '****' }}
                  </StatusBadge>
                  <StatusBadge v-else>none</StatusBadge>
                  <StatusBadge v-if="s.secret_status === 'key_unavailable'" tone="err">key_unavailable</StatusBadge>
                  <StatusBadge v-else-if="s.secret_status === 'env_missing'" tone="warn">env_missing</StatusBadge>
                </div>
              </td>
              <td>
                <StatusBadge :tone="s.proxy_mode === 'explicit' ? 'info' : 'neutral'">{{ s.proxy_mode }}</StatusBadge>
                <div v-if="s.proxy_mode === 'explicit'" class="text-[11px] mt-0.5 font-mono" style="color: var(--text-muted);">
                  {{ s.proxy_url ?? '-' }}
                </div>
              </td>
              <td>
                <div class="flex flex-wrap gap-1">
                  <StatusBadge :tone="s.allow_private_endpoint ? 'warn' : 'neutral'">
                    {{ s.allow_private_endpoint ? '允许内网端点' : '仅 HTTPS 公网' }}
                  </StatusBadge>
                  <StatusBadge :tone="s.allow_private_data ? 'ok' : 'neutral'">
                    {{ s.allow_private_data ? '允许私聊' : '禁私聊隐私' }}
                  </StatusBadge>
                </div>
              </td>
              <td>
                <StatusBadge :tone="s.enabled ? 'ok' : 'err'">{{ s.enabled ? '启用' : '停用' }}</StatusBadge>
              </td>
              <td>
                <div class="flex flex-wrap gap-1.5">
                  <AppButton variant="secondary" size="sm" @click="openEditSource(s)">编辑</AppButton>
                  <AppButton
                    variant="secondary"
                    size="sm"
                    :loading="testingKey === `src:${s.source_id}`"
                    @click="runProviderTest(`src:${s.source_id}`, `Source ${s.source_id}`, { source_id: s.source_id })"
                  >
                    <Zap class="h-3 w-3" />
                    测试
                  </AppButton>
                  <AppButton variant="danger" size="sm" @click="deleteSource(s)">删除</AppButton>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="尚未创建任何 Provider Source，点击右上角「新建 Source」开始配置。" />
    </AppCard>

    <!-- 2. Model Instances -->
    <AppCard title="2. 模型实例（Model Instances）" subtitle="按能力类型区分 chat / vision / embedding / rerank / 多模态模型">
      <template #actions>
        <select v-model="filterSource" class="admin-select !w-auto !py-1 !text-xs">
          <option value="">全部 Source</option>
          <option v-for="s in sources" :key="s.source_id" :value="s.source_id">
            {{ s.source_id }} ({{ s.display_name }})
          </option>
        </select>
        <select v-model="filterCap" class="admin-select !w-auto !py-1 !text-xs">
          <option value="">全部能力</option>
          <option v-for="cap in CAPABILITIES" :key="cap" :value="cap">{{ cap }}</option>
        </select>
        <AppButton size="sm" @click="openCreateModel">
          <Plus class="h-3.5 w-3.5" />
          新建 Model
        </AppButton>
      </template>

      <div v-if="filteredModels.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>model_id / 名称</th>
              <th>归属 Source</th>
              <th>远端模型名</th>
              <th>能力</th>
              <th>Token / 维度</th>
              <th>状态</th>
              <th>操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="m in filteredModels" :key="m.model_id">
              <td>
                <code class="inline-code">{{ m.model_id }}</code>
                <div class="text-xs mt-0.5" style="color: var(--text-muted);">{{ m.display_name }}</div>
                <div v-if="modelTestResults[m.model_id]" class="mt-1">
                  <StatusBadge :tone="modelTestResults[m.model_id]?.ok ? 'ok' : 'err'">
                    {{
                      modelTestResults[m.model_id]?.ok
                        ? `OK ${modelTestResults[m.model_id]?.status_code ?? 200} · ${modelTestResults[m.model_id]?.latency_ms ?? 0}ms`
                        : `FAIL ${modelTestResults[m.model_id]?.error_code ?? 'err'}`
                    }}
                  </StatusBadge>
                </div>
              </td>
              <td><code class="inline-code">{{ m.source_id }}</code></td>
              <td><code class="inline-code">{{ m.remote_model }}</code></td>
              <td><StatusBadge tone="info">{{ m.capability }}</StatusBadge></td>
              <td class="whitespace-nowrap text-xs">
                ctx: {{ m.max_context_tokens || 'auto' }} / out: {{ m.max_output_tokens }}
                <span v-if="m.embedding_dimension"> / dim: {{ m.embedding_dimension }}</span>
              </td>
              <td>
                <StatusBadge :tone="m.enabled ? 'ok' : 'err'">{{ m.enabled ? '启用' : '停用' }}</StatusBadge>
              </td>
              <td>
                <div class="flex flex-wrap gap-1.5">
                  <AppButton variant="secondary" size="sm" @click="openEditModel(m)">编辑</AppButton>
                  <AppButton
                    variant="success"
                    size="sm"
                    :loading="testingKey === `mod:${m.model_id}`"
                    @click="
                      runProviderTest(
                        `mod:${m.model_id}`,
                        `Model ${m.model_id}`,
                        { source_id: m.source_id, model_id: m.model_id },
                        m.model_id,
                      )
                    "
                  >
                    <Zap class="h-3 w-3" />
                    测试连通性
                  </AppButton>
                  <AppButton variant="danger" size="sm" @click="deleteModel(m)">删除</AppButton>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无符合筛选条件的 Model Instance。" />
    </AppCard>

    <!-- 3. Routing Matrix -->
    <AppCard
      title="3. 路由槽位矩阵与全局调用限额"
      subtitle="保存后原子热切生效，无需重启服务"
      :dirty="routingDirty"
    >
      <template #actions>
        <AppButton size="sm" :loading="savingRouting" @click="saveRouting">保存路由与限额</AppButton>
      </template>

      <h4 class="text-xs font-semibold mb-2 mt-0" style="color: var(--accent-text);">
        A. 5 个核心认知角色（必填，仅匹配 chat 能力模型）
      </h4>
      <div class="admin-table-wrap mb-4">
        <table class="admin-table">
          <thead>
            <tr>
              <th>槽位</th>
              <th>绑定模型（chat）</th>
              <th>槽位参数覆盖（可选）</th>
              <th>当前生效</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="slot in CORE_SLOTS" :key="slot.key">
              <td>
                <code class="inline-code">{{ slot.key }}</code>
                <div class="text-[11px] mt-0.5" style="color: var(--text-muted);">{{ slot.label }}</div>
              </td>
              <td class="min-w-[200px]">
                <select v-model="coreEntry(slot.key).model_id" class="admin-select">
                  <option value="">（请选择 chat 模型）</option>
                  <option v-for="m in compatibleModels(['chat'])" :key="m.model_id" :value="m.model_id">
                    {{ m.model_id }} · {{ m.display_name }} ({{ m.remote_model }})
                  </option>
                </select>
              </td>
              <td>
                <div class="grid grid-cols-2 md:grid-cols-5 gap-1.5">
                  <input
                    v-model="coreEntry(slot.key).temperature"
                    type="number"
                    step="0.05"
                    min="0"
                    max="2"
                    class="admin-input !py-1 !text-xs"
                    placeholder="temp (0..2)"
                    title="temperature"
                  />
                  <input
                    v-model="coreEntry(slot.key).top_p"
                    type="number"
                    step="0.05"
                    min="0"
                    max="1"
                    class="admin-input !py-1 !text-xs"
                    placeholder="top_p (0..1)"
                    title="top_p"
                  />
                  <input
                    v-model="coreEntry(slot.key).max_output_tokens"
                    type="number"
                    min="1"
                    max="65536"
                    class="admin-input !py-1 !text-xs"
                    placeholder="max_out"
                    title="max_output_tokens"
                  />
                  <select
                    v-model="coreEntry(slot.key).reasoning_effort"
                    class="admin-select !py-1 !text-xs"
                    title="reasoning_effort"
                  >
                    <option value="">reasoning: 默认</option>
                    <option value="low">low</option>
                    <option value="medium">medium</option>
                    <option value="high">high</option>
                  </select>
                  <input
                    v-model="coreEntry(slot.key).timeout_ms"
                    type="number"
                    min="1000"
                    max="900000"
                    class="admin-input !py-1 !text-xs"
                    placeholder="timeout ms"
                    title="timeout_ms"
                  />
                </div>
              </td>
              <td>
                <StatusBadge :tone="slotByKey(slot.key)?.effective_model_id ? 'ok' : 'warn'">
                  {{ slotByKey(slot.key)?.effective_model_id ?? '未绑定' }}
                </StatusBadge>
              </td>
            </tr>
          </tbody>
        </table>
      </div>

      <h4 class="text-xs font-semibold mb-2" style="color: var(--accent-text);">
        B. 4 项核心辅助能力（可选：显式绑定或关闭）
      </h4>
      <div class="admin-table-wrap mb-4">
        <table class="admin-table">
          <thead>
            <tr>
              <th>槽位</th>
              <th>允许能力</th>
              <th>绑定模型</th>
              <th>当前生效</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="slot in AUX_SLOTS" :key="slot.key">
              <td>
                <code class="inline-code">{{ slot.key }}</code>
                <div class="text-[11px] mt-0.5" style="color: var(--text-muted);">{{ slot.label }}</div>
              </td>
              <td><code class="inline-code">{{ slot.caps.join(' / ') }}</code></td>
              <td class="min-w-[220px]">
                <select v-model="auxDraft[slot.key]" class="admin-select">
                  <option value="__disabled__">[关闭 / disabled]</option>
                  <option v-for="m in compatibleModels(slot.caps)" :key="m.model_id" :value="m.model_id">
                    {{ m.model_id }} · {{ m.display_name }} ({{ m.remote_model }})
                  </option>
                </select>
              </td>
              <td>
                <StatusBadge :tone="slotByKey(slot.key)?.effective_model_id ? 'ok' : 'neutral'">
                  {{ slotByKey(slot.key)?.effective_model_id ?? '已关闭' }}
                </StatusBadge>
              </td>
            </tr>
          </tbody>
        </table>
      </div>

      <h4 class="text-xs font-semibold mb-2" style="color: var(--accent-text);">
        C. 插件多模态槽位（image_gen / media.omni / media.audio / media.video）
      </h4>
      <div class="admin-table-wrap mb-4">
        <table class="admin-table">
          <thead>
            <tr>
              <th>槽位</th>
              <th>允许能力</th>
              <th>绑定模式 / 模型</th>
              <th>当前生效</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="slot in MEDIA_SLOTS" :key="slot.key">
              <td>
                <code class="inline-code">{{ slot.key }}</code>
                <div class="text-[11px] mt-0.5" style="color: var(--text-muted);">{{ slot.label }}</div>
              </td>
              <td><code class="inline-code">{{ slot.caps.join(' / ') }}</code></td>
              <td class="min-w-[220px]">
                <select v-model="mediaDraft[slot.key]" class="admin-select">
                  <option v-if="slot.inheritTarget" value="__inherit__">[继承 {{ slot.inheritTarget }}]</option>
                  <option value="__disabled__">[关闭 / disabled]</option>
                  <option v-for="m in compatibleModels(slot.caps)" :key="m.model_id" :value="m.model_id">
                    {{ m.model_id }} · {{ m.display_name }} ({{ m.remote_model }})
                  </option>
                </select>
              </td>
              <td>
                <StatusBadge :tone="slotByKey(slot.key)?.effective_model_id ? 'ok' : 'neutral'">
                  {{ slotByKey(slot.key)?.effective_model_id ?? '未启用' }}
                </StatusBadge>
              </td>
            </tr>
          </tbody>
        </table>
      </div>

      <h4 class="text-xs font-semibold mb-2" style="color: var(--accent-text);">
        D. 插件与生活文本子任务（三态：继承默认 / 指定模型 / 显式关闭）
      </h4>
      <div class="admin-table-wrap mb-4">
        <table class="admin-table">
          <thead>
            <tr>
              <th>子任务槽位</th>
              <th>默认继承</th>
              <th>模式</th>
              <th>指定模型（仅 explicit 时）</th>
              <th>当前生效</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="slot in SUBTASK_SLOTS" :key="slot.key">
              <td>
                <code class="inline-code">{{ slot.key }}</code>
                <div class="text-[11px] mt-0.5" style="color: var(--text-muted);">{{ slot.label }}</div>
              </td>
              <td><code class="inline-code">{{ slot.inheritTarget }}</code></td>
              <td class="min-w-[170px]">
                <select v-model="subtaskEntry(slot.key).mode" class="admin-select">
                  <option value="inherit">继承默认 ({{ slot.inheritTarget }})</option>
                  <option value="explicit">指定模型</option>
                  <option value="disabled">显式关闭</option>
                </select>
              </td>
              <td class="min-w-[200px]">
                <select
                  v-model="subtaskEntry(slot.key).model_id"
                  class="admin-select"
                  :disabled="subtaskEntry(slot.key).mode !== 'explicit'"
                >
                  <option value="">（请选择 chat 模型）</option>
                  <option v-for="m in compatibleModels(['chat'])" :key="m.model_id" :value="m.model_id">
                    {{ m.model_id }} · {{ m.display_name }}
                  </option>
                </select>
              </td>
              <td>
                <StatusBadge
                  :tone="
                    subtaskDraft[slot.key]?.mode === 'disabled'
                      ? 'warn'
                      : slotByKey(slot.key)?.effective_model_id
                        ? 'ok'
                        : 'neutral'
                  "
                >
                  {{
                    subtaskDraft[slot.key]?.mode === 'disabled'
                      ? '显式关闭'
                      : slotByKey(slot.key)?.effective_model_id ?? '随继承'
                  }}
                </StatusBadge>
              </td>
            </tr>
          </tbody>
        </table>
      </div>

      <div class="flex flex-wrap items-center justify-between gap-2 mb-2">
        <h4 class="text-xs font-semibold" style="color: var(--accent-text);">全局调用限额（_limits）</h4>
        <StatusBadge
          :tone="limitsDraft.max_calls_per_run > 0 && callsUsed >= limitsDraft.max_calls_per_run ? 'err' : 'info'"
        >
          今日已调用: {{ callsUsed }}
          <template v-if="limitsDraft.max_calls_per_run > 0">
            / {{ limitsDraft.max_calls_per_run }}
          </template>
          <template v-else>（不限）</template>
        </StatusBadge>
      </div>
      <div class="grid grid-cols-1 sm:grid-cols-3 gap-3 mb-3">
        <AppField label="单回合超时（毫秒）" hint="1000..600000">
          <input v-model.number="limitsDraft.turn_timeout_ms" type="number" min="1000" max="600000" class="admin-input" />
        </AppField>
        <AppField label="单回合最大调用次数" hint="1..100">
          <input v-model.number="limitsDraft.max_calls_per_turn" type="number" min="1" max="100" class="admin-input" />
        </AppField>
        <AppField label="每日调用上限（0=不限）" hint="0=不限，1..1000000（按本地午夜归零）">
          <input v-model.number="limitsDraft.max_calls_per_run" type="number" min="0" max="1000000" class="admin-input" />
        </AppField>
      </div>
      <div class="flex justify-end">
        <AppButton :loading="savingRouting" @click="saveRouting">保存路由与限额</AppButton>
      </div>
    </AppCard>

    <!-- 4. Global Network Proxy -->
    <AppCard
      title="4. 全局出站网络代理（Global Network Proxy）"
      subtitle="影响所有选择 inherit 的 Provider Source 及可选 Python Sidecar 环境变量透传"
      :dirty="netDirty"
    >
      <template #actions>
        <StatusBadge>updated_by: {{ netDraft.updated_by ?? 'default' }}</StatusBadge>
      </template>

      <div class="grid grid-cols-1 sm:grid-cols-3 gap-3 mb-3">
        <AppField label="默认代理模式（default_proxy_mode）">
          <select v-model="netDraft.default_proxy_mode" class="admin-select">
            <option value="direct">direct（直连）</option>
            <option value="env">env（读取宿主 HTTP_PROXY/HTTPS_PROXY）</option>
            <option value="explicit">explicit（显式代理 URL）</option>
          </select>
        </AppField>
        <AppField
          v-if="netDraft.default_proxy_mode === 'explicit'"
          label="默认代理 URL"
          hint="http / https / socks5 / socks5h"
          span2
        >
          <input
            v-model="netDraft.default_proxy_url"
            class="admin-input"
            placeholder="http://127.0.0.1:7890 或 socks5h://127.0.0.1:1080"
          />
        </AppField>
        <AppField label="NO_PROXY 绕过列表" hint="逗号分隔" span2>
          <input v-model="netDraft.no_proxy" class="admin-input" />
        </AppField>
      </div>
      <div class="mb-3">
        <label class="admin-checkbox">
          <input v-model="netDraft.sidecar_forward_env" type="checkbox" />
          向 Python Sidecar 透传 HTTP_PROXY / HTTPS_PROXY / NO_PROXY（sidecar_forward_env）
        </label>
      </div>
      <AppButton :loading="savingNetwork" @click="saveNetwork">保存全局网络代理</AppButton>
    </AppCard>

    <!-- Source Slide-over Drawer -->
    <AppDrawer
      :open="sourceDrawerOpen"
      :title="editingSourceId ? `编辑 Provider Source：${editingSourceId}` : '新增 Provider Source'"
      subtitle="API Key 永不回显明文；编辑时留空保留现有加密密钥"
      @close="sourceDrawerOpen = false"
    >
      <div class="grid grid-cols-1 sm:grid-cols-2 gap-3 mb-3">
        <AppField label="source_id" hint="字母/数字/._-">
          <input
            v-model="srcForm.source_id"
            class="admin-input"
            :disabled="Boolean(editingSourceId)"
            placeholder="如 openai_main / local_ollama"
          />
        </AppField>
        <AppField label="显示名称（display_name）">
          <input v-model="srcForm.display_name" class="admin-input" placeholder="如 OpenAI 主源" />
        </AppField>
        <AppField label="协议类型（protocol）">
          <select v-model="srcForm.protocol" class="admin-select">
            <option value="openai_compatible">openai_compatible</option>
            <option value="gemini_compatible">gemini_compatible</option>
            <option value="rerank_http">rerank_http</option>
            <option value="search_deepseek">search_deepseek</option>
            <option value="minimax_image">minimax_image</option>
            <option value="openai_image">openai_image</option>
          </select>
        </AppField>
        <AppField label="默认超时（毫秒）" hint="1000..900000">
          <input v-model.number="srcForm.default_timeout_ms" type="number" min="1000" max="900000" class="admin-input" />
        </AppField>
        <AppField label="Base URL" hint="默认仅 https://，内网需勾选下方开关" span2>
          <input v-model="srcForm.base_url" class="admin-input" placeholder="https://api.openai.com/v1" />
        </AppField>
        <AppField label="鉴权方式（auth_mode）">
          <select v-model="srcForm.auth_mode" class="admin-select">
            <option value="encrypted">encrypted（数据库 AEAD 加密）</option>
            <option value="env_ref">env_ref（读取宿主环境变量）</option>
            <option value="none">none（无密钥，如本地推理）</option>
          </select>
        </AppField>
        <AppField v-if="srcForm.auth_mode === 'encrypted'" label="API Key" hint="永不回显明文">
          <input
            v-model="srcForm.api_key"
            type="password"
            autocomplete="new-password"
            class="admin-input"
            :placeholder="
              editingSourceId
                ? `留空保留当前密钥 (${srcForm.api_key_hint || '已存'})`
                : '输入 API Key（将使用 Master Key 加密存储）'
            "
          />
        </AppField>
        <AppField v-if="srcForm.auth_mode === 'env_ref'" label="环境变量名（api_key_env）">
          <input v-model="srcForm.api_key_env" class="admin-input" placeholder="如 OPENAI_API_KEY" />
        </AppField>
        <AppField label="代理覆盖（proxy_mode）">
          <select v-model="srcForm.proxy_mode" class="admin-select">
            <option value="inherit">inherit（继承全局代理）</option>
            <option value="direct">direct（直连）</option>
            <option value="env">env（跟随系统环境变量）</option>
            <option value="explicit">explicit（指定代理 URL）</option>
          </select>
        </AppField>
        <AppField v-if="srcForm.proxy_mode === 'explicit'" label="显式代理 URL" span2>
          <input
            v-model="srcForm.proxy_url"
            class="admin-input"
            placeholder="http://127.0.0.1:7890 或 socks5h://127.0.0.1:1080"
          />
        </AppField>
      </div>

      <div class="flex flex-wrap gap-2 mb-3">
        <label class="admin-checkbox">
          <input v-model="srcForm.allow_private_endpoint" type="checkbox" />
          允许内网/容器 http:// 端点
        </label>
        <label class="admin-checkbox">
          <input v-model="srcForm.allow_private_data" type="checkbox" />
          允许发送私聊隐私上下文
        </label>
        <label class="admin-checkbox">
          <input v-model="srcForm.enabled" type="checkbox" />
          启用（enabled）
        </label>
        <label v-if="editingSourceId && srcForm.auth_mode === 'encrypted'" class="admin-checkbox">
          <input v-model="srcForm.clear_api_key" type="checkbox" />
          清空已存密钥
        </label>
      </div>

      <AppField label="自定义请求头 JSON" hint='如 {"X-Title":"silian"}'>
        <textarea v-model="srcForm.custom_headers" class="admin-textarea" />
      </AppField>

      <template #footer>
        <AppButton variant="secondary" :loading="testingKey === 'draft-source'" @click="testDraftSource">
          <Zap class="h-3.5 w-3.5" />
          测试草稿连通性
        </AppButton>
        <AppButton variant="secondary" @click="sourceDrawerOpen = false">取消</AppButton>
        <AppButton :loading="savingSource" @click="saveSource">保存 Source</AppButton>
      </template>
    </AppDrawer>

    <!-- Model Slide-over Drawer -->
    <AppDrawer
      :open="modelDrawerOpen"
      :title="editingModelId ? `编辑 Model Instance：${editingModelId}` : '新增 Model Instance'"
      subtitle="挂靠在已创建的 Provider Source 下，可按能力类型绑定至路由矩阵"
      @close="modelDrawerOpen = false"
    >
      <div class="grid grid-cols-1 sm:grid-cols-2 gap-3 mb-3">
        <AppField label="model_id" hint="唯一标识">
          <input
            v-model="modForm.model_id"
            class="admin-input"
            :disabled="Boolean(editingModelId)"
            placeholder="如 gpt4o_chat / embed_small"
          />
        </AppField>
        <AppField label="归属 Source（source_id）">
          <select v-model="modForm.source_id" class="admin-select">
            <option v-if="!sources.length" value="">（请先创建 Provider Source）</option>
            <option v-for="s in sources" :key="s.source_id" :value="s.source_id">
              {{ s.source_id }} · {{ s.protocol }}
            </option>
          </select>
        </AppField>
        <AppField label="显示名称（display_name）">
          <input v-model="modForm.display_name" class="admin-input" placeholder="如 主对话模型" />
        </AppField>
        <AppField label="远端模型名（remote_model）">
          <input v-model="modForm.remote_model" class="admin-input" placeholder="如 gpt-4o / deepseek-chat" />
        </AppField>
        <AppField label="能力类型（capability）">
          <select v-model="modForm.capability" class="admin-select">
            <option v-for="cap in CAPABILITIES" :key="cap" :value="cap">{{ cap }}</option>
          </select>
        </AppField>
        <AppField label="最大上下文 Token" hint="0 = 自动">
          <input v-model.number="modForm.max_context_tokens" type="number" min="0" class="admin-input" />
        </AppField>
        <AppField label="最大输出 Token" hint="0..65536">
          <input v-model.number="modForm.max_output_tokens" type="number" min="0" max="65536" class="admin-input" />
        </AppField>
        <AppField label="向量维度（仅 embedding 必填）" hint="1..8192">
          <input v-model.number="modForm.embedding_dimension" type="number" min="0" max="8192" class="admin-input" />
        </AppField>
      </div>

      <div class="mb-3">
        <label class="admin-checkbox">
          <input v-model="modForm.enabled" type="checkbox" />
          启用（enabled）
        </label>
      </div>

      <AppField label="默认参数 JSON" hint='如 {"temperature":0.7}'>
        <textarea v-model="modForm.default_params" class="admin-textarea" />
      </AppField>

      <template #footer>
        <AppButton variant="secondary" :loading="testingKey === 'draft-model'" @click="testDraftModel">
          <Zap class="h-3.5 w-3.5" />
          测试草稿连通性
        </AppButton>
        <AppButton variant="secondary" @click="modelDrawerOpen = false">取消</AppButton>
        <AppButton :loading="savingModel" @click="saveModel">保存 Model</AppButton>
      </template>
    </AppDrawer>
  </div>
</template>
