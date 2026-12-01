import React, { useEffect, useState } from 'react';
import { Check, Copy, Plug } from 'lucide-react';
import { api } from '../api/client';
import { ServerInfo } from '../types/amoeba';
import { connectAdvice } from '../lib/connect';
import { copyText } from '../lib/serviceToken';

/** The one URL an AI app needs: the zero-idle tool hub, with a copy button. */
export const ConnectCard: React.FC = () => {
  const [info, setInfo] = useState<ServerInfo | null>(null);
  const [copied, setCopied] = useState(false);

  useEffect(() => {
    api
      .serverInfo()
      .then(setInfo)
      .catch(() => setInfo(null));
  }, []);

  if (!info) return null;
  const advice = connectAdvice(info);

  const handleCopy = async () => {
    if (await copyText(info.hub_url)) {
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    }
  };

  return (
    <div className="mb-6 rounded-xl border border-border bg-card p-4 shadow-sm">
      <div className="flex items-start gap-3">
        <div className="p-2 rounded-lg bg-primary/10 text-primary border border-primary/20">
          <Plug className="h-4 w-4" />
        </div>
        <div className="min-w-0 flex-1">
          <h2 className="text-sm font-semibold text-foreground">Connect ChatGPT or Claude</h2>
          <div className="mt-2 flex flex-wrap items-center gap-2">
            <code
              className={`min-w-0 break-all rounded-md border border-border bg-muted/40 px-2.5 py-1.5 font-mono text-xs ${
                advice.ready ? 'text-foreground' : 'text-muted-foreground'
              }`}
            >
              {info.hub_url}
            </code>
            <button
              type="button"
              onClick={handleCopy}
              className="inline-flex items-center gap-1 rounded-md border border-border bg-secondary px-2.5 py-1.5 text-xs font-medium text-foreground hover:bg-secondary/80"
              title="Copy the connector URL"
            >
              {copied ? <Check className="h-3 w-3 text-emerald-400" /> : <Copy className="h-3 w-3" />}
              {copied ? 'Copied' : 'Copy'}
            </button>
          </div>
          <p className={`mt-2 text-xs leading-snug ${advice.ready ? 'text-muted-foreground' : 'text-amber-400'}`}>
            {advice.note}
          </p>
        </div>
      </div>
    </div>
  );
};
