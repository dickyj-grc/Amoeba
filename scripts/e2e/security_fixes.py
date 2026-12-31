#!/usr/bin/env python3
"""The five security fixes of 0.2.4, each tried on a real gateway with real
Docker: what the advisory describes must be refused, and the ordinary use next
to it must go on working.

security-e2e.yml runs this on a GitHub runner, and test_security_fixes.py on
the nightly droplet over SSH. Standard library only.

Usage: security_fixes.py --image <gateway image> [--compose-dir <dir>] [GHSA-id ...]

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

def docker(*args: str, may_fail: bool = False, env: dict | None = None, timeout: int = 180) -> str:
    res = subprocess.run(
        ["docker", *args],
        capture_output=True,
        text=True,
        timeout=timeout,
        env={**os.environ, **(env or {})},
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


# --------------------------------------------------------------------------- #
# The gateway
# --------------------------------------------------------------------------- #

class Stack:
    """A gateway from the quick start's Compose file, as an admin sees it."""

    def __init__(self, image: str, compose_dir: Path, hardened: bool = False, **env: str) -> None:
        self.files = [compose_dir / "docker-compose.quickstart.yml"]
        if hardened:
            self.files.append(compose_dir / "docker-compose.hardened.yml")
        self.env = {"E2E_SECURITY_IMAGE": image, **env}
        self.admin = ""

    def compose(self, *args: str, may_fail: bool = False) -> None:
        with tempfile.NamedTemporaryFile("w", suffix=".yml") as overlay:
            overlay.write(OVERLAY)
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

    def install(self, token: str, name: str, manifest: dict, compose: dict | None = None) -> Response:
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
        data = head.encode() + package.getvalue() + f"\r\n--{boundary}--\r\n".encode()
        kind = f"multipart/form-data; boundary={boundary}"
        return self.send("POST", "/admin/apps", token, data=data, content_type=kind)

    def install_image(self, token: str, name: str, **manifest: object) -> Response:
        app = {"type": "image", "image": APP_IMAGE, "command": server(name)}
        return self.install(token, name, {"app": app, **manifest})

    def install_compose(self, token: str, name: str, service: str, **settings: object) -> Response:
        """A stack of one service; `aliases` are its extra names on the network."""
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


CHECKS = {
    "GHSA-mfgq-4mff-7v5c": apps_join_only_registered_networks,
    "GHSA-6f2p-4r77-mmjp": docker_calls_stay_with_the_proxy,
    "GHSA-9m98-rfmp-2527": each_app_answers_its_own_requests,
    "GHSA-mp72-fqwq-j7v9": caller_tokens_do_not_open_the_admin_api,
    "GHSA-mr7j-fvx8-rjmv": deleted_and_changed_users_lose_their_tokens,
}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--image", required=True, help="the gateway image to test")
    parser.add_argument(
        "--compose-dir", type=Path, default=Path(__file__).resolve().parents[2],
        help="where the Compose files of that version are",
    )
    parser.add_argument("advisories", nargs="*", metavar="GHSA-id", help=f"default: {', '.join(CHECKS)}")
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
