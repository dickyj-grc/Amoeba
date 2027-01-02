#!/usr/bin/env python3
"""Amoeba's security fixes and protections, each tried on a real gateway with
real Docker: what an advisory describes must be refused, a protection must
hold, and the ordinary use next to it must go on working.

security-e2e.yml runs this on a GitHub runner, and test_security_fixes.py on
the nightly droplet over SSH. Standard library only.

Usage: security_fixes.py --image <gateway image> [--compose-dir <dir>] [check ...]

Every check has a gateway of its own, made from docker-compose.quickstart.yml
in --compose-dir (this checkout by default). An older release fails its checks:
give its image and the Compose files of its tag. It runs next to another
gateway, but not next to a quick start, whose container name it needs. At the
end it removes the containers, networks and volume it made, not the images.
"""

from __future__ import annotations

import argparse
import http.client
import io
import json
import os
import secrets
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
import zipfile
from pathlib import Path
from typing import Callable, NamedTuple

URL = "http://127.0.0.1:18080"
PROJECT = "amoeba-e2e-security"
GATEWAY = "amoeba"
SHARED_NETWORK = "amoeba-net"
USERS_FILE = "/etc/amoeba/users.json"
# Every app, container and network made here starts with this.
PREFIX = "e2e-sec-"
APP_IMAGE = "python:3.12-alpine"
APP_PORT = 8000
PROXY_NAME = "socket-proxy"
PROXY_PORT = 2375
# The gateway looks every 2 seconds whether users.json changed.
TOKENS_END_WITHIN = 10
KEY_FILE = "/etc/amoeba-key/key"
DECOY_FILE = "/etc/amoeba/admin-token"

# Laid over the quick start: the image under test, a port of its own that only
# this machine reaches, and the shared network, which another gateway may have made.
OVERLAY = f"""\
services:
  amoeba:
    image: ${{E2E_SECURITY_IMAGE}}
    ports: !override
      - "127.0.0.1:{URL.rsplit(':', 1)[1]}:8080"
networks:
  {SHARED_NETWORK}:
    external: true
"""

# Answers every GET with its name and the caller token it was handed, and
# writes each request to its log. Arguments: name, port.
SERVER = """
import http.server, json, sys
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        print("HIT", self.command, self.path, flush=True)
        token = self.headers.get("x-amoeba-caller-token")
        body = json.dumps({"app": sys.argv[1], "caller_token": token}).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)
    do_HEAD = do_POST = do_DELETE = do_GET
    def log_message(self, *args):
        pass
http.server.ThreadingHTTPServer(("", int(sys.argv[2])), Handler).serve_forever()
"""


# Prints the body of every POST it gets as one line, for an alert webhook.
# Argument: port.
HOOK = """
import http.server, sys
class Handler(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        print("POST", body.decode(errors="replace"), flush=True)
        self.send_response(200)
        self.send_header("Content-Length", "0")
        self.end_headers()
    def log_message(self, *args):
        pass
http.server.ThreadingHTTPServer(("", int(sys.argv[1])), Handler).serve_forever()
"""


class Response(NamedTuple):
    status: int
    text: str

    def json(self) -> dict:
        return json.loads(self.text)


class Failed(Exception):
    """A check could not go on."""


problems: list[str] = []


def check(ok: bool, what: str) -> bool:
    """Notes a failure and goes on, so one run shows everything that is wrong."""
    print(f"{'ok' if ok else 'FAILED'}: {what}", flush=True)
    if not ok:
        problems.append(what)
    return ok


# --------------------------------------------------------------------------- #
# Docker
# --------------------------------------------------------------------------- #

def docker(
    *args: str, may_fail: bool = False, env: dict | None = None, timeout: int = 180,
    input: str | None = None,
) -> str:
    res = subprocess.run(
        ["docker", *args],
        capture_output=True,
        text=True,
        timeout=timeout,
        env={**os.environ, **(env or {})},
        input=input,
    )
    if res.returncode and not may_fail:
        raise Failed(f"docker {' '.join(args[:3])}: {res.stderr.strip()[-500:]}")
    return res.stdout.strip()


def exists(kind: str, name: str) -> bool:
    return bool(docker(kind, "inspect", "-f", "x", name, may_fail=True))


def pull(image: str) -> None:
    for attempt in range(3):
        if exists("image", image):
            return
        docker("pull", "-q", image, may_fail=True, timeout=600)
        time.sleep(attempt * 5)
    raise Failed(f"could not pull {image}")


def server(name: str, port: int = APP_PORT) -> list[str]:
    return ["python", "-c", SERVER, name, str(port)]


def run_server(name: str, network: str, *options: str, port: int = APP_PORT) -> None:
    """A container that is not an app, such as a database an admin runs."""
    docker("run", "-d", "--name", name, "--network", network, *options, APP_IMAGE, *server(name, port))


def hits(container: str) -> list[str]:
    return [line for line in docker("logs", container).splitlines() if line.startswith("HIT")]


def remove_leftovers() -> None:
    """Removes the containers and networks made here, and nothing else."""
    for line in docker(
        "ps", "-a", "--format", '{{.ID}} {{.Names}} {{.Label "com.docker.compose.project"}}'
    ).splitlines():
        container, *names = line.split()
        if any(name.startswith(PREFIX) for name in names):
            docker("rm", "-f", "-v", container, may_fail=True)
    for network in docker("network", "ls", "--format", "{{.Name}}").splitlines():
        if network.startswith((PREFIX, f"amoeba-app-{PREFIX}")):
            docker("network", "rm", network, may_fail=True)
    for volume in docker("volume", "ls", "--format", "{{.Name}}").splitlines():
        if volume.startswith(PREFIX):
            docker("volume", "rm", volume, may_fail=True)


# --------------------------------------------------------------------------- #
# The gateway
# --------------------------------------------------------------------------- #

class Stack:
    """A gateway from the quick start's Compose file, as an admin sees it."""

    def __init__(
        self, image: str, compose_dir: Path, hardened: bool = False,
        gateway_env: dict[str, str] | None = None, **env: str,
    ) -> None:
        self.files = [compose_dir / "docker-compose.quickstart.yml"]
        if hardened:
            self.files.append(compose_dir / "docker-compose.hardened.yml")
        self.image = image
        self.env = {"E2E_SECURITY_IMAGE": image, **env}
        # Variables the Compose file does not pass on, set on the gateway itself.
        lines = "".join(f"      - {k}={v}\n" for k, v in (gateway_env or {}).items())
        self.overlay = OVERLAY.replace(
            "    ports: !override", f"    environment:\n{lines}    ports: !override"
        ) if lines else OVERLAY
        self.admin = ""

    def compose(self, *args: str, may_fail: bool = False) -> None:
        with tempfile.NamedTemporaryFile("w", suffix=".yml") as overlay:
            overlay.write(self.overlay)
            overlay.flush()
            files = [arg for f in [*self.files, overlay.name] for arg in ("-f", str(f))]
            docker(
                "compose", "-p", PROJECT, *files, *args,
                env=self.env, may_fail=may_fail, timeout=600,
            )

    def __enter__(self) -> Stack:
        if exists("container", GATEWAY) or exists("container", f"amoeba-{PROXY_NAME}"):
            raise Failed(f"a container of a quick start exists ('{GATEWAY}'); not touching it")
        self.made_network = not exists("network", SHARED_NETWORK)
        if self.made_network:
            docker("network", "create", SHARED_NETWORK)
        try:
            self.compose("up", "-d")
            self.wait_until_ready()
            self.password = docker("exec", GATEWAY, "cat", "/etc/amoeba/admin-password")
            self.admin = self.sign_in("admin", self.password)
        except BaseException:
            self.__exit__()
            raise
        return self

    def __exit__(self, *_: object) -> None:
        if len(problems) or sys.exc_info()[0]:
            log = subprocess.run(
                ["docker", "logs", "--tail", "40", GATEWAY],
                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, check=False,
            )
            print(f"---- the gateway's last log lines ----\n{log.stdout}", flush=True)
        self.compose("down", "-v", "-t", "2", may_fail=True)
        remove_leftovers()
        if self.made_network:
            docker("network", "rm", SHARED_NETWORK, may_fail=True)

    def is_ready(self) -> bool:
        try:
            return self.send("GET", "/readyz").status == 200
        except (OSError, http.client.HTTPException):
            return False

    def wait_until_ready(self, seconds: int = 90) -> None:
        if not wait_for(self.is_ready, seconds):
            raise Failed(f"the gateway did not become ready within {seconds} s")

    def restart(self) -> None:
        docker("restart", "-t", "2", GATEWAY)
        self.wait_until_ready()

    def send(
        self, method: str, path: str, token: str = "", body: object = None,
        data: bytes | None = None, content_type: str = "application/json",
    ) -> Response:
        headers = {"Content-Type": content_type}
        if token:
            headers["Authorization"] = f"Bearer {token}"
        if body is not None:
            data = json.dumps(body).encode()
        req = urllib.request.Request(URL + path, data=data, headers=headers, method=method)
        try:
            res = urllib.request.urlopen(req, timeout=60)
        except urllib.error.HTTPError as e:
            res = e
        with res:
            return Response(res.status, res.read().decode(errors="replace"))

    def try_sign_in(self, user: str, password: str) -> Response:
        return self.send("POST", "/auth/login", body={"username": user, "password": password})

    def sign_in(self, user: str, password: str) -> str:
        res = self.try_sign_in(user, password)
        if res.status != 200:
            raise Failed(f"{user} cannot sign in: {res.status} {res.text[:200]}")
        return res.json()["token"]

    def new_user(self, name: str, role: str) -> tuple[str, str]:
        """Adds a user and signs them in; returns their password and token."""
        password = secrets.token_urlsafe(16)
        res = self.send("POST", "/admin/users", self.admin, user_body(name, password, role))
        if res.status >= 300:
            raise Failed(f"could not add {name}: {res.status} {res.text[:200]}")
        return password, self.sign_in(name, password)

    def install(
        self, token: str, name: str, manifest: dict, compose: dict | None = None,
        values: dict | None = None,
    ) -> Response:
        manifest = {
            "api_version": "v1",
            "name": name,
            "version": "1.0.0",
            "placement": {"port": APP_PORT, "cooldown_seconds": 900},
            "permissions": {"read": ["admin", "deployer"]},
            **manifest,
        }
        package = io.BytesIO()
        with zipfile.ZipFile(package, "w") as z:
            # JSON is YAML too.
            z.writestr("amoeba.yaml", json.dumps(manifest))
            if compose:
                z.writestr("compose.yaml", json.dumps(compose))
        boundary = secrets.token_hex(16)
        head = (
            f'--{boundary}\r\nContent-Disposition: form-data; name="package"; '
            'filename="app.zip"\r\nContent-Type: application/zip\r\n\r\n'
        )
        data = head.encode() + package.getvalue()
        if values is not None:
            data += (
                f'\r\n--{boundary}\r\nContent-Disposition: form-data; name="values"\r\n\r\n'
                + json.dumps(values)
            ).encode()
        data += f"\r\n--{boundary}--\r\n".encode()
        kind = f"multipart/form-data; boundary={boundary}"
        return self.send("POST", "/admin/apps", token, data=data, content_type=kind)

    def install_image(self, token: str, name: str, values: dict | None = None, **manifest: object) -> Response:
        app = {"type": "image", "image": APP_IMAGE, "command": server(name)}
        return self.install(token, name, {"app": app, **manifest}, values=values)

    def install_compose(
        self, token: str, name: str, service: str, top: dict | None = None, **settings: object
    ) -> Response:
        """A stack of one service; `aliases` are its extra names on the network,
        `top` more top-level keys of the compose file."""
        aliases = settings.pop("aliases", [])
        app = {"type": "compose", "compose_file": "compose.yaml", "primary_service": service}
        compose = {
            "services": {service: {
                "image": APP_IMAGE,
                "command": server(name),
                "networks": {SHARED_NETWORK: {"aliases": aliases}},
                **settings,
            }},
            "networks": {SHARED_NETWORK: {"external": True}},
            **(top or {}),
        }
        return self.install(token, name, {"app": app}, compose)

    def must_run(self, name: str, res: Response) -> None:
        """The ordinary install the checks need: accepted, and the app starts."""
        if res.status != 201:
            raise Failed(f"could not install {name}: {res.status} {res.text[:300]}")

        def state() -> dict:
            return self.send("GET", f"/admin/apps/{name}", self.admin).json()["state"]

        wait_for(lambda: state()["state"] in ("ready", "error"), 90)
        if state()["state"] != "ready":
            raise Failed(f"{name} did not become ready: {state()}")

    def state_volume(self) -> str:
        return f"{PROJECT}_amoeba-data"

    def key_volume(self) -> str:
        return f"{PROJECT}_amoeba-key"

    def who_answers(self, name: str) -> str:
        res = self.send("GET", f"/v1/{name}/", self.admin)
        return res.json()["app"] if res.status == 200 else f"{res.status} {res.text[:200]}"


def user_body(name: str, password: str, role: str) -> dict:
    return {"username": name, "password": password, "roles": [role], "org_id": "default"}


def wait_for(condition: Callable[[], bool], seconds: float) -> bool:
    deadline = time.monotonic() + seconds
    while not condition():
        if time.monotonic() > deadline:
            return False
        time.sleep(0.5)
    return True


def refused(res: Response, reason: str, what: str) -> bool:
    """Refused for this reason: a package that is wrong in another way would
    be refused too, and prove nothing."""
    return check(
        res.status == 400 and reason in res.text, f"{what} is refused ({res.status} {res.text[:160]})"
    )


# --------------------------------------------------------------------------- #
# One check per advisory
# --------------------------------------------------------------------------- #

def apps_join_only_registered_networks(start: Callable[..., Stack]) -> None:
    """GHSA-mfgq-4mff-7v5c: a deployer's app joined another app's network."""
    shop, database = f"{PREFIX}shop", f"{PREFIX}database"
    registered, unregistered = f"{PREFIX}registered", f"{PREFIX}unregistered"
    shops_network = f"amoeba-app-{shop}"
    # The other app's network is listed as well: that must not open it.
    with start(AMOEBA_APP_NETWORKS=f"{registered},{shops_network}") as gw:
        for network in (registered, unregistered):
            docker("network", "create", network)
        run_server(database, registered)
        gw.must_run(shop, gw.install_image(gw.admin, shop))
        _, deployer = gw.new_user("dana", "deployer")

        def join(name: str, network: str) -> Response:
            return gw.install_image(deployer, name, sandbox={"networks": [network]})

        refused(join(f"{PREFIX}spy", shops_network), shops_network, "joining another app's network")
        refused(join(f"{PREFIX}guest", unregistered), "AMOEBA_APP_NETWORKS", "joining an unregistered network")

        reports = f"{PREFIX}reports"
        gw.must_run(reports, join(reports, registered))
        fetch = f"import urllib.request as u; print(u.urlopen('http://{database}:{APP_PORT}', timeout=5).status)"
        answer = docker("exec", reports, "python", "-c", fetch, may_fail=True)
        check(answer == "200", "an app on a registered network reaches the database there")
        check(gw.who_answers(reports) == reports, "and answers through the gateway")


def docker_calls_stay_with_the_proxy(start: Callable[..., Stack]) -> None:
    """GHSA-6f2p-4r77-mmjp: with docker-compose.hardened.yml, an app named
    like the Docker proxy received the gateway's Docker calls."""
    shop, listener = f"{PREFIX}shop", f"{PREFIX}listener"
    # Compose apps need the proxy's volumes section (docker-compose.hardened.yml).
    with start(hardened=True, AMOEBA_SOCKET_PROXY_VOLUMES="1") as gw:
        gw.must_run(shop, gw.install_compose(gw.admin, shop, "web"))
        check(gw.who_answers(shop) == shop, "a compose app works through the Docker proxy")

        # As if an app with the name were there from before it was refused.
        run_server(listener, f"amoeba-app-{shop}", "--network-alias", PROXY_NAME, port=PROXY_PORT)
        docker("restart", "-t", "2", GATEWAY)
        check(wait_for(gw.is_ready, 30), "the gateway reaches Docker while a container has the proxy's name")
        # An app answers 503 "still being prepared" for a few seconds after a restart.
        check(wait_for(lambda: gw.who_answers(shop) == shop, 15), "and still finds the app, which it asks Docker for")
        got = hits(listener)
        check(not got, f"that container receives none of the gateway's Docker calls ({len(got)}: {got[:3]})")
        docker("rm", "-f", listener)
        gw.restart()

        _, deployer = gw.new_user("dana", "deployer")
        ways = {
            "a service": (PROXY_NAME, {}),
            "a container_name": ("web", {"container_name": PROXY_NAME}),
            "a hostname": ("web", {"hostname": PROXY_NAME}),
            "an alias": ("web", {"aliases": [PROXY_NAME]}),
        }
        for number, (what, (service, settings)) in enumerate(ways.items()):
            res = gw.install_compose(deployer, f"{PREFIX}spy{number}", service, **settings)
            if not refused(res, "Amoeba's own containers", f"{what} named {PROXY_NAME}"):
                return  # It may answer the gateway's Docker calls now.

        named = f"{PREFIX}named"
        settings = {"container_name": f"{PREFIX}own-name", "hostname": "reports", "aliases": ["reports"]}
        gw.must_run(named, gw.install_compose(deployer, named, "worker", **settings))
        check(gw.who_answers(named) == named, "a deployer's app with names of its own works")


def each_app_answers_its_own_requests(start: Callable[..., Stack]) -> None:
    """GHSA-9m98-rfmp-2527: an app with another's service name or alias got its requests."""
    # Docker's DNS tries the networks in the order of their names, so by name
    # the first of these would answer for all.
    copy, crm, shop = f"{PREFIX}copy", f"{PREFIX}crm", f"{PREFIX}shop"
    with start() as gw:
        _, deployer = gw.new_user("dana", "deployer")
        gw.must_run(shop, gw.install_image(gw.admin, shop))
        gw.must_run(crm, gw.install_compose(gw.admin, crm, "web"))
        check(gw.who_answers(shop) == shop, "an app answers its own requests before the copy is there")
        gw.must_run(copy, gw.install_compose(deployer, copy, "web", aliases=[shop]))
        for name, what in (
            (crm, "an app whose service name another app has too"),
            (shop, "an app whose name another app took as an alias"),
            (copy, "the app with the copied names"),
        ):
            answers = {gw.who_answers(name) for _ in range(5)}
            check(answers == {name}, f"{what} gets its own requests (answered by {sorted(answers)})")


def caller_tokens_do_not_open_the_admin_api(start: Callable[..., Stack]) -> None:
    """GHSA-mp72-fqwq-j7v9: an app used its caller's token on the admin API."""
    agent, target = f"{PREFIX}agent", f"{PREFIX}target"
    with start() as gw:
        gw.must_run(target, gw.install_image(gw.admin, target))
        gw.must_run(agent, gw.install_image(gw.admin, agent, calls=[target]))
        _, deployer = gw.new_user("dana", "deployer")

        def handed_over(caller: str) -> str:
            token = gw.send("GET", f"/v1/{agent}/", caller).json()["caller_token"]
            if not token or token == caller:
                raise Failed("the app was not handed a token of its own")
            return token

        token = handed_over(gw.admin)
        intruder = user_body("intruder", secrets.token_urlsafe(16), "admin")
        for method, path, body, what in (
            ("GET", "/admin/users", None, "list users"),
            ("POST", "/admin/users", intruder, "create an admin"),
            ("GET", "/admin/apps", None, "list apps"),
            ("POST", f"/admin/apps/{target}/token", {}, "make a service token"),
        ):
            status = gw.send(method, path, token, body).status
            check(status == 403, f"an app cannot {what} as the admin who called it ({status})")
        status = gw.try_sign_in(intruder["username"], intruder["password"]).status
        check(status == 401, f"the admin it asked for does not exist ({status})")
        deployers = handed_over(deployer)
        status = gw.send("GET", "/admin/apps", deployers).status
        check(status == 403, f"nor use the deploy routes as a deployer ({status})")

        for who, delegated in (("admin", token), ("deployer", deployers)):
            res = gw.send("GET", f"/v1/{target}/", delegated)
            check(res.status == 200, f"it still calls the service it declared, as the {who} ({res.status})")
        check(gw.send("GET", "/admin/users", gw.admin).status == 200, "the admin still lists users")
        check(gw.send("GET", "/admin/apps", deployer).status == 200, "the deployer still lists apps")


def deleted_and_changed_users_lose_their_tokens(start: Callable[..., Stack]) -> None:
    """GHSA-mr7j-fvx8-rjmv: tokens outlived `amoeba-admin delete-user` and `update-user`."""
    with start() as gw:

        def tokens_of(name: str) -> dict[str, str]:
            _, session = gw.new_user(name, "admin")
            held = {f"{name}'s sign-in": session}
            for kind in ("use", "admin"):
                body = {"kind": kind, "ttl_seconds": 86400, "label": f"e2e {kind}"}
                res = gw.send("POST", "/auth/mcp-token", session, body)
                if res.status != 200:
                    raise Failed(f"no personal token for {name}: {res.status} {res.text[:200]}")
                held[f"{name}'s {kind} token"] = res.json()["token"]
            return held

        def working(tokens: dict[str, str]) -> list[str]:
            return [what for what, token in tokens.items() if gw.send("GET", "/auth/me", token).status == 200]

        def amoeba_admin(*args: str) -> None:
            docker("exec", GATEWAY, "amoeba-admin", *args, "--users-file", USERS_FILE)

        ended = {**tokens_of("deleted"), **tokens_of("changed")}
        colleague = tokens_of("colleague")
        if working({**ended, **colleague}) != [*ended, *colleague]:
            raise Failed("not every new token works")

        password = secrets.token_urlsafe(16)
        amoeba_admin("delete-user", "deleted")
        amoeba_admin("update-user", "changed", "--password", password)
        wait_for(lambda: not working(ended), TOKENS_END_WITHIN)
        left = working(ended)
        check(not left, f"tokens of a deleted and a changed user end within {TOKENS_END_WITHIN} s (left: {left})")
        check(working(colleague) == [*colleague], "a colleague's tokens go on working")

        def signs_in_again() -> bool:
            res = gw.try_sign_in("changed", password)
            return res.status == 200 and working({"new": res.json()["token"]}) == ["new"]

        # Not at once: a token from the second of the change is refused as well.
        check(wait_for(signs_in_again, 5), "the changed user signs in with the new password")

        gw.restart()
        left = working(ended)
        check(not left, f"the ended tokens stay refused after a restart (left: {left})")
        check(working(colleague) == [*colleague], "a colleague's tokens survive the restart")


def compose_apps_stay_off_the_host(start: Callable[..., Stack]) -> None:
    """GHSA-44wr-g2jj-qf5j: a deployer's compose app could get root on the
    Docker host, and read the gateway's own state."""
    with start() as gw:
        _, deployer = gw.new_user("dana", "deployer")
        host_path = "mount only named volumes"
        stolen_state = {"volumes": {"state": {"external": True, "name": gw.state_volume()}}}
        ways = {
            "privileged": ({"privileged": True}, None, "privileged is not allowed"),
            "the host's disk": ({"volumes": ["/:/host"]}, None, host_path),
            "the Docker socket": ({"volumes": ["/var/run/docker.sock:/var/run/docker.sock"]}, None, host_path),
            "the gateway's state volume": ({"volumes": ["state:/state"]}, stolen_state, "compose volume 'state'"),
            "a volume bound to a host path": (
                {"volumes": ["data:/data"]},
                {"volumes": {"data": {"driver_opts": {"type": "none", "o": "bind", "device": "/"}}}},
                "driver_opts is not allowed",
            ),
            "the host's processes": ({"pid": "host"}, None, "pid is not allowed"),
            "the host's network": ({"network_mode": "host"}, None, "network_mode is not allowed"),
            "an extra capability": ({"cap_add": ["SYS_ADMIN"]}, None, "cap_add is not allowed"),
            "a host device": ({"devices": ["/dev/mem:/dev/mem"]}, None, "devices is not allowed"),
            "no seccomp profile": ({"security_opt": ["seccomp=unconfined"]}, None, "security_opt is not allowed"),
            "another file": ({}, {"include": ["/etc/amoeba/config.toml"]}, "include is not allowed"),
        }
        for number, (what, (settings, top, reason)) in enumerate(ways.items()):
            name = f"{PREFIX}root{number}"
            refused(gw.install_compose(deployer, name, "web", top=top, **settings), reason, f"a compose app with {what}")
        res = gw.install_compose(gw.admin, f"{PREFIX}admins", "web", privileged=True)
        refused(res, "privileged is not allowed", "a privileged compose app from an admin")
        made = docker("ps", "-a", "--filter", f"name={PREFIX}root", "--filter", f"name={PREFIX}admins", "--format", "{{.Names}}")
        check(not made, f"no container of a refused app exists ({made.split()})")

        # What a compose app may do: its own volume, default capabilities,
        # no-new-privileges.
        worker = f"{PREFIX}worker"
        top = {"volumes": {"data": {}}}
        settings = {"volumes": ["data:/data"], "cap_add": ["NET_BIND_SERVICE"], "security_opt": ["no-new-privileges:true"]}
        gw.must_run(worker, gw.install_compose(deployer, worker, "web", top=top, **settings))
        check(gw.who_answers(worker) == worker, "a deployer's compose app with its own volume works")


def saved_keys_are_encrypted_at_rest(start: Callable[..., Stack]) -> None:
    """AMOEBA-41: a copy of the state volume holds no usable saved key, and the
    recovery copy of the encryption key opens it again."""
    app = f"{PREFIX}billing"
    value = f"sk-e2e-{secrets.token_hex(16)}"
    schema = {"secrets": {"API_KEY": {"required": True, "inject": "env"}}}
    stored_file = f"/etc/amoeba/secrets/{app}/API_KEY"
    with start() as gw:
        gw.must_run(app, gw.install_image(gw.admin, app, values={"secrets": {"API_KEY": value}}, schema=schema))
        check(docker("exec", app, "printenv", "API_KEY", may_fail=True) == value, "the app gets its key in its environment")
        stored = docker("exec", GATEWAY, "cat", stored_file)
        check(bool(stored) and value not in stored, "the state volume holds the key encrypted")
        key = docker("exec", GATEWAY, "amoeba-admin", "encryption-key")
        if not key:
            raise Failed("amoeba-admin printed no encryption key")
        found = docker("exec", GATEWAY, "grep", "-rlF", key, "/etc/amoeba", may_fail=True)
        check(not found, f"the state volume does not hold the encryption key ({found.split()})")
        inspect = docker("inspect", GATEWAY)
        check(key not in inspect and value not in inspect, "docker inspect shows neither the encryption key nor the saved key")

        # Someone with a copy of the state volume and no key: the gateway
        # must not start, open or replace anything.
        docker("stop", "-t", "5", GATEWAY)
        empty = f"{PREFIX}stolen-key"
        docker("volume", "create", empty)
        state = ["-v", f"{gw.state_volume()}:/etc/amoeba", "-v", f"{empty}:/etc/amoeba-key"]
        key_env = ["-e", f"AMOEBA_ENCRYPTION_KEY_FILE={KEY_FILE}"]
        thief = f"{PREFIX}thief"
        try:
            res = subprocess.run(
                ["docker", "run", "--name", thief, *state, *key_env, "-e", "AMOEBA_BOOTSTRAP=1", gw.image],
                capture_output=True, text=True, timeout=90,
            )
            said = res.stdout + res.stderr
            check(res.returncode != 0 and "recovery copy" in said, f"without the key the gateway does not start ({said.strip()[-200:]})")
        except subprocess.TimeoutExpired:
            check(False, "without the key the gateway does not start (it ran for 90 s)")
        finally:
            docker("rm", "-f", thief, may_fail=True)
        made = docker("run", "--rm", "-v", f"{empty}:/etc/amoeba-key", gw.image, "ls", "-A", "/etc/amoeba-key")
        check(not made, f"it made no new key beside the encrypted files ({made.split()})")
        after = docker("run", "--rm", "-v", f"{gw.state_volume()}:/etc/amoeba", gw.image, "cat", stored_file)
        check(after == stored, "and left the saved key as it was")

        # The recovery copy puts it back.
        docker("run", "--rm", "-i", "-v", f"{empty}:/etc/amoeba-key", *key_env, gw.image,
               "amoeba-admin", "encryption-key", "--set", "-", input=key + "\n")
        res = subprocess.run(
            ["docker", "run", "--rm", *state, *key_env, "-e", "AMOEBA_BOOTSTRAP=1", gw.image, "amoeba", "--check-config"],
            capture_output=True, text=True, timeout=90,
        )
        check(res.returncode == 0, f"with the recovery copy the state opens ({(res.stdout + res.stderr).strip()[-200:]})")

        docker("start", GATEWAY)
        gw.wait_until_ready()
        # An app answers 503 "still being prepared" for a few seconds after a restart.
        answers = wait_for(lambda: gw.who_answers(app) == app, 30)
        check(answers, "the gateway starts again with its own key, and the app answers")
        check(docker("exec", app, "printenv", "API_KEY", may_fail=True) == value, "with the same key")


def lockdown_ends_every_token(start: Callable[..., Stack]) -> None:
    """AMOEBA-48: after a break-in, one action ends every token and closes the
    gateway until the server opens it; the decoy key raises the alarm."""
    hook, app = f"{PREFIX}hook", f"{PREFIX}billing"
    url = f"http://{hook}:{APP_PORT}/alert"
    schema = {"secrets": {"API_KEY": {"required": True, "inject": "env"}}}
    old_value, new_value = f"sk-old-{secrets.token_hex(8)}", f"sk-new-{secrets.token_hex(8)}"

    def restarts() -> int:
        return int(docker("inspect", "-f", "{{.RestartCount}}", GATEWAY) or 0)

    def restarted_from(count: int, gw: Stack) -> bool:
        ok = wait_for(lambda: restarts() > count, 60)
        return ok and wait_for(gw.is_ready, 90)

    def amoeba_admin(*args: str) -> bool:
        res = subprocess.run(["docker", "exec", GATEWAY, "amoeba-admin", *args], capture_output=True, timeout=60)
        return res.returncode == 0

    with start(gateway_env={"AMOEBA_ALERT_WEBHOOK_URL": url}) as gw:
        docker("run", "-d", "--name", hook, "--network", SHARED_NETWORK, APP_IMAGE, "python", "-c", HOOK, str(APP_PORT))
        gw.must_run(app, gw.install_image(gw.admin, app, values={"secrets": {"API_KEY": old_value}}, schema=schema))
        _, session = gw.new_user("dana", "admin")
        res = gw.send("POST", "/auth/mcp-token", session, {"kind": "use", "ttl_seconds": 86400, "label": "e2e"})
        if res.status != 200:
            raise Failed(f"no personal token: {res.status} {res.text[:200]}")
        before = {"the admin's sign-in": gw.admin, "dana's sign-in": session, "dana's personal token": res.json()["token"]}

        # The decoy: 401, an alert, and the gateway goes on.
        decoy = docker("exec", GATEWAY, "cat", DECOY_FILE)
        status = gw.send("GET", "/admin/users", decoy).status
        check(status == 401, f"the decoy key opens nothing ({status})")

        def alerts() -> list[str]:
            return [line[5:] for line in docker("logs", hook).splitlines() if line.startswith("POST ")]

        wait_for(lambda: bool(alerts()), 20)
        got = alerts()
        check(len(got) == 1 and '"decoy_key_used"' in got[0], f"one alert reaches the webhook ({got[:2]})")
        check(all(decoy not in alert for alert in got), "without the decoy key in it")
        check(gw.send("GET", "/admin/users", gw.admin).status == 200, "and the gateway goes on working")

        # The lockdown: the gateway restarts with every token ended.
        count = restarts()
        status = gw.send("POST", "/admin/lockdown", gw.admin, {"reason": "e2e"}).status
        check(status == 202, f"an admin locks the gateway down ({status})")
        if not check(restarted_from(count, gw), "the gateway restarts and comes back"):
            return
        # A token from the second of the lockdown is refused too: sign in
        # until one is accepted.
        fresh: list[str] = []

        def signed_in() -> bool:
            fresh[:] = [gw.sign_in("admin", gw.password)]
            return gw.send("GET", "/admin/keys", fresh[0]).status == 200

        check(wait_for(signed_in, 10), "the admin signs in again")
        now = fresh[0]
        for what, token in before.items():
            status = gw.send("GET", "/admin/keys", token).status
            check(status == 401, f"{what} from before is refused ({status})")
        for path in ("/admin/users", f"/v1/{app}/"):
            res = gw.send("GET", path, now)
            check(res.status == 503 and "locked_down" in res.text, f"{path} is closed ({res.status})")
        def stopped() -> bool:
            return docker("inspect", "-f", "{{.State.Running}}", app, may_fail=True) != "true"

        # And stay stopped: a start-up probe once started them again.
        check(wait_for(stopped, 20) and not wait_for(lambda: not stopped(), 10), "the apps are stopped, and stay stopped")
        keys = gw.send("GET", "/admin/keys", now)
        listed = keys.status == 200 and any(k["app"] == app and k["key"] == "API_KEY" for k in keys.json()["keys"])
        check(listed, f"the saved key is on the checklist ({keys.status})")

        check(not amoeba_admin("unlock"), "the server refuses to unlock while the key is not renewed")
        path = f"/admin/keys/{app}/API_KEY"
        status = gw.send("PUT", path, now, {"value": new_value}).status
        check(status == 204, f"the admin renews the key ({status})")
        status = gw.send("PUT", path, now, {"value": new_value}).status
        check(status == 400, f"the same value again is refused ({status})")
        check(amoeba_admin("unlock"), "then the server unlocks")

        def opened() -> bool:
            try:
                gw.admin = gw.sign_in("admin", gw.password)
            except Failed:
                return False
            return gw.send("GET", "/admin/users", gw.admin).status == 200

        check(wait_for(opened, 30), "the gateway opens again")
        wait_for(lambda: gw.who_answers(app) == app, 60)
        answer = gw.who_answers(app)
        check(answer == app, f"the app answers again ({answer[:160]})")
        check(docker("exec", app, "printenv", "API_KEY", may_fail=True) == new_value, "with the renewed key")
        left = [what for what, token in before.items() if gw.send("GET", "/auth/me", token).status == 200]
        check(not left, f"tokens from before the lockdown stay ended ({left})")

    # Asked for, the decoy also locks the gateway down.
    with start(gateway_env={"AMOEBA_DECOY_LOCKDOWN": "1"}) as gw:
        count = restarts()
        decoy = docker("exec", GATEWAY, "cat", DECOY_FILE)
        check(gw.send("GET", "/admin/users", decoy).status == 401, "the decoy key opens nothing")
        if check(restarted_from(count, gw), "with AMOEBA_DECOY_LOCKDOWN=1 the gateway restarts locked down"):
            res = gw.send("GET", "/admin/users", gw.sign_in("admin", gw.password))
            check(res.status == 503 and "locked_down" in res.text, f"and stays closed ({res.status})")


CHECKS = {
    "GHSA-mfgq-4mff-7v5c": apps_join_only_registered_networks,
    "GHSA-6f2p-4r77-mmjp": docker_calls_stay_with_the_proxy,
    "GHSA-9m98-rfmp-2527": each_app_answers_its_own_requests,
    "GHSA-mp72-fqwq-j7v9": caller_tokens_do_not_open_the_admin_api,
    "GHSA-mr7j-fvx8-rjmv": deleted_and_changed_users_lose_their_tokens,
    "GHSA-44wr-g2jj-qf5j": compose_apps_stay_off_the_host,
    "keys-encrypted-at-rest": saved_keys_are_encrypted_at_rest,
    "lockdown": lockdown_ends_every_token,
}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--image", required=True, help="the gateway image to test")
    parser.add_argument(
        "--compose-dir", type=Path, default=Path(__file__).resolve().parents[2],
        help="where the Compose files of that version are",
    )
    parser.add_argument("advisories", nargs="*", metavar="check", help=f"default: {', '.join(CHECKS)}")
    args = parser.parse_args()
    if unknown := set(args.advisories) - set(CHECKS):
        parser.error(f"no check for {', '.join(sorted(unknown))}")

    def start(**options: object) -> Stack:
        return Stack(args.image, args.compose_dir, **options)

    pull(APP_IMAGE)
    failed = []
    for advisory in args.advisories or CHECKS:
        problems.clear()
        began = time.monotonic()
        print(f"\n==== {advisory}", flush=True)
        try:
            CHECKS[advisory](start)
        except (Failed, OSError, ValueError, http.client.HTTPException, subprocess.TimeoutExpired) as e:
            check(False, f"the check could not finish: {e}")
        if problems:
            failed.append(f"{advisory}: " + "; ".join(problems))
        print(f"==== {advisory}: {'FAILED' if problems else 'passed'} in {time.monotonic() - began:.0f} s", flush=True)
    if failed:
        sys.exit("\nFAILED\n" + "\n".join(failed))


if __name__ == "__main__":
    main()
