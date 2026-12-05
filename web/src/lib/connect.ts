import { ServerInfo } from '../types/amoeba';

/** What the Connect card tells the person about ChatGPT and Claude.ai
 *  connectors, from the gateway's address and sign-in. */
// @lat: [[gateway#Gateway#Built-in HTTPS#Connect card]]
export function connectAdvice(info: ServerInfo): { ready: boolean; note: string } {
  if (!info.https) {
    return {
      ready: false,
      note:
        'ChatGPT and Claude only connect to a public HTTPS address. Start Amoeba with AMOEBA_DOMAIN set to a DNS name that points here (docker-compose.public.yml), or put a tunnel in front (docs/private-mode.md).',
    };
  }
  if (!info.oauth) {
    return {
      ready: true,
      note:
        "Amoeba's sign-in for connectors is off, so connectors sign in through your identity provider, or use a service token.",
    };
  }
  return {
    ready: true,
    note:
      'Add this URL as a custom connector in Claude, or as a connector in ChatGPT developer mode. You will sign in with your Amoeba account and approve access.',
  };
}

export type ClientId = 'connector' | 'claude-code' | 'gemini-cli' | 'vscode' | 'cursor' | 'codex';
export type AuthMode = 'oauth' | 'token';

export interface ClientConfig {
  id: ClientId;
  label: string;
  auth: AuthMode;
  /** Where the snippet goes: a file path, or where to paste it. */
  where: string;
  /** Exact text to copy. */
  snippet: string;
  /** What to do after pasting it. */
  then: string;
}

/** The clients the picker offers, in order. */
export const CLIENTS: { id: ClientId; label: string }[] = [
  { id: 'connector', label: 'ChatGPT / Claude.ai' },
  { id: 'claude-code', label: 'Claude Code' },
  { id: 'gemini-cli', label: 'Gemini CLI' },
  { id: 'vscode', label: 'VS Code' },
  { id: 'cursor', label: 'Cursor' },
  { id: 'codex', label: 'Codex' },
];

/** The placeholder for a Use apps token (console: CLI & MCP, Use apps).
 *  Never a full admin token. */
export const TOKEN_PLACEHOLDER = '<Use apps token>';
const TOKEN_ENV = 'AMOEBA_TOKEN';
const SERVER_NAME = 'amoeba';

/** `/mcp`, the installed-apps server, next to the hub. */
export function installedMcpUrl(hubUrl: string): string {
  return hubUrl.replace(/\/mcp\/hub\/?$/, '/mcp');
}

/** Whether a client can sign in with Amoeba's OAuth here. Amoeba's OAuth
 *  server needs a public HTTPS address, and VS Code and Cursor cannot
 *  register with it by default (their callbacks are not on loopback), so
 *  they use a token. */
export function supportsSignIn(id: ClientId, info: ServerInfo): boolean {
  if (!info.oauth || !info.https) return false;
  return id === 'connector' || id === 'claude-code' || id === 'gemini-cli' || id === 'codex';
}

const json = (value: unknown) => JSON.stringify(value, null, 2);

const envNote = `Set ${TOKEN_ENV} in the environment the client starts from, e.g. export ${TOKEN_ENV}='${TOKEN_PLACEHOLDER}'. Make the token in CLI & MCP, Use apps.`;

/** The exact config for one client. `auth` defaults to sign-in where the
 *  client and this gateway support it, else a token. */
export function clientConfig(id: ClientId, info: ServerInfo, auth?: AuthMode): ClientConfig {
  const canSignIn = supportsSignIn(id, info);
  const mode: AuthMode = id === 'connector' ? 'oauth' : auth === 'token' || !canSignIn ? 'token' : 'oauth';
  const hub = info.hub_url;
  const label = CLIENTS.find((c) => c.id === id)?.label ?? id;
  const base = { id, label, auth: mode };
  const bearer = `Bearer ${TOKEN_PLACEHOLDER}`;

  switch (id) {
    case 'connector':
      return {
        ...base,
        where: 'Claude: Customize, Connectors, Add custom connector. ChatGPT: add a connector in developer mode.',
        snippet: hub,
        then: connectAdvice(info).note,
      };
    case 'claude-code':
      return mode === 'oauth'
        ? {
            ...base,
            where: 'Run in a terminal.',
            snippet: `claude mcp add --transport http --scope user ${SERVER_NAME} ${hub}`,
            then: `In Claude Code, run /mcp, pick ${SERVER_NAME} and sign in with your Amoeba account in the browser.`,
          }
        : {
            ...base,
            where: 'Run in a terminal.',
            snippet: `claude mcp add --transport http --scope user ${SERVER_NAME} ${hub} \\\n  --header "Authorization: ${bearer}"`,
            then: `Replace ${TOKEN_PLACEHOLDER} with a token from CLI & MCP, Use apps. For every app's tools listed directly, use ${installedMcpUrl(hub)} instead.`,
          };
    case 'gemini-cli':
      return mode === 'oauth'
        ? {
            ...base,
            where: '~/.gemini/settings.json (or .gemini/settings.json in a project), merged into mcpServers.',
            snippet: json({ mcpServers: { [SERVER_NAME]: { httpUrl: hub } } }),
            then: `Start gemini and run /mcp auth ${SERVER_NAME}; sign in with your Amoeba account in the browser.`,
          }
        : {
            ...base,
            where: '~/.gemini/settings.json (or .gemini/settings.json in a project), merged into mcpServers.',
            snippet: json({
              mcpServers: { [SERVER_NAME]: { httpUrl: hub, headers: { Authorization: bearer } } },
            }),
            then: `Replace ${TOKEN_PLACEHOLDER} with a token from CLI & MCP, Use apps.`,
          };
    case 'vscode':
      return {
        ...base,
        where: '.vscode/mcp.json in your workspace (or MCP: Open User Configuration).',
        snippet: json({
          inputs: [
            {
              type: 'promptString',
              id: 'amoeba-token',
              description: 'Amoeba Use apps token',
              password: true,
            },
          ],
          servers: {
            [SERVER_NAME]: {
              type: 'http',
              url: hub,
              headers: { Authorization: 'Bearer ${input:amoeba-token}' },
            },
          },
        }),
        then: 'Start the server from the file; VS Code asks for the token once and stores it. Make it in CLI & MCP, Use apps.',
      };
    case 'cursor':
      return {
        ...base,
        where: '~/.cursor/mcp.json (or .cursor/mcp.json in a project).',
        snippet: json({
          mcpServers: {
            [SERVER_NAME]: { url: hub, headers: { Authorization: `Bearer \${env:${TOKEN_ENV}}` } },
          },
        }),
        then: envNote,
      };
    case 'codex':
      return mode === 'oauth'
        ? {
            ...base,
            where: '~/.codex/config.toml',
            snippet: `[mcp_servers.${SERVER_NAME}]\nurl = "${hub}"\noauth_resource = "${hub}"`,
            then: `Run codex mcp login ${SERVER_NAME} and sign in with your Amoeba account in the browser.`,
          }
        : {
            ...base,
            where: '~/.codex/config.toml',
            snippet: `[mcp_servers.${SERVER_NAME}]\nurl = "${hub}"\nbearer_token_env_var = "${TOKEN_ENV}"`,
            then: envNote,
          };
  }
}
