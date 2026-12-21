"""Regression tests for benches/report.py: which sampling rounds count, units,
app counts, and a replay of the saved DigitalOcean run.

    python3 -m unittest discover -s benches/tests

Every test builds its raw/ folder in a temporary directory; the saved run is
copied before it is read, and its files are hashed before and after.
"""

import contextlib
import hashlib
import importlib.util
import io
import json
import shutil
import tempfile
import unittest
from pathlib import Path

BENCHES = Path(__file__).resolve().parent.parent
HISTORICAL = BENCHES / "results" / "2026-12-06-0902-do-s-2vcpu-4gb-cac4299"

spec = importlib.util.spec_from_file_location("report", BENCHES / "report.py")
report = importlib.util.module_from_spec(spec)
spec.loader.exec_module(report)

GW, DIRECT = "amoeba", "bench-direct"
EVS = [f"ev{i:02d}" for i in range(1, 21)]


def run_json(density=20, legacy=False):
    run = {
        "date": "2026-12-21T00:00:00Z", "commit": "test", "amoeba_version": "0.2",
        "gateway_image": "ghcr.io/dickyj-grc/amoeba:0.2", "gateway_image_cached": True,
        "everything_version": "2.4.1", "mcp_client": "2.3.0",
        "host": {"cpu": "test", "cpus": 2, "memory_mib": 3915, "os": "test", "kernel": "test", "docker": "test"},
        "cold_runs": 0, "density_apps": density, "settle_s": 30,
    }
    if legacy:
        del run["settle_s"]  # the run.sh of cac4299 had no settling wait
    else:
        run.update(schema_version=2, latency_calls=300, harness_commit="c330e55" + "0" * 33, harness_dirty=False)
    return run


def names(density=20):
    return ["everything"] + [f"ev{i:0{len(str(density))}d}" for i in range(1, density + 1)]


def density_json(apps=None, awake=None):
    """density.json as run.sh writes it: the installed apps and those still awake after the phase."""
    apps = names() if apps is None else apps
    return {"installed": apps, "awake_verified": apps if awake is None else awake}


GW_IMAGE_ID = "sha256:" + "1" * 64
IMAGES = {
    "gateway": {"ref": "ghcr.io/dickyj-grc/amoeba:0.2", "image_id": GW_IMAGE_ID,
                "repo_digests": ["ghcr.io/dickyj-grc/amoeba@sha256:" + "2" * 64]},
    "everything": {"ref": "amoeba-bench/everything:local", "image_id": "sha256:" + "3" * 64, "repo_digests": []},
}
WARM_RUN = {"median_ms": 5.0, "p95_ms": 7.0, "calls_per_s": 100, "latency_calls": 300}


class Raw:
    """Writes a raw/ folder the way run.sh and sampler.sh do."""

    def __init__(self, root, legacy=False, density=20):
        self.dir = Path(root) / "raw"
        self.dir.mkdir()
        self.legacy = legacy
        self.mem, self.rounds, self.phases = [], [], []
        self.run = run_json(density, legacy)

    def complete(self):
        """Every phase a run with density makes, each with one valid round."""
        both = {GW: "2MiB / 3.8GiB", "everything": "30MiB / 1GiB"}
        plan = [("direct", [DIRECT], {DIRECT: "50MiB / 3.8GiB"}), ("idle-awake", [GW, "everything"], both),
                ("proxy", [GW, "everything"], both), ("mcp", [GW, "everything"], both),
                ("hub", [GW, "everything"], both), ("idle-asleep", [GW], {GW: "2MiB / 3.8GiB"})]
        n = self.run["density_apps"]
        copies = [f"ev{i:0{len(str(n))}d}" for i in range(1, n + 1)]
        if n:
            plan += [("density-asleep", [GW], {GW: "3MiB / 3.8GiB"}),
                     ("density-awake", [GW, "everything", *copies],
                      {GW: "4MiB / 3.8GiB", **{a: "40MiB / 1GiB" for a in ["everything", *copies]}})]
        for i, (name, expected, containers) in enumerate(plan):
            t = 100 + 100 * i
            self.phase(name, t, t + 20, expected)
            self.round(t + 1, t + 2, containers)
        return density_json(names(n)) if n else None

    def phase(self, name, start, end, expected=None):
        start_line = f"{start:.3f}\tstart\t{name}"
        if expected is not None:
            start_line += "\t" + " ".join(expected)
        self.phases += [start_line, f"{end:.3f}\tend\t{name}"]

    def round(self, start, end, containers, status=0, commit=True):
        """containers: {name: "41MiB / 1GiB"}; commit=False leaves out its rounds.tsv line."""
        ts = f"{start:.9f}"
        for name, usage in containers.items():
            self.mem.append(f"{ts}\t{name}\t{usage}")
        if commit and not self.legacy:
            self.rounds.append(f"{ts}\t{end:.9f}\t{status}\t{len(containers)}")

    def write(self, density=None):
        (self.dir / "run.json").write_text(json.dumps(self.run))
        (self.dir / "phases.tsv").write_text("\n".join(self.phases) + "\n")
        (self.dir / "mem.tsv").write_text("\n".join(self.mem) + ("\n" if self.mem else ""))
        if not self.legacy:
            (self.dir / "rounds.tsv").write_text("\n".join(self.rounds) + ("\n" if self.rounds else ""))
        if density is not None:
            (self.dir / "density.json").write_text(json.dumps(density))
        (self.dir / "ready.json").write_text(json.dumps({"gateway_up_s": 1.0, "ready_in_s": 2.0}))
        warm = {k: v for k, v in WARM_RUN.items() if k != "latency_calls" or not self.legacy}
        for name in ("direct", "proxy", "mcp", "hub"):
            (self.dir / f"{name}.json").write_text(json.dumps(warm))
        if not self.legacy:
            (self.dir / "images.json").write_text(json.dumps(IMAGES))
        return self.dir.parent


def awake_round(mib=40):
    return {GW: "4MiB / 3.8GiB", "everything": f"{mib}MiB / 1GiB", **{e: f"{mib}MiB / 1GiB" for e in EVS}}


@contextlib.contextmanager
def quiet():
    """report.main prints the report; keep test output readable."""
    with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
        yield


def sha256_tree(root):
    return {str(p.relative_to(root)): hashlib.sha256(p.read_bytes()).hexdigest()
            for p in sorted(root.rglob("*")) if p.is_file()}


class ReportTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)

    def tearDown(self):
        self.tmp.cleanup()

    def density_run(self, rounds, density=None, legacy=False):
        if density is None and not legacy:
            density = density_json()
        raw = Raw(self.root, legacy=legacy)
        expected = None if legacy else [GW, "everything", *EVS]
        raw.phase("density-asleep", 100, 120, None if legacy else [GW])
        raw.round(101, 102, {GW: "3MiB / 3.8GiB"})
        raw.phase("density-awake", 200, 220, expected)
        for start, containers in rounds:
            raw.round(start, start + 1.5, containers)
        return raw.write(density)

    # @lat: [[bench-tests#Report#Complete and incomplete rounds]]
    def test_incomplete_round_is_rejected_and_reported(self):
        incomplete = awake_round(10)
        del incomplete["ev01"]
        out = self.density_run([(201, awake_round(40)), (204, awake_round(41)), (207, awake_round(42)),
                                (210, incomplete)])
        r = report.build(out)
        # Median of the three complete rounds only: 4 + 21 * 41.
        self.assertEqual(r["density"]["awake_mib"], 4 + 21 * 41)
        q = r["sample_quality"]["phases"]["density-awake"]
        self.assertEqual((q["accepted"], q["rejected"]), (3, 1))
        self.assertEqual(q["rejected_reasons"], {"missing ev01": 1})

    # @lat: [[bench-tests#Report#Missing container]]
    def test_round_missing_the_app_is_rejected(self):
        raw = Raw(self.root)
        raw.phase("idle-awake", 100, 120, [GW, "everything"])
        raw.round(101, 102, {GW: "2MiB / 3.8GiB", "everything": "30MiB / 1GiB"})
        raw.round(104, 105, {GW: "2MiB / 3.8GiB"})
        r = report.build(raw.write())
        self.assertEqual(r["idle_mib"]["gateway_plus_app_awake"], 32)
        self.assertEqual(r["sample_quality"]["phases"]["idle-awake"]["rejected_reasons"], {"missing everything": 1})

    def test_unexpected_app_in_an_asleep_phase_is_rejected(self):
        raw = Raw(self.root)
        raw.phase("idle-asleep", 100, 120, [GW])
        raw.round(101, 102, {GW: "2MiB / 3.8GiB"})
        raw.round(104, 105, {GW: "2MiB / 3.8GiB", "everything": "30MiB / 1GiB"})
        r = report.build(raw.write())
        self.assertEqual(r["idle_mib"]["gateway_app_asleep"], 2)
        self.assertEqual(r["sample_quality"]["phases"]["idle-asleep"]["rejected_reasons"], {"unexpected everything": 1})

    # @lat: [[bench-tests#Report#Rounds across a phase boundary]]
    def test_rounds_that_cross_a_phase_boundary_are_excluded(self):
        raw = Raw(self.root)
        raw.phase("idle-awake", 100, 120, [GW, "everything"])
        both = {GW: "2MiB / 3.8GiB", "everything": "30MiB / 1GiB"}
        raw.round(99.5, 101, both)  # began before the phase
        raw.round(105, 107, both)
        raw.round(119, 121.2, {GW: "9MiB / 3.8GiB", "everything": "90MiB / 1GiB"})  # stamped inside, measured after
        r = report.build(raw.write())
        self.assertEqual(r["idle_mib"]["gateway_plus_app_awake"], 32)
        q = r["sample_quality"]["phases"]["idle-awake"]
        self.assertEqual((q["accepted"], q["excluded"], q["rejected"]), (1, 2, 0))
        self.assertEqual(q["excluded_reasons"], {"crossed the phase start": 1, "crossed the phase end": 1})
        self.assertIn("| idle-awake | 1 | 2 | 0 | crossed the phase end (1); crossed the phase start (1) |",
                      report.markdown(r))

    # @lat: [[bench-tests#Report#Late and uncommitted rows]]
    def test_rows_without_a_round_record_do_not_count(self):
        raw = Raw(self.root)
        raw.phase("idle-awake", 100, 120, [GW, "everything"])
        raw.round(101, 102, {GW: "2MiB / 3.8GiB", "everything": "30MiB / 1GiB"})
        raw.round(110, 111, {GW: "2MiB / 3.8GiB", "everything": "900MiB / 1GiB"}, commit=False)
        r = report.build(raw.write())
        self.assertEqual(r["idle_mib"]["gateway_plus_app_awake"], 32)
        self.assertEqual(r["sample_quality"]["uncommitted_rows"], 2)
        self.assertIn("belong to no recorded round", report.markdown(r))

    def test_failed_docker_stats_round_is_rejected(self):
        raw = Raw(self.root)
        raw.phase("idle-asleep", 100, 120, [GW])
        raw.round(101, 102, {GW: "2MiB / 3.8GiB"})
        raw.round(104, 119, {}, status=124)
        r = report.build(raw.write())
        self.assertEqual(r["sample_quality"]["phases"]["idle-asleep"]["rejected_reasons"],
                         {"docker stats exited 124": 1, "missing amoeba": 1})

    # @lat: [[bench-tests#Report#MiB conversion]]
    def test_memory_is_converted_to_mib_and_labelled_mib(self):
        self.assertEqual(report.mem_mib("1GiB / 4GiB"), 1024)
        self.assertEqual(report.mem_mib("512KiB / 4GiB"), 0.5)
        self.assertEqual(report.mem_mib("1.5MiB / 4GiB"), 1.5)
        self.assertAlmostEqual(report.mem_mib("1MB / 4GB"), 1000**2 / 1024**2)
        self.assertEqual(report.mem_mib("2048B / 4GiB"), 2048 / 1024**2)
        self.assertIsNone(report.mem_mib("-- / --"))
        out = self.density_run([(201, awake_round(40))])
        md = report.markdown(report.build(out))
        self.assertIn("MiB", md)
        self.assertNotRegex(md, r"\d MB\b")
        self.assertIn("3915 MiB", md)

    def test_unreadable_usage_rejects_the_round(self):
        raw = Raw(self.root)
        raw.phase("idle-asleep", 100, 120, [GW])
        raw.round(101, 102, {GW: "2MiB / 3.8GiB"})
        raw.round(104, 105, {GW: "-- / --"})
        r = report.build(raw.write())
        self.assertEqual(r["sample_quality"]["phases"]["idle-asleep"]["rejected_reasons"], {"unreadable memory for amoeba": 1})

    # @lat: [[bench-tests#Report#Installed and awake app counts]]
    def test_app_counts_come_from_the_run_not_a_formula(self):
        out = self.density_run([(201, awake_round(40))], density=density_json())
        r = report.build(out)
        self.assertEqual((r["density"]["installed_apps"], r["density"]["awake_apps"]), (21, 21))
        md = report.markdown(r)
        self.assertIn("Gateway + 21 apps installed, all asleep", md)
        self.assertIn("Gateway + 21 apps awake (21 installed)", md)

    def test_legacy_density_counts_the_apps_actually_awake(self):
        legacy = {GW: "4MiB / 3.8GiB", **{e: "40MiB / 1GiB" for e in EVS}}
        out = self.density_run([(201, legacy), (204, legacy)], legacy=True)
        r = report.build(out)
        self.assertEqual((r["density"]["installed_apps"], r["density"]["awake_apps"]), (21, 20))
        md = report.markdown(r)
        self.assertIn("Gateway + 20 apps awake (21 installed)", md)
        self.assertNotIn("21 apps, all awake", md)
        self.assertFalse(r["sample_quality"]["phases"]["density-awake"]["boundary_checked"])

    # @lat: [[bench-tests#Report#Zero valid samples]]
    def test_phase_with_no_valid_round_is_na_and_fails_the_report(self):
        bad = awake_round(40)
        del bad["ev07"]
        out = self.density_run([(201, bad), (204, bad)])
        r = report.build(out)
        self.assertIsNone(r["density"]["awake_mib"])
        self.assertEqual(r["sample_quality"]["phases_without_accepted_rounds"], ["density-awake"])
        self.assertIn("n/a", report.markdown(r))
        with quiet():
            self.assertEqual(report.main([str(out)]), 2)
        self.assertTrue((out / "results.md").exists())
        self.assertTrue((out / "results.json").exists())

    def test_clean_run_exits_zero(self):
        raw = Raw(self.root)
        out = raw.write(raw.complete())
        r = report.build(out)
        self.assertTrue(r["valid"], r["errors"])
        self.assertEqual(r["schema_version"], 2)
        with quiet():
            self.assertEqual(report.main([str(out)]), 0)

    def test_sample_interval_is_measured(self):
        out = self.density_run([(201, awake_round(40)), (203, awake_round(40)), (205, awake_round(40))])
        r = report.build(out)
        self.assertEqual(r["sample_quality"]["sample_interval_s"], 2.0)

    # @lat: [[bench-tests#Report#Duplicate containers]]
    def test_a_container_listed_twice_in_a_round_is_rejected(self):
        doubled = Raw(self.root)
        doubled.phase("idle-awake", 100, 120, [GW, "everything"])
        doubled.round(101, 102, {GW: "2MiB / 3.8GiB", "everything": "30MiB / 1GiB"})
        doubled.round(104, 105, {GW: "2MiB / 3.8GiB", "everything": "30MiB / 1GiB"})
        # The same container twice in the second round, with a matching row count.
        doubled.mem.append(f"{104:.9f}\teverything\t30MiB / 1GiB")
        doubled.rounds[-1] = f"{104:.9f}\t{105:.9f}\t0\t3"
        r = report.build(doubled.write())
        self.assertEqual(r["idle_mib"]["gateway_plus_app_awake"], 32)
        self.assertEqual(r["sample_quality"]["phases"]["idle-awake"]["rejected_reasons"], {"duplicate everything": 1})

    # @lat: [[bench-tests#Report#Row count mismatch]]
    def test_round_whose_rows_differ_from_its_record_is_rejected(self):
        raw = Raw(self.root)
        raw.phase("idle-asleep", 100, 120, [GW])
        raw.round(101, 102, {GW: "2MiB / 3.8GiB"})
        raw.round(104, 105, {GW: "2MiB / 3.8GiB"})
        raw.rounds[-1] = f"{104:.9f}\t{105:.9f}\t0\t2"
        r = report.build(raw.write())
        self.assertEqual(r["sample_quality"]["phases"]["idle-asleep"]["rejected_reasons"],
                         {"rows differ from the round record": 1})

    # @lat: [[bench-tests#Report#Malformed memory values]]
    def test_malformed_memory_values_are_unreadable_not_errors(self):
        for usage in ["1..2MiB / 4GiB", "nanMiB / 4GiB", "infMiB / 4GiB", "1e400MiB / 4GiB", "-1MiB / 4GiB",
                      "12XB / 4GiB", "MiB / 4GiB", "", "1.MiB / 4GiB", ".5MiB / 4GiB", "1.2.3MiB / 4GiB"]:
            with self.subTest(usage=usage):
                self.assertIsNone(report.mem_mib(usage))
        raw = Raw(self.root)
        raw.phase("idle-asleep", 100, 120, [GW])
        raw.round(101, 102, {GW: "2MiB / 3.8GiB"})
        raw.round(104, 105, {GW: "1..2MiB / 3.8GiB"})
        r = report.build(raw.write())
        self.assertEqual(r["sample_quality"]["phases"]["idle-asleep"]["rejected_reasons"], {"unreadable memory for amoeba": 1})

    # @lat: [[bench-tests#Report#Malformed raw lines]]
    def test_malformed_raw_lines_make_a_current_run_invalid(self):
        raw = Raw(self.root)
        density = raw.complete()
        raw.mem.append("not\ta row")
        raw.rounds.append("1\t2\tx\t1")
        raw.phases.append("garbage")
        out = raw.write(density)
        r = report.build(out)
        self.assertFalse(r["valid"])
        self.assertEqual(r["sample_quality"]["malformed_lines"], 3)
        self.assertTrue(any("could not be read" in e for e in r["errors"]), r["errors"])


class MetadataTests(unittest.TestCase):
    """A current run (schema_version 2) must have its files, phases and density check."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.raw = Raw(self.root)
        self.density = self.raw.complete()

    def tearDown(self):
        self.tmp.cleanup()

    def invalid(self, fragment):
        out = self.raw.write(self.density)
        return self.check(out, fragment)

    def check(self, out, fragment):
        r = report.build(out)
        self.assertFalse(r["valid"])
        self.assertTrue(any(fragment in e for e in r["errors"]), r["errors"])
        with quiet():
            self.assertEqual(report.main([str(out)]), 2)
        self.assertTrue((out / "results.md").read_text().startswith("INVALID"))
        self.assertFalse(json.loads((out / "results.json").read_text())["valid"])
        return r

    # @lat: [[bench-tests#Report#Missing metadata]]
    def test_missing_files_make_the_run_invalid(self):
        for name in ["phases.tsv", "rounds.tsv", "mem.tsv", "density.json"]:
            with self.subTest(missing=name):
                shutil.rmtree(self.root / "raw", ignore_errors=True)
                self.raw.dir.mkdir()
                out = self.raw.write(self.density)
                (out / "raw" / name).unlink()
                r = self.check(out, name)
                self.assertFalse(r["sample_quality"]["legacy"], "a current run is never read as legacy")

    def test_current_run_without_schema_version_is_not_read_as_legacy(self):
        del self.raw.run["schema_version"]
        r = self.invalid("schema_version")
        self.assertFalse(r["sample_quality"]["legacy"])

    def test_missing_run_json_still_writes_a_diagnostic_report(self):
        out = self.raw.write(self.density)
        (out / "raw" / "run.json").unlink()
        self.check(out, "run.json")

    # @lat: [[bench-tests#Report#Phase marks]]
    def test_unclosed_duplicate_unmatched_and_missing_phases(self):
        cases = {
            "no end mark": lambda p: [l for l in p if l != "820.000\tend\tdensity-awake"],
            "started twice": lambda p: p + ["900.000\tstart\thub\tamoeba everything", "910.000\tend\thub"],
            "end mark without a start": lambda p: p + ["950.000\tend\tmcp"],
            "missing phase idle-asleep": lambda p: [l for l in p if "\tidle-asleep" not in l],
        }
        for fragment, change in cases.items():
            with self.subTest(fragment):
                shutil.rmtree(self.root / "raw")
                self.raw.dir.mkdir()
                original = list(self.raw.phases)
                self.raw.phases = change(original)
                self.invalid(fragment)
                self.raw.phases = original

    # @lat: [[bench-tests#Report#Density verification]]
    def test_density_check_failing_makes_the_run_invalid(self):
        self.density["awake_verified"] = [n for n in names() if n != "ev07"]
        self.invalid("density: not awake after density-awake: ev07")

    def test_fewer_apps_seen_awake_than_installed_is_invalid(self):
        self.raw.mem = [l for l in self.raw.mem if "\tev20\t" not in l]
        self.raw.phases = [l.replace(" ev20", "") for l in self.raw.phases]
        self.raw.rounds = [l if not l.startswith("801.") else l.rsplit("\t", 1)[0] + "\t21" for l in self.raw.rounds]
        self.invalid("density")

    # @lat: [[bench-tests#Report#Zero density]]
    def test_zero_density_needs_no_density_phases(self):
        (self.root / "zero").mkdir()
        raw = Raw(self.root / "zero", density=0)
        density = raw.complete()
        self.assertIsNone(density)
        out = raw.write()
        r = report.build(out)
        self.assertTrue(r["valid"], r["errors"])
        self.assertNotIn("density", r)


class MeasurementTests(unittest.TestCase):
    """A current run's measurements: types, ranges, counts and names, and the invalid output."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.raw = Raw(self.root)
        self.density = self.raw.complete()

    def tearDown(self):
        self.tmp.cleanup()

    def write(self, files=None, cold=None):
        """The clean run, with some raw files replaced by the given text."""
        shutil.rmtree(self.root / "raw", ignore_errors=True)
        self.raw.dir.mkdir()
        out = self.raw.write(self.density)
        if cold is not None:
            (out / "raw" / "cold.jsonl").write_text(cold)
        for name, text in (files or {}).items():
            (out / "raw" / name).write_text(text)
        return out

    def invalid(self, out, fragment):
        """report.main on it: exit 2, results.json valid false with the error, results.md INVALID first."""
        with quiet():
            self.assertEqual(report.main([str(out)]), 2)
        res = json.loads((out / "results.json").read_text())
        self.assertFalse(res["valid"])
        self.assertTrue(any(fragment in e for e in res["errors"]), res["errors"])
        md = (out / "results.md").read_text()
        self.assertTrue(md.startswith("INVALID: these results are not valid"), md[:80])
        self.assertIn(fragment, md.split("\n# ")[0])
        return res

    def test_the_clean_fixture_is_valid(self):
        r = report.build(self.write())
        self.assertTrue(r["valid"], r["errors"])

    # @lat: [[bench-tests#Report#Measurement values]]
    def test_null_empty_malformed_and_out_of_range_measurements(self):
        warm = json.dumps
        cases = [
            ("proxy.json", "null", "raw/proxy.json must be a JSON object"),
            ("direct.json", "{}", "raw/direct.json: median_ms is missing"),
            ("ready.json", "null", "raw/ready.json must be a JSON object"),
            ("ready.json", "{", "raw/ready.json is not valid JSON"),
            ("mcp.json", "[]", "raw/mcp.json must be a JSON object"),
            ("hub.json", warm(dict(WARM_RUN, median_ms=-5, p95_ms=-1, calls_per_s=-100)),
             "raw/hub.json: median_ms must be a finite number above 0"),
            ("hub.json", warm(dict(WARM_RUN, calls_per_s=0)), "raw/hub.json: calls_per_s must be"),
            ("proxy.json", '{"median_ms": NaN, "p95_ms": 7, "calls_per_s": 100, "latency_calls": 300}',
             "raw/proxy.json: median_ms must be"),
            ("proxy.json", '{"median_ms": 5, "p95_ms": Infinity, "calls_per_s": 100, "latency_calls": 300}',
             "raw/proxy.json: p95_ms must be"),
            ("proxy.json", warm(dict(WARM_RUN, calls_per_s=None)), "raw/proxy.json: calls_per_s must be"),
            ("mcp.json", warm(dict(WARM_RUN, median_ms="5")), "raw/mcp.json: median_ms must be"),
            ("mcp.json", warm(dict(WARM_RUN, median_ms=True)), "raw/mcp.json: median_ms must be"),
            ("mcp.json", warm(dict(WARM_RUN, p95_ms=4.0)), "raw/mcp.json: p95_ms 4.0 is below median_ms 5.0"),
            ("ready.json", warm({"gateway_up_s": 3.0, "ready_in_s": 2.0}), "gateway_up_s 3.0 is after ready_in_s"),
            ("ready.json", warm({"gateway_up_s": 0, "ready_in_s": 2.0}), "raw/ready.json: gateway_up_s must be"),
        ]
        for name, text, fragment in cases:
            with self.subTest(name=name, text=text):
                self.invalid(self.write({name: text}), fragment)

    # @lat: [[bench-tests#Report#Latency call count]]
    def test_completed_latency_calls_must_match_the_configured_count(self):
        self.invalid(self.write({"proxy.json": json.dumps(dict(WARM_RUN, latency_calls=299))}),
                     "raw/proxy.json: 299 latency calls completed, 300 configured")
        missing = {k: v for k, v in WARM_RUN.items() if k != "latency_calls"}
        self.invalid(self.write({"direct.json": json.dumps(missing)}), "raw/direct.json: latency_calls must be")
        del self.raw.run["latency_calls"]
        self.invalid(self.write(), "raw/run.json: latency_calls is missing")

    # @lat: [[bench-tests#Report#Cold-start count]]
    def test_exactly_cold_runs_valid_cold_starts(self):
        self.raw.run["cold_runs"] = 10
        line = '{"first_call_ms": 900.0}\n'
        self.invalid(self.write(cold=""), "has 0 valid cold starts; the run asked for 10")
        self.invalid(self.write(cold=line), "has 1 valid cold starts; the run asked for 10")
        self.invalid(self.write(cold=line * 11), "has 11 valid cold starts")
        self.invalid(self.write(cold=line * 9 + "not json\n"), "raw/cold.jsonl line 10 is not JSON")
        self.invalid(self.write(cold=line * 9 + '{"first_call_ms": -1}\n'), "line 10: first_call_ms must be")
        self.invalid(self.write(), "raw/cold.jsonl is missing")
        r = report.build(self.write(cold=line * 10))
        self.assertTrue(r["valid"], r["errors"])
        self.assertEqual(r["cold_start_ms"]["runs"], 10)

    # @lat: [[bench-tests#Report#Density app identities]]
    def test_installed_and_awake_apps_are_checked_by_name(self):
        swapped = [n if n != "ev01" else "ev99" for n in names()]
        self.density = density_json(swapped)
        self.invalid(self.write(), "installed apps are not the ones the run asked for: missing ev01; unexpected ev99")
        self.density = density_json(awake=[n for n in names() if n != "ev07"])
        res = self.invalid(self.write(), "not awake after density-awake: ev07")
        self.assertEqual(res["density"]["not_awake_after_phase"], ["ev07"])
        for broken, fragment in [({}, "installed is missing"), ({"installed": names()}, "awake_verified is missing"),
                                 ({"installed": 21, "awake_verified": 21}, "installed must be a list"),
                                 ({"installed": names() + ["ev01"], "awake_verified": names()}, "distinct")]:
            with self.subTest(broken=broken):
                self.density = broken
                self.invalid(self.write(), fragment)
        # A round that saw a different app than the one installed under its name.
        self.density = density_json()
        self.raw.phases = [l.replace(" ev01 ", " ev99 ") for l in self.raw.phases]
        self.raw.mem = [l.replace("\tev01\t", "\tev99\t") for l in self.raw.mem]
        self.invalid(self.write(), "phase density-awake does not list the gateway and exactly the installed apps")

    # @lat: [[bench-tests#Report#Malformed run.json]]
    def test_malformed_run_json_gives_an_invalid_report_not_a_traceback(self):
        for text, fragment in [("{", "raw/run.json is not valid JSON"), ("null", "raw/run.json must be a JSON object"),
                               ("[]", "raw/run.json must be a JSON object"),
                               (json.dumps(dict(self.raw.run, density_apps="20")), "density_apps must be"),
                               (json.dumps(dict(self.raw.run, host=None)), "host must be an object"),
                               (json.dumps(dict(self.raw.run, harness_commit="abc")), "harness_commit must be")]:
            with self.subTest(text=text[:20]):
                self.invalid(self.write({"run.json": text}), fragment)

    def test_unforeseen_raw_data_still_gives_an_invalid_report(self):
        out = self.write()
        (out / "raw" / "mem.tsv").write_bytes(b"\xff\xfe not text\n")
        self.invalid(out, "the raw data could not be read")
        # Numbers too large for a float, JSON nested too deeply, a directory where a file should be.
        huge = "1" + "0" * 400
        self.invalid(self.write({"direct.json": f'{{"median_ms": {huge}, "p95_ms": 7, "calls_per_s": 100, '
                                                '"latency_calls": 300}'}), "raw/direct.json: median_ms must be")
        self.raw.run["cold_runs"] = 1
        self.invalid(self.write(cold=f'{{"first_call_ms": {huge}}}\n'), "line 1: first_call_ms must be")
        self.raw.run["cold_runs"] = 0
        self.invalid(self.write({"ready.json": "[" * 100000 + "]" * 100000}), "raw/ready.json is not valid JSON")
        out = self.write()
        (out / "raw" / "hub.json").unlink()
        (out / "raw" / "hub.json").mkdir()
        self.invalid(out, "raw/hub.json is not valid JSON")

    def test_results_json_is_strict_json(self):
        self.raw.run["host"] = {"cpus": float("nan")}
        out = self.write()
        with quiet():
            report.main([str(out)])
        text = (out / "results.json").read_text()
        self.assertNotIn("NaN", text)
        json.loads(text, parse_constant=lambda c: self.fail(f"non-standard JSON constant {c}"))

    # @lat: [[bench-tests#Report#Rejected rounds inside a phase]]
    def test_a_rejected_round_inside_a_phase_makes_a_current_run_invalid(self):
        idle = list(self.raw.mem), list(self.raw.rounds)
        self.raw.round(205, 206, {GW: "2MiB / 3.8GiB"})  # inside idle-awake (200-220), without the app
        res = self.invalid(self.write(), "phase idle-awake: 1 round(s) inside the phase rejected: missing everything")
        self.assertEqual(res["idle_mib"]["gateway_plus_app_awake"], 32)
        self.raw.mem, self.raw.rounds = list(idle[0]), list(idle[1])
        self.raw.round(805, 806, {GW: "4MiB / 3.8GiB", **{a: "40MiB / 1GiB" for a in names() if a != "ev01"}})
        self.invalid(self.write(), "phase density-awake: 1 round(s) inside the phase rejected: missing ev01")
        # A round across the phase end is excluded, and the run stays valid.
        self.raw.mem, self.raw.rounds = list(idle[0]), list(idle[1])
        self.raw.round(219, 221, {GW: "9MiB / 3.8GiB", "everything": "90MiB / 1GiB"})
        r = report.build(self.write())
        self.assertTrue(r["valid"], r["errors"])
        self.assertEqual(r["sample_quality"]["phases"]["idle-awake"]["excluded"], 1)

    # @lat: [[bench-tests#Report#Phase contract]]
    def test_phases_must_declare_the_containers_they_are_meant_to_run(self):
        # idle-awake declaring and measuring only the gateway: 2 MiB would pass for the 32 MiB it should be.
        self.raw.phases = [l.replace("\tstart\tidle-awake\tamoeba everything", "\tstart\tidle-awake\tamoeba")
                           for l in self.raw.phases]
        self.raw.mem = [l for l in self.raw.mem if not (l.startswith("201.") and "\teverything\t" in l)]
        self.raw.rounds = [l if not l.startswith("201.") else l.rsplit("\t", 1)[0] + "\t1" for l in self.raw.rounds]
        self.invalid(self.write(), "phase idle-awake lists amoeba, not amoeba everything")

    def test_a_phase_listing_no_containers_is_invalid(self):
        self.raw.phases = [l.replace("\tstart\tidle-asleep\tamoeba", "\tstart\tidle-asleep\t") for l in self.raw.phases]
        self.raw.mem = [l for l in self.raw.mem if not l.startswith("601.")]
        self.raw.rounds = [l for l in self.raw.rounds if not l.startswith("601.")]
        self.raw.round(601, 602, {})
        self.invalid(self.write(), "phase idle-asleep does not say which containers it should see")

    def test_a_current_run_that_lost_schema_version_and_rounds_is_not_legacy(self):
        del self.raw.run["schema_version"]
        out = self.write()
        (out / "raw" / "rounds.tsv").unlink()
        res = self.invalid(out, "schema_version")
        self.assertFalse(res["sample_quality"]["legacy"])

    # @lat: [[bench-tests#Report#Ratios need a valid baseline]]
    def test_ratios_only_against_a_valid_direct_baseline(self):
        r = report.build(self.write())
        self.assertEqual(r["paths"]["proxy"]["median_vs_direct"], 1.0)
        for text in ["{}", json.dumps(dict(WARM_RUN, median_ms=0, calls_per_s=0))]:
            with self.subTest(text=text):
                r = report.build(self.write({"direct.json": text}))
                self.assertFalse(r["valid"])
                for path in r["paths"].values():
                    self.assertIsNone(path["median_vs_direct"])
                    self.assertIsNone(path["throughput_vs_direct"])

    # @lat: [[bench-tests#Report#Image provenance]]
    def test_image_id_and_registry_digest_are_recorded_not_made_up(self):
        r = report.build(self.write())
        md = report.markdown(r)
        self.assertIn(f"Gateway image: `ghcr.io/dickyj-grc/amoeba:0.2`, image ID `{GW_IMAGE_ID}`, registry digest "
                      "`ghcr.io/dickyj-grc/amoeba@sha256:" + "2" * 64 + "`", md)
        self.assertIn("no registry digest (not pulled from a registry)", md)
        self.assertIn("Harness: raw format 2, commit `c330e55" + "0" * 33 + "`, benches/ unchanged", md)
        self.raw.run.update(harness_commit=None, harness_dirty=None)
        self.assertIn("commit unknown", report.markdown(report.build(self.write())))
        self.invalid(self.write({"images.json": "{}"}), "raw/images.json: gateway is missing")
        bad = dict(IMAGES, gateway=dict(IMAGES["gateway"], image_id="1234"))
        self.invalid(self.write({"images.json": json.dumps(bad)}), "image_id must be an image ID")
        other = dict(IMAGES, gateway=dict(IMAGES["gateway"], ref="ghcr.io/dickyj-grc/amoeba:0.1"))
        self.invalid(self.write({"images.json": json.dumps(other)}), "is not run.json's")
        (self.root / "raw" / "images.json").unlink()
        self.invalid(self.root, "raw/images.json is missing")

    # @lat: [[bench-tests#Report#Raw files are only read]]
    def test_the_report_does_not_change_the_raw_files(self):
        out = self.write()
        (out / "raw" / "proxy.json").write_text("null")
        before = sha256_tree(out / "raw")
        with quiet():
            report.main([str(out)])
        self.assertEqual(sha256_tree(out / "raw"), before)


class HistoricalReplayTests(unittest.TestCase):
    # @lat: [[bench-tests#Report#Historical replay]]
    def test_replay_of_the_saved_digitalocean_run(self):
        # The saved run is part of the repository: a missing copy is a failure, not a skip.
        self.assertTrue((HISTORICAL / "raw" / "mem.tsv").exists(), f"{HISTORICAL} is missing")
        before = sha256_tree(HISTORICAL)
        with tempfile.TemporaryDirectory() as tmp:
            copy = Path(tmp) / "run"
            shutil.copytree(HISTORICAL / "raw", copy / "raw")
            r = report.build(copy)
            md = report.markdown(r)
        self.assertEqual(sha256_tree(HISTORICAL), before, "the saved run must not change")

        q = r["sample_quality"]
        self.assertTrue(q["legacy"])
        awake = q["phases"]["density-awake"]
        # Ten rounds were stamped inside density-awake; the last lost ev01.
        self.assertEqual((awake["accepted"], awake["rejected"]), (9, 1))
        self.assertEqual(awake["rejected_reasons"], {"missing ev01": 1})
        self.assertFalse(awake["boundary_checked"])
        # The figure published at the time, recomputed from complete rounds only.
        self.assertEqual(r["density"]["awake_mib"], 819.5)
        self.assertEqual((r["density"]["installed_apps"], r["density"]["awake_apps"]), (21, 20))
        self.assertIn("Gateway + 20 apps awake (21 installed) | 819.5 MiB", md)
        # Sampling ran about every 2 s, not about once a second.
        self.assertGreater(q["sample_interval_s"], 1.8)
        self.assertLess(q["sample_interval_s"], 2.3)
        self.assertEqual(q["phases_without_accepted_rounds"], [])
        # No end times: no round can be excluded for crossing a boundary, and none is.
        self.assertEqual(sum(p["excluded"] for p in q["phases"].values()), 0)
        # The published latency, throughput and cold-start figures, from the raw files as they are.
        for name in ("direct", "proxy", "mcp", "hub"):
            saved = json.loads((HISTORICAL / "raw" / f"{name}.json").read_text())
            got = r["direct"] if name == "direct" else r["paths"][name]
            self.assertEqual((got["median_ms"], got["p95_ms"], got["calls_per_s"]),
                             (saved["median_ms"], saved["p95_ms"], saved["calls_per_s"]))
        self.assertEqual(r["paths"]["proxy"]["median_vs_direct"], 1.12)
        self.assertEqual(r["paths"]["hub"]["throughput_vs_direct"], 0.53)
        self.assertEqual((r["cold_start_ms"]["runs"], r["cold_start_ms"]["p50"], r["cold_start_ms"]["p95"]),
                         (10, 1790.9, 1981.3))
        self.assertEqual(r["ready"], {"gateway_up_s": 4.5, "ready_in_s": 9.3})
        # Read as legacy: valid, with what it could not check said out loud.
        self.assertTrue(r["valid"], r["errors"])
        self.assertTrue(any("20 of the 21" in w for w in r["warnings"]), r["warnings"])
        self.assertTrue(any("does not record how many latency calls" in w for w in r["warnings"]), r["warnings"])
        self.assertIn("not directly comparable with runs of the current script", md)
        self.assertIn("no settling wait before idle phases", md)
        self.assertNotIn("after 30 s for memory to settle", md)
        self.assertIn("The image ID and registry digest were not recorded", md)
        self.assertFalse(md.startswith("INVALID"))


if __name__ == "__main__":
    unittest.main()
