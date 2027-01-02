import { describe, expect, it } from 'vitest';
import { keyUse, keysLeft } from './savedKeys';
import { SavedKey } from '../types/amoeba';

const base: SavedKey = { app: 'stripe', key: 'KEY', used_as: [] };

describe('saved keys', () => {
  it('says where a key goes', () => {
    expect(keyUse(base)).toBe('not used by any installed app');
    expect(keyUse({ ...base, used_as: ['app_environment'] })).toContain('restarts');
    expect(keyUse({ ...base, used_as: ['request_header'], sent_to: 'api.stripe.com' })).toBe(
      'sent to api.stripe.com',
    );
  });

  it('counts what is left after a lockdown', () => {
    const done = { at: 1, by: 'ana', how: 'renewed' as const };
    expect(keysLeft([base, { ...base, key: 'B', done }])).toBe(1);
  });
});
