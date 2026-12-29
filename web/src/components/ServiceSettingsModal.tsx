import React, { useEffect, useState } from 'react';
import { Settings, X } from 'lucide-react';
import { api, ApiError } from '../api/client';
import { changedSettings, describeSource, SettingsDraft, toDraft } from '../lib/settings';
import { AppSettings, CatalogDiagnostic, CatalogResource, ServiceItem } from '../types/amoeba';
import { SettingsFields } from './SettingsFields';
import { AccessCatalogGrid } from './AccessCatalogGrid';

/** Changes how an installed app runs. Saved settings are kept when the app
 *  is upgraded. */
export const ServiceSettingsModal: React.FC<{
  service: ServiceItem | null;
  onClose: () => void;
  onSaved: () => void;
}> = ({ service, onClose, onSaved }) => {
  const [draft, setDraft] = useState<SettingsDraft | null>(service?.settings ? toDraft(service.settings) : null);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [catalog, setCatalog] = useState<CatalogResource[] | null>();
  const [catalogError, setCatalogError] = useState<string>();
  const [stored, setStored] = useState<AppSettings>({});
  const [invalid, setInvalid] = useState<CatalogDiagnostic[]>([]);
  const [knownRoles, setKnownRoles] = useState<string[]>([]);
  const [mcpReview, setMcpReview] = useState<string>();
  const [catalogAttempt, setCatalogAttempt] = useState(0);
  const name = service?.name;
  useEffect(() => {
    if (!name) return;
    let current = true;
    setCatalog(undefined);
    setCatalogError(undefined);
    setMcpReview(undefined);
    api.accessCatalog(name).then(async result => {
      // `service` can still hold the grants from before the last Save, so the
      // grid waits for the ones the gateway has now and never falls back.
      if (result.resources) {
        const settings = await api.getApp(name).then(app => app.settings).catch(() => undefined);
        if (!settings) throw new Error('Could not load the current grants, so access cannot be edited yet.');
        if (current) setStored(settings);
      }
      if (!current) return;
      setCatalog(result.resources);
      setInvalid(result.invalid ?? []);
      setMcpReview(result.mcp_review ?? undefined);
      if (result.resources) {
        api.listUsers().then(result => {
          if (current) setKnownRoles(result.users.flatMap(user => user.roles));
        }).catch(() => {});
      }
    }).catch(err => {
      if (!current) return;
      if (err instanceof ApiError && [403, 404].includes(err.status)) setCatalog(null);
      else setCatalogError(err instanceof Error ? err.message : 'Could not load catalog');
    });
    return () => { current = false; };
  }, [name, catalogAttempt]);

  if (!service) return null;
  const base = service.settings ?? {};
  let pending: ReturnType<typeof changedSettings> = {};
  let draftError: string | null = null;
  try {
    pending = draft ? changedSettings(base, draft) : {};
  } catch (err: any) {
    draftError = err.message;
  }
  const restarts = pending.memory !== undefined || pending.cpu_cores !== undefined;
  const nothingChanged = Object.keys(pending).length === 0;

  const save = async () => {
    setSaving(true);
    setError(null);
    try {
      await api.updateSettings(service.name, pending);
      onSaved();
      onClose();
    } catch (err: any) {
      setError(err.message || 'Could not save settings');
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-background/80 p-4 backdrop-blur-xs">
      <div className={`flex max-h-full w-full flex-col overflow-hidden rounded-xl border border-border bg-card p-6 shadow-2xl scheme-dark animate-in fade-in zoom-in-95 duration-200 ${catalog ? 'max-w-2xl' : 'max-w-lg'}`}>
        <div className="flex shrink-0 items-center justify-between border-b border-border pb-4">
          <div className="flex items-center gap-2.5">
            <div className="flex h-9 w-9 items-center justify-center rounded-lg bg-blue-500/10 text-blue-400 border border-blue-500/20">
              <Settings className="h-5 w-5" />
            </div>
            <div>
              <h3 className="text-base font-semibold text-foreground">{service.name} settings</h3>
              <p className="text-xs text-muted-foreground">
                {service.state.phase === 'External' ? 'External API · no Amoeba workload' : `From ${describeSource(service.source)}. Kept when it is upgraded.`}
              </p>
            </div>
          </div>
          <button
            onClick={onClose}
            aria-label="Close settings"
            className="rounded-md p-1.5 text-muted-foreground hover:text-foreground hover:bg-secondary/60 transition-colors"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <div className="-mr-2 min-h-0 overflow-y-auto pr-2">
          <div className="space-y-3 py-4">
            {catalog && <AccessCatalogGrid name={service.name} resources={catalog} invalid={invalid}
              permissions={stored.permissions ?? {}} knownRoles={knownRoles}
              mcpReview={mcpReview}
              disabled={stored.public ?? false} onSaved={() => { onSaved(); onClose(); }} />}
            {catalogError && (
              <div role="alert" className="flex flex-wrap items-center gap-2 text-xs text-red-400">
                <p>Access Catalog: {catalogError}</p>
                <button type="button" onClick={() => setCatalogAttempt(attempt => attempt + 1)}
                  className="rounded-md border border-border bg-secondary px-3 py-1.5 font-medium text-secondary-foreground">
                  Try again
                </button>
              </div>
            )}
            {catalog === undefined && !catalogError && <p className="text-xs">Loading Access Catalog…</p>}
            {service.state.phase === 'External' ? (
              <button type="button" onClick={() => setCatalogAttempt(attempt => attempt + 1)}
                disabled={catalog === undefined && !catalogError}
                className="rounded-md border border-border bg-secondary px-3 py-1.5 text-xs font-medium disabled:opacity-50">
                Test catalog
              </button>
            ) : draft ? (
              <div className="space-y-3">
                {catalog && <h4 className="text-sm font-semibold text-foreground">Runtime settings</h4>}
                <SettingsFields draft={draft} onChange={setDraft} showPermissions={catalog === null} />
              </div>
            ) : (
              <p className="text-xs text-muted-foreground">This gateway did not report the service's settings.</p>
            )}
          </div>

          {(draftError || error) && (
            <div className="mb-3 rounded-lg bg-destructive/10 border border-destructive/20 p-3 text-xs text-destructive-foreground">
              {draftError || error}
            </div>
          )}
          {restarts && !draftError && (
            <p className="mb-3 text-[11px] text-amber-400">
              Changing memory or CPU restarts the app; open connections drop.
            </p>
          )}
        </div>

        <div className="flex shrink-0 items-center justify-end gap-2 border-t border-border pt-4">
          <button
            type="button"
            onClick={onClose}
            className="rounded-md px-3.5 py-2 text-xs font-medium text-muted-foreground hover:text-foreground hover:bg-secondary transition-colors"
          >
            {service.state.phase === 'External' ? 'Close' : 'Cancel'}
          </button>
          {service.state.phase !== 'External' && <button
            type="button"
            onClick={save}
            disabled={saving || nothingChanged || Boolean(draftError)}
            className="rounded-md border border-transparent bg-primary px-4 py-2 text-xs font-semibold text-primary-foreground shadow-xs transition-colors enabled:hover:bg-primary/90 focus-visible:outline-solid focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-primary disabled:cursor-not-allowed disabled:border-border disabled:bg-secondary disabled:text-muted-foreground"
          >
            {saving ? 'Saving...' : 'Save'}
          </button>}
        </div>
      </div>
    </div>
  );
};
