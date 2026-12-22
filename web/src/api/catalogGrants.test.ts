import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { CatalogGrant } from '../types/amoeba';

// Access Catalog Save access, as the console sends it. The grid's own
// selection state lives inside a React component and this project has no DOM
// test environment, so the payload is checked where it leaves the console:
// the API client. The gateway derives operation rules from each action's
// `match` and permissions from `roles` (covered by the Rust acceptance test).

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

type Sent = { url: string; method?: string; headers: Record<string, string>; body?: string };
let sent: Sent[] = [];

function answer(status: number, body: string | null) {
  vi.stubGlobal(
    'fetch',
    vi.fn(async (url: string, init: RequestInit) => {
      sent.push({
        url,
        method: init.method,
        headers: init.headers as Record<string, string>,
        body: init.body as string | undefined,
      });
      return new Response(body, { status, headers: { 'content-type': 'application/json' } });
    }),
  );
}

beforeEach(() => {
  sent = [];
  vi.resetModules();
  vi.stubGlobal('sessionStorage', storage());
  vi.stubGlobal('localStorage', storage());
  vi.stubGlobal('window', { location: { hash: '' }, dispatchEvent: () => true });
});

afterEach(() => vi.unstubAllGlobals());

const write = {
  id: 'write',
  operation: 'books.write',
  kind: 'update' as const,
  description: 'Update a book',
  input: { type: 'object' },
  match: { path: 'books/{id}', methods: ['POST'] },
};
const list = {
  id: 'list',
  operation: 'books.list',
  kind: 'read' as const,
  match: { path: 'books', methods: ['GET'] },
};

describe('Access Catalog Save access payload', () => {
  it('sends exactly the selected catalog actions, their expected roles and the new roles', async () => {
    answer(204, null);
    const { api } = await import('./client');
    api.setToken('console-token');
    const grants: CatalogGrant[] = [
      { resource: 'books', action: write, expected_roles: [], roles: ['writer'] },
      { resource: 'books', action: list, expected_roles: ['reader'], roles: [] },
    ];
    await api.saveCatalogGrants('books catalog/1', grants);

    expect(sent).toHaveLength(1);
    expect(sent[0].url).toBe('/admin/services/books%20catalog%2F1/catalog');
    expect(sent[0].method).toBe('PATCH');
    expect(sent[0].headers.Authorization).toBe('Bearer console-token');
    const body = JSON.parse(sent[0].body ?? 'null');
    // The action is sent unchanged: its operation and match become the rule.
    expect(body).toEqual(grants);
    expect(body.map((g: CatalogGrant) => [g.action.operation, g.action.match, g.roles])).toEqual([
      ['books.write', { path: 'books/{id}', methods: ['POST'] }, ['writer']],
      ['books.list', { path: 'books', methods: ['GET'] }, []],
    ]);
  });

  it('approves catalog tools only with the reviewed revision header', async () => {
    answer(200, '{"approved":["books_write"],"changed":[]}');
    const { api } = await import('./client');
    api.setToken('console-token');
    await api.approveTools('books', 'rev-123');
    expect(sent[0].url).toBe('/admin/apps/books/tools/approve');
    expect(sent[0].method).toBe('POST');
    expect(sent[0].headers['x-amoeba-catalog-review']).toBe('rev-123');
  });
});
