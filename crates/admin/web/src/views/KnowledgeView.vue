<script setup lang="ts">
import {
  BookOpen,
  FileEdit,
  History,
  Pin,
  Plus,
  RefreshCw,
  RotateCcw,
  Search,
  Trash2,
} from 'lucide-vue-next';
import { computed, onMounted, reactive, ref } from 'vue';
import AppButton from '@/components/ui/AppButton.vue';
import AppCard from '@/components/ui/AppCard.vue';
import AppDrawer from '@/components/ui/AppDrawer.vue';
import AppField from '@/components/ui/AppField.vue';
import EmptyState from '@/components/ui/EmptyState.vue';
import KpiGrid, { type KpiItem } from '@/components/ui/KpiGrid.vue';
import StatusBadge from '@/components/ui/StatusBadge.vue';
import { apiFetch, errorMessage, formatBytes, formatTs } from '@/lib/api';
import { confirmAction } from '@/lib/confirm';
import { toastError, toastSuccess } from '@/lib/toast';

type KbConfidence = 'tentative' | 'verified' | 'deprecated';

interface RawNamespaceRules {
  exists?: boolean;
  bytes?: number;
  byte_len?: number;
  loaded_at_ms?: number;
  digest?: string;
  digest_preview?: string;
  digest_chars?: number;
  sections_count?: number;
}

interface RawNamespaceEntry {
  namespace: string;
  exists?: boolean;
  rules_exists?: boolean;
  bytes?: number;
  rules_bytes?: number;
  loaded_at_ms?: number;
  rules_loaded_at_ms?: number;
  digest?: string;
  digest_preview?: string;
  rules_digest?: string;
  digest_chars?: number;
  active_notes?: number;
  active_note_count?: number;
  note_count?: number;
  rules?: RawNamespaceRules;
}

interface NormalizedNamespace {
  namespace: string;
  exists: boolean;
  bytes: number;
  loadedAtMs: number;
  digest: string;
  activeNotes: number;
}

interface KbNoteItem {
  note_id: string;
  namespace: string;
  slug: string;
  title: string;
  summary: string;
  body: string;
  tags: string[];
  source: string;
  confidence: KbConfidence;
  version: number;
  pinned: boolean;
  use_count: number;
  last_used_at: number;
  created_at: number;
  updated_at: number;
}

interface KbNoteRevisionItem {
  revision_id: string;
  note_id: string;
  namespace: string;
  version: number;
  title: string;
  summary: string;
  body: string;
  tags: string[];
  confidence: KbConfidence;
  change_reason: string;
  updated_by: string;
  created_at: number;
}

interface NamespacesResp {
  enabled?: boolean;
  rules_dir?: string;
  namespaces?: RawNamespaceEntry[];
}

interface NotesResp {
  notes?: KbNoteItem[];
  items?: KbNoteItem[];
}

interface RevisionsResp {
  revisions?: KbNoteRevisionItem[];
  items?: KbNoteRevisionItem[];
}

const NAMESPACE_RE = /^[a-z][a-z0-9_-]{1,31}$/;
const SLUG_RE = /^[a-z0-9][a-z0-9_-]{0,63}$/;

const loadingNamespaces = ref(false);
const loadingNotes = ref(false);
const reloadingRules = ref(false);
const savingNote = ref(false);
const deletingNoteId = ref<string | null>(null);

const kbEnabled = ref<boolean>(true);
const rulesDir = ref<string>('');
const namespaces = ref<NormalizedNamespace[]>([]);
const notes = ref<KbNoteItem[]>([]);
const expandedDigestNs = ref<Record<string, boolean>>({});

const filter = reactive({
  namespace: '',
  query: '',
  limit: 50,
});

// Editor drawer state
const editorOpen = ref(false);
const editingNoteId = ref<string | null>(null);
const noteForm = reactive({
  namespace: '',
  slug: '',
  title: '',
  summary: '',
  body: '',
  tagsText: '',
  confidence: 'tentative' as KbConfidence,
  pinned: false,
  change_reason: '',
});

// Revision history drawer state
const revDrawerOpen = ref(false);
const revTargetNote = ref<KbNoteItem | null>(null);
const loadingRevisions = ref(false);
const rollingBackVersion = ref<number | null>(null);
const revisions = ref<KbNoteRevisionItem[]>([]);

function normalizeNamespace(raw: RawNamespaceEntry): NormalizedNamespace {
  const rulesObj = raw.rules;
  const exists = Boolean(
    raw.exists ?? raw.rules_exists ?? rulesObj?.exists ?? false,
  );
  const bytes = Number(
    raw.bytes ?? raw.rules_bytes ?? rulesObj?.bytes ?? rulesObj?.byte_len ?? 0,
  );
  const loadedAtMs = Number(
    raw.loaded_at_ms ?? raw.rules_loaded_at_ms ?? rulesObj?.loaded_at_ms ?? 0,
  );
  const digest = String(
    raw.digest_preview ??
      raw.digest ??
      raw.rules_digest ??
      rulesObj?.digest_preview ??
      rulesObj?.digest ??
      '',
  );
  const activeNotes = Number(
    raw.active_notes ?? raw.active_note_count ?? raw.note_count ?? 0,
  );
  return {
    namespace: raw.namespace,
    exists,
    bytes: Number.isFinite(bytes) ? bytes : 0,
    loadedAtMs: Number.isFinite(loadedAtMs) ? loadedAtMs : 0,
    digest,
    activeNotes: Number.isFinite(activeNotes) ? activeNotes : 0,
  };
}

const kpis = computed<KpiItem[]>(() => {
  const nsCount = namespaces.value.length;
  const loadedRules = namespaces.value.filter((n) => n.exists).length;
  const totalNotes = namespaces.value.reduce((acc, n) => acc + n.activeNotes, 0);
  return [
    {
      label: '知识库状态',
      value: kbEnabled.value ? '已启用' : '已停用',
      tone: kbEnabled.value ? 'ok' : 'warn',
    },
    { label: '命名空间数', value: nsCount, tone: 'info' },
    { label: '已加载 rules.md', value: `${loadedRules} / ${nsCount}`, tone: loadedRules > 0 ? 'ok' : 'neutral' },
    { label: '活跃经验笔记', value: totalNotes },
  ];
});

const namespaceOptions = computed<string[]>(() => {
  const set = new Set<string>();
  for (const ns of namespaces.value) {
    if (ns.namespace) set.add(ns.namespace);
  }
  for (const n of notes.value) {
    if (n.namespace) set.add(n.namespace);
  }
  return Array.from(set).sort();
});

function confidenceTone(conf: string): 'ok' | 'warn' | 'err' {
  if (conf === 'verified') return 'ok';
  if (conf === 'deprecated') return 'err';
  return 'warn';
}

function confidenceLabel(conf: string): string {
  if (conf === 'verified') return '已验证 (verified)';
  if (conf === 'deprecated') return '已弃用 (deprecated)';
  return '暂定 (tentative)';
}

function parseTags(raw: string): string[] {
  const parts = raw
    .split(/[,，]/)
    .map((s) => s.trim())
    .filter((s) => s.length > 0);
  return Array.from(new Set(parts));
}

function digestPreviewText(ns: NormalizedNamespace): string {
  if (!ns.digest) return '';
  if (expandedDigestNs.value[ns.namespace] || ns.digest.length <= 240) {
    return ns.digest;
  }
  return `${ns.digest.slice(0, 240)}…`;
}

function toggleDigestExpand(namespace: string): void {
  expandedDigestNs.value[namespace] = !expandedDigestNs.value[namespace];
}

function selectNamespaceFilter(namespace: string): void {
  filter.namespace = filter.namespace === namespace ? '' : namespace;
  void loadNotes();
}

async function loadNamespaces(): Promise<void> {
  loadingNamespaces.value = true;
  try {
    const resp = await apiFetch<NamespacesResp>('/api/admin/kb/namespaces');
    kbEnabled.value = resp.enabled !== false;
    rulesDir.value = typeof resp.rules_dir === 'string' ? resp.rules_dir : '';
    const list = Array.isArray(resp.namespaces) ? resp.namespaces : [];
    namespaces.value = list.map(normalizeNamespace);
  } catch (err) {
    if (errorMessage(err) !== 'unauthorized') {
      toastError(`加载知识库命名空间失败：${errorMessage(err)}`);
    }
  } finally {
    loadingNamespaces.value = false;
  }
}

async function loadNotes(): Promise<void> {
  loadingNotes.value = true;
  try {
    const params = new URLSearchParams();
    if (filter.namespace.trim()) params.set('namespace', filter.namespace.trim());
    if (filter.query.trim()) params.set('query', filter.query.trim());
    params.set('limit', String(filter.limit || 50));
    const resp = await apiFetch<NotesResp>(`/api/admin/kb/notes?${params.toString()}`);
    const list = Array.isArray(resp.notes)
      ? resp.notes
      : Array.isArray(resp.items)
        ? resp.items
        : [];
    notes.value = list;
  } catch (err) {
    if (errorMessage(err) !== 'unauthorized') {
      toastError(`加载知识库笔记失败：${errorMessage(err)}`);
    }
  } finally {
    loadingNotes.value = false;
  }
}

async function loadAll(): Promise<void> {
  await Promise.all([loadNamespaces(), loadNotes()]);
}

async function reloadRules(): Promise<void> {
  reloadingRules.value = true;
  try {
    const resp = await apiFetch<{ reloaded?: number; count?: number }>('/api/admin/kb/rules/reload', {
      method: 'POST',
    });
    const count = resp.reloaded ?? resp.count;
    toastSuccess(
      typeof count === 'number'
        ? `规则文件缓存已刷新（共 ${count} 个命名空间）`
        : '只读规则文件缓存已强制刷新',
    );
    await loadNamespaces();
  } catch (err) {
    toastError(`重载规则文件失败：${errorMessage(err)}`);
  } finally {
    reloadingRules.value = false;
  }
}

function openCreateDrawer(): void {
  editingNoteId.value = null;
  noteForm.namespace = filter.namespace || namespaces.value[0]?.namespace || 'general';
  noteForm.slug = '';
  noteForm.title = '';
  noteForm.summary = '';
  noteForm.body = '';
  noteForm.tagsText = '';
  noteForm.confidence = 'tentative';
  noteForm.pinned = false;
  noteForm.change_reason = '';
  editorOpen.value = true;
}

function openEditDrawer(note: KbNoteItem): void {
  editingNoteId.value = note.note_id;
  noteForm.namespace = note.namespace;
  noteForm.slug = note.slug;
  noteForm.title = note.title;
  noteForm.summary = note.summary ?? '';
  noteForm.body = note.body;
  noteForm.tagsText = Array.isArray(note.tags) ? note.tags.join(', ') : '';
  noteForm.confidence = note.confidence;
  noteForm.pinned = Boolean(note.pinned);
  noteForm.change_reason = '';
  editorOpen.value = true;
}

async function submitNote(): Promise<void> {
  const ns = noteForm.namespace.trim();
  const slug = noteForm.slug.trim();
  const title = noteForm.title.trim();
  const body = noteForm.body.trim();

  if (!NAMESPACE_RE.test(ns)) {
    toastError('命名空间格式非法：须匹配 ^[a-z][a-z0-9_-]{1,31}$');
    return;
  }
  if (slug.length > 0 && !SLUG_RE.test(slug)) {
    toastError('Slug 格式非法：须匹配 ^[a-z0-9][a-z0-9_-]{0,63}$');
    return;
  }
  if (!title) {
    toastError('请填写笔记标题');
    return;
  }
  if (!body) {
    toastError('请填写笔记正文');
    return;
  }

  savingNote.value = true;
  try {
    const payload: Record<string, unknown> = {
      namespace: ns,
      title,
      summary: noteForm.summary.trim(),
      body,
      tags: parseTags(noteForm.tagsText),
      confidence: noteForm.confidence,
      pinned: noteForm.pinned,
      change_reason: noteForm.change_reason.trim(),
    };
    if (slug.length > 0) {
      payload.slug = slug;
    }

    await apiFetch('/api/admin/kb/notes', {
      method: 'POST',
      body: JSON.stringify(payload),
    });
    toastSuccess(editingNoteId.value ? '笔记修订已保存' : '新笔记已创建');
    editorOpen.value = false;
    await loadAll();
  } catch (err) {
    toastError(`保存笔记失败：${errorMessage(err)}`);
  } finally {
    savingNote.value = false;
  }
}

async function deleteNote(note: KbNoteItem): Promise<void> {
  const ok = await confirmAction({
    title: `删除笔记「${note.title}」？`,
    message: `将软删除命名空间 ${note.namespace} 下的笔记（slug: ${note.slug}）并移出全文检索索引；修订审计记录仍保留在数据库中。`,
    confirmLabel: '确认删除',
    danger: true,
  });
  if (!ok) return;

  deletingNoteId.value = note.note_id;
  try {
    await apiFetch(`/api/admin/kb/notes/${encodeURIComponent(note.note_id)}`, {
      method: 'DELETE',
    });
    toastSuccess(`已删除笔记「${note.title}」`);
    await loadAll();
  } catch (err) {
    toastError(`删除笔记失败：${errorMessage(err)}`);
  } finally {
    deletingNoteId.value = null;
  }
}

async function openRevisionsDrawer(note: KbNoteItem): Promise<void> {
  revTargetNote.value = note;
  revisions.value = [];
  revDrawerOpen.value = true;
  await fetchRevisions(note.note_id);
}

async function fetchRevisions(noteId: string): Promise<void> {
  loadingRevisions.value = true;
  try {
    const resp = await apiFetch<RevisionsResp>(
      `/api/admin/kb/notes/${encodeURIComponent(noteId)}/revisions`,
    );
    const list = Array.isArray(resp.revisions)
      ? resp.revisions
      : Array.isArray(resp.items)
        ? resp.items
        : [];
    revisions.value = [...list].sort((a, b) => b.version - a.version);
  } catch (err) {
    toastError(`加载修订历史失败：${errorMessage(err)}`);
  } finally {
    loadingRevisions.value = false;
  }
}

function revisionDiffSummary(rev: KbNoteRevisionItem, index: number): string {
  const prev = revisions.value[index + 1];
  if (!prev) {
    return `初始版本（正文 ${rev.body.length} 字符）`;
  }
  const changed: string[] = [];
  if (rev.title !== prev.title) changed.push('标题');
  if (rev.summary !== prev.summary) changed.push('摘要');
  if (rev.body !== prev.body) {
    const delta = rev.body.length - prev.body.length;
    const sign = delta > 0 ? `+${delta}` : String(delta);
    changed.push(`正文(${sign}字)`);
  }
  if (rev.confidence !== prev.confidence) {
    changed.push(`可信度(${prev.confidence}→${rev.confidence})`);
  }
  const prevTags = (prev.tags ?? []).join(',');
  const currTags = (rev.tags ?? []).join(',');
  if (prevTags !== currTags) changed.push('标签');

  if (changed.length === 0) {
    return `较 v${prev.version} 无内容差异`;
  }
  return `较 v${prev.version} 变更：${changed.join('、')}`;
}

async function rollbackToVersion(rev: KbNoteRevisionItem): Promise<void> {
  const target = revTargetNote.value;
  if (!target) return;
  const ok = await confirmAction({
    title: `回滚「${target.title}」至 v${rev.version}？`,
    message: `将以 v${rev.version} 的快照内容生成新的单调递增修订版本（不会破坏历史记录），并重建全文检索索引。`,
    confirmLabel: `回滚至 v${rev.version}`,
    danger: true,
  });
  if (!ok) return;

  rollingBackVersion.value = rev.version;
  try {
    await apiFetch(`/api/admin/kb/notes/${encodeURIComponent(target.note_id)}/rollback`, {
      method: 'POST',
      body: JSON.stringify({ version: rev.version }),
    });
    toastSuccess(`已回滚至 v${rev.version} 并生成新修订`);
    await loadAll();
    const updated = notes.value.find((n) => n.note_id === target.note_id) ?? null;
    if (updated) {
      revTargetNote.value = updated;
    }
    await fetchRevisions(target.note_id);
  } catch (err) {
    toastError(`回滚版本失败：${errorMessage(err)}`);
  } finally {
    rollingBackVersion.value = null;
  }
}

onMounted(() => {
  void loadAll();
});
</script>

<template>
  <div>
    <!-- Top action bar -->
    <div class="flex flex-wrap items-center justify-between gap-2 mb-4">
      <div class="text-xs" style="color: var(--text-muted);">
        <span v-if="rulesDir">
          外置只读规则根目录：<code class="inline-code">{{ rulesDir }}</code>
        </span>
        <span v-else>只读领域规则（Markdown）与经验笔记（SQLite v24）双轨隔离管理</span>
      </div>
      <div class="flex flex-wrap items-center gap-2">
        <AppButton variant="secondary" size="sm" :loading="loadingNamespaces || loadingNotes" @click="loadAll">
          <RefreshCw class="h-3.5 w-3.5" />
          刷新
        </AppButton>
        <AppButton variant="secondary" size="sm" :loading="reloadingRules" @click="reloadRules">
          <BookOpen class="h-3.5 w-3.5" />
          重载规则文件
        </AppButton>
        <AppButton size="sm" @click="openCreateDrawer">
          <Plus class="h-3.5 w-3.5" />
          新建笔记
        </AppButton>
      </div>
    </div>

    <KpiGrid :items="kpis" />

    <!-- Section 1: Domain Rules & Namespace Status -->
    <AppCard
      title="领域规则与命名空间状态"
      subtitle="只读 rules.md 由管理员外置维护并按 mtime/size 热加载；点击命名空间可快速筛选下方经验笔记"
    >
      <template #actions>
        <AppButton variant="secondary" size="sm" :loading="reloadingRules" @click="reloadRules">
          <RefreshCw class="h-3.5 w-3.5" />
          重载规则文件
        </AppButton>
      </template>

      <div v-if="namespaces.length" class="grid grid-cols-1 lg:grid-cols-2 gap-3">
        <div
          v-for="ns in namespaces"
          :key="ns.namespace"
          class="rounded-xl border p-3.5 flex flex-col gap-2.5 transition-colors"
          :style="
            filter.namespace === ns.namespace
              ? {
                  background: 'var(--accent-soft)',
                  borderColor: 'var(--accent)',
                }
              : {
                  background: 'var(--surface-elevated)',
                  borderColor: 'var(--border)',
                }
          "
        >
          <div class="flex flex-wrap items-center justify-between gap-2">
            <div class="flex items-center gap-2 flex-wrap">
              <button
                type="button"
                class="inline-flex items-center gap-1.5 font-mono text-xs font-semibold px-2 py-0.5 rounded-md border cursor-pointer"
                style="background: var(--surface); border-color: var(--border-strong); color: var(--text);"
                @click="selectNamespaceFilter(ns.namespace)"
              >
                <BookOpen class="h-3.5 w-3.5" />
                {{ ns.namespace }}
              </button>
              <StatusBadge :tone="ns.exists ? 'ok' : 'warn'">
                {{ ns.exists ? 'rules.md 已加载' : 'rules.md 缺失' }}
              </StatusBadge>
              <StatusBadge tone="info">
                活跃笔记 {{ ns.activeNotes }} 条
              </StatusBadge>
            </div>
            <div class="text-[11px]" style="color: var(--text-muted);">
              <span>大小：{{ formatBytes(ns.bytes) }}</span>
              <span class="mx-1.5">·</span>
              <span>热加载：{{ formatTs(ns.loadedAtMs) }}</span>
            </div>
          </div>

          <div v-if="ns.digest" class="flex flex-col gap-1">
            <div class="flex items-center justify-between text-[11px]" style="color: var(--text-secondary);">
              <span>L4 规则摘要预览（## Digest）</span>
              <button
                v-if="ns.digest.length > 240"
                type="button"
                class="text-[11px] underline cursor-pointer bg-transparent border-0 p-0"
                style="color: var(--accent-text);"
                @click="toggleDigestExpand(ns.namespace)"
              >
                {{ expandedDigestNs[ns.namespace] ? '收起' : '展开全部' }}
              </button>
            </div>
            <pre class="admin-pre max-h-40">{{ digestPreviewText(ns) }}</pre>
          </div>
          <div v-else class="text-xs italic" style="color: var(--text-muted);">
            当前命名空间暂无 rules.md 摘要内容（仅使用 SQLite 经验笔记轨）。
          </div>
        </div>
      </div>
      <EmptyState v-else text="尚未发现任何知识库命名空间或只读规则文件，可点击右上角「新建笔记」或在 rules_dir 下添加 <namespace>/rules.md。" />
    </AppCard>

    <!-- Section 2: Notes Search & Management -->
    <AppCard
      title="经验笔记检索与管理"
      subtitle="按命名空间与关键词检索 SQLite 活跃笔记，支持编辑修订、查看历史版本与一键回滚"
    >
      <template #actions>
        <AppButton size="sm" @click="openCreateDrawer">
          <Plus class="h-3.5 w-3.5" />
          新建笔记
        </AppButton>
      </template>

      <div class="grid grid-cols-1 sm:grid-cols-12 gap-2 mb-3">
        <div class="sm:col-span-3">
          <select v-model="filter.namespace" class="admin-select" @change="loadNotes">
            <option value="">全部命名空间</option>
            <option v-for="ns in namespaceOptions" :key="ns" :value="ns">{{ ns }}</option>
          </select>
        </div>
        <div class="sm:col-span-5">
          <input
            v-model="filter.query"
            class="admin-input"
            placeholder="输入标题、正文或标签关键词搜索..."
            @keyup.enter="loadNotes"
          />
        </div>
        <div class="sm:col-span-2">
          <select v-model.number="filter.limit" class="admin-select" @change="loadNotes">
            <option :value="20">显示 20 条</option>
            <option :value="50">显示 50 条</option>
            <option :value="100">显示 100 条</option>
            <option :value="200">显示 200 条</option>
          </select>
        </div>
        <div class="sm:col-span-2 flex gap-2">
          <AppButton variant="secondary" block :loading="loadingNotes" @click="loadNotes">
            <Search class="h-3.5 w-3.5" />
            检索
          </AppButton>
        </div>
      </div>

      <div v-if="notes.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>标题 / Slug</th>
              <th>命名空间</th>
              <th>可信度</th>
              <th>版本 / 来源</th>
              <th>标签</th>
              <th>更新时间</th>
              <th>操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="note in notes" :key="note.note_id">
              <td class="min-w-[220px] max-w-[360px]">
                <div class="flex items-center gap-1.5 flex-wrap">
                  <span class="font-medium">{{ note.title }}</span>
                  <StatusBadge v-if="note.pinned" tone="info">
                    <Pin class="h-3 w-3" />
                    置顶
                  </StatusBadge>
                </div>
                <div class="mt-0.5 flex items-center gap-1.5 flex-wrap">
                  <code class="inline-code">{{ note.slug }}</code>
                  <span class="text-[11px]" style="color: var(--text-muted);">
                    引用 {{ note.use_count ?? 0 }} 次
                  </span>
                </div>
                <p
                  v-if="note.summary"
                  class="text-xs mt-1 mb-0 line-clamp-2"
                  style="color: var(--text-secondary);"
                >
                  {{ note.summary }}
                </p>
              </td>
              <td>
                <code class="inline-code">{{ note.namespace }}</code>
              </td>
              <td>
                <StatusBadge :tone="confidenceTone(note.confidence)">
                  {{ confidenceLabel(note.confidence) }}
                </StatusBadge>
              </td>
              <td class="whitespace-nowrap">
                <div class="font-mono text-xs font-semibold">v{{ note.version }}</div>
                <div class="text-[11px]" style="color: var(--text-muted);">{{ note.source || 'admin' }}</div>
              </td>
              <td class="max-w-[180px]">
                <div v-if="note.tags?.length" class="flex flex-wrap gap-1">
                  <StatusBadge v-for="t in note.tags" :key="t" tone="neutral">{{ t }}</StatusBadge>
                </div>
                <span v-else class="text-xs" style="color: var(--text-muted);">-</span>
              </td>
              <td class="whitespace-nowrap text-xs" style="color: var(--text-secondary);">
                {{ formatTs(note.updated_at) }}
              </td>
              <td class="whitespace-nowrap">
                <div class="flex items-center gap-1.5">
                  <AppButton variant="secondary" size="sm" @click="openEditDrawer(note)">
                    <FileEdit class="h-3.5 w-3.5" />
                    编辑
                  </AppButton>
                  <AppButton variant="secondary" size="sm" @click="openRevisionsDrawer(note)">
                    <History class="h-3.5 w-3.5" />
                    历史修订
                  </AppButton>
                  <AppButton
                    variant="danger"
                    size="sm"
                    :loading="deletingNoteId === note.note_id"
                    @click="deleteNote(note)"
                  >
                    <Trash2 class="h-3.5 w-3.5" />
                    删除
                  </AppButton>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="当前筛选条件下暂无活跃知识库笔记。" />
    </AppCard>

    <!-- Section 3: Create / Edit Note Drawer -->
    <AppDrawer
      :open="editorOpen"
      :title="editingNoteId ? `编辑笔记：${noteForm.title || noteForm.slug}` : '新建知识库经验笔记'"
      subtitle="按 (namespace, slug) 幂等写入并自动生成单调递增修订快照与 FTS5 索引"
      @close="editorOpen = false"
    >
      <div class="grid grid-cols-1 sm:grid-cols-2 gap-3 mb-3">
        <AppField label="命名空间 (namespace)" hint="^[a-z][a-z0-9_-]{1,31}$">
          <input
            v-model="noteForm.namespace"
            class="admin-input"
            :disabled="Boolean(editingNoteId)"
            placeholder="如 general / minecraft"
          />
        </AppField>
        <AppField label="稳定短名 (slug，可选)" hint="留空按标题自动派生">
          <input
            v-model="noteForm.slug"
            class="admin-input"
            :disabled="Boolean(editingNoteId)"
            placeholder="如 iron-mining-tips"
          />
        </AppField>
        <AppField label="标题 (title)" hint="最多 120 字符" span2>
          <input
            v-model="noteForm.title"
            class="admin-input"
            maxlength="120"
            placeholder="简洁概括该条经验要点"
          />
        </AppField>
        <AppField label="可信度 (confidence)">
          <select v-model="noteForm.confidence" class="admin-select">
            <option value="tentative">暂定 (tentative)</option>
            <option value="verified">已验证 (verified)</option>
            <option value="deprecated">已弃用 (deprecated)</option>
          </select>
        </AppField>
        <AppField label="标签 (tags)" hint="英文或中文逗号分隔">
          <input
            v-model="noteForm.tagsText"
            class="admin-input"
            placeholder="如 survival, crafting, tips"
          />
        </AppField>
        <AppField label="摘要 (summary，可选)" hint="用于 L4 轻召回展示，最多 300 字符" span2>
          <input
            v-model="noteForm.summary"
            class="admin-input"
            maxlength="300"
            placeholder="一句话提炼核心经验，便于 L4 低成本注入"
          />
        </AppField>
        <AppField label="正文 (body)" hint="支持纯文本或 Markdown，严禁写入敏感凭据或 PII" span2>
          <textarea
            v-model="noteForm.body"
            class="admin-textarea"
            rows="8"
            placeholder="记录可复用的领域经验、操作要点或避坑总结..."
          />
        </AppField>
        <AppField label="修订说明 (change_reason，可选)" hint="记入 kb_note_revisions 审计" span2>
          <input
            v-model="noteForm.change_reason"
            class="admin-input"
            placeholder="如 管理员补充验证结论"
          />
        </AppField>
      </div>

      <label class="admin-checkbox">
        <input v-model="noteForm.pinned" type="checkbox" />
        置顶保护（pinned：在检索评分中获得优先加权）
      </label>

      <template #footer>
        <AppButton variant="secondary" @click="editorOpen = false">取消</AppButton>
        <AppButton :loading="savingNote" @click="submitNote">
          {{ editingNoteId ? '保存新修订' : '创建笔记' }}
        </AppButton>
      </template>
    </AppDrawer>

    <!-- Section 4: Revision History Drawer -->
    <AppDrawer
      :open="revDrawerOpen"
      :title="revTargetNote ? `修订历史：${revTargetNote.title}` : '笔记修订历史'"
      :subtitle="revTargetNote ? `${revTargetNote.namespace} / ${revTargetNote.slug} · 当前版本 v${revTargetNote.version}` : ''"
      @close="revDrawerOpen = false"
    >
      <div v-if="loadingRevisions" class="py-8 text-center text-xs" style="color: var(--text-muted);">
        正在加载修订历史...
      </div>
      <div v-else-if="revisions.length" class="flex flex-col gap-3">
        <div
          v-for="(rev, idx) in revisions"
          :key="rev.revision_id || `${rev.note_id}-v${rev.version}`"
          class="rounded-xl border p-3.5 flex flex-col gap-2"
          style="background: var(--surface-elevated); border-color: var(--border);"
        >
          <div class="flex flex-wrap items-center justify-between gap-2">
            <div class="flex items-center gap-1.5 flex-wrap">
              <StatusBadge tone="info">v{{ rev.version }}</StatusBadge>
              <StatusBadge v-if="revTargetNote && rev.version === revTargetNote.version" tone="ok">
                当前版本
              </StatusBadge>
              <StatusBadge :tone="confidenceTone(rev.confidence)">
                {{ rev.confidence }}
              </StatusBadge>
            </div>
            <AppButton
              variant="secondary"
              size="sm"
              :disabled="Boolean(revTargetNote && rev.version === revTargetNote.version)"
              :loading="rollingBackVersion === rev.version"
              @click="rollbackToVersion(rev)"
            >
              <RotateCcw class="h-3.5 w-3.5" />
              回滚到此版本
            </AppButton>
          </div>

          <div class="text-[11px] flex flex-wrap items-center gap-x-3 gap-y-1" style="color: var(--text-muted);">
            <span>修改者：{{ rev.updated_by || '-' }}</span>
            <span>时间：{{ formatTs(rev.created_at) }}</span>
            <span v-if="rev.change_reason">说明：{{ rev.change_reason }}</span>
          </div>

          <div
            class="text-xs rounded-lg px-2.5 py-1.5 border"
            style="background: var(--surface); border-color: var(--border); color: var(--text-secondary);"
          >
            {{ revisionDiffSummary(rev, idx) }}
          </div>

          <div class="text-xs">
            <div class="font-medium">{{ rev.title }}</div>
            <div v-if="rev.summary" class="mt-0.5" style="color: var(--text-secondary);">
              {{ rev.summary }}
            </div>
          </div>

          <div v-if="rev.tags?.length" class="flex flex-wrap gap-1">
            <StatusBadge v-for="t in rev.tags" :key="t" tone="neutral">{{ t }}</StatusBadge>
          </div>

          <pre class="admin-pre max-h-48">{{ rev.body }}</pre>
        </div>
      </div>
      <EmptyState v-else text="该笔记暂无历史修订记录。" />

      <template #footer>
        <AppButton variant="secondary" @click="revDrawerOpen = false">关闭</AppButton>
      </template>
    </AppDrawer>
  </div>
</template>
