import React, { useEffect, useState } from 'react';
import { Activity, AlertTriangle, Loader2, RefreshCw, Search, X } from 'lucide-react';
import { api } from '../api/client';
import type {
  ActivityFilters,
  ActivityPage,
  ActivitySummary,
  LifecycleEvent,
  RequestLookup,
  RequestRecord,
} from '../types/amoeba';
import {
  PROBLEM_TEXT,
  type LoadProblem,
  type Tone,
  describeRequest,
  describeSkill,
  formatMs,
  formatTime,
  lifecycleLabel,
  lifecyclePath,
  lifecycleTone,
  loadProblem,
  mcpLabel,
  requestsPath,
  toolOutcomeLabel,
  validRequestId,
} from '../lib/activity';

interface ActivityModalProps {
  isOpen: boolean;
  onClose: () => void;
}

type Tab = 'requests' | 'tools' | 'lifecycle' | 'coverage';

const TABS: { id: Tab; label: string }[] = [
  { id: 'requests', label: 'Requests' },
  { id: 'tools', label: 'Tools & wakes' },
  { id: 'lifecycle', label: 'Lifecycle' },
  { id: 'coverage', label: 'Coverage & limits' },
];

const OUTCOMES = ['', 'ok', 'mcp_error', 'app_error', 'rejected', 'error', 'incomplete'];

const inputClass =
  'rounded-md border border-border bg-background px-2.5 py-1.5 text-xs text-foreground focus:outline-hidden focus:ring-1 focus:ring-primary';

const TONE: Record<Tone, string> = {
  ok: 'text-emerald-400 bg-emerald-500/10 border-emerald-500/20',
  warn: 'text-amber-400 bg-amber-500/10 border-amber-500/20',
  bad: 'text-red-400 bg-red-500/10 border-red-500/20',
  muted: 'text-muted-foreground bg-secondary/40 border-border',
};

const Badge: React.FC<{ tone: Tone; title?: string; children: React.ReactNode }> = ({ tone, title, children }) => (
  <span title={title} className={`inline-flex items-center rounded border px-1.5 py-0.5 text-[11px] ${TONE[tone]}`}>
    {children}
  </span>
);

/** Loading, problem and empty states shared by every tab. */
const State: React.FC<{ loading: boolean; problem: LoadProblem | null; empty: boolean; emptyText: string }> = ({
  loading,
  problem,
  empty,
  emptyText,
}) => {
  if (problem)
    return (
      <p className="flex items-center gap-2 rounded-md border border-red-500/20 bg-red-500/5 p-3 text-xs text-red-400">
        <AlertTriangle className="h-4 w-4 shrink-0" />
        {PROBLEM_TEXT[problem]}
      </p>
    );
  if (loading)
    return (
      <p className="flex items-center gap-2 p-3 text-xs text-muted-foreground">
        <Loader2 className="h-4 w-4 animate-spin" /> Loading…
      </p>
    );
  if (empty) return <p className="p-3 text-xs text-muted-foreground">{emptyText}</p>;
  return null;
};

/** Follows a newest-first keyset list: first page, then "Load older". */
function usePaged<T>(path: (before: number | null) => string, deps: unknown[], enabled: boolean) {
  const [page, setPage] = useState<ActivityPage<T> | null>(null);
  const [items, setItems] = useState<T[]>([]);
  const [loading, setLoading] = useState(false);
  const [problem, setProblem] = useState<LoadProblem | null>(null);

  const load = async (before: number | null) => {
    setLoading(true);
    setProblem(null);
    try {
      const next = await api.activity<ActivityPage<T>>(path(before));
      setPage(next);
      setItems((old) => (before ? [...old, ...next.items] : next.items));
    } catch (err) {
      setProblem(loadProblem(err));
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => {
    if (enabled) {
      setItems([]);
      load(null);
    }
  }, [enabled, ...deps]);

  return { page, items, loading, problem, reload: () => load(null), more: () => page?.next_before && load(page.next_before) };
}

const MoreButton: React.FC<{ page: ActivityPage<unknown> | null; loading: boolean; shown: number; onMore: () => void }> = ({
  page,
  loading,
  shown,
  onMore,
}) => {
  if (!page?.next_before) return null;
  return (
    <div className="flex items-center justify-between gap-2 text-xs text-muted-foreground">
      <span>
        {shown === 0 && page.items.length === 0
          ? `No match among the last ${page.rows_searched} rows searched (back to ${formatTime(page.searched_back_to_ms)}).`
          : `${shown} shown.`}
      </span>
      <button
        onClick={onMore}
        disabled={loading}
        className="rounded-md border border-border bg-secondary/80 px-3 py-1.5 font-medium hover:bg-secondary disabled:opacity-50"
      >
        Load older
      </button>
    </div>
  );
};

const RequestRow: React.FC<{ r: RequestRecord; onLookup: (id: string) => void }> = ({ r, onLookup }) => {
  const d = describeRequest(r);
  const skill = describeSkill(r.skill);
  return (
    <tr className="border-t border-border align-top">
      <td className="px-2 py-1.5 whitespace-nowrap">{formatTime(r.occurred_at_ms)}</td>
      <td className="px-2 py-1.5 font-mono">
        <button className="text-left text-blue-400 hover:underline break-all" onClick={() => onLookup(r.request_id)}>
          {r.request_id}
        </button>
        {r.request_id_source !== 'amoeba' && (
          <span className="block text-[10px] text-muted-foreground">sent by a trusted service</span>
        )}
      </td>
      <td className="px-2 py-1.5">
        <span className="font-medium">{r.services.join(', ') || '—'}</span>
        {skill ? (
          <span className="block" title={skill.detail}>
            <Badge tone="muted">{skill.label}</Badge>
            <span className="block text-[10px] text-muted-foreground">{skill.version}</span>
          </span>
        ) : (
          <span className="block text-muted-foreground">{r.tools.join(', ') || `${r.method} ${r.route}`}</span>
        )}
        {r.calls > 1 && <span className="block text-[10px] text-muted-foreground">{r.calls} calls in one request</span>}
      </td>
      <td className="px-2 py-1.5">
        <Badge tone={d.tone} title={d.detail}>
          {d.label}
        </Badge>
        <span className="block text-[10px] text-muted-foreground">HTTP {r.status}{r.reason ? ` · ${r.reason}` : ''}</span>
      </td>
      <td className="px-2 py-1.5">{mcpLabel(r.mcp_check)}</td>
      <td className="px-2 py-1.5 whitespace-nowrap text-right">
        {formatMs(r.wake_ms)}
        {r.wake_joined && <span className="block text-[10px] text-muted-foreground">joined a wake</span>}
      </td>
      <td className="px-2 py-1.5 whitespace-nowrap text-right">{formatMs(r.upstream_ms)}</td>
      <td className="px-2 py-1.5 whitespace-nowrap text-right">{formatMs(r.total_ms)}</td>
    </tr>
  );
};

const RequestTable: React.FC<{ rows: RequestRecord[]; onLookup: (id: string) => void }> = ({ rows, onLookup }) => (
  <div className="overflow-x-auto rounded-md border border-border">
    <table className="w-full text-xs">
      <thead className="bg-secondary/40 text-muted-foreground">
        <tr className="text-left">
          <th className="px-2 py-1.5 font-medium">Time</th>
          <th className="px-2 py-1.5 font-medium">Request ID</th>
          <th className="px-2 py-1.5 font-medium">App / tool</th>
          <th className="px-2 py-1.5 font-medium">Outcome</th>
          <th className="px-2 py-1.5 font-medium">MCP inspection</th>
          <th className="px-2 py-1.5 font-medium text-right">Wake</th>
          <th className="px-2 py-1.5 font-medium text-right">Upstream</th>
          <th className="px-2 py-1.5 font-medium text-right">Total</th>
        </tr>
      </thead>
      <tbody>
        {rows.map((r) => (
          <RequestRow key={`${r.seq}`} r={r} onLookup={onLookup} />
        ))}
      </tbody>
    </table>
  </div>
);

const Timeline: React.FC<{ events: LifecycleEvent[] }> = ({ events }) => (
  <ol className="space-y-1 text-xs">
    {events.map((e) => (
      <li key={e.seq} className="flex flex-wrap items-center gap-2 border-l-2 border-border pl-3">
        <span className="w-40 shrink-0 text-muted-foreground">{formatTime(e.occurred_at_ms)}</span>
        <span className="font-medium">{e.app}</span>
        <Badge tone={lifecycleTone(e)}>{lifecycleLabel(e)}</Badge>
        {e.duration_ms != null && <span className="text-muted-foreground">took {formatMs(e.duration_ms)}</span>}
        {e.reason && <span className="text-red-400">{e.reason}</span>}
        {e.cause && <span className="text-muted-foreground">cause: {e.cause}</span>}
        {e.request_id && <span className="font-mono text-muted-foreground">req {e.request_id}</span>}
        {e.version_to && (
          <span className="text-muted-foreground">
            {e.version_from ?? '—'} → {e.version_to}
          </span>
        )}
        {e.shared && <span className="text-[10px] text-muted-foreground">shared app</span>}
      </li>
    ))}
  </ol>
);

const Lookup: React.FC<{ id: string; onClose: () => void }> = ({ id, onClose }) => {
  const [data, setData] = useState<RequestLookup | null>(null);
  const [problem, setProblem] = useState<LoadProblem | null>(null);
  useEffect(() => {
    setData(null);
    setProblem(null);
    api
      .activityLookup(id)
      .then(setData)
      .catch((err) => setProblem(loadProblem(err)));
  }, [id]);
  return (
    <section className="space-y-2 rounded-md border border-border bg-secondary/20 p-3">
      <div className="flex items-center justify-between">
        <h3 className="text-xs font-semibold">
          Request ID <span className="font-mono">{id}</span>
        </h3>
        <button onClick={onClose} className="text-muted-foreground hover:text-foreground" title="Close lookup">
          <X className="h-4 w-4" />
        </button>
      </div>
      <State loading={!data} problem={problem} empty={false} emptyText="" />
      {data && (
        <>
          {data.correlation === 'none' && (
            <p className="text-xs text-muted-foreground">No stored record in this organisation has this ID.</p>
          )}
          {data.correlation === 'ambiguous' && (
            <p className="flex items-center gap-2 text-xs text-amber-400">
              <AlertTriangle className="h-4 w-4" />
              {data.requests.length} records share this ID (it was reused). They are listed apart; the tool calls and
              wakes below cannot be tied to one of them.
            </p>
          )}
          {data.requests.length > 0 && <RequestTable rows={data.requests} onLookup={() => undefined} />}
          {data.tool_calls.length > 0 && (
            <div className="text-xs">
              <p className="mb-1 font-medium">Hub tool calls recorded with this ID</p>
              <ul className="space-y-0.5">
                {data.tool_calls.map((c) => (
                  <li key={c.seq}>
                    {formatTime(c.occurred_at_ms)} · {c.service}/{c.tool} · {toolOutcomeLabel(c.outcome)}
                    {c.reason ? ` (${c.reason})` : ''}
                  </li>
                ))}
              </ul>
            </div>
          )}
          {data.lifecycle.length > 0 && (
            <div>
              <p className="mb-1 text-xs font-medium">Wakes this request began</p>
              <Timeline events={data.lifecycle} />
            </div>
          )}
          {data.truncated && <p className="text-xs text-muted-foreground">Only the first 20 of each are shown.</p>}
        </>
      )}
    </section>
  );
};

const RequestsTab: React.FC<{ enabled: boolean }> = ({ enabled }) => {
  const empty: ActivityFilters = { outcome: '', app: '', tool: '', uninspected: false };
  const [draft, setDraft] = useState<ActivityFilters>(empty);
  const [filters, setFilters] = useState<ActivityFilters>(empty);
  const [idInput, setIdInput] = useState('');
  const [lookup, setLookup] = useState<string | null>(null);
  const list = usePaged<RequestRecord>((b) => requestsPath(filters, b), [filters], enabled);
  const idOk = validRequestId(idInput.trim());
  return (
    <div className="space-y-3">
      <form
        className="flex flex-wrap items-end gap-2"
        onSubmit={(e) => {
          e.preventDefault();
          if (idOk) setLookup(idInput.trim());
        }}
      >
        <input
          className={`${inputClass} w-64 font-mono`}
          placeholder="Find a Request ID"
          value={idInput}
          onChange={(e) => setIdInput(e.target.value)}
          aria-label="Request ID"
        />
        <button
          type="submit"
          disabled={!idOk}
          className="inline-flex items-center gap-1 rounded-md border border-border bg-secondary/80 px-3 py-1.5 text-xs font-medium hover:bg-secondary disabled:opacity-50"
        >
          <Search className="h-3.5 w-3.5" /> Find
        </button>
      </form>
      {lookup && <Lookup id={lookup} onClose={() => setLookup(null)} />}

      <form
        className="flex flex-wrap items-end gap-2 border-t border-border pt-3"
        onSubmit={(e) => {
          e.preventDefault();
          setFilters({ ...draft });
        }}
      >
        <select
          className={inputClass}
          value={draft.outcome}
          onChange={(e) => setDraft({ ...draft, outcome: e.target.value })}
          aria-label="Outcome"
        >
          {OUTCOMES.map((o) => (
            <option key={o} value={o}>
              {o ? o : 'Any outcome'}
            </option>
          ))}
        </select>
        <input
          className={`${inputClass} w-32`}
          placeholder="App"
          value={draft.app}
          onChange={(e) => setDraft({ ...draft, app: e.target.value })}
          aria-label="App"
        />
        <input
          className={`${inputClass} w-32`}
          placeholder="Tool"
          value={draft.tool}
          onChange={(e) => setDraft({ ...draft, tool: e.target.value })}
          aria-label="Tool"
        />
        <label className="flex items-center gap-1.5 text-xs text-muted-foreground">
          <input
            type="checkbox"
            checked={draft.uninspected}
            onChange={(e) => setDraft({ ...draft, uninspected: e.target.checked })}
          />
          MCP not inspected only
        </label>
        <button
          type="submit"
          className="rounded-md bg-primary px-3 py-1.5 text-xs font-semibold text-primary-foreground hover:bg-primary/90"
        >
          Apply
        </button>
        <button
          type="button"
          onClick={() => list.reload()}
          className="ml-auto inline-flex items-center gap-1 rounded-md p-1.5 text-muted-foreground hover:text-foreground"
          title="Refresh"
        >
          <RefreshCw className="h-3.5 w-3.5" />
        </button>
      </form>

      <State
        loading={list.loading && list.items.length === 0}
        problem={list.problem}
        empty={!list.loading && list.items.length === 0 && !list.page?.next_before}
        emptyText="No stored request records match. Only this organisation's records are shown."
      />
      {list.items.length > 0 && <RequestTable rows={list.items} onLookup={setLookup} />}
      <MoreButton page={list.page} loading={list.loading} shown={list.items.length} onMore={() => list.more()} />
      <p className="text-[11px] text-muted-foreground">
        One row per HTTP request. HTTP 200 is not MCP success: a reply the gateway did not read is shown as not
        inspected. The console's own admin reads are hidden.
      </p>
    </div>
  );
};

const Count: React.FC<{ label: string; value: number | string; title?: string }> = ({ label, value, title }) => (
  <div title={title} className="rounded-md border border-border bg-secondary/20 px-3 py-2">
    <p className="text-[11px] text-muted-foreground">{label}</p>
    <p className="text-sm font-semibold">{value}</p>
  </div>
);

function useSummary(enabled: boolean, hours: number) {
  const [data, setData] = useState<ActivitySummary | null>(null);
  const [problem, setProblem] = useState<LoadProblem | null>(null);
  useEffect(() => {
    if (!enabled) return;
    setData(null);
    setProblem(null);
    api
      .activitySummary(hours)
      .then(setData)
      .catch((err) => setProblem(loadProblem(err)));
  }, [enabled, hours]);
  return { data, problem };
}

const ToolsTab: React.FC<{ s: ActivitySummary }> = ({ s }) => {
  const r = s.requests;
  const t = s.tool_calls;
  return (
    <div className="space-y-4 text-xs">
      <div>
        <p className="mb-1 font-medium">HTTP requests (one per request)</p>
        <div className="grid grid-cols-2 gap-2 sm:grid-cols-4">
          <Count label="Requests" value={r.total} />
          <Count label="MCP not inspected" value={r.mcp_uninspected} title="Results unknown: not counted as successes" />
          <Count label="Incomplete" value={r.incomplete} title="Outcome unknown" />
          <Count label="Refused / errors" value={(r.by_outcome.rejected ?? 0) + (r.by_outcome.error ?? 0) + (r.by_outcome.app_error ?? 0) + (r.by_outcome.mcp_error ?? 0)} />
        </div>
      </div>
      <div>
        <p className="mb-1 font-medium">Hub tool calls (one per call; a separate count)</p>
        <div className="grid grid-cols-2 gap-2 sm:grid-cols-4">
          <Count label="Calls witnessed" value={t.total} />
          <Count label="Answered" value={t.by_outcome.ok ?? 0} title="The app answered without an error. Not verified business work." />
          <Count label="Tool / app errors" value={(t.by_outcome.tool_error ?? 0) + (t.by_outcome.upstream_rpc_error ?? 0)} />
          <Count label="Refused by gateway" value={t.by_outcome.gateway_refused ?? 0} />
        </div>
      </div>
      <div>
        <p className="mb-1 font-medium">Most failing tools (hub tool calls)</p>
        {t.most_failing.length === 0 ? (
          <p className="text-muted-foreground">No failing hub tool calls in this window.</p>
        ) : (
          <table className="w-full rounded-md border border-border">
            <thead className="bg-secondary/40 text-muted-foreground">
              <tr className="text-left">
                <th className="px-2 py-1 font-medium">App / tool</th>
                <th className="px-2 py-1 font-medium text-right">Calls</th>
                <th className="px-2 py-1 font-medium text-right">App failures</th>
                <th className="px-2 py-1 font-medium text-right">Refused by gateway</th>
                <th className="px-2 py-1 font-medium text-right">Answered</th>
              </tr>
            </thead>
            <tbody>
              {t.most_failing.map((f) => (
                <tr key={`${f.service}/${f.tool}`} className="border-t border-border">
                  <td className="px-2 py-1">{f.service} / {f.tool}</td>
                  <td className="px-2 py-1 text-right">{f.calls}</td>
                  <td className="px-2 py-1 text-right text-red-400">{f.app_failures}</td>
                  <td className="px-2 py-1 text-right">{f.gateway_refused}</td>
                  <td className="px-2 py-1 text-right">{f.ok}</td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </div>
      <div>
        <p className="mb-1 font-medium">Slowest tools (upstream time of single-tool requests)</p>
        {r.slowest_tools.items.length === 0 ? (
          <p className="text-muted-foreground">No single-tool requests with an upstream time in this window.</p>
        ) : (
          <table className="w-full rounded-md border border-border">
            <thead className="bg-secondary/40 text-muted-foreground">
              <tr className="text-left">
                <th className="px-2 py-1 font-medium">App / tool</th>
                <th className="px-2 py-1 font-medium text-right">Requests</th>
                <th className="px-2 py-1 font-medium text-right">p50</th>
                <th className="px-2 py-1 font-medium text-right">p95</th>
                <th className="px-2 py-1 font-medium text-right">Max</th>
                <th className="px-2 py-1 font-medium text-right">MCP not inspected</th>
              </tr>
            </thead>
            <tbody>
              {r.slowest_tools.items.map((x) => (
                <tr key={`${x.service}/${x.tool}`} className="border-t border-border">
                  <td className="px-2 py-1">{x.service} / {x.tool}</td>
                  <td className="px-2 py-1 text-right">{x.requests}</td>
                  <td className="px-2 py-1 text-right">{formatMs(x.p50_ms)}</td>
                  <td className="px-2 py-1 text-right">{formatMs(x.p95_ms)}</td>
                  <td className="px-2 py-1 text-right">{formatMs(x.max_ms)}</td>
                  <td className="px-2 py-1 text-right">{x.mcp_uninspected}</td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
        <p className="mt-1 text-[11px] text-muted-foreground">
          Left out: {r.slowest_tools.excluded_multi_tool} requests naming several tools (no per-tool time),{' '}
          {r.slowest_tools.excluded_no_upstream_time} with no upstream time recorded.
        </p>
      </div>
      <div>
        <p className="mb-1 font-medium">Wake timing per app</p>
        {s.wakes.items.length === 0 ? (
          <p className="text-muted-foreground">No wakes in this window.</p>
        ) : (
          <table className="w-full rounded-md border border-border">
            <thead className="bg-secondary/40 text-muted-foreground">
              <tr className="text-left">
                <th className="px-2 py-1 font-medium">App</th>
                <th className="px-2 py-1 font-medium text-right">Wakes</th>
                <th className="px-2 py-1 font-medium text-right">Completed</th>
                <th className="px-2 py-1 font-medium text-right">Failed</th>
                <th className="px-2 py-1 font-medium text-right" title="Begun with no recorded end">Unknown</th>
                <th className="px-2 py-1 font-medium text-right">p50</th>
                <th className="px-2 py-1 font-medium text-right">Max</th>
              </tr>
            </thead>
            <tbody>
              {s.wakes.items.map((w) => (
                <tr key={w.app} className="border-t border-border">
                  <td className="px-2 py-1">{w.app}</td>
                  <td className="px-2 py-1 text-right">{w.wakes}</td>
                  <td className="px-2 py-1 text-right">{w.completed}</td>
                  <td className="px-2 py-1 text-right text-red-400">{w.failed}</td>
                  <td className="px-2 py-1 text-right text-amber-400">{w.unknown}</td>
                  <td className="px-2 py-1 text-right">{formatMs(w.p50_ms)}</td>
                  <td className="px-2 py-1 text-right">{formatMs(w.max_ms)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </div>
      {[
        ['HTTP requests', r],
        ['Tool calls', t],
        ['Wakes', s.wakes],
      ]
        .filter(([, src]) => (src as { truncated: boolean }).truncated)
        .map(([label, src]) => {
          const scan = src as { scan_limit: number; complete_since_ms: number };
          return (
            <p key={label as string} className="text-amber-400">
              {label as string}: stopped after examining {scan.scan_limit.toLocaleString()} rows; counts are complete
              only from {formatTime(scan.complete_since_ms)}, not for the whole window.
            </p>
          );
        })}
    </div>
  );
};

const LifecycleTab: React.FC<{ enabled: boolean }> = ({ enabled }) => {
  const [draft, setDraft] = useState('');
  const [app, setApp] = useState('');
  const list = usePaged<LifecycleEvent>((b) => lifecyclePath(app, b), [app], enabled);
  return (
    <div className="space-y-3">
      <form
        className="flex items-end gap-2"
        onSubmit={(e) => {
          e.preventDefault();
          setApp(draft);
        }}
      >
        <input className={`${inputClass} w-40`} placeholder="App" value={draft} onChange={(e) => setDraft(e.target.value)} aria-label="App" />
        <button type="submit" className="rounded-md bg-primary px-3 py-1.5 text-xs font-semibold text-primary-foreground">
          Apply
        </button>
      </form>
      <State
        loading={list.loading && list.items.length === 0}
        problem={list.problem}
        empty={!list.loading && list.items.length === 0 && !list.page?.next_before}
        emptyText="No lifecycle events recorded for this organisation's apps."
      />
      <Timeline events={list.items} />
      <MoreButton page={list.page} loading={list.loading} shown={list.items.length} onMore={() => list.more()} />
      <p className="text-[11px] text-muted-foreground">
        Newest first. A step requested with no completed or failed event after it is still unknown. Request IDs of
        other organisations are never shown.
      </p>
    </div>
  );
};

const CoverageTab: React.FC<{ s: ActivitySummary }> = ({ s }) => {
  const c = s.coverage;
  return (
    <div className="space-y-4 text-xs">
      <p>
        Recording since {formatTime(c.recording_since_ms)}. Tool calls are recorded for {c.tool_calls_recorded_for};
        direct app calls appear only as HTTP requests.
      </p>
      <div>
        <p className="mb-1 font-medium">This organisation's dropped tool-call records</p>
        {c.org_tool_call_gaps.length === 0 ? (
          <p className="text-muted-foreground">None recorded in this window.</p>
        ) : (
          <ul>
            {c.org_tool_call_gaps.map((g) => (
              <li key={g.reason ?? 'none'}>
                {g.dropped} dropped ({g.reason ?? 'no reason'}), {formatTime(g.from_ms)} – {formatTime(g.to_ms)}
              </li>
            ))}
          </ul>
        )}
        {c.org_tool_call_gaps_truncated && (
          <p className="mt-1 text-[11px] text-amber-400">
            Only the newest {c.marker_scan_limit.toLocaleString()} gap markers were read; the totals above are a minimum.
          </p>
        )}
      </div>
      <div>
        <p className="mb-1 font-medium">
          Gateway-wide recording gaps ({c.instance_markers.count}
          {c.instance_markers.truncated ? '+' : ''})
        </p>
        {c.instance_markers.truncated && (
          <p className="mb-1 text-[11px] text-amber-400">
            Only the newest {c.marker_scan_limit.toLocaleString()} markers of each kind were read; older ones in this
            window are not listed.
          </p>
        )}
        <p className="mb-1 text-[11px] text-muted-foreground">
          These cover every organisation, so their counts are not shown. Records in these periods may be missing.
        </p>
        <ul className="space-y-0.5">
          {c.instance_markers.items.map((m, i) => (
            <li key={i}>
              {m.kind.replace('ledger.', '')} · {m.reason ?? '—'} · {formatTime(m.from_ms ?? m.written_at_ms)} –{' '}
              {formatTime(m.to_ms ?? m.written_at_ms)}
            </li>
          ))}
        </ul>
      </div>
      <div className="rounded-md border border-amber-500/20 bg-amber-500/5 p-3">
        <p className="mb-1 font-medium text-amber-400">Known limits</p>
        <ul className="list-disc space-y-0.5 pl-4 text-muted-foreground">
          <li>Streamed (SSE) and oversized MCP replies are not inspected: their results are unknown.</li>
          <li>An answered tool call is a witnessed call, not verified business work.</li>
          <li>Trusted services may send their own request IDs and reuse them; a reused ID is shown as ambiguous.</li>
          <li>No retention, backup or rollback policy is applied to the ledger yet.</li>
          <li>Audit integrity is not established: records carry no hash chain and no tamper evidence is claimed.</li>
          <li>Application identity is not verified; apps are named as configured.</li>
          <li>Reading is admin-only, per organisation, until reader scopes are decided.</li>
        </ul>
      </div>
    </div>
  );
};

/** The Activity page: stored requests, tools, wakes, lifecycle and coverage for the admin's organisation. */
export const ActivityModal: React.FC<ActivityModalProps> = ({ isOpen, onClose }) => {
  const [tab, setTab] = useState<Tab>('requests');
  const [hours, setHours] = useState(24);
  const summary = useSummary(isOpen && (tab === 'tools' || tab === 'coverage'), hours);
  if (!isOpen) return null;
  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-background/80 backdrop-blur-xs p-4">
      <div className="flex max-h-[92vh] w-full max-w-6xl flex-col rounded-xl border border-border bg-card p-6 shadow-2xl">
        <div className="flex items-center justify-between border-b border-border pb-3">
          <div className="flex items-center gap-2">
            <Activity className="h-5 w-5 text-blue-400" />
            <h2 className="text-lg font-semibold">Activity</h2>
            <span className="text-xs text-muted-foreground">this organisation's ledger records</span>
          </div>
          <button
            onClick={onClose}
            className="rounded-md p-1.5 text-muted-foreground hover:text-foreground hover:bg-secondary/60 transition-colors"
            title="Close"
          >
            <X className="h-4 w-4" />
          </button>
        </div>
        <div className="flex flex-wrap items-center gap-1 border-b border-border py-2">
          {TABS.map((t) => (
            <button
              key={t.id}
              onClick={() => setTab(t.id)}
              className={`rounded-md px-3 py-1.5 text-xs font-medium ${
                tab === t.id ? 'bg-secondary text-foreground' : 'text-muted-foreground hover:text-foreground'
              }`}
            >
              {t.label}
            </button>
          ))}
          {(tab === 'tools' || tab === 'coverage') && (
            <select
              className={`${inputClass} ml-auto`}
              value={hours}
              onChange={(e) => setHours(Number(e.target.value))}
              aria-label="Window"
            >
              <option value={1}>Last hour</option>
              <option value={24}>Last 24 hours</option>
              <option value={168}>Last 7 days</option>
              <option value={720}>Last 30 days</option>
            </select>
          )}
        </div>
        <div className="overflow-y-auto pt-3">
          {tab === 'requests' && <RequestsTab enabled={isOpen} />}
          {tab === 'lifecycle' && <LifecycleTab enabled={isOpen} />}
          {(tab === 'tools' || tab === 'coverage') && (
            <>
              <State loading={!summary.data} problem={summary.problem} empty={false} emptyText="" />
              {summary.data && tab === 'tools' && <ToolsTab s={summary.data} />}
              {summary.data && tab === 'coverage' && <CoverageTab s={summary.data} />}
            </>
          )}
        </div>
      </div>
    </div>
  );
};
