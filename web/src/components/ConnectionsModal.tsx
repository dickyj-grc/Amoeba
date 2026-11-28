import React, { useEffect, useState } from 'react';
import { Link2, Trash2, X } from 'lucide-react';
import { api } from '../api/client';
import { OAuthConnection } from '../types/amoeba';
import { appName, groupByUser, serviceOfResource } from '../lib/connections';

interface ConnectionsModalProps {
  isOpen: boolean;
  onClose: () => void;
}

const formatTime = (seconds: number) => new Date(seconds * 1000).toLocaleString();

/** AI apps (ChatGPT, Claude, ...) users connected through OAuth sign-in. */
export const ConnectionsModal: React.FC<ConnectionsModalProps> = ({ isOpen, onClose }) => {
  const [connections, setConnections] = useState<OAuthConnection[]>([]);
  const [enabled, setEnabled] = useState<boolean>(true);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState<boolean>(false);

  const load = async () => {
    setLoading(true);
    setError(null);
    try {
      const res = await api.listConnections();
      setEnabled(res.enabled);
      setConnections(res.connections);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => {
    if (isOpen) load();
  }, [isOpen]);

  const revoke = async (connection: OAuthConnection) => {
    if (!window.confirm(`Disconnect ${appName(connection)} from ${serviceOfResource(connection.resource)} for ${connection.user}?`)) {
      return;
    }
    try {
      await api.revokeConnection(connection.id);
      setConnections((prev) => prev.filter((c) => c.id !== connection.id));
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  };

  if (!isOpen) return null;

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-background/80 backdrop-blur-sm p-4">
      <div className="w-full max-w-2xl rounded-xl border border-border bg-card p-6 shadow-2xl space-y-4">
        <div className="flex items-center justify-between pb-3 border-b border-border">
          <div className="flex items-center gap-2.5">
            <div className="flex h-9 w-9 items-center justify-center rounded-lg bg-blue-500/10 text-blue-400 border border-blue-500/20">
              <Link2 className="h-5 w-5" />
            </div>
            <div>
              <h3 className="text-base font-semibold text-foreground">Connected AI apps</h3>
              <p className="text-xs text-muted-foreground">Apps users signed in to through Amoeba, per service</p>
            </div>
          </div>
          <button
            onClick={onClose}
            className="rounded-md p-1.5 text-muted-foreground hover:text-foreground hover:bg-secondary/60 transition-colors"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        {error && <p className="text-xs text-red-400">{error}</p>}
        {!enabled && (
          <p className="text-xs text-muted-foreground">
            OAuth sign-in is off. Set <code>[oauth] enabled = true</code> and <code>public_url</code> in
            config.toml so ChatGPT and Claude can connect with one URL.
          </p>
        )}
        {enabled && !loading && connections.length === 0 && (
          <p className="text-xs text-muted-foreground">No apps are connected yet.</p>
        )}

        <div className="space-y-4 max-h-[60vh] overflow-y-auto">
          {groupByUser(connections).map(([user, list]) => (
            <div key={user}>
              <h4 className="text-xs font-semibold text-foreground mb-1.5">{user}</h4>
              <ul className="space-y-1.5">
                {list.map((c) => (
                  <li
                    key={c.id}
                    className="flex items-center justify-between rounded-md border border-border bg-background px-3 py-2 text-xs"
                  >
                    <div>
                      <div className="font-medium text-foreground">
                        {appName(c)} <span className="text-muted-foreground">→ {serviceOfResource(c.resource)}</span>
                      </div>
                      <div className="text-muted-foreground">
                        Connected {formatTime(c.created_at)} · last used {formatTime(c.last_used_at)}
                      </div>
                    </div>
                    <button
                      onClick={() => revoke(c)}
                      className="inline-flex items-center gap-1 rounded-md border border-red-500/30 px-2 py-1 text-red-400 hover:bg-red-500/10"
                      title="Disconnect and revoke its tokens"
                    >
                      <Trash2 className="h-3.5 w-3.5" />
                      Revoke
                    </button>
                  </li>
                ))}
              </ul>
            </div>
          ))}
        </div>
      </div>
    </div>
  );
};
