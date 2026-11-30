import { describe, expect, it } from 'vitest';
import { lockoutReason, parseRoles, reachSummary, unknownRoles, usernameFromToken } from './users';
import { ManagedUser } from '../types/amoeba';

const user = (username: string, is_admin: boolean): ManagedUser => ({
  username,
  roles: is_admin ? ['admin'] : ['analyst'],
  org_id: 'org',
  is_admin,
  can_reach: [],
  connected_apps: 0,
});

describe('users', () => {
  it('reads the username from a token', () => {
    const payload = btoa(JSON.stringify({ sub: 'siti.rahman' })).replace(/=+$/, '');
    expect(usernameFromToken(`x.${payload}.y`)).toBe('siti.rahman');
    expect(usernameFromToken('garbage')).toBeNull();
    expect(usernameFromToken(null)).toBeNull();
  });

  it('parses roles and spots typos', () => {
    expect(parseRoles(' analyst, admin  analyst ')).toEqual(['analyst', 'admin']);
    expect(unknownRoles(['analist', 'admin'], ['admin', 'analyst'])).toEqual(['analist']);
  });

  it('summarises reach', () => {
    expect(reachSummary([])).toBe('Nothing yet');
    expect(
      reachSummary([
        { service: 'finance-db', operations: ['add'], tools: ['a', 'b'] },
        { service: 'hr', operations: ['read'] },
      ]),
    ).toBe('finance-db (2 tools), hr');
  });

  it('mirrors the lockout rules', () => {
    const users = [user('dicky', true), user('siti', false)];
    expect(lockoutReason(users, 'dicky', 'ops', 'delete')).toBe('dicky is the last admin.');
    expect(lockoutReason(users, 'siti', 'dicky', 'delete')).toBeNull();
    expect(lockoutReason(users, 'dicky', 'dicky', 'delete')).toBe('You cannot delete yourself.');
    const two = [...users, user('ops', true)];
    expect(lockoutReason(two, 'dicky', 'ops', 'demote')).toBeNull();
    expect(lockoutReason(two, 'ops', 'ops', 'demote')).toBe('You cannot remove your own admin role.');
  });
});
