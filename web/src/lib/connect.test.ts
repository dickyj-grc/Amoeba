import { describe, expect, it } from 'vitest';
import { CLIENTS, clientConfig, connectAdvice, installedMcpUrl, supportsSignIn, TOKEN_PLACEHOLDER } from './connect';

const info = (https: boolean, oauth: boolean) => ({
  version: '0.1.8',
  hub_url: `${https ? 'https' : 'http'}://gw.example.com/mcp/hub`,
  https,
  oauth,
});
const HUB = 'https://gw.example.com/mcp/hub';
const public_ = info(true, true);
const local = info(false, false);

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

// @lat: [[gateway#Gateway#Built-in HTTPS#Connect card#Client picker]]
describe('clientConfig', () => {
  it('offers every client, each with a place to put it and a next step', () => {
    expect(CLIENTS.map((c) => c.id)).toEqual(['connector', 'claude-code', 'gemini-cli', 'vscode', 'cursor', 'codex']);
    for (const { id } of CLIENTS) {
      for (const i of [public_, local]) {
        const c = clientConfig(id, i);
        expect(c.where.length).toBeGreaterThan(0);
        expect(c.then.length).toBeGreaterThan(0);
        expect(c.snippet).toContain(i.hub_url);
      }
    }
  });

  it('signs in with OAuth only where both the client and the gateway can', () => {
    expect(supportsSignIn('gemini-cli', public_)).toBe(true);
    expect(supportsSignIn('gemini-cli', info(true, false))).toBe(false);
    expect(supportsSignIn('claude-code', local)).toBe(false);
    expect(supportsSignIn('vscode', public_)).toBe(false);
    expect(supportsSignIn('cursor', public_)).toBe(false);
    expect(clientConfig('claude-code', local).auth).toBe('token');
    expect(clientConfig('claude-code', public_, 'token').auth).toBe('token');
  });

  it('never puts a token in a sign-in config, and always a placeholder otherwise', () => {
    for (const { id } of CLIENTS) {
      const c = clientConfig(id, public_);
      if (c.auth === 'oauth') {
        expect(c.snippet).not.toContain('Bearer');
      } else {
        // A narrow Use apps token, never an admin token.
        expect(`${c.snippet} ${c.then}`).toContain('Use apps');
        expect(`${c.snippet} ${c.then}`).not.toMatch(/admin token/i);
        expect(c.snippet).toMatch(/Bearer|bearer_token_env_var/);
      }
    }
  });

  it('writes Claude Code commands', () => {
    expect(clientConfig('claude-code', public_).snippet).toBe(`claude mcp add --transport http --scope user amoeba ${HUB}`);
    expect(clientConfig('claude-code', public_).then).toContain('/mcp');
    expect(clientConfig('claude-code', local).snippet).toContain(`--header "Authorization: Bearer ${TOKEN_PLACEHOLDER}"`);
    expect(clientConfig('claude-code', local).then).toContain('http://gw.example.com/mcp');
  });

  it('writes Gemini CLI settings with httpUrl', () => {
    const oauth = clientConfig('gemini-cli', public_);
    expect(oauth.where).toContain('~/.gemini/settings.json');
    expect(JSON.parse(oauth.snippet)).toEqual({ mcpServers: { amoeba: { httpUrl: HUB } } });
    expect(oauth.then).toContain('/mcp auth amoeba');
    const token = JSON.parse(clientConfig('gemini-cli', local).snippet);
    expect(token.mcpServers.amoeba.headers.Authorization).toBe(`Bearer ${TOKEN_PLACEHOLDER}`);
  });

  it('writes VS Code mcp.json with a hidden token prompt', () => {
    const c = clientConfig('vscode', public_);
    expect(c.where).toContain('.vscode/mcp.json');
    const cfg = JSON.parse(c.snippet);
    expect(cfg.inputs[0]).toMatchObject({ type: 'promptString', id: 'amoeba-token', password: true });
    expect(cfg.servers.amoeba).toEqual({
      type: 'http',
      url: HUB,
      headers: { Authorization: 'Bearer ${input:amoeba-token}' },
    });
  });

  it('writes Cursor mcp.json reading the token from the environment', () => {
    const c = clientConfig('cursor', public_);
    expect(c.where).toContain('~/.cursor/mcp.json');
    expect(JSON.parse(c.snippet).mcpServers.amoeba).toEqual({
      url: HUB,
      headers: { Authorization: 'Bearer ${env:AMOEBA_TOKEN}' },
    });
  });

  it('writes Codex config.toml', () => {
    const oauth = clientConfig('codex', public_);
    expect(oauth.where).toBe('~/.codex/config.toml');
    expect(oauth.snippet).toBe(`[mcp_servers.amoeba]\nurl = "${HUB}"\noauth_resource = "${HUB}"`);
    expect(oauth.then).toContain('codex mcp login amoeba');
    expect(clientConfig('codex', public_, 'token').snippet).toBe(
      `[mcp_servers.amoeba]\nurl = "${HUB}"\nbearer_token_env_var = "AMOEBA_TOKEN"`,
    );
  });

  it('finds /mcp next to the hub', () => {
    expect(installedMcpUrl(HUB)).toBe('https://gw.example.com/mcp');
  });
});
