"""Stand-ins for docker, curl and the benchmark client, for the run.sh tests.

    python3 fakes.py docker|curl|python|pip ARGS...

test_run_e2e.py puts small wrappers named after each tool on PATH that call
this file. All state lives in $FAKE_STATE/state.json (locked, since run.sh
calls these in parallel), and every docker call is logged to
$FAKE_STATE/docker.log, so a test can see what run.sh created and removed.
No real container, network or HTTP request is involved.

Docker objects keep their labels: `docker run --label`, and the labels a
compose file given with a second -f puts on the service, network and volume.
Inspect formats, `ps`/`network ls`/`volume ls` label filters and image IDs
and registry digests are faked as far as run.sh uses them.

The fake gateway is just enough of Amoeba for run.sh: login, install an app
package, app status, settings, delete; an app with a cooldown of 10 s or less
falls asleep the next time its status is read (a lazy reaper). Like Amoeba,
it makes each app's container and network itself, without the run's label.

Knobs (environment):
  FAKE_PIP_FAIL=1             pip install fails, before any container exists
  FAKE_RUN_FAIL=1             `docker run` fails without creating anything
  FAKE_RUN_FAIL=created       `docker run` creates its container, then fails without printing its ID
  FAKE_COMPOSE_FAIL=1         compose creates the gateway, then fails
  FAKE_FOREIGN=kind:name      someone else creates that (unlabeled) right before compose runs,
                              after the preflight; kind is containers, volumes or networks
  FAKE_REPLACE_DIRECT=1       someone else replaces bench-direct with their own container
                              the first time it is called
  FAKE_RM_FAIL=name           removing the container, network or volume of that name fails
  FAKE_DELETE_FAIL=app        uninstalling that app through the gateway fails
  FAKE_DROP_APP=<name>        that app is asleep again on its second status read after waking
  FAKE_WARM_SECONDS           how long a warm bench run takes (default 0.6)
"""

import fcntl
import hashlib
import json
import os
import re
import sys
import time
import uuid
import zipfile
from contextlib import contextmanager
from pathlib import Path

STATE = Path(os.environ["FAKE_STATE"])
USAGE = {"amoeba": "4MiB / 3.8GiB", "bench-direct": "50MiB / 3.8GiB"}
APP_USAGE = "40MiB / 1GiB"
GATEWAY_REF = re.compile(r"^ghcr\.io/dickyj-grc/amoeba:")
EV_REF = "amoeba-bench/everything:local"


def image_id(what):
    return "sha256:" + hashlib.sha256(what.encode()).hexdigest()


GATEWAY_IMAGE_ID, EV_IMAGE_ID = image_id("gateway"), image_id("everything")
DIGESTS = {GATEWAY_IMAGE_ID: ["ghcr.io/dickyj-grc/amoeba@sha256:" + hashlib.sha256(b"digest").hexdigest()],
           EV_IMAGE_ID: None}  # docker prints null for an image with no registry digest


@contextmanager
def state():
    STATE.mkdir(parents=True, exist_ok=True)
    with open(STATE / "lock", "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        path = STATE / "state.json"
        s = json.loads(path.read_text()) if path.exists() else {}
        for key in ("containers", "volumes", "networks", "apps"):
            s.setdefault(key, {})
        yield s
        path.write_text(json.dumps(s, indent=1))


def new(labels=None, image=None):
    return {"id": uuid.uuid4().hex + uuid.uuid4().hex, "created": time.time(), "running": True,
            "labels": dict(labels or {}), "image": image}


def find(objs, ref):
    for name, obj in objs.items():
        if ref == name or ref == obj["id"] or (len(ref) >= 12 and obj["id"].startswith(ref)):
            return name
    return None


def options(args, with_value):
    """(options as {flag: [values]}, other args), for the flags in with_value that take a value."""
    opts, rest = {}, []
    it = iter(args)
    for a in it:
        if a in with_value:
            opts.setdefault(a, []).append(next(it))
        elif a.startswith("-"):
            opts.setdefault(a, []).append(True)
        else:
            rest.append(a)
    return opts, rest


def label_filter(opts):
    """The {key: value} label filters of a ps or ls call."""
    out = {}
    for f in opts.get("--filter", []):
        if f.startswith("label="):
            key, _, value = f[len("label="):].partition("=")
            out[key] = value
    return out


# --- docker ---------------------------------------------------------------------

def docker(args):
    with open(STATE / "docker.log", "a") as log:
        log.write(" ".join(args) + "\n")
    kinds = {"container": "containers", "volume": "volumes", "network": "networks"}
    if args[0] in kinds and args[1] in ("inspect", "rm"):
        return docker_object(kinds[args[0]], args[1], args[2:])
    if args[0] in kinds and args[1] == "ls":
        return docker_list(kinds[args[0]], args[2:])
    if args[0] == "ps":
        return docker_list("containers", args[1:])
    if args[0] == "rm":
        return docker_object("containers", "rm", args[1:])
    if args[0] == "image" and args[1] == "inspect":
        return docker_image(args[2:])
    if args[0] == "build":
        return 0
    if args[0] == "version":
        print("29.0.0")
        return 0
    if args[0] == "run":
        return docker_run(args[1:])
    if args[0] == "compose":
        return docker_compose(args[1:])
    if args[0] == "logs":
        print("Amoeba: created user admin with password Fake1234Pass")
        return 0
    if args[0] == "stats":
        with state() as s:
            for name, c in s["containers"].items():
                if c["running"]:
                    print(f"{name}\t{USAGE.get(name, APP_USAGE)}")
        return 0
    print(f"fake docker: unsupported {args}", file=sys.stderr)
    return 2


class TemplateError(Exception):
    pass


def render(fmt, kind, name, obj):
    """A docker --format template, as far as run.sh uses them."""
    labels = obj.get("labels") or {}
    # As in docker: a container's labels are under .Config, a network's and a volume's are not.
    where = r"\.Config\.Labels" if kind == "containers" else r"\.Labels"
    if re.search(r"\{\{index \.(?:Config\.)?Labels ", fmt) and not re.search(r"\{\{index " + where + " ", fmt):
        raise TemplateError(f"template: can't evaluate field Labels for a {kind[:-1]}")
    out = re.sub(r"\{\{index " + where + r' "([^"]+)"\}\}', lambda m: labels.get(m.group(1), "<no value>"), fmt)
    values = {"{{.Id}}": obj["id"], "{{.Name}}": "/" + name if kind == "containers" else name,
              "{{.State.Running}}": "true" if obj.get("running") else "false", "{{.Image}}": obj.get("image") or ""}
    for key, value in values.items():
        out = out.replace(key, value)
    return out


def docker_object(kind, verb, args):
    opts, refs = options(args, ("-f", "--format") if verb == "inspect" else ())  # for rm, -f is --force
    fmt = (opts.get("-f") or opts.get("--format") or [None])[0]
    status = 0
    with state() as s:
        for ref in refs:
            name = find(s[kind], ref)
            if name is None:
                print(f"Error: No such {kind[:-1]}: {ref}", file=sys.stderr)
                status = 1
            elif verb == "rm":
                if os.environ.get("FAKE_RM_FAIL") == name:
                    print(f"Error response from daemon: fake failure removing {ref}", file=sys.stderr)
                    status = 1
                    continue
                del s[kind][name]
                print(ref)
            elif fmt:
                try:
                    print(render(fmt, kind, name, s[kind][name]))
                except TemplateError as e:
                    print(f"Error: {e}", file=sys.stderr)
                    status = 1
            else:
                print(json.dumps([dict(s[kind][name], Name=name)]))
    return status


def docker_list(kind, args):
    opts, _ = options(args, ("--filter", "-f", "--format"))
    want = label_filter(opts)
    with state() as s:
        for name, obj in s[kind].items():
            labels = obj.get("labels") or {}
            if all(labels.get(k) == v for k, v in want.items()):
                print(name if kind == "volumes" else obj["id"])
    return 0


def docker_image(args):
    opts, refs = options(args, ("-f", "--format"))
    fmt = (opts.get("-f") or opts.get("--format") or [None])[0]
    for ref in refs:
        if GATEWAY_REF.match(ref) or ref == GATEWAY_IMAGE_ID:
            iid = GATEWAY_IMAGE_ID
        elif ref in (EV_REF, EV_IMAGE_ID):
            iid = EV_IMAGE_ID
        else:
            print(f"Error: No such image: {ref}", file=sys.stderr)
            return 1
        if fmt == "{{.Id}}":
            print(iid)
        elif fmt == "{{json .RepoDigests}}":
            print(json.dumps(DIGESTS[iid]))
        elif fmt:
            print(f"fake docker: unsupported image format {fmt}", file=sys.stderr)
            return 2
    return 0


def docker_run(args):
    opts, rest = options(args, ("--name", "--label", "-p"))
    name = opts["--name"][0]
    labels = dict(l.split("=", 1) for l in opts.get("--label", []))
    if os.environ.get("FAKE_RUN_FAIL") == "1":
        print("docker: Error response from daemon: fake failure", file=sys.stderr)
        return 125
    with state() as s:
        if name in s["containers"]:
            print(f'docker: Error response from daemon: Conflict. The container name "/{name}" is already in use.',
                  file=sys.stderr)
            return 125
        s["containers"][name] = new(labels, EV_IMAGE_ID if rest[-1] == EV_REF else None)
        if os.environ.get("FAKE_RUN_FAIL") == "created":
            s["containers"][name]["running"] = False
            print("docker: Error response from daemon: fake failure after create", file=sys.stderr)
            return 125
        print(s["containers"][name]["id"])
    return 0


def foreign(s):
    """FAKE_FOREIGN: something someone else made after the preflight, without the run's label."""
    spec = os.environ.get("FAKE_FOREIGN")
    if spec:
        kind, name = spec.split(":", 1)
        s[kind].setdefault(name, new())


def docker_compose(args):
    sys.stdin.read()
    opts, _ = options(args, ("-p", "-f"))
    labels = {}
    for f in opts.get("-f", []):
        if f != "-":
            labels.update(re.findall(r'^\s+(amoeba\.bench\.run): "(\w+)"$', Path(f).read_text(), re.M))
    with state() as s:
        foreign(s)
        # Like compose, an existing network or volume is used as it is.
        if "amoeba-net" not in s["networks"]:
            s["networks"]["amoeba-net"] = new(labels)
        if "amoeba_amoeba-data" not in s["volumes"]:
            s["volumes"]["amoeba_amoeba-data"] = new(labels)
        if "amoeba" in s["containers"]:
            print('Error: container name "/amoeba" is already in use', file=sys.stderr)
            return 1
        s["containers"]["amoeba"] = new(labels, GATEWAY_IMAGE_ID)
    return 1 if os.environ.get("FAKE_COMPOSE_FAIL") == "1" else 0


# --- curl and the fake gateway ----------------------------------------------------

def curl(args):
    method, data, form, out, fail, url = "GET", None, None, None, False, None
    it = iter(args)
    for a in it:
        if a == "-X":
            method = next(it)
        elif a in ("-H",):
            next(it)
        elif a in ("-d", "--data"):
            data = next(it)
        elif a == "-F":
            form = next(it)
        elif a == "-o":
            out = next(it)
        elif a.startswith("-") and not a.startswith("--"):
            fail = fail or "f" in a
        elif not a.startswith("-"):
            url = a
    if url.startswith("file://"):
        print("services: {}")
        return 0
    code, body = gateway(method, url, data, form)
    if out:
        if out != "/dev/null":
            Path(out).write_text(body)
    elif body:
        print(body)
    if code == 0:
        return 7  # connection refused
    return 22 if fail and code >= 400 else 0


def gateway(method, url, data, form):
    path = re.sub(r"^https?://[^/]+", "", url)
    with state() as s:
        if url.startswith("http://127.0.0.1:13001"):
            c = s["containers"].get("bench-direct")
            if c and os.environ.get("FAKE_REPLACE_DIRECT") == "1" and not s.get("replaced"):
                s["containers"]["bench-direct"] = new()
                s["replaced"] = True
            return (200, "") if c and c["running"] else (0, "")
        gw = s["containers"].get("amoeba")
        if not gw or not gw["running"]:
            return 0, ""
        if path == "/readyz":
            return 200, "ok"
        if path == "/auth/login":
            return 200, json.dumps({"token": "admin-token"})
        if path == "/auth/mcp-token":
            return 200, json.dumps({"token": "use-token"})
        if path == "/admin/apps" and method == "POST":
            yaml = zipfile.ZipFile(form.split("@", 1)[1]).read("amoeba.yaml").decode()
            name = re.search(r"^name: (\S+)$", yaml, re.M).group(1)
            cooldown = int(re.search(r"cooldown_seconds: (\d+)", yaml).group(1))
            if name in s["apps"] or name in s["containers"]:
                return 409, json.dumps({"error": f"{name} exists"})
            s["apps"][name] = {"cooldown": cooldown, "reads_awake": 0}
            s["containers"][name] = new(image=EV_IMAGE_ID)
            s["networks"][f"amoeba-app-{name}"] = new()
            return 201, "{}"
        m = re.fullmatch(r"/admin/apps/([^/]+)(/settings)?", path)
        if not m or m.group(1) not in s["apps"]:
            return 404, json.dumps({"error": "not found"})
        name, app = m.group(1), s["apps"][m.group(1)]
        container = s["containers"].get(name)
        if method == "PATCH":
            app["cooldown"] = json.loads(data)["cooldown_seconds"]
            return 200, "{}"
        if method == "DELETE":
            if os.environ.get("FAKE_DELETE_FAIL") == name:
                return 500, json.dumps({"error": "fake failure"})
            del s["apps"][name]
            s["containers"].pop(name, None)
            s["networks"].pop(f"amoeba-app-{name}", None)
            return 204, ""
        if container and container["running"]:
            app["reads_awake"] += 1
            if app["cooldown"] <= 10 or (os.environ.get("FAKE_DROP_APP") == name and app["reads_awake"] >= 2):
                container["running"] = False
        running = bool(container and container["running"])
        return 200, json.dumps({"name": name, "state": {"state": "ready"}, "runtime": {"running": running}})


# --- the benchmark client in the venv ---------------------------------------------

def python(args):
    if args[:1] == ["-c"]:
        print("2.3.0")
        return 0
    if args and args[0].endswith("report.py"):
        # The raw files as the report starts, for a test to compare with how they end.
        raw = Path(args[1]) / "raw"
        sums = {f: hashlib.sha256((raw / f).read_bytes()).hexdigest() for f in ("mem.tsv", "rounds.tsv")}
        (STATE / "raw-at-report.json").write_text(json.dumps(sums))
    if not args or not args[0].endswith("bench.py"):
        os.execvp("python3", ["python3", *args])
    mode, url = args[1], args[2]
    if mode == "warm":
        time.sleep(float(os.environ.get("FAKE_WARM_SECONDS", "0.6")))
        print(json.dumps({"median_ms": 5.0, "p95_ms": 7.5, "latency_calls": 300, "calls_per_s": 120.0}))
        return 0
    name = re.search(r"/v1/([^/]+)/mcp", url).group(1)
    with state() as s:
        if name not in s["apps"]:
            return 1
        s["apps"][name]["reads_awake"] = 0
        s["containers"].setdefault(name, new(image=EV_IMAGE_ID))["running"] = True
    print(json.dumps({"first_call_ms": 900.0}))
    return 0


def pip(_args):
    return 1 if os.environ.get("FAKE_PIP_FAIL") == "1" else 0


if __name__ == "__main__":
    tool, rest = sys.argv[1], sys.argv[2:]
    sys.exit({"docker": docker, "curl": curl, "python": python, "pip": pip}[tool](rest))
