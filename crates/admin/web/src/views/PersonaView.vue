<script setup lang="ts">
import { Code2, FileSliders, RefreshCw, RotateCcw, Sparkles } from 'lucide-vue-next';
import { computed, onMounted, reactive, ref, watch } from 'vue';
import AppButton from '@/components/ui/AppButton.vue';
import AppCard from '@/components/ui/AppCard.vue';
import AppField from '@/components/ui/AppField.vue';
import EmptyState from '@/components/ui/EmptyState.vue';
import KpiGrid, { type KpiItem } from '@/components/ui/KpiGrid.vue';
import StatusBadge from '@/components/ui/StatusBadge.vue';
import { apiFetch, errorMessage, formatTs } from '@/lib/api';
import { confirmAction } from '@/lib/confirm';
import { useDirtyScope } from '@/lib/dirty';
import { toastError, toastInfo, toastSuccess } from '@/lib/toast';

interface WorldbookItem {
  id: string;
  entry?: {
    kind?: string;
    enabled?: boolean;
    content?: string;
  };
}

interface MoodPayload {
  projected_mood?: string;
  valence_bp?: number;
  arousal_bp?: number;
  stress_carry_bp?: number;
  last_event_tag?: string;
  updated_at_ms?: number;
  mood_guidance?: string;
  presence?: string;
  sleep_phase?: string;
  energy_bp?: number;
  social_battery_bp?: number;
  hunger_bp?: number;
  stress_bp?: number;
}

interface LivingSelfVersion {
  version: number;
  parent_version: number;
  origin: string;
  summary?: string;
  diff?: unknown;
  evidence_refs?: unknown[];
  created_by?: string;
  created_at_ms?: number;
}

interface LivingSelfEvidence {
  evidence_id: string;
  source_kind: string;
  source_ref?: string;
  speaker_tier: string;
  speaker_person_id?: string;
  is_adversarial?: boolean;
  content: string;
  consumed_version?: number | null;
  created_at_ms?: number;
}

interface LivingSelfOverview {
  active_version?: number;
  last_auto_evolved_day?: string;
  updated_by?: string;
  updated_at_ms?: number;
  pinned_keys?: string[];
  state?: {
    preferences?: Record<string, string>;
    recent_focus?: string[];
    speech_nuances?: string[];
    self_notes?: string[];
  };
  versions?: LivingSelfVersion[];
  pending_evidence?: LivingSelfEvidence[];
  recent_evidence?: LivingSelfEvidence[];
}

const loading = ref(false);
const savingPersona = ref(false);
const previewing = ref(false);
const savingWb = ref(false);
const evolving = ref(false);
const savingPins = ref(false);
const savingLsManual = ref(false);
const rollingBack = ref<number | null>(null);

// Dual-mode Persona Profile editor (Structured Form <-> Raw JSON)
const personaMode = ref<'form' | 'json'>('form');
const personaRawBase = ref<Record<string, unknown>>({});
const personaJsonText = ref('{}');
const personaJsonErr = ref('');
const personaForm = reactive({
  persona_id: '',
  display_name: '',
  aliasesText: '',
  origin_version: 1,
  world_kind: '',
  worldline: '',
  continuity: '',
  silicon_nature: '',
  coreTraitsText: '',
  speechRulesText: '',
  originMemoriesText: '',
  negativeCanonText: '',
  dailyTextureText: '',
  voiceCuesText: '',
});

const personaSnapshot = ref('');
const personaDirty = ref(false);
const personaDirtyScope = useDirtyScope('persona-profile');

// Preview
const previewForm = reactive({
  audience_kind: 'private',
  presence: 'idle',
  local_hour: 14,
  familiarity: 1000,
  trust: 3000,
  warmth: 3000,
  tension: 0,
});
const previewOutput = ref('');

// Worldbook
const worldbook = ref<WorldbookItem[]>([]);
const wbForm = reactive({
  id: '',
  kind: 'character',
  evidence_ref: 'origin:manual',
  content: '',
});

// Mood & Living Self
const mood = ref<MoodPayload | null>(null);
const livingSelf = ref<LivingSelfOverview | null>(null);
const selectedPins = ref<Set<string>>(new Set());
const lsForm = reactive({
  prefsText: '',
  focusText: '',
  nuancesText: '',
  notesText: '',
  summary: '',
});

function linesToArray(raw: string): string[] {
  return raw
    .split(/\r?\n/)
    .map((s) => s.trim())
    .filter(Boolean);
}

function arrayToLines(val: unknown): string {
  if (!Array.isArray(val)) return '';
  return val.map((x) => String(x)).join('\n');
}

function hydratePersonaFormFromObj(obj: Record<string, unknown>): void {
  personaRawBase.value = JSON.parse(JSON.stringify(obj)) as Record<string, unknown>;
  personaForm.persona_id = typeof obj.persona_id === 'string' ? obj.persona_id : '';
  personaForm.display_name = typeof obj.display_name === 'string' ? obj.display_name : '';
  personaForm.aliasesText = Array.isArray(obj.aliases)
    ? obj.aliases.map((x) => String(x)).join(', ')
    : '';
  personaForm.origin_version = Number(obj.origin_version) || 1;
  personaForm.world_kind = typeof obj.world_kind === 'string' ? obj.world_kind : '';
  personaForm.worldline = typeof obj.worldline === 'string' ? obj.worldline : '';
  personaForm.continuity = typeof obj.continuity === 'string' ? obj.continuity : '';
  personaForm.silicon_nature = typeof obj.silicon_nature === 'string' ? obj.silicon_nature : '';
  personaForm.coreTraitsText = arrayToLines(obj.core_traits);
  personaForm.speechRulesText = arrayToLines(obj.speech_rules);
  personaForm.originMemoriesText = arrayToLines(obj.origin_memories);
  personaForm.negativeCanonText = arrayToLines(obj.negative_canon);
  personaForm.dailyTextureText = arrayToLines(obj.daily_texture);
  personaForm.voiceCuesText = arrayToLines(obj.voice_cues);
  personaJsonText.value = JSON.stringify(obj, null, 2);
  personaJsonErr.value = '';
}

function buildPersonaObjFromForm(): Record<string, unknown> {
  const base = JSON.parse(JSON.stringify(personaRawBase.value)) as Record<string, unknown>;
  return {
    ...base,
    persona_id: personaForm.persona_id.trim(),
    display_name: personaForm.display_name.trim(),
    aliases: personaForm.aliasesText
      .split(/[,，]/)
      .map((s) => s.trim())
      .filter(Boolean),
    origin_version: Number(personaForm.origin_version) || 1,
    world_kind: personaForm.world_kind.trim(),
    worldline: personaForm.worldline.trim(),
    continuity: personaForm.continuity.trim(),
    silicon_nature: personaForm.silicon_nature.trim(),
    core_traits: linesToArray(personaForm.coreTraitsText),
    speech_rules: linesToArray(personaForm.speechRulesText),
    origin_memories: linesToArray(personaForm.originMemoriesText),
    negative_canon: linesToArray(personaForm.negativeCanonText),
    daily_texture: linesToArray(personaForm.dailyTextureText),
    voice_cues: linesToArray(personaForm.voiceCuesText),
  };
}

function switchPersonaMode(next: 'form' | 'json'): void {
  if (next === personaMode.value) return;
  personaJsonErr.value = '';
  if (next === 'json') {
    const obj = buildPersonaObjFromForm();
    personaJsonText.value = JSON.stringify(obj, null, 2);
    personaMode.value = 'json';
  } else {
    try {
      const parsed: unknown = JSON.parse(personaJsonText.value || '{}');
      if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
        personaJsonErr.value = '人格配置 JSON 必须是对象';
        return;
      }
      hydratePersonaFormFromObj(parsed as Record<string, unknown>);
      personaMode.value = 'form';
    } catch (err) {
      personaJsonErr.value = `JSON 解析失败，无法切回表单：${errorMessage(err)}`;
    }
  }
}

watch(
  [personaForm, personaJsonText, personaMode],
  () => {
    if (!personaSnapshot.value) return;
    let current = '';
    if (personaMode.value === 'form') {
      current = JSON.stringify(buildPersonaObjFromForm());
    } else {
      try {
        current = JSON.stringify(JSON.parse(personaJsonText.value));
      } catch {
        current = personaJsonText.value;
      }
    }
    const dirty = current !== personaSnapshot.value;
    personaDirty.value = dirty;
    personaDirtyScope.setDirty(dirty);
  },
  { deep: true },
);

const moodKpis = computed<KpiItem[]>(() => {
  const m = mood.value;
  if (!m) return [];
  return [
    { label: '投影情绪 (mood)', value: m.projected_mood ?? '-', tone: 'info' },
    { label: '效价 (valence_bp)', value: m.valence_bp ?? 0 },
    { label: '唤醒 (arousal_bp)', value: m.arousal_bp ?? 0 },
    { label: '压力延续 (stress_carry_bp)', value: m.stress_carry_bp ?? 0 },
    { label: '最近事件标签', value: m.last_event_tag ?? 'init' },
    { label: '更新时间', value: formatTs(m.updated_at_ms) },
  ];
});

const moodPhysText = computed(() => {
  const m = mood.value;
  if (!m) return '';
  const parts: string[] = [];
  if (m.presence) parts.push(`在场: ${m.presence}`);
  if (m.sleep_phase) parts.push(`睡眠: ${m.sleep_phase}`);
  if (m.energy_bp !== undefined && m.energy_bp !== null) parts.push(`精力: ${m.energy_bp}`);
  if (m.social_battery_bp !== undefined && m.social_battery_bp !== null) parts.push(`社交: ${m.social_battery_bp}`);
  if (m.hunger_bp !== undefined && m.hunger_bp !== null) parts.push(`饥饿: ${m.hunger_bp}`);
  if (m.stress_bp !== undefined && m.stress_bp !== null) parts.push(`压力: ${m.stress_bp}`);
  return parts.join(' · ');
});

const availablePinKeys = computed(() => {
  const keys = new Set<string>(['recent_focus', 'speech_nuances', 'self_notes']);
  const prefs = livingSelf.value?.state?.preferences ?? {};
  for (const k of Object.keys(prefs)) {
    keys.add(`preferences.${k}`);
  }
  for (const pk of livingSelf.value?.pinned_keys ?? []) {
    if (pk) keys.add(pk);
  }
  return Array.from(keys).sort();
});

const combinedEvidence = computed<LivingSelfEvidence[]>(() => {
  const map = new Map<string, LivingSelfEvidence>();
  for (const item of livingSelf.value?.pending_evidence ?? []) {
    map.set(item.evidence_id, item);
  }
  for (const item of livingSelf.value?.recent_evidence ?? []) {
    if (!map.has(item.evidence_id)) map.set(item.evidence_id, item);
  }
  return Array.from(map.values()).sort((a, b) => (b.created_at_ms ?? 0) - (a.created_at_ms ?? 0));
});

function hydrateLivingSelfEditor(ov: LivingSelfOverview): void {
  livingSelf.value = ov;
  selectedPins.value = new Set(ov.pinned_keys ?? []);
  const st = ov.state ?? {};
  const prefs = st.preferences ?? {};
  lsForm.prefsText = Object.entries(prefs)
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([k, v]) => `${k} = ${v}`)
    .join('\n');
  lsForm.focusText = (st.recent_focus ?? []).join('\n');
  lsForm.nuancesText = (st.speech_nuances ?? []).join('\n');
  lsForm.notesText = (st.self_notes ?? []).join('\n');
  lsForm.summary = '';
}

async function loadAll(): Promise<void> {
  loading.value = true;
  try {
    const [p, wb, moodRes, lsRes] = await Promise.all([
      apiFetch<{ profile?: Record<string, unknown> }>('/api/admin/persona'),
      apiFetch<{ entries?: WorldbookItem[] }>('/api/admin/worldbook'),
      apiFetch<MoodPayload>('/api/admin/persona/mood').catch(() => null),
      apiFetch<LivingSelfOverview>('/api/admin/persona/living-self').catch(() => null),
    ]);
    const prof = p.profile ?? {};
    hydratePersonaFormFromObj(prof);
    personaSnapshot.value = JSON.stringify(buildPersonaObjFromForm());
    personaDirty.value = false;
    personaDirtyScope.setDirty(false);

    worldbook.value = wb.entries ?? [];
    if (moodRes) mood.value = moodRes;
    if (lsRes) hydrateLivingSelfEditor(lsRes);
  } catch (err) {
    if (errorMessage(err) !== 'unauthorized') {
      toastError(`加载人格设定失败：${errorMessage(err)}`);
    }
  } finally {
    loading.value = false;
  }
}

async function savePersona(): Promise<void> {
  personaJsonErr.value = '';
  let payloadText = '';
  if (personaMode.value === 'form') {
    payloadText = JSON.stringify(buildPersonaObjFromForm());
  } else {
    try {
      const parsed: unknown = JSON.parse(personaJsonText.value || '{}');
      if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
        personaJsonErr.value = '人格配置必须是 JSON 对象';
        return;
      }
      payloadText = JSON.stringify(parsed);
    } catch (err) {
      personaJsonErr.value = `JSON 格式错误：${errorMessage(err)}`;
      return;
    }
  }
  savingPersona.value = true;
  try {
    await apiFetch('/api/admin/persona', { method: 'PUT', body: payloadText });
    toastSuccess('人格设定已保存并生效');
    await loadAll();
  } catch (err) {
    toastError(`保存人格失败：${errorMessage(err)}`);
  } finally {
    savingPersona.value = false;
  }
}

async function previewPersona(): Promise<void> {
  previewing.value = true;
  try {
    const res = await apiFetch('/api/admin/persona/preview', {
      method: 'POST',
      body: JSON.stringify({
        audience_kind: previewForm.audience_kind,
        presence: previewForm.presence,
        local_hour: Number(previewForm.local_hour),
        familiarity: Number(previewForm.familiarity),
        trust: Number(previewForm.trust),
        warmth: Number(previewForm.warmth),
        tension: Number(previewForm.tension),
      }),
    });
    previewOutput.value = JSON.stringify(res, null, 2);
  } catch (err) {
    toastError(`预览失败：${errorMessage(err)}`);
  } finally {
    previewing.value = false;
  }
}

async function addWorldbook(): Promise<void> {
  if (!wbForm.id.trim() || !wbForm.content.trim()) {
    toastError('请填写条目 ID 与世界书内容');
    return;
  }
  savingWb.value = true;
  try {
    await apiFetch('/api/admin/worldbook', {
      method: 'POST',
      body: JSON.stringify({
        id: wbForm.id.trim(),
        kind: wbForm.kind,
        enabled: true,
        source: 'admin',
        evidence_refs: [wbForm.evidence_ref.trim() || 'origin:manual'],
        content: wbForm.content.trim(),
      }),
    });
    wbForm.id = '';
    wbForm.content = '';
    toastSuccess('世界书条目已保存');
    await loadAll();
  } catch (err) {
    toastError(`保存世界书失败：${errorMessage(err)}`);
  } finally {
    savingWb.value = false;
  }
}

async function toggleWorldbook(item: WorldbookItem): Promise<void> {
  try {
    await apiFetch(`/api/admin/worldbook/${encodeURIComponent(item.id)}`, {
      method: 'PATCH',
      body: JSON.stringify({ enabled: !item.entry?.enabled }),
    });
    toastSuccess('已更新世界书状态');
    await loadAll();
  } catch (err) {
    toastError(`更新失败：${errorMessage(err)}`);
  }
}

function togglePinKey(key: string): void {
  const next = new Set(selectedPins.value);
  if (next.has(key)) next.delete(key);
  else next.add(key);
  selectedPins.value = next;
}

async function savePins(): Promise<void> {
  savingPins.value = true;
  try {
    const pinnedKeys = Array.from(selectedPins.value).sort();
    const ov = await apiFetch<LivingSelfOverview>('/api/admin/persona/living-self/pins', {
      method: 'PUT',
      body: JSON.stringify({ pinned_keys: pinnedKeys }),
    });
    hydrateLivingSelfEditor(ov);
    toastSuccess(`已保存钉选保护（${pinnedKeys.length} 项）`);
  } catch (err) {
    toastError(`保存钉选失败：${errorMessage(err)}`);
  } finally {
    savingPins.value = false;
  }
}

function parsePreferencesText(raw: string): Record<string, string> {
  const text = raw.trim();
  if (!text) return {};
  if (text.startsWith('{')) {
    const parsed: unknown = JSON.parse(text);
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
      throw new Error('preferences JSON 必须为键值对象');
    }
    const out: Record<string, string> = {};
    for (const [k, v] of Object.entries(parsed as Record<string, unknown>)) {
      const ck = k.trim();
      const cv = String(v ?? '').trim();
      if (ck && cv) out[ck] = cv;
    }
    return out;
  }
  const out: Record<string, string> = {};
  for (const line of linesToArray(text)) {
    const eqIdx = line.indexOf('=');
    const colonIdx = line.indexOf(':');
    let sep = -1;
    if (eqIdx > 0 && (colonIdx < 0 || eqIdx < colonIdx)) sep = eqIdx;
    else if (colonIdx > 0) sep = colonIdx;
    if (sep <= 0) {
      throw new Error(`preferences 行格式应为 "key = value"：${line}`);
    }
    const k = line.slice(0, sep).trim();
    const v = line.slice(sep + 1).trim();
    if (k && v) out[k] = v;
  }
  return out;
}

async function saveManualLivingSelf(): Promise<void> {
  let preferences: Record<string, string>;
  try {
    preferences = parsePreferencesText(lsForm.prefsText);
  } catch (err) {
    toastError(errorMessage(err));
    return;
  }
  savingLsManual.value = true;
  try {
    const ov = await apiFetch<LivingSelfOverview>('/api/admin/persona/living-self', {
      method: 'PUT',
      body: JSON.stringify({
        state: {
          preferences,
          recent_focus: linesToArray(lsForm.focusText),
          speech_nuances: linesToArray(lsForm.nuancesText),
          self_notes: linesToArray(lsForm.notesText),
        },
        summary: lsForm.summary.trim(),
      }),
    });
    hydrateLivingSelfEditor(ov);
    toastSuccess(`已手动保存 Living Self（生成 v${ov.active_version ?? 0}）`);
  } catch (err) {
    toastError(`保存失败：${errorMessage(err)}`);
  } finally {
    savingLsManual.value = false;
  }
}

async function triggerEvolve(): Promise<void> {
  evolving.value = true;
  toastInfo('正在执行 Living Self 演进...');
  try {
    const res = await apiFetch<{
      evolved?: boolean;
      new_version?: number;
      applied_changes?: number;
      evidence_count?: number;
      skipped_reason?: string;
      blocked_reasons?: string[];
    }>('/api/admin/persona/living-self/evolve', {
      method: 'POST',
      body: JSON.stringify({}),
    });
    if (res.evolved) {
      toastSuccess(
        `演进完成：生成 v${res.new_version ?? 0}（应用 ${res.applied_changes ?? 0} 项，参考 ${res.evidence_count ?? 0} 条证据）`,
      );
    } else {
      const reason = res.skipped_reason ?? (res.blocked_reasons ?? []).join('；') ?? '无新增变更';
      toastInfo(`本次未生成新版本：${reason}`);
    }
    await loadAll();
  } catch (err) {
    toastError(`执行演进失败：${errorMessage(err)}`);
  } finally {
    evolving.value = false;
  }
}

async function rollbackVersion(ver: number): Promise<void> {
  const ok = await confirmAction({
    title: `回滚 Living Self 至 v${ver}？`,
    message: `将在不可变审计链末尾追加一条 origin=rollback 的新版本快照，恢复至 v${ver} 的状态。`,
    confirmLabel: '确认回滚',
    danger: true,
  });
  if (!ok) return;
  rollingBack.value = ver;
  try {
    const ov = await apiFetch<LivingSelfOverview>('/api/admin/persona/living-self/rollback', {
      method: 'POST',
      body: JSON.stringify({ target_version: ver }),
    });
    hydrateLivingSelfEditor(ov);
    toastSuccess(`已回滚至 v${ver}（审计链新增 v${ov.active_version ?? 0}）`);
  } catch (err) {
    toastError(`回滚失败：${errorMessage(err)}`);
  } finally {
    rollingBack.value = null;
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
        刷新全部人格数据
      </AppButton>
    </div>

    <!-- 1. Persona Profile (Dual-mode Form + JSON) -->
    <AppCard
      title="当前人格档案（结构化表单 / 原始 JSON 双模式）"
      subtitle="结构化表单保留所有嵌套风格字段；编辑复杂情绪/关系映射时可切换原始 JSON"
      :dirty="personaDirty"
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
              personaMode === 'form'
                ? { background: 'var(--accent)', color: '#ffffff' }
                : { background: 'transparent', color: 'var(--text-secondary)' }
            "
            @click="switchPersonaMode('form')"
          >
            <FileSliders class="h-3.5 w-3.5" />
            结构化表单
          </button>
          <button
            type="button"
            class="inline-flex items-center gap-1 rounded-md px-2.5 py-1 text-xs font-medium cursor-pointer"
            :style="
              personaMode === 'json'
                ? { background: 'var(--accent)', color: '#ffffff' }
                : { background: 'transparent', color: 'var(--text-secondary)' }
            "
            @click="switchPersonaMode('json')"
          >
            <Code2 class="h-3.5 w-3.5" />
            原始 JSON
          </button>
        </div>
        <AppButton size="sm" :loading="savingPersona" @click="savePersona">保存人格配置</AppButton>
      </template>

      <div
        v-if="personaJsonErr"
        class="mb-3 rounded-lg border px-3 py-2 text-xs"
        style="background: var(--danger-soft); border-color: var(--danger); color: var(--danger-text);"
      >
        {{ personaJsonErr }}
      </div>

      <div v-if="personaMode === 'form'" class="flex flex-col gap-3">
        <div class="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-3">
          <AppField label="人格 ID（persona_id）">
            <input v-model="personaForm.persona_id" class="admin-input" />
          </AppField>
          <AppField label="显示名称（display_name）">
            <input v-model="personaForm.display_name" class="admin-input" />
          </AppField>
          <AppField label="世界类型（world_kind）">
            <input v-model="personaForm.world_kind" class="admin-input" />
          </AppField>
          <AppField label="起源版本（origin_version）">
            <input v-model.number="personaForm.origin_version" type="number" min="1" class="admin-input" />
          </AppField>
          <AppField label="别名列表（aliases）" hint="逗号分隔" span2>
            <input v-model="personaForm.aliasesText" class="admin-input" placeholder="多个别名用逗号分隔" />
          </AppField>
          <AppField label="世界线（worldline）" span2>
            <input v-model="personaForm.worldline" class="admin-input" />
          </AppField>
          <AppField label="连续性声明（continuity）" span2>
            <input v-model="personaForm.continuity" class="admin-input" />
          </AppField>
          <AppField label="硅基自我认知（silicon_nature）" span2>
            <input v-model="personaForm.silicon_nature" class="admin-input" />
          </AppField>
        </div>

        <div class="grid grid-cols-1 sm:grid-cols-2 gap-3">
          <AppField label="核心特质（core_traits）" hint="每行一条">
            <textarea v-model="personaForm.coreTraitsText" class="admin-textarea" />
          </AppField>
          <AppField label="说话规则（speech_rules）" hint="每行一条">
            <textarea v-model="personaForm.speechRulesText" class="admin-textarea" />
          </AppField>
          <AppField label="起源记忆（origin_memories）" hint="每行一条">
            <textarea v-model="personaForm.originMemoriesText" class="admin-textarea" />
          </AppField>
          <AppField label="反事实禁区（negative_canon）" hint="每行一条">
            <textarea v-model="personaForm.negativeCanonText" class="admin-textarea" />
          </AppField>
          <AppField label="日常质感（daily_texture）" hint="每行一条">
            <textarea v-model="personaForm.dailyTextureText" class="admin-textarea" />
          </AppField>
          <AppField label="声线与口癖线索（voice_cues）" hint="每行一条">
            <textarea v-model="personaForm.voiceCuesText" class="admin-textarea" />
          </AppField>
        </div>
      </div>

      <div v-else>
        <textarea v-model="personaJsonText" class="admin-textarea !min-h-[300px]" />
      </div>
    </AppCard>

    <!-- 2. Dynamic Tone Preview -->
    <AppCard title="动态语气模拟预览" subtitle="模拟不同听众、在场态、时刻与关系四维数值下的人格语气投影">
      <div class="grid grid-cols-2 sm:grid-cols-4 lg:grid-cols-7 gap-3 items-end mb-3">
        <AppField label="受众类型">
          <select v-model="previewForm.audience_kind" class="admin-select">
            <option value="private">private（私聊）</option>
            <option value="group">group（群聊）</option>
          </select>
        </AppField>
        <AppField label="在场态">
          <select v-model="previewForm.presence" class="admin-select">
            <option value="idle">idle</option>
            <option value="focused">focused</option>
            <option value="sleeping">sleeping</option>
          </select>
        </AppField>
        <AppField label="本地小时" hint="0..23">
          <input v-model.number="previewForm.local_hour" type="number" min="0" max="23" class="admin-input" />
        </AppField>
        <AppField label="熟悉度" hint="0..10000">
          <input v-model.number="previewForm.familiarity" type="number" min="0" max="10000" class="admin-input" />
        </AppField>
        <AppField label="信任度" hint="0..10000">
          <input v-model.number="previewForm.trust" type="number" min="0" max="10000" class="admin-input" />
        </AppField>
        <AppField label="温暖度" hint="0..10000">
          <input v-model.number="previewForm.warmth" type="number" min="0" max="10000" class="admin-input" />
        </AppField>
        <AppField label="紧张度" hint="0..10000">
          <input v-model.number="previewForm.tension" type="number" min="0" max="10000" class="admin-input" />
        </AppField>
      </div>
      <div class="mb-3">
        <AppButton variant="secondary" size="sm" :loading="previewing" @click="previewPersona">预览投影</AppButton>
      </div>
      <pre v-if="previewOutput" class="admin-pre max-h-[260px]">{{ previewOutput }}</pre>
    </AppCard>

    <!-- 3. Static Worldbook -->
    <AppCard title="静态世界书条目" subtitle="角色/概念/地点/事件静态事实库，支持按条热启停">
      <div class="grid grid-cols-1 sm:grid-cols-12 gap-3 items-end mb-3">
        <AppField label="条目 ID" hint="小写字母/数字/_-:" class="sm:col-span-3">
          <input v-model="wbForm.id" class="admin-input" placeholder="如 world:studio" />
        </AppField>
        <AppField label="分类（kind）" class="sm:col-span-2">
          <select v-model="wbForm.kind" class="admin-select">
            <option value="character">character</option>
            <option value="concept">concept</option>
            <option value="world">world</option>
            <option value="location">location</option>
            <option value="event">event</option>
          </select>
        </AppField>
        <AppField label="证据来源（evidence_ref）" class="sm:col-span-2">
          <input v-model="wbForm.evidence_ref" class="admin-input" />
        </AppField>
        <AppField label="世界书内容" class="sm:col-span-3">
          <input v-model="wbForm.content" class="admin-input" placeholder="条目正文" />
        </AppField>
        <div class="sm:col-span-2">
          <AppButton :loading="savingWb" block @click="addWorldbook">新增 / 更新</AppButton>
        </div>
      </div>

      <div v-if="worldbook.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>ID</th>
              <th>类型</th>
              <th>状态</th>
              <th>内容</th>
              <th>操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="x in worldbook" :key="x.id">
              <td><code class="inline-code">{{ x.id }}</code></td>
              <td><StatusBadge tone="info">{{ x.entry?.kind ?? '-' }}</StatusBadge></td>
              <td>
                <StatusBadge :tone="x.entry?.enabled ? 'ok' : 'neutral'">
                  {{ x.entry?.enabled ? '启用' : '停用' }}
                </StatusBadge>
              </td>
              <td>{{ x.entry?.content ?? '-' }}</td>
              <td>
                <AppButton variant="secondary" size="sm" @click="toggleWorldbook(x)">
                  {{ x.entry?.enabled ? '停用' : '启用' }}
                </AppButton>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无静态世界书条目。" />
    </AppCard>

    <!-- 4. Persistent Mood -->
    <AppCard title="持久全局情绪与生理联动（Persistent Mood）" subtitle="实时呈现效价、唤醒度、压力延续及生理快照">
      <KpiGrid v-if="moodKpis.length" :items="moodKpis" />
      <div v-if="mood" class="text-xs leading-relaxed">
        <strong>mood_guidance：</strong>{{ mood.mood_guidance || '-' }}
        <span v-if="moodPhysText" class="ml-2" style="color: var(--text-muted);">
          （生理快照：{{ moodPhysText }}）
        </span>
      </div>
      <EmptyState v-else text="暂无持久情绪数据。" />
    </AppCard>

    <!-- 5. Living Self -->
    <AppCard title="动态人格演进（Living Self · L4 注入与版本审计）" subtitle="钉选保护、手动微调、不可变版本链与证据队列">
      <template #actions>
        <StatusBadge v-if="livingSelf" tone="info">
          active: v{{ livingSelf.active_version ?? 0 }} · last_auto: {{ livingSelf.last_auto_evolved_day || '-' }}
        </StatusBadge>
        <AppButton size="sm" :loading="evolving" @click="triggerEvolve">
          <Sparkles class="h-3.5 w-3.5" />
          立即演进
        </AppButton>
      </template>

      <!-- Pins -->
      <div
        class="rounded-lg border p-3.5 mb-4"
        style="background: var(--surface-elevated); border-color: var(--border);"
      >
        <div class="flex items-center justify-between gap-2 mb-2.5 flex-wrap">
          <span class="text-xs font-semibold">钉选保护（Pinned Keys，锁定后自动演进不可覆盖或删除）</span>
          <AppButton variant="secondary" size="sm" :loading="savingPins" @click="savePins">保存钉选</AppButton>
        </div>
        <div class="flex flex-wrap gap-2">
          <label
            v-for="key in availablePinKeys"
            :key="key"
            class="admin-checkbox !py-1 !px-2.5"
            :style="
              selectedPins.has(key)
                ? { borderColor: 'var(--accent)', background: 'var(--accent-soft)' }
                : undefined
            "
          >
            <input type="checkbox" :checked="selectedPins.has(key)" @change="togglePinKey(key)" />
            <code class="text-xs">{{ key }}</code>
          </label>
        </div>
      </div>

      <!-- Manual editor -->
      <div
        class="rounded-lg border p-3.5 mb-4"
        style="background: var(--surface-elevated); border-color: var(--border);"
      >
        <h4 class="text-xs font-semibold mt-0 mb-3">
          当前活跃状态与手动微调（生成 <code class="inline-code">origin = manual</code> 版本快照）
        </h4>
        <div class="grid grid-cols-1 sm:grid-cols-2 gap-3 mb-3">
          <AppField label="偏好 preferences" hint="每行 key = value 或 JSON 对象">
            <textarea v-model="lsForm.prefsText" class="admin-textarea" placeholder="tea = 最近偏爱热乌龙" />
          </AppField>
          <AppField label="近期关注 recent_focus" hint="每行一条，最多 6 条">
            <textarea v-model="lsForm.focusText" class="admin-textarea" placeholder="整理阅读笔记" />
          </AppField>
          <AppField label="表达习惯微调 speech_nuances" hint="每行一条，最多 6 条">
            <textarea v-model="lsForm.nuancesText" class="admin-textarea" placeholder="轻松时偶尔用简短感叹收尾" />
          </AppField>
          <AppField label="自我认知 self_notes" hint="每行一条，最多 6 条">
            <textarea v-model="lsForm.notesText" class="admin-textarea" placeholder="更习惯先听完对方的想法再回应" />
          </AppField>
        </div>
        <div class="flex flex-wrap items-center gap-2">
          <input v-model="lsForm.summary" class="admin-input flex-1 min-w-[200px]" placeholder="本次手动微调说明（可选）" />
          <AppButton size="sm" :loading="savingLsManual" @click="saveManualLivingSelf">保存手动微调</AppButton>
          <AppButton
            variant="secondary"
            size="sm"
            @click="livingSelf && hydrateLivingSelfEditor(livingSelf)"
          >
            还原当前值
          </AppButton>
        </div>
      </div>

      <!-- Version history -->
      <h4 class="text-xs font-semibold mb-2" style="color: var(--accent-text);">
        版本历史与 Diff 审计（支持一键回滚，历史链永不篡改）
      </h4>
      <div v-if="livingSelf?.versions?.length" class="admin-table-wrap mb-4">
        <table class="admin-table">
          <thead>
            <tr>
              <th>版本</th>
              <th>来源</th>
              <th>摘要</th>
              <th>Diff 与证据引用</th>
              <th>操作者 / 时间</th>
              <th>操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="v in livingSelf.versions" :key="v.version">
              <td>
                <code class="inline-code">v{{ v.version }}</code>
                <StatusBadge v-if="v.version === livingSelf.active_version" tone="ok" class="ml-1">当前</StatusBadge>
                <div class="text-[11px] mt-0.5" style="color: var(--text-muted);">parent: v{{ v.parent_version }}</div>
              </td>
              <td>
                <StatusBadge :tone="v.origin === 'auto' ? 'ok' : v.origin === 'rollback' ? 'warn' : 'info'">
                  {{ v.origin }}
                </StatusBadge>
              </td>
              <td>{{ v.summary || '-' }}</td>
              <td>
                <details class="text-xs">
                  <summary class="cursor-pointer" style="color: var(--accent-text);">
                    查看 diff_json ({{ (v.evidence_refs ?? []).length }} 条证据)
                  </summary>
                  <pre class="admin-pre mt-1.5 !text-[11px] max-h-[160px]">{{ JSON.stringify(v.diff ?? {}, null, 2) }}</pre>
                  <pre class="admin-pre mt-1 !text-[11px] max-h-[120px]">{{ JSON.stringify(v.evidence_refs ?? [], null, 2) }}</pre>
                </details>
              </td>
              <td>
                <div>{{ v.created_by || '-' }}</div>
                <div class="text-[11px]" style="color: var(--text-muted);">{{ formatTs(v.created_at_ms) }}</div>
              </td>
              <td>
                <AppButton
                  variant="secondary"
                  size="sm"
                  :disabled="v.version === livingSelf.active_version"
                  :loading="rollingBack === v.version"
                  @click="rollbackVersion(v.version)"
                >
                  <RotateCcw class="h-3 w-3" />
                  回滚到此版本
                </AppButton>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无版本快照（首次演进或手动保存后将生成不可变审计链）。" class="mb-4" />

      <!-- Evidence queue -->
      <h4 class="text-xs font-semibold mb-2" style="color: var(--accent-text);">
        待消费 / 近期演进证据队列（persona_evolution_evidence）
      </h4>
      <div v-if="combinedEvidence.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>来源</th>
              <th>发言人层级</th>
              <th>对抗标记</th>
              <th>证据内容</th>
              <th>消费版本</th>
              <th>时间</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="ev in combinedEvidence" :key="ev.evidence_id">
              <td>
                <code class="inline-code">{{ ev.source_kind }}</code>
                <div class="text-[11px] mt-0.5" style="color: var(--text-muted);">{{ ev.source_ref || '' }}</div>
              </td>
              <td>
                <StatusBadge :tone="ev.speaker_tier === 'stranger' || ev.speaker_tier === 'guarded' ? 'warn' : 'info'">
                  {{ ev.speaker_tier }}
                </StatusBadge>
                <div class="text-[11px] mt-0.5" style="color: var(--text-muted);">{{ ev.speaker_person_id || '-' }}</div>
              </td>
              <td>
                <StatusBadge :tone="ev.is_adversarial ? 'err' : 'ok'">
                  {{ ev.is_adversarial ? 'adversarial' : 'trusted_check' }}
                </StatusBadge>
              </td>
              <td>{{ ev.content }}</td>
              <td>
                <StatusBadge :tone="ev.consumed_version !== null && ev.consumed_version !== undefined ? 'neutral' : 'ok'">
                  {{
                    ev.consumed_version !== null && ev.consumed_version !== undefined
                      ? `v${ev.consumed_version}`
                      : '待消费'
                  }}
                </StatusBadge>
              </td>
              <td class="whitespace-nowrap text-xs" style="color: var(--text-muted);">{{ formatTs(ev.created_at_ms) }}</td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无待消费或近期演进证据。" />
    </AppCard>
  </div>
</template>
