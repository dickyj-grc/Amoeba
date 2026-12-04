#!/usr/bin/env bash
# Run the official MCP conformance suite against Amoeba's two MCP endpoints
# for one spec revision. Exits non-zero if either endpoint fails a scored
# scenario that the baseline does not expect.
#
#   scripts/conformance/suite.sh <revision> <proxy-origin> <out-dir> [baseline.yml]
#
# <proxy-origin> is the auth proxy (auth-proxy.mjs) in front of the gateway,
# e.g. http://127.0.0.1:18065. Results land in <out-dir>/<revision>/.
set -uo pipefail

revision=${1:?usage: suite.sh <revision> <proxy-origin> <out-dir> [baseline.yml]}
origin=${2:?usage: suite.sh <revision> <proxy-origin> <out-dir> [baseline.yml]}
out=${3:?usage: suite.sh <revision> <proxy-origin> <out-dir> [baseline.yml]}
baseline=${4:-}
version=${CONFORMANCE_VERSION:-0.2.0-alpha.12}
suite=(npx --yes "@modelcontextprotocol/conformance@$version")

dir="$out/$revision"
rm -rf "$dir"
mkdir -p "$dir"
# Which scenarios this revision scores; the summary reads it.
"${suite[@]}" list --server --requirements "$revision" > "$dir/scenarios.txt"

status=0
for endpoint in mcp mcp/hub; do
  name=${endpoint//\//-}
  args=(server --url "$origin/$endpoint" --requirements "$revision" -o "$dir/$name")
  [ -n "$baseline" ] && args+=(--expected-failures "$baseline")
  echo "::group::$revision /$endpoint"
  "${suite[@]}" "${args[@]}" 2>&1 | tee "$dir/$name.log"
  code=${PIPESTATUS[0]}
  echo "::endgroup::"
  echo "$code" > "$dir/$name.exit"
  [ "$code" -ne 0 ] && status=1
done
exit $status
