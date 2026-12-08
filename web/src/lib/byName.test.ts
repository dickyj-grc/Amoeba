import { describe, expect, it } from 'vitest';
import { filledValues, initialValues, queryKind, queryKindLabel } from './byName';
import { describeSource } from './settings';

describe('queryKind', () => {
  it('reads names as the gateway does', () => {
    expect(queryKind('io.github.owner/server')).toBe('registry');
    expect(queryKind('io.github.owner/server@1.0.0')).toBe('registry');
    expect(queryKind('@modelcontextprotocol/server-memory')).toBe('npm');
    expect(queryKind('mcp-server-x')).toBe('npm');
    expect(queryKind('npm:x')).toBe('npm');
    expect(queryKind('pypi:mcp-server-time')).toBe('pypi');
    expect(queryKind('  ')).toBeNull();
    expect(queryKindLabel('pypi')).toContain('uvx');
  });
});

describe('form values', () => {
  it('starts from defaults and sends only filled values', () => {
    const values = initialValues({ A: { default: 'x' }, B: {} });
    expect(values).toEqual({ A: 'x', B: '' });
    expect(filledValues(values)).toEqual({ A: 'x' });
  });
});

describe('describeSource', () => {
  it('names installs by name', () => {
    expect(describeSource({ kind: 'npm', id: '@a/b', version: '1.0.0' })).toBe('npm (@a/b 1.0.0)');
    expect(describeSource({ kind: 'registry', id: 'io.github.a/b' })).toBe('the MCP Registry (io.github.a/b)');
  });
});
