import { useState } from 'react';
import { X } from 'lucide-react';
import { api } from '../api/client';
import { CatalogDiagnostic, CatalogResource } from '../types/amoeba';
import { describeDiagnostic } from '../lib/catalogEdits';

const field = 'w-full rounded-md border border-input bg-background px-3 py-2 text-xs text-foreground focus:outline-none focus:ring-1 focus:ring-primary';
const button = 'rounded-md border border-border bg-secondary px-3 py-2 text-xs font-medium enabled:hover:bg-secondary/70 disabled:opacity-50';

type Template = 'odoo-json2' | 'openapi' | 'query';

export function ExternalCatalogModal({ onClose, onConnected }: { onClose: () => void; onConnected: (name: string) => void }) {
  const [template, setTemplate] = useState<Template>('odoo-json2');
  const [name, setName] = useState('');
  const [url, setUrl] = useState('');
  const [path, setPath] = useState('/openapi.json');
  const [query, setQuery] = useState('');
  const [credentials, setCredentials] = useState([{ role: 'admin', value: '' }]);
  const [fixture, setFixture] = useState('');
  const [preview, setPreview] = useState<CatalogResource[]>();
  const [invalid, setInvalid] = useState<CatalogDiagnostic[]>([]);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);

  function querySource() {
    const source = JSON.parse(query);
    if (source?.source !== 'query') throw new Error('A Custom source must set "source": "query".');
    return source;
  }

  function report(error: unknown) {
    setError(error instanceof Error ? error.message : 'Access Catalog request failed');
  }

  async function previewDraft() {
    setBusy(true);
    setError('');
    setPreview(undefined);
    try {
      const source = template === 'odoo-json2' ? (await api.odooCatalogTemplate()).catalog
        : template === 'openapi' ? { source: 'openapi', path } : querySource();
      const result = await api.previewCatalog(source, JSON.parse(fixture));
      setPreview(result.resources);
      setInvalid(result.invalid ?? []);
    } catch (error) {
      report(error);
    } finally {
      setBusy(false);
    }
  }

  async function connect() {
    setBusy(true);
    setError('');
    try {
      if (new URL(url).protocol !== 'https:') throw new Error('Use an HTTPS base URL.');
      const chosen = credentials.filter(entry => entry.value.trim());
      if (chosen.some(entry => !entry.role.trim())) throw new Error('Every key needs a role.');
      if (template === 'odoo-json2' && !chosen.some(entry => entry.role.trim() === 'admin')) {
        throw new Error('Odoo catalog discovery needs a key for the admin role.');
      }
      const mappings = chosen.map((entry, index) => ({role:entry.role.trim(), secret:`CATALOG_${index + 1}`}));
      await api.connectExternal({
        name: name.trim(),
        external: {url: url.trim(), credentials: mappings},
        secrets: Object.fromEntries(mappings.map((mapping, index) => [mapping.secret, chosen[index].value.trim()])),
        ...(template === 'odoo-json2' ? {template} : {
          catalog: template === 'openapi' ? {source:'openapi',path} : querySource(),
        }),
      });
      onConnected(name.trim());
    } catch (error) {
      report(error);
    } finally {
      setBusy(false);
    }
  }

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-background/80 p-4 backdrop-blur-sm">
      <section className="max-h-full w-full max-w-2xl space-y-4 overflow-auto rounded-xl border border-border bg-card p-6 shadow-2xl [color-scheme:dark]" aria-label="Connect existing service">
        <header className="flex items-center justify-between border-b border-border pb-3">
          <div>
            <h2 className="text-base font-semibold">Connect existing service</h2>
            <p className="text-xs text-muted-foreground">Add an HTTPS API without deploying a workload.</p>
          </div>
          <button type="button" aria-label="Close" onClick={onClose} className={button}><X className="h-4 w-4" /></button>
        </header>
        <fieldset disabled={busy} className="space-y-4 text-xs">
          <label className="block space-y-1"><span>Template</span>
            <select value={template} onChange={event => { setTemplate(event.target.value as Template); setPreview(undefined); }} className={field}>
              <option value="odoo-json2">Odoo 19 JSON-2</option>
              <option value="openapi">OpenAPI 3</option>
              <option value="query">Custom query</option>
            </select>
          </label>
          <div className="grid gap-3 sm:grid-cols-2">
            <label className="block space-y-1"><span>Service name</span>
              <input value={name} onChange={event => setName(event.target.value)} placeholder="odoo" className={field} />
            </label>
            <label className="block space-y-1"><span>HTTPS base URL</span>
              <input type="url" value={url} onChange={event => setUrl(event.target.value)} placeholder="https://api.example.com" className={field} />
            </label>
          </div>
          {template === 'openapi' && <label className="block space-y-1"><span>OpenAPI document path</span>
            <input value={path} onChange={event => setPath(event.target.value)} className={field} />
          </label>}
          {template === 'query' && <label className="block space-y-1"><span>Query catalog JSON</span>
            <textarea value={query} onChange={event => setQuery(event.target.value)} rows={5} className={`${field} font-mono`} />
          </label>}
          <div className="space-y-2">
            <h3 className="font-semibold">Upstream keys by role</h3>
            <p className="text-muted-foreground">First matching role wins. The gateway stores keys as service secrets.</p>
            {credentials.map((entry, index) => (
              <div className="grid grid-cols-2 gap-3" key={index}>
                <input aria-label={`Role ${index + 1}`} className={field} placeholder="Role" value={entry.role}
                  onChange={event => setCredentials(items => items.map((item, i) => i === index ? {...item, role:event.target.value} : item))} />
                <input aria-label={`Key ${index + 1}`} className={field} type="password" autoComplete="off" placeholder="API key" value={entry.value}
                  onChange={event => setCredentials(items => items.map((item, i) => i === index ? {...item, value:event.target.value} : item))} />
              </div>
            ))}
            <button type="button" className={button} onClick={() => setCredentials([...credentials, {role:'', value:''}])}>Add role key</button>
          </div>
          <details className="rounded-md border border-border p-3">
            <summary className="cursor-pointer font-semibold">Preview with sample JSON</summary>
            <label className="mt-2 block space-y-1"><span>Sample upstream response</span>
              <textarea value={fixture} onChange={event => setFixture(event.target.value)} rows={4} className={`${field} font-mono`} />
            </label>
            <button type="button" className={`${button} mt-2`} disabled={!fixture.trim()} onClick={previewDraft}>Preview</button>
            {preview && <ul className="mt-2 max-h-32 overflow-auto text-muted-foreground">
              {preview.map(resource => <li key={resource.id}>{resource.label}: {resource.actions.map(action => action.id).join(', ')}</li>)}
              {!preview.length && <li>No resources returned.</li>}
              {invalid.map(item => <li key={`${item.resource}/${item.action}`} className="text-amber-400">{describeDiagnostic(item)}</li>)}
            </ul>}
          </details>
          {error && <p role="alert" className="text-red-400">{error}</p>}
          <div className="flex justify-end">
            <button type="button" disabled={!name.trim() || !url.trim()} onClick={connect}
              className="rounded-md bg-primary px-4 py-2 font-semibold text-primary-foreground enabled:hover:bg-primary/90 disabled:opacity-50">
              Connect service
            </button>
          </div>
        </fieldset>
      </section>
    </div>
  );
}
