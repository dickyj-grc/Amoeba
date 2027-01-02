#!/usr/bin/env bash
# Runs the commands of README.md in order and compares what they print with
# the output shown there. Needs Docker and the tools the README lists, and a
# machine without a quick start.
set -euo pipefail
cd "$(dirname "$0")"
exec python3 ../../../scripts/e2e/recipe.py README.md
