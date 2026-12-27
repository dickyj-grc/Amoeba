import React, { useState } from 'react';
import { AlertTriangle, Check, Eye, Loader2, Rocket } from 'lucide-react';
import { api } from '../api/client';
import { ByNamePreview, ServiceItem } from '../types/amoeba';
import { filledValues, initialValues, queryKind, queryKindLabel } from '../lib/byName';
import { validateServiceName } from '../lib/deployPackage';
import { describeSource, freeName, isSameApp } from '../lib/settings';
import { NameConflict } from './SettingsFields';

interface ByNameDeployProps {
  /** Installed services, to catch a name already in use. */
  services: ServiceItem[];
  onDeployed: () => void;
  onCancel: () => void;
}

/** The "By name" tab: type an MCP Registry, npm or PyPI name, preview the
 *  generated, version-pinned manifest, fill its secrets, and install. */
export const ByNameDeploy: React.FC<ByNameDeployProps> = ({ services, onDeployed, onCancel }) => {
  const [query, setQuery] = useState('');
  const [preview, setPreview] = useState<ByNamePreview | null>(null);
  const [name, setName] = useState('');
  const [isPublic, setIsPublic] = useState(false);
  const [env, setEnv] = useState<Record<string, string>>({});
  const [secrets, setSecrets] = useState<Record<string, string>>({});
  const [replace, setReplace] = useState(false);
  const [busy, setBusy] = useState<'preview' | 'install' | null>(null);
  const [error, setError] = useState<string | null>(null);

  const kind = queryKind(query);
  const existing = services.find((s) => s.name === name.trim());
  const sameApp = preview
    ? isSameApp(existing, { kind: preview.source, id: preview.registry_name ?? preview.package })
    : false;

  const runPreview = async (e?: React.FormEvent) => {
    e?.preventDefault();
    if (!query.trim()) return;
    setBusy('preview');
    setError(null);
    setPreview(null);
    try {
      const p = await api.previewByName(query.trim());
      setPreview(p);
      setName(p.name);
      setEnv(initialValues(p.env));
      setSecrets(initialValues(p.secrets));
      setReplace(false);
    } catch (err: any) {
      setError(err.message || 'Lookup failed');
    } finally {
      setBusy(null);
    }
  };

  const install = async () => {
    if (!preview) return;
    const nameError = validateServiceName(name.trim());
    if (nameError) {
      setError(nameError);
      return;
    }
    if (existing && !sameApp && !replace) {
      setError(`Choose another name, or replace ${existing.name}.`);
      return;
    }
    setBusy('install');
    setError(null);
    try {
      // The pinned name, so the install runs the version the preview showed.
      await api.installByName(preview.pinned_query, {
        name: name.trim(),
        public: isPublic,
        replace: Boolean(existing),
        env: filledValues(env),
        secrets: filledValues(secrets),
      });
      onDeployed();
    } catch (err: any) {
      setError(err.message || 'Deployment failed');
    } finally {
      setBusy(null);
    }
  };

  const inputClass =
    'w-full rounded-md border border-input bg-background px-3 py-2 text-foreground font-mono placeholder:text-muted-foreground focus:outline-hidden focus:ring-1 focus:ring-ring';

  return (
    <div className="space-y-4 text-xs">
      <form onSubmit={runPreview}>
        <label className="block font-medium text-foreground mb-1">MCP Registry name, npm package or PyPI package</label>
        <div className="flex gap-2">
          <input
            type="text"
            value={query}
            autoFocus
            onChange={(e) => {
              setQuery(e.target.value);
              setPreview(null);
            }}
            placeholder="io.github.owner/server, @scope/mcp-server, npm:pkg@1.2.3, pypi:mcp-server-time"
            className={inputClass}
          />
          <button
            type="submit"
            disabled={!query.trim() || busy !== null}
            className="inline-flex shrink-0 items-center gap-1.5 rounded-md bg-secondary px-3 py-2 font-medium text-secondary-foreground hover:bg-secondary/80 disabled:opacity-50"
          >
            {busy === 'preview' ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Eye className="h-3.5 w-3.5" />}
            <span>Preview</span>
          </button>
        </div>
        <p className="mt-1 text-[10px] text-muted-foreground">
          {kind ? `Looked up as: ${queryKindLabel(kind)}. ` : ''}
          It runs in the app sandbox, pinned to an exact version, and sleeps when idle.
        </p>
      </form>

      {preview && (
        <>
          <div className="rounded-lg border border-border bg-muted/20 p-3 space-y-1.5">
            <div className="flex items-center gap-2 text-foreground">
              <Check className="h-3.5 w-3.5 text-emerald-400" />
              <span className="font-semibold">{preview.registry_name ?? preview.package}</span>
              <span className="text-[10px] text-muted-foreground">
                {preview.package_type} {preview.package} {preview.version}
              </span>
            </div>
            <p className="text-[11px] text-muted-foreground">{preview.description}</p>
            {preview.warnings.length > 0 && (
              <ul className="space-y-0.5 text-[11px] text-amber-400">
                {preview.warnings.map((w) => (
                  <li key={w} className="flex items-start gap-1">
                    <AlertTriangle className="mt-0.5 h-3 w-3 shrink-0" />
                    <span>{w}</span>
                  </li>
                ))}
              </ul>
            )}
            <details>
              <summary className="cursor-pointer text-[11px] text-blue-400">Generated amoeba.yaml</summary>
              <pre className="mt-2 max-h-64 overflow-auto whitespace-pre rounded bg-background/60 p-2 font-mono text-[10px] text-muted-foreground">
                {preview.manifest}
              </pre>
            </details>
          </div>

          <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
            <div>
              <label className="block font-medium text-foreground mb-1">
                Service Name <span className="text-red-400">*</span>
              </label>
              <input
                type="text"
                value={name}
                onChange={(e) => {
                  setName(e.target.value);
                  setReplace(false);
                }}
                className={inputClass}
                required
              />
              <p className="mt-1 text-[10px] text-muted-foreground">MCP at /v1/{name || '<name>'}/mcp</p>
            </div>
            <div className="flex items-center pt-5">
              <label className="flex items-center gap-2 cursor-pointer">
                <input
                  type="checkbox"
                  checked={isPublic}
                  onChange={(e) => setIsPublic(e.target.checked)}
                  className="rounded border-input text-primary focus:ring-ring h-4 w-4 bg-background"
                />
                <span className="font-medium text-foreground">Public API (No JWT Required)</span>
              </label>
            </div>
          </div>

          {existing && (
            <NameConflict
              name={existing.name}
              existing={existing}
              sameApp={sameApp}
              from={describeSource(existing.source)}
              replace={replace}
              suggestion={freeName(name.trim(), services.map((s) => s.name))}
              onReplace={() => setReplace(true)}
              onRename={(n) => {
                setName(n);
                setReplace(false);
              }}
            />
          )}

          {(Object.keys(preview.env).length > 0 || Object.keys(preview.secrets).length > 0) && (
            <div className="space-y-3 pt-2 border-t border-border">
              <span className="font-medium text-foreground">Settings this server needs</span>
              {Object.entries(preview.secrets).map(([key, field]) => (
                <div key={key}>
                  <label className="block font-mono text-foreground mb-1">
                    {key} {field.required && <span className="text-red-400">*</span>}
                    <span className="ml-1 font-sans text-[10px] text-muted-foreground">secret</span>
                  </label>
                  <input
                    type="password"
                    value={secrets[key] ?? ''}
                    onChange={(e) => setSecrets({ ...secrets, [key]: e.target.value })}
                    autoComplete="off"
                    className={inputClass}
                  />
                  {field.description && <p className="mt-1 text-[10px] text-muted-foreground">{field.description}</p>}
                </div>
              ))}
              {Object.entries(preview.env).map(([key, field]) => (
                <div key={key}>
                  <label className="block font-mono text-foreground mb-1">
                    {key} {field.required && <span className="text-red-400">*</span>}
                  </label>
                  {field.options ? (
                    <select
                      value={env[key] ?? ''}
                      onChange={(e) => setEnv({ ...env, [key]: e.target.value })}
                      className={inputClass}
                    >
                      {!field.required && <option value="">{field.default ? `default (${field.default})` : 'not set'}</option>}
                      {field.options.map((o) => (
                        <option key={o} value={o}>
                          {o}
                        </option>
                      ))}
                    </select>
                  ) : (
                    <input
                      type="text"
                      value={env[key] ?? ''}
                      onChange={(e) => setEnv({ ...env, [key]: e.target.value })}
                      placeholder={field.default ? 'default' : ''}
                      className={inputClass}
                    />
                  )}
                  {field.description && <p className="mt-1 text-[10px] text-muted-foreground">{field.description}</p>}
                </div>
              ))}
            </div>
          )}
        </>
      )}

      {error && (
        <div className="rounded-lg bg-destructive/10 border border-destructive/20 p-3 text-xs text-destructive-foreground">
          {error}
        </div>
      )}

      <div className="flex items-center justify-end gap-2 pt-4 border-t border-border">
        <button
          type="button"
          onClick={onCancel}
          className="rounded-md px-3.5 py-2 text-xs font-medium text-muted-foreground hover:text-foreground hover:bg-secondary transition-colors"
        >
          Cancel
        </button>
        <button
          type="button"
          onClick={install}
          disabled={!preview || busy !== null}
          className="inline-flex items-center gap-1.5 rounded-md bg-primary px-4 py-2 text-xs font-semibold text-primary-foreground shadow-xs hover:bg-primary/90 transition-colors disabled:opacity-50"
        >
          <Rocket className="h-3.5 w-3.5" />
          <span>
            {busy === 'install'
              ? 'Deploying...'
              : existing && sameApp
                ? `Upgrade ${existing.name}`
                : existing && replace
                  ? `Replace ${existing.name}`
                  : 'Deploy to Amoeba'}
          </span>
        </button>
      </div>
    </div>
  );
};
