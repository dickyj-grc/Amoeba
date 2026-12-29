import { describe, expect, it } from 'vitest';
import {
  MAX_CATALOG_EDITS, catalogRows, catalogSaveBlock, clearShown, copyRole, describeDiagnostic, grantedRoles, refusal,
  selectShown, summarizeEdits, toggleGrant,
} from './catalogEdits';
import { CatalogAction, CatalogDiagnostic, CatalogGrant, CatalogResource } from '../types/amoeba';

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

// @lat: [[access-catalog#Console flow#Editing access#Select many and copy a role]]
describe('selectShown, clearShown and copyRole', () => {
  const action = (operation: string, kind: CatalogAction['kind'], path: string): CatalogAction =>
    ({id: kind, operation, kind, match: {path, methods: ['GET']}});
  const resources: CatalogResource[] = [
    {id: 'api', label: 'api-design', actions: [action('skill.api.read', 'read', 'skills/api')]},
    {id: 'sql', label: 'postgres', actions: [action('skill.sql.read', 'read', 'skills/sql')]},
    {id: 'new', label: 'Propose', actions: [action('skill.propose', 'add', 'proposals')]},
    {id: 'bad', label: 'Refused', actions: [action('read', 'read', 'bad')]},
  ];
  const invalid: CatalogDiagnostic[] = [{resource: 'bad', action: 'read', operation: 'read', methods: ['GET'], path: 'bad',
    reason: "'read' is reserved for method-wide access and cannot name a path rule"}];
  const permissions = {
    'skill.api.read': ['admin'], 'skill.sql.read': ['admin', 'dev'], read: ['admin'], 'skills.admin': ['admin', 'dev'],
  };
  const rows = catalogRows(resources, invalid, permissions, []);
  const none = new Map<string, CatalogGrant>();
  const ticked = (edits: Map<string, CatalogGrant>, role: string) =>
    [...new Set(rows.map(row => row.action.operation))].filter(op => grantedRoles(edits, permissions, op).includes(role));

  it('selects only the rows shown, for the selected role', () => {
    const edits = selectShown(none, rows.slice(0, 1), 'new', permissions, invalid);
    expect(ticked(edits, 'new')).toEqual(['skill.api.read']);
    expect(edits.get('skill.api.read')).toEqual({resource: 'api', action: resources[0].actions[0],
      expected_roles: ['admin'], roles: ['admin', 'new']});
    expect(ticked(edits, 'dev')).toEqual(ticked(none, 'dev'));
    expect(ticked(edits, 'admin')).toEqual(ticked(none, 'admin'));
  });

  it('skips refused suggestions and Existing access when selecting', () => {
    const edits = selectShown(none, rows, 'new', permissions, invalid);
    expect(ticked(edits, 'new')).toEqual(['skill.api.read', 'skill.sql.read', 'skill.propose']);
    expect(selectShown(none, rows.filter(row => row.label === 'Refused'), 'new', permissions, invalid).size).toBe(0);
  });

  it('gives the same result when select is repeated', () => {
    const once = selectShown(none, rows, 'new', permissions, invalid);
    expect(selectShown(once, rows, 'new', permissions, invalid)).toEqual(once);
  });

  it('clears only the rows shown, for the selected role', () => {
    const edits = clearShown(none, rows.filter(row => row.label === 'postgres'), 'dev', permissions, invalid);
    expect(ticked(edits, 'dev')).toEqual(['skills.admin']);
    expect(ticked(edits, 'admin')).toEqual(ticked(none, 'admin'));
  });

  it('leaves every shown row unticked after select then clear, Existing access included', () => {
    const cleared = clearShown(selectShown(none, rows, 'dev', permissions, invalid), rows, 'dev', permissions, invalid);
    expect(ticked(cleared, 'dev')).toEqual([]);
    expect(summarizeEdits(cleared)).toEqual(['dev: remove 1 read, 1 other']);
    // A role that had nothing is back where it started: nothing to save.
    expect(clearShown(selectShown(none, rows, 'new', permissions, invalid), rows, 'new', permissions, invalid).size).toBe(0);
  });

  it('ticks an operation shared by two rows once, and clears it once', () => {
    const shared = {id: 'again', operation: 'skill.api.read', kind: 'read' as const};
    const twice = [rows[0], {label: 'Again', action: shared}];
    const edits = selectShown(none, twice, 'new', permissions, invalid);
    expect(ticked(edits, 'new')).toEqual(['skill.api.read']);
    expect(clearShown(edits, twice, 'new', permissions, invalid).size).toBe(0);
  });

  it('copies saved and pending grants, keeps the target\'s own and the source as it was', () => {
    const pending = toggleGrant(none, rows[2], 'dev', permissions, invalid);
    const own = toggleGrant(pending, rows[0], 'senior', permissions, invalid);
    const edits = copyRole(own, rows, 'dev', 'senior', permissions, invalid);
    expect(ticked(edits, 'senior')).toEqual(['skill.api.read', 'skill.sql.read', 'skill.propose', 'skills.admin']);
    expect(ticked(edits, 'dev')).toEqual(ticked(pending, 'dev'));
    // A grant the target has saved stays when the source lacks it.
    expect(ticked(copyRole(none, rows, 'nobody', 'dev', permissions, invalid), 'dev')).toEqual(ticked(none, 'dev'));
  });

  it('does not copy a refused suggestion', () => {
    const refused = rows.filter(row => row.label === 'Refused');
    expect(copyRole(none, refused, 'admin', 'new', permissions, invalid).size).toBe(0);
  });

  it('counts pending changes by role, direction and kind', () => {
    expect(summarizeEdits(none)).toEqual([]);
    let edits = selectShown(none, rows, 'new', permissions, invalid);
    edits = toggleGrant(edits, rows[1], 'dev', permissions, invalid);
    expect(summarizeEdits(edits)).toEqual(['dev: remove 1 read', 'new: grant 2 read, 1 add']);
  });

  it('keeps more than 128 selected rows in one blocked save', () => {
    const many = (count: number) => selectShown(none, catalogRows([{id: 'm', label: 'm', actions:
      Array.from({length: count}, (_, i) => ({...action(`m.${i}`, 'read', `m/${i}`), id: `${i}`}))}], [], {}, []), 'new', {}, []);
    expect(catalogSaveBlock(many(128).size)).toBeNull();
    expect(many(129).size).toBe(129);
    expect(catalogSaveBlock(many(129).size)).toContain('129 are pending');
  });
});
