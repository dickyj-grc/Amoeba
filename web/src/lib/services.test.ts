import { describe, expect, it } from 'vitest';
import { sameServices, sleepLabel, startLabel, toLocalSeconds, toServiceItem } from './services';
import { ServiceItem } from '../types/amoeba';

const item = (name: string, active_requests = 0): ServiceItem => ({
  name,
  state: { phase: 'Cold', active_requests },
});

describe('sameServices', () => {
  it('treats an unchanged refresh as the same list', () => {
    expect(sameServices([item('a'), item('b')], [item('a'), item('b')])).toBe(true);
  });

  it('notices a changed state or a different list', () => {
    expect(sameServices([item('a')], [item('a', 2)])).toBe(false);
    expect(sameServices([item('a')], [item('a'), item('b')])).toBe(false);
  });
});

describe('toServiceItem', () => {
  const status = (state: string, running: boolean | null, message: string | null = null) =>
    ({
      name: 'lightpanda',
      state: { state, message, updated_at: 0 },
      runtime: { running, active_requests: 2, last_request_at: null, port: 9222, public: true },
      interface: { type: 'mcp', path: '/mcp' },
    }) as any;

  it('shows the real lifecycle and run state', () => {
    expect(toServiceItem(status('ready', true)).state.phase).toBe('Warm');
    expect(toServiceItem(status('ready', false)).state.phase).toBe('Cold');
    expect(toServiceItem(status('ready', null)).state.phase).toBe('Cold');
    expect(toServiceItem(status('pulling', null)).state.phase).toBe('Warming');
    const failed = toServiceItem(status('error', null, 'nothing answered on port 8080'));
    expect(failed.state).toEqual({ phase: 'Error', active_requests: 2, error: 'nothing answered on port 8080' });
    expect(failed.port).toBe(9222);
    expect(failed.interface).toEqual({ type: 'mcp', path: '/mcp' });
  });
});

describe('sleep countdown', () => {
  const warm = (state: Partial<ServiceItem['state']>, cooldown?: number): ServiceItem => ({
    name: 'svc',
    state: { phase: 'Warm', active_requests: 0, ...state },
    ...(cooldown !== undefined ? { settings: { cooldown_seconds: cooldown } } : {}),
  });

  it('counts down to the time the gateway gave', () => {
    expect(sleepLabel(warm({ sleeps_at: 1000 }), 728)).toBe('Sleeps in 4:32');
    expect(sleepLabel(warm({ sleeps_at: 10_000 }), 1000)).toBe('Sleeps in 2:30:00');
    expect(sleepLabel(warm({ sleeps_at: 1000 }), 999.2)).toBe('Sleeps in 0:01');
    expect(sleepLabel(warm({ sleeps_at: 1000 }), 1004)).toBe('Going to sleep…');
  });

  it('says why nothing counts down', () => {
    expect(sleepLabel(warm({ held_by_task: true }), 0)).toBe('Held awake by a running task');
    expect(sleepLabel(warm({}, 0), 0)).toBe('Always on');
    expect(sleepLabel(warm({ active_requests: 2 }, 60), 0)).toBeUndefined();
    expect(sleepLabel({ ...warm({ sleeps_at: 1000 }), state: { phase: 'Cold', active_requests: 0 } }, 0)).toBeUndefined();
  });

  it('moves the time onto the browser clock only for real skew', () => {
    expect(toLocalSeconds(1060, 1000, 1000_400)).toBe(1060);
    expect(toLocalSeconds(1060, 1000, 1030_000)).toBe(1090);
    expect(toLocalSeconds(1060, undefined, 0)).toBe(1060);
  });

  it('reads the countdown from the status', () => {
    const status = {
      name: 'svc',
      state: { state: 'ready', message: null, updated_at: 0 },
      runtime: { running: true, active_requests: 0, last_request_at: 940, port: 80, public: false, sleeps_at: 1000, held_by_task: false, now: 950 },
    } as any;
    expect(toServiceItem(status, 950_000).state).toEqual({ phase: 'Warm', active_requests: 0, sleeps_at: 1000 });
  });
});

// @lat: [[gateway#Gateway#Cold start cap#Per-app startup timeout]]
describe('cold start progress', () => {
  const starting = (since: number | null, timeout?: number) =>
    ({
      name: 'stirling-pdf',
      state: { state: 'ready', message: null, updated_at: 0 },
      runtime: {
        running: false,
        active_requests: 1,
        last_request_at: null,
        port: 8080,
        public: false,
        starting_since: since,
        ...(timeout ? { startup_timeout_seconds: timeout } : {}),
        now: 1000,
      },
    }) as any;

  it('shows a start in flight as Starting with elapsed time of the timeout', () => {
    const item = toServiceItem(starting(917, 600), 1_000_000);
    expect(item.state.phase).toBe('Starting');
    expect(startLabel(item, 1000)).toBe('1:23 of 10:00');
  });

  it('shows nothing once no start runs', () => {
    const item = toServiceItem(starting(null, 600), 1_000_000);
    expect(item.state.phase).toBe('Cold');
    expect(startLabel(item, 1000)).toBeUndefined();
  });
});
