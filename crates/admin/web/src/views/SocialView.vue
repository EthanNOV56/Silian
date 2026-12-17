<script setup lang="ts">
import { RefreshCw } from 'lucide-vue-next';
import { computed, onMounted, reactive, ref, watch } from 'vue';
import AppButton from '@/components/ui/AppButton.vue';
import AppCard from '@/components/ui/AppCard.vue';
import AppField from '@/components/ui/AppField.vue';
import EmptyState from '@/components/ui/EmptyState.vue';
import StatusBadge from '@/components/ui/StatusBadge.vue';
import { apiFetch, errorMessage, formatTs } from '@/lib/api';
import { confirmAction } from '@/lib/confirm';
import { useDirtyScope } from '@/lib/dirty';
import { toastError, toastSuccess } from '@/lib/toast';

interface BindingRow {
  actor: string;
  person: string;
}

interface SocialStateRow {
  person_id: string;
  actors?: string[];
  relationship_tier?: string;
  familiarity: number;
  trust: number;
  warmth: number;
  tension: number;
  caution_habit?: boolean;
  private_tone?: string;
  tone?: string;
  group_tone?: string;
  private_interactions?: number;
  group_interactions?: number;
}

interface ProtectionGateRow {
  person_id: string;
  gate_level: string;
  stored_gate_level?: string;
  strike_points?: number;
  reason?: string;
  source?: string;
  updated_at_ms?: number;
}

interface DisclosureRow {
  instance: string;
  kind: string;
  id: string;
  person_id: string;
  disclosure_level: string;
  category: string;
  text: string;
}

interface ObservationRow {
  id: string;
  person_id: string;
  audience: string;
  group_scope: string;
  kind: string;
  valence: number;
  judgment?: string;
  asserted_by?: string;
  occurred_at?: number;
  retracted: boolean;
}

const GATE_LEVELS = ['none', 'warning', 'firm', 'disengage', 'block'] as const;

const loading = ref(false);
const savingCfg = ref(false);
const busyKey = ref<string | null>(null);

const gsCfg = reactive({
  group_to_private_enabled: true,
  group_to_private_hours: 0.5,
  max_group_to_private_items: 6,
  private_to_group_deliberate_enabled: true,
  max_private_context_items: 6,
  shareable_profile_in_group_enabled: true,
  max_shareable_profile_items: 4,
});
const gsMeta = ref('');
const gsSnapshot = ref('');
const gsDirty = ref(false);
const gsDirtyScope = useDirtyScope('social-config');

watch(
  gsCfg,
  () => {
    if (!gsSnapshot.value) return;
    const dirty = JSON.stringify(gsCfg) !== gsSnapshot.value;
    gsDirty.value = dirty;
    gsDirtyScope.setDirty(dirty);
  },
  { deep: true },
);

const bindings = ref<BindingRow[]>([]);
const states = ref<SocialStateRow[]>([]);
const gates = ref<ProtectionGateRow[]>([]);
const gateRowLevel = reactive<Record<string, string>>({});
const disclosures = ref<DisclosureRow[]>([]);
const observations = ref<ObservationRow[]>([]);

const bindForm = reactive({ actor: '', person: '' });
const baseForm = reactive({ person_id: '', familiarity: 2000, trust: 4000, warmth: 4000, tension: 0 });
const gateForm = reactive({ person_id: '', level: 'none', reason: '' });
const discFilter = reactive({ person_id: '', disclosure_level: '' });
const obsFilter = reactive({ person_id: '', kind: '', retracted: '', limit: 100 });
const obsOffset = ref(0);
const obsTotal = ref(0);
const obsHasMore = ref(false);
const obsLoading = ref(false);

const obsRangeStart = computed(() => (observations.value.length > 0 ? obsOffset.value + 1 : 0));
const obsRangeEnd = computed(() => obsOffset.value + observations.value.length);

function isGateActive(g: ProtectionGateRow): boolean {
  const stored = g.stored_gate_level ?? g.gate_level;
  return g.gate_level !== 'none' || stored !== 'none' || (g.strike_points ?? 0) > 0;
}

function isGateLevelDirty(g: ProtectionGateRow): boolean {
  const selected = gateRowLevel[g.person_id] ?? g.gate_level;
  const stored = g.stored_gate_level ?? g.gate_level;
  return selected !== g.gate_level || selected !== stored;
}

async function loadObservations(resetOffset = false): Promise<void> {
  if (resetOffset) {
    obsOffset.value = 0;
  }
  obsLoading.value = true;
  try {
    const params = new URLSearchParams();
    const pid = obsFilter.person_id.trim();
    if (pid) params.set('person_id', pid);
    if (obsFilter.kind) params.set('kind', obsFilter.kind);
    if (obsFilter.retracted) params.set('retracted', obsFilter.retracted);
    params.set('limit', String(obsFilter.limit));
    params.set('offset', String(obsOffset.value));
    const res = await apiFetch<{
      observations?: ObservationRow[];
      total?: number;
      has_more?: boolean;
      offset?: number;
    }>(`/api/admin/social/observations?${params.toString()}`);
    const list = res.observations ?? [];
    observations.value = list;
    obsTotal.value = typeof res.total === 'number' ? res.total : list.length;
    obsHasMore.value =
      typeof res.has_more === 'boolean' ? res.has_more : obsOffset.value + list.length < obsTotal.value;
    if (typeof res.offset === 'number') {
      obsOffset.value = res.offset;
    }
  } catch (err) {
    if (errorMessage(err) !== 'unauthorized') {
      toastError(`加载社交观察记录失败：${errorMessage(err)}`);
    }
  } finally {
    obsLoading.value = false;
  }
}

async function prevObservationsPage(): Promise<void> {
  if (obsOffset.value <= 0 || obsLoading.value) return;
  obsOffset.value = Math.max(0, obsOffset.value - obsFilter.limit);
  await loadObservations(false);
}

async function nextObservationsPage(): Promise<void> {
  if (!obsHasMore.value || obsLoading.value) return;
  obsOffset.value += obsFilter.limit;
  await loadObservations(false);
}

async function loadDisclosures(): Promise<void> {
  const p = encodeURIComponent(discFilter.person_id.trim());
  const l = encodeURIComponent(discFilter.disclosure_level);
  const res = await apiFetch<{ disclosures?: DisclosureRow[] }>(
    `/api/admin/social/disclosures?person_id=${p}&disclosure_level=${l}&limit=100`,
  );
  disclosures.value = res.disclosures ?? [];
}

async function loadProtectionGates(): Promise<void> {
  const res = await apiFetch<{ gates?: ProtectionGateRow[] }>('/api/admin/social/protection-gates');
  gates.value = res.gates ?? [];
  for (const g of gates.value) {
    gateRowLevel[g.person_id] = g.gate_level;
  }
}

async function loadSocial(): Promise<void> {
  loading.value = true;
  try {
    const [cfgRes, bRes, stRes] = await Promise.all([
      apiFetch<{
        config?: {
          group_to_private_enabled?: boolean;
          group_to_private_window_ms?: number;
          max_group_to_private_items?: number;
          private_to_group_deliberate_enabled?: boolean;
          max_private_context_items?: number;
          shareable_profile_in_group_enabled?: boolean;
          max_shareable_profile_items?: number;
        };
        updated_by?: string;
        updated_at?: number;
      }>('/api/admin/social/config'),
      apiFetch<{ bindings?: BindingRow[] }>('/api/admin/social/bindings'),
      apiFetch<{ states?: SocialStateRow[] }>('/api/admin/social/states'),
    ]);

    const c = cfgRes.config;
    if (c) {
      gsCfg.group_to_private_enabled = Boolean(c.group_to_private_enabled);
      gsCfg.group_to_private_hours = Math.max(
        0.1,
        Math.round(((c.group_to_private_window_ms ?? 1800000) / 3600000) * 10) / 10,
      );
      gsCfg.max_group_to_private_items = c.max_group_to_private_items ?? 6;
      gsCfg.private_to_group_deliberate_enabled = Boolean(c.private_to_group_deliberate_enabled);
      gsCfg.max_private_context_items = c.max_private_context_items ?? 6;
      gsCfg.shareable_profile_in_group_enabled = Boolean(c.shareable_profile_in_group_enabled);
      gsCfg.max_shareable_profile_items = c.max_shareable_profile_items ?? 4;
      gsMeta.value = `来源：${cfgRes.updated_by ?? 'default'} · 更新时间：${formatTs(cfgRes.updated_at)}`;
      gsSnapshot.value = JSON.stringify(gsCfg);
      gsDirty.value = false;
      gsDirtyScope.setDirty(false);
    }

    bindings.value = bRes.bindings ?? [];
    states.value = stRes.states ?? [];
    await Promise.all([loadProtectionGates(), loadDisclosures(), loadObservations(false)]);
  } catch (err) {
    if (errorMessage(err) !== 'unauthorized') {
      toastError(`加载社交关系失败：${errorMessage(err)}`);
    }
  } finally {
    loading.value = false;
  }
}

async function saveGsConfig(): Promise<void> {
  savingCfg.value = true;
  try {
    await apiFetch('/api/admin/social/config', {
      method: 'PUT',
      body: JSON.stringify({
        group_to_private_enabled: gsCfg.group_to_private_enabled,
        group_to_private_window_ms: Math.max(60000, Math.round(Number(gsCfg.group_to_private_hours) * 3600000)),
        max_group_to_private_items: Number(gsCfg.max_group_to_private_items),
        private_to_group_deliberate_enabled: gsCfg.private_to_group_deliberate_enabled,
        max_private_context_items: Number(gsCfg.max_private_context_items),
        shareable_profile_in_group_enabled: gsCfg.shareable_profile_in_group_enabled,
        max_shareable_profile_items: Number(gsCfg.max_shareable_profile_items),
      }),
    });
    toastSuccess('跨聊隐私策略已更新');
    await loadSocial();
  } catch (err) {
    toastError(`保存策略失败：${errorMessage(err)}`);
  } finally {
    savingCfg.value = false;
  }
}

async function saveBinding(): Promise<void> {
  if (!bindForm.actor.trim() || !bindForm.person.trim()) {
    toastError('请填写 actor_id 与 person_id');
    return;
  }
  busyKey.value = 'save-bind';
  try {
    await apiFetch('/api/admin/social/bindings', {
      method: 'PUT',
      body: JSON.stringify({ actor: bindForm.actor.trim(), person: bindForm.person.trim() }),
    });
    bindForm.actor = '';
    bindForm.person = '';
    toastSuccess('身份绑定已保存');
    await loadSocial();
  } catch (err) {
    toastError(`保存绑定失败：${errorMessage(err)}`);
  } finally {
    busyKey.value = null;
  }
}

async function deleteBinding(actor: string): Promise<void> {
  const ok = await confirmAction({
    title: `删除身份绑定「${actor}」？`,
    message: '解绑后该账号将不再归并至原 Person 关系状态。',
    confirmLabel: '确认删除',
    danger: true,
  });
  if (!ok) return;
  busyKey.value = `del-bind:${actor}`;
  try {
    await apiFetch(`/api/admin/social/bindings/${encodeURIComponent(actor)}`, { method: 'DELETE' });
    toastSuccess('已删除绑定');
    await loadSocial();
  } catch (err) {
    toastError(`删除失败：${errorMessage(err)}`);
  } finally {
    busyKey.value = null;
  }
}

async function saveBaseline(): Promise<void> {
  if (!baseForm.person_id.trim()) {
    toastError('请填写 person_id');
    return;
  }
  busyKey.value = 'save-base';
  try {
    await apiFetch('/api/admin/social/baselines', {
      method: 'PUT',
      body: JSON.stringify({
        person_id: baseForm.person_id.trim(),
        familiarity: Number(baseForm.familiarity),
        trust: Number(baseForm.trust),
        warmth: Number(baseForm.warmth),
        tension: Number(baseForm.tension),
      }),
    });
    toastSuccess('已更新全局关系基线');
    await loadSocial();
  } catch (err) {
    toastError(`更新基线失败：${errorMessage(err)}`);
  } finally {
    busyKey.value = null;
  }
}

async function updateProtectionGate(personId: string, level: string, reason: string): Promise<void> {
  const pid = personId.trim();
  if (!pid) {
    toastError('请填写 person_id');
    return;
  }
  busyKey.value = `gate:${pid}`;
  try {
    await apiFetch(`/api/admin/social/protection-gates/${encodeURIComponent(pid)}`, {
      method: 'PUT',
      body: JSON.stringify({ gate_level: level, reason }),
    });
    toastSuccess(level === 'none' ? `已解除 ${pid} 的自我保护闸门` : `已更新 ${pid} 保护闸门为 ${level}`);
    await loadProtectionGates();
  } catch (err) {
    toastError(`更新闸门失败：${errorMessage(err)}`);
  } finally {
    busyKey.value = null;
  }
}

async function submitGateForm(): Promise<void> {
  await updateProtectionGate(gateForm.person_id, gateForm.level, gateForm.reason.trim() || 'admin_webui_manual');
  gateForm.person_id = '';
  gateForm.reason = '';
}

async function setDisclosureLevel(d: DisclosureRow, nextLevel: string): Promise<void> {
  busyKey.value = `disc:${d.id}`;
  try {
    await apiFetch('/api/admin/social/disclosures', {
      method: 'PUT',
      body: JSON.stringify({
        instance: d.instance,
        kind: d.kind,
        id: d.id,
        disclosure_level: nextLevel,
        category: d.category || 'general',
      }),
    });
    toastSuccess(nextLevel === 'private_strict' ? '已降级为严格私域' : '已设为群可提及画像');
    await loadDisclosures();
  } catch (err) {
    toastError(`更新披露级别失败：${errorMessage(err)}`);
  } finally {
    busyKey.value = null;
  }
}

async function retractObs(id: string): Promise<void> {
  const ok = await confirmAction({
    title: '撤回该社交观察记录？',
    message: '撤回后将立即重新计算对应 Person 的全局社交状态。',
    confirmLabel: '确认撤回',
    danger: true,
  });
  if (!ok) return;
  busyKey.value = `obs:${id}`;
  try {
    await apiFetch(`/api/admin/social/observations/${encodeURIComponent(id)}/retract`, { method: 'POST' });
    toastSuccess('已撤回观察并重算全局状态');
    const [stRes] = await Promise.all([
      apiFetch<{ states?: SocialStateRow[] }>('/api/admin/social/states'),
      loadObservations(false),
    ]);
    states.value = stRes.states ?? [];
  } catch (err) {
    toastError(`撤回失败：${errorMessage(err)}`);
  } finally {
    busyKey.value = null;
  }
}

function gateTone(lv: string): 'err' | 'warn' | 'ok' {
  if (lv === 'block' || lv === 'disengage') return 'err';
  if (lv === 'warning' || lv === 'firm') return 'warn';
  return 'ok';
}

onMounted(() => {
  void loadSocial();
});
</script>

<template>
  <div>
    <div class="flex justify-end mb-4">
      <AppButton variant="secondary" size="sm" :loading="loading" @click="loadSocial">
        <RefreshCw class="h-3.5 w-3.5" />
        刷新社交状态
      </AppButton>
    </div>

    <AppCard
      title="跨聊上下文与分级隐私策略（D1 选 B）"
      :subtitle="gsMeta || '控制群→私聊连贯、私聊→群受控参考与群内公开画像共享上限'"
      :dirty="gsDirty"
    >
      <div class="flex flex-wrap gap-2 mb-3">
        <label class="admin-checkbox">
          <input v-model="gsCfg.group_to_private_enabled" type="checkbox" />
          群→私聊连贯
        </label>
        <label class="admin-checkbox">
          <input v-model="gsCfg.private_to_group_deliberate_enabled" type="checkbox" />
          私聊→群受控参考（仅 Deliberate + Review）
        </label>
        <label class="admin-checkbox">
          <input v-model="gsCfg.shareable_profile_in_group_enabled" type="checkbox" />
          群内共享非私密称呼 / 偏好
        </label>
      </div>
      <div class="grid grid-cols-2 sm:grid-cols-4 gap-3 items-end">
        <AppField label="群→私聊回溯小时" hint="0.1..168">
          <input v-model.number="gsCfg.group_to_private_hours" type="number" step="0.5" min="0.1" max="168" class="admin-input" />
        </AppField>
        <AppField label="群→私聊最大条数" hint="0..16">
          <input v-model.number="gsCfg.max_group_to_private_items" type="number" min="0" max="16" class="admin-input" />
        </AppField>
        <AppField label="私域参考上限" hint="0..16">
          <input v-model.number="gsCfg.max_private_context_items" type="number" min="0" max="16" class="admin-input" />
        </AppField>
        <AppField label="群内画像条数上限" hint="0..12">
          <input v-model.number="gsCfg.max_shareable_profile_items" type="number" min="0" max="12" class="admin-input" />
        </AppField>
      </div>
      <div class="mt-3">
        <AppButton :loading="savingCfg" @click="saveGsConfig">保存跨聊策略</AppButton>
      </div>
    </AppCard>

    <AppCard title="身份绑定（Actor ↔ Person）" subtitle="将不同渠道账号归并至同一全局人物标识">
      <div class="grid grid-cols-1 sm:grid-cols-3 gap-3 items-end mb-3">
        <AppField label="Actor ID">
          <input v-model="bindForm.actor" class="admin-input" placeholder="如 user:123456" />
        </AppField>
        <AppField label="Person ID / 显示名">
          <input v-model="bindForm.person" class="admin-input" placeholder="如 alice" />
        </AppField>
        <div>
          <AppButton :loading="busyKey === 'save-bind'" block @click="saveBinding">保存绑定</AppButton>
        </div>
      </div>
      <div v-if="bindings.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>Actor</th>
              <th>Person</th>
              <th>操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="x in bindings" :key="x.actor">
              <td><code class="inline-code">{{ x.actor }}</code></td>
              <td>{{ x.person }}</td>
              <td>
                <AppButton variant="danger" size="sm" :loading="busyKey === `del-bind:${x.actor}`" @click="deleteBinding(x.actor)">
                  删除
                </AppButton>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无身份绑定记录。" />
    </AppCard>

    <AppCard title="全局关系态与基线（按 Person 全局唯一）" subtitle="可为指定 Person 设置四维初始基线（0..10000）">
      <div class="grid grid-cols-2 sm:grid-cols-6 gap-3 items-end mb-3">
        <AppField label="Person ID" span2>
          <input v-model="baseForm.person_id" class="admin-input" placeholder="person_id" />
        </AppField>
        <AppField label="熟悉度" hint="0..10000">
          <input v-model.number="baseForm.familiarity" type="number" min="0" max="10000" class="admin-input" />
        </AppField>
        <AppField label="信任度" hint="0..10000">
          <input v-model.number="baseForm.trust" type="number" min="0" max="10000" class="admin-input" />
        </AppField>
        <AppField label="温暖度" hint="0..10000">
          <input v-model.number="baseForm.warmth" type="number" min="0" max="10000" class="admin-input" />
        </AppField>
        <AppField label="紧张度" hint="0..10000">
          <input v-model.number="baseForm.tension" type="number" min="0" max="10000" class="admin-input" />
        </AppField>
      </div>
      <div class="mb-3">
        <AppButton size="sm" :loading="busyKey === 'save-base'" @click="saveBaseline">保存全局基线</AppButton>
      </div>

      <div v-if="states.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>Person</th>
              <th>绑定账号</th>
              <th>层级</th>
              <th>熟悉 / 信任 / 温暖 / 紧张</th>
              <th>私 / 群语气</th>
              <th>私 / 群互动</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="s in states" :key="s.person_id">
              <td><strong>{{ s.person_id }}</strong></td>
              <td><code class="inline-code">{{ (s.actors ?? []).join(', ') || '-' }}</code></td>
              <td><StatusBadge tone="info">{{ s.relationship_tier || '-' }}</StatusBadge></td>
              <td>
                {{ s.familiarity }} / {{ s.trust }} / {{ s.warmth }} / {{ s.tension }}
                <StatusBadge v-if="s.caution_habit" tone="warn" class="ml-1">审慎</StatusBadge>
              </td>
              <td>{{ s.private_tone || s.tone || '-' }} / {{ s.group_tone || '-' }}</td>
              <td>{{ s.private_interactions ?? 0 }} / {{ s.group_interactions ?? 0 }}</td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无全局社交状态记录。" />
    </AppCard>

    <AppCard
      title="独立自我保护闸门（Protection Gates）"
      subtitle="对 Owner 一视同仁，支持手动预设等级或一键解除；已解除的记录保留为 none 供审计追溯"
    >
      <template #actions>
        <AppButton variant="secondary" size="sm" @click="loadProtectionGates">刷新闸门</AppButton>
      </template>
      <div class="grid grid-cols-1 sm:grid-cols-4 gap-3 items-end mb-3">
        <AppField label="person_id">
          <input v-model="gateForm.person_id" class="admin-input" placeholder="如 owner 或目标标识" />
        </AppField>
        <AppField label="保护等级">
          <select v-model="gateForm.level" class="admin-select">
            <option value="none">none（解除 / 正常）</option>
            <option value="warning">warning（冷峻警示）</option>
            <option value="firm">firm（严正边界）</option>
            <option value="disengage">disengage（停止主动与插话）</option>
            <option value="block">block（全面静默拦截）</option>
          </select>
        </AppField>
        <AppField label="原因说明">
          <input v-model="gateForm.reason" class="admin-input" placeholder="可选说明" />
        </AppField>
        <div>
          <AppButton block @click="submitGateForm">设置 / 解除闸门</AppButton>
        </div>
      </div>

      <div v-if="gates.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>person_id</th>
              <th>当前生效闸门</th>
              <th>累计计分</th>
              <th>原因</th>
              <th>来源</th>
              <th>更新时间</th>
              <th>调整 / 解除</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="g in gates" :key="g.person_id">
              <td><code class="inline-code">{{ g.person_id }}</code></td>
              <td>
                <StatusBadge :tone="gateTone(g.gate_level)">{{ g.gate_level }}</StatusBadge>
                <div v-if="g.stored_gate_level && g.stored_gate_level !== g.gate_level" class="text-[11px] mt-0.5" style="color: var(--text-muted);">
                  stored: {{ g.stored_gate_level }}
                </div>
              </td>
              <td>{{ g.strike_points ?? 0 }}</td>
              <td>{{ g.reason || '-' }}</td>
              <td><StatusBadge>{{ g.source || 'auto' }}</StatusBadge></td>
              <td class="whitespace-nowrap text-xs" style="color: var(--text-muted);">{{ formatTs(g.updated_at_ms) }}</td>
              <td>
                <div class="flex flex-wrap items-center gap-1.5">
                  <select v-model="gateRowLevel[g.person_id]" class="admin-select !w-auto !py-1 !text-xs">
                    <option v-for="lv in GATE_LEVELS" :key="lv" :value="lv">{{ lv }}</option>
                  </select>
                  <AppButton
                    variant="secondary"
                    size="sm"
                    :disabled="!isGateLevelDirty(g)"
                    :loading="busyKey === `gate:${g.person_id}`"
                    @click="updateProtectionGate(g.person_id, gateRowLevel[g.person_id] ?? 'none', 'admin_webui_update')"
                  >
                    保存
                  </AppButton>
                  <AppButton
                    :variant="isGateActive(g) ? 'success' : 'secondary'"
                    size="sm"
                    :disabled="!isGateActive(g)"
                    :loading="busyKey === `gate:${g.person_id}`"
                    @click="updateProtectionGate(g.person_id, 'none', 'admin_webui_unblock')"
                  >
                    {{ isGateActive(g) ? '一键解除' : '已解除' }}
                  </AppButton>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="当前暂无已触发或记录的保护闸门。" />
    </AppCard>

    <AppCard title="群内可提及公开画像审查（Memory Disclosure）" subtitle="随时审查或将画像降级为严格私域">
      <div class="grid grid-cols-1 sm:grid-cols-3 gap-3 items-end mb-3">
        <AppField label="按 person_id 筛选">
          <input v-model="discFilter.person_id" class="admin-input" placeholder="可留空" @keydown.enter="loadDisclosures" />
        </AppField>
        <AppField label="披露级别">
          <select v-model="discFilter.disclosure_level" class="admin-select">
            <option value="">全部级别</option>
            <option value="shareable_profile">shareable_profile（群可提及）</option>
            <option value="private_strict">private_strict（仅私域）</option>
          </select>
        </AppField>
        <div>
          <AppButton variant="secondary" block @click="loadDisclosures">筛选</AppButton>
        </div>
      </div>

      <div v-if="disclosures.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>Person</th>
              <th>级别</th>
              <th>分类</th>
              <th>内容</th>
              <th>操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="d in disclosures" :key="`${d.instance}:${d.kind}:${d.id}`">
              <td>{{ d.person_id }}</td>
              <td>
                <StatusBadge :tone="d.disclosure_level === 'shareable_profile' ? 'info' : 'warn'">
                  {{ d.disclosure_level }}
                </StatusBadge>
              </td>
              <td>{{ d.category }}</td>
              <td>{{ d.text }}</td>
              <td>
                <AppButton
                  :variant="d.disclosure_level === 'shareable_profile' ? 'danger' : 'secondary'"
                  size="sm"
                  :loading="busyKey === `disc:${d.id}`"
                  @click="setDisclosureLevel(d, d.disclosure_level === 'shareable_profile' ? 'private_strict' : 'shareable_profile')"
                >
                  {{ d.disclosure_level === 'shareable_profile' ? '降为私域' : '允许群提及' }}
                </AppButton>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无符合条件的画像披露记录。" />
    </AppCard>

    <AppCard title="社交观察记录" subtitle="含私/群出处与判定依据，支持按 Person / 类型 / 状态筛选、分页浏览与一键撤回">
      <template #actions>
        <div class="flex items-center gap-2 text-xs" style="color: var(--text-muted);">
          <span>共 {{ obsTotal }} 条</span>
          <select
            v-model.number="obsFilter.limit"
            class="admin-select !w-auto !py-1 !text-xs"
            aria-label="每页显示条数"
            @change="loadObservations(true)"
          >
            <option :value="50">50 条/页</option>
            <option :value="100">100 条/页</option>
            <option :value="200">200 条/页</option>
          </select>
        </div>
      </template>

      <div class="grid grid-cols-1 sm:grid-cols-4 gap-3 items-end mb-3">
        <AppField label="按 person_id 筛选">
          <input
            v-model="obsFilter.person_id"
            class="admin-input"
            placeholder="可留空"
            @keydown.enter="loadObservations(true)"
          />
        </AppField>
        <AppField label="观察类型">
          <select v-model="obsFilter.kind" class="admin-select" @change="loadObservations(true)">
            <option value="">全部类型</option>
            <option value="boundary">boundary（边界 / 风控）</option>
            <option value="conflict">conflict（冲突）</option>
            <option value="interaction">interaction（互动）</option>
            <option value="repair">repair（修复）</option>
          </select>
        </AppField>
        <AppField label="撤回状态">
          <select v-model="obsFilter.retracted" class="admin-select" @change="loadObservations(true)">
            <option value="">全部状态</option>
            <option value="active">仅生效</option>
            <option value="retracted">仅已撤回</option>
          </select>
        </AppField>
        <div>
          <AppButton variant="secondary" block :loading="obsLoading" @click="loadObservations(true)">筛选</AppButton>
        </div>
      </div>

      <div v-if="observations.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>时间</th>
              <th>ID</th>
              <th>Person</th>
              <th>出处</th>
              <th>类型 / 判定</th>
              <th>Valence</th>
              <th>状态</th>
              <th>操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="o in observations" :key="o.id">
              <td class="whitespace-nowrap text-xs" style="color: var(--text-muted);">{{ formatTs(o.occurred_at) }}</td>
              <td><code class="inline-code">{{ o.id }}</code></td>
              <td>{{ o.person_id }}</td>
              <td>{{ o.audience }} {{ o.group_scope }}</td>
              <td>
                <StatusBadge :tone="o.kind === 'boundary' || o.kind === 'conflict' ? 'err' : 'info'">{{ o.kind }}</StatusBadge>
                <div v-if="o.judgment" class="text-[11px] mt-0.5" style="color: var(--text-muted);">
                  {{ o.judgment }}
                </div>
              </td>
              <td>{{ o.valence }}</td>
              <td><StatusBadge :tone="o.retracted ? 'warn' : 'ok'">{{ o.retracted ? '已撤回' : '生效' }}</StatusBadge></td>
              <td>
                <AppButton
                  v-if="!o.retracted"
                  variant="secondary"
                  size="sm"
                  :loading="busyKey === `obs:${o.id}`"
                  @click="retractObs(o.id)"
                >
                  撤回
                </AppButton>
                <span v-else class="text-xs" style="color: var(--text-muted);">已撤回</span>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无符合条件的社交观察记录。" />

      <div
        v-if="obsTotal > 0"
        class="flex flex-wrap items-center justify-between gap-2 mt-3 text-xs"
        style="color: var(--text-muted);"
      >
        <span>当前显示第 {{ obsRangeStart }} - {{ obsRangeEnd }} 条，共 {{ obsTotal }} 条</span>
        <div class="flex items-center gap-2">
          <AppButton
            variant="secondary"
            size="sm"
            :disabled="obsOffset <= 0 || obsLoading"
            @click="prevObservationsPage"
          >
            上一页
          </AppButton>
          <AppButton
            variant="secondary"
            size="sm"
            :disabled="!obsHasMore || obsLoading"
            @click="nextObservationsPage"
          >
            下一页
          </AppButton>
        </div>
      </div>
    </AppCard>
  </div>
</template>
