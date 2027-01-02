/** How the console shows a service, derived from the gateway's status. */
export interface AppLifecycleSnapshot {
  /** Warm: running. Warming: being prepared. Starting: a cold start is
   *  waiting for the port. Cold: scaled to zero or not started yet.
   *  Error: preparation failed; `error` says why. */
  phase: 'Cold' | 'Warming' | 'Starting' | 'Warm' | 'Error' | 'External';
  active_requests: number;
  error?: string;
  /** When the gateway will scale the service to zero if no request comes,
   *  in Unix seconds on the browser's clock. Absent when nothing counts down. */
  sleeps_at?: number;
  /** An MCP task is running, or its result is uncollected, so it stays up. */
  held_by_task?: boolean;
  /** When the running cold start began, Unix seconds on the browser's clock. */
  starting_since?: number;
  /** How long a start may take before it counts as not ready. */
  startup_timeout_seconds?: number;
}

/** Where an installed app came from. */
export interface AppSource {
  /** `registry`, `npm` and `pypi` are installs by name. */
  kind: 'library' | 'package' | 'registry' | 'npm' | 'pypi';
  id?: string;
  version?: string;
}

/** How a site runs an app: who may call it, its memory and CPU, and when it
 *  idles. `cooldown_seconds: 0` keeps it running. */
export interface AppSettings {
  permissions?: Record<string, string[]>;
  public?: boolean;
  memory?: string;
  cpu_cores?: number;
  cooldown_seconds?: number;
  /** Requests each caller may make per minute; 0 is unlimited. */
  rate_limit_per_minute?: number;
}

export interface CatalogAction {
  id: string;
  operation: string;
  kind: 'read' | 'add' | 'update' | 'delete' | 'other';
  description?: string;
  input?: Record<string, unknown>;
  match?: { path: string; methods: string[] };
}

export interface CatalogResource {
  id: string;
  label: string;
  actions: CatalogAction[];
}

/** A suggestion the gateway will not accept as a grant, and why. */
export interface CatalogDiagnostic {
  resource: string;
  action: string;
  operation: string;
  methods: string[];
  path?: string;
  reason: string;
  /** Informational: a dedicated name for a custom action. */
  suggestion?: string;
}

export interface CatalogGrant {
  resource?: string;
  action: CatalogAction;
  expected_roles: string[];
  roles: string[];
}

/** An MCP app's pinned tools: approved, and blocked because new or changed. */
export interface ToolsStatus {
  approved: string[];
  changed: string[];
}

export interface ServiceItem {
  name: string;
  state: AppLifecycleSnapshot;
  port?: number;
  cooldown_seconds?: number;
  public?: boolean;
  memory?: string;
  cpu_cores?: number;
  interface?: AppInterface;
  source?: AppSource;
  /** Current settings, every field set. */
  settings?: AppSettings;
  tools?: ToolsStatus;
}

export interface AppsListResponse {
  apps: string[];
}

/** `GET /admin/apps/<name>` as the gateway sends it. */
export interface AppStatusResponse {
  name: string;
  external?: boolean;
  state: {
    state: 'installed' | 'pulling' | 'ready' | 'error';
    message: string | null;
    updated_at: number;
  };
  runtime?: {
    running: boolean | null;
    active_requests: number;
    last_request_at: number | null;
    port: number;
    public: boolean;
    sleeps_at?: number | null;
    held_by_task?: boolean;
    starting_since?: number | null;
    startup_timeout_seconds?: number;
    /** The gateway's clock, Unix seconds. */
    now?: number;
  };
  interface?: AppInterface;
  source?: AppSource;
  settings?: AppSettings;
  tools?: ToolsStatus;
}

export interface LoginResponse {
  token: string;
  expires_at: number;
}

export interface ServiceTokenResponse {
  token: string;
  role: string;
  service: string;
  org_id: string | null;
  jti: string;
  label: string;
  /** Unix seconds. */
  expires_at: number;
}

/** An issued service token as listed by the gateway: metadata only. */
export interface IssuedToken {
  jti: string;
  service: string;
  label: string;
  org_id: string | null;
  role: string;
  issued_at: number;
  expires_at: number;
  /** Personal tokens only: whose it is and what it is for. */
  sub?: string;
  kind?: 'use' | 'deploy' | 'admin';
}

/** A personal token just made by `POST /auth/mcp-token`; shown once. */
export interface IssuedPersonalToken {
  token: string;
  jti: string;
  kind: 'use' | 'deploy' | 'admin';
  roles: string[];
  label: string;
  expires_at: number;
}

/** An AI app a user connected through Amoeba's OAuth sign-in. */
export interface OAuthConnection {
  id: string;
  user: string;
  client_id: string;
  client_name: string | null;
  resource: string;
  scope: string;
  created_at: number;
  last_used_at: number;
  expires_at: number;
}

export interface OAuthConnectionsResponse {
  enabled: boolean;
  connections: OAuthConnection[];
}

/** One saved key. The gateway never sends its value. */
export interface SavedKey {
  app: string;
  key: string;
  used_as: ('app_environment' | 'request_header')[];
  sent_to?: string;
  changed_at?: number;
  /** What was done since the lockdown. */
  done?: { at: number; by: string; how: 'renewed' | 'revoked' };
}

export interface SavedKeysResponse {
  locked: { at: number; by: string; reason: string } | null;
  keys: SavedKey[];
}

/** What a user's roles unlock on one service. */
export interface UserReach {
  service: string;
  operations: string[];
  /** MCP apps: approved tools the user may call. */
  tools?: string[];
}

export interface ManagedUser {
  username: string;
  roles: string[];
  org_id: string;
  is_admin: boolean;
  can_reach: UserReach[];
  connected_apps: number;
  /** Identity provider the user signs in with; absent for password users. */
  provider?: string;
}

export interface UsersResponse {
  /** "local" (users.json) or "external" (an identity provider). */
  managed: 'local' | 'external';
  users: ManagedUser[];
  known_roles: string[];
  min_password_length: number;
}

export interface UserInput {
  username: string;
  password: string;
  roles: string[];
  org_id: string;
}

export interface InspectRepoResponse {
  detected_framework: string;
  detected_port: number;
  has_dockerfile: boolean;
  env_vars: {
    name: string;
    default_value: string | null;
    is_required: boolean;
    is_secret: boolean;
    description?: string;
  }[];
}

/** How to call a service, from its app package (`interface` in amoeba.yaml). */
export interface AppInterface {
  type: 'mcp' | 'openapi' | 'http' | 'cdp';
  path?: string;
  summary?: string;
  docs?: string;
  try?: { method: string; path: string; body?: unknown };
}

export interface LibraryField {
  description: string;
  /** The installer must fill it in (no default to fall back to). */
  required: boolean;
  default?: string;
  /** Env vars only. */
  type?: 'string' | 'number' | 'integer' | 'boolean';
  options?: string[];
}

/** `POST /admin/by-name/preview`: the app an MCP Registry, npm or PyPI
 *  name installs as, pinned to an exact version. */
export interface ByNamePreview {
  source: 'registry' | 'npm' | 'pypi';
  /** The name with its version; install this so it matches the preview. */
  pinned_query: string;
  registry_name?: string;
  package_type: 'npm' | 'pypi' | 'oci';
  package: string;
  version: string;
  /** Default service name. */
  name: string;
  description: string;
  /** The generated amoeba.yaml. */
  manifest: string;
  env: Record<string, LibraryField>;
  secrets: Record<string, LibraryField>;
  warnings: string[];
}

/** An app in the gateway's app library (`GET /admin/library`). */
export interface LibraryEntry {
  id: string;
  title: string;
  summary: string;
  tags: string[];
  images: string[];
  repos: string[];
  default_name: string;
  description: string;
  image?: string;
  command?: string[];
  port: number;
  public: boolean;
  local_upstream: boolean;
  permissions: Record<string, string[]>;
  memory?: string;
  cpu_cores?: number;
  /** Absent: keeps running. */
  cooldown_seconds?: number;
  /** Set when the app boots slower than the gateway's default wait. */
  startup_timeout_seconds?: number;
  interface?: AppInterface;
  env: Record<string, LibraryField>;
  secrets: Record<string, LibraryField>;
}

/** `GET /admin/server`: what the "Connect ChatGPT or Claude" card shows. */
export interface ServerInfo {
  version: string;
  /** The tool hub as a connector must address it. */
  hub_url: string;
  /** Connectors in ChatGPT and Claude need HTTPS. */
  https: boolean;
  /** Amoeba's own sign-in for connectors is on. */
  oauth: boolean;
}

// --- Activity (`/admin/activity/*`) ---

/** One stored HTTP request record. Timings are absent when not recorded. */
export interface RequestRecord {
  seq: number;
  request_id: string;
  /** `amoeba` when the gateway made the ID; otherwise the caller sent it. */
  request_id_source: string;
  occurred_at_ms: number;
  time_trust: string;
  method: string;
  route: string;
  caller: string | null;
  sub: string | null;
  via: string | null;
  services: string[];
  operation: string | null;
  tools: string[];
  status: number;
  outcome: string;
  reason: string | null;
  wake_ms: number | null;
  upstream_ms: number | null;
  total_ms: number;
  calls: number;
  mcp_check: string | null;
  mcp_batch: boolean | null;
  mcp_replies: number | null;
  mcp_jsonrpc_errors: number | null;
  mcp_tool_errors: number | null;
  instance_id: string;
  record_seq: number;
  wake_id: string | null;
  wake_joined: boolean | null;
}

export interface LifecycleEvent {
  seq: number;
  instance_id: string;
  occurred_at_ms: number;
  time_trust: string;
  app: string;
  /** An app shared by every organisation. */
  shared: boolean;
  kind: string;
  phase: string;
  operation_id: string | null;
  cause: string | null;
  reason: string | null;
  duration_ms: number | null;
  /** Shown only when the request came from the reader's organisation. */
  request_id: string | null;
  version_from: string | null;
  version_to: string | null;
}

export interface ActivityPage<T> {
  items: T[];
  /** Pass as `before` for older rows; null when there are none. */
  next_before: number | null;
  rows_searched: number;
  searched_back_to_ms: number | null;
}

export interface ToolCallEvent {
  seq: number;
  occurred_at_ms: number;
  service: string | null;
  tool: string | null;
  outcome: string | null;
  reason: string | null;
  work_id: string | null;
}

export interface RequestLookup {
  request_id: string;
  /** `ambiguous`: several stored records share this ID. */
  correlation: 'none' | 'single_record' | 'ambiguous';
  requests: RequestRecord[];
  tool_calls: ToolCallEvent[];
  lifecycle: LifecycleEvent[];
  truncated: boolean;
}

export interface SlowTool {
  service: string;
  tool: string;
  requests: number;
  p50_ms: number | null;
  p95_ms: number | null;
  max_ms: number | null;
  mcp_checked: number;
  mcp_with_tool_errors: number;
  mcp_uninspected: number;
}

export interface FailingTool {
  service: string;
  tool: string;
  calls: number;
  ok: number;
  tool_error: number;
  upstream_rpc_error: number;
  gateway_refused: number;
  rpc_error: number;
  other: number;
  app_failures: number;
}

export interface WakeStats {
  app: string;
  wakes: number;
  completed: number;
  failed: number;
  unknown: number;
  p50_ms: number | null;
  max_ms: number | null;
}

export interface ActivitySummary {
  window: { since_ms: number; until_ms: number };
  requests: {
    unit: 'http_request';
    rows_read: number;
    rows_examined: number;
    scan_limit: number;
    truncated: boolean;
    complete_since_ms: number;
    total: number;
    console_reads: number;
    by_outcome: Record<string, number>;
    by_mcp_check: Record<string, number>;
    incomplete: number;
    mcp_uninspected: number;
    slowest_tools: {
      unit: 'single_tool_request';
      measure: 'upstream_ms';
      excluded_multi_tool: number;
      excluded_no_upstream_time: number;
      items: SlowTool[];
    };
  };
  tool_calls: {
    unit: 'hub_tool_call';
    rows_read: number;
    rows_examined: number;
    scan_limit: number;
    truncated: boolean;
    complete_since_ms: number;
    total: number;
    by_outcome: Record<string, number>;
    most_failing: FailingTool[];
  };
  wakes: {
    unit: 'wake_operation';
    rows_read: number;
    rows_examined: number;
    scan_limit: number;
    truncated: boolean;
    complete_since_ms: number;
    items: WakeStats[];
  };
  coverage: {
    org_tool_call_gaps: {
      reason: string | null;
      dropped: number;
      markers: number;
      from_ms: number | null;
      to_ms: number | null;
    }[];
    org_tool_call_gaps_truncated: boolean;
    marker_scan_limit: number;
    instance_markers: {
      count: number;
      truncated: boolean;
      items: { kind: string; reason: string | null; from_ms: number | null; to_ms: number | null; written_at_ms: number }[];
    };
    recording_since_ms: number | null;
    tool_calls_recorded_for: string;
  };
}

export interface ActivityFilters {
  outcome: string;
  app: string;
  tool: string;
  uninspected: boolean;
}
