import { flushPromises, mount } from '@vue/test-utils';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import AccessView from '../src/views/AccessView.vue';
import SocialView from '../src/views/SocialView.vue';

function jsonResponse(payload: unknown): Response {
  return new Response(JSON.stringify(payload), {
    status: 200,
    headers: { 'Content-Type': 'application/json' },
  });
}

describe('SocialView protection gates and observations UX', () => {
  beforeEach(() => {
    vi.restoreAllMocks();
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('disables unblock button on already-cleared gates and unlocks active gates cleanly', async () => {
    let ownerGate = {
      person_id: 'person:owner',
      gate_level: 'firm',
      stored_gate_level: 'firm',
      strike_points: 2,
      reason: 'severe_abuse',
      source: 'auto',
      updated_at_ms: 1_795_000_000_000,
    };
    const clearedGate = {
      person_id: 'person:alice',
      gate_level: 'none',
      stored_gate_level: 'none',
      strike_points: 0,
      reason: 'admin_webui_unblock',
      source: 'admin',
      updated_at_ms: 1_795_000_001_000,
    };

    const putCalls: string[] = [];
    vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
      const url = typeof input === 'string' ? input : input.toString();
      const method = init?.method ?? 'GET';
      if (url === '/api/admin/social/config') return jsonResponse({ config: {} });
      if (url === '/api/admin/social/bindings') return jsonResponse({ bindings: [] });
      if (url === '/api/admin/social/states') return jsonResponse({ states: [] });
      if (url.startsWith('/api/admin/social/disclosures')) return jsonResponse({ disclosures: [] });
      if (url.startsWith('/api/admin/social/observations')) {
        return jsonResponse({ observations: [], total: 0, limit: 100, offset: 0, has_more: false });
      }
      if (url === '/api/admin/social/protection-gates') {
        return jsonResponse({ gates: [ownerGate, clearedGate] });
      }
      if (method === 'PUT' && url.startsWith('/api/admin/social/protection-gates/')) {
        putCalls.push(url);
        ownerGate = {
          ...ownerGate,
          gate_level: 'none',
          stored_gate_level: 'none',
          strike_points: 0,
          reason: 'admin_webui_unblock',
          source: 'admin',
        };
        return jsonResponse({ ok: true });
      }
      return jsonResponse({});
    });

    const wrapper = mount(SocialView);
    await flushPromises();

    const buttons = wrapper.findAll('button');
    const activeUnblockBtn = buttons.find((b) => b.text().trim() === '一键解除');
    const alreadyClearedBtn = buttons.find((b) => b.text().trim() === '已解除');

    expect(activeUnblockBtn).toBeDefined();
    expect(alreadyClearedBtn).toBeDefined();
    expect(activeUnblockBtn?.attributes('disabled')).toBeUndefined();
    expect(alreadyClearedBtn?.attributes('disabled')).toBeDefined();

    // Clicking disabled already-cleared button must NOT trigger any PUT request.
    await alreadyClearedBtn?.trigger('click');
    await flushPromises();
    expect(putCalls).toHaveLength(0);

    // Clicking active unblock button triggers PUT and transitions row to disabled `已解除`.
    await activeUnblockBtn?.trigger('click');
    await flushPromises();
    expect(putCalls).toEqual(['/api/admin/social/protection-gates/person%3Aowner']);
    expect(wrapper.findAll('button').filter((b) => b.text().trim() === '一键解除')).toHaveLength(0);
    const clearedButtons = wrapper.findAll('button').filter((b) => b.text().trim() === '已解除');
    expect(clearedButtons).toHaveLength(2);
    for (const btn of clearedButtons) {
      expect(btn.attributes('disabled')).toBeDefined();
    }
  });

  it('filters and paginates social observations past the legacy 50-row cap', async () => {
    const requestedUrls: string[] = [];
    vi.spyOn(globalThis, 'fetch').mockImplementation(async (input) => {
      const url = typeof input === 'string' ? input : input.toString();
      if (url === '/api/admin/social/config') return jsonResponse({ config: {} });
      if (url === '/api/admin/social/bindings') return jsonResponse({ bindings: [] });
      if (url === '/api/admin/social/states') return jsonResponse({ states: [] });
      if (url === '/api/admin/social/protection-gates') return jsonResponse({ gates: [] });
      if (url.startsWith('/api/admin/social/disclosures')) return jsonResponse({ disclosures: [] });
      if (url.startsWith('/api/admin/social/observations')) {
        requestedUrls.push(url);
        const u = new URL(url, 'http://localhost');
        const offset = Number(u.searchParams.get('offset') ?? '0');
        const kind = u.searchParams.get('kind') ?? '';
        if (kind === 'boundary') {
          return jsonResponse({
            observations: [
              {
                id: 'obs:abuse:old-1',
                person_id: 'person:owner',
                audience: 'private',
                group_scope: '',
                kind: 'boundary',
                valence: -800,
                judgment: 'reflect:severe_abuse',
                occurred_at: 1_795_000_000_000,
                retracted: false,
              },
            ],
            total: 1,
            limit: 100,
            offset: 0,
            has_more: false,
          });
        }
        return jsonResponse({
          observations: [
            {
              id: offset === 0 ? 'obs:turn:120' : 'obs:turn:20',
              person_id: 'person:owner',
              audience: 'private',
              group_scope: '',
              kind: 'interaction',
              valence: 200,
              judgment: 'reflect:normal_positive',
              occurred_at: 1_795_000_010_000,
              retracted: false,
            },
          ],
          total: 120,
          limit: 100,
          offset,
          has_more: offset === 0,
        });
      }
      return jsonResponse({});
    });

    const wrapper = mount(SocialView);
    await flushPromises();

    expect(requestedUrls[0]).toContain('limit=100');
    expect(requestedUrls[0]).toContain('offset=0');
    expect(wrapper.text()).toContain('共 120 条');
    expect(wrapper.text()).toContain('obs:turn:120');

    // Navigate to next page -> offset=100.
    const nextBtn = wrapper.findAll('button').find((b) => b.text().trim() === '下一页');
    expect(nextBtn).toBeDefined();
    expect(nextBtn?.attributes('disabled')).toBeUndefined();
    await nextBtn?.trigger('click');
    await flushPromises();
    expect(requestedUrls[1]).toContain('offset=100');
    expect(wrapper.text()).toContain('obs:turn:20');

    // Filter by kind=boundary -> resets offset=0 and surfaces historical abuse row + judgment.
    const kindSelect = wrapper
      .findAll('select')
      .find((s) => s.html().includes('boundary（边界 / 风控）'));
    expect(kindSelect).toBeDefined();
    await kindSelect?.setValue('boundary');
    await flushPromises();
    expect(requestedUrls[2]).toContain('kind=boundary');
    expect(requestedUrls[2]).toContain('offset=0');
    expect(wrapper.text()).toContain('obs:abuse:old-1');
    expect(wrapper.text()).toContain('reflect:severe_abuse');
  });
});

describe('AccessView safety actors cleared state', () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('disables clear button for already-cleared actors and keeps active actors clearable', async () => {
    const postCalls: string[] = [];
    vi.spyOn(globalThis, 'fetch').mockImplementation(async (input, init) => {
      const url = typeof input === 'string' ? input : input.toString();
      const method = init?.method ?? 'GET';
      if (url === '/api/admin/access') {
        return jsonResponse({
          policy: { private_chat_enabled: false, auto_record_pending: true },
          owners: [],
          pending_requests: [],
          private_allowlist: [],
          group_allowlist: [],
        });
      }
      if (url === '/api/admin/safety/actors') {
        return jsonResponse({
          actors: [
            {
              actor_id: 'onebot:prod:9000:user:20001',
              blocked: true,
              active_cooldown: false,
              strike_count: 2,
              last_reason: 'severe_abuse',
            },
            {
              actor_id: 'onebot:prod:9000:user:20002',
              blocked: false,
              active_cooldown: false,
              strike_count: 0,
              last_reason: 'admin_cleared',
            },
          ],
          security_events: [],
        });
      }
      if (method === 'POST' && url.includes('/api/admin/safety/actors/')) {
        postCalls.push(url);
        return jsonResponse({ actors: [], security_events: [] });
      }
      return jsonResponse({});
    });

    const wrapper = mount(AccessView);
    await flushPromises();

    const activeClearBtn = wrapper.findAll('button').find((b) => b.text().trim() === '解除');
    const clearedBtn = wrapper.findAll('button').find((b) => b.text().trim() === '已解除');
    expect(activeClearBtn).toBeDefined();
    expect(clearedBtn).toBeDefined();
    expect(activeClearBtn?.attributes('disabled')).toBeUndefined();
    expect(clearedBtn?.attributes('disabled')).toBeDefined();

    await clearedBtn?.trigger('click');
    await flushPromises();
    expect(postCalls).toHaveLength(0);
  });
});
