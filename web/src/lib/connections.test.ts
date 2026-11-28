import { describe, expect, it } from 'vitest';
import { appName, groupByUser, serviceOfResource } from './connections';
import { OAuthConnection } from '../types/amoeba';

const base: OAuthConnection = {
  id: '1',
  user: 'dicky',
  client_id: 'https://claude.ai/oauth/client.json',
  client_name: null,
  resource: 'https://gw.example.com/v1/finance-db/',
  scope: 'mcp',
  created_at: 0,
  last_used_at: 0,
  expires_at: 0,
};

describe('connections', () => {
  it('names the service and app', () => {
    expect(serviceOfResource(base.resource)).toBe('finance-db');
    expect(appName(base)).toBe('claude.ai');
    expect(appName({ ...base, client_name: 'Claude' })).toBe('Claude');
  });

  it('groups by user', () => {
    const groups = groupByUser([
      { ...base, user: 'zed' },
      base,
      { ...base, id: '2' },
    ]);
    expect(groups.map(([u, list]) => [u, list.length])).toEqual([
      ['dicky', 2],
      ['zed', 1],
    ]);
  });
});
