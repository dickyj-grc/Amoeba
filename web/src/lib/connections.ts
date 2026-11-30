import { OAuthConnection } from '../types/amoeba';

/** The service a connection's resource names: `https://gw/v1/<service>/`. */
export function serviceOfResource(resource: string): string {
  const match = resource.match(/\/v1\/([^/?#]+)/);
  return match ? match[1] : resource;
}

/** The app's name, else the host of its client ID URL. */
export function appName(connection: OAuthConnection): string {
  if (connection.client_name && connection.client_name.trim()) return connection.client_name;
  try {
    return new URL(connection.client_id).host;
  } catch {
    return connection.client_id;
  }
}

/** Connections grouped by user, users sorted by name. */
export function groupByUser(connections: OAuthConnection[]): [string, OAuthConnection[]][] {
  const groups = new Map<string, OAuthConnection[]>();
  for (const c of connections) {
    const list = groups.get(c.user) ?? [];
    list.push(c);
    groups.set(c.user, list);
  }
  return [...groups.entries()].sort(([a], [b]) => a.localeCompare(b));
}
