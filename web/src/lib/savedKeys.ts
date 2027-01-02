import { SavedKey } from '../types/amoeba';

/** How a saved key reaches its app, in a few words. */
export function keyUse(key: SavedKey): string {
  if (key.sent_to) return `sent to ${key.sent_to}`;
  if (key.used_as.length === 0) return 'not used by any installed app';
  const parts = [];
  if (key.used_as.includes('request_header')) parts.push('sent with each request');
  if (key.used_as.includes('app_environment')) parts.push('in the app\'s environment; a change restarts it');
  return parts.join(', ');
}

/** During a lockdown: how many keys still need something done. */
export function keysLeft(keys: SavedKey[]): number {
  return keys.filter((k) => !k.done).length;
}

/** What to type to start a lockdown, so that no click starts it by mistake. */
export const LOCKDOWN_WORD = 'LOCKDOWN';
