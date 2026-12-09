"""Runs a build-VM script on a fake filesystem, without touching the host.

The command runs inside a user and mount namespace (`unshare -rm`). Each path
in `binds` is bind-mounted there from the same path under `<tmp>/fs`, and each
is checked to be the test's copy before the command starts. `<tmp>/bin` comes
first on PATH, for stubs. Unprivileged namespaces are not allowed everywhere
(some CI runners; Ubuntu with AppArmor's userns restriction): use
`namespaces_work()` to skip there.
"""

from __future__ import annotations

import shutil
import subprocess
import sys
import unittest
from pathlib import Path

# Exit codes of the wrapper below, before it runs the command.
NOT_BOUND = 97
NO_TARGET = 98

WRAPPER = r"""
set -eu
t=$1; shift
for rel in $BINDS; do
  [ -e "/$rel" ] || { echo "sandbox: /$rel does not exist on this host" >&2; exit 98; }
  mount --bind "$t/fs/$rel" "/$rel"
done
for rel in $BINDS; do
  if [ -d "$t/fs/$rel" ]; then
    [ -e "/$rel/.sandbox" ] || { echo "sandbox: /$rel is not bound" >&2; exit 97; }
  else
    cmp -s "$t/fs/$rel" "/$rel" || { echo "sandbox: /$rel is not bound" >&2; exit 97; }
  fi
done
export PATH="$t/bin:$PATH"
exec bash "$@"
"""


def namespaces_work() -> bool:
    if not sys.platform.startswith("linux") or not shutil.which("unshare"):
        return False
    probe = subprocess.run(["unshare", "-rm", "--propagation", "private", "true"], capture_output=True, timeout=30)
    return probe.returncode == 0


def make_dirs(tmp: Path, dirs: tuple[str, ...]) -> Path:
    """Creates <tmp>/bin and, under <tmp>/fs, each directory to bind with its .sandbox marker."""
    fs = tmp / "fs"
    for rel in dirs:
        (fs / rel).mkdir(parents=True)
        (fs / rel / ".sandbox").write_text("")
    (tmp / "bin").mkdir(exist_ok=True)
    return fs


def stub(tmp: Path, name: str, body: str) -> None:
    """A command in <tmp>/bin; $T in body is <tmp>."""
    path = tmp / "bin" / name
    path.write_text(f'#!/bin/bash\nT="{tmp}"\n{body}')
    path.chmod(0o755)


def run(test: unittest.TestCase, tmp: Path, binds: tuple[str, ...], argv: list[str]) -> subprocess.CompletedProcess:
    """Runs `bash argv...` in the sandbox; skips the test if a bind target is missing on this host."""
    result = subprocess.run(
        ["unshare", "-rm", "--propagation", "private", "bash", "-c", WRAPPER.replace("$BINDS", " ".join(binds)),
         "sandbox", str(tmp), *argv],
        capture_output=True,
        text=True,
        timeout=120,
    )
    if result.returncode == NO_TARGET:
        test.skipTest(result.stderr.strip())
    test.assertNotEqual(result.returncode, NOT_BOUND, result.stderr)
    return result
