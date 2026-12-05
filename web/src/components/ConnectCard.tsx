import React, { useEffect, useState } from 'react';
import { Check, Copy, Plug } from 'lucide-react';
import { api } from '../api/client';
import { ServerInfo } from '../types/amoeba';
import { AuthMode, ClientId, CLIENTS, clientConfig, connectAdvice, supportsSignIn } from '../lib/connect';
import { copyText } from '../lib/serviceToken';

const CopyButton: React.FC<{ text: string; title: string }> = ({ text, title }) => {
  const [copied, setCopied] = useState(false);
  const handleCopy = async () => {
    if (await copyText(text)) {
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    }
  };
  return (
    <button
      type="button"
      onClick={handleCopy}
      className="inline-flex shrink-0 items-center gap-1 rounded-md border border-border bg-secondary px-2.5 py-1.5 text-xs font-medium text-foreground hover:bg-secondary/80"
      title={title}
    >
      {copied ? <Check className="h-3 w-3 text-emerald-400" /> : <Copy className="h-3 w-3" />}
      {copied ? 'Copied' : 'Copy'}
    </button>
  );
};

/** Connect any AI: the tool hub URL, and a ready-made config per client. */
export const ConnectCard: React.FC = () => {
  const [info, setInfo] = useState<ServerInfo | null>(null);
  const [client, setClient] = useState<ClientId>('connector');
  const [auth, setAuth] = useState<AuthMode>('oauth');

  useEffect(() => {
    api
      .serverInfo()
      .then(setInfo)
      .catch(() => setInfo(null));
  }, []);

  if (!info) return null;
  const advice = connectAdvice(info);
  const config = clientConfig(client, info, auth);
  const canChoose = client !== 'connector' && supportsSignIn(client, info);
  const dim = client === 'connector' && !advice.ready;

  return (
    <div className="mb-6 rounded-xl border border-border bg-card p-4 shadow-sm">
      <div className="flex items-start gap-3">
        <div className="p-2 rounded-lg bg-primary/10 text-primary border border-primary/20">
          <Plug className="h-4 w-4" />
        </div>
        <div className="min-w-0 flex-1">
          <h2 className="text-sm font-semibold text-foreground">Connect any AI</h2>
          <div className="mt-2 flex flex-wrap gap-1" role="tablist" aria-label="AI client">
            {CLIENTS.map((c) => (
              <button
                key={c.id}
                type="button"
                role="tab"
                aria-selected={client === c.id}
                onClick={() => setClient(c.id)}
                className={`rounded-md border px-2.5 py-1 text-xs font-medium ${
                  client === c.id
                    ? 'border-primary/40 bg-primary/10 text-foreground'
                    : 'border-border bg-transparent text-muted-foreground hover:text-foreground'
                }`}
              >
                {c.label}
              </button>
            ))}
          </div>

          {canChoose && (
            <div className="mt-3 flex gap-3 text-xs text-muted-foreground">
              {(['oauth', 'token'] as AuthMode[]).map((m) => (
                <label key={m} className="inline-flex items-center gap-1">
                  <input type="radio" name="connect-auth" checked={config.auth === m} onChange={() => setAuth(m)} />
                  {m === 'oauth' ? 'Sign in (OAuth)' : 'Use apps token'}
                </label>
              ))}
            </div>
          )}

          <p className="mt-3 text-xs text-muted-foreground">{config.where}</p>
          <div className="mt-1 flex items-start gap-2">
            <pre
              className={`min-w-0 flex-1 overflow-x-auto whitespace-pre rounded-md border border-border bg-muted/40 px-2.5 py-1.5 font-mono text-xs ${
                dim ? 'text-muted-foreground' : 'text-foreground'
              }`}
            >
              {config.snippet}
            </pre>
            <CopyButton text={config.snippet} title={`Copy the ${config.label} config`} />
          </div>
          <p className={`mt-2 text-xs leading-snug ${dim ? 'text-amber-400' : 'text-muted-foreground'}`}>
            {config.then}
          </p>
        </div>
      </div>
    </div>
  );
};
