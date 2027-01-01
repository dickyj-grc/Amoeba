#!/usr/bin/env python3
"""Runs a recipe the way its reader does: the README's commands, in order, in
one shell, and compares what they print with the output the README shows.

The README is the test, so the two cannot drift apart:
  - ```bash blocks are run; the one that clones this repository is skipped,
    since the files under test are this checkout's;
  - a ```text block is the exact output of the ```bash block before it;
  - any other block, such as ```sh, is for the reader only;
  - the last ```bash block is the clean-up. It also runs when a step fails,
    and nothing of the recipe may be left after it.

Like a reader's, a run uses the published images. AMOEBA_VERSION picks another
tag of the gateway, as in the quick start. Standard library only; needs Docker
and the tools the README lists.

Usage: recipe.py <README.md>     each recipe's test.sh runs this
"""

from __future__ import annotations

import re
import subprocess
import sys
from pathlib import Path
from typing import NamedTuple

ROOT = Path(__file__).resolve().parent.parent.parent
# The quick start's container name, which a recipe needs for itself.
GATEWAY = "amoeba"
TIMEOUT_SECONDS = 600
CLEAN_UP_SECONDS = 120
MARK = "@@recipe-step "


class Step(NamedTuple):
    title: str
    commands: str
    expected: str | None


def read_steps(readme: str) -> list[Step]:
    steps: list[Step] = []
    title = ""
    follows_step = False
    for match in re.finditer(r"^## ([^\n]+)$|^```(\w*)\n(.*?)^```$", readme, re.M | re.S):
        heading, language, body = match.groups()
        if heading:
            title = heading
            follows_step = False
        elif language == "bash":
            follows_step = "git clone" not in body
            if follows_step:
                steps.append(Step(title, body, None))
        elif language == "text":
            if not follows_step:
                raise SystemExit(f"'{title}': a text block without commands before it")
            steps[-1] = steps[-1]._replace(expected=body)
            follows_step = False
    if len(steps) < 2:
        raise SystemExit("the README needs steps and a clean-up")
    return steps


def script(steps: list[Step]) -> str:
    """One shell for all steps, so variables and functions carry over."""
    *work, clean_up = steps
    parts = [
        "set -euo pipefail",
        "clean_up() {\n" + clean_up.commands + "}",
        # Gateway lines with the first admin's password stay out of CI logs.
        "finish() {\n"
        "  status=$?; trap - EXIT; set +eu\n"
        f"  echo '{MARK}{len(work)}'\n"
        f"  if [ $status -ne 0 ]; then docker logs --tail 40 {GATEWAY} 2>&1 | grep -v password >&2; fi\n"
        "  clean_up; exit $status\n"
        "}",
        "trap finish EXIT",
        "trap 'exit 1' TERM INT",
    ]
    for number, step in enumerate(work):
        parts.append(f"echo '{MARK}{number}'\n{step.commands}")
    return "\n".join(parts)


def docker_names(*args: str) -> set[str]:
    return set(
        subprocess.run(["docker", *args], capture_output=True, text=True, check=True).stdout.split()
    )


def docker_state() -> dict[str, set[str]]:
    return {
        "container": docker_names("ps", "-a", "--format", "{{.Names}}"),
        "volume": docker_names("volume", "ls", "-q"),
        "network": docker_names("network", "ls", "--format", "{{.Name}}"),
    }


def run(commands: str) -> tuple[int, str]:
    process = subprocess.Popen(["bash", "-c", commands], cwd=ROOT, stdout=subprocess.PIPE, text=True)
    try:
        output, _ = process.communicate(timeout=TIMEOUT_SECONDS)
    except subprocess.TimeoutExpired:
        print(f"no end after {TIMEOUT_SECONDS} s; cleaning up", file=sys.stderr)
        process.terminate()
        output, _ = process.communicate(timeout=CLEAN_UP_SECONDS)
    return process.returncode, output


def main() -> int:
    if len(sys.argv) != 2:
        raise SystemExit(__doc__)
    steps = read_steps(Path(sys.argv[1]).read_text(encoding="utf-8"))
    before = docker_state()
    if GATEWAY in before["container"]:
        raise SystemExit(f"a container named '{GATEWAY}' exists; not touching it")

    status, output = run(script(steps))
    printed: dict[int, str] = {}
    for part in output.split(MARK)[1:]:
        number, _, text = part.partition("\n")
        printed[int(number)] = text

    problems = []
    for number, step in enumerate(steps):
        if number not in printed:
            problems.append(f"{step.title}: not reached")
        elif step.expected is not None and printed[number] != step.expected:
            problems.append(f"{step.title}: printed\n{printed[number]}instead of\n{step.expected}")
        else:
            print(f"ok: {step.title}")
    if status:
        problems.append(f"the commands stopped with status {status}, in the last step reached")
    for kind, names in docker_state().items():
        # Amoeba keeps this network for every app with egress.
        left = names - before[kind] - {"amoeba-egress"}
        if left:
            problems.append(f"left after the clean-up: {kind} {', '.join(sorted(left))}")
    for problem in problems:
        print(f"FAILED: {problem}", file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
