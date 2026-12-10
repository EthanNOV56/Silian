<script setup lang="ts">
import { Play, RefreshCw } from 'lucide-vue-next';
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

interface PeerState {
  peer_id: string;
  conversation: string;
  unreplied_streak: number;
  sent_count: number;
  shadow_count: number;
  last_proactive_at_ms?: number;
  last_inbound_at_ms?: number;
}

interface CandidateRow {
  candidate_id: string;
  peer_id: string;
  trigger_kind: string;
  topic: string;
  state: string;
  draft_text?: string;
  outcome_reason?: string;
}

const loading = ref(false);
const saving = ref(false);
const stepping = ref(false);
const cancellingId = ref<string | null>(null);

const rawCfg = ref<Record<string, unknown>>({});
const updatedBy = ref('-');
const peers = ref<PeerState[]>([]);
const candidates = ref<CandidateRow[]>([]);

const form = reactive({
  enabled: false,
  mode: 'shadow',
  peersText: '',
  daily_budget: 3,
  max_unreplied_streak: 2,
  quiet_start_hour: 23,
  quiet_end_hour: 7,
  enable_follow_up: false,
  enable_life_spillover: false,
  enable_commitment_reminder: false,
  enable_idle_checkin: false,
});

const snap = ref('');
const dirty = ref(false);
const dirtyScope = useDirtyScope('proactive-cfg');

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

async function loadProactive(): Promise<void> {
  loading.value = true;
  try {
    const d = await apiFetch<{
      config?: Record<string, unknown>;
      config_updated_by?: string;
      peers?: PeerState[];
      candidates?: CandidateRow[];
    }>('/api/admin/proactive-companion');
    const c = d.config ?? {};
    rawCfg.value = JSON.parse(JSON.stringify(c)) as Record<string, unknown>;
    updatedBy.value = d.config_updated_by ?? '-';
    form.enabled = Boolean(c.enabled);
    form.mode = typeof c.mode === 'string' ? c.mode : 'shadow';
    form.peersText = Array.isArray(c.allowed_private_peers)
      ? c.allowed_private_peers.map((x) => String(x)).join(', ')
      : '';
    form.daily_budget = Number(c.daily_budget ?? 3);
    form.max_unreplied_streak = Number(c.max_unreplied_streak ?? 2);
    form.quiet_start_hour = Number(c.quiet_start_hour ?? 23);
    form.quiet_end_hour = Number(c.quiet_end_hour ?? 7);
    form.enable_follow_up = Boolean(c.enable_follow_up);
    form.enable_life_spillover = Boolean(c.enable_life_spillover);
    form.enable_commitment_reminder = Boolean(c.enable_commitment_reminder);
    form.enable_idle_checkin = Boolean(c.enable_idle_checkin);
    snap.value = JSON.stringify(form);
    dirty.value = false;
    dirtyScope.setDirty(false);

    peers.value = d.peers ?? [];
    candidates.value = d.candidates ?? [];
  } catch (err) {
    if (errorMessage(err) !== 'unauthorized') {
      toastError(`加载主动消息失败：${errorMessage(err)}`);
    }
  } finally {
    loading.value = false;
  }
}

async function saveConfig(): Promise<void> {
  saving.value = true;
  try {
    const cfg = JSON.parse(JSON.stringify(rawCfg.value)) as Record<string, unknown>;
    cfg.enabled = form.enabled;
    cfg.mode = form.mode;
    cfg.allowed_private_peers = form.peersText
      .split(/[,，]/)
      .map((s) => s.trim())
      .filter(Boolean);
    cfg.daily_budget = Number(form.daily_budget) || 3;
    cfg.max_unreplied_streak = Number(form.max_unreplied_streak) || 2;
    cfg.quiet_start_hour = Number(form.quiet_start_hour);
    cfg.quiet_end_hour = Number(form.quiet_end_hour);
    cfg.enable_follow_up = form.enable_follow_up;
    cfg.enable_life_spillover = form.enable_life_spillover;
    cfg.enable_commitment_reminder = form.enable_commitment_reminder;
    cfg.enable_idle_checkin = form.enable_idle_checkin;

    await apiFetch('/api/admin/proactive-companion/config', {
      method: 'PUT',
      body: JSON.stringify(cfg),
    });
    toastSuccess('主动消息配置已保存');
    await loadProactive();
  } catch (err) {
    toastError(`保存失败：${errorMessage(err)}`);
  } finally {
    saving.value = false;
  }
}

async function stepNow(): Promise<void> {
  stepping.value = true;
  try {
    const r = await apiFetch<{ scanned?: number; state?: string }>('/api/admin/proactive-companion/step', {
      method: 'POST',
    });
    toastSuccess(`扫描 ${r.scanned ?? 0} 条，处理状态：${r.state ?? '无到期候选'}`);
    await loadProactive();
  } catch (err) {
    toastError(`执行扫描失败：${errorMessage(err)}`);
  } finally {
    stepping.value = false;
  }
}

async function cancelCandidate(c: CandidateRow): Promise<void> {
  const ok = await confirmAction({
    title: '取消该主动消息候选？',
    message: `目标 ${c.peer_id}，主题「${c.topic}」。取消后不再触发发送。`,
    confirmLabel: '确认取消',
    danger: true,
  });
  if (!ok) return;
  cancellingId.value = c.candidate_id;
  try {
    await apiFetch(`/api/admin/proactive-companion/candidates/${encodeURIComponent(c.candidate_id)}`, {
      method: 'DELETE',
    });
    toastSuccess('候选已取消');
    await loadProactive();
  } catch (err) {
    toastError(`取消失败：${errorMessage(err)}`);
  } finally {
    cancellingId.value = null;
  }
}

onMounted(() => {
  void loadProactive();
});
</script>

<template>
  <div>
    <div class="flex justify-end gap-2 mb-4">
      <AppButton variant="secondary" size="sm" :loading="loading" @click="loadProactive">
        <RefreshCw class="h-3.5 w-3.5" />
        刷新
      </AppButton>
      <AppButton size="sm" :loading="stepping" @click="stepNow">
        <Play class="h-3.5 w-3.5" />
        立即扫描并评估一次
      </AppButton>
    </div>

    <AppCard
      title="白名单、模式与退避配置"
      subtitle="默认关闭或 Shadow 观测模式；开启 send 后需复核通过才会真实外发"
      :dirty="dirty"
    >
      <template #actions>
        <StatusBadge>updated_by: {{ updatedBy }}</StatusBadge>
      </template>

      <div class="flex flex-wrap items-center gap-3 mb-3">
        <label class="admin-checkbox"><input v-model="form.enabled" type="checkbox" /> 启用主动消息引擎</label>
        <div class="min-w-[260px]">
          <select v-model="form.mode" class="admin-select" aria-label="运行模式">
            <option value="off">off（关闭）</option>
            <option value="shadow">shadow（仅拟稿观测不外发）</option>
            <option value="send">send（审核通过后真实发送）</option>
          </select>
        </div>
      </div>

      <div class="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-5 gap-3 mb-3">
        <AppField label="白名单私聊 peer_id" hint="逗号分隔，空=关闭" span2>
          <input v-model="form.peersText" class="admin-input" placeholder="如 10001, 10002" />
        </AppField>
        <AppField label="每日预算（条）">
          <input v-model.number="form.daily_budget" type="number" min="0" class="admin-input" />
        </AppField>
        <AppField label="未回复暂停阈值">
          <input v-model.number="form.max_unreplied_streak" type="number" min="1" class="admin-input" />
        </AppField>
        <div class="grid grid-cols-2 gap-2">
          <AppField label="安静开始（时）" hint="0..23">
            <input v-model.number="form.quiet_start_hour" type="number" min="0" max="23" class="admin-input" />
          </AppField>
          <AppField label="安静结束（时）" hint="0..23">
            <input v-model.number="form.quiet_end_hour" type="number" min="0" max="23" class="admin-input" />
          </AppField>
        </div>
      </div>

      <div class="flex flex-wrap gap-2 mb-3">
        <label class="admin-checkbox"><input v-model="form.enable_follow_up" type="checkbox" /> 记挂跟进</label>
        <label class="admin-checkbox"><input v-model="form.enable_life_spillover" type="checkbox" /> 生活溢出</label>
        <label class="admin-checkbox"><input v-model="form.enable_commitment_reminder" type="checkbox" /> 承诺确认</label>
        <label class="admin-checkbox"><input v-model="form.enable_idle_checkin" type="checkbox" /> 低频破冰</label>
      </div>

      <AppButton :loading="saving" @click="saveConfig">保存主动配置</AppButton>
    </AppCard>

    <AppCard title="白名单联系人退避与计数状态" subtitle="监控连续未回次数与今日实发 / Shadow 次数">
      <div v-if="peers.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>peer_id</th>
              <th>会话</th>
              <th>连续未回</th>
              <th>今日实发</th>
              <th>今日 Shadow</th>
              <th>最近主动</th>
              <th>最近入站</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="p in peers" :key="p.peer_id">
              <td><code class="inline-code">{{ p.peer_id }}</code></td>
              <td><code class="inline-code">{{ p.conversation }}</code></td>
              <td><StatusBadge :tone="p.unreplied_streak > 0 ? 'warn' : 'ok'">{{ p.unreplied_streak }}</StatusBadge></td>
              <td>{{ p.sent_count }}</td>
              <td>{{ p.shadow_count }}</td>
              <td class="whitespace-nowrap">{{ formatTs(p.last_proactive_at_ms) }}</td>
              <td class="whitespace-nowrap">{{ formatTs(p.last_inbound_at_ms) }}</td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无白名单联系人计数状态。" />
    </AppCard>

    <AppCard title="Shadow / Send 主动候选与拟稿时间线" subtitle="待触发的候选可在此手动取消">
      <div v-if="candidates.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>目标</th>
              <th>动机</th>
              <th>主题</th>
              <th>状态</th>
              <th>拟稿正文</th>
              <th>原因</th>
              <th>操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="c in candidates" :key="c.candidate_id">
              <td><code class="inline-code">{{ c.peer_id }}</code></td>
              <td><StatusBadge tone="info">{{ c.trigger_kind }}</StatusBadge></td>
              <td>{{ c.topic }}</td>
              <td>
                <StatusBadge :tone="c.state === 'sent' ? 'ok' : c.state === 'pending' ? 'warn' : 'neutral'">
                  {{ c.state }}
                </StatusBadge>
              </td>
              <td class="max-w-[320px] break-words">{{ c.draft_text || '-' }}</td>
              <td>{{ c.outcome_reason || '-' }}</td>
              <td>
                <AppButton
                  v-if="c.state === 'pending'"
                  variant="danger"
                  size="sm"
                  :loading="cancellingId === c.candidate_id"
                  @click="cancelCandidate(c)"
                >
                  取消
                </AppButton>
                <span v-else>-</span>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无主动消息候选记录。" />
    </AppCard>
  </div>
</template>
