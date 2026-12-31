import { CatalogAction, CatalogDiagnostic, CatalogGrant, CatalogResource } from '../types/amoeba';

/** `existing` marks a stored permission that no grantable suggestion or custom action covers. */
export type CatalogRow = { resource?: string; label: string; action: CatalogAction; existing?: boolean };

/** The gateway accepts at most this many edits in one Save (`PATCH .../catalog`). */
export const MAX_CATALOG_EDITS = 128;

/**
 * Why Save is unavailable for this many pending edits, or null when it can
 * save. Edits are never split into several requests: one Save is all or nothing.
 */
export function catalogSaveBlock(count: number): string | null {
  if (count <= 0) return 'No changes to save.';
  if (count > MAX_CATALOG_EDITS) {
    return `Save accepts at most ${MAX_CATALOG_EDITS} changes at once; ${count} are pending. Undo ${count - MAX_CATALOG_EDITS} or more, save, then continue.`;
  }
  return null;
}

/** One line an admin can act on: what is refused, where, why, and an optional name to use instead. */
export function describeDiagnostic(item: CatalogDiagnostic): string {
  const target = item.path === undefined ? '' : ` (${item.methods.join(', ') || 'any method'} ${item.path})`;
  const hint = item.suggestion ? ` Add a custom action with a dedicated name, for example ${item.suggestion}.` : '';
  return `${item.operation}${target}: ${item.reason}.${hint}`;
}

/** The diagnostic for a suggestion the gateway refuses, if any. */
export function refusal(invalid: CatalogDiagnostic[], row: CatalogRow): CatalogDiagnostic | undefined {
  return invalid.find(item => item.resource === row.resource && item.action === row.action.id);
}

/**
 * Grid rows: the suggestions, then stored permissions no grantable row covers
 * (so they stay editable), then custom actions.
 */
export function catalogRows(
  resources: CatalogResource[], invalid: CatalogDiagnostic[], permissions: Record<string, string[]>, custom: CatalogRow[],
): CatalogRow[] {
  const listed: CatalogRow[] = resources.flatMap(resource => resource.actions.map(action => ({
    resource: resource.id, label: resource.label, action,
  })));
  const covered = new Set([...listed.filter(row => !refusal(invalid, row)), ...custom].map(row => row.action.operation));
  const existing: CatalogRow[] = Object.keys(permissions).filter(op => !covered.has(op)).map(op => ({
    label: 'Existing access',
    action: {id: op, operation: op, kind: 'other' as const},
    existing: true,
  }));
  return [...listed, ...existing, ...custom];
}

const storedRoles = (permissions: Record<string, string[]>, op: string) =>
  Object.prototype.hasOwnProperty.call(permissions, op) ? permissions[op] : [];

/** The roles ticked for an operation: the pending edit, or else what is stored. */
export function grantedRoles(edits: Map<string, CatalogGrant>, permissions: Record<string, string[]>, op: string): string[] {
  return edits.get(op)?.roles ?? storedRoles(permissions, op);
}

/** Pending edits after toggling `role` on `row`. A refused suggestion changes nothing. */
export function toggleGrant(
  edits: Map<string, CatalogGrant>, row: CatalogRow, role: string,
  permissions: Record<string, string[]>, invalid: CatalogDiagnostic[],
): Map<string, CatalogGrant> {
  const granted = grantedRoles(edits, permissions, row.action.operation).includes(role);
  return setGrant(edits, row, role, !granted, permissions, invalid);
}

/**
 * Pending edits with `role` granted or not on `row`. Unlike a toggle it can be
 * repeated, so two rows that share an operation do not undo each other.
 */
function setGrant(
  edits: Map<string, CatalogGrant>, row: CatalogRow, role: string, granted: boolean,
  permissions: Record<string, string[]>, invalid: CatalogDiagnostic[],
): Map<string, CatalogGrant> {
  if (refusal(invalid, row)) return edits;
  const op = row.action.operation;
  const expected = storedRoles(permissions, op);
  const selected = grantedRoles(edits, permissions, op);
  if (selected.includes(role) === granted) return edits;
  const next = new Map(edits);
  const roles = granted ? [...selected, role] : selected.filter(item => item !== role);
  if (roles.length === expected.length && expected.every(item => roles.includes(item))) {
    next.delete(op);
  } else {
    next.set(op, {resource: row.resource, action: row.action, expected_roles: expected, roles});
  }
  return next;
}

/**
 * Grants `role` every row in `shown` that can be granted. Existing access rows
 * are left out: they can hold admin permissions, so each needs its own tick.
 */
export function selectShown(
  edits: Map<string, CatalogGrant>, shown: CatalogRow[], role: string,
  permissions: Record<string, string[]>, invalid: CatalogDiagnostic[],
): Map<string, CatalogGrant> {
  return shown.filter(row => !row.existing)
    .reduce((next, row) => setGrant(next, row, role, true, permissions, invalid), edits);
}

/** Removes `role` from every row in `shown`, Existing access included, so no tick is left behind. */
export function clearShown(
  edits: Map<string, CatalogGrant>, shown: CatalogRow[], role: string,
  permissions: Record<string, string[]>, invalid: CatalogDiagnostic[],
): Map<string, CatalogGrant> {
  return shown.reduce((next, row) => setGrant(next, row, role, false, permissions, invalid), edits);
}

/** Adds to `target` every grant ticked for `source`, saved or pending. It never removes one. */
export function copyRole(
  edits: Map<string, CatalogGrant>, rows: CatalogRow[], source: string, target: string,
  permissions: Record<string, string[]>, invalid: CatalogDiagnostic[],
): Map<string, CatalogGrant> {
  return rows.filter(row => grantedRoles(edits, permissions, row.action.operation).includes(source))
    .reduce((next, row) => setGrant(next, row, target, true, permissions, invalid), edits);
}

const KINDS: CatalogAction['kind'][] = ['read', 'add', 'update', 'delete', 'other'];

/**
 * One line per role with pending edits, counted by kind, for example
 * `staff: grant 12 read, 1 add; remove 2 read`. Edits stay pending when the
 * admin picks another role, so every changed role is listed.
 */
export function summarizeEdits(edits: Map<string, CatalogGrant>): string[] {
  const all = [...edits.values()];
  const count = (changed: CatalogGrant[]) => KINDS
    .map(kind => [changed.filter(({action}) => action.kind === kind).length, kind] as const)
    .filter(([total]) => total > 0).map(([total, kind]) => `${total} ${kind}`).join(', ');
  const roles = [...new Set(all.flatMap(edit => [...edit.expected_roles, ...edit.roles]))].sort();
  return roles.flatMap(role => {
    const granted = count(all.filter(edit => edit.roles.includes(role) && !edit.expected_roles.includes(role)));
    const removed = count(all.filter(edit => !edit.roles.includes(role) && edit.expected_roles.includes(role)));
    const parts = [granted && `grant ${granted}`, removed && `remove ${removed}`].filter(Boolean);
    return parts.length ? [`${role}: ${parts.join('; ')}`] : [];
  });
}
