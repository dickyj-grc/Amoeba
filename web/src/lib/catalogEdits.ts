import { CatalogAction, CatalogDiagnostic, CatalogGrant, CatalogResource } from '../types/amoeba';

export type CatalogRow = { resource?: string; label: string; action: CatalogAction };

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
  }));
  return [...listed, ...existing, ...custom];
}

/** Pending edits after toggling `role` on `row`. A refused suggestion changes nothing. */
export function toggleGrant(
  edits: Map<string, CatalogGrant>, row: CatalogRow, role: string,
  permissions: Record<string, string[]>, invalid: CatalogDiagnostic[],
): Map<string, CatalogGrant> {
  if (refusal(invalid, row)) return edits;
  const op = row.action.operation;
  const expected = Object.prototype.hasOwnProperty.call(permissions, op) ? permissions[op] : [];
  const next = new Map(edits);
  const selected = next.get(op)?.roles ?? expected;
  const roles = selected.includes(role) ? selected.filter(item => item !== role) : [...selected, role];
  if (roles.length === expected.length && expected.every(item => roles.includes(item))) {
    next.delete(op);
  } else {
    next.set(op, {resource: row.resource, action: row.action, expected_roles: expected, roles});
  }
  return next;
}
