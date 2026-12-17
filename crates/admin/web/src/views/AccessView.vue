<script setup lang="ts">
import { RefreshCw, X } from 'lucide-vue-next';
import { computed, onMounted, reactive, ref } from 'vue';
import AppButton from '@/components/ui/AppButton.vue';
import AppCard from '@/components/ui/AppCard.vue';
import AppField from '@/components/ui/AppField.vue';
import EmptyState from '@/components/ui/EmptyState.vue';
import StatusBadge from '@/components/ui/StatusBadge.vue';
import { apiFetch, errorMessage, formatTs } from '@/lib/api';
import { confirmAction } from '@/lib/confirm';
import { toastError, toastSuccess } from '@/lib/toast';

interface AccessRequest {
  peer_kind: string;
  peer_id: string;
  last_sender_id?: string;
  hit_count: number;
  status: string;
}

interface PrivateAllow {
  user_id: string;
  feature: string;
  enabled: boolean;
  note?: string;
}

interface GroupAllow {
  group_id: string;
  enabled: boolean;
  require_mention: boolean;
  natural_join: boolean;
  member_count: number;
  member_sync_ok: boolean;
}

interface SafetyActor {
  actor_id: string;
  blocked: boolean;
  active_cooldown: boolean;
  strike_count: number;
  last_reason?: string;
}

interface SecurityEvent {
  at_ms: number;
  kind: string;
  detail: string;
}

const loading = ref(false);
const busyKey = ref<string | null>(null);

const policy = reactive({
  private_chat_enabled: false,
  auto_record_pending: true,
});
const owners = ref<string[]>([]);
const requests = ref<AccessRequest[]>([]);
const privateList = ref<PrivateAllow[]>([]);
const groupList = ref<GroupAllow[]>([]);
const safetyActors = ref<SafetyActor[]>([]);
const securityEvents = ref<SecurityEvent[]>([]);

const newOwnerId = ref('');
const privForm = reactive({ user_id: '', feature: 'chat', note: '' });
const grpForm = reactive({
  group_id: '',
  require_mention: false,
  natural_join: true,
  cooldown_ms: 0,
  note: '',
});
const safeForm = reactive({ actor_id: '', cooldown_minutes: '', note: '' });

const enabledGroups = computed(
  () => new Set(groupList.value.filter((g) => g.enabled).map((g) => g.group_id)),
);
const enabledPrivChat = computed(
  () =>
    new Set(
      privateList.value
        .filter((p) => p.enabled && p.feature === 'chat')
        .map((p) => p.user_id),
    ),
);

function requestState(r: AccessRequest): 'approved_active' | 'approved_disabled' | 'ignored' | 'pending' {
  const active =
    r.peer_kind === 'group'
      ? enabledGroups.value.has(r.peer_id)
      : enabledPrivChat.value.has(r.peer_id);
  if (r.status === 'approved' && active) return 'approved_active';
  if (r.status === 'approved' && !active) return 'approved_disabled';
  if (r.status === 'ignored') return 'ignored';
  return 'pending';
}

async function loadAccess(): Promise<void> {
  loading.value = true;
  try {
    const [a, s] = await Promise.all([
      apiFetch<{
        policy?: { private_chat_enabled?: boolean; auto_record_pending?: boolean };
        owners?: string[];
        access_requests?: AccessRequest[];
        private_allowlist?: PrivateAllow[];
        group_allowlist?: GroupAllow[];
      }>('/api/admin/access'),
      apiFetch<{ actors?: SafetyActor[]; security_events?: SecurityEvent[] }>('/api/admin/safety/actors'),
    ]);
    policy.private_chat_enabled = Boolean(a.policy?.private_chat_enabled);
    policy.auto_record_pending = Boolean(a.policy?.auto_record_pending);
    owners.value = a.owners ?? [];
    requests.value = a.access_requests ?? [];
    privateList.value = a.private_allowlist ?? [];
    groupList.value = a.group_allowlist ?? [];
    safetyActors.value = s.actors ?? [];
    securityEvents.value = s.security_events ?? [];
  } catch (err) {
    if (errorMessage(err) !== 'unauthorized') {
      toastError(`加载权限与会话失败：${errorMessage(err)}`);
    }
  } finally {
    loading.value = false;
  }
}

async function runBusy(key: string, fn: () => Promise<void>): Promise<void> {
  busyKey.value = key;
  try {
    await fn();
  } catch (err) {
    if (errorMessage(err) !== 'unauthorized') {
      toastError(`操作失败：${errorMessage(err)}`);
    }
  } finally {
    busyKey.value = null;
  }
}

async function savePolicy(): Promise<void> {
  await runBusy('save-policy', async () => {
    await apiFetch('/api/admin/access/policy', {
      method: 'PATCH',
      body: JSON.stringify({
        private_chat_enabled: policy.private_chat_enabled,
        auto_record_pending: policy.auto_record_pending,
      }),
    });
    toastSuccess('全局访问策略已保存');
    await loadAccess();
  });
}

async function addOwner(): Promise<void> {
  const uid = newOwnerId.value.trim();
  if (!uid) {
    toastError('请输入 Owner 用户 ID');
    return;
  }
  await runBusy('add-owner', async () => {
    await apiFetch('/api/admin/access/owners', {
      method: 'POST',
      body: JSON.stringify({ user_id: uid }),
    });
    newOwnerId.value = '';
    toastSuccess('已添加 Owner');
    await loadAccess();
  });
}

async function removeOwner(uid: string): Promise<void> {
  const ok = await confirmAction({
    title: `移除 Owner「${uid}」？`,
    message: '移除后该账号将不再拥有 Owner 特权。',
    confirmLabel: '确认移除',
    danger: true,
  });
  if (!ok) return;
  await runBusy(`del-owner:${uid}`, async () => {
    await apiFetch(`/api/admin/access/owners/${encodeURIComponent(uid)}`, { method: 'DELETE' });
    toastSuccess('已移除 Owner');
    await loadAccess();
  });
}

async function approveReq(r: AccessRequest): Promise<void> {
  await runBusy(`approve:${r.peer_kind}:${r.peer_id}`, async () => {
    await apiFetch(
      `/api/admin/access/requests/${encodeURIComponent(r.peer_kind)}/${encodeURIComponent(r.peer_id)}/approve`,
      { method: 'POST' },
    );
    toastSuccess(`已一键放行${r.peer_kind === 'group' ? '群聊' : '私聊'} ${r.peer_id}（热生效）`);
    await loadAccess();
    if (r.peer_kind === 'group') {
      window.setTimeout(() => void loadAccess(), 800);
    }
  });
}

async function ignoreReq(r: AccessRequest): Promise<void> {
  await runBusy(`ignore:${r.peer_kind}:${r.peer_id}`, async () => {
    await apiFetch(
      `/api/admin/access/requests/${encodeURIComponent(r.peer_kind)}/${encodeURIComponent(r.peer_id)}/ignore`,
      { method: 'POST' },
    );
    toastSuccess('已忽略来访记录');
    await loadAccess();
  });
}

async function addPrivateAllow(): Promise<void> {
  const uid = privForm.user_id.trim();
  if (!uid) {
    toastError('请输入私聊用户 ID');
    return;
  }
  await runBusy('add-priv', async () => {
    await apiFetch('/api/admin/access/private', {
      method: 'POST',
      body: JSON.stringify({
        user_id: uid,
        feature: privForm.feature,
        enabled: true,
        note: privForm.note,
      }),
    });
    privForm.user_id = '';
    privForm.note = '';
    toastSuccess('已放行私聊');
    await loadAccess();
  });
}

async function deletePrivateAllow(p: PrivateAllow): Promise<void> {
  const ok = await confirmAction({
    title: `撤销私聊权限「${p.user_id} / ${p.feature}」？`,
    message: '撤销后该用户将无法使用对应私聊功能。',
    confirmLabel: '确认撤销',
    danger: true,
  });
  if (!ok) return;
  await runBusy(`del-priv:${p.user_id}:${p.feature}`, async () => {
    await apiFetch(
      `/api/admin/access/private/${encodeURIComponent(p.user_id)}/${encodeURIComponent(p.feature)}`,
      { method: 'DELETE' },
    );
    toastSuccess('已撤销私聊');
    await loadAccess();
  });
}

async function addGroupAllow(): Promise<void> {
  const gid = grpForm.group_id.trim();
  if (!gid) {
    toastError('请输入群号');
    return;
  }
  await runBusy('add-grp', async () => {
    await apiFetch('/api/admin/access/groups', {
      method: 'POST',
      body: JSON.stringify({
        group_id: gid,
        enabled: true,
        require_mention: grpForm.require_mention,
        natural_join: grpForm.natural_join,
        cooldown_ms: Number(grpForm.cooldown_ms) || 0,
        note: grpForm.note,
      }),
    });
    grpForm.group_id = '';
    grpForm.note = '';
    toastSuccess('已添加群聊并触发成员刷新');
    await loadAccess();
    window.setTimeout(() => void loadAccess(), 800);
  });
}

async function enableGroup(gid: string): Promise<void> {
  await runBusy(`en-grp:${gid}`, async () => {
    await apiFetch(`/api/admin/access/groups/${encodeURIComponent(gid)}`, {
      method: 'PATCH',
      body: JSON.stringify({ enabled: true }),
    });
    toastSuccess('已重新启用群聊并触发成员刷新');
    await loadAccess();
    window.setTimeout(() => void loadAccess(), 800);
  });
}

async function disableGroup(gid: string): Promise<void> {
  const ok = await confirmAction({
    title: `停用群聊「${gid}」？`,
    message: '停用后将不再响应该群消息，可随时点击「重新启用」恢复。',
    confirmLabel: '确认停用',
    danger: true,
  });
  if (!ok) return;
  await runBusy(`del-grp:${gid}`, async () => {
    await apiFetch(`/api/admin/access/groups/${encodeURIComponent(gid)}`, { method: 'DELETE' });
    toastSuccess('已停用群聊');
    await loadAccess();
  });
}

async function refreshGroup(gid: string): Promise<void> {
  await runBusy(`ref-grp:${gid}`, async () => {
    await apiFetch(`/api/admin/access/groups/${encodeURIComponent(gid)}/refresh`, { method: 'POST' });
    toastSuccess('已请求刷新群成员');
    window.setTimeout(() => void loadAccess(), 800);
  });
}

async function blockActor(): Promise<void> {
  const aid = safeForm.actor_id.trim();
  if (!aid) {
    toastError('请输入用户 ID 或 actor_id');
    return;
  }
  const mins = safeForm.cooldown_minutes.trim() ? Number(safeForm.cooldown_minutes) : null;
  const ok = await confirmAction({
    title: mins ? `对 ${aid} 施加 ${mins} 分钟冷却？` : `拉黑 ${aid}？`,
    message: mins
      ? `冷却期间该账号的消息将被静默忽略 ${mins} 分钟。`
      : '拉黑后该账号将被拦截，可在下方列表随时解除。',
    confirmLabel: mins ? '施加冷却' : '确认拉黑',
    danger: true,
  });
  if (!ok) return;
  await runBusy('block-actor', async () => {
    await apiFetch('/api/admin/safety/actors/block', {
      method: 'POST',
      body: JSON.stringify({
        actor_id: aid,
        blocked: !mins,
        cooldown_minutes: mins,
        note: safeForm.note,
      }),
    });
    safeForm.actor_id = '';
    safeForm.cooldown_minutes = '';
    safeForm.note = '';
    toastSuccess('已更新安全状态');
    await loadAccess();
  });
}

function isSafetyActorActive(x: SafetyActor): boolean {
  return Boolean(x.blocked || x.active_cooldown || x.strike_count > 0);
}

async function clearActor(actorId: string): Promise<void> {
  await runBusy(`clear:${actorId}`, async () => {
    await apiFetch(`/api/admin/safety/actors/${encodeURIComponent(actorId)}/clear`, { method: 'POST' });
    toastSuccess('已解除限制');
    await loadAccess();
  });
}

onMounted(() => {
  void loadAccess();
});
</script>

<template>
  <div>
    <div class="flex justify-end mb-4">
      <AppButton variant="secondary" size="sm" :loading="loading" @click="loadAccess">
        <RefreshCw class="h-3.5 w-3.5" />
        刷新权限状态
      </AppButton>
    </div>

    <AppCard title="全局访问策略与 Owner" subtitle="控制非 Owner 私聊白名单门控与未授权来访脱敏记录">
      <div class="flex flex-wrap items-center gap-3 mb-4">
        <label class="admin-checkbox">
          <input v-model="policy.private_chat_enabled" type="checkbox" />
          启用非 Owner 私聊白名单
        </label>
        <label class="admin-checkbox">
          <input v-model="policy.auto_record_pending" type="checkbox" />
          自动记录脱敏待审批来访
        </label>
        <AppButton size="sm" :loading="busyKey === 'save-policy'" @click="savePolicy">保存策略</AppButton>
      </div>

      <div class="flex flex-wrap items-end gap-2.5 mb-3">
        <AppField label="添加 Owner 用户 ID" class="min-w-[220px]">
          <input v-model="newOwnerId" class="admin-input" placeholder="输入用户 ID" @keydown.enter="addOwner" />
        </AppField>
        <AppButton size="md" :loading="busyKey === 'add-owner'" @click="addOwner">添加 Owner</AppButton>
      </div>

      <div class="flex flex-wrap gap-2">
        <span
          v-for="o in owners"
          :key="o"
          class="inline-flex items-center gap-1.5 rounded-full border px-3 py-1 text-xs font-medium"
          style="background: var(--ok-soft); border-color: var(--ok); color: var(--ok-text);"
        >
          <code>{{ o }}</code>
          <button
            type="button"
            class="cursor-pointer opacity-80 hover:opacity-100"
            style="background: transparent; border: 0; color: var(--danger-text);"
            :aria-label="`移除 Owner ${o}`"
            @click="removeOwner(o)"
          >
            <X class="h-3.5 w-3.5" />
          </button>
        </span>
        <span v-if="!owners.length" class="text-xs" style="color: var(--text-muted);">暂无已配置 Owner</span>
      </div>
    </AppCard>

    <AppCard title="待审批 / 最近未授权来访（脱敏，零正文）" subtitle="支持一键热放行或忽略">
      <div v-if="requests.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>类型</th>
              <th>对端 ID</th>
              <th>最近发言人</th>
              <th>次数</th>
              <th>状态</th>
              <th>操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="(r, idx) in requests" :key="idx">
              <td><StatusBadge tone="info">{{ r.peer_kind }}</StatusBadge></td>
              <td><code class="inline-code">{{ r.peer_id }}</code></td>
              <td><code class="inline-code">{{ r.last_sender_id ?? '-' }}</code></td>
              <td>{{ r.hit_count }}</td>
              <td>
                <StatusBadge v-if="requestState(r) === 'approved_active'" tone="ok">已放行</StatusBadge>
                <StatusBadge v-else-if="requestState(r) === 'approved_disabled'" tone="warn">已停用</StatusBadge>
                <StatusBadge v-else-if="requestState(r) === 'ignored'">已忽略</StatusBadge>
                <StatusBadge v-else tone="warn">待审批</StatusBadge>
              </td>
              <td>
                <div class="flex flex-wrap gap-1.5 items-center">
                  <span v-if="requestState(r) === 'approved_active'" class="text-xs" style="color: var(--text-muted);">
                    已生效
                  </span>
                  <AppButton
                    v-else-if="requestState(r) === 'approved_disabled'"
                    variant="success"
                    size="sm"
                    :loading="busyKey === `approve:${r.peer_kind}:${r.peer_id}`"
                    @click="approveReq(r)"
                  >
                    重新放行
                  </AppButton>
                  <template v-else>
                    <AppButton
                      variant="success"
                      size="sm"
                      :loading="busyKey === `approve:${r.peer_kind}:${r.peer_id}`"
                      @click="approveReq(r)"
                    >
                      一键放行
                    </AppButton>
                    <AppButton
                      v-if="requestState(r) === 'pending'"
                      variant="secondary"
                      size="sm"
                      :loading="busyKey === `ignore:${r.peer_kind}:${r.peer_id}`"
                      @click="ignoreReq(r)"
                    >
                      忽略
                    </AppButton>
                  </template>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无未授权来访记录。" />
    </AppCard>

    <AppCard title="允许私聊列表" subtitle="按用户与功能粒度（chat / search / divination / proactive）热放行">
      <div class="grid grid-cols-1 sm:grid-cols-4 gap-3 items-end mb-3">
        <AppField label="用户 ID">
          <input v-model="privForm.user_id" class="admin-input" placeholder="用户 ID" />
        </AppField>
        <AppField label="授权功能">
          <select v-model="privForm.feature" class="admin-select">
            <option value="chat">chat（基础对话）</option>
            <option value="search">search（网页搜索）</option>
            <option value="divination">divination（占卜）</option>
            <option value="proactive">proactive（主动消息）</option>
          </select>
        </AppField>
        <AppField label="备注">
          <input v-model="privForm.note" class="admin-input" placeholder="可选备注" />
        </AppField>
        <div>
          <AppButton :loading="busyKey === 'add-priv'" block @click="addPrivateAllow">添加 / 启用</AppButton>
        </div>
      </div>

      <div v-if="privateList.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>用户 ID</th>
              <th>功能</th>
              <th>状态</th>
              <th>备注</th>
              <th>操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="(p, idx) in privateList" :key="idx">
              <td><code class="inline-code">{{ p.user_id }}</code></td>
              <td><StatusBadge tone="info">{{ p.feature }}</StatusBadge></td>
              <td><StatusBadge :tone="p.enabled ? 'ok' : 'err'">{{ p.enabled ? '启用' : '停用' }}</StatusBadge></td>
              <td>{{ p.note || '-' }}</td>
              <td>
                <AppButton variant="danger" size="sm" @click="deletePrivateAllow(p)">撤销</AppButton>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无私聊白名单记录。" />
    </AppCard>

    <AppCard title="允许群聊列表（热生效 + 自动同步成员）" subtitle="支持单群配置 @ 触发、自然接话与冷却时间">
      <div class="grid grid-cols-1 sm:grid-cols-4 gap-3 items-end mb-3">
        <AppField label="群号">
          <input v-model="grpForm.group_id" class="admin-input" placeholder="群组 ID" />
        </AppField>
        <AppField label="冷却时间（毫秒）" hint="0 = 默认">
          <input v-model.number="grpForm.cooldown_ms" type="number" min="0" class="admin-input" />
        </AppField>
        <AppField label="备注">
          <input v-model="grpForm.note" class="admin-input" placeholder="可选备注" />
        </AppField>
        <div>
          <AppButton :loading="busyKey === 'add-grp'" block @click="addGroupAllow">添加群聊</AppButton>
        </div>
      </div>
      <div class="flex flex-wrap gap-2 mb-3">
        <label class="admin-checkbox">
          <input v-model="grpForm.require_mention" type="checkbox" />
          仅 @ 触发
        </label>
        <label class="admin-checkbox">
          <input v-model="grpForm.natural_join" type="checkbox" />
          允许自然接话
        </label>
      </div>

      <div v-if="groupList.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>群号</th>
              <th>状态</th>
              <th>仅 @</th>
              <th>自然接话</th>
              <th>成员同步</th>
              <th>操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="g in groupList" :key="g.group_id">
              <td><code class="inline-code">{{ g.group_id }}</code></td>
              <td><StatusBadge :tone="g.enabled ? 'ok' : 'err'">{{ g.enabled ? '启用' : '停用' }}</StatusBadge></td>
              <td>{{ g.require_mention ? '是' : '否' }}</td>
              <td>{{ g.natural_join ? '是' : '否' }}</td>
              <td>{{ g.member_count }} ({{ g.member_sync_ok ? '已同步' : '待同步' }})</td>
              <td>
                <div class="flex flex-wrap gap-1.5">
                  <template v-if="g.enabled">
                    <AppButton
                      variant="secondary"
                      size="sm"
                      :loading="busyKey === `ref-grp:${g.group_id}`"
                      @click="refreshGroup(g.group_id)"
                    >
                      刷新成员
                    </AppButton>
                    <AppButton variant="danger" size="sm" @click="disableGroup(g.group_id)">停用</AppButton>
                  </template>
                  <AppButton
                    v-else
                    variant="success"
                    size="sm"
                    :loading="busyKey === `en-grp:${g.group_id}`"
                    @click="enableGroup(g.group_id)"
                  >
                    重新启用
                  </AppButton>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无群聊白名单记录。" />
    </AppCard>

    <AppCard
      title="安全防线：单人冷却 / 黑名单与对抗拦截记录"
      subtitle="填冷却分钟则施加临时冷却，留空则拉黑；已解除的记录保留供审计追溯"
    >
      <div class="grid grid-cols-1 sm:grid-cols-4 gap-3 items-end mb-3">
        <AppField label="用户 ID 或 actor_id">
          <input v-model="safeForm.actor_id" class="admin-input" placeholder="actor_id" />
        </AppField>
        <AppField label="冷却分钟（可选）" hint="留空则直接拉黑">
          <input v-model="safeForm.cooldown_minutes" type="number" min="1" class="admin-input" placeholder="例如 30" />
        </AppField>
        <AppField label="原因备注">
          <input v-model="safeForm.note" class="admin-input" placeholder="可选说明" />
        </AppField>
        <div>
          <AppButton variant="danger" :loading="busyKey === 'block-actor'" block @click="blockActor">
            拉黑 / 施加冷却
          </AppButton>
        </div>
      </div>

      <div v-if="safetyActors.length" class="admin-table-wrap mb-4">
        <table class="admin-table">
          <thead>
            <tr>
              <th>Actor</th>
              <th>拉黑</th>
              <th>冷却中</th>
              <th>违规次数</th>
              <th>原因</th>
              <th>操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="x in safetyActors" :key="x.actor_id">
              <td><code class="inline-code">{{ x.actor_id }}</code></td>
              <td><StatusBadge :tone="x.blocked ? 'err' : 'neutral'">{{ x.blocked ? '是' : '否' }}</StatusBadge></td>
              <td><StatusBadge :tone="x.active_cooldown ? 'warn' : 'neutral'">{{ x.active_cooldown ? '是' : '否' }}</StatusBadge></td>
              <td>{{ x.strike_count }}</td>
              <td>{{ x.last_reason || '-' }}</td>
              <td>
                <AppButton
                  :variant="isSafetyActorActive(x) ? 'success' : 'secondary'"
                  size="sm"
                  :disabled="!isSafetyActorActive(x)"
                  :loading="busyKey === `clear:${x.actor_id}`"
                  @click="clearActor(x.actor_id)"
                >
                  {{ isSafetyActorActive(x) ? '解除' : '已解除' }}
                </AppButton>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="当前无生效中的单人黑名单或冷却记录。" class="mb-4" />

      <h4 class="text-xs font-semibold mb-2 mt-0" style="color: var(--text-secondary);">安全拦截事件</h4>
      <div v-if="securityEvents.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>时间</th>
              <th>事件</th>
              <th>详情</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="(e, idx) in securityEvents" :key="idx">
              <td class="whitespace-nowrap">{{ formatTs(e.at_ms) }}</td>
              <td><StatusBadge tone="err">{{ e.kind }}</StatusBadge></td>
              <td>{{ e.detail }}</td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无对抗拦截安全事件。" />
    </AppCard>
  </div>
</template>
