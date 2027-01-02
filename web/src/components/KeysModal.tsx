import React, { useEffect, useState } from 'react';
import { KeyRound, ShieldAlert, X } from 'lucide-react';
import { api } from '../api/client';
import { SavedKey, SavedKeysResponse } from '../types/amoeba';
import { keysLeft, keyUse, LOCKDOWN_WORD } from '../lib/savedKeys';

interface KeysModalProps {
  isOpen: boolean;
  onClose: () => void;
}

const formatTime = (seconds: number) => new Date(seconds * 1000).toLocaleString();
const message = (err: unknown) => (err instanceof Error ? err.message : String(err));
const idOf = (k: SavedKey) => `${k.app}/${k.key}`;

/** Every saved key, renewing one, and the lockdown after a break-in. */
export const KeysModal: React.FC<KeysModalProps> = ({ isOpen, onClose }) => {
  const [data, setData] = useState<SavedKeysResponse | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [editing, setEditing] = useState<string | null>(null);
  const [value, setValue] = useState('');
  const [confirming, setConfirming] = useState(false);
  const [word, setWord] = useState('');
  const [reason, setReason] = useState('');
  const [busy, setBusy] = useState(false);

  const load = async () => {
    try {
      setData(await api.listKeys());
    } catch (err) {
      setError(message(err));
    }
  };

  useEffect(() => {
    if (!isOpen) return;
    setError(null);
    setEditing(null);
    setValue('');
    setConfirming(false);
    setWord('');
    void load();
  }, [isOpen]);

  const act = async (action: () => Promise<void>) => {
    setBusy(true);
    setError(null);
    try {
      await action();
      setEditing(null);
      setValue('');
      await load();
    } catch (err) {
      setError(message(err));
    } finally {
      setBusy(false);
    }
  };

  const lockDown = async () => {
    setBusy(true);
    setError(null);
    try {
      await api.startLockdown(reason);
      // Every token is ended, this one too: back to the sign-in screen.
      api.clearToken();
      window.location.reload();
    } catch (err) {
      setError(message(err));
      setBusy(false);
    }
  };

  if (!isOpen) return null;
  const locked = data?.locked ?? null;
  const left = keysLeft(data?.keys ?? []);

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-background/80 backdrop-blur-xs p-4">
      <div
        role="dialog"
        aria-labelledby="keys-title"
        className="w-full max-w-2xl rounded-xl border border-border bg-card p-6 shadow-2xl space-y-4"
      >
        <div className="flex items-center justify-between pb-3 border-b border-border">
          <div className="flex items-center gap-2.5">
            <div className="flex h-9 w-9 items-center justify-center rounded-lg bg-blue-500/10 text-blue-400 border border-blue-500/20">
              <KeyRound className="h-5 w-5" />
            </div>
            <div>
              <h3 id="keys-title" className="text-base font-semibold text-foreground">Saved keys</h3>
              <p className="text-xs text-muted-foreground">Keys your apps and services use. Their values are never shown.</p>
            </div>
          </div>
          <button
            onClick={onClose}
            aria-label="Close"
            className="rounded-md p-1.5 text-muted-foreground hover:text-foreground hover:bg-secondary/60 transition-colors"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        {error && <p role="alert" className="text-xs text-red-400">{error}</p>}

        {locked && (
          <div className="rounded-md border border-red-500/30 bg-red-500/10 px-3 py-2 text-xs text-red-300 space-y-1">
            <p className="font-semibold">
              Locked down since {formatTime(locked.at)} by {locked.by}
              {locked.reason && `: ${locked.reason}`}
            </p>
            {left > 0 ? (
              <p>
                {left} {left === 1 ? 'key is' : 'keys are'} left. Revoke each one at its vendor, then save the new one here.
              </p>
            ) : (
              <p>
                Every key is dealt with. Run <code>amoeba-admin unlock</code> on the server to open Amoeba again.
              </p>
            )}
          </div>
        )}

        {data && data.keys.length === 0 && <p className="text-xs text-muted-foreground">No keys are saved yet.</p>}

        <ul className="space-y-1.5 max-h-[45vh] overflow-y-auto">
          {(data?.keys ?? []).map((k) => (
            <li key={idOf(k)} className="rounded-md border border-border bg-background px-3 py-2 text-xs space-y-2">
              <div className="flex items-center justify-between gap-3">
                <div className="min-w-0">
                  <div className="font-medium text-foreground break-all">
                    {k.app} <span className="text-muted-foreground">/ {k.key}</span>
                  </div>
                  <div className="text-muted-foreground">
                    {keyUse(k)}
                    {k.changed_at !== undefined && ` · saved ${formatTime(k.changed_at)}`}
                  </div>
                  {k.done && (
                    <div className="text-emerald-400">
                      {k.done.how === 'renewed' ? 'Renewed' : 'Marked as revoked'} by {k.done.by}
                    </div>
                  )}
                </div>
                <div className="flex shrink-0 gap-2">
                  {locked && !k.done && (
                    <button
                      disabled={busy}
                      onClick={() => {
                        if (window.confirm(`Is ${idOf(k)} revoked at its vendor, and does nothing need a new one?`)) {
                          void act(() => api.markKeyRevoked(k.app, k.key));
                        }
                      }}
                      className="rounded-md border border-border px-2 py-1 hover:bg-secondary disabled:opacity-50"
                    >
                      Not needed
                    </button>
                  )}
                  <button
                    disabled={busy}
                    onClick={() => {
                      setEditing(editing === idOf(k) ? null : idOf(k));
                      setValue('');
                    }}
                    className="rounded-md border border-border px-2 py-1 hover:bg-secondary disabled:opacity-50"
                  >
                    Renew
                  </button>
                </div>
              </div>
              {editing === idOf(k) && (
                <form
                  className="flex gap-2"
                  onSubmit={(e) => {
                    e.preventDefault();
                    void act(() => api.renewKey(k.app, k.key, value));
                  }}
                >
                  <input
                    type="password"
                    autoComplete="off"
                    autoFocus
                    aria-label={`New value for ${idOf(k)}`}
                    placeholder="New key from the vendor"
                    value={value}
                    onChange={(e) => setValue(e.target.value)}
                    className="flex-1 rounded-md border border-border bg-background px-2 py-1"
                  />
                  <button
                    type="submit"
                    disabled={busy || !value}
                    className="rounded-md bg-primary px-3 py-1 font-semibold text-primary-foreground disabled:opacity-50"
                  >
                    Save
                  </button>
                </form>
              )}
            </li>
          ))}
        </ul>

        {data && !locked && (
          <div className="border-t border-border pt-3 text-xs">
            {!confirming ? (
              <button
                onClick={() => setConfirming(true)}
                className="inline-flex items-center gap-1.5 rounded-md border border-red-500/30 px-3 py-1.5 font-medium text-red-400 hover:bg-red-500/10"
              >
                <ShieldAlert className="h-3.5 w-3.5" />
                Break-in? Lock down
              </button>
            ) : (
              <div className="space-y-2">
                <p className="text-foreground">
                  This stops every app, signs everyone out (you too) and disconnects every AI app. Then you renew each
                  key above. Opening Amoeba again needs <code>amoeba-admin unlock</code> on the server.
                </p>
                <input
                  aria-label="Reason (optional)"
                  placeholder="Reason (optional)"
                  value={reason}
                  onChange={(e) => setReason(e.target.value)}
                  className="w-full rounded-md border border-border bg-background px-2 py-1"
                />
                <div className="flex gap-2">
                  <input
                    aria-label={`Type ${LOCKDOWN_WORD} to confirm`}
                    placeholder={`Type ${LOCKDOWN_WORD} to confirm`}
                    value={word}
                    onChange={(e) => setWord(e.target.value)}
                    className="flex-1 rounded-md border border-border bg-background px-2 py-1"
                  />
                  <button
                    disabled={busy || word !== LOCKDOWN_WORD}
                    onClick={lockDown}
                    className="rounded-md bg-red-600 px-3 py-1 font-semibold text-white disabled:opacity-50"
                  >
                    Lock down
                  </button>
                  <button onClick={() => setConfirming(false)} className="rounded-md border border-border px-3 py-1">
                    Cancel
                  </button>
                </div>
              </div>
            )}
          </div>
        )}
      </div>
    </div>
  );
};
