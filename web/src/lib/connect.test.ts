import { describe, expect, it } from 'vitest';
import { connectAdvice } from './connect';

const info = (https: boolean, oauth: boolean) => ({
  version: '0.1.8',
  hub_url: `${https ? 'https' : 'http'}://gw.example.com/mcp/hub`,
  https,
  oauth,
});

describe('connectAdvice', () => {
  it('asks for HTTPS before anything else', () => {
    const advice = connectAdvice(info(false, false));
    expect(advice.ready).toBe(false);
    expect(advice.note).toContain('AMOEBA_DOMAIN');
  });

  it('is ready over HTTPS, and says how sign-in works', () => {
    expect(connectAdvice(info(true, true))).toMatchObject({ ready: true });
    expect(connectAdvice(info(true, true)).note).toContain('sign in with your Amoeba account');
    expect(connectAdvice(info(true, false)).note).toContain('identity provider');
  });
});
