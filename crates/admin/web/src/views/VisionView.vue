<script setup lang="ts">
import { Plus, RefreshCw, Search } from 'lucide-vue-next';
import { onMounted, reactive, ref, watch } from 'vue';
import AppButton from '@/components/ui/AppButton.vue';
import AppCard from '@/components/ui/AppCard.vue';
import AppDrawer from '@/components/ui/AppDrawer.vue';
import AppField from '@/components/ui/AppField.vue';
import EmptyState from '@/components/ui/EmptyState.vue';
import StatusBadge from '@/components/ui/StatusBadge.vue';
import { apiFetch, errorMessage, formatBytes, formatTs } from '@/lib/api';
import { confirmAction } from '@/lib/confirm';
import { useDirtyScope } from '@/lib/dirty';
import { toastError, toastSuccess } from '@/lib/toast';

interface VisualRefAsset {
  asset_id: string;
  category: string;
  variant?: string;
  display_name: string;
  caption_template?: string;
  tags?: string[];
  priority: number;
  enabled: boolean;
  mime_type: string;
  byte_size: number;
  updated_at_ms?: number;
}

interface MediaAssetRow {
  asset_id: string;
  cache_scope: string;
  sha256_prefix: string;
  dhash?: string;
  mime: string;
  width?: number;
  height?: number;
  hit_count: number;
  status: string;
  caption?: string;
}

interface VisionAuditRow {
  created_at: number;
  audience_kind: string;
  status: string;
  cache_hit: string;
  dhash_distance?: number;
  model?: string;
  http_status?: number;
  byte_size: number;
  elapsed_ms: number;
  reason?: string;
}

const CATEGORY_LABELS: Record<string, string> = {
  body_3view: '全身三视图 (body_3view)',
  face_sheet: '脸部表情表 (face_sheet)',
  hairstyle: '发型参考 (hairstyle)',
  outfit: '服装参考 (outfit)',
  prop: '道具参考 (prop)',
  scene: '场景参考 (scene)',
};

const loading = ref(false);
const savingCfg = ref(false);
const savingRef = ref(false);
const busyId = ref<string | null>(null);

// Reference assets
const refAssets = ref<VisualRefAsset[]>([]);
const drawerOpen = ref(false);
const editingRefId = ref<string | null>(null);
const refFilePreview = ref('');
const refFileDataUrl = ref('');
const refForm = reactive({
  asset_id: '',
  category: 'body_3view',
  variant: '',
  display_name: '',
  caption_template: '',
  tagsText: '',
  priority: 100,
  enabled: true,
});

// Vision runtime & config
const runtimeMeta = ref<{
  provider_configured?: boolean;
  api_key_configured?: boolean;
  allow_private?: boolean;
  model?: string;
  api_key_env?: string;
}>({});
const stats = ref<{
  total_assets?: number;
  public_assets?: number;
  private_assets?: number;
  total_hits?: number;
  exact_hits?: number;
  dhash_hits?: number;
}>({});
const rawVisionCfg = ref<Record<string, unknown>>({});
const cfgMeta = ref('updated_by: -');
const lockedRoots = ref('(空)');
const lockedRemote = ref('false');

const vsForm = reactive({
  enabled: false,
  dhash_enabled: true,
  persist_media_memory: true,
  allow_group_open_floor_images: false,
  dhash_max_distance: 6,
  max_images_per_message: 3,
  max_images_per_turn: 4,
  max_image_bytes: 5242880,
  image_detail: 'auto',
  turn_limit: 4,
  person_hourly_limit: 30,
  global_hourly_limit: 120,
});

const vsSnap = ref('');
const vsDirty = ref(false);
const vsDirtyScope = useDirtyScope('vision-cfg');

watch(
  vsForm,
  () => {
    if (!vsSnap.value) return;
    const d = JSON.stringify(vsForm) !== vsSnap.value;
    vsDirty.value = d;
    vsDirtyScope.setDirty(d);
  },
  { deep: true },
);

// Cached media assets & audits
const mediaAssets = ref<MediaAssetRow[]>([]);
const visionAudits = ref<VisionAuditRow[]>([]);
const assetFilter = reactive({ scope: '', status: '' });
const auditFilter = reactive({ status: '', hit: '' });

function readFileAsDataUrl(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(String(reader.result ?? ''));
    reader.onerror = () => reject(new Error('读取本地图片失败'));
    reader.readAsDataURL(file);
  });
}

async function onFileSelected(e: Event): Promise<void> {
  const input = e.target as HTMLInputElement | null;
  const file = input?.files?.[0];
  if (!file) {
    refFilePreview.value = '';
    refFileDataUrl.value = '';
    return;
  }
  try {
    const url = await readFileAsDataUrl(file);
    refFilePreview.value = url;
    refFileDataUrl.value = url;
  } catch (err) {
    toastError(errorMessage(err));
  }
}

function openCreateRef(): void {
  editingRefId.value = null;
  refForm.asset_id = '';
  refForm.category = 'body_3view';
  refForm.variant = '';
  refForm.display_name = '';
  refForm.caption_template = '';
  refForm.tagsText = '';
  refForm.priority = 100;
  refForm.enabled = true;
  refFilePreview.value = '';
  refFileDataUrl.value = '';
  drawerOpen.value = true;
}

function openEditRef(a: VisualRefAsset): void {
  editingRefId.value = a.asset_id;
  refForm.asset_id = a.asset_id;
  refForm.category = a.category || 'body_3view';
  refForm.variant = a.variant ?? '';
  refForm.display_name = a.display_name;
  refForm.caption_template = a.caption_template ?? '';
  refForm.tagsText = (a.tags ?? []).join(', ');
  refForm.priority = a.priority ?? 100;
  refForm.enabled = a.enabled !== false;
  refFilePreview.value = '';
  refFileDataUrl.value = '';
  drawerOpen.value = true;
}

async function submitRefAsset(): Promise<void> {
  if (!refForm.display_name.trim()) {
    toastError('请填写显示名称（display_name）');
    return;
  }
  const tags = refForm.tagsText
    .split(/[,，]/)
    .map((s) => s.trim())
    .filter(Boolean);
  const priority = Number.isFinite(Number(refForm.priority)) ? Number(refForm.priority) : 100;

  savingRef.value = true;
  try {
    if (editingRefId.value) {
      await apiFetch(`/api/admin/visual-assets/${encodeURIComponent(editingRefId.value)}`, {
        method: 'PUT',
        body: JSON.stringify({
          category: refForm.category,
          variant: refForm.variant.trim(),
          display_name: refForm.display_name.trim(),
          caption_template: refForm.caption_template.trim(),
          tags,
          priority,
          enabled: refForm.enabled,
        }),
      });
      toastSuccess(`视觉参考图资产 ${editingRefId.value} 已更新`);
    } else {
      if (!refFileDataUrl.value) {
        toastError('请选择要上传的图片文件（PNG / JPEG / WebP，最大 12 MiB）');
        return;
      }
      const created = await apiFetch<{ asset_id?: string }>('/api/admin/visual-assets', {
        method: 'POST',
        body: JSON.stringify({
          asset_id: refForm.asset_id.trim() || null,
          category: refForm.category,
          variant: refForm.variant.trim(),
          display_name: refForm.display_name.trim(),
          caption_template: refForm.caption_template.trim(),
          tags,
          priority,
          enabled: refForm.enabled,
          image_base64: refFileDataUrl.value,
        }),
      });
      toastSuccess(`已上传视觉参考图资产 ${created.asset_id ?? ''}`);
    }
    drawerOpen.value = false;
    await loadVisualRefs();
  } catch (err) {
    toastError(`保存资产失败：${errorMessage(err)}`);
  } finally {
    savingRef.value = false;
  }
}

async function deleteRefAsset(a: VisualRefAsset): Promise<void> {
  const ok = await confirmAction({
    title: `删除参考图资产「${a.asset_id}」？`,
    message: '删除后将从磁盘与数据库移除该参考图，不可恢复。',
    confirmLabel: '确认删除',
    danger: true,
  });
  if (!ok) return;
  busyId.value = `ref:${a.asset_id}`;
  try {
    await apiFetch(`/api/admin/visual-assets/${encodeURIComponent(a.asset_id)}`, { method: 'DELETE' });
    toastSuccess(`已删除视觉参考图资产 ${a.asset_id}`);
    await loadVisualRefs();
  } catch (err) {
    toastError(`删除失败：${errorMessage(err)}`);
  } finally {
    busyId.value = null;
  }
}

async function loadVisualRefs(): Promise<void> {
  const res = await apiFetch<{ assets?: VisualRefAsset[] }>('/api/admin/visual-assets');
  refAssets.value = res.assets ?? [];
}

async function loadMediaAssets(): Promise<void> {
  const sc = encodeURIComponent(assetFilter.scope);
  const st = encodeURIComponent(assetFilter.status);
  const res = await apiFetch<{ assets?: MediaAssetRow[] }>(
    `/api/admin/vision/assets?cache_scope=${sc}&status=${st}&limit=50`,
  );
  mediaAssets.value = res.assets ?? [];
}

async function deleteMediaAsset(a: MediaAssetRow): Promise<void> {
  const ok = await confirmAction({
    title: '清除该图片缓存资产？',
    message: '将清除缓存资产及关联媒体记忆。',
    confirmLabel: '确认清除',
    danger: true,
  });
  if (!ok) return;
  busyId.value = `ma:${a.asset_id}`;
  try {
    await apiFetch(`/api/admin/vision/assets/${encodeURIComponent(a.asset_id)}`, { method: 'DELETE' });
    toastSuccess('已清除缓存资产及关联媒体记忆');
    await loadAll();
  } catch (err) {
    toastError(`清除失败：${errorMessage(err)}`);
  } finally {
    busyId.value = null;
  }
}

async function loadVisionAudits(): Promise<void> {
  const s = encodeURIComponent(auditFilter.status.trim());
  const h = encodeURIComponent(auditFilter.hit);
  const res = await apiFetch<{ audits?: VisionAuditRow[] }>(
    `/api/admin/vision/audits?status=${s}&cache_hit=${h}&limit=50`,
  );
  visionAudits.value = res.audits ?? [];
}

async function loadAll(): Promise<void> {
  loading.value = true;
  try {
    const [res] = await Promise.all([
      apiFetch<{
        runtime?: typeof runtimeMeta.value;
        stats?: typeof stats.value;
        config?: Record<string, unknown>;
        updated_by?: string;
        updated_at?: number;
      }>('/api/admin/vision'),
      loadVisualRefs(),
    ]);
    runtimeMeta.value = res.runtime ?? {};
    stats.value = res.stats ?? {};
    const c = res.config ?? {};
    rawVisionCfg.value = JSON.parse(JSON.stringify(c)) as Record<string, unknown>;
    vsForm.enabled = Boolean(c.enabled);
    vsForm.dhash_enabled = c.dhash_enabled !== false;
    vsForm.persist_media_memory = c.persist_media_memory !== false;
    vsForm.allow_group_open_floor_images = Boolean(c.allow_group_open_floor_images);
    vsForm.dhash_max_distance = Number(c.dhash_max_distance ?? 6);
    vsForm.max_images_per_message = Number(c.max_images_per_message ?? 3);
    vsForm.max_images_per_turn = Number(c.max_images_per_turn ?? 4);
    vsForm.max_image_bytes = Number(c.max_image_bytes ?? 5242880);
    vsForm.image_detail = typeof c.image_detail === 'string' ? c.image_detail : 'auto';
    vsForm.turn_limit = Number(c.turn_limit ?? 4);
    vsForm.person_hourly_limit = Number(c.person_hourly_limit ?? 30);
    vsForm.global_hourly_limit = Number(c.global_hourly_limit ?? 120);
    lockedRoots.value =
      Array.isArray(c.allowed_local_roots) && c.allowed_local_roots.length
        ? c.allowed_local_roots.map((x) => String(x)).join(', ')
        : '(空)';
    lockedRemote.value = String(Boolean(c.allow_remote_url_fetch));
    cfgMeta.value = `updated_by: ${res.updated_by ?? 'default'} · ${formatTs(res.updated_at)}`;
    vsSnap.value = JSON.stringify(vsForm);
    vsDirty.value = false;
    vsDirtyScope.setDirty(false);

    await Promise.all([loadMediaAssets(), loadVisionAudits()]);
  } catch (err) {
    if (errorMessage(err) !== 'unauthorized') {
      toastError(`加载视觉与媒体失败：${errorMessage(err)}`);
    }
  } finally {
    loading.value = false;
  }
}

async function saveVisionConfig(): Promise<void> {
  savingCfg.value = true;
  try {
    const prev = rawVisionCfg.value;
    await apiFetch('/api/admin/vision/config', {
      method: 'PUT',
      body: JSON.stringify({
        enabled: vsForm.enabled,
        dhash_enabled: vsForm.dhash_enabled,
        dhash_max_distance: Number(vsForm.dhash_max_distance),
        dhash_scan_limit: Number(prev.dhash_scan_limit ?? 2000),
        max_images_per_message: Number(vsForm.max_images_per_message),
        max_images_per_turn: Number(vsForm.max_images_per_turn),
        max_image_bytes: Number(vsForm.max_image_bytes),
        fetch_timeout_ms: Number(prev.fetch_timeout_ms ?? 8000),
        image_detail: vsForm.image_detail,
        allow_group_open_floor_images: vsForm.allow_group_open_floor_images,
        persist_media_memory: vsForm.persist_media_memory,
        allowed_local_roots: Array.isArray(prev.allowed_local_roots) ? prev.allowed_local_roots : [],
        allow_remote_url_fetch: Boolean(prev.allow_remote_url_fetch),
        remote_fetch_timeout_ms: Number(prev.remote_fetch_timeout_ms ?? 8000),
        person_hourly_limit: Number(vsForm.person_hourly_limit),
        global_hourly_limit: Number(vsForm.global_hourly_limit),
        turn_limit: Number(vsForm.turn_limit),
        max_retries: Number(prev.max_retries ?? 1),
        retry_backoff_ms: Number(prev.retry_backoff_ms ?? 500),
      }),
    });
    toastSuccess('视觉与媒体配置已保存');
    await loadAll();
  } catch (err) {
    toastError(`保存视觉配置失败：${errorMessage(err)}`);
  } finally {
    savingCfg.value = false;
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
        刷新视觉与媒体
      </AppButton>
    </div>

    <!-- 1. Visual Reference Assets -->
    <AppCard
      title="角色视觉参考图资产库（Visual Reference Assets）"
      subtitle="绘图插件自动按景别与标签选图，并拼入序位图注提示词"
    >
      <template #actions>
        <AppButton size="sm" @click="openCreateRef">
          <Plus class="h-3.5 w-3.5" />
          上传新建资产
        </AppButton>
      </template>

      <div v-if="refAssets.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>预览</th>
              <th>资产 ID / 名称</th>
              <th>分类 / 变体</th>
              <th>图注模板</th>
              <th>标签 / 优先级</th>
              <th>状态 / 文件信息</th>
              <th>操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="a in refAssets" :key="a.asset_id">
              <td>
                <img
                  :src="`/api/admin/visual-assets/${encodeURIComponent(a.asset_id)}/file?t=${encodeURIComponent(String(a.updated_at_ms ?? 0))}`"
                  :alt="a.display_name"
                  loading="lazy"
                  class="w-16 h-16 object-cover rounded-lg border"
                  style="border-color: var(--border); background: var(--code-bg);"
                />
              </td>
              <td>
                <code class="inline-code">{{ a.asset_id }}</code>
                <div class="text-xs mt-0.5" style="color: var(--text-muted);">{{ a.display_name }}</div>
              </td>
              <td>
                <StatusBadge tone="info">{{ CATEGORY_LABELS[a.category] ?? a.category }}</StatusBadge>
                <div class="text-[11px] mt-0.5" style="color: var(--text-muted);">
                  variant: <code class="inline-code">{{ a.variant || '-' }}</code>
                </div>
              </td>
              <td>{{ a.caption_template || '-' }}</td>
              <td>
                <div class="flex flex-wrap gap-1 mb-1">
                  <StatusBadge v-for="t in a.tags ?? []" :key="t">{{ t }}</StatusBadge>
                  <span v-if="!(a.tags ?? []).length" class="text-xs" style="color: var(--text-muted);">-</span>
                </div>
                <div class="text-[11px]" style="color: var(--text-muted);">priority: {{ a.priority }}</div>
              </td>
              <td>
                <StatusBadge :tone="a.enabled ? 'ok' : 'err'">{{ a.enabled ? '启用' : '停用' }}</StatusBadge>
                <div class="text-[11px] mt-0.5" style="color: var(--text-muted);">
                  {{ a.mime_type }} · {{ formatBytes(a.byte_size) }}
                </div>
              </td>
              <td>
                <div class="flex flex-wrap gap-1.5">
                  <AppButton variant="secondary" size="sm" @click="openEditRef(a)">编辑</AppButton>
                  <AppButton variant="danger" size="sm" :loading="busyId === `ref:${a.asset_id}`" @click="deleteRefAsset(a)">
                    删除
                  </AppButton>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="尚未上传角色视觉参考图资产，点击右上角「上传新建资产」添加。" />
    </AppCard>

    <!-- 2. Vision Runtime & Stats -->
    <AppCard title="视觉后端状态与缓存命中统计（零密钥）">
      <div class="flex flex-wrap items-center gap-2 mb-2.5 text-xs">
        <StatusBadge :tone="runtimeMeta.provider_configured ? 'ok' : 'warn'">
          {{ runtimeMeta.provider_configured ? '已配置视觉模型' : '未配置 [providers.vision]' }}
        </StatusBadge>
        <StatusBadge :tone="runtimeMeta.api_key_configured ? 'ok' : 'warn'">
          {{ runtimeMeta.api_key_configured ? '密钥已就绪' : '未检测到环境变量密钥' }}
        </StatusBadge>
        <StatusBadge :tone="runtimeMeta.allow_private ? 'warn' : 'neutral'">
          allow_private={{ Boolean(runtimeMeta.allow_private) }}
        </StatusBadge>
        <span style="color: var(--text-secondary);">模型：<code class="inline-code">{{ runtimeMeta.model || '-' }}</code></span>
        <span style="color: var(--text-secondary);">密钥变量：<code class="inline-code">{{ runtimeMeta.api_key_env || 'VISION_API_KEY' }}</code></span>
      </div>
      <div class="flex flex-wrap gap-2">
        <StatusBadge>
          总资产 {{ stats.total_assets ?? 0 }}（公共 {{ stats.public_assets ?? 0 }} / 私域 {{ stats.private_assets ?? 0 }}）
        </StatusBadge>
        <StatusBadge tone="ok">
          总命中 {{ stats.total_hits ?? 0 }}（精确 {{ stats.exact_hits ?? 0 }} / dHash {{ stats.dhash_hits ?? 0 }}）
        </StatusBadge>
      </div>
    </AppCard>

    <!-- 3. Vision Hot Config -->
    <AppCard
      title="视觉理解热配置"
      subtitle="本地根目录白名单与远程拉取开关启动锁定；识别与限流参数可热更新"
      :dirty="vsDirty"
    >
      <template #actions>
        <StatusBadge>{{ cfgMeta }}</StatusBadge>
      </template>

      <div class="flex flex-wrap gap-2 mb-3">
        <label class="admin-checkbox"><input v-model="vsForm.enabled" type="checkbox" /> 启用图片理解（含纯图可回复）</label>
        <label class="admin-checkbox"><input v-model="vsForm.dhash_enabled" type="checkbox" /> 启用纯 Rust dHash 相近图缓存</label>
        <label class="admin-checkbox"><input v-model="vsForm.persist_media_memory" type="checkbox" /> 写入同域图片语义记忆</label>
        <label class="admin-checkbox"><input v-model="vsForm.allow_group_open_floor_images" type="checkbox" /> 允许群内未 @ 纯图自然接话</label>
      </div>

      <div class="grid grid-cols-2 sm:grid-cols-4 gap-3 mb-3">
        <AppField label="dHash 最大汉明距离" hint="0..16">
          <input v-model.number="vsForm.dhash_max_distance" type="number" min="0" max="16" class="admin-input" />
        </AppField>
        <AppField label="单消息最多图片" hint="1..8">
          <input v-model.number="vsForm.max_images_per_message" type="number" min="1" max="8" class="admin-input" />
        </AppField>
        <AppField label="单回合最多图片" hint="1..8">
          <input v-model.number="vsForm.max_images_per_turn" type="number" min="1" max="8" class="admin-input" />
        </AppField>
        <AppField label="单图最大字节（Bytes）">
          <input v-model.number="vsForm.max_image_bytes" type="number" min="1024" class="admin-input" />
        </AppField>
        <AppField label="清晰度模式（image_detail）">
          <select v-model="vsForm.image_detail" class="admin-select">
            <option value="auto">auto</option>
            <option value="low">low</option>
            <option value="high">high</option>
          </select>
        </AppField>
        <AppField label="单轮识图上限">
          <input v-model.number="vsForm.turn_limit" type="number" min="1" class="admin-input" />
        </AppField>
        <AppField label="单人每小时上限">
          <input v-model.number="vsForm.person_hourly_limit" type="number" min="1" class="admin-input" />
        </AppField>
        <AppField label="全局每小时上限">
          <input v-model.number="vsForm.global_hourly_limit" type="number" min="1" class="admin-input" />
        </AppField>
      </div>

      <div
        class="rounded-lg border px-3 py-2 mb-3 flex flex-wrap gap-3 text-xs"
        style="background: var(--surface-elevated); border-color: var(--border); color: var(--text-muted);"
      >
        <span>锁定本地白名单：<code class="inline-code">{{ lockedRoots }}</code></span>
        <span>锁定远程 URL 拉取：<code class="inline-code">{{ lockedRemote }}</code></span>
      </div>

      <AppButton :loading="savingCfg" @click="saveVisionConfig">保存视觉配置</AppButton>
    </AppCard>

    <!-- 4. Cached Media Assets -->
    <AppCard title="图片缓存资产（media_assets）" subtitle="按 D1 严格分域隔离，支持按条清除缓存及关联媒体记忆">
      <div class="grid grid-cols-1 sm:grid-cols-3 gap-2.5 mb-3">
        <select v-model="assetFilter.scope" class="admin-select">
          <option value="">全部作用域</option>
          <option value="public">public（群聊 / 公共）</option>
          <option value="private">private（全部私聊）</option>
        </select>
        <select v-model="assetFilter.status" class="admin-select">
          <option value="">全部状态</option>
          <option value="ready">ready</option>
          <option value="deleted">deleted</option>
        </select>
        <AppButton variant="secondary" @click="loadMediaAssets">
          <Search class="h-3.5 w-3.5" />
          筛选资产
        </AppButton>
      </div>

      <div v-if="mediaAssets.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>作用域</th>
              <th>指纹 (SHA / dHash)</th>
              <th>类型 / 尺寸</th>
              <th>命中</th>
              <th>状态</th>
              <th>描述</th>
              <th>操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="a in mediaAssets" :key="a.asset_id">
              <td><code class="inline-code">{{ a.cache_scope }}</code></td>
              <td>
                <code class="inline-code">{{ a.sha256_prefix }}</code>
                <div class="text-[11px] font-mono mt-0.5" style="color: var(--text-muted);">{{ a.dhash || '-' }}</div>
              </td>
              <td class="whitespace-nowrap">{{ a.mime }}<div class="text-[11px]" style="color: var(--text-muted);">{{ a.width ?? '-' }}x{{ a.height ?? '-' }}</div></td>
              <td>{{ a.hit_count }}</td>
              <td><StatusBadge :tone="a.status === 'ready' ? 'ok' : 'neutral'">{{ a.status }}</StatusBadge></td>
              <td class="max-w-[300px] break-words">{{ a.caption || '-' }}</td>
              <td>
                <AppButton
                  v-if="a.status === 'ready'"
                  variant="danger"
                  size="sm"
                  :loading="busyId === `ma:${a.asset_id}`"
                  @click="deleteMediaAsset(a)"
                >
                  清除
                </AppButton>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无匹配的图片缓存资产。" />
    </AppCard>

    <!-- 5. Vision Audits -->
    <AppCard title="视觉调用与缓存审计" subtitle="无图片字节 / 无密钥 / 无路径">
      <div class="grid grid-cols-1 sm:grid-cols-3 gap-2.5 mb-3">
        <input v-model="auditFilter.status" class="admin-input" placeholder="状态（ok / cache_hit / denied_private）" @keydown.enter="loadVisionAudits" />
        <select v-model="auditFilter.hit" class="admin-select">
          <option value="">全部命中类型</option>
          <option value="none">none</option>
          <option value="exact_md5">exact_md5</option>
          <option value="exact_sha256">exact_sha256</option>
          <option value="dhash_similar">dhash_similar</option>
        </select>
        <AppButton variant="secondary" @click="loadVisionAudits">
          <Search class="h-3.5 w-3.5" />
          查询审计
        </AppButton>
      </div>

      <div v-if="visionAudits.length" class="admin-table-wrap">
        <table class="admin-table">
          <thead>
            <tr>
              <th>时间</th>
              <th>受众</th>
              <th>状态</th>
              <th>缓存命中</th>
              <th>距离</th>
              <th>模型</th>
              <th>HTTP</th>
              <th>大小 / 耗时</th>
              <th>原因</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="(a, idx) in visionAudits" :key="idx">
              <td class="whitespace-nowrap">{{ formatTs(a.created_at) }}</td>
              <td>{{ a.audience_kind }}</td>
              <td><StatusBadge :tone="a.status === 'ok' || a.status === 'cache_hit' ? 'ok' : 'warn'">{{ a.status }}</StatusBadge></td>
              <td>{{ a.cache_hit }}</td>
              <td>{{ a.dhash_distance ?? '-' }}</td>
              <td>{{ a.model || '-' }}</td>
              <td>{{ a.http_status ?? '-' }}</td>
              <td class="whitespace-nowrap">{{ a.byte_size }}B / {{ a.elapsed_ms }}ms</td>
              <td>{{ a.reason || '-' }}</td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState v-else text="暂无视觉调用审计记录。" />
    </AppCard>

    <!-- Upload / Edit Visual Reference Drawer -->
    <AppDrawer
      :open="drawerOpen"
      :title="editingRefId ? `编辑参考图元数据：${editingRefId}` : '上传并新建视觉参考图资产'"
      subtitle="支持 PNG / JPEG / WebP，单文件最大 12 MiB"
      @close="drawerOpen = false"
    >
      <div class="grid grid-cols-1 sm:grid-cols-2 gap-3 mb-3">
        <AppField v-if="!editingRefId" label="参考图文件" hint="PNG / JPEG / WebP" span2>
          <input type="file" accept="image/png,image/jpeg,image/webp" class="admin-input" @change="onFileSelected" />
          <img
            v-if="refFilePreview"
            :src="refFilePreview"
            alt="待上传预览"
            class="mt-2 w-24 h-24 object-cover rounded-lg border"
            style="border-color: var(--border);"
          />
        </AppField>
        <AppField label="资产 ID（可选）" hint="留空自动生成">
          <input
            v-model="refForm.asset_id"
            class="admin-input"
            :disabled="Boolean(editingRefId)"
            placeholder="如 body_default / hair_ponytail"
          />
        </AppField>
        <AppField label="分类（category）">
          <select v-model="refForm.category" class="admin-select">
            <option v-for="(lbl, key) in CATEGORY_LABELS" :key="key" :value="key">{{ lbl }}</option>
          </select>
        </AppField>
        <AppField label="变体（variant）" hint="如 loose / default">
          <input v-model="refForm.variant" class="admin-input" placeholder="default" />
        </AppField>
        <AppField label="显示名称（display_name）">
          <input v-model="refForm.display_name" class="admin-input" placeholder="如 全身基础三视图" />
        </AppField>
        <AppField label="优先级（priority）" hint="越大越优先">
          <input v-model.number="refForm.priority" type="number" class="admin-input" />
        </AppField>
        <AppField label="匹配标签（tags）" hint="逗号分隔">
          <input v-model="refForm.tagsText" class="admin-input" placeholder="indoor, casual" />
        </AppField>
        <AppField label="图注模板（caption_template）" hint="自动拼入“图N是…”提示词" span2>
          <input v-model="refForm.caption_template" class="admin-input" placeholder="如 全身三视图（体型、比例与基础设定）" />
        </AppField>
      </div>

      <label class="admin-checkbox">
        <input v-model="refForm.enabled" type="checkbox" />
        启用该参考图参与自动选图（enabled）
      </label>

      <template #footer>
        <AppButton variant="secondary" @click="drawerOpen = false">取消</AppButton>
        <AppButton :loading="savingRef" @click="submitRefAsset">
          {{ editingRefId ? '保存元数据修改' : '上传并保存资产' }}
        </AppButton>
      </template>
    </AppDrawer>
  </div>
</template>
