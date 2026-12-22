import { describe, expect, it } from 'vitest';
import { MAX_CATALOG_EDITS, catalogRows, catalogSaveBlock, describeDiagnostic, refusal, toggleGrant } from './catalogEdits';
import { CatalogDiagnostic, CatalogResource } from '../types/amoeba';

// @lat: [[access-catalog#Console flow#Editing access#Editor limits]]
describe('catalogSaveBlock', () => {
  it('allows Save only from 1 to 128 pending edits', () => {
    expect(MAX_CATALOG_EDITS).toBe(128);
    expect(catalogSaveBlock(0)).toBe('No changes to save.');
    expect(catalogSaveBlock(1)).toBeNull();
    expect(catalogSaveBlock(128)).toBeNull();
    expect(catalogSaveBlock(129)).toContain('at most 128 changes');
    expect(catalogSaveBlock(129)).toContain('129 are pending');
  });

  it('names the refused operation, its path and the reason', () => {
    const text = describeDiagnostic({
      resource: '/r', action: 'get', operation: 'read', methods: ['GET'], path: 'r',
      reason: "'read' is reserved for method-wide access and cannot name a path rule", suggestion: 'get.r',
    });
    expect(text).toBe("read (GET r): 'read' is reserved for method-wide access and cannot name a path rule. Add a custom action with a dedicated name, for example get.r.");
  });
});

// @lat: [[access-catalog#Console flow#Editing access#Refused suggestions]]
describe('catalogRows and toggleGrant', () => {
  const resources: CatalogResource[] = [{id: '/r', label: '/r', actions: [
    {id: 'get', operation: 'read', kind: 'read', match: {path: 'r', methods: ['GET']}},
  ]}, {id: '/ok', label: '/ok', actions: [
    {id: 'get', operation: 'openapi.get.ok', kind: 'read', match: {path: 'ok', methods: ['GET']}},
  ]}];
  const invalid: CatalogDiagnostic[] = [{resource: '/r', action: 'get', operation: 'read', methods: ['GET'], path: 'r',
    reason: "'read' is reserved for method-wide access and cannot name a path rule"}];
  const permissions = {read: ['admin'], 'openapi.get.ok': ['admin']};

  it('keeps an existing permission editable and revocable next to a refused suggestion', () => {
    const rows = catalogRows(resources, invalid, permissions, []);
    expect(rows.map(row => [row.label, row.action.operation])).toEqual([
      ['/r', 'read'], ['/ok', 'openapi.get.ok'], ['Existing access', 'read'],
    ]);
    expect(refusal(invalid, rows[0])).toBe(invalid[0]);
    expect(refusal(invalid, rows[2])).toBeUndefined();
    expect(toggleGrant(new Map(), rows[0], 'admin', permissions, invalid).size).toBe(0);

    const revoke = toggleGrant(new Map(), rows[2], 'admin', permissions, invalid);
    expect(JSON.parse(JSON.stringify([...revoke.values()]))).toEqual([
      {action: {id: 'read', operation: 'read', kind: 'other'}, expected_roles: ['admin'], roles: []},
    ]);
    const grant = toggleGrant(new Map(), rows[2], 'writer', permissions, invalid);
    expect([...grant.values()][0].roles).toEqual(['admin', 'writer']);
    expect(toggleGrant(grant, rows[2], 'writer', permissions, invalid).size).toBe(0);
  });

  it('lets a valid suggestion or a custom action cover its operation', () => {
    const custom = [{label: 'Custom', action: {id: 'x', operation: 'x.call', kind: 'other' as const}}];
    const rows = catalogRows(resources, [], {...permissions, 'x.call': ['admin']}, custom);
    expect(rows.map(row => row.label)).toEqual(['/r', '/ok', 'Custom']);
  });
});
