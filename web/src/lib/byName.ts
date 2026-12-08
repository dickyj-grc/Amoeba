/** The "By name" deploy tab: install any MCP server from the MCP Registry,
 *  npm or PyPI. The gateway resolves and checks the name; this only words
 *  what the console shows while the user types. */

export type QueryKind = 'registry' | 'npm' | 'pypi';

/** Where a typed name will be looked up, as the gateway's parser reads it:
 *  `npm:` and `pypi:` prefixes, a reverse-DNS `namespace/server` for the MCP
 *  Registry, and any other name as an npm package. */
export function queryKind(input: string): QueryKind | null {
  const q = input.trim();
  if (!q) return null;
  if (q.startsWith('npm:')) return 'npm';
  if (q.startsWith('pypi:')) return 'pypi';
  const slash = q.indexOf('/');
  if (!q.startsWith('@') && slash > 0 && q.slice(0, slash).includes('.')) return 'registry';
  return 'npm';
}

export function queryKindLabel(kind: QueryKind | null): string {
  switch (kind) {
    case 'registry':
      return 'MCP Registry server';
    case 'npm':
      return 'npm package, run with npx';
    case 'pypi':
      return 'PyPI package, run with uvx';
    default:
      return '';
  }
}

/** Initial form values from a preview's fields: defaults for settings, empty
 *  secrets. */
export function initialValues(fields: Record<string, { default?: string }>): Record<string, string> {
  return Object.fromEntries(Object.entries(fields).map(([k, f]) => [k, f.default ?? '']));
}

/** Only the values the user filled in; empty ones fall back to defaults. */
export function filledValues(values: Record<string, string>): Record<string, string> {
  return Object.fromEntries(Object.entries(values).filter(([, v]) => v !== ''));
}
