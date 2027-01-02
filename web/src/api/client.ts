import type { TokenKind } from '../lib/personalTokens';
import {
  AppSettings,
  CatalogDiagnostic,
  CatalogGrant,
  CatalogResource,
  AppsListResponse,
  AppStatusResponse,
  IssuedPersonalToken,
  IssuedToken,
  ByNamePreview,
  LibraryEntry,
  LoginResponse,
  OAuthConnectionsResponse,
  SavedKeysResponse,
  UserInput,
  UsersResponse,
  ServiceItem,
  ServerInfo,
  ServiceTokenResponse,
  ToolsStatus,
  ActivitySummary,
  RequestLookup,
} from '../types/amoeba';
import { toServiceItem } from '../lib/services';

export interface SignInProvider {
  id: string;
  name: string;
  /** Where the browser goes to sign in, e.g. /auth/oidc/google/start. */
  start: string;
}

/**
 * Back from "Sign in with ...", the gateway puts the console token (or an
 * error) in the URL fragment, which never reaches a server log. Take it and
 * clear the address bar.
 */
function takeSignInFragment(): string | null {
  if (typeof window === 'undefined' || !window.location.hash.startsWith('#amoeba_')) return null;
  const params = new URLSearchParams(window.location.hash.slice(1));
  window.history.replaceState(null, '', window.location.pathname + window.location.search);
  const token = params.get('amoeba_token');
  if (token) {
    sessionStorage.setItem('amoeba_token', token);
    return null;
  }
  return params.get('amoeba_error');
}

/** An error from the identity provider sign-in, shown on the sign-in screen. */
export const signInError: string | null = takeSignInFragment();

/** A failed API call with its HTTP status, so a view can tell "admins only"
 *  (403) and "not in this gateway" (404) from other failures. */
export class ApiError extends Error {
  constructor(
    message: string,
    public readonly status: number,
  ) {
    super(message);
    this.name = 'ApiError';
  }
}

class AmoebaApiClient {
  private get baseUrl(): string {
    return '';
  }

  /** Identity providers to offer as "Sign in with ..." buttons. */
  public async listSignInProviders(): Promise<SignInProvider[]> {
    try {
      const res = await fetch(`${this.baseUrl}/auth/providers`);
      if (!res.ok) return [];
      const body = (await res.json()) as { providers?: SignInProvider[] };
      return body.providers ?? [];
    } catch {
      return [];
    }
  }

  public getToken(): string | null {
    return sessionStorage.getItem('amoeba_token') || localStorage.getItem('amoeba_token');
  }

  public setToken(token: string, persist: boolean = false): void {
    if (persist) {
      localStorage.setItem('amoeba_token', token);
    } else {
      sessionStorage.setItem('amoeba_token', token);
    }
  }

  public clearToken(): void {
    sessionStorage.removeItem('amoeba_token');
    localStorage.removeItem('amoeba_token');
  }

  private async request<T>(path: string, options: RequestInit = {}): Promise<T> {
    const token = this.getToken();
    const headers: Record<string, string> = {
      ...(options.headers as Record<string, string>),
    };

    if (token) {
      headers['Authorization'] = `Bearer ${token}`;
    }

    if (!(options.body instanceof FormData) && !headers['Content-Type']) {
      headers['Content-Type'] = 'application/json';
    }

    const response = await fetch(`${this.baseUrl}${path}`, {
      ...options,
      headers,
    });

    if (response.status === 401) {
      this.clearToken();
      window.dispatchEvent(new Event('amoeba:unauthorized'));
      throw new Error('Unauthorized or expired session');
    }

    if (!response.ok) {
      const errorText = await response.text();
      throw new ApiError(errorText || `Request failed with status ${response.status}`, response.status);
    }

    if (response.status === 204) {
      return null as T;
    }

    // 201/200 from the users API carry no body.
    const text = await response.text();
    return (text ? JSON.parse(text) : null) as T;
  }

  public async login(password: string, username: string = 'admin'): Promise<LoginResponse> {
    const res = await this.request<LoginResponse>('/auth/login', {
      method: 'POST',
      body: JSON.stringify({ username, password }),
    });
    this.setToken(res.token);
    return res;
  }

  public async listApps(): Promise<ServiceItem[]> {
    const list = await this.request<AppsListResponse>('/admin/apps', {
      method: 'GET',
    });

    if (!list || !list.apps) return [];

    // Sorted so rows keep their place between refreshes.
    const names = [...list.apps].sort();
    const statuses = await Promise.all(
      names.map(async (name) => {
        try {
          const status = await this.request<AppStatusResponse>(`/admin/apps/${encodeURIComponent(name)}`, {
            method: 'GET',
          });
          return toServiceItem(status);
        } catch (e) {
          return {
            name,
            state: { phase: 'Error' as const, active_requests: 0, error: 'status unavailable' },
          };
        }
      })
    );

    return statuses;
  }

  public async uninstallApp(name: string): Promise<void> {
    await this.request<void>(`/admin/apps/${encodeURIComponent(name)}`, {
      method: 'DELETE',
    });
  }

  public async issueToken(
    name: string,
    options: { orgId?: string; ttlSeconds?: number; label?: string } = {},
  ): Promise<ServiceTokenResponse> {
    return this.request<ServiceTokenResponse>(`/admin/apps/${encodeURIComponent(name)}/token`, {
      method: 'POST',
      body: JSON.stringify({
        org_id: options.orgId || undefined,
        ttl_seconds: options.ttlSeconds,
        label: options.label || undefined,
      }),
    });
  }

  public async listLibrary(): Promise<LibraryEntry[]> {
    return this.request<LibraryEntry[]>('/admin/library');
  }

  /** Installs a library app; `name` and `public` override the app's own.
   *  `replace` allows a name already in use; `overrides` adjust its settings. */
  public async installFromLibrary(
    id: string,
    options: {
      name?: string;
      public?: boolean;
      env?: Record<string, string>;
      secrets?: Record<string, string>;
      replace?: boolean;
      overrides?: AppSettings;
    },
  ): Promise<void> {
    await this.request(`/admin/library/${encodeURIComponent(id)}/install`, {
      method: 'POST',
      body: JSON.stringify({
        name: options.name || undefined,
        public: options.public,
        env: options.env ?? {},
        secrets: options.secrets ?? {},
        replace: options.replace ?? false,
        ...(options.overrides && Object.keys(options.overrides).length > 0 ? { overrides: options.overrides } : {}),
      }),
    });
  }

  /** The manifest an MCP Registry, npm or PyPI name would install, pinned
   *  to an exact version. Installs nothing. */
  public async previewByName(query: string, name?: string): Promise<ByNamePreview> {
    return this.request<ByNamePreview>('/admin/by-name/preview', {
      method: 'POST',
      body: JSON.stringify({ query, name: name || undefined }),
    });
  }

  /** Installs an MCP server by name. The gateway generates the manifest
   *  again from `query`; send the preview's `pinned_query`. */
  public async installByName(
    query: string,
    options: {
      name?: string;
      public?: boolean;
      env?: Record<string, string>;
      secrets?: Record<string, string>;
      replace?: boolean;
    },
  ): Promise<void> {
    await this.request('/admin/by-name/install', {
      method: 'POST',
      body: JSON.stringify({
        query,
        name: options.name || undefined,
        public: options.public,
        env: options.env ?? {},
        secrets: options.secrets ?? {},
        replace: options.replace ?? false,
      }),
    });
  }

  /** Approves an MCP app's current tool list, unblocking changed tools. */
  public async approveTools(name: string, review?: string): Promise<ToolsStatus> {
    return this.request<ToolsStatus>(`/admin/apps/${encodeURIComponent(name)}/tools/approve`, {
      method: 'POST',
      headers: review ? { 'x-amoeba-catalog-review': review } : undefined,
    });
  }

  /** Changes an installed app's settings; they are kept when it is upgraded. */
  public async updateSettings(name: string, settings: AppSettings): Promise<AppStatusResponse> {
    return this.request<AppStatusResponse>(`/admin/apps/${encodeURIComponent(name)}/settings`, {
      method: 'PATCH',
      body: JSON.stringify(settings),
    });
  }

  public async accessCatalog(name: string): Promise<{ resources: CatalogResource[] | null; invalid?: CatalogDiagnostic[]; mcp_review?: string | null }> {
    return this.request(`/admin/services/${encodeURIComponent(name)}/catalog`);
  }

  public async odooCatalogTemplate(): Promise<{ catalog: Record<string, unknown> }> {
    return this.request('/admin/services/catalog/odoo');
  }

  public async previewCatalog(source: unknown, fixture: unknown): Promise<{ resources: CatalogResource[]; invalid?: CatalogDiagnostic[] }> {
    return this.request('/admin/services/catalog/preview', {
      method: 'POST', body: JSON.stringify({source, fixture}),
    });
  }

  public async connectExternal(config: {
    name: string;
    external: {url: string; credentials: { role: string; secret: string }[]};
    secrets: Record<string, string>;
    template?: string;
    catalog?: unknown;
  }): Promise<void> {
    await this.request('/admin/services/external', {method: 'POST', body: JSON.stringify(config)});
  }

  public async saveCatalogGrants(name: string, grants: CatalogGrant[]): Promise<void> {
    await this.request(`/admin/services/${encodeURIComponent(name)}/catalog`, {
      method: 'PATCH',
      body: JSON.stringify(grants),
    });
  }

  /** A personal token for the CLI, `/mcp` or amoeba-mcp. See lib/personalTokens. */
  public async issueMcpToken(kind: TokenKind, ttlSeconds: number, label: string): Promise<IssuedPersonalToken> {
    return this.request<IssuedPersonalToken>('/auth/mcp-token', {
      method: 'POST',
      body: JSON.stringify({ kind, ttl_seconds: ttlSeconds, label }),
    });
  }

  /** The signed-in user's unexpired personal tokens (metadata only). */
  public async listMcpTokens(): Promise<IssuedToken[]> {
    return this.request<IssuedToken[]>('/auth/mcp-tokens');
  }

  public async revokeMcpToken(jti: string): Promise<void> {
    await this.request<null>(`/auth/mcp-tokens/${encodeURIComponent(jti)}`, { method: 'DELETE' });
  }

  public async listTokens(name: string): Promise<IssuedToken[]> {
    return this.request<IssuedToken[]>(`/admin/apps/${encodeURIComponent(name)}/tokens`);
  }

  public async revokeToken(name: string, jti: string): Promise<void> {
    await this.request<null>(
      `/admin/apps/${encodeURIComponent(name)}/tokens/${encodeURIComponent(jti)}`,
      { method: 'DELETE' },
    );
  }

  /** The gateway's version and the hub address connectors use. */
  public async serverInfo(): Promise<ServerInfo> {
    return this.request<ServerInfo>('/admin/server');
  }

  /** One read of the admin Activity API (`/admin/activity/...`); the
   *  gateway scopes it to the admin's own organisation. */
  public async activity<T>(path: string): Promise<T> {
    if (!path.startsWith('/admin/activity/')) throw new Error('not an activity path');
    return this.request<T>(path);
  }

  public async activityLookup(requestId: string): Promise<RequestLookup> {
    return this.activity<RequestLookup>(`/admin/activity/request?request_id=${encodeURIComponent(requestId)}`);
  }

  public async activitySummary(windowHours: number): Promise<ActivitySummary> {
    return this.activity<ActivitySummary>(`/admin/activity/summary?window_hours=${windowHours}`);
  }

  public async listUsers(): Promise<UsersResponse> {
    return this.request<UsersResponse>('/admin/users');
  }

  public async createUser(user: UserInput): Promise<void> {
    await this.request<null>('/admin/users', { method: 'POST', body: JSON.stringify(user) });
  }

  public async updateUser(
    username: string,
    changes: { password?: string; roles?: string[]; org_id?: string },
  ): Promise<void> {
    await this.request<null>(`/admin/users/${encodeURIComponent(username)}`, {
      method: 'PATCH',
      body: JSON.stringify(changes),
    });
  }

  public async deleteUser(username: string): Promise<void> {
    await this.request<null>(`/admin/users/${encodeURIComponent(username)}`, { method: 'DELETE' });
  }

  public async listConnections(user?: string): Promise<OAuthConnectionsResponse> {
    const query = user ? `?user=${encodeURIComponent(user)}` : '';
    return this.request<OAuthConnectionsResponse>(`/admin/oauth/connections${query}`);
  }

  public async listKeys(): Promise<SavedKeysResponse> {
    return this.request<SavedKeysResponse>('/admin/keys');
  }

  public async renewKey(app: string, key: string, value: string): Promise<void> {
    await this.request<null>(`/admin/keys/${encodeURIComponent(app)}/${encodeURIComponent(key)}`, {
      method: 'PUT',
      body: JSON.stringify({ value }),
    });
  }

  public async markKeyRevoked(app: string, key: string): Promise<void> {
    await this.request<null>(
      `/admin/keys/${encodeURIComponent(app)}/${encodeURIComponent(key)}/revoked`,
      { method: 'POST' },
    );
  }

  /** Stops all traffic and ends every token, this sign-in included. */
  public async startLockdown(reason: string): Promise<void> {
    await this.request<null>('/admin/lockdown', {
      method: 'POST',
      body: JSON.stringify({ reason }),
    });
  }

  public async revokeConnection(id: string): Promise<void> {
    await this.request<null>(`/admin/oauth/connections/${encodeURIComponent(id)}`, {
      method: 'DELETE',
    });
  }

  public async testEndpoint(path: string, method: string = 'GET', body?: string): Promise<{ status: number; data: any; durationMs: number }> {
    const start = performance.now();
    const token = this.getToken();
    const headers: Record<string, string> = {};
    if (token) {
      headers['Authorization'] = `Bearer ${token}`;
    }
    if (body) {
      headers['Content-Type'] = 'application/json';
    }

    const res = await fetch(path, {
      method,
      headers,
      body,
    });
    const durationMs = Math.round(performance.now() - start);

    let data: any;
    const text = await res.text();
    try {
      data = JSON.parse(text);
    } catch {
      data = text;
    }

    return {
      status: res.status,
      data,
      durationMs,
    };
  }
}

export const api = new AmoebaApiClient();
