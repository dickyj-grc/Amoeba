import { ManagedUser, UserReach } from '../types/amoeba';

/** The signed-in username, read from the console token's `sub` (not verified here; the gateway does that). */
export function usernameFromToken(token: string | null): string | null {
  if (!token) return null;
  const part = token.split('.')[1];
  if (!part) return null;
  try {
    const json = atob(part.replace(/-/g, '+').replace(/_/g, '/').padEnd(Math.ceil(part.length / 4) * 4, '='));
    const sub = JSON.parse(json).sub;
    return typeof sub === 'string' ? sub : null;
  } catch {
    return null;
  }
}

/** Roles from a comma- or space-separated field: trimmed, no empties, no duplicates. */
export function parseRoles(text: string): string[] {
  const out: string[] = [];
  for (const role of text.split(/[\s,]+/)) {
    if (role && !out.includes(role)) out.push(role);
  }
  return out;
}

/** Roles the user typed that nothing in the catalog grants: likely typos. */
export function unknownRoles(roles: string[], known: string[]): string[] {
  return roles.filter((r) => !known.includes(r));
}

/** A one-line summary of what a user can reach, e.g. "finance-db (2 tools), hr". */
export function reachSummary(reach: UserReach[]): string {
  if (reach.length === 0) return 'Nothing yet';
  return reach
    .map((r) => (r.tools ? `${r.service} (${r.tools.length} tool${r.tools.length === 1 ? '' : 's'})` : r.service))
    .join(', ');
}

/** Why a delete or demotion would be refused, mirroring the gateway's rules. */
export function lockoutReason(
  users: ManagedUser[],
  target: string,
  me: string | null,
  action: 'delete' | 'demote',
): string | null {
  const user = users.find((u) => u.username === target);
  if (!user) return null;
  if (target === me && (action === 'delete' || user.is_admin)) {
    return action === 'delete' ? 'You cannot delete yourself.' : 'You cannot remove your own admin role.';
  }
  const admins = users.filter((u) => u.is_admin).length;
  if (user.is_admin && admins <= 1) {
    return `${target} is the last admin.`;
  }
  return null;
}
