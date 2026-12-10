<script setup lang="ts">
import { RefreshCw } from 'lucide-vue-next';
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

interface WorldLifePayload {
  config?: Record<string, unknown>;
  config_updated_by?: string;
  map?: { world_id?: string };
  state?: {
    current_location_id?: string;
    presence?: string;
    energy_bp?: number;
    social_battery_bp?: number;
    hunger_bp?: number;
    last_meal_dish?: string;
    last_block_summary?: string;
    active_block?: { title?: string };
    sleep?: {
      phase?: string;
      sleep_pressure_bp?: number;
      sleep_debt_ms?: number;
      last_sleep_summary?: string;
    };
  };
  weather?: {
    anchor_label?: string;
    condition_label?: string;
    temp_c_tenths?: number;
    source?: string;
  };
  llm_budgets?: {
    budget_day?: string;
    daily_life_used?: number;
    daily_life_limit?: number;
    meal_used?: number;
    meal_limit?: number;
  };
  today_intentions?: Array<{ text: string; window: string; status: string }>;
  meals?: Array<{ local_date: string; meal_key: string; dish_name: string; description: string; used_fallback?: boolean }>;
  recent_diaries?: Array<{ local_date: string; diary_text: string; highlights?: string[] }>;
  external_locks?: Array<{
    lock_id: string;
    source: string;
    title: string;
    interruptibility: string;
    state: string;
    expires_at_ms: number;
  }>;
  deferrals?: Array<{
    conversation: string;
    reason_code: string;
    activity_summary: string;
    state: string;
    deferred_until_ms: number;
    interruption_note?: string;
  }>;
  recent_events?: Array<{ occurred_at: number; kind: string; detail: unknown }>;
}

interface GroupGatePayload {
  config?: {
    enabled?: boolean;
    keywords?: string[];
    keyword_bypass_require_mention?: boolean;
    random_reply_prob_bp?: number;
    random_bypass_require_mention?: boolean;
    min_message_chars?: number;
  };
  config_updated_by?: string;
  overrides?: Array<{
    group_id: string;
    effective?: { enabled?: boolean; keywords?: string[]; random_reply_prob_bp?: number };
  }>;
}

const loading = ref(false);
const savingWl = ref(false);
const savingGg = ref(false);
const busyKey = ref<string | null>(null);

const wlData = ref<WorldLifePayload>({});
const wlRawCfg = ref<Record<string, unknown>>({});
const ggData = ref<GroupGatePayload>({});
const legacyHead = ref<Record<string, unknown> | null>(null);
const legacyComms = ref<Array<{ id: string; beneficiary: string; state: string; condition_text: string }>>([]);

const wlForm = reactive({
  enabled: false,
  presence_delay_enabled: false,
  allow_close_urgent_interrupt: false,
  natural_closing_silence: false,
  weather_enabled: false,
  soft_busy_delay_min_ms: 120000,
  soft_busy_delay_max_ms: 480000,
  urgent_interrupt_min_messages: 3,
});

const ggForm = reactive({
  enabled: false,
  keyword_bypass_require_mention: false,
  random_bypass_require_mention: false,
  keywordsText: '',
  random_reply_prob_bp: 0,
  min_message_chars: 4,
});

const lockForm = reactive({
  lock_id: '',
  title: '',
  interruptibility: 'hard_busy',
  ttl_ms: 1800000,
});

const wlSnap = ref('');
const ggSnap = ref('');
const wlDirty = ref(false);
const ggDirty = ref(false);
const wlDirtyScope = useDirtyScope('world-life-cfg');
const ggDirtyScope = useDirtyScope('group-gate-cfg');

watch(
  wlForm,
  () => {
    if (!wlSnap.value) return;
    const d = JSON.stringify(wlForm) !== wlSnap.value;
    wlDirty.value = d;
    wlDirtyScope.setDirty(d);
  },
  { deep: true },
);

watch(
  ggForm,
  () => {
    if (!ggSnap.value) return;
    const d = JSON.stringify(ggForm) !== ggSnap.value;
    ggDirty.value = d;
    ggDirtyScope.setDirty(d);
  },
  { deep: true },
);

const kpis = computed<KpiItem[]>(() => {
  const d = wlData.value;
  const st = d.state ?? {};
  const sl = st.sleep ?? {};
  const w = d.weather;
  const weatherVal = w
    ? `${w.anchor_label ?? ''} ${w.condition_label ?? ''} ${((w.temp_c_tenths ?? 0) / 10).toFixed(1)}°C (${w.source ?? '-'})`
    : '未拉取';
  return [
    { label: '世界 ID', value: d.map?.world_id ?? '-' },
    { label: '当前位置', value: st.current_location_id ?? '-' },
    { label: '在场态', value: st.presence ?? '-', tone: 'info' },
    { label: '睡眠阶段', value: sl.phase ?? '-' },
    { label: '精力 / 社交电量', value: `${st.energy_bp ?? '-'} / ${st.social_battery_bp ?? '-'}` },
    { label: '饥饿 / 最近一餐', value: `${st.hunger_bp ?? 0} bp / ${st.last_meal_dish ?? '-'}` },
    {
      label: '睡眠压力 / 债(分)',
      value: `${sl.sleep_pressure_bp ?? '-'} / ${Math.round((sl.sleep_debt_ms ?? 0) / 60000)}`,
    },
    { label: '当前活动', value: st.active_block?.title ?? '空闲' },
    { label: '天气锚点', value: weatherVal },
  ];
});

const summaryLine = computed(() => {
  const sl = wlData.value.state?.sleep;
  const st = wlData.value.state;
  const parts: string[] = [];
  if (sl?.last_sleep_summary) parts.push(`睡眠摘要：${sl.last_sleep_summary}`);
  if (st?.last_block_summary) parts.push(`上一活动：${st.last_block_summary}`);
  return parts.join(' | ');
});

async function loadWorldLife(): Promise<void> {
  loading.value = true;
  try {
    const [d, gg, legacyWorld, legacyCm] = await Promise.all([
      apiFetch<WorldLifePayload>('/api/admin/world-life'),
      apiFetch<GroupGatePayload>('/api/admin/group-gate').catch(() => null),
      apiFetch<{ head?: Record<string, unknown> }>('/api/admin/world/overview').catch(() => null),
      apiFetch<{ commitments?: Array<{ id: string; beneficiary: string; state: string; condition_text: string }> }>(
        '/api/admin/world/commitments',
      ).catch(() => null),
    ]);
    wlData.value = d;
    const cfg = (d.config ?? {}) as Record<string, unknown>;
    wlRawCfg.value = JSON.parse(JSON.stringify(cfg)) as Record<string, unknown>;
    const extAnchor = (cfg.external_anchor ?? {}) as Record<string, unknown>;
    wlForm.enabled = Boolean(cfg.enabled);
    wlForm.presence_delay_enabled = Boolean(cfg.presence_delay_enabled);
    wlForm.allow_close_urgent_interrupt = Boolean(cfg.allow_close_urgent_interrupt);
    wlForm.natural_closing_silence = Boolean(cfg.natural_closing_silence);
    wlForm.weather_enabled = Boolean(extAnchor.weather_enabled);
    wlForm.soft_busy_delay_min_ms = Number(cfg.soft_busy_delay_min_ms ?? 120000);
    wlForm.soft_busy_delay_max_ms = Number(cfg.soft_busy_delay_max_ms ?? 480000);
    wlForm.urgent_interrupt_min_messages = Number(cfg.urgent_interrupt_min_messages ?? 3);
    wlSnap.value = JSON.stringify(wlForm);
    wlDirty.value = false;
    wlDirtyScope.setDirty(false);

    if (gg) {
      ggData.value = gg;
      const gcfg = gg.config ?? {};
      ggForm.enabled = Boolean(gcfg.enabled);
      ggForm.keyword_bypass_require_mention = Boolean(gcfg.keyword_bypass_require_mention);
      ggForm.random_bypass_require_mention = Boolean(gcfg.random_bypass_require_mention);
      ggForm.keywordsText = (gcfg.keywords ?? []).join(', ');
      ggForm.random_reply_prob_bp = gcfg.random_reply_prob_bp ?? 0;
      ggForm.min_message_chars = gcfg.min_message_chars ?? 4;
      ggSnap.value = JSON.stringify(ggForm);
      ggDirty.value = false;
      ggDirtyScope.setDirty(false);
    }

    legacyHead.value = legacyWorld?.head ?? null;
    legacyComms.value = legacyCm?.commitments ?? [];
  } catch (err) {
    if (errorMessage(err) !== 'unauthorized') {
      toastError(`加载世界与生活失败：${errorMessage(err)}`);
    }
  } finally {
    loading.value = false;
  }
}

async function saveWorldLifeConfig(): Promise<void> {
  savingWl.value = true;
  try {
    const cfg = JSON.parse(JSON.stringify(wlRawCfg.value)) as Record<string, unknown>;
    cfg.enabled = wlForm.enabled;
    cfg.presence_delay_enabled = wlForm.presence_delay_enabled;
    cfg.allow_close_urgent_interrupt = wlForm.allow_close_urgent_interrupt;
    cfg.natural_closing_silence = wlForm.natural_closing_silence;
    cfg.soft_busy_delay_min_ms = Number(wlForm.soft_busy_delay_min_ms) || 120000;
    cfg.soft_busy_delay_max_ms = Number(wlForm.soft_busy_delay_max_ms) || 480000;
    cfg.urgent_interrupt_min_messages = Number(wlForm.urgent_interrupt_min_messages) || 3;
    const ext =
      cfg.external_anchor && typeof cfg.external_anchor === 'object'
        ? (cfg.external_anchor as Record<string, unknown>)
        : {};
    ext.weather_enabled = wlForm.weather_enabled;
    cfg.external_anchor = ext;

    await apiFetch('/api/admin/world-life/config', { method: 'PUT', body: JSON.stringify(cfg) });
    toastSuccess('世界与生活配置已保存');
    await loadWorldLife();
  } catch (err) {
    toastError(`保存失败：${errorMessage(err)}`);
  } finally {
    savingWl.value = false;
  }
}

async function wakePendingAll(): Promise<void> {
  busyKey.value = 'wake';
  try {
    const res = await apiFetch<{ woken?: number }>('/api/admin/world-life/wake-pending', {
      method: 'POST',
      body: JSON.stringify({}),
    });
    toastSuccess(`已手动唤醒挂起消息数：${res.woken ?? 0}`);
    await loadWorldLife();
  } catch (err) {
    toastError(`唤醒失败：${errorMessage(err)}`);
  } finally {
    busyKey.value = null;
  }
}

async function stepDaily(): Promise<void> {
  busyKey.value = 'step-daily';
  try {
    const res = await apiFetch<{ diary_written?: boolean; intentions_planned?: number; meal_dish?: string }>(
      '/api/admin/world-life/step-daily',
      { method: 'POST', body: JSON.stringify({}) },
    );
    toastSuccess(
      `日常结算完成：日记=${String(res.diary_written ?? false)} 意图=${res.intentions_planned ?? 0} 餐食=${res.meal_dish ?? '-'}`,
    );
    await loadWorldLife();
  } catch (err) {
    toastError(`结算失败：${errorMessage(err)}`);
  } finally {
    busyKey.value = null;
  }
}

async function saveGroupGate(): Promise<void> {
  savingGg.value = true;
  try {
    const keywords = ggForm.keywordsText
      .split(/[,，]/)
      .map((s) => s.trim())
      .filter(Boolean);
    await apiFetch('/api/admin/group-gate/config', {
      method: 'PUT',
      body: JSON.stringify({
        enabled: ggForm.enabled,
        keywords,
        keyword_bypass_require_mention: ggForm.keyword_bypass_require_mention,
        keyword_respect_cooldown: true,
        random_reply_prob_bp: Number(ggForm.random_reply_prob_bp) || 0,
        random_bypass_require_mention: ggForm.random_bypass_require_mention,
        min_message_chars: Number(ggForm.min_message_chars) || 4,
        prob_max_fatigue_milli: 1500,
      }),
    });
    toastSuccess('群聊轻门控配置已保存');
    await loadWorldLife();
  } catch (err) {
    toastError(`保存群门控失败：${errorMessage(err)}`);
  } finally {
    savingGg.value = false;
  }
}

async function deleteGroupGateOverride(gid: string): Promise<void> {
  busyKey.value = `gg-ov:${gid}`;
  try {
    await apiFetch(`/api/admin/group-gate/groups/${encodeURIComponent(gid)}`, { method: 'DELETE' });
    toastSuccess('已恢复该群默认门控');
    await loadWorldLife();
  } catch (err) {
    toastError(`操作失败：${errorMessage(err)}`);
  } finally {
    busyKey.value = null;
  }
}

async function acquireLock(): Promise<void> {
  const lockId = lockForm.lock_id.trim();
  const title = lockForm.title.trim();
  if (!lockId || !title) {
    toastError('请填写 lock_id 与活动标题');
    return;
  }
  busyKey.value = 'acq-lock';
  try {
    await apiFetch('/api/admin/world-life/external-lock', {
      method: 'POST',
      body: JSON.stringify({
        lock_id: lockId,
        source: 'admin',
        title,
        interruptibility: lockForm.interruptibility,
        ttl_ms: Number(lockForm.ttl_ms) || 1800000,
        share_summary: `正在${title}`,
      }),
    });
    lockForm.lock_id = '';
    lockForm.title = '';
    toastSuccess('外部活动锁已生效');
    await loadWorldLife();
  } catch (err) {
    toastError(`获取外部锁失败：${errorMessage(err)}`);
  } finally {
    busyKey.value = null;
  }
}

async function releaseLock(lockId: string): Promise<void> {
  busyKey.value = `rel:${lockId}`;
  try {
    await apiFetch(`/api/admin/world-life/external-lock/${encodeURIComponent(lockId)}`, { method: 'DELETE' });
    toastSuccess('外部活动锁已释放');
    await loadWorldLife();
  } catch (err) {
    toastError(`释放失败：${errorMessage(err)}`);
  } finally {
    busyKey.value = null;
  }
}

onMounted(() => {
  void loadWorldLife();
});
</script>

<template>
  <div>
    <div class="flex justify-end mb-4">
      <AppButton variant="secondary" size="sm" :loading="loading" @click="loadWorldLife">
        <RefreshCw class="h-3.5 w-3.5" />
        刷新世界与生活
      </AppButton>
    </div>

    <AppCard title="当前时空与睡眠状态" subtitle="实时位置、在场态、生理精力、饥饿度、睡眠债与外部天气锚点">
      <KpiGrid :items="kpis" />
      <p v-if="summaryLine" class="text-xs m-0" style="color: var(--text-muted);">{{ summaryLine }}</p>
    </AppCard>

    <AppCard
      title="世界生活热配置"
      subtitle="路径与天气端点启动锁定；运行期参数可热更新"
      :dirty="wlDirty"
    >
      <template #actions>
        <StatusBadge>updated_by: {{ wlData.config_updated_by ?? '-' }}</StatusBadge>
      </template>

      <div class="flex flex-wrap gap-2 mb-3">
        <label class="admin-checkbox"><input v-model="wlForm.enabled" type="checkbox" /> 启用真实世界与生活线</label>
        <label class="admin-checkbox"><input v-model="wlForm.presence_delay_enabled" type="checkbox" /> 启用真忙/真睡在场延迟</label>
        <label class="admin-checkbox"><input v-model="wlForm.allow_close_urgent_interrupt" type="checkbox" /> 允许高亲密连续急事有限打断</label>
        <label class="admin-checkbox"><input v-model="wlForm.natural_closing_silence" type="checkbox" /> 启用私聊自然收尾静默候选</label>
        <label class="admin-checkbox"><input v-model="wlForm.weather_enabled" type="checkbox" /> 启用外部 Open-Meteo 天气锚定</label>
      </div>

      <div class="grid grid-cols-1 sm:grid-cols-3 gap-3 mb-3">
        <AppField label="SoftBusy 最小延迟（毫秒）">
          <input v-model.number="wlForm.soft_busy_delay_min_ms" type="number" min="0" class="admin-input" />
        </AppField>
        <AppField label="SoftBusy 最大延迟（毫秒）">
          <input v-model.number="wlForm.soft_busy_delay_max_ms" type="number" min="0" class="admin-input" />
        </AppField>
        <AppField label="急事打断最少连发条数">
          <input v-model.number="wlForm.urgent_interrupt_min_messages" type="number" min="1" class="admin-input" />
        </AppField>
      </div>

      <div class="flex flex-wrap gap-2">
        <AppButton :loading="savingWl" @click="saveWorldLifeConfig">保存世界配置</AppButton>
        <AppButton variant="secondary" :loading="busyKey === 'wake'" @click="wakePendingAll">
          立即唤醒全部挂起消息
        </AppButton>
        <AppButton variant="secondary" :loading="busyKey === 'step-daily'" @click="stepDaily">
          结算今日意图 / 日记 / 饮食
        </AppButton>
      </div>
    </AppCard>

    <AppCard title="饮食规划、今日意图与昨日日记" subtitle="独立每日 LLM 预算隔离">
      <div class="text-xs mb-3" style="color: var(--text-muted);">
        今日（{{ wlData.llm_budgets?.budget_day ?? '-' }}）独立预算：
        <code class="inline-code">daily_life {{ wlData.llm_budgets?.daily_life_used ?? 0 }}/{{ wlData.llm_budgets?.daily_life_limit ?? 4 }}</code>
        <code class="inline-code ml-1.5">meal {{ wlData.llm_budgets?.meal_used ?? 0 }}/{{ wlData.llm_budgets?.meal_limit ?? 6 }}</code>
      </div>

      <h4 class="text-xs font-semibold mb-1.5 mt-0" style="color: var(--accent-text);">今日意图</h4>
      <div v-if="wlData.today_intentions?.length" class="admin-table-wrap mb-3">
        <table class="admin-table">
          <thead>
            <tr><th>今日意图</th><th>时段</th><th>状态</th></tr>
          </thead>
          <tbody>
            <tr v-for="(i, idx) in wlData.today_intentions" :key="idx">
              <td>{{ i.text }}</td>
              <td>{{ i.window }}</td>
              <td><StatusBadge tone="info">{{ i.status }}</StatusBadge></td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="今日尚未生成生活意图。" class="mb-3" />

      <h4 class="text-xs font-semibold mb-1.5" style="color: var(--accent-text);">近期餐食</h4>
      <div v-if="wlData.meals?.length" class="admin-table-wrap mb-3">
        <table class="admin-table">
          <thead>
            <tr><th>日期</th><th>餐次</th><th>菜名</th><th>描述</th><th>来源</th></tr>
          </thead>
          <tbody>
            <tr v-for="(m, idx) in wlData.meals" :key="idx">
              <td>{{ m.local_date }}</td>
              <td>{{ m.meal_key }}</td>
              <td>{{ m.dish_name }}</td>
              <td>{{ m.description }}</td>
              <td><StatusBadge :tone="m.used_fallback ? 'warn' : 'ok'">{{ m.used_fallback ? 'fallback' : 'llm' }}</StatusBadge></td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无餐食记录。" class="mb-3" />

      <h4 class="text-xs font-semibold mb-1.5" style="color: var(--accent-text);">近期日记</h4>
      <div v-if="wlData.recent_diaries?.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr><th>日记日期</th><th>正文</th><th>高光</th></tr>
          </thead>
          <tbody>
            <tr v-for="(dr, idx) in wlData.recent_diaries" :key="idx">
              <td class="whitespace-nowrap">{{ dr.local_date }}</td>
              <td>{{ dr.diary_text }}</td>
              <td>{{ (dr.highlights ?? []).join(' / ') || '-' }}</td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无日记记录。" />
    </AppCard>

    <AppCard
      title="群聊关键词直通与概率轻门控（group_gate）"
      subtitle="配置群聊触发关键词、概率万分比与最小字数门槛"
      :dirty="ggDirty"
    >
      <template #actions>
        <StatusBadge>updated_by: {{ ggData.config_updated_by ?? '-' }}</StatusBadge>
      </template>

      <div class="flex flex-wrap gap-2 mb-3">
        <label class="admin-checkbox"><input v-model="ggForm.enabled" type="checkbox" /> 启用群聊轻门控</label>
        <label class="admin-checkbox"><input v-model="ggForm.keyword_bypass_require_mention" type="checkbox" /> 关键词穿透 @ 要求</label>
        <label class="admin-checkbox"><input v-model="ggForm.random_bypass_require_mention" type="checkbox" /> 概率门控穿透 @ 要求</label>
      </div>

      <div class="grid grid-cols-1 sm:grid-cols-4 gap-3 items-end mb-3">
        <AppField label="触发关键词" hint="逗号分隔，留空=无" span2>
          <input v-model="ggForm.keywordsText" class="admin-input" placeholder="如 咖啡, 晚安" />
        </AppField>
        <AppField label="随机回复概率（万分比）" hint="0..10000">
          <input v-model.number="ggForm.random_reply_prob_bp" type="number" min="0" max="10000" class="admin-input" />
        </AppField>
        <AppField label="最小有效字数">
          <input v-model.number="ggForm.min_message_chars" type="number" min="0" class="admin-input" />
        </AppField>
      </div>

      <div class="mb-3">
        <AppButton :loading="savingGg" @click="saveGroupGate">保存群门控配置</AppButton>
      </div>

      <div v-if="ggData.overrides?.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr><th>群号</th><th>生效开关</th><th>关键词</th><th>概率 (bp)</th><th>操作</th></tr>
          </thead>
          <tbody>
            <tr v-for="o in ggData.overrides" :key="o.group_id">
              <td><code class="inline-code">{{ o.group_id }}</code></td>
              <td><StatusBadge :tone="o.effective?.enabled ? 'ok' : 'neutral'">{{ o.effective?.enabled ? '开' : '关' }}</StatusBadge></td>
              <td>{{ (o.effective?.keywords ?? []).join(', ') || '-' }}</td>
              <td>{{ o.effective?.random_reply_prob_bp ?? 0 }}</td>
              <td>
                <AppButton
                  variant="secondary"
                  size="sm"
                  :loading="busyKey === `gg-ov:${o.group_id}`"
                  @click="deleteGroupGateOverride(o.group_id)"
                >
                  恢复默认
                </AppButton>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </AppCard>

    <AppCard title="外部实况活动锁（如 Minecraft / MCP 占用）" subtitle="模拟或接管外部长耗时活动状态">
      <div class="grid grid-cols-1 sm:grid-cols-5 gap-3 items-end mb-3">
        <AppField label="lock_id">
          <input v-model="lockForm.lock_id" class="admin-input" placeholder="如 mc:live" />
        </AppField>
        <AppField label="活动名称">
          <input v-model="lockForm.title" class="admin-input" placeholder="如 玩 Minecraft" />
        </AppField>
        <AppField label="打断等级">
          <select v-model="lockForm.interruptibility" class="admin-select">
            <option value="hard_busy">hard_busy（真忙不回）</option>
            <option value="soft_busy">soft_busy（轻度延迟）</option>
          </select>
        </AppField>
        <AppField label="TTL（毫秒）">
          <input v-model.number="lockForm.ttl_ms" type="number" min="1000" class="admin-input" />
        </AppField>
        <div>
          <AppButton :loading="busyKey === 'acq-lock'" block @click="acquireLock">获取外部锁</AppButton>
        </div>
      </div>

      <div v-if="wlData.external_locks?.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr><th>lock_id</th><th>来源</th><th>标题</th><th>等级</th><th>状态</th><th>到期</th><th>操作</th></tr>
          </thead>
          <tbody>
            <tr v-for="l in wlData.external_locks" :key="l.lock_id">
              <td><code class="inline-code">{{ l.lock_id }}</code></td>
              <td>{{ l.source }}</td>
              <td>{{ l.title }}</td>
              <td>{{ l.interruptibility }}</td>
              <td><StatusBadge :tone="l.state === 'active' ? 'ok' : 'neutral'">{{ l.state }}</StatusBadge></td>
              <td class="whitespace-nowrap">{{ formatTs(l.expires_at_ms) }}</td>
              <td>
                <AppButton
                  v-if="l.state === 'active'"
                  variant="secondary"
                  size="sm"
                  :loading="busyKey === `rel:${l.lock_id}`"
                  @click="releaseLock(l.lock_id)"
                >
                  释放
                </AppButton>
                <span v-else>-</span>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="当前无外部活动锁。" />
    </AppCard>

    <AppCard title="延迟挂起与近期世界事件" subtitle="查看 inbox_presence_deferrals 队列与近期状态迁移">
      <h4 class="text-xs font-semibold mb-1.5 mt-0" style="color: var(--accent-text);">延迟挂起与打断记录</h4>
      <div v-if="wlData.deferrals?.length" class="admin-table-wrap mb-4">
        <table class="admin-table">
          <thead>
            <tr><th>会话</th><th>原因</th><th>活动</th><th>状态</th><th>截止</th><th>打断说明</th></tr>
          </thead>
          <tbody>
            <tr v-for="(x, idx) in wlData.deferrals" :key="idx">
              <td><code class="inline-code">{{ x.conversation }}</code></td>
              <td>{{ x.reason_code }}</td>
              <td>{{ x.activity_summary }}</td>
              <td><StatusBadge>{{ x.state }}</StatusBadge></td>
              <td class="whitespace-nowrap">{{ formatTs(x.deferred_until_ms) }}</td>
              <td>{{ x.interruption_note || '-' }}</td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="当前无延迟挂起消息。" class="mb-4" />

      <h4 class="text-xs font-semibold mb-1.5" style="color: var(--accent-text);">近期世界生活事件</h4>
      <div v-if="wlData.recent_events?.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr><th>时间</th><th>类型</th><th>详情</th></tr>
          </thead>
          <tbody>
            <tr v-for="(e, idx) in wlData.recent_events" :key="idx">
              <td class="whitespace-nowrap">{{ formatTs(e.occurred_at) }}</td>
              <td><StatusBadge tone="info">{{ e.kind }}</StatusBadge></td>
              <td><code class="inline-code break-all">{{ JSON.stringify(e.detail) }}</code></td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无世界生活事件。" />
    </AppCard>

    <!-- Collapsible Legacy World Head & Commitments -->
    <details
      class="rounded-xl border p-4 mb-4"
      style="background: var(--surface); border-color: var(--border);"
    >
      <summary class="cursor-pointer font-semibold text-sm">
        世界基元只读摘要与承诺日历（world_head / world_commitments）
      </summary>
      <div class="mt-3 text-xs" style="color: var(--text-secondary);">
        <span v-if="legacyHead">
          <strong>{{ legacyHead.display_name || 'Silian' }}</strong> · 时区 {{ legacyHead.timezone || '-' }} ·
          本地小时 {{ legacyHead.local_hour ?? '-' }} · world_rev={{ legacyHead.world_rev ?? 0 }}
        </span>
        <span v-else>暂无 world_head 摘要</span>
      </div>
      <h4 class="text-xs font-semibold mt-3 mb-2" style="color: var(--accent-text);">承诺日历（world_commitments）</h4>
      <div v-if="legacyComms.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr><th>ID</th><th>受益人</th><th>状态</th><th>内容</th></tr>
          </thead>
          <tbody>
            <tr v-for="c in legacyComms" :key="c.id">
              <td><code class="inline-code">{{ c.id }}</code></td>
              <td>{{ c.beneficiary }}</td>
              <td><StatusBadge>{{ c.state }}</StatusBadge></td>
              <td>{{ c.condition_text }}</td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无承诺记录。" />
    </details>
  </div>
</template>
