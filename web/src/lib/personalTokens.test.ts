import { describe, expect, it } from 'vitest';
import { kindsFor, rolesFromToken, TOKEN_KINDS } from './personalTokens';

const token = (payload: object) =>
  `x.${btoa(JSON.stringify(payload)).replace(/=+$/, '').replace(/\+/g, '-').replace(/\//g, '_')}.y`;

describe('personal tokens', () => {
  it('reads roles from the console token', () => {
    expect(rolesFromToken(token({ roles: ['admin', 'analyst'] }))).toEqual(['admin', 'analyst']);
    expect(rolesFromToken('garbage')).toEqual([]);
    expect(rolesFromToken(null)).toEqual([]);
  });

  it('offers deploy and full admin only to those who may have them', () => {
    const kinds = (roles: string[]) => kindsFor(roles).map((k) => k.kind);
    expect(kinds(['analyst'])).toEqual(['use']);
    expect(kinds(['deployer'])).toEqual(['use', 'deploy']);
    expect(kinds(['admin'])).toEqual(['use', 'deploy', 'admin']);
  });

  it('keeps each kind within the gateway limit', () => {
    const limit = { use: 366, deploy: 90, admin: 30 };
    for (const k of TOKEN_KINDS) {
      for (const l of k.lifetimes) expect(l.seconds).toBeLessThanOrEqual(limit[k.kind] * 86400);
    }
  });
});
