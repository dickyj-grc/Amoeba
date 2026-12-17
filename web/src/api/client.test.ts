import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// The client reads its token from browser storage; give it a minimal browser.
function storage(): Storage {
  const m = new Map<string, string>();
  return {
    getItem: (k) => m.get(k) ?? null,
    setItem: (k, v) => void m.set(k, v),
    removeItem: (k) => void m.delete(k),
    clear: () => m.clear(),
    key: () => null,
    get length() {
      return m.size;
    },
  };
}

let calls: { url: string; headers: Record<string, string> }[] = [];

function answer(status: number, body: string) {
  vi.stubGlobal(
    'fetch',
    vi.fn(async (url: string, init: RequestInit) => {
      calls.push({ url, headers: init.headers as Record<string, string> });
      return new Response(body, { status, headers: { 'content-type': 'application/json' } });
    }),
  );
}

async function client() {
  const mod = await import('./client');
  mod.api.setToken('console-token');
  return mod;
}

beforeEach(() => {
  calls = [];
  vi.resetModules();
  vi.stubGlobal('sessionStorage', storage());
  vi.stubGlobal('localStorage', storage());
  vi.stubGlobal('window', { location: { hash: '' }, dispatchEvent: () => true });
});

afterEach(() => vi.unstubAllGlobals());

describe('activity reads', () => {
  // @lat: [[activity#Activity console#Reads use the admin API]]
  it('reads the admin activity API with the console token and keeps the status of a failure', async () => {
    answer(200, JSON.stringify({ items: [], next_before: null, rows_searched: 0, searched_back_to_ms: null }));
    const { api } = await client();
    await api.activity('/admin/activity/requests?limit=50');
    await api.activityLookup('dup:id.1');
    await api.activitySummary(24);
    expect(calls.map((c) => c.url)).toEqual([
      '/admin/activity/requests?limit=50',
      '/admin/activity/request?request_id=dup%3Aid.1',
      '/admin/activity/summary?window_hours=24',
    ]);
    expect(calls[0].headers.Authorization).toBe('Bearer console-token');

    answer(403, '{"error":"no_organisation"}');
    const mod = await client();
    const err = await mod.api.activitySummary(24).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(mod.ApiError);
    expect((err as InstanceType<typeof mod.ApiError>).status).toBe(403);
    expect((err as Error).message).toContain('no_organisation');
  });

  it('refuses to send anything but an activity path', async () => {
    answer(200, '{}');
    const { api } = await client();
    await expect(api.activity('/admin/users')).rejects.toThrow();
    expect(calls).toHaveLength(0);
  });
});
