import { describe, expect, it } from 'vitest';
import type { RequestRecord } from '../types/amoeba';
import {
  describeRequest,
  describeSkill,
  formatMs,
  lifecycleLabel,
  lifecyclePath,
  loadProblem,
  mcpLabel,
  requestsPath,
  toolOutcomeLabel,
  validRequestId,
} from './activity';

function record(over: Partial<RequestRecord>): RequestRecord {
  return {
    seq: 1,
    request_id: 'r1',
    request_id_source: 'amoeba',
    occurred_at_ms: 0,
    time_trust: 'witnessed',
    method: 'POST',
    route: 'hub',
    caller: null,
    sub: null,
    via: null,
    services: ['stub'],
    operation: null,
    tools: ['echo'],
    status: 200,
    outcome: 'ok',
    reason: null,
    wake_ms: null,
    upstream_ms: null,
    total_ms: 3,
    calls: 1,
    mcp_check: 'checked',
    mcp_batch: false,
    mcp_replies: 1,
    mcp_jsonrpc_errors: 0,
    mcp_tool_errors: 0,
    instance_id: 'i',
    record_seq: 1,
    wake_id: null,
    wake_joined: null,
    skill: null,
    ...over,
  };
}

describe('describeRequest', () => {
  // @lat: [[activity#Activity console#HTTP 200 is not MCP success]]
  it('calls an HTTP 200 with an unread MCP reply answered, not successful', () => {
    expect(describeRequest(record({})).label).toBe('OK, MCP read');
    for (const check of ['stream', 'too-large', 'no-reply', 'not-jsonrpc', 'incomplete']) {
      const d = describeRequest(record({ mcp_check: check }));
      expect(d.label).toBe('Answered, not inspected');
      expect(d.tone).toBe('warn');
    }
    expect(describeRequest(record({ mcp_check: null, route: 'proxy' })).label).toBe('OK');
    expect(describeRequest(record({ outcome: 'incomplete', status: 0 })).label).toBe('Incomplete');
    expect(describeRequest(record({ outcome: 'mcp_error' })).tone).toBe('bad');
  });
});

describe('labels', () => {
  // @lat: [[activity#Activity console#Missing evidence stays missing]]
  it('never turns a missing time or unknown outcome into a value', () => {
    expect(formatMs(null)).toBe('—');
    expect(formatMs(undefined)).toBe('—');
    expect(formatMs(0)).toBe('0 ms');
    expect(formatMs(1500)).toBe('1.50 s');
    expect(mcpLabel(null)).toBe('—');
    expect(mcpLabel('stream')).toContain('Not inspected');
    expect(toolOutcomeLabel(null)).toBe('Unknown');
    expect(toolOutcomeLabel('ok')).toBe('Answered');
    expect(lifecycleLabel({ kind: 'app.wake', phase: 'requested' })).toBe('wake requested');
  });
});

describe('describeSkill', () => {
  // @lat: [[activity#Activity console#Skill reads stand apart]]
  it('names the skill and its version, and says a read is not a run', () => {
    const sha = '0da3f17c78f6aabbccddeeff0011223344556677';
    const d = describeSkill(record({ tools: [], skill: { name: 'audit-website', version: sha } }).skill);
    expect(d?.label).toBe('Skill: audit-website');
    expect(d?.version).toBe('version 0da3f17c78f6');
    expect(d?.detail).toContain(sha);
    expect(d?.detail).toContain('does not mean it was run');
    expect(describeSkill({ name: 'tone', version: 'v-test' })?.version).toBe('version v-test');
  });

  it('says when no version was recorded', () => {
    for (const version of [null, '']) {
      const d = describeSkill({ name: 'audit-website', version });
      expect(d?.label).toBe('Skill: audit-website');
      expect(d?.version).toBe('version not recorded');
      expect(d?.detail).toContain('does not mean it was run');
    }
  });

  it('gives an ordinary tool call no skill label', () => {
    expect(describeSkill(record({}).skill)).toBeNull();
    expect(describeSkill(undefined)).toBeNull();
  });
});

describe('paths', () => {
  // @lat: [[activity#Activity console#Filters and pages]]
  it('sends only the filters set, with the cursor and a bounded page', () => {
    const none = { outcome: '', app: '', tool: '', uninspected: false };
    expect(requestsPath(none)).toBe('/admin/activity/requests?limit=50');
    expect(requestsPath({ outcome: 'incomplete', app: ' stub ', tool: 'echo', uninspected: true }, 42)).toBe(
      '/admin/activity/requests?outcome=incomplete&app=stub&tool=echo&uninspected=true&before=42&limit=50',
    );
    expect(lifecyclePath('', null)).toBe('/admin/activity/lifecycle?limit=50');
    expect(lifecyclePath('stub', 7)).toBe('/admin/activity/lifecycle?app=stub&before=7&limit=50');
    expect(validRequestId('3f2b-partner:job.42_a')).toBe(true);
    expect(validRequestId('has space')).toBe(false);
    expect(validRequestId('')).toBe(false);
    expect(validRequestId('a'.repeat(129))).toBe(false);
  });
});

describe('loadProblem', () => {
  // @lat: [[activity#Activity console#Error states]]
  it('tells admins-only, no organisation and no ledger apart', () => {
    const err = (status: number, message = '') => Object.assign(new Error(message), { status });
    expect(loadProblem(err(403))).toBe('forbidden');
    expect(loadProblem(err(403, '{"error":"no_organisation"}'))).toBe('no_organisation');
    expect(loadProblem(err(404))).toBe('unavailable');
    expect(loadProblem(err(400))).toBe('bad_request');
    expect(loadProblem(new Error('network'))).toBe('error');
    expect(loadProblem(null)).toBe('error');
  });
});
