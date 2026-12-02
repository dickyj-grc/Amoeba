import React, { useState } from 'react';
import { Bot, Check, Copy, Terminal, X } from 'lucide-react';
import { api } from '../api/client';
import { MCP_TOKEN_LIFETIMES, copyText } from '../lib/serviceToken';

interface CliInfoModalProps {
  isOpen: boolean;
  onClose: () => void;
}

export const CliInfoModal: React.FC<CliInfoModalProps> = ({ isOpen, onClose }) => {
  const [copied, setCopied] = useState(false);
  const [ttlSeconds, setTtlSeconds] = useState(MCP_TOKEN_LIFETIMES[0].seconds);
  const [bearer, setBearer] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  if (!isOpen) return null;

  const mcpUrl = `${window.location.origin}/mcp`;
  const lifetime = MCP_TOKEN_LIFETIMES.find((item) => item.seconds === ttlSeconds)?.label ?? '';

  const createToken = async () => {
    setBusy(true);
    setError(null);
    try {
      const issued = await api.issueMcpToken(ttlSeconds);
      setBearer(`Bearer ${issued.token}`);
    } catch (err: any) {
      setBearer('');
      setError(err.message || 'Could not create the token');
    } finally {
      setBusy(false);
    }
  };

  const copyBearer = async () => {
    if (!bearer || !(await copyText(bearer))) return;
    setCopied(true);
    window.setTimeout(() => setCopied(false), 1500);
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-background/80 backdrop-blur-sm p-4">
      <div className="w-full max-w-2xl rounded-xl border border-border bg-card p-6 shadow-2xl animate-in fade-in zoom-in-95 duration-200 space-y-4">
        <div className="flex items-center justify-between pb-3 border-b border-border">
          <div className="flex items-center gap-2.5">
            <div className="flex h-9 w-9 items-center justify-center rounded-lg bg-indigo-500/10 text-indigo-400 border border-indigo-500/20">
              <Bot className="h-5 w-5" />
            </div>
            <div>
              <h3 className="text-base font-semibold text-foreground">AI & CLI Integration</h3>
              <p className="text-xs text-muted-foreground">One Amoeba MCP for every installed service</p>
            </div>
          </div>
          <button
            onClick={onClose}
            className="rounded-md p-1.5 text-muted-foreground hover:text-foreground hover:bg-secondary/60 transition-colors"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <div className="space-y-4 text-xs">
          <div>
            <h4 className="font-semibold text-foreground mb-1 flex items-center gap-1.5">
              <Bot className="h-4 w-4 text-blue-400" />
              Amoeba MCP for Claude
            </h4>
            <p className="text-muted-foreground mb-2">
              This token can use every installed service. The Token button on a service row is only for that one service. The console sign-in itself still lasts about an hour.
            </p>
            <label className="block text-muted-foreground mb-1" htmlFor="mcp-token-ttl">
              Expires after
            </label>
            <div className="flex items-center gap-2">
              <select
                id="mcp-token-ttl"
                value={ttlSeconds}
                onChange={(e) => setTtlSeconds(Number(e.target.value))}
                className="rounded-md border border-border bg-background px-2 py-1.5 text-foreground focus:outline-none focus:ring-1 focus:ring-ring"
              >
                {MCP_TOKEN_LIFETIMES.map((item) => (
                  <option key={item.label} value={item.seconds}>
                    {item.label}
                  </option>
                ))}
              </select>
              <button
                type="button"
                onClick={createToken}
                disabled={busy || !api.getToken()}
                className="rounded-md bg-primary px-3 py-1.5 text-xs font-semibold text-primary-foreground hover:bg-primary/90 disabled:opacity-50"
              >
                {busy ? 'Creating...' : 'Create token'}
              </button>
            </div>
            <p className="text-muted-foreground mb-1 mt-3">Connector URL</p>
            <pre className="p-3 rounded-lg bg-background border border-border font-mono text-[11px] overflow-x-auto text-blue-300">
              {mcpUrl}
            </pre>
            <div className="mt-3 flex items-center justify-between gap-2">
              <p className="text-muted-foreground">Claude header value</p>
              <button
                type="button"
                onClick={copyBearer}
                disabled={!bearer}
                className="inline-flex items-center gap-1 text-xs font-medium text-primary hover:text-primary/80 disabled:opacity-40"
              >
                {copied ? <Check className="h-3.5 w-3.5 text-emerald-400" /> : <Copy className="h-3.5 w-3.5" />}
                <span>{copied ? 'Copied!' : 'Copy'}</span>
              </button>
            </div>
            <textarea
              readOnly
              value={bearer || 'Choose a lifetime, then create a token.'}
              rows={3}
              onFocus={(e) => e.target.select()}
              className="mt-1 w-full rounded-md border border-border bg-background p-2 font-mono text-[11px] text-foreground focus:outline-none"
            />
            {bearer && (
              <p className="mt-1 text-muted-foreground">
                {ttlSeconds === 0 ? 'This token does not expire.' : `This token expires after ${lifetime.toLowerCase()}.`}
              </p>
            )}
            {error && <p className="mt-1 text-red-400">{error}</p>}
          </div>

          <div>
            <h4 className="font-semibold text-foreground mb-1 flex items-center gap-1.5">
              <Terminal className="h-4 w-4 text-emerald-400" />
              Amoeba Admin CLI
            </h4>
            <p className="text-muted-foreground mb-2">
              Use the built-in CLI to manage users, tokens, and scale status:
            </p>
            <pre className="p-3 rounded-lg bg-background border border-border font-mono text-[11px] overflow-x-auto text-emerald-300">
{`# Create user
cargo run --bin amoeba-admin -- create-user --username alice --roles admin

# Issue service token
cargo run --bin amoeba-admin -- token --username dev --role read --service pdf-parser`}
            </pre>
          </div>
        </div>
      </div>
    </div>
  );
};
