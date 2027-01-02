import React, { useEffect, useMemo, useState } from 'react';
import { KeyRound, Pencil, Plus, Trash2, Users, X } from 'lucide-react';
import { api } from '../api/client';
import { ManagedUser, UsersResponse } from '../types/amoeba';
import { lockoutReason, parseRoles, reachSummary, unknownRoles, usernameFromToken } from '../lib/users';

interface UsersModalProps {
  isOpen: boolean;
  onClose: () => void;
}

type Editing =
  | { mode: 'create' }
  | { mode: 'edit'; user: ManagedUser }
  | { mode: 'password'; user: ManagedUser }
  | null;

const inputClass =
  'w-full rounded-md border border-border bg-background px-2.5 py-1.5 text-xs text-foreground focus:outline-hidden focus:ring-1 focus:ring-primary';

/** Users who can sign in to Amoeba (console and connected AI apps), their roles, and what those roles unlock. */
export const UsersModal: React.FC<UsersModalProps> = ({ isOpen, onClose }) => {
  const [data, setData] = useState<UsersResponse | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [editing, setEditing] = useState<Editing>(null);
  const [expanded, setExpanded] = useState<string | null>(null);
  const me = usernameFromToken(api.getToken());

  const load = async () => {
    setError(null);
    try {
      setData(await api.listUsers());
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  };

  useEffect(() => {
    if (isOpen) {
      setEditing(null);
      load();
    }
  }, [isOpen]);

  if (!isOpen) return null;

  const remove = async (user: ManagedUser) => {
    const reason = lockoutReason(data?.users ?? [], user.username, me, 'delete');
    if (reason) {
      setError(reason);
      return;
    }
    const apps = user.connected_apps
      ? ` Their ${user.connected_apps} connected AI app${user.connected_apps === 1 ? '' : 's'} will stop working.`
      : '';
    if (!window.confirm(`Delete ${user.username}?${apps}`)) return;
    try {
      await api.deleteUser(user.username);
      await load();
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-background/80 backdrop-blur-xs p-4">
      <div className="w-full max-w-4xl rounded-xl border border-border bg-card p-6 shadow-2xl space-y-4">
        <div className="flex items-center justify-between pb-3 border-b border-border">
          <div className="flex items-center gap-2.5">
            <div className="flex h-9 w-9 items-center justify-center rounded-lg bg-emerald-500/10 text-emerald-400 border border-emerald-500/20">
              <Users className="h-5 w-5" />
            </div>
            <div>
              <h3 className="text-base font-semibold text-foreground">Users</h3>
              <p className="text-xs text-muted-foreground">
                Who can sign in to the console and connect AI apps, and what their roles unlock
              </p>
            </div>
          </div>
          <div className="flex items-center gap-2">
            {data?.managed === 'local' && (
              <button
                onClick={() => setEditing({ mode: 'create' })}
                className="inline-flex items-center gap-1.5 rounded-md bg-primary px-3 py-1.5 text-xs font-semibold text-primary-foreground hover:bg-primary/90"
              >
                <Plus className="h-3.5 w-3.5" />
                Add user
              </button>
            )}
            <button
              onClick={onClose}
              className="rounded-md p-1.5 text-muted-foreground hover:text-foreground hover:bg-secondary/60 transition-colors"
            >
              <X className="h-4 w-4" />
            </button>
          </div>
        </div>

        {error && <p className="text-xs text-red-400">{error}</p>}

        {data?.managed === 'external' && (
          <p className="text-xs text-muted-foreground">
            Users are managed in your identity provider (<code>auth.mode = "jwks"</code>). Give people roles there;
            Amoeba reads them from each token.
          </p>
        )}

        {editing && data && (
          <UserForm
            editing={editing}
            data={data}
            me={me}
            onCancel={() => setEditing(null)}
            onSaved={async () => {
              setEditing(null);
              await load();
            }}
          />
        )}

        {data?.managed === 'local' && (
          <div className="max-h-[55vh] overflow-y-auto rounded-md border border-border">
            <table className="w-full text-xs">
              <thead className="bg-secondary/40 text-muted-foreground">
                <tr>
                  <th className="text-left font-medium px-3 py-2">User</th>
                  <th className="text-left font-medium px-3 py-2">Roles</th>
                  <th className="text-left font-medium px-3 py-2">Org</th>
                  <th className="text-left font-medium px-3 py-2">Can reach</th>
                  <th className="px-3 py-2" />
                </tr>
              </thead>
              <tbody>
                {data.users.map((u) => (
                  <React.Fragment key={u.username}>
                    <tr className="border-t border-border align-top">
                      <td className="px-3 py-2 font-medium text-foreground">
                        {u.username}
                        {u.username === me && <span className="ml-1 text-muted-foreground">(you)</span>}
                        {u.provider && (
                          <div className="text-[11px] text-muted-foreground">signs in with {u.provider}</div>
                        )}
                        {u.connected_apps > 0 && (
                          <div className="text-[11px] text-muted-foreground">
                            {u.connected_apps} connected app{u.connected_apps === 1 ? '' : 's'}
                          </div>
                        )}
                      </td>
                      <td className="px-3 py-2">
                        <div className="flex flex-wrap gap-1">
                          {u.roles.map((r) => {
                            const unused = !data.known_roles.includes(r);
                            return (
                              <span
                                key={r}
                                title={unused ? 'No service grants this role; check the spelling.' : undefined}
                                className={
                                  r === 'admin'
                                    ? 'rounded bg-emerald-500/10 border border-emerald-500/20 px-1.5 py-0.5 text-emerald-400'
                                    : unused
                                      ? 'rounded bg-amber-500/10 border border-amber-500/30 px-1.5 py-0.5 text-amber-400'
                                      : 'rounded bg-secondary px-1.5 py-0.5 text-secondary-foreground'
                                }
                              >
                                {r}
                                {unused && ' ?'}
                              </span>
                            );
                          })}
                        </div>
                      </td>
                      <td className="px-3 py-2 text-muted-foreground">{u.org_id}</td>
                      <td className="px-3 py-2">
                        <button
                          className="text-left text-muted-foreground hover:text-foreground"
                          onClick={() => setExpanded(expanded === u.username ? null : u.username)}
                          title="Show services and tools"
                        >
                          {u.is_admin ? 'Admin console, plus: ' : ''}
                          {reachSummary(u.can_reach)}
                        </button>
                      </td>
                      <td className="px-3 py-2">
                        <div className="flex justify-end gap-1">
                          <IconButton title="Edit roles and org" onClick={() => setEditing({ mode: 'edit', user: u })}>
                            <Pencil className="h-3.5 w-3.5" />
                          </IconButton>
                          <IconButton title="Set a new password" onClick={() => setEditing({ mode: 'password', user: u })}>
                            <KeyRound className="h-3.5 w-3.5" />
                          </IconButton>
                          <IconButton
                            title={lockoutReason(data.users, u.username, me, 'delete') ?? 'Delete user'}
                            onClick={() => remove(u)}
                            disabled={!!lockoutReason(data.users, u.username, me, 'delete')}
                            danger
                          >
                            <Trash2 className="h-3.5 w-3.5" />
                          </IconButton>
                        </div>
                      </td>
                    </tr>
                    {expanded === u.username && (
                      <tr className="bg-background/60">
                        <td colSpan={5} className="px-3 py-2">
                          {u.can_reach.length === 0 ? (
                            <p className="text-muted-foreground">These roles unlock no service yet.</p>
                          ) : (
                            <ul className="space-y-1">
                              {u.can_reach.map((r) => (
                                <li key={r.service}>
                                  <span className="font-medium text-foreground">{r.service}</span>
                                  <span className="text-muted-foreground">
                                    {r.operations.length > 0 && ` · ${r.operations.join(', ')}`}
                                    {r.tools && ` · tools: ${r.tools.length ? r.tools.join(', ') : 'none'}`}
                                  </span>
                                </li>
                              ))}
                            </ul>
                          )}
                        </td>
                      </tr>
                    )}
                  </React.Fragment>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </div>
    </div>
  );
};

const IconButton: React.FC<{
  title: string;
  onClick: () => void;
  disabled?: boolean;
  danger?: boolean;
  children: React.ReactNode;
}> = ({ title, onClick, disabled, danger, children }) => (
  <button
    title={title}
    onClick={onClick}
    disabled={disabled}
    className={`rounded-md border px-1.5 py-1 transition-colors disabled:opacity-40 disabled:cursor-not-allowed ${
      danger
        ? 'border-red-500/30 text-red-400 hover:bg-red-500/10'
        : 'border-border text-muted-foreground hover:text-foreground hover:bg-secondary/60'
    }`}
  >
    {children}
  </button>
);

const UserForm: React.FC<{
  editing: NonNullable<Editing>;
  data: UsersResponse;
  me: string | null;
  onCancel: () => void;
  onSaved: () => void;
}> = ({ editing, data, me, onCancel, onSaved }) => {
  const existing = editing.mode === 'create' ? null : editing.user;
  const [username, setUsername] = useState(existing?.username ?? '');
  const [password, setPassword] = useState('');
  const [rolesText, setRolesText] = useState(existing?.roles.join(', ') ?? '');
  const [org, setOrg] = useState(existing?.org_id ?? data.users[0]?.org_id ?? '');
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);

  const roles = useMemo(() => parseRoles(rolesText), [rolesText]);
  const typos = unknownRoles(roles, data.known_roles);
  const demoting = existing?.is_admin && !roles.includes('admin');
  const demoteBlock = demoting ? lockoutReason(data.users, existing!.username, me, 'demote') : null;
  const showPassword = editing.mode !== 'edit';
  const showDetails = editing.mode !== 'password';

  const toggleRole = (role: string) =>
    setRolesText((roles.includes(role) ? roles.filter((r) => r !== role) : [...roles, role]).join(', '));

  const save = async (e: React.FormEvent) => {
    e.preventDefault();
    setError(null);
    if (showPassword && password.length < data.min_password_length) {
      setError(`The password needs at least ${data.min_password_length} characters.`);
      return;
    }
    if (demoteBlock) {
      setError(demoteBlock);
      return;
    }
    setSaving(true);
    try {
      if (editing.mode === 'create') {
        await api.createUser({ username: username.trim(), password, roles, org_id: org.trim() });
      } else if (editing.mode === 'edit') {
        await api.updateUser(editing.user.username, { roles, org_id: org.trim() });
      } else {
        await api.updateUser(editing.user.username, { password });
      }
      onSaved();
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setSaving(false);
    }
  };

  const title =
    editing.mode === 'create'
      ? 'Add a user'
      : editing.mode === 'edit'
        ? `Edit ${editing.user.username}`
        : `New password for ${editing.user.username}`;

  return (
    <form onSubmit={save} className="rounded-lg border border-border bg-background/60 p-4 space-y-3">
      <h4 className="text-sm font-semibold text-foreground">{title}</h4>
      <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
        {editing.mode === 'create' && (
          <label className="space-y-1 text-xs text-muted-foreground">
            Username
            <input className={inputClass} value={username} onChange={(e) => setUsername(e.target.value)} required autoFocus />
          </label>
        )}
        {showPassword && (
          <label className="space-y-1 text-xs text-muted-foreground">
            Password (at least {data.min_password_length} characters)
            <input
              className={inputClass}
              type="password"
              autoComplete="new-password"
              value={password}
              onChange={(e) => setPassword(e.target.value)}
              required
            />
          </label>
        )}
        {showDetails && (
          <>
            <label className="space-y-1 text-xs text-muted-foreground">
              Roles
              <input
                className={inputClass}
                value={rolesText}
                onChange={(e) => setRolesText(e.target.value)}
                placeholder="analyst, viewer"
              />
            </label>
            <label className="space-y-1 text-xs text-muted-foreground">
              Organization
              <input className={inputClass} value={org} onChange={(e) => setOrg(e.target.value)} required />
            </label>
          </>
        )}
      </div>

      {showDetails && data.known_roles.length > 0 && (
        <div className="flex flex-wrap items-center gap-1 text-xs">
          <span className="text-muted-foreground mr-1">Roles your services use:</span>
          {data.known_roles.map((r) => (
            <button
              type="button"
              key={r}
              onClick={() => toggleRole(r)}
              className={`rounded px-1.5 py-0.5 border ${
                roles.includes(r) ? 'border-primary bg-primary/10 text-foreground' : 'border-border text-muted-foreground'
              }`}
            >
              {r}
            </button>
          ))}
        </div>
      )}
      {showDetails && typos.length > 0 && (
        <p className="text-xs text-amber-400">
          No service grants {typos.join(', ')} yet. Check the spelling; a role nothing uses unlocks nothing.
        </p>
      )}
      {editing.mode === 'password' && (
        <p className="text-xs text-muted-foreground">This signs them out everywhere and disconnects their AI apps; they sign in again with the new password.</p>
      )}
      {editing.mode === 'edit' && existing && existing.connected_apps > 0 && (
        <p className="text-xs text-muted-foreground">Connected AI apps pick up new roles at their next token refresh.</p>
      )}
      {demoteBlock && <p className="text-xs text-red-400">{demoteBlock}</p>}
      {error && <p className="text-xs text-red-400">{error}</p>}

      <div className="flex justify-end gap-2">
        <button type="button" onClick={onCancel} className="rounded-md border border-border px-3 py-1.5 text-xs">
          Cancel
        </button>
        <button
          type="submit"
          disabled={saving || !!demoteBlock}
          className="rounded-md bg-primary px-3 py-1.5 text-xs font-semibold text-primary-foreground disabled:opacity-50"
        >
          {saving ? 'Saving…' : 'Save'}
        </button>
      </div>
    </form>
  );
};
