import { describe, expect, it } from 'vitest';
import { NAV_GROUPS, NAV_ITEMS, isValidTab, parseHashTab, tabHash } from '../src/lib/routes';

describe('Admin WebUI v2 routes contract', () => {
  it('defines exactly 14 unique navigation items across 4 groups', () => {
    expect(NAV_GROUPS).toHaveLength(4);
    expect(NAV_ITEMS).toHaveLength(14);

    const ids = new Set(NAV_ITEMS.map((item) => item.id));
    const labels = new Set(NAV_ITEMS.map((item) => item.label));
    expect(ids.size).toBe(14);
    expect(labels.size).toBe(14);

    expect(NAV_ITEMS.filter((item) => item.label.includes('世界与生活'))).toHaveLength(1);
    expect(ids.has('knowledge')).toBe(true);
    expect(ids.has('channels')).toBe(true);
    expect(ids.has('settings')).toBe(true);
    expect(ids.has('world' as never)).toBe(false);
  });

  it('parses and serializes hash routes safely', () => {
    expect(parseHashTab('#/providers')).toBe('providers');
    expect(parseHashTab('#/knowledge')).toBe('knowledge');
    expect(parseHashTab('#/settings?sec=memory')).toBe('settings');
    expect(parseHashTab('')).toBe('overview');
    expect(parseHashTab('#/nonexistent')).toBe('overview');
    expect(isValidTab('overview')).toBe(true);
    expect(isValidTab('knowledge')).toBe(true);
    expect(isValidTab('invalid')).toBe(false);
    expect(tabHash('knowledge')).toBe('#/knowledge');
    expect(tabHash('channels')).toBe('#/channels');
  });
});
