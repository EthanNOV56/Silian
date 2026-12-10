import { beforeEach, describe, expect, it, vi } from 'vitest';
import { apiFetch, setUnauthorizedHandler } from '../src/lib/api';
import { confirmAction, confirmState, resolveConfirm } from '../src/lib/confirm';
import { clearAllDirtyFlags, hasUnsavedChanges, setDirtyFlag } from '../src/lib/dirty';
import { applyTheme, themeMode, toggleTheme } from '../src/lib/theme';

describe('Admin WebUI v2 UI infrastructure', () => {
  beforeEach(() => {
    window.localStorage.clear();
    clearAllDirtyFlags();
  });

  it('defaults to dark theme and persists light/dark toggle', () => {
    applyTheme('dark');
    expect(themeMode.value).toBe('dark');
    expect(document.documentElement.getAttribute('data-theme')).toBe('dark');

    toggleTheme();
    expect(themeMode.value).toBe('light');
    expect(document.documentElement.getAttribute('data-theme')).toBe('light');
    expect(window.localStorage.getItem('silian_admin_theme')).toBe('light');
  });

  it('tracks dirty flags across multiple sections', () => {
    expect(hasUnsavedChanges.value).toBe(false);
    setDirtyFlag('sec-a', true);
    expect(hasUnsavedChanges.value).toBe(true);
    setDirtyFlag('sec-b', true);
    setDirtyFlag('sec-a', false);
    expect(hasUnsavedChanges.value).toBe(true);
    setDirtyFlag('sec-b', false);
    expect(hasUnsavedChanges.value).toBe(false);
  });

  it('resolves confirm dialog promises cleanly', async () => {
    const p1 = confirmAction({ title: '删除确认', message: '确认删除？', danger: true });
    expect(confirmState.open).toBe(true);
    expect(confirmState.danger).toBe(true);
    resolveConfirm(true);
    expect(await p1).toBe(true);
    expect(confirmState.open).toBe(false);

    const p2 = confirmAction({ title: '取消确认', message: '确认取消？' });
    resolveConfirm(false);
    expect(await p2).toBe(false);
  });

  it('invokes unauthorized handler on 401 response', async () => {
    const onUnauth = vi.fn();
    setUnauthorizedHandler(onUnauth);
    const fetchSpy = vi
      .spyOn(globalThis, 'fetch')
      .mockResolvedValue(new Response(JSON.stringify({ error: 'unauthorized' }), { status: 401 }));

    await expect(apiFetch('/api/admin/overview')).rejects.toThrow('unauthorized');
    expect(onUnauth).toHaveBeenCalledTimes(1);
    fetchSpy.mockRestore();
  });
});
