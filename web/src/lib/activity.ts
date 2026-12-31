// Labels and helpers for the Activity page. They only describe what the
// ledger recorded: a missing value stays "not recorded", an MCP reply the
// gateway could not read is never called a success, and request counts and
// tool-call counts are kept apart.

import type { ActivityFilters, LifecycleEvent, RequestRecord, SkillRead } from '../types/amoeba';

export type Tone = 'ok' | 'warn' | 'bad' | 'muted';

export interface Described {
  label: string;
  tone: Tone;
  /** Why the label says what it says, for a tooltip. */
  detail: string;
}

/** Whether the gateway read the MCP reply in full. */
export function mcpInspected(r: Pick<RequestRecord, 'mcp_check'>): boolean {
  return r.mcp_check === 'checked';
}

const MCP_LABELS: Record<string, string> = {
  checked: 'Inspected',
  stream: 'Not inspected (stream / SSE)',
  'too-large': 'Not inspected (reply too large)',
  'no-reply': 'No MCP reply',
  'not-jsonrpc': 'Not JSON-RPC',
  incomplete: 'Incomplete',
};

/** The MCP inspection status of a request; `—` when it was not MCP. */
export function mcpLabel(check: string | null | undefined): string {
  if (!check) return '—';
  return MCP_LABELS[check] ?? check;
}

/**
 * What a request record says happened. HTTP 200 alone is not MCP success:
 * an `ok` request whose MCP reply was not read is "answered, not inspected".
 */
export function describeRequest(r: RequestRecord): Described {
  switch (r.outcome) {
    case 'ok':
      if (r.mcp_check == null) {
        return { label: 'OK', tone: 'ok', detail: `HTTP ${r.status}; not an MCP request` };
      }
      if (mcpInspected(r)) {
        return {
          label: 'OK, MCP read',
          tone: 'ok',
          detail: 'The gateway read the MCP reply and found no JSON-RPC or tool error',
        };
      }
      return {
        label: 'Answered, not inspected',
        tone: 'warn',
        detail: `HTTP ${r.status}, but the MCP reply was not read (${mcpLabel(r.mcp_check)}): its result is unknown`,
      };
    case 'mcp_error':
      return { label: 'MCP error', tone: 'bad', detail: 'The app answered with a JSON-RPC or tool error' };
    case 'app_error':
      return { label: 'App error', tone: 'bad', detail: `The app answered HTTP ${r.status}` };
    case 'rejected':
      return { label: 'Refused', tone: 'warn', detail: `The gateway refused the request (HTTP ${r.status})` };
    case 'error':
      return { label: 'Gateway error', tone: 'bad', detail: `The gateway could not complete it (HTTP ${r.status})` };
    case 'incomplete':
      return {
        label: 'Incomplete',
        tone: 'muted',
        detail: 'The record ended before the reply did: the outcome is unknown',
      };
    default:
      return { label: r.outcome, tone: 'muted', detail: 'Unrecognised outcome' };
  }
}

/**
 * The skill a request read, for its row; null for any other request. A read
 * is not a run: the detail says so, and an unknown version is said, not hidden.
 */
export function describeSkill(
  skill: SkillRead | null | undefined,
): { label: string; version: string; detail: string } | null {
  if (!skill) return null;
  const notRun = 'The skill was read. That does not mean it was run or followed.';
  const label = `Skill: ${skill.name}`;
  if (!skill.version) {
    return {
      label,
      version: 'version not recorded',
      detail: `${notRun} The version was not recorded; the read may have been of one of its supporting files.`,
    };
  }
  // Skill versions are Git commit IDs: 12 characters are enough to compare.
  const short = /^[0-9a-f]{40}$/.test(skill.version) ? skill.version.slice(0, 12) : skill.version;
  return { label, version: `version ${short}`, detail: `${notRun} Version ${skill.version}.` };
}

const TOOL_LABELS: Record<string, string> = {
  ok: 'Answered',
  tool_error: 'Tool error',
  upstream_rpc_error: 'App JSON-RPC error',
  gateway_refused: 'Refused by gateway',
  rpc_error: 'Request error',
  other: 'Other',
};

/** A hub tool-call outcome. "Answered" is a witnessed call, not verified work. */
export function toolOutcomeLabel(outcome: string | null | undefined): string {
  if (!outcome) return 'Unknown';
  return TOOL_LABELS[outcome] ?? outcome;
}

/** A lifecycle event in one line, e.g. "wake completed". */
export function lifecycleLabel(e: Pick<LifecycleEvent, 'kind' | 'phase'>): string {
  return `${e.kind.replace(/^app\./, '')} ${e.phase}`;
}

export function lifecycleTone(e: Pick<LifecycleEvent, 'phase'>): Tone {
  if (e.phase === 'completed') return 'ok';
  if (e.phase === 'failed') return 'bad';
  return 'muted';
}

/** A duration; `—` when it was not recorded, never zero. */
export function formatMs(ms: number | null | undefined): string {
  if (ms == null) return '—';
  if (ms < 1000) return `${ms} ms`;
  return `${(ms / 1000).toFixed(ms < 10_000 ? 2 : 1)} s`;
}

/** A stored time in the reader's locale. */
export function formatTime(ms: number | null | undefined): string {
  if (ms == null) return '—';
  return new Date(ms).toLocaleString();
}

/** The query string of a request-records page. */
export function requestsPath(f: ActivityFilters, before?: number | null): string {
  const q = new URLSearchParams();
  if (f.outcome) q.set('outcome', f.outcome);
  if (f.app.trim()) q.set('app', f.app.trim());
  if (f.tool.trim()) q.set('tool', f.tool.trim());
  if (f.uninspected) q.set('uninspected', 'true');
  if (before) q.set('before', String(before));
  q.set('limit', '50');
  return `/admin/activity/requests?${q.toString()}`;
}

export function lifecyclePath(app: string, before?: number | null): string {
  const q = new URLSearchParams();
  if (app.trim()) q.set('app', app.trim());
  if (before) q.set('before', String(before));
  q.set('limit', '50');
  return `/admin/activity/lifecycle?${q.toString()}`;
}

/** Request IDs the gateway stores: 1–128 of `A-Z a-z 0-9 . _ : -`. */
export function validRequestId(id: string): boolean {
  return /^[A-Za-z0-9._:-]{1,128}$/.test(id);
}

export type LoadProblem = 'forbidden' | 'no_organisation' | 'unavailable' | 'bad_request' | 'error';

/** Why a read failed, from the API error's status and body. */
export function loadProblem(err: unknown): LoadProblem {
  const status = (err as { status?: number } | null)?.status;
  const message = err instanceof Error ? err.message : '';
  if (status === 403) return message.includes('no_organisation') ? 'no_organisation' : 'forbidden';
  if (status === 404) return 'unavailable';
  if (status === 400) return 'bad_request';
  return 'error';
}

export const PROBLEM_TEXT: Record<LoadProblem, string> = {
  forbidden:
    'Admins only. Who else may read activity (users, deployers) is not decided yet.',
  no_organisation: 'This sign-in has no organisation, and activity is read per organisation.',
  unavailable: 'This gateway does not keep a ledger, so there is no activity to show.',
  bad_request: 'The gateway refused these filters.',
  error: 'The activity could not be loaded. Try again.',
};
