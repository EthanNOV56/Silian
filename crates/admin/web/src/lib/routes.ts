export type TabId =
  | 'overview'
  | 'providers'
  | 'access'
  | 'persona'
  | 'memory'
  | 'knowledge'
  | 'social'
  | 'worldlife'
  | 'proactive'
  | 'tools'
  | 'vision'
  | 'channels'
  | 'plugins'
  | 'settings';

export type NavGroupId = 'core' | 'cognition' | 'capabilities' | 'system';

export interface NavItem {
  id: TabId;
  label: string;
  shortLabel: string;
  group: NavGroupId;
  description: string;
}

export interface NavGroup {
  id: NavGroupId;
  label: string;
}

export const NAV_GROUPS: readonly NavGroup[] = [
  { id: 'core', label: '概览与基础' },
  { id: 'cognition', label: '灵魂与认知' },
  { id: 'capabilities', label: '能力与通道' },
  { id: 'system', label: '系统配置' },
] as const;

export const NAV_ITEMS: readonly NavItem[] = [
  {
    id: 'overview',
    label: '总览与日志',
    shortLabel: '总览',
    group: 'core',
    description: '实时运行 KPI、模型角色状态、级别着色日志与回执审计',
  },
  {
    id: 'providers',
    label: '模型与网络',
    shortLabel: '模型',
    group: 'core',
    description: 'Provider Sources、Model Instances、角色路由矩阵与出站代理',
  },
  {
    id: 'access',
    label: '权限与会话',
    shortLabel: '权限',
    group: 'core',
    description: 'Owner 管理、待审批来访、私/群白名单与安全防线',
  },
  {
    id: 'persona',
    label: '人格设定',
    shortLabel: '人格',
    group: 'cognition',
    description: '人格档案、动态语气预览、静态世界书、情绪与 Living Self 演进',
  },
  {
    id: 'memory',
    label: '记忆管理',
    shortLabel: '记忆',
    group: 'cognition',
    description: '记忆统计、FTS5/向量索引重建、记忆检索与规范图谱',
  },
  {
    id: 'knowledge',
    label: '知识库与规则',
    shortLabel: '知识库',
    group: 'cognition',
    description: '外置只读领域规则、命名空间经验笔记、修订历史与一键回滚',
  },
  {
    id: 'social',
    label: '社交关系',
    shortLabel: '社交',
    group: 'cognition',
    description: '跨聊隐私策略、身份绑定、关系基线、保护闸门与公开画像审查',
  },
  {
    id: 'worldlife',
    label: '世界与生活',
    shortLabel: '生活',
    group: 'cognition',
    description: '时空睡眠状态、饮食/意图/日记、群轻门控、外部活动锁与承诺日历',
  },
  {
    id: 'proactive',
    label: '主动消息',
    shortLabel: '主动',
    group: 'cognition',
    description: '白名单/模式/退避策略、联系人计数与 Shadow 拟稿时间线',
  },
  {
    id: 'tools',
    label: '工具与搜索',
    shortLabel: '工具',
    group: 'capabilities',
    description: '工具注册表、DeepSeek 搜索热配置与零正文审计',
  },
  {
    id: 'vision',
    label: '视觉与媒体',
    shortLabel: '视觉',
    group: 'capabilities',
    description: '角色视觉参考图资产库、识图缓存、热配置与审计',
  },
  {
    id: 'channels',
    label: '通道与动态',
    shortLabel: '通道',
    group: 'capabilities',
    description: '通道群管权限感知/禁言审计与社交动态预演发布',
  },
  {
    id: 'plugins',
    label: '插件与 Sidecar',
    shortLabel: '插件',
    group: 'capabilities',
    description: '插件热启停/热重启、安全参数热更新与生命周期审计',
  },
  {
    id: 'settings',
    label: '系统运行参数',
    shortLabel: '系统',
    group: 'system',
    description: '[memory]、[onebot]、自动分段回复、[logging] 与 [outbound_media]',
  },
] as const;

const VALID_TAB_SET = new Set<string>(NAV_ITEMS.map((item) => item.id));

export function isValidTab(raw: string): raw is TabId {
  return VALID_TAB_SET.has(raw);
}

export function parseHashTab(hash: string): TabId {
  const cleaned = hash.replace(/^#\/?/, '').split('?')[0]?.trim() ?? '';
  return isValidTab(cleaned) ? cleaned : 'overview';
}

export function tabHash(tab: TabId): string {
  return `#/${tab}`;
}
