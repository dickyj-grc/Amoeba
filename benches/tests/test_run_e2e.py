"""End-to-end tests of benches/run.sh against fakes (benches/tests/fakes.py).

    python3 -m unittest discover -s benches/tests

run.sh, sampler.sh and report.py run unchanged in a temporary copy of the
tree; docker, curl, the client venv and `sleep` are fakes on PATH, so no
container, network or HTTP request is involved. jq must be installed: these
tests fail, not skip, without it.
"""

import hashlib
import json
import os
import shutil
import subprocess
import tempfile
import time
import unittest
from pathlib import Path

BENCHES = Path(__file__).resolve().parent.parent
REPO = BENCHES.parent
FAKES = Path(__file__).resolve().parent / "fakes.py"

# Every name a run may create, for the "nothing of ours is left" check.
OWN_NETWORKS = {"amoeba-net", "amoeba-egress"}


def sha256_tree(root):
    return {str(p.relative_to(root)): hashlib.sha256(p.read_bytes()).hexdigest()
            for p in sorted(root.rglob("*")) if p.is_file()}


def wrapper(path, body):
    path.write_text("#!/bin/sh\n" + body + "\n")
    path.chmod(0o755)


class RunE2E(unittest.TestCase):
    def setUp(self):
        self.jq = shutil.which("jq")
        self.assertIsNotNone(self.jq, "jq is required by run.sh and by these tests")
        self.tmp = tempfile.TemporaryDirectory()
        t = Path(self.tmp.name)
        self.root, self.state, self.out = t / "root", t / "state", t / "out"
        (self.root / "benches").mkdir(parents=True)
        shutil.copy(REPO / "README.md", self.root / "README.md")
        for f in ("run.sh", "sampler.sh", "report.py", "bench.py"):
            shutil.copy(BENCHES / f, self.root / "benches" / f)
        shutil.copytree(BENCHES / "everything", self.root / "benches" / "everything")
        bin_, venv = t / "bin", t / "venv" / "bin"
        bin_.mkdir()
        venv.mkdir(parents=True)
        py = shutil.which("python3")
        for tool in ("docker", "curl"):
            wrapper(bin_ / tool, f'exec "{py}" "{FAKES}" {tool} "$@"')
        wrapper(venv / "python", f'exec "{py}" "{FAKES}" python "$@"')
        wrapper(venv / "pip", f'exec "{py}" "{FAKES}" pip "$@"')
        # Seconds become twentieths; fractions (the sampler's pauses) stay real.
        real_sleep = shutil.which("sleep")
        wrapper(bin_ / "sleep", f'case "$1" in 0*|.*) exec "{real_sleep}" "$1";; esac\n'
                                f'exec "{real_sleep}" "$(awk -v s="$1" \'BEGIN {{printf "%.3f", s / 20}}\')"')
        self.env = dict(
            os.environ, PATH=f"{bin_}:{os.path.dirname(self.jq)}:{os.environ['PATH']}", HOME=str(t),
            FAKE_STATE=str(self.state), BENCH_OUT=str(self.out), BENCH_VENV=str(t / "venv"),
            BENCH_SETTLE="1", BENCH_SAMPLE_PAUSE="0.05", BENCH_COLD_RUNS="2", BENCH_STATS_TIMEOUT="5",
        )
        self.state.mkdir()

    def fresh(self):
        """No Docker state and no results, for the next run in the same test."""
        shutil.rmtree(self.state)
        self.state.mkdir()
        shutil.rmtree(self.out, ignore_errors=True)

    def tearDown(self):
        self.tmp.cleanup()

    def preexisting(self, kind, name, running=False):
        """A resource that was there before the run, made an hour ago."""
        path = self.state / "state.json"
        s = json.loads(path.read_text()) if path.exists() else {"containers": {}, "volumes": {}, "networks": {}, "apps": {}}
        s[kind][name] = {"id": f"old{name}".ljust(64, "0"), "created": time.time() - 3600, "running": running}
        path.write_text(json.dumps(s))

    def run_sh(self, **env):
        return subprocess.run(["bash", str(self.root / "benches" / "run.sh")], env=dict(self.env, **env),
                              capture_output=True, text=True, timeout=240)

    def docker_state(self):
        return json.loads((self.state / "state.json").read_text())

    def docker_calls(self):
        log = self.state / "docker.log"
        return log.read_text().splitlines() if log.exists() else []

    def results(self):
        return json.loads((self.out / "results.json").read_text())

    def assert_nothing_of_ours_left(self, keep=()):
        s = self.docker_state()
        left = {f"{k}:{n}" for k in ("containers", "volumes", "networks") for n in s[k]}
        self.assertEqual(left, set(keep))

    # @lat: [[bench-tests#run.sh end to end#Full run with 21 apps]]
    def test_full_run_wakes_and_counts_all_21_apps(self):
        r = self.run_sh(BENCH_DENSITY="20")
        self.assertEqual(r.returncode, 0, r.stdout[-3000:] + r.stderr[-3000:])
        res = self.results()
        self.assertTrue(res["valid"], res.get("errors"))
        self.assertEqual(res["schema_version"], 2)
        d = res["density"]
        self.assertEqual((d["installed_apps"], d["awake_apps"], d["awake_verified_after_phase"]), (21, 21, 21))
        self.assertEqual(d["awake_mib"], 4 + 21 * 40)
        self.assertEqual(res["sample_quality"]["phases_without_accepted_rounds"], [])
        run = json.loads((self.out / "raw" / "run.json").read_text())
        self.assertEqual(run["schema_version"], 2)
        self.assertEqual(run["latency_calls"], 300)
        # The temporary copy is no git checkout: unknown, not made up.
        self.assertEqual((run["harness_commit"], run["harness_dirty"]), (None, None))
        density = json.loads((self.out / "raw" / "density.json").read_text())
        names = ["everything"] + [f"ev{i:02d}" for i in range(1, 21)]
        self.assertEqual((density["installed"], density["awake_verified"]), (names, names))
        images = json.loads((self.out / "raw" / "images.json").read_text())
        self.assertTrue(images["gateway"]["image_id"].startswith("sha256:"))
        self.assertEqual(len(images["gateway"]["repo_digests"]), 1)
        self.assertEqual(images["everything"]["repo_digests"], [])
        phases = (self.out / "raw" / "phases.tsv").read_text()
        self.assertIn("\tstart\tdensity-awake\tamoeba everything ev01 ", phases)
        md = (self.out / "results.md").read_text()
        self.assertIn("Gateway + 21 apps awake (21 installed)", md)
        self.assertIn("no registry digest (not pulled from a registry)", md)
        self.assert_nothing_of_ours_left()

    # @lat: [[bench-tests#run.sh end to end#Raw files are not rewritten]]
    def test_raw_rounds_are_unchanged_from_report_start_to_the_end(self):
        r = self.run_sh(BENCH_DENSITY="0")
        self.assertEqual(r.returncode, 0, r.stdout[-3000:] + r.stderr[-3000:])
        at_report = json.loads((self.state / "raw-at-report.json").read_text())
        at_end = {f: hashlib.sha256((self.out / "raw" / f).read_bytes()).hexdigest() for f in at_report}
        self.assertEqual(sorted(at_report), ["mem.tsv", "rounds.tsv"])
        self.assertEqual(at_end, at_report)
        self.assertGreater((self.out / "raw" / "rounds.tsv").stat().st_size, 0)

    # @lat: [[bench-tests#run.sh end to end#Earlier results are never reused]]
    def test_existing_results_are_refused_and_left_as_they_are(self):
        r = self.run_sh(BENCH_DENSITY="0")
        self.assertEqual(r.returncode, 0, r.stdout[-3000:] + r.stderr[-3000:])
        before = sha256_tree(self.out)
        calls = len(self.docker_calls())
        r = self.run_sh(BENCH_DENSITY="0", FAKE_PIP_FAIL="1")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("already exists and is not empty", r.stderr)
        self.assertEqual(sha256_tree(self.out), before)  # mem.tsv, results.json and the rest untouched
        self.assertEqual(len(self.docker_calls()), calls)  # refused before docker was used
        # An empty directory is fine.
        self.fresh()
        self.out.mkdir()
        r = self.run_sh(BENCH_DENSITY="0")
        self.assertEqual(r.returncode, 0, r.stdout[-3000:] + r.stderr[-3000:])
        self.assertTrue(self.results()["valid"])

    # @lat: [[bench-tests#run.sh end to end#No density]]
    def test_density_zero_is_a_valid_run(self):
        r = self.run_sh(BENCH_DENSITY="0")
        self.assertEqual(r.returncode, 0, r.stdout[-3000:] + r.stderr[-3000:])
        res = self.results()
        self.assertTrue(res["valid"], res.get("errors"))
        self.assertNotIn("density", res)
        self.assertNotIn("density-awake", (self.out / "raw" / "phases.tsv").read_text())
        self.assert_nothing_of_ours_left()

    # @lat: [[bench-tests#run.sh end to end#Density verification failure]]
    def test_app_asleep_after_the_awake_phase_fails_the_run(self):
        r = self.run_sh(BENCH_DENSITY="20", FAKE_DROP_APP="ev07")
        self.assertNotEqual(r.returncode, 0)
        density = json.loads((self.out / "raw" / "density.json").read_text())
        self.assertEqual(len(density["awake_verified"]), 20)
        self.assertNotIn("ev07", density["awake_verified"])
        res = self.results()
        self.assertFalse(res["valid"])
        self.assertIn("density: not awake after density-awake: ev07", res["errors"])
        self.assertTrue((self.out / "results.md").read_text().startswith("INVALID"))
        self.assert_nothing_of_ours_left()

    # @lat: [[bench-tests#run.sh end to end#Pre-existing resources are refused and kept]]
    def test_preexisting_resources_are_refused_and_kept(self):
        for kind, name in [("containers", "bench-direct"), ("containers", "ev05"),
                           ("networks", "amoeba-app-ev09"), ("containers", "everything"),
                           ("networks", "amoeba-net")]:
            with self.subTest(name=name):
                self.fresh()
                self.preexisting(kind, name)
                r = self.run_sh(BENCH_DENSITY="20")
                self.assertNotEqual(r.returncode, 0)
                self.assertIn(name, r.stderr)
                self.assert_nothing_of_ours_left(keep={f"{kind}:{name}"})
                self.assertFalse([c for c in self.docker_calls() if c.split()[0:1] == ["rm"] or " rm " in f" {c} "])

    # @lat: [[bench-tests#run.sh end to end#Failure before anything is created]]
    def test_failure_before_creation_removes_nothing(self):
        self.preexisting("containers", "other-app", running=True)
        self.preexisting("networks", "amoeba-egress")
        r = self.run_sh(FAKE_PIP_FAIL="1")
        self.assertNotEqual(r.returncode, 0)
        self.assert_nothing_of_ours_left(keep={"containers:other-app", "networks:amoeba-egress"})
        self.assertEqual([c for c in self.docker_calls() if " rm " in f" {c} "], [])

    # @lat: [[bench-tests#run.sh end to end#Failed creation]]
    def test_failed_docker_run_removes_nothing_it_did_not_make(self):
        self.preexisting("containers", "other-app", running=True)
        r = self.run_sh(FAKE_RUN_FAIL="1")
        self.assertNotEqual(r.returncode, 0)
        self.assert_nothing_of_ours_left(keep={"containers:other-app"})
        self.assertEqual([c for c in self.docker_calls() if " rm " in f" {c} "], [])
        # docker run made the container and failed without printing its ID: the label still shows it is ours.
        self.fresh()
        self.preexisting("containers", "other-app", running=True)
        r = self.run_sh(FAKE_RUN_FAIL="created")
        self.assertNotEqual(r.returncode, 0)
        self.assert_nothing_of_ours_left(keep={"containers:other-app"})

    # @lat: [[bench-tests#run.sh end to end#Foreign resources made after the preflight]]
    def test_foreign_resources_made_after_preflight_are_kept(self):
        for kind, name in [("containers", "amoeba"), ("volumes", "amoeba_amoeba-data"), ("containers", "ev05")]:
            with self.subTest(name=name):
                self.fresh()
                r = self.run_sh(BENCH_DENSITY="20", FAKE_FOREIGN=f"{kind}:{name}")
                self.assertNotEqual(r.returncode, 0)
                s = self.docker_state()
                self.assertIn(name, s[kind])
                self.assertEqual(s[kind][name]["labels"], {})  # still theirs, not replaced by ours
                self.assert_nothing_of_ours_left(keep={f"{kind}:{name}"})
                theirs = (name, s[kind][name]["id"])
                self.assertFalse([c for c in self.docker_calls() if " rm " in f" {c} " and c.split()[-1] in theirs])

    # @lat: [[bench-tests#run.sh end to end#Replaced during the run]]
    def test_bench_direct_replaced_during_the_run_is_kept_and_fails_the_run(self):
        r = self.run_sh(BENCH_DENSITY="0", FAKE_REPLACE_DIRECT="1")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("removed or replaced", r.stderr)
        self.assertEqual(self.docker_state()["containers"]["bench-direct"]["labels"], {})
        self.assert_nothing_of_ours_left(keep={"containers:bench-direct"})

    # @lat: [[bench-tests#run.sh end to end#Cleanup failure fails the run]]
    def test_cleanup_failure_is_reported_and_fails_the_run(self):
        for env, left in [({"FAKE_RM_FAIL": "amoeba_amoeba-data"}, {"volumes:amoeba_amoeba-data"}),
                          ({"FAKE_DELETE_FAIL": "everything"}, {"containers:everything",
                                                                "networks:amoeba-app-everything"})]:
            with self.subTest(env=env):
                self.fresh()
                r = self.run_sh(BENCH_DENSITY="0", **env)
                self.assertNotEqual(r.returncode, 0)
                self.assertTrue(self.results()["valid"])  # the measurements were fine; the cleanup was not
                self.assertIn("cleanup left these in place", r.stderr)
                self.assert_nothing_of_ours_left(keep=left)

    # @lat: [[bench-tests#run.sh end to end#BENCH_KEEP leaves Amoeba running]]
    def test_keep_leaves_amoeba_and_removes_only_bench_direct(self):
        r = self.run_sh(BENCH_DENSITY="0", BENCH_KEEP="1")
        self.assertEqual(r.returncode, 0, r.stdout[-3000:] + r.stderr[-3000:])
        self.assert_nothing_of_ours_left(keep={"containers:amoeba", "volumes:amoeba_amoeba-data",
                                               "networks:amoeba-net", "containers:everything",
                                               "networks:amoeba-app-everything"})
        self.assertTrue(self.docker_state()["containers"]["amoeba"]["running"])

    # @lat: [[bench-tests#run.sh end to end#Partial initialization]]
    def test_partial_gateway_start_is_cleaned_up_but_not_what_was_there(self):
        self.preexisting("networks", "amoeba-egress")
        self.preexisting("containers", "other-app", running=True)
        r = self.run_sh(FAKE_COMPOSE_FAIL="1")
        self.assertNotEqual(r.returncode, 0)
        # The gateway container, its volume and amoeba-net were made by this run; amoeba-egress was not.
        self.assert_nothing_of_ours_left(keep={"containers:other-app", "networks:amoeba-egress"})

    # @lat: [[bench-tests#run.sh end to end#Settings are checked first]]
    def test_bad_numeric_settings_fail_before_docker_is_touched(self):
        for var, value in [("BENCH_STATS_TIMEOUT", "1.5"), ("BENCH_DENSITY", "-1"), ("BENCH_COLD_RUNS", "x"),
                           ("BENCH_SETTLE", ""), ("BENCH_SAMPLE_PAUSE", "fast"), ("BENCH_STATS_TIMEOUT", "0")]:
            with self.subTest(var=var, value=value):
                log = self.state / "docker.log"
                log.unlink(missing_ok=True)
                r = self.run_sh(**{var: value})
                self.assertNotEqual(r.returncode, 0)
                self.assertIn(var, r.stderr)
                self.assertEqual(self.docker_calls(), [])


if __name__ == "__main__":
    unittest.main()
