import { ServerInfo } from '../types/amoeba';

/** What the "Connect ChatGPT or Claude" card tells the person, from the
 *  gateway's address and sign-in. */
// @lat: [[gateway#Gateway#Built-in HTTPS#Connect card]]
export function connectAdvice(info: ServerInfo): { ready: boolean; note: string } {
  if (!info.https) {
    return {
      ready: false,
      note:
        'ChatGPT and Claude only connect to a public HTTPS address. Start Amoeba with AMOEBA_DOMAIN set to a DNS name that points here (docker-compose.public.yml), or put a tunnel in front (docs/private-mode.md).',
    };
  }
  if (!info.oauth) {
    return {
      ready: true,
      note:
        "Amoeba's sign-in for connectors is off, so connectors sign in through your identity provider, or use a service token.",
    };
  }
  return {
    ready: true,
    note:
      'Add this URL as a custom connector in Claude, or as a connector in ChatGPT developer mode. You will sign in with your Amoeba account and approve access.',
  };
}
