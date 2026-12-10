<script setup lang="ts">
import { DatabaseZap, RefreshCw, Search } from 'lucide-vue-next';
import { computed, onMounted, reactive, ref } from 'vue';
import AppButton from '@/components/ui/AppButton.vue';
import AppCard from '@/components/ui/AppCard.vue';
import EmptyState from '@/components/ui/EmptyState.vue';
import KpiGrid, { type KpiItem } from '@/components/ui/KpiGrid.vue';
import StatusBadge from '@/components/ui/StatusBadge.vue';
import { apiFetch, errorMessage } from '@/lib/api';
import { confirmAction } from '@/lib/confirm';
import { toastError, toastSuccess } from '@/lib/toast';

interface IndexStateRow {
  index_name: string;
  model_fingerprint?: string;
  dimension: number;
  state: string;
  processed_count: number;
  total_count: number;
  cursor_rowid: number;
  last_error?: string;
}

interface IndexStatusPayload {
  active_sources?: number;
  atoms?: number;
  archived_sources?: number;
  expired_sources?: number;
  deleted_sources?: number;
  fts_rows?: number;
  active_vectors?: number;
  vector_coverage?: number;
  graph_nodes?: number;
  summaries?: number;
  relations?: number;
  index_state?: IndexStateRow[];
}

interface MemorySourceRow {
  instance: string;
  kind: string;
  id: string;
  atom_type?: string;
  scope?: string;
  importance_bp?: number;
  pinned?: boolean;
  reinforcement_count?: number;
  has_vector?: boolean;
  status?: string;
  state: string;
  text?: string;
}

interface MemorySummaryRow {
  room: string;
  leaf_count: number;
  text: string;
}

interface GraphNodeRow {
  node_key: string;
  node_type: string;
  canonical_value: string;
  display_value: string;
}

interface GraphEdgeRow {
  subject: string;
  predicate: string;
  object: string;
  asserted_by: string;
}

const loading = ref(false);
const reindexingFts = ref(false);
const reindexingVec = ref(false);
const busyId = ref<string | null>(null);

const indexStatus = ref<IndexStatusPayload>({});
const sources = ref<MemorySourceRow[]>([]);
const summaries = ref<MemorySummaryRow[]>([]);
const graphNodes = ref<GraphNodeRow[]>([]);
const graphEdges = ref<GraphEdgeRow[]>([]);

const filter = reactive({
  q: '',
  kind: '',
  scope: '',
  status: 'active',
  atom_type: '',
  pinned: '',
  state: 'active',
});

const kpis = computed<KpiItem[]>(() => {
  const st = indexStatus.value;
  return [
    { label: '活跃记忆', value: st.active_sources ?? 0, tone: 'ok' },
    { label: '原子数', value: st.atoms ?? 0 },
    { label: '已归档', value: st.archived_sources ?? 0 },
    { label: '已过期', value: st.expired_sources ?? 0 },
    { label: '已遗忘', value: st.deleted_sources ?? 0 },
    { label: 'FTS5 行', value: st.fts_rows ?? 0 },
    {
      label: '向量覆盖',
      value: `${st.active_vectors ?? 0} (${Math.round((st.vector_coverage ?? 0) * 100)}%)`,
      tone: 'info',
    },
    { label: '图谱节点 / 摘要 / 关系', value: `${st.graph_nodes ?? 0} / ${st.summaries ?? 0} / ${st.relations ?? 0}` },
  ];
});

async function loadMemory(): Promise<void> {
  loading.value = true;
  try {
    const p = new URLSearchParams({ limit: '50' });
    if (filter.q.trim()) p.set('q', filter.q.trim());
    if (filter.kind) p.set('kind', filter.kind);
    if (filter.scope) p.set('scope', filter.scope);
    if (filter.status) p.set('status', filter.status);
    if (filter.atom_type) p.set('atom_type', filter.atom_type);
    if (filter.pinned) p.set('pinned', filter.pinned);
    if (filter.state) p.set('state', filter.state);

    const [st, src, sums, graph] = await Promise.all([
      apiFetch<IndexStatusPayload>('/api/admin/memory/index-status'),
      apiFetch<{ sources?: MemorySourceRow[] }>(`/api/admin/memory/sources?${p.toString()}`),
      apiFetch<{ summaries?: MemorySummaryRow[] }>('/api/admin/memory/summaries?limit=30'),
      apiFetch<{ nodes?: GraphNodeRow[]; edges?: GraphEdgeRow[] }>('/api/admin/memory/graph?limit=50'),
    ]);
    indexStatus.value = st;
    sources.value = src.sources ?? [];
    summaries.value = sums.summaries ?? [];
    graphNodes.value = graph.nodes ?? [];
    graphEdges.value = graph.edges ?? [];
  } catch (err) {
    if (errorMessage(err) !== 'unauthorized') {
      toastError(`加载记忆数据失败：${errorMessage(err)}`);
    }
  } finally {
    loading.value = false;
  }
}

async function reindexFts(): Promise<void> {
  const ok = await confirmAction({
    title: '重建 FTS5 全文索引？',
    message: '将重新扫描活跃记忆与规范图谱并刷新 FTS5 索引表，数据量较大时可能耗时数秒。',
    confirmLabel: '开始重建',
  });
  if (!ok) return;
  reindexingFts.value = true;
  try {
    const r = await apiFetch<{ fts_rows?: number; graph_fts_rows?: number }>('/api/admin/memory/reindex-fts', {
      method: 'POST',
    });
    toastSuccess(`FTS5 重建完成：docs=${r.fts_rows ?? 0}, graph=${r.graph_fts_rows ?? 0}`);
    await loadMemory();
  } catch (err) {
    toastError(`重建 FTS5 失败：${errorMessage(err)}`);
  } finally {
    reindexingFts.value = false;
  }
}

async function reindexVector(): Promise<void> {
  const ok = await confirmAction({
    title: '重建向量索引？',
    message: '将调用已配置的 Embedding 模型重新生成向量，可能产生模型 API 费用与一定耗时。',
    confirmLabel: '确认重建',
    danger: true,
  });
  if (!ok) return;
  reindexingVec.value = true;
  try {
    const r = await apiFetch<{ indexed?: number }>('/api/admin/memory/reindex', { method: 'POST' });
    toastSuccess(`向量重建完成：indexed=${r.indexed ?? 0}`);
    await loadMemory();
  } catch (err) {
    toastError(`向量重建失败：${errorMessage(err)}`);
  } finally {
    reindexingVec.value = false;
  }
}

async function pinMem(m: MemorySourceRow): Promise<void> {
  busyId.value = m.id;
  try {
    const nextPinned = !m.pinned;
    await apiFetch('/api/admin/memory/pin', {
      method: 'POST',
      body: JSON.stringify({ instance: m.instance, kind: m.kind, id: m.id, pinned: nextPinned }),
    });
    toastSuccess(nextPinned ? '已置顶保护' : '已取消置顶');
    await loadMemory();
  } catch (err) {
    toastError(`操作失败：${errorMessage(err)}`);
  } finally {
    busyId.value = null;
  }
}

async function archiveOrRestore(m: MemorySourceRow): Promise<void> {
  busyId.value = m.id;
  try {
    const isArchived = m.status === 'archived';
    await apiFetch(isArchived ? '/api/admin/memory/restore' : '/api/admin/memory/archive', {
      method: 'POST',
      body: JSON.stringify({ instance: m.instance, kind: m.kind, id: m.id }),
    });
    toastSuccess(isArchived ? '已恢复活跃并重建 FTS' : '已归档');
    await loadMemory();
  } catch (err) {
    toastError(`操作失败：${errorMessage(err)}`);
  } finally {
    busyId.value = null;
  }
}

async function forgetMem(m: MemorySourceRow): Promise<void> {
  const ok = await confirmAction({
    title: `安全遗忘记忆「${m.id}」？`,
    message: '遗忘后会从活跃召回与索引中移除该条记忆，此操作不可逆。',
    confirmLabel: '确认遗忘',
    danger: true,
  });
  if (!ok) return;
  busyId.value = m.id;
  try {
    await apiFetch('/api/admin/memory/forget', {
      method: 'POST',
      body: JSON.stringify({ instance: m.instance, kind: m.kind, id: m.id }),
    });
    toastSuccess('已安全遗忘并清理索引');
    await loadMemory();
  } catch (err) {
    toastError(`遗忘失败：${errorMessage(err)}`);
  } finally {
    busyId.value = null;
  }
}

onMounted(() => {
  void loadMemory();
});
</script>

<template>
  <div>
    <div class="flex flex-wrap justify-end gap-2 mb-4">
      <AppButton variant="secondary" size="sm" :loading="loading" @click="loadMemory">
        <RefreshCw class="h-3.5 w-3.5" />
        刷新
      </AppButton>
      <AppButton variant="secondary" size="sm" :loading="reindexingFts" @click="reindexFts">
        <DatabaseZap class="h-3.5 w-3.5" />
        重建 FTS5 索引
      </AppButton>
      <AppButton size="sm" :loading="reindexingVec" @click="reindexVector">
        <DatabaseZap class="h-3.5 w-3.5" />
        重建向量索引
      </AppButton>
    </div>

    <KpiGrid :items="kpis" />

    <AppCard title="索引维护状态" subtitle="后台向量化与 FTS5 索引进度、模型指纹与游标">
      <div v-if="indexStatus.index_state?.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>索引</th>
              <th>指纹</th>
              <th>维度</th>
              <th>状态</th>
              <th>进度</th>
              <th>游标</th>
              <th>最近错误</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="x in indexStatus.index_state" :key="x.index_name">
              <td><code class="inline-code">{{ x.index_name }}</code></td>
              <td><code class="inline-code">{{ x.model_fingerprint || '-' }}</code></td>
              <td>{{ x.dimension }}</td>
              <td><StatusBadge :tone="x.state === 'ready' ? 'ok' : 'info'">{{ x.state }}</StatusBadge></td>
              <td>{{ x.processed_count }} / {{ x.total_count }}</td>
              <td>{{ x.cursor_rowid }}</td>
              <td>{{ x.last_error || '-' }}</td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无索引状态记录。" />
    </AppCard>

    <AppCard title="检索与管理记忆来源" subtitle="按关键词、类型、作用域、生命周期筛选，支持置顶保护/归档/安全遗忘">
      <div class="grid grid-cols-2 sm:grid-cols-4 lg:grid-cols-8 gap-2 mb-3">
        <input
          v-model="filter.q"
          class="admin-input col-span-2"
          placeholder="关键词或 ID"
          @keydown.enter="loadMemory"
        />
        <select v-model="filter.kind" class="admin-select" aria-label="记忆类型">
          <option value="">全部类型</option>
          <option value="message">message</option>
          <option value="atom">atom</option>
          <option value="summary">summary</option>
        </select>
        <select v-model="filter.scope" class="admin-select" aria-label="作用域">
          <option value="">全部作用域</option>
          <option value="private">private</option>
          <option value="group">group</option>
        </select>
        <select v-model="filter.status" class="admin-select" aria-label="生命周期">
          <option value="active">active</option>
          <option value="">全部生命周期</option>
          <option value="archived">archived</option>
          <option value="expired">expired</option>
          <option value="dormant">dormant</option>
        </select>
        <select v-model="filter.atom_type" class="admin-select" aria-label="原子类">
          <option value="">全部原子类</option>
          <option value="factual">factual</option>
          <option value="preference">preference</option>
          <option value="episodic">episodic</option>
          <option value="relational">relational</option>
          <option value="planned">planned</option>
          <option value="summary">summary</option>
          <option value="unknown">unknown</option>
        </select>
        <select v-model="filter.pinned" class="admin-select" aria-label="置顶筛选">
          <option value="">置顶筛选</option>
          <option value="true">仅置顶</option>
          <option value="false">未置顶</option>
        </select>
        <div class="flex gap-1.5">
          <select v-model="filter.state" class="admin-select flex-1" aria-label="删除状态">
            <option value="active">未删</option>
            <option value="">含已忘</option>
            <option value="deleted">deleted</option>
          </select>
          <AppButton size="sm" :loading="loading" @click="loadMemory">
            <Search class="h-3.5 w-3.5" />
          </AppButton>
        </div>
      </div>

      <div v-if="sources.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>ID</th>
              <th>类型</th>
              <th>作用域</th>
              <th>重要度</th>
              <th>强化</th>
              <th>向量</th>
              <th>状态</th>
              <th>内容</th>
              <th>操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="m in sources" :key="`${m.instance}:${m.kind}:${m.id}`">
              <td><code class="inline-code">{{ m.id }}</code></td>
              <td class="whitespace-nowrap">{{ m.kind }} / {{ m.atom_type || 'unknown' }}</td>
              <td><StatusBadge>{{ m.scope || '-' }}</StatusBadge></td>
              <td class="whitespace-nowrap">
                {{ m.importance_bp ?? 5000 }}
                <StatusBadge v-if="m.pinned" tone="warn" class="ml-1">置顶</StatusBadge>
              </td>
              <td>{{ m.reinforcement_count ?? 0 }}</td>
              <td><StatusBadge :tone="m.has_vector ? 'ok' : 'neutral'">{{ m.has_vector ? '有' : '-' }}</StatusBadge></td>
              <td><StatusBadge :tone="(m.status || m.state) === 'active' ? 'ok' : 'neutral'">{{ m.status || m.state }}</StatusBadge></td>
              <td class="max-w-[360px] break-words">{{ m.text || '' }}</td>
              <td>
                <div v-if="m.state === 'active'" class="flex flex-wrap gap-1.5">
                  <AppButton variant="secondary" size="sm" :loading="busyId === m.id" @click="pinMem(m)">
                    {{ m.pinned ? '取消置顶' : '置顶' }}
                  </AppButton>
                  <AppButton
                    :variant="m.status === 'archived' ? 'success' : 'secondary'"
                    size="sm"
                    :loading="busyId === m.id"
                    @click="archiveOrRestore(m)"
                  >
                    {{ m.status === 'archived' ? '恢复' : '归档' }}
                  </AppButton>
                  <AppButton variant="danger" size="sm" :loading="busyId === m.id" @click="forgetMem(m)">
                    遗忘
                  </AppButton>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="当前筛选条件下无匹配记忆。" />
    </AppCard>

    <AppCard title="记忆摘要" subtitle="最近 30 条分层会话摘要">
      <div v-if="summaries.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>会话</th>
              <th>叶数</th>
              <th>摘要内容</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="(s, idx) in summaries" :key="idx">
              <td><code class="inline-code">{{ s.room }}</code></td>
              <td>{{ s.leaf_count }}</td>
              <td>{{ s.text }}</td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无记忆摘要。" />
    </AppCard>

    <AppCard title="规范图谱节点与关系" subtitle="实体归一节点与关系三元组">
      <h4 class="text-xs font-semibold mb-2 mt-0" style="color: var(--accent-text);">图谱节点</h4>
      <div v-if="graphNodes.length" class="admin-table-wrap mb-4">
        <table class="admin-table">
          <thead>
            <tr>
              <th>节点键</th>
              <th>类型</th>
              <th>规范值</th>
              <th>展示名</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="(n, idx) in graphNodes" :key="idx">
              <td><code class="inline-code">{{ n.node_key }}</code></td>
              <td><StatusBadge tone="info">{{ n.node_type }}</StatusBadge></td>
              <td>{{ n.canonical_value }}</td>
              <td>{{ n.display_value }}</td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无规范图谱节点。" class="mb-4" />

      <h4 class="text-xs font-semibold mb-2 mt-0" style="color: var(--accent-text);">图谱关系</h4>
      <div v-if="graphEdges.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>主体</th>
              <th>谓词</th>
              <th>客体</th>
              <th>来源方</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="(r, idx) in graphEdges" :key="idx">
              <td>{{ r.subject }}</td>
              <td><StatusBadge>{{ r.predicate }}</StatusBadge></td>
              <td>{{ r.object }}</td>
              <td>{{ r.asserted_by }}</td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无规范图谱关系。" />
    </AppCard>
  </div>
</template>
