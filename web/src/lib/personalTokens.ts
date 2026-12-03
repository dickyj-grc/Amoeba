// The three kinds of personal token the CLI & MCP dialog makes, mirroring
// `TokenKind` in src/routing/auth.rs. The gateway enforces every rule here;
// the console only hides choices the user could not make anyway.

export type TokenKind = 'use' | 'deploy' | 'admin';

const DAY = 24 * 60 * 60;

export interface KindInfo {
  kind: TokenKind;
  label: string;
  description: string;
  /** Lifetimes offered, longest within the gateway's limit for the kind. */
  lifetimes: { label: string; seconds: number }[];
}

export const TOKEN_KINDS: KindInfo[] = [
  {
    kind: 'use',
    label: 'Use apps',
    description:
      'For Claude, ChatGPT or the CLI: calls the apps your roles allow through /mcp. It cannot use the admin API.',
    lifetimes: [
      { label: '30 days', seconds: 30 * DAY },
      { label: '90 days', seconds: 90 * DAY },
      { label: '1 year', seconds: 365 * DAY },
    ],
  },
  {
    kind: 'deploy',
    label: 'Deploy',
    description:
      'For amoeba-mcp: installs, builds, configures and removes the apps it deployed. No users, tokens, sign-ins or tool approval.',
    lifetimes: [
      { label: '30 days', seconds: 30 * DAY },
      { label: '90 days', seconds: 90 * DAY },
    ],
  },
  {
    kind: 'admin',
    label: 'Full admin',
    description:
      'Everything your account can do, admin included. Only when you need it; it lasts at most 30 days.',
    lifetimes: [
      { label: '1 day', seconds: DAY },
      { label: '7 days', seconds: 7 * DAY },
      { label: '30 days', seconds: 30 * DAY },
    ],
  },
];

/** Roles in the console token (not verified here; the gateway does that). */
export function rolesFromToken(token: string | null): string[] {
  const part = token?.split('.')[1];
  if (!part) return [];
  try {
    const json = atob(part.replace(/-/g, '+').replace(/_/g, '/').padEnd(Math.ceil(part.length / 4) * 4, '='));
    const roles = JSON.parse(json).roles;
    return Array.isArray(roles) ? roles.filter((r): r is string => typeof r === 'string') : [];
  } catch {
    return [];
  }
}

/** The kinds a user with these roles may make. */
export function kindsFor(roles: string[]): KindInfo[] {
  const admin = roles.includes('admin');
  const deployer = admin || roles.includes('deployer');
  return TOKEN_KINDS.filter((k) => k.kind === 'use' || (k.kind === 'deploy' && deployer) || (k.kind === 'admin' && admin));
}

export function kindLabel(kind: string | undefined): string {
  return TOKEN_KINDS.find((k) => k.kind === kind)?.label ?? kind ?? '';
}
