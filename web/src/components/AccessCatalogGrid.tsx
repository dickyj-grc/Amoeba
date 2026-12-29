import { useState } from 'react';
import { ChevronDown, Search } from 'lucide-react';
import { api } from '../api/client';
import { CatalogDiagnostic, CatalogGrant, CatalogResource } from '../types/amoeba';
import {
  CatalogRow as Row, MAX_CATALOG_EDITS, catalogRows, catalogSaveBlock, clearShown, copyRole, describeDiagnostic,
  grantedRoles, refusal, selectShown, summarizeEdits, toggleGrant,
} from '../lib/catalogEdits';

const inputClass =
  'w-full min-w-0 rounded-md border border-input bg-background px-3 py-2 text-xs text-foreground placeholder:text-muted-foreground focus:outline-hidden focus:ring-1 focus:ring-primary disabled:cursor-not-allowed disabled:opacity-60';
const buttonClass =
  'rounded-md border border-border bg-secondary px-3 py-1.5 font-medium text-secondary-foreground transition-colors enabled:hover:bg-secondary/70 focus-visible:outline-solid focus-visible:outline-2 focus-visible:outline-primary disabled:cursor-not-allowed disabled:text-muted-foreground';

export function AccessCatalogGrid({ name, resources, invalid = [], permissions, knownRoles, disabled, mcpReview, onSaved }: {
  name: string;
  resources: CatalogResource[];
  invalid?: CatalogDiagnostic[];
  permissions: Record<string, string[]>;
  knownRoles: string[];
  disabled: boolean;
  mcpReview?: string;
  onSaved: () => void;
}) {
  const [role, setRole] = useState('');
  const [copyFrom, setCopyFrom] = useState('');
  const [search, setSearch] = useState('');
  const [edits, setEdits] = useState(new Map<string, CatalogGrant>());
  const [custom, setCustom] = useState<Row[]>([]);
  const [operation, setOperation] = useState('');
  const [path, setPath] = useState('');
  const [method, setMethod] = useState('GET');
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState('');
  const [approval, setApproval] = useState('');
  const rows = catalogRows(resources, invalid, permissions, custom);
  const roles = [...new Set([...knownRoles, ...Object.values(permissions).flat(), `mcp:${name}`])].sort();
  const selectedRole = role.trim();
  const visible = rows.filter(({label, action}) =>
    [label, action.id, action.operation, action.match?.path].some(value => value?.toLowerCase().includes(search.toLowerCase())));

  const saveBlock = catalogSaveBlock(edits.size);
  const summary = summarizeEdits(edits);
  // Roles with a grant on this service, saved or pending, that can be copied.
  const sources = [...new Set(rows.flatMap(row => grantedRoles(edits, permissions, row.action.operation)))]
    .filter(item => item !== selectedRole).sort();
  const source = sources.includes(copyFrom) ? copyFrom : '';
  function toggle(row: Row) {
    setEdits(previous => toggleGrant(previous, row, selectedRole, permissions, invalid));
  }

  function addCustom() {
    const op = operation.trim();
    if (!op || rows.some(row => row.action.operation === op)) return;
    const match = path.trim() ? {path: path.trim(), methods: [method]} : undefined;
    setCustom([...custom, {label: 'Custom', action: {id: op, operation: op, kind: 'other', match}}]);
    setSearch('');
    setOperation('');
    setPath('');
  }

  async function save() {
    setSaving(true);
    setError('');
    try {
      await api.saveCatalogGrants(name, [...edits.values()]);
      onSaved();
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Could not save access');
    } finally {
      setSaving(false);
    }
  }

  async function approveTools() {
    if (!mcpReview) return;
    setSaving(true);
    setError('');
    setApproval('');
    try {
      const tools = await api.approveTools(name, mcpReview);
      setApproval(`${tools.approved.length} catalog tool definitions approved. Role grants still apply.`);
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Could not approve catalog tools');
    } finally {
      setSaving(false);
    }
  }

  return (
    <fieldset disabled={disabled || saving} className="min-w-0 space-y-4 border-b border-border pb-5 text-xs">
      <legend className="mb-1.5 text-sm font-semibold text-foreground">Access Catalog</legend>
      <p className="leading-relaxed text-muted-foreground">
        Review the app’s suggestions and choose what a role can call. Changes apply when you save access; the app still checks its own permissions.
      </p>
      {disabled && (
        <p className="rounded-md border border-amber-500/20 bg-amber-500/10 px-3 py-2 text-amber-400">
          Make this service private before editing access.
        </p>
      )}
      <div className="grid gap-3 sm:grid-cols-2">
        <label className="block space-y-1.5 font-medium text-foreground">
          <span>Role or token role</span>
          <input aria-label="Role or token role" list="access-catalog-roles" value={role}
            placeholder="Choose or enter a role" onChange={event => setRole(event.target.value)}
            className={`${inputClass} font-mono font-normal scheme-dark`} />
        </label>
        <datalist id="access-catalog-roles">
          {roles.map(item => <option key={item} value={item} />)}
        </datalist>
        <label className="block space-y-1.5 font-medium text-foreground">
          <span>Search catalog</span>
          <span className="relative block">
            <Search aria-hidden="true" className="pointer-events-none absolute left-3 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-muted-foreground" />
            <input aria-label="Search catalog" placeholder="Resource, action, or path" value={search}
              onChange={event => setSearch(event.target.value)} className={`${inputClass} pl-9 font-normal`} />
          </span>
        </label>
      </div>
      <div className="space-y-2">
        <div className="flex flex-wrap items-center gap-2">
          <button type="button" disabled={!selectedRole || !visible.some(row => !row.existing && !refusal(invalid, row))}
            onClick={() => setEdits(previous => selectShown(previous, visible, selectedRole, permissions, invalid))}
            className={buttonClass}>
            Select all shown
          </button>
          <button type="button" disabled={!selectedRole || !visible.length}
            onClick={() => setEdits(previous => clearShown(previous, visible, selectedRole, permissions, invalid))}
            className={buttonClass}>
            Clear all shown
          </button>
          <div className="flex min-w-0 items-center gap-2 sm:ml-auto">
            <select aria-label="Copy from role" value={source} disabled={!selectedRole || !sources.length}
              onChange={event => setCopyFrom(event.target.value)} className={`${inputClass} scheme-dark sm:w-44`}>
              <option value="">Copy from role…</option>
              {sources.map(item => <option key={item} value={item}>{item}</option>)}
            </select>
            <button type="button" disabled={!selectedRole || !source}
              onClick={() => setEdits(previous => copyRole(previous, rows, source, selectedRole, permissions, invalid))}
              className={buttonClass}>
              Copy
            </button>
          </div>
        </div>
        {visible.some(row => row.existing) && (
          <p className="text-muted-foreground">
            Select all shown skips “Existing access” rows; tick those one by one. Clear all shown includes them.
          </p>
        )}
        <p className="text-muted-foreground">
          Copy adds the role’s grants on this service only, also those your search hides. Upstream credentials are not copied. Nothing is saved until you click Save access.
        </p>
      </div>
      <div className="max-h-56 overflow-auto rounded-md border border-border bg-background">
        <table className="w-full table-fixed text-left">
          <thead className="sticky top-0 z-10 bg-secondary text-muted-foreground">
            <tr>
              <th scope="col" className="w-[27%] px-3 py-2.5 font-semibold">Resource</th>
              <th scope="col" className="px-3 py-2.5 font-semibold">Action</th>
              <th scope="col" className="w-16 px-3 py-2.5 text-center font-semibold">Grant</th>
            </tr>
          </thead>
          <tbody className="divide-y divide-border">
            {visible.map(({resource, label, action}) => {
              const selected = grantedRoles(edits, permissions, action.operation);
              const matcher = action.match;
              // Suggestions the gateway refuses: shown with the reason, never selectable.
              const problem = refusal(invalid, {resource, label, action});
              return (
                <tr key={JSON.stringify([resource, action.id])} className="hover:bg-secondary/30">
                  <td className="wrap-break-word px-3 py-2.5 align-top font-medium text-foreground">{label}</td>
                  <td className="space-y-1 wrap-break-word px-3 py-2.5 align-top">
                    <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
                      <span className="font-medium text-foreground">{action.id}</span>
                      <span className="rounded border border-border bg-secondary/60 px-1.5 py-0.5 text-[10px] capitalize text-muted-foreground">
                        {action.kind}
                      </span>
                    </div>
                    <span className="block font-mono text-[11px] text-muted-foreground">{action.operation}</span>
                    {matcher && <span className="block font-mono text-[11px] text-muted-foreground">{matcher.methods.join(', ') || 'Any method'} {matcher.path}</span>}
                    {problem && <span role="note" className="block text-[11px] text-amber-400">{describeDiagnostic(problem)}</span>}
                    {mcpReview && matcher && (action.description || action.input) && (
                      <details className="text-muted-foreground">
                        <summary className="cursor-pointer">Tool description and schema</summary>
                        {action.description && <p>{action.description}</p>}
                        {action.input && <pre className="max-h-24 overflow-auto">{JSON.stringify(action.input, null, 2)}</pre>}
                      </details>
                    )}
                  </td>
                  <td className="px-3 py-2.5 text-center align-middle">
                    {problem ? <span className="text-[11px] text-muted-foreground">Unavailable</span> :
                    <input type="checkbox" aria-label={`Grant ${action.operation}`} disabled={!selectedRole}
                      className="h-4 w-4 cursor-pointer align-middle accent-primary scheme-dark focus-visible:outline-solid focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-primary disabled:cursor-not-allowed disabled:opacity-50"
                      checked={selected.includes(selectedRole)} onChange={() => toggle({resource, label, action})} />}
                  </td>
                </tr>
              );
            })}
            {!visible.length && (
              <tr><td colSpan={3} className="px-3 py-5 text-center text-muted-foreground">No matching actions.</td></tr>
            )}
          </tbody>
        </table>
      </div>
      <details className="group rounded-md border border-border bg-secondary/20">
        <summary className="flex cursor-pointer list-none items-center justify-between rounded-md px-3 py-2.5 font-medium text-foreground hover:bg-secondary/50 focus-visible:outline-solid focus-visible:outline-2 focus-visible:outline-primary [&::-webkit-details-marker]:hidden">
          Add custom action
          <ChevronDown aria-hidden="true" className="h-4 w-4 text-muted-foreground transition-transform group-open:rotate-180" />
        </summary>
        <div className="grid gap-3 border-t border-border p-3 sm:grid-cols-[minmax(0,1fr)_minmax(0,1fr)_5rem]">
          <label className="block space-y-1.5 font-medium">
            <span>Operation</span>
            <input aria-label="Custom operation" placeholder="Operation name" value={operation}
              onChange={event => setOperation(event.target.value)} className={`${inputClass} font-mono font-normal`} />
          </label>
          <label className="block space-y-1.5 font-medium">
            <span>Path <span className="font-normal text-muted-foreground">(optional for existing operations)</span></span>
            <input aria-label="Custom path" placeholder="e.g. books/{id}" value={path}
              onChange={event => setPath(event.target.value)} className={`${inputClass} font-mono font-normal`} />
          </label>
          <label className="block space-y-1.5 font-medium">
            <span>Method</span>
            <select aria-label="Custom method" value={method}
              onChange={event => setMethod(event.target.value)} className={`${inputClass} scheme-dark`}>
              {['GET', 'POST', 'PUT', 'PATCH', 'DELETE', 'HEAD'].map(item => <option key={item}>{item}</option>)}
            </select>
          </label>
          <div className="sm:col-span-3 sm:text-right">
            <button type="button" onClick={addCustom}
              disabled={!operation.trim() || rows.some(row => row.action.operation === operation.trim())}
              className="rounded-md border border-border bg-secondary px-3 py-1.5 font-medium text-secondary-foreground transition-colors enabled:hover:bg-secondary/70 focus-visible:outline-solid focus-visible:outline-2 focus-visible:outline-primary disabled:cursor-not-allowed disabled:text-muted-foreground">
              Add action
            </button>
          </div>
        </div>
      </details>
      {error && <p role="alert" className="rounded-md border border-destructive/20 bg-destructive/10 px-3 py-2 text-destructive-foreground">{error}</p>}
      {mcpReview && <div className="flex flex-wrap items-center gap-2">
        <button type="button" onClick={approveTools}
          className="rounded-md border border-border bg-secondary px-3 py-1.5 font-medium text-secondary-foreground enabled:hover:bg-secondary/70 disabled:opacity-50">
          Approve MCP tool definitions
        </button>
        {approval && <p role="status" className="text-muted-foreground">{approval}</p>}
      </div>}
      <div className="flex flex-wrap items-center justify-between gap-2">
        <p className="text-muted-foreground">
          {selectedRole ? <>Editing grants for <span className="font-mono text-foreground">{selectedRole}</span>.</>
            : 'Choose a role to enable grants.'}
        </p>
        {summary.length > 0 && (
          <div aria-label="Pending changes" role="status" className="w-full space-y-0.5 font-mono text-foreground">
            {summary.map(line => <p key={line}>{line}</p>)}
          </div>
        )}
        {edits.size > MAX_CATALOG_EDITS && <p role="alert" className="w-full text-amber-400">{saveBlock}</p>}
        <button type="button" disabled={saveBlock !== null} onClick={save}
          className="rounded-md border border-transparent bg-primary px-4 py-2 font-semibold text-primary-foreground transition-colors enabled:hover:bg-primary/90 focus-visible:outline-solid focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-primary disabled:cursor-not-allowed disabled:border-border disabled:bg-secondary disabled:text-muted-foreground">
          {saving ? 'Saving access…' : `Save access${edits.size ? ` (${edits.size})` : ''}`}
        </button>
      </div>
    </fieldset>
  );
}
