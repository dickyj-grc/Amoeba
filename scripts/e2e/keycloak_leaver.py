#!/usr/bin/env python3
"""Someone leaves: their Keycloak account is disabled, no one touches Amoeba,
and every token they kept must stop working, while a colleague's go on.

test_leaver.py runs this on the droplet over SSH. The gateway and the person's
browser have to reach Keycloak at one address, and the gateway accepts plain
http only for localhost. Standard library only; the first failed check ends it.

Usage: keycloak_leaver.py [gateway URL] [Keycloak URL]
"""

from __future__ import annotations

import base64
import hashlib
import html
import json
import re
import secrets
import sys
import time
import urllib.error
import urllib.request
from http.cookiejar import CookieJar, DefaultCookiePolicy
from typing import NamedTuple
from urllib.parse import parse_qs, urlencode, urljoin, urlsplit

GATEWAY = sys.argv[1] if len(sys.argv) > 1 else "http://localhost"
KEYCLOAK = sys.argv[2] if len(sys.argv) > 2 else "http://localhost:8081"
REALM = f"{KEYCLOAK}/admin/realms/amoeba"
# Where Claude would wait for its code on the person's computer.
CALLBACK = "http://127.0.0.1:33418/callback"
# leaver_check_minutes in e2e-cloud-init.sh, and at most a minute more.
LIMIT_SECONDS = 60 + 60


class Response(NamedTuple):
    status: int
    url: str
    location: str
    text: str

    def json(self) -> dict:
        return json.loads(self.text)


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


class Browser:
    """Keeps cookies as a person's browser does, and stops at each redirect."""

    def __init__(self) -> None:
        # Browsers send Secure cookies to http://localhost too.
        jar = CookieJar(DefaultCookiePolicy(secure_protocols=("http", "https")))
        self.opener = urllib.request.build_opener(
            NoRedirect, urllib.request.HTTPCookieProcessor(jar)
        )

    def send(self, url: str, token: str = "", form=None, body=None, method=None) -> Response:
        headers = {"Authorization": f"Bearer {token}"} if token else {}
        data = None
        if form is not None:
            data = urlencode(form).encode()
        elif body is not None:
            data = json.dumps(body).encode()
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(url, data=data, headers=headers, method=method)
        try:
            res = self.opener.open(req, timeout=30)
        except urllib.error.HTTPError as e:
            res = e
        with res:
            text = res.read().decode(errors="replace")
            return Response(res.status, url, res.headers.get("Location") or "", text)


def check(ok: bool, what: str) -> None:
    if not ok:
        sys.exit(f"FAILED: {what}")
    print(f"ok: {what}", flush=True)


# --------------------------------------------------------------------------- #
# Keycloak, as its admin
# --------------------------------------------------------------------------- #

def keycloak_admin(path: str, body=None, method=None) -> Response:
    """Calls Keycloak's admin API; its tokens last a minute, so one per call."""
    api = Browser()
    grant = {"grant_type": "password", "client_id": "admin-cli", "username": "admin", "password": "admin"}
    login = api.send(f"{KEYCLOAK}/realms/master/protocol/openid-connect/token", form=grant)
    return api.send(path, token=login.json()["access_token"], body=body, method=method)


def wait_for_keycloak(seconds: int = 240) -> None:
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        try:
            if Browser().send(f"{KEYCLOAK}/realms/master").status == 200:
                return
        except OSError:
            pass
        time.sleep(2)
    sys.exit("FAILED: Keycloak did not start")


def create_realm(people: list[str], password: str) -> None:
    """A company whose people are admins of Amoeba, and Amoeba as its app."""
    keycloak_admin(REALM, method="DELETE")
    realm = {
        "realm": "amoeba",
        "enabled": True,
        "roles": {"realm": [{"name": "admin"}, {"name": "analyst"}]},
        "clients": [{
            "clientId": "amoeba",
            "secret": "only-for-this-test",
            "redirectUris": [f"{GATEWAY}/auth/oidc/keycloak/callback"],
            # Keycloak leaves roles out of the ID token unless told otherwise.
            "protocolMappers": [{
                "name": "realm roles in the ID token",
                "protocol": "openid-connect",
                "protocolMapper": "oidc-usermodel-realm-role-mapper",
                "config": {
                    "claim.name": "realm_access.roles",
                    "jsonType.label": "String",
                    "multivalued": "true",
                    "id.token.claim": "true",
                },
            }],
        }],
        "users": [{
            "username": person,
            "enabled": True,
            "email": f"{person}@corp.example",
            "emailVerified": True,
            "firstName": "Someone",
            "lastName": "Working",
            "credentials": [{"type": "password", "value": password}],
            "realmRoles": ["admin", "analyst", "offline_access"],
        } for person in people],
    }
    res = keycloak_admin(f"{KEYCLOAK}/admin/realms", body=realm)
    check(res.status == 201, f"Keycloak has a realm for the test ({res.status} {res.text[:200]})")


def set_enabled(person: str, enabled: bool) -> None:
    user = keycloak_admin(f"{REALM}/users?username={person}&exact=true").json()[0]
    user["enabled"] = enabled
    res = keycloak_admin(f"{REALM}/users/{user['id']}", body=user, method="PUT")
    check(res.status == 204, f"Keycloak {'enabled' if enabled else 'disabled'} {person}")


# --------------------------------------------------------------------------- #
# The person at their browser
# --------------------------------------------------------------------------- #

def through_keycloak(browser: Browser, res: Response, person: str, password: str, until: str) -> str:
    """Follows a sign-in, filling in Keycloak's form, to an address starting with `until`."""
    for _ in range(10):
        if res.status in (302, 303):
            target = urljoin(res.url, res.location)
            if target.startswith(until):
                return target
            res = browser.send(target)
            continue
        form = re.search(r'<form[^>]*id="kc-form-login"[^>]*action="([^"]+)"', res.text)
        if not form:
            break
        res = browser.send(html.unescape(form[1]), form={"username": person, "password": password})
    page = " ".join(re.sub(r"<[^>]+>", " ", res.text).split())
    sys.exit(f"FAILED: the sign-in stopped at {res.url}: {res.status} {page[:300]}")


def sign_in(person: str, password: str) -> str:
    """Signs in on the console and returns its token."""
    browser = Browser()
    start = browser.send(f"{GATEWAY}/auth/oidc/keycloak/start")
    until = f"{GATEWAY}/#amoeba_token="
    return through_keycloak(browser, start, person, password, until)[len(until):].split("&")[0]


def mint(console: str, kind: str) -> str:
    body = {"ttl_seconds": 86400, "kind": kind, "label": f"e2e {kind}"}
    res = Browser().send(f"{GATEWAY}/auth/mcp-token", token=console, body=body)
    check(res.status == 200, f"made a personal {kind} token")
    return res.json()["token"]


def connect_claude(person: str, password: str) -> dict:
    """Connects a desktop AI app to the tool hub; returns its client ID and tokens."""
    browser = Browser()
    client = browser.send(
        f"{GATEWAY}/oauth/register", body={"client_name": "Claude", "redirect_uris": [CALLBACK]}
    ).json()["client_id"]
    verifier = secrets.token_urlsafe(48)
    challenge = base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest()).rstrip(b"=")
    consent = browser.send(
        f"{GATEWAY}/oauth/authorize",
        form={
            "response_type": "code",
            "client_id": client,
            "redirect_uri": CALLBACK,
            "code_challenge": challenge.decode(),
            "code_challenge_method": "S256",
            "state": "e2e",
            "resource": f"{GATEWAY}/mcp/hub",
            "decision": "idp:keycloak",
        },
    )
    back = through_keycloak(browser, consent, person, password, CALLBACK)
    code = parse_qs(urlsplit(back).query).get("code", [""])[0]
    res = redeem(
        client, grant_type="authorization_code", code=code, redirect_uri=CALLBACK, code_verifier=verifier
    )
    check(res.status == 200, "connected Claude to the tool hub")
    return {"client_id": client, **res.json()}


def redeem(client: str, **form: str) -> Response:
    return Browser().send(f"{GATEWAY}/oauth/token", form={"client_id": client, **form})


def collect_tokens(person: str, password: str) -> tuple[dict, dict]:
    """One token of each kind, as someone at work gets them, and Claude's connection."""
    console = sign_in(person, password)
    claude = connect_claude(person, password)
    tokens = {
        "console": console,
        "use": mint(console, "use"),
        "admin": mint(console, "admin"),
        "Claude": claude["access_token"],
    }
    check(all(accepted(n, t) for n, t in tokens.items()), f"every token of {person} works")
    return tokens, claude


def accepted(name: str, token: str) -> bool:
    """Uses the token for what it is for."""
    if name == "Claude":
        body = {"jsonrpc": "2.0", "id": 1, "method": "tools/list"}
        res = Browser().send(f"{GATEWAY}/mcp/hub", token=token, body=body)
    else:
        path = "/admin/users" if name == "admin" else "/auth/me"
        res = Browser().send(GATEWAY + path, token=token)
    if res.status not in (200, 401):
        sys.exit(f"FAILED: the {name} token got {res.status} {res.text[:200]}")
    return res.status == 200


def refresh(claude: dict) -> Response:
    grant = {"grant_type": "refresh_token", "refresh_token": claude["refresh_token"]}
    return redeem(claude["client_id"], **grant)


def wait_until_refused(tokens: dict) -> None:
    """Tries every token over and over: one used after the limit must be refused."""
    left = time.monotonic()
    working = dict(tokens)
    while working:
        for name, token in list(working.items()):
            asked = time.monotonic() - left
            if not accepted(name, token):
                del working[name]
                print(f"ok: the {name} token was refused after {asked:.1f} s", flush=True)
            elif asked > LIMIT_SECONDS:
                sys.exit(f"FAILED: the {name} token still worked after {asked:.1f} s")
        time.sleep(0.5)


def main() -> None:
    run, password = secrets.token_hex(4), secrets.token_urlsafe(16)
    person, colleague = f"leaver-{run}", f"colleague-{run}"
    wait_for_keycloak()
    create_realm([person, colleague], password)

    kept, claude = collect_tokens(person, password)
    before = Browser().send(f"{GATEWAY}/auth/me", token=kept["console"]).json()
    others, others_claude = collect_tokens(colleague, password)

    set_enabled(person, False)
    wait_until_refused(kept)
    res = refresh(claude)
    check(res.status == 400, f"Claude cannot refresh its connection ({res.status})")
    check(all(accepted(n, t) for n, t in others.items()), "every token of the colleague still works")
    check(refresh(others_claude).status == 200, "and so does their Claude connection")

    set_enabled(person, True)
    again = sign_in(person, password)
    after = Browser().send(f"{GATEWAY}/auth/me", token=again)
    check(after.status == 200, "enabled again, they can sign in and the new token works")
    same = ("sub", "org_id", "roles")
    check(all(after.json()[k] == before[k] for k in same), f"it is the same account: {[before[k] for k in same]}")
    check(not any(accepted(n, t) for n, t in kept.items()), "no token from before came back")


if __name__ == "__main__":
    main()
