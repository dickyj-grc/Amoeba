// Turn conformance results into a Markdown summary (for $GITHUB_STEP_SUMMARY).
//
//   node scripts/conformance/summarize.mjs <out-dir> [baseline-<revision>.yml ...]
//
// Reads <out-dir>/<revision>/<endpoint>/server-<scenario>-<time>/checks.json
// as written by suite.sh. A scenario fails when any of its checks fails.
// Scenarios a revision does not score are counted apart. Each baseline
// applies to the revision in its file name.
import { readdirSync, readFileSync, existsSync } from "node:fs";
import { join } from "node:path";

const [out, ...baselineFiles] = process.argv.slice(2);
if (!out) {
  console.error("usage: summarize.mjs <out-dir> [baseline-<revision>.yml ...]");
  process.exit(2);
}

// Each baseline's `server:` entries by revision, enough YAML for our own files.
const baselines = new Map();
for (const file of baselineFiles) {
  const revision = file.match(/(\d{4}-\d{2}-\d{2})\.ya?ml$/)?.[1];
  if (!revision || !existsSync(file)) continue;
  const scenarios = readFileSync(file, "utf8")
    .split("\n")
    .map((l) => l.match(/^\s*-\s*([^\s#]+)/)?.[1])
    .filter(Boolean)
    .map((e) => e.split(":")[0]);
  baselines.set(revision, new Set(scenarios));
}

// "Run and reported, but never scored" section of `list --requirements`.
function unscored(dir) {
  const file = join(dir, "scenarios.txt");
  if (!existsSync(file)) return new Set();
  const text = readFileSync(file, "utf8");
  const tail = text.split("never scored")[1] ?? "";
  return new Set([...tail.matchAll(/-\s+(\S+)\s+\[server\]/g)].map((m) => m[1]));
}

function scenarios(dir) {
  const results = [];
  for (const entry of readdirSync(dir)) {
    const file = join(dir, entry, "checks.json");
    if (!existsSync(file)) continue;
    const name = entry.replace(/^server-/, "").replace(/-\d{4}-\d{2}-\d{2}T.*$/, "");
    const checks = JSON.parse(readFileSync(file, "utf8"));
    const failed = checks.filter((c) => c.status === "FAILURE");
    results.push({
      name,
      passed: checks.filter((c) => c.status === "SUCCESS").length,
      failed: failed.length,
      firstError: failed[0]?.errorMessage ?? "",
    });
  }
  return results.sort((a, b) => a.name.localeCompare(b.name));
}

const lines = ["## MCP conformance", ""];
const revisions = existsSync(out) ? readdirSync(out).filter((r) => /^\d{4}-\d{2}-\d{2}$/.test(r)).sort() : [];
if (revisions.length === 0) lines.push("No results found.");

for (const revision of revisions) {
  const revDir = join(out, revision);
  const notScored = unscored(revDir);
  const expected = baselines.get(revision) ?? new Set();
  const useBaseline = expected.size > 0;
  lines.push(`### Spec ${revision}`, "");
  lines.push(
    "| Endpoint | Result | Scenarios passed | Scenarios failed" +
      (useBaseline ? " (expected)" : "") +
      " | Checks passed / failed | Not scored (failing) |",
  );
  lines.push("|---|---|---|---|---|---|");
  const details = [];
  for (const endpoint of ["mcp", "mcp-hub"]) {
    const dir = join(revDir, endpoint);
    if (!existsSync(dir)) continue;
    const all = scenarios(dir);
    const scored = all.filter((s) => !notScored.has(s.name));
    const extra = all.filter((s) => notScored.has(s.name));
    const failing = scored.filter((s) => s.failed > 0);
    const unexpected = failing.filter((s) => !expected.has(s.name));
    const exitFile = join(revDir, `${endpoint}.exit`);
    const exit = existsSync(exitFile) ? readFileSync(exitFile, "utf8").trim() : "?";
    const checksPassed = scored.reduce((n, s) => n + s.passed, 0);
    const checksFailed = scored.reduce((n, s) => n + s.failed, 0);
    const failedCell = useBaseline
      ? `${failing.length} (${failing.length - unexpected.length})`
      : `${failing.length}`;
    lines.push(
      `| \`/${endpoint.replace("-", "/")}\` | ${exit === "0" ? "pass" : "FAIL"} | ` +
        `${scored.length - failing.length} / ${scored.length} | ${failedCell} | ` +
        `${checksPassed} / ${checksFailed} | ${extra.length} (${extra.filter((s) => s.failed > 0).length}) |`,
    );
    const shown = useBaseline ? unexpected : failing;
    if (shown.length) {
      details.push(
        `<details><summary>/${endpoint.replace("-", "/")}: ${shown.length} ` +
          `${useBaseline ? "unexpected " : ""}failing scenarios</summary>`,
        "",
        ...shown.map((s) => `- \`${s.name}\`: ${s.firstError.replace(/\n/g, " ").slice(0, 200)}`),
        "",
        "</details>",
        "",
      );
    }
  }
  lines.push("", ...details);
}

console.log(lines.join("\n"));
