<script setup lang="ts">
import { Eye, RefreshCw } from 'lucide-vue-next';
import { onMounted, reactive, ref, watch } from 'vue';
import AppButton from '@/components/ui/AppButton.vue';
import AppCard from '@/components/ui/AppCard.vue';
import AppField from '@/components/ui/AppField.vue';
import StatusBadge from '@/components/ui/StatusBadge.vue';
import { apiFetch, errorMessage, formatTs } from '@/lib/api';
import { useDirtyScope } from '@/lib/dirty';
import { toastError, toastSuccess } from '@/lib/toast';

interface SectionPayload {
  config?: Record<string, unknown>;
  locked?: Record<string, unknown>;
  updated_by?: string;
  updated_at?: number;
}

const loading = ref(false);
const savingKey = ref<string | null>(null);
const previewingSr = ref(false);

const metaText = reactive({
  memory: 'updated_by: -',
  onebot: 'updated_by: -',
  sr: 'updated_by: -',
  logging: 'updated_by: -',
  outbound: 'updated_by: -',
});

const obLocked = ref<Array<[string, string]>>([]);
const logLocked = ref<Array<[string, string]>>([]);
const omLocked = ref<Array<[string, string]>>([]);

// 1. Memory
const mem = reactive({
  auto_embed: true,
  summarize_split_by_day: true,
  decay_enabled: true,
  consolidation_enabled: true,
  agentic_memorize_enabled: true,
  auto_embed_interval_ms: 3000,
  auto_summarize_rounds: 20,
  hybrid_prefilter_k: 24,
  fts_candidate_limit: 128,
  vector_scan_limit: 4096,
  graph_candidate_limit: 32,
  recency_reserve: 2,
  mmr_lambda: 0.7,
  query_context_turns: 2,
  query_context_window_ms: 600000,
  summarize_idle_gap_ms: 10800000,
  embed_batch_size: 8,
  embed_min_interval_ms: 500,
  daily_decay_rate: 0.01,
  protect_importance_bp: 8000,
  archive_importance_bp: 2000,
  archive_min_age_days: 30,
  consolidation_min_age_days: 7,
  consolidation_max_importance_bp: 5000,
  consolidation_similarity: 0.72,
  consolidation_min_group: 3,
  agentic_recall_max_steps: 2,
});

// 2. OneBot
const ob = reactive({
  private_chat_enabled: true,
  group_require_mention: false,
  group_natural_join: false,
  group_cooldown_ms: 0,
  private_debounce_ms: 0,
  private_typing_extend_ms: 3500,
  private_max_wait_ms: 9000,
  group_batch_window_ms: 0,
  group_batch_max_messages: 6,
  group_followup_window_ms: 90000,
  group_density_window_ms: 300000,
  group_density_max_replies: 4,
  group_fatigue_halflife_ms: 300000,
});

// 3. Segmented Reply (moved from Overview)
const sr = reactive({
  enabled: false,
  only_llm_result: true,
  strip_trailing_periods: true,
  enable_private: true,
  enable_group: true,
  split_mode: 'punctuation',
  words_count_threshold: 150,
  max_segments: 5,
  split_words_text: '。,？,！,~,…',
  strip_trailing_chars: '',
  interval_method: 'log',
  log_base: 2.0,
  min_interval_ms: 600,
  max_interval_ms: 3500,
  log_jitter_ms: 500,
});
const srPreviewAud = ref('private');
const srPreviewText = ref('');
const srPreviewOut = ref('');

// 4. Logging
const log = reactive({
  level: 'info',
  wire_debug: false,
});

// 5. Outbound Media
const om = reactive({
  enabled: true,
  allow_remote_http_url: false,
  max_image_bytes: 10485760,
  max_audio_bytes: 10485760,
  max_segments_per_message: 8,
  allowed_remote_hosts_text: '',
});

const snaps = reactive({ mem: '', ob: '', sr: '', log: '', om: '' });
const dirty = reactive({ mem: false, ob: false, sr: false, log: false, om: false });
const memScope = useDirtyScope('rs-mem');
const obScope = useDirtyScope('rs-ob');
const srScope = useDirtyScope('rs-sr');
const logScope = useDirtyScope('rs-log');
const omScope = useDirtyScope('rs-om');

watch(mem, () => {
  if (!snaps.mem) return;
  dirty.mem = JSON.stringify(mem) !== snaps.mem;
  memScope.setDirty(dirty.mem);
}, { deep: true });

watch(ob, () => {
  if (!snaps.ob) return;
  dirty.ob = JSON.stringify(ob) !== snaps.ob;
  obScope.setDirty(dirty.ob);
}, { deep: true });

watch(sr, () => {
  if (!snaps.sr) return;
  dirty.sr = JSON.stringify(sr) !== snaps.sr;
  srScope.setDirty(dirty.sr);
}, { deep: true });

watch(log, () => {
  if (!snaps.log) return;
  dirty.log = JSON.stringify(log) !== snaps.log;
  logScope.setDirty(dirty.log);
}, { deep: true });

watch(om, () => {
  if (!snaps.om) return;
  dirty.om = JSON.stringify(om) !== snaps.om;
  omScope.setDirty(dirty.om);
}, { deep: true });

function formatMeta(sec?: SectionPayload): string {
  if (!sec) return 'updated_by: -';
  return `updated_by: ${sec.updated_by ?? '-'} · ${sec.updated_at ? formatTs(sec.updated_at) : '-'}`;
}

function fillMemory(sec?: SectionPayload): void {
  const c = sec?.config ?? {};
  metaText.memory = formatMeta(sec);
  mem.auto_embed = Boolean(c.auto_embed);
  mem.summarize_split_by_day = Boolean(c.summarize_split_by_day);
  mem.decay_enabled = Boolean(c.decay_enabled);
  mem.consolidation_enabled = Boolean(c.consolidation_enabled);
  mem.agentic_memorize_enabled = Boolean(c.agentic_memorize_enabled);
  mem.auto_embed_interval_ms = Number(c.auto_embed_interval_ms ?? 3000);
  mem.auto_summarize_rounds = Number(c.auto_summarize_rounds ?? 20);
  mem.hybrid_prefilter_k = Number(c.hybrid_prefilter_k ?? 24);
  mem.fts_candidate_limit = Number(c.fts_candidate_limit ?? 128);
  mem.vector_scan_limit = Number(c.vector_scan_limit ?? 4096);
  mem.graph_candidate_limit = Number(c.graph_candidate_limit ?? 32);
  mem.recency_reserve = Number(c.recency_reserve ?? 2);
  mem.mmr_lambda = Number(c.mmr_lambda ?? 0.7);
  mem.query_context_turns = Number(c.query_context_turns ?? 2);
  mem.query_context_window_ms = Number(c.query_context_window_ms ?? 600000);
  mem.summarize_idle_gap_ms = Number(c.summarize_idle_gap_ms ?? 10800000);
  mem.embed_batch_size = Number(c.embed_batch_size ?? 8);
  mem.embed_min_interval_ms = Number(c.embed_min_interval_ms ?? 500);
  mem.daily_decay_rate = Number(c.daily_decay_rate ?? 0.01);
  mem.protect_importance_bp = Number(c.protect_importance_bp ?? 8000);
  mem.archive_importance_bp = Number(c.archive_importance_bp ?? 2000);
  mem.archive_min_age_days = Number(c.archive_min_age_days ?? 30);
  mem.consolidation_min_age_days = Number(c.consolidation_min_age_days ?? 7);
  mem.consolidation_max_importance_bp = Number(c.consolidation_max_importance_bp ?? 5000);
  mem.consolidation_similarity = Number(c.consolidation_similarity ?? 0.72);
  mem.consolidation_min_group = Number(c.consolidation_min_group ?? 3);
  mem.agentic_recall_max_steps = Number(c.agentic_recall_max_steps ?? 2);
  snaps.mem = JSON.stringify(mem);
  dirty.mem = false;
  memScope.setDirty(false);
}

function fillOneBot(sec?: SectionPayload): void {
  const c = sec?.config ?? {};
  const l = sec?.locked ?? {};
  metaText.onebot = formatMeta(sec);
  ob.private_chat_enabled = c.private_chat_enabled !== false;
  ob.group_require_mention = Boolean(c.group_require_mention);
  ob.group_natural_join = Boolean(c.group_natural_join);
  ob.group_cooldown_ms = Number(c.group_cooldown_ms ?? 0);
  ob.private_debounce_ms = Number(c.private_debounce_ms ?? 0);
  ob.private_typing_extend_ms = Number(c.private_typing_extend_ms ?? 3500);
  ob.private_max_wait_ms = Number(c.private_max_wait_ms ?? 9000);
  ob.group_batch_window_ms = Number(c.group_batch_window_ms ?? 0);
  ob.group_batch_max_messages = Number(c.group_batch_max_messages ?? 6);
  ob.group_followup_window_ms = Number(c.group_followup_window_ms ?? 90000);
  ob.group_density_window_ms = Number(c.group_density_window_ms ?? 300000);
  ob.group_density_max_replies = Number(c.group_density_max_replies ?? 4);
  ob.group_fatigue_halflife_ms = Number(c.group_fatigue_halflife_ms ?? 300000);
  obLocked.value = [
    ['instance', String(l.instance ?? '-')],
    ['listen', String(l.listen ?? '-')],
    ['path', String(l.path ?? '-')],
    ['self_id', String(l.self_id ?? '-')],
    ['token_env', String(l.token_env ?? '-')],
    ['owner_ids', Array.isArray(l.owner_ids) && l.owner_ids.length ? l.owner_ids.join(', ') : '(空)'],
    ['client_role', String(l.client_role ?? '-')],
    ['action_timeout_ms', String(l.action_timeout_ms ?? '-')],
    ['max_pending_frames', String(l.max_pending_frames ?? '-')],
    ['max_frame_bytes', String(l.max_frame_bytes ?? '-')],
  ];
  snaps.ob = JSON.stringify(ob);
  dirty.ob = false;
  obScope.setDirty(false);
}

function fillSegmentedReply(res: { config?: Record<string, unknown>; updated_by?: string }): void {
  const c = res.config ?? {};
  metaText.sr = `updated_by: ${res.updated_by ?? 'default'}`;
  sr.enabled = Boolean(c.enabled);
  sr.only_llm_result = c.only_llm_result !== false;
  sr.strip_trailing_periods = c.strip_trailing_periods !== false;
  sr.enable_private = c.enable_private !== false;
  sr.enable_group = c.enable_group !== false;
  sr.split_mode = typeof c.split_mode === 'string' ? c.split_mode : 'punctuation';
  sr.words_count_threshold = Number(c.words_count_threshold ?? 150);
  sr.max_segments = Number(c.max_segments ?? 5);
  sr.split_words_text = Array.isArray(c.split_words)
    ? c.split_words.map((x) => String(x)).join(',')
    : '。,？,！,~,…';
  sr.strip_trailing_chars = typeof c.strip_trailing_chars === 'string' ? c.strip_trailing_chars : '';
  sr.interval_method = typeof c.interval_method === 'string' ? c.interval_method : 'log';
  sr.log_base = Number(c.log_base ?? 2.0);
  sr.min_interval_ms = Number(c.min_interval_ms ?? 600);
  sr.max_interval_ms = Number(c.max_interval_ms ?? 3500);
  sr.log_jitter_ms = Number(c.log_jitter_ms ?? 500);
  snaps.sr = JSON.stringify(sr);
  dirty.sr = false;
  srScope.setDirty(false);
}

function fillLogging(sec?: SectionPayload): void {
  const c = sec?.config ?? {};
  const l = sec?.locked ?? {};
  metaText.logging = formatMeta(sec);
  log.level = String(c.level ?? 'info').toLowerCase();
  log.wire_debug = Boolean(c.wire_debug);
  logLocked.value = [
    ['dir', String(l.dir ?? '(仅 stderr)')],
    ['max_file_bytes', String(l.max_file_bytes ?? '-')],
    ['max_files', String(l.max_files ?? '-')],
  ];
  snaps.log = JSON.stringify(log);
  dirty.log = false;
  logScope.setDirty(false);
}

function fillOutboundMedia(sec?: SectionPayload): void {
  const c = sec?.config ?? {};
  const l = sec?.locked ?? {};
  metaText.outbound = formatMeta(sec);
  om.enabled = c.enabled !== false;
  om.allow_remote_http_url = Boolean(c.allow_remote_http_url);
  om.max_image_bytes = Number(c.max_image_bytes ?? 10485760);
  om.max_audio_bytes = Number(c.max_audio_bytes ?? 10485760);
  om.max_segments_per_message = Number(c.max_segments_per_message ?? 8);
  om.allowed_remote_hosts_text = Array.isArray(c.allowed_remote_hosts)
    ? c.allowed_remote_hosts.map((x) => String(x)).join(', ')
    : '';
  const roots =
    Array.isArray(l.allowed_outbound_roots) && l.allowed_outbound_roots.length
      ? l.allowed_outbound_roots.join(', ')
      : '(未配置)';
  omLocked.value = [['allowed_outbound_roots（启动锁定）', roots]];
  snaps.om = JSON.stringify(om);
  dirty.om = false;
  omScope.setDirty(false);
}

async function loadAll(): Promise<void> {
  loading.value = true;
  try {
    const [rs, srRes] = await Promise.all([
      apiFetch<{
        memory?: SectionPayload;
        onebot?: SectionPayload;
        logging?: SectionPayload;
        outbound_media?: SectionPayload;
      }>('/api/admin/runtime-settings'),
      apiFetch<{ config?: Record<string, unknown>; updated_by?: string }>('/api/admin/delivery/segmented-reply').catch(
        () => ({ config: {}, updated_by: 'default' }),
      ),
    ]);
    fillMemory(rs.memory);
    fillOneBot(rs.onebot);
    fillSegmentedReply(srRes);
    fillLogging(rs.logging);
    fillOutboundMedia(rs.outbound_media);
  } catch (err) {
    if (errorMessage(err) !== 'unauthorized') {
      toastError(`加载系统运行参数失败：${errorMessage(err)}`);
    }
  } finally {
    loading.value = false;
  }
}

function buildSegmentedReplyPayload(): Record<string, unknown> {
  const rawWords = sr.split_words_text
    .split(',')
    .map((s) => s.trim())
    .filter(Boolean);
  return {
    enabled: sr.enabled,
    only_llm_result: sr.only_llm_result,
    words_count_threshold: Number(sr.words_count_threshold) || 150,
    max_segments: Number(sr.max_segments) || 5,
    split_mode: sr.split_mode,
    split_words: rawWords.length ? rawWords : ['。', '？', '！', '~', '…'],
    strip_trailing_periods: sr.strip_trailing_periods,
    strip_trailing_chars: sr.strip_trailing_chars || '',
    interval_method: sr.interval_method,
    log_base: Number(sr.log_base) || 2.0,
    min_interval_ms: Number(sr.min_interval_ms) || 0,
    max_interval_ms: Number(sr.max_interval_ms) || 3500,
    log_jitter_ms: Number(sr.log_jitter_ms) || 0,
    enable_private: sr.enable_private,
    enable_group: sr.enable_group,
  };
}

async function saveMemory(): Promise<void> {
  savingKey.value = 'mem';
  try {
    const updated = await apiFetch<SectionPayload>('/api/admin/runtime-settings/memory', {
      method: 'PUT',
      body: JSON.stringify({ ...mem }),
    });
    fillMemory(updated);
    toastSuccess('[memory] 运行参数已落库并热生效');
  } catch (err) {
    toastError(`保存 [memory] 失败：${errorMessage(err)}`);
  } finally {
    savingKey.value = null;
  }
}

async function saveOneBot(): Promise<void> {
  savingKey.value = 'ob';
  try {
    const updated = await apiFetch<SectionPayload>('/api/admin/runtime-settings/onebot', {
      method: 'PUT',
      body: JSON.stringify({ ...ob }),
    });
    fillOneBot(updated);
    toastSuccess('[onebot] 行为参数已落库并热生效');
  } catch (err) {
    toastError(`保存 [onebot] 失败：${errorMessage(err)}`);
  } finally {
    savingKey.value = null;
  }
}

async function saveSegmentedReply(): Promise<void> {
  savingKey.value = 'sr';
  try {
    const res = await apiFetch<{ config?: Record<string, unknown>; updated_by?: string }>(
      '/api/admin/delivery/segmented-reply',
      { method: 'PUT', body: JSON.stringify(buildSegmentedReplyPayload()) },
    );
    fillSegmentedReply(res);
    toastSuccess('分段回复配置已保存并热生效');
  } catch (err) {
    toastError(`保存分段回复失败：${errorMessage(err)}`);
  } finally {
    savingKey.value = null;
  }
}

async function previewSegmentedReply(): Promise<void> {
  previewingSr.value = true;
  try {
    const text = srPreviewText.value || '今天天气真好。你要不要出门呀？我去买杯咖啡~';
    const r = await apiFetch('/api/admin/delivery/segmented-reply/preview', {
      method: 'POST',
      body: JSON.stringify({
        text,
        audience_kind: srPreviewAud.value,
        config: buildSegmentedReplyPayload(),
      }),
    });
    srPreviewOut.value = JSON.stringify(r, null, 2);
  } catch (err) {
    toastError(`预览失败：${errorMessage(err)}`);
  } finally {
    previewingSr.value = false;
  }
}

async function saveLogging(): Promise<void> {
  savingKey.value = 'log';
  try {
    const updated = await apiFetch<SectionPayload>('/api/admin/runtime-settings/logging', {
      method: 'PUT',
      body: JSON.stringify({ level: log.level, wire_debug: log.wire_debug }),
    });
    fillLogging(updated);
    toastSuccess('[logging] 日志级别已落库并热生效');
  } catch (err) {
    toastError(`保存 [logging] 失败：${errorMessage(err)}`);
  } finally {
    savingKey.value = null;
  }
}

async function saveOutboundMedia(): Promise<void> {
  savingKey.value = 'om';
  try {
    const hosts = om.allowed_remote_hosts_text
      .split(/[,，]/)
      .map((s) => s.trim())
      .filter(Boolean);
    const updated = await apiFetch<SectionPayload>('/api/admin/runtime-settings/outbound-media', {
      method: 'PUT',
      body: JSON.stringify({
        enabled: om.enabled,
        max_image_bytes: Number(om.max_image_bytes),
        max_audio_bytes: Number(om.max_audio_bytes),
        max_segments_per_message: Number(om.max_segments_per_message),
        allow_remote_http_url: om.allow_remote_http_url,
        allowed_remote_hosts: hosts,
      }),
    });
    fillOutboundMedia(updated);
    toastSuccess('[outbound_media] 出站策略已落库并热生效');
  } catch (err) {
    toastError(`保存 [outbound_media] 失败：${errorMessage(err)}`);
  } finally {
    savingKey.value = null;
  }
}

onMounted(() => {
  void loadAll();
});
</script>

<template>
  <div>
    <div class="flex justify-end mb-4">
      <AppButton variant="secondary" size="sm" :loading="loading" @click="loadAll">
        <RefreshCw class="h-3.5 w-3.5" />
        刷新全部参数
      </AppButton>
    </div>

    <!-- 1. Memory -->
    <AppCard
      title="1. 长期记忆引擎参数（[memory]）"
      subtitle="全量热生效，控制后台向量化、混合召回、遗忘衰减与语义整合"
      :dirty="dirty.mem"
    >
      <template #actions>
        <StatusBadge>{{ metaText.memory }}</StatusBadge>
      </template>

      <div class="flex flex-wrap gap-2 mb-3">
        <label class="admin-checkbox"><input v-model="mem.auto_embed" type="checkbox" /> 自动后台向量化（auto_embed）</label>
        <label class="admin-checkbox"><input v-model="mem.summarize_split_by_day" type="checkbox" /> 按自然日切分摘要窗口</label>
        <label class="admin-checkbox"><input v-model="mem.decay_enabled" type="checkbox" /> 启用遗忘衰减</label>
        <label class="admin-checkbox"><input v-model="mem.consolidation_enabled" type="checkbox" /> 启用同域语义整合</label>
        <label class="admin-checkbox"><input v-model="mem.agentic_memorize_enabled" type="checkbox" /> 启用自主记忆写入</label>
      </div>

      <div class="grid grid-cols-2 sm:grid-cols-3 lg:grid-cols-4 gap-3 mb-3">
        <AppField label="后台向量轮询间隔 (ms)" hint="500..60000">
          <input v-model.number="mem.auto_embed_interval_ms" type="number" class="admin-input" />
        </AppField>
        <AppField label="自动摘要触发轮数" hint="auto_summarize_rounds">
          <input v-model.number="mem.auto_summarize_rounds" type="number" class="admin-input" />
        </AppField>
        <AppField label="混合预筛 K" hint="4..64">
          <input v-model.number="mem.hybrid_prefilter_k" type="number" class="admin-input" />
        </AppField>
        <AppField label="FTS 候选上限" hint="16..512">
          <input v-model.number="mem.fts_candidate_limit" type="number" class="admin-input" />
        </AppField>
        <AppField label="向量扫描上限" hint="64..16384">
          <input v-model.number="mem.vector_scan_limit" type="number" class="admin-input" />
        </AppField>
        <AppField label="图谱候选上限" hint="0..128">
          <input v-model.number="mem.graph_candidate_limit" type="number" class="admin-input" />
        </AppField>
        <AppField label="近因保留条数" hint="0..8">
          <input v-model.number="mem.recency_reserve" type="number" class="admin-input" />
        </AppField>
        <AppField label="MMR 多样性系数" hint="0.3..1.0">
          <input v-model.number="mem.mmr_lambda" type="number" step="0.05" class="admin-input" />
        </AppField>
        <AppField label="查询上下文轮数" hint="0..4">
          <input v-model.number="mem.query_context_turns" type="number" class="admin-input" />
        </AppField>
        <AppField label="查询上下文窗口 (ms)" hint="0..3600000">
          <input v-model.number="mem.query_context_window_ms" type="number" class="admin-input" />
        </AppField>
        <AppField label="摘要空闲间隔 (ms)" hint="60000..86400000">
          <input v-model.number="mem.summarize_idle_gap_ms" type="number" class="admin-input" />
        </AppField>
        <AppField label="向量批大小" hint="1..32">
          <input v-model.number="mem.embed_batch_size" type="number" class="admin-input" />
        </AppField>
        <AppField label="向量最小间隔 (ms)" hint="0..30000">
          <input v-model.number="mem.embed_min_interval_ms" type="number" class="admin-input" />
        </AppField>
        <AppField label="每日衰减率" hint="0.0..0.2">
          <input v-model.number="mem.daily_decay_rate" type="number" step="0.005" class="admin-input" />
        </AppField>
        <AppField label="保护重要度阈值 (bp)" hint="0..10000">
          <input v-model.number="mem.protect_importance_bp" type="number" class="admin-input" />
        </AppField>
        <AppField label="归档重要度阈值 (bp)" hint="0..10000">
          <input v-model.number="mem.archive_importance_bp" type="number" class="admin-input" />
        </AppField>
        <AppField label="归档最小天数" hint="1..3650">
          <input v-model.number="mem.archive_min_age_days" type="number" class="admin-input" />
        </AppField>
        <AppField label="整合最小天数" hint="1..365">
          <input v-model.number="mem.consolidation_min_age_days" type="number" class="admin-input" />
        </AppField>
        <AppField label="整合最高重要度 (bp)" hint="0..10000">
          <input v-model.number="mem.consolidation_max_importance_bp" type="number" class="admin-input" />
        </AppField>
        <AppField label="整合相似度阈值" hint="0.5..0.98">
          <input v-model.number="mem.consolidation_similarity" type="number" step="0.02" class="admin-input" />
        </AppField>
        <AppField label="整合最小组大小" hint="2..16">
          <input v-model.number="mem.consolidation_min_group" type="number" class="admin-input" />
        </AppField>
        <AppField label="自主召回最大步数" hint="0..4">
          <input v-model.number="mem.agentic_recall_max_steps" type="number" class="admin-input" />
        </AppField>
      </div>

      <AppButton :loading="savingKey === 'mem'" @click="saveMemory">保存 [memory] 参数</AppButton>
    </AppCard>

    <!-- 2. OneBot -->
    <AppCard
      title="2. OneBot 对话合批与群行为参数（[onebot]）"
      subtitle="控制防抖合批、群密度与疲劳半衰期；连接与鉴权项启动锁定"
      :dirty="dirty.ob"
    >
      <template #actions>
        <StatusBadge>{{ metaText.onebot }}</StatusBadge>
      </template>

      <div class="flex flex-wrap gap-2 mb-3">
        <label class="admin-checkbox"><input v-model="ob.private_chat_enabled" type="checkbox" /> 允许非 Owner 私聊</label>
        <label class="admin-checkbox"><input v-model="ob.group_require_mention" type="checkbox" /> 群聊默认仅 @ 触发</label>
        <label class="admin-checkbox"><input v-model="ob.group_natural_join" type="checkbox" /> 允许群聊克制自然接话</label>
      </div>

      <div class="grid grid-cols-2 sm:grid-cols-3 lg:grid-cols-5 gap-3 mb-3">
        <AppField label="群冷却时间 (ms)" hint="0..3600000">
          <input v-model.number="ob.group_cooldown_ms" type="number" class="admin-input" />
        </AppField>
        <AppField label="私聊防抖合批 (ms)" hint="0..5000">
          <input v-model.number="ob.private_debounce_ms" type="number" class="admin-input" />
        </AppField>
        <AppField label="输入态延长 (ms)" hint="0..6000">
          <input v-model.number="ob.private_typing_extend_ms" type="number" class="admin-input" />
        </AppField>
        <AppField label="私聊最大等待 (ms)" hint="<=15000">
          <input v-model.number="ob.private_max_wait_ms" type="number" class="admin-input" />
        </AppField>
        <AppField label="群聊合批窗口 (ms)" hint="0..5000">
          <input v-model.number="ob.group_batch_window_ms" type="number" class="admin-input" />
        </AppField>
        <AppField label="群聊合批最大消息数" hint="1..12">
          <input v-model.number="ob.group_batch_max_messages" type="number" class="admin-input" />
        </AppField>
        <AppField label="群聊追问窗口 (ms)" hint=">=0">
          <input v-model.number="ob.group_followup_window_ms" type="number" class="admin-input" />
        </AppField>
        <AppField label="群密度统计窗口 (ms)" hint=">0">
          <input v-model.number="ob.group_density_window_ms" type="number" class="admin-input" />
        </AppField>
        <AppField label="窗口内最大群回复数" hint="0..64">
          <input v-model.number="ob.group_density_max_replies" type="number" class="admin-input" />
        </AppField>
        <AppField label="群疲劳半衰期 (ms)" hint=">0">
          <input v-model.number="ob.group_fatigue_halflife_ms" type="number" class="admin-input" />
        </AppField>
      </div>

      <div class="mb-3">
        <AppButton :loading="savingKey === 'ob'" @click="saveOneBot">保存 [onebot] 行为参数</AppButton>
      </div>

      <div class="rounded-lg border p-3" style="background: var(--surface-elevated); border-color: var(--border);">
        <div class="text-xs mb-2" style="color: var(--text-muted);">
          启动锁定项（只读，修改需调整 <code class="inline-code">silian.toml</code> 并重启服务）：
        </div>
        <div class="flex flex-wrap gap-1.5">
          <StatusBadge v-for="[k, v] in obLocked" :key="k">{{ k }}: <code>{{ v }}</code></StatusBadge>
        </div>
      </div>
    </AppCard>

    <!-- 3. Segmented Reply (migrated from Overview) -->
    <AppCard
      title="3. 自动分段回复（Segmented Reply）热配置与实时预览"
      subtitle="将较长回复按标点或自定义词拆分为自然多气泡，并模拟打字节奏停顿"
      :dirty="dirty.sr"
    >
      <template #actions>
        <StatusBadge>{{ metaText.sr }}</StatusBadge>
      </template>

      <div class="flex flex-wrap gap-2 mb-3">
        <label class="admin-checkbox"><input v-model="sr.enabled" type="checkbox" /> 启用自动分段回复</label>
        <label class="admin-checkbox"><input v-model="sr.only_llm_result" type="checkbox" /> 仅限正常 LLM 回复</label>
        <label class="admin-checkbox"><input v-model="sr.strip_trailing_periods" type="checkbox" /> 清理句尾句号（。）</label>
        <label class="admin-checkbox"><input v-model="sr.enable_private" type="checkbox" /> 启用私聊</label>
        <label class="admin-checkbox"><input v-model="sr.enable_group" type="checkbox" /> 启用群聊</label>
      </div>

      <div class="grid grid-cols-2 sm:grid-cols-3 lg:grid-cols-5 gap-3 mb-3">
        <AppField label="切分模式（split_mode）">
          <select v-model="sr.split_mode" class="admin-select">
            <option value="punctuation">标点切分 (punctuation)</option>
            <option value="words">自定义词切分 (words)</option>
          </select>
        </AppField>
        <AppField label="长文阈值（字数）" hint="20..2000">
          <input v-model.number="sr.words_count_threshold" type="number" min="20" max="2000" class="admin-input" />
        </AppField>
        <AppField label="最大气泡数" hint="2..10">
          <input v-model.number="sr.max_segments" type="number" min="2" max="10" class="admin-input" />
        </AppField>
        <AppField label="分隔词（逗号分隔）" hint="Words 模式生效">
          <input v-model="sr.split_words_text" class="admin-input" />
        </AppField>
        <AppField label="附加清理段尾字符">
          <input v-model="sr.strip_trailing_chars" class="admin-input" placeholder="可选" />
        </AppField>

        <AppField label="片间停顿策略">
          <select v-model="sr.interval_method" class="admin-select">
            <option value="log">对数曲线 (log)</option>
            <option value="random">均匀随机 (random)</option>
          </select>
        </AppField>
        <AppField label="对数底数（log_base）" hint="1.2..10">
          <input v-model.number="sr.log_base" type="number" step="0.1" min="1.2" max="10" class="admin-input" />
        </AppField>
        <AppField label="最小延迟（毫秒）">
          <input v-model.number="sr.min_interval_ms" type="number" min="0" class="admin-input" />
        </AppField>
        <AppField label="最大延迟（毫秒）">
          <input v-model.number="sr.max_interval_ms" type="number" min="0" class="admin-input" />
        </AppField>
        <AppField label="Log 抖动（毫秒）">
          <input v-model.number="sr.log_jitter_ms" type="number" min="0" class="admin-input" />
        </AppField>
      </div>

      <div class="mb-4">
        <AppButton :loading="savingKey === 'sr'" @click="saveSegmentedReply">保存分段配置</AppButton>
      </div>

      <div class="rounded-lg border p-3.5" style="background: var(--surface-elevated); border-color: var(--border);">
        <div class="text-xs font-semibold mb-2">分段效果实时预览</div>
        <div class="flex flex-wrap gap-2 mb-2.5">
          <select v-model="srPreviewAud" class="admin-select !w-auto">
            <option value="private">private（私聊）</option>
            <option value="group">group（群聊）</option>
          </select>
          <input
            v-model="srPreviewText"
            class="admin-input flex-1 min-w-[220px]"
            placeholder="输入样例回复预览分段与延迟（如：今天天气真好。你要不要出门呀？我去买杯咖啡~）"
          />
          <AppButton variant="secondary" :loading="previewingSr" @click="previewSegmentedReply">
            <Eye class="h-3.5 w-3.5" />
            预览分段效果
          </AppButton>
        </div>
        <pre v-if="srPreviewOut" class="admin-pre max-h-[200px]">{{ srPreviewOut }}</pre>
      </div>
    </AppCard>

    <!-- 4. Logging -->
    <AppCard
      title="4. 结构化日志与 Wire Debug（[logging]）"
      subtitle="实时调整全局日志级别与脱敏 Wire Debug 落盘"
      :dirty="dirty.log"
    >
      <template #actions>
        <StatusBadge>{{ metaText.logging }}</StatusBadge>
      </template>

      <div class="flex flex-wrap items-end gap-3 mb-3">
        <AppField label="日志级别" class="min-w-[160px]">
          <select v-model="log.level" class="admin-select">
            <option value="trace">trace</option>
            <option value="debug">debug</option>
            <option value="info">info</option>
            <option value="warn">warn</option>
            <option value="error">error</option>
          </select>
        </AppField>
        <label class="admin-checkbox">
          <input v-model="log.wire_debug" type="checkbox" />
          启用模型 Wire Debug 日志（脱敏记录至 model-wire.jsonl）
        </label>
        <AppButton :loading="savingKey === 'log'" @click="saveLogging">保存 [logging] 参数</AppButton>
      </div>

      <div class="rounded-lg border p-3" style="background: var(--surface-elevated); border-color: var(--border);">
        <div class="text-xs mb-2" style="color: var(--text-muted);">启动锁定项（只读）：</div>
        <div class="flex flex-wrap gap-1.5">
          <StatusBadge v-for="[k, v] in logLocked" :key="k">{{ k }}: <code>{{ v }}</code></StatusBadge>
        </div>
      </div>
    </AppCard>

    <!-- 5. Outbound Media -->
    <AppCard
      title="5. 富媒体出站安全策略（[outbound_media]）"
      subtitle="限制单图/音频体积、分段数与远程域名白名单；本地允许目录启动锁定"
      :dirty="dirty.om"
    >
      <template #actions>
        <StatusBadge>{{ metaText.outbound }}</StatusBadge>
      </template>

      <div class="flex flex-wrap gap-2 mb-3">
        <label class="admin-checkbox"><input v-model="om.enabled" type="checkbox" /> 允许富媒体出站（enabled）</label>
        <label class="admin-checkbox"><input v-model="om.allow_remote_http_url" type="checkbox" /> 允许白名单远程 HTTP(S) URL</label>
      </div>

      <div class="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-3 mb-3">
        <AppField label="单图最大字节" hint="65536..20971520">
          <input v-model.number="om.max_image_bytes" type="number" class="admin-input" />
        </AppField>
        <AppField label="音频最大字节" hint="65536..20971520">
          <input v-model.number="om.max_audio_bytes" type="number" class="admin-input" />
        </AppField>
        <AppField label="单消息最大段数" hint="1..16">
          <input v-model.number="om.max_segments_per_message" type="number" min="1" max="16" class="admin-input" />
        </AppField>
        <AppField label="允许远程域名白名单" hint="逗号分隔">
          <input v-model="om.allowed_remote_hosts_text" class="admin-input" placeholder="如 cdn.example.com" />
        </AppField>
      </div>

      <div class="mb-3">
        <AppButton :loading="savingKey === 'om'" @click="saveOutboundMedia">保存 [outbound_media] 策略</AppButton>
      </div>

      <div class="rounded-lg border p-3" style="background: var(--surface-elevated); border-color: var(--border);">
        <div class="text-xs mb-2" style="color: var(--text-muted);">安全边界启动锁定项（严禁 WebUI 修改）：</div>
        <div class="flex flex-wrap gap-1.5">
          <StatusBadge v-for="[k, v] in omLocked" :key="k">{{ k }}: <code>{{ v }}</code></StatusBadge>
        </div>
      </div>
    </AppCard>
  </div>
</template>
