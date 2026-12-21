import { AppStatusResponse, ServiceItem } from '../types/amoeba';

/** True when two service lists would render the same, so a refresh that
 *  changed nothing can keep the old array and skip a re-render. */
export function sameServices(a: ServiceItem[], b: ServiceItem[]): boolean {
  return a.length === b.length && JSON.stringify(a) === JSON.stringify(b);
}

/** Moves a gateway timestamp onto the browser's clock. A gap under two
 *  seconds is the gateway's whole-second clock and network delay, not skew,
 *  and is ignored so refreshes give the same value and skip a re-render. */
export function toLocalSeconds(gatewayAt: number, gatewayNow: number | undefined, localNowMs: number): number {
  if (gatewayNow === undefined) return gatewayAt;
  const skew = gatewayNow - localNowMs / 1000;
  return Math.abs(skew) < 2 ? gatewayAt : Math.round(gatewayAt - skew);
}

function clock(seconds: number): string {
  const s = Math.max(0, Math.floor(seconds));
  const m = Math.floor(s / 60);
  return `${m}:${String(s % 60).padStart(2, '0')}`;
}

/** How far a cold start is into its startup timeout, e.g. "1:23 of 10:00",
 *  or nothing when the service is not starting. Slow apps (a large JVM on a
 *  small host) take minutes; this shows the wait is expected. */
// @lat: [[gateway#Gateway#Cold start cap#Per-app startup timeout]]
export function startLabel(item: ServiceItem, nowSeconds: number): string | undefined {
  const since = item.state.starting_since;
  if (item.state.phase !== 'Starting' || since === undefined) return undefined;
  const elapsed = clock(nowSeconds - since);
  const limit = item.state.startup_timeout_seconds;
  return limit ? `${elapsed} of ${clock(limit)}` : elapsed;
}

/** What the table says about when a running service goes to sleep, at
 *  `nowSeconds`, or nothing when it is not counting down. */
// @lat: [[gateway#Gateway#Service status#Sleep countdown]]
export function sleepLabel(item: ServiceItem, nowSeconds: number): string | undefined {
  if (item.state.phase !== 'Warm') return undefined;
  if (item.state.held_by_task) return 'Held awake by a running task';
  if (item.state.active_requests > 0) return undefined;
  const at = item.state.sleeps_at;
  if (at === undefined) return item.settings?.cooldown_seconds === 0 ? 'Always on' : undefined;
  const left = Math.ceil(at - nowSeconds);
  if (left <= 0) return 'Going to sleep…';
  const h = Math.floor(left / 3600);
  const m = Math.floor((left % 3600) / 60);
  const sec = String(left % 60).padStart(2, '0');
  return h > 0 ? `Sleeps in ${h}:${String(m).padStart(2, '0')}:${sec}` : `Sleeps in ${m}:${sec}`;
}

/** Maps the gateway's status to how the table shows it. */
export function toServiceItem(status: AppStatusResponse, localNowMs: number = Date.now()): ServiceItem {
  const runtime = status.runtime;
  const lifecycle = status.state.state;
  const phase =
    status.external
      ? 'External'
      : lifecycle === 'error'
      ? 'Error'
      : lifecycle !== 'ready'
        ? 'Warming'
        : runtime?.starting_since != null
          ? 'Starting'
          : runtime?.running
            ? 'Warm'
            : 'Cold';
  return {
    name: status.name,
    state: {
      phase,
      active_requests: runtime?.active_requests ?? 0,
      ...(runtime?.sleeps_at != null
        ? { sleeps_at: toLocalSeconds(runtime.sleeps_at, runtime.now, localNowMs) }
        : {}),
      ...(runtime?.held_by_task ? { held_by_task: true } : {}),
      ...(runtime?.starting_since != null
        ? { starting_since: toLocalSeconds(runtime.starting_since, runtime.now, localNowMs) }
        : {}),
      ...(runtime?.startup_timeout_seconds ? { startup_timeout_seconds: runtime.startup_timeout_seconds } : {}),
      ...(lifecycle === 'error' && status.state.message ? { error: status.state.message } : {}),
    },
    ...(runtime && !status.external ? { port: runtime.port, public: runtime.public } : {}),
    ...(status.interface ? { interface: status.interface } : {}),
    ...(status.source ? { source: status.source } : {}),
    ...(status.settings ? { settings: status.settings } : {}),
    ...(status.tools ? { tools: status.tools } : {}),
  };
}
