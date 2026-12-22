"""Regression tests for benches/sampler.sh, the memory sampler run.sh uses.

    python3 -m unittest discover -s benches/tests

A fake `docker` on PATH stands in for `docker stats`, so no container is
touched. Each test runs the sampler in its own bash and temporary raw/.
"""

import os
import random
import stat
import subprocess
import tempfile
import textwrap
import time
import unittest
from pathlib import Path

BENCHES = Path(__file__).resolve().parent.parent
SAMPLER = BENCHES / "sampler.sh"

# Writes a marker when it starts and ends, so a test can see a round in flight.
FAKE_DOCKER = """#!/usr/bin/env bash
touch "$FAKE_DIR/started.$$"
sleep "${FAKE_STATS_SECONDS:-0.3}"
printf 'amoeba\\t2MiB / 3.8GiB\\neverything\\t30MiB / 1GiB\\nev01\\t31MiB / 1GiB\\n'
touch "$FAKE_DIR/ended.$$"
"""


class SamplerTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        root = Path(self.tmp.name)
        self.bin, self.raw = root / "bin", root / "raw"
        self.bin.mkdir()
        self.raw.mkdir()
        docker = self.bin / "docker"
        docker.write_text(FAKE_DOCKER)
        docker.chmod(docker.stat().st_mode | stat.S_IXUSR)
        self.env = dict(os.environ, PATH=f"{self.bin}:{os.environ['PATH']}", FAKE_DIR=str(self.bin),
                        RAW=str(self.raw), SAMPLER_SH=str(SAMPLER))

    def tearDown(self):
        self.tmp.cleanup()

    def bash(self, script, **env):
        return subprocess.run(["bash", "-c", textwrap.dedent(script)], env=dict(self.env, **env),
                              capture_output=True, text=True, timeout=60)

    def rounds(self):
        path = self.raw / "rounds.tsv"
        return [l.split("\t") for l in path.read_text().splitlines()] if path.exists() else []

    def mem(self):
        return [l.split("\t") for l in (self.raw / "mem.tsv").read_text().splitlines()]

    # @lat: [[bench-tests#Sampler#Graceful shutdown]]
    def test_stop_waits_for_the_round_in_flight(self):
        r = self.bash("""
            set -euo pipefail
            source "$SAMPLER_SH"
            start_sampler
            # Stop while a round is inside docker stats.
            while ! ls "$FAKE_DIR"/started.* > /dev/null 2>&1; do sleep 0.05; done
            stop_sampler
            echo "pid=$SAMPLER_LAST_PID"
            """, FAKE_STATS_SECONDS="1")
        self.assertEqual(r.returncode, 0, r.stderr)
        rounds = self.rounds()
        self.assertGreaterEqual(len(rounds), 1)
        started = len(list(self.bin.glob("started.*")))
        ended = len(list(self.bin.glob("ended.*")))
        self.assertEqual(started, ended, "stop_sampler returned while docker stats was still running")
        self.assertEqual(len(rounds), started, "every round that ran is recorded")
        pid = r.stdout.strip().split("=")[1]
        self.assertFalse(Path(f"/proc/{pid}").exists(), "sampler process still alive")

    # @lat: [[bench-tests#Sampler#No late writes]]
    def test_nothing_is_written_after_stop_returns(self):
        r = self.bash("""
            set -euo pipefail
            source "$SAMPLER_SH"
            start_sampler
            sleep 0.5
            stop_sampler
            sha256sum "$RAW/mem.tsv" "$RAW/rounds.tsv" > "$RAW/../after-stop"
            sleep 1.5
            sha256sum "$RAW/mem.tsv" "$RAW/rounds.tsv" > "$RAW/../later"
            """, FAKE_STATS_SECONDS="0.6")
        self.assertEqual(r.returncode, 0, r.stderr)
        root = self.raw.parent
        self.assertEqual((root / "after-stop").read_text(), (root / "later").read_text())
        # Every row belongs to a recorded round, and the counts agree.
        rounds = {start: int(rows) for start, _end, _status, rows in self.rounds()}
        per_round = {}
        for start, _name, _usage in self.mem():
            per_round[start] = per_round.get(start, 0) + 1
        self.assertEqual(per_round, rounds)
        self.assertEqual(sorted(p.name for p in self.raw.iterdir()), ["mem.tsv", "rounds.tsv"])

    # @lat: [[bench-tests#Sampler#Round timestamps]]
    def test_round_has_start_and_end_around_docker_stats(self):
        r = self.bash("""
            set -euo pipefail
            source "$SAMPLER_SH"
            sample_round
            """, FAKE_STATS_SECONDS="0.4")
        self.assertEqual(r.returncode, 0, r.stderr)
        [(start, end, status, rows)] = self.rounds()
        self.assertGreaterEqual(float(end) - float(start), 0.4)
        self.assertEqual((status, rows), ("0", "3"))
        self.assertEqual({row[0] for row in self.mem()}, {start})

    # @lat: [[bench-tests#Sampler#Hung docker stats]]
    def test_hung_docker_stats_is_bounded_and_recorded(self):
        began = time.monotonic()
        r = self.bash("""
            set -euo pipefail
            source "$SAMPLER_SH"
            start_sampler
            sleep 0.3
            stop_sampler
            """, FAKE_STATS_SECONDS="30", BENCH_STATS_TIMEOUT="1")
        elapsed = time.monotonic() - began
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertLess(elapsed, 10)
        [(_start, _end, status, rows)] = self.rounds()
        self.assertEqual((status, rows), ("124", "0"))

    # @lat: [[bench-tests#Sampler#Cleanup when not running]]
    def test_stop_without_a_sampler_is_a_no_op(self):
        r = self.bash("""
            set -euo pipefail
            source "$SAMPLER_SH"
            stop_sampler
            start_sampler
            stop_sampler
            stop_sampler
            echo ok
            """)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(r.stdout.strip(), "ok")

    def survivors(self, marker):
        """Processes still running whose command line holds marker."""
        r = subprocess.run(["pgrep", "-f", marker], capture_output=True, text=True)
        return r.stdout.split()

    # @lat: [[bench-tests#Sampler#Docker stats that ignores TERM]]
    def test_docker_stats_ignoring_term_is_killed_with_its_children(self):
        docker = self.bin / "docker"
        # Ignores TERM, and so does its child (ignored signals are inherited).
        marker = f"sleep 41.{random.randrange(10**6):06d}"  # unique: other runs may have their own
        docker.write_text(f"#!/usr/bin/env bash\ntrap '' TERM\n{marker} &\nwait\n")
        r = self.bash("""
            set -euo pipefail
            source "$SAMPLER_SH"
            start_sampler
            sleep 0.3
            stop_sampler
            """, BENCH_STATS_TIMEOUT="1")
        self.assertEqual(r.returncode, 0, r.stderr)
        [(_start, _end, status, rows)] = self.rounds()
        self.assertEqual((status, rows), ("137", "0"))  # timeout -k: TERM, then KILL
        self.assertEqual(self.survivors(marker), [])

    # @lat: [[bench-tests#Sampler#Forced stop]]
    def test_forced_stop_leaves_no_recorded_round_no_child_and_keeps_set_e_caller(self):
        # A `timeout` that ignores its limit and TERM: the round never
        # finishes, so stop_sampler has to kill the sampler and its children.
        fake_timeout = self.bin / "timeout"
        marker = f"sleep 61.{random.randrange(10**6):06d}"
        fake_timeout.write_text(f"#!/usr/bin/env bash\ntrap '' TERM\n{marker} &\nwait\n")
        fake_timeout.chmod(fake_timeout.stat().st_mode | stat.S_IXUSR)
        began = time.monotonic()
        r = self.bash("""
            set -euo pipefail
            source "$SAMPLER_SH"
            start_sampler
            sleep 0.3
            stop_sampler
            echo stopped
            """, BENCH_STATS_TIMEOUT="1")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(r.stdout.strip(), "stopped")
        self.assertIn("did not stop in time", r.stderr)
        self.assertLess(time.monotonic() - began, 20)
        self.assertEqual(self.rounds(), [])
        self.assertEqual((self.raw / "mem.tsv").read_text() if (self.raw / "mem.tsv").exists() else "", "")
        self.assertEqual(self.survivors(marker), [])
        self.assertEqual([p.name for p in self.raw.iterdir() if p.name.startswith(".")], [])


if __name__ == "__main__":
    unittest.main()
