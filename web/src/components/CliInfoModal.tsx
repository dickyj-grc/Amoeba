import React, { useEffect, useState } from 'react';
import { Bot, Check, Copy, Terminal, Trash2, X } from 'lucide-react';
import { api } from '../api/client';
import { IssuedToken } from '../types/amoeba';
import { copyText, expiresIn } from '../lib/serviceToken';
import { kindLabel, kindsFor, rolesFromToken, TokenKind } from '../lib/personalTokens';

interface CliInfoModalProps {
  isOpen: boolean;
  onClose: () => void;
}

const nowSecs = () => Math.floor(Date.now() / 1000);

export const CliInfoModal: React.FC<CliInfoModalProps> = ({ isOpen, onClose }) => {
  const kinds = kindsFor(rolesFromToken(api.getToken()));
  const [kind, setKind] = useState<TokenKind>('use');
  const info = kinds.find((k) => k.kind === kind) ?? kinds[0];
  const [ttlSeconds, setTtlSeconds] = useState(info.lifetimes[0].seconds);
  const [label, setLabel] = useState('');
  const [copied, setCopied] = useState(false);
  const [bearer, setBearer] = useState('');
  const [issuedKind, setIssuedKind] = useState<TokenKind>('use');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [tokens, setTokens] = useState<IssuedToken[]>([]);

  const loadTokens = async () => {
    try {
      setTokens(await api.listMcpTokens());
    } catch {
      setTokens([]);
    }
  };

  useEffect(() => {
    if (isOpen) void loadTokens();
  }, [isOpen]);

  if (!isOpen) return null;

  const mcpUrl = `${window.location.origin}/mcp`;

  const chooseKind = (next: TokenKind) => {
    setKind(next);
    const nextInfo = kinds.find((k) => k.kind === next) ?? kinds[0];
    setTtlSeconds(nextInfo.lifetimes[0].seconds);
  };

  const createToken = async () => {
    setBusy(true);
    setError(null);
    try {
      const issued = await api.issueMcpToken(info.kind, ttlSeconds, label);
      setBearer(issued.kind === 'deploy' ? issued.token : `Bearer ${issued.token}`);
      setIssuedKind(issued.kind);
      setLabel('');
      await loadTokens();
    } catch (err: any) {
      setBearer('');
      setError(err.message || 'Could not create the token');
    } finally {
      setBusy(false);
    }
  };

  const revoke = async (jti: string) => {
    setError(null);
    try {
      await api.revokeMcpToken(jti);
      await loadTokens();
    } catch (err: any) {
      setError(err.message || 'Could not revoke the token');
    }
  };

  const copyBearer = async () => {
    if (!bearer || !(await copyText(bearer))) return;
    setCopied(true);
    window.setTimeout(() => setCopied(false), 1500);
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-background/80 backdrop-blur-xs p-4">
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
              A personal token for Claude, ChatGPT, the CLI or amoeba-mcp. It is shown once; your console sign-in itself lasts about an hour.
            </p>
            <div className="flex flex-wrap gap-2 mb-2" role="radiogroup" aria-label="Token kind">
              {kinds.map((k) => (
                <button
                  key={k.kind}
                  type="button"
                  role="radio"
                  aria-checked={k.kind === info.kind}
                  onClick={() => chooseKind(k.kind)}
                  className={`rounded-md border px-2.5 py-1 text-xs font-medium ${
                    k.kind === info.kind
                      ? 'border-primary bg-primary/10 text-foreground'
                      : 'border-border text-muted-foreground hover:text-foreground'
                  }`}
                >
                  {k.label}
                </button>
              ))}
            </div>
            <p className={`mb-2 ${info.kind === 'admin' ? 'text-amber-400' : 'text-muted-foreground'}`}>{info.description}</p>
            <div className="flex flex-wrap items-end gap-2">
              <label className="flex flex-col gap-1 text-muted-foreground">
                Name
                <input
                  value={label}
                  onChange={(e) => setLabel(e.target.value)}
                  placeholder="e.g. Claude on my laptop"
                  maxLength={80}
                  className="rounded-md border border-border bg-background px-2 py-1.5 text-foreground focus:outline-hidden focus:ring-1 focus:ring-ring"
                />
              </label>
              <label className="flex flex-col gap-1 text-muted-foreground">
                Expires after
                <select
                  value={ttlSeconds}
                  onChange={(e) => setTtlSeconds(Number(e.target.value))}
                  className="rounded-md border border-border bg-background px-2 py-1.5 text-foreground focus:outline-hidden focus:ring-1 focus:ring-ring"
                >
                  {info.lifetimes.map((item) => (
                    <option key={item.label} value={item.seconds}>
                      {item.label}
                    </option>
                  ))}
                </select>
              </label>
              <button
                type="button"
                onClick={createToken}
                disabled={busy || !api.getToken()}
                className="rounded-md bg-primary px-3 py-1.5 text-xs font-semibold text-primary-foreground hover:bg-primary/90 disabled:opacity-50"
              >
                {busy ? 'Creating...' : 'Create token'}
              </button>
            </div>
            {issuedKind !== 'deploy' && (
              <>
                <p className="text-muted-foreground mb-1 mt-3">Connector URL</p>
                <pre className="p-3 rounded-lg bg-background border border-border font-mono text-[11px] overflow-x-auto text-blue-300">
                  {mcpUrl}
                </pre>
              </>
            )}
            <div className="mt-3 flex items-center justify-between gap-2">
              <p className="text-muted-foreground">
                {issuedKind === 'deploy' ? 'AMOEBA_TOKEN for amoeba-mcp' : 'Authorization header value'}
              </p>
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
              value={bearer || 'Choose a kind and a lifetime, then create a token.'}
              rows={3}
              onFocus={(e) => e.target.select()}
              className="mt-1 w-full rounded-md border border-border bg-background p-2 font-mono text-[11px] text-foreground focus:outline-hidden"
            />
            {error && <p className="mt-1 text-red-400">{error}</p>}

            {tokens.length > 0 && (
              <div className="mt-3">
                <p className="text-muted-foreground mb-1">Your tokens</p>
                <ul className="divide-y divide-border rounded-md border border-border">
                  {tokens.map((t) => (
                    <li key={t.jti} className="flex items-center justify-between gap-2 px-2 py-1.5">
                      <span className="text-foreground">
                        {t.label || 'Unnamed'}{' '}
                        <span className="text-muted-foreground">
                          · {kindLabel(t.kind)} · expires {expiresIn(t.expires_at, nowSecs())}
                        </span>
                      </span>
                      <button
                        type="button"
                        onClick={() => revoke(t.jti)}
                        className="inline-flex items-center gap-1 text-xs text-red-400 hover:text-red-300"
                        aria-label={`Revoke ${t.label || t.jti}`}
                      >
                        <Trash2 className="h-3.5 w-3.5" /> Revoke
                      </button>
                    </li>
                  ))}
                </ul>
                <p className="mt-1 text-muted-foreground">Changing your roles or password ends all of them.</p>
              </div>
            )}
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
