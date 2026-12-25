#!/usr/bin/env python3
"""MCP Skills extension (SEP-2640) check against an Amoeba MCP endpoint.

Acts as a Skills-capable client: declares nothing special, reads the
server's capabilities, lists skills, fetches every file of every listed
skill, and verifies each digest, size and the SKILL.md frontmatter against
the listing. Then checks that a skill the caller may not read is absent
from the listing and gets the same error as a skill that does not exist.

    check_skills.py --endpoint http://127.0.0.1:18064/mcp/hub \
        --token-file /tmp/amoeba-conf/reader.token \
        --hidden skill://writing-tone/SKILL.md \
        [--expect skill://odoo-month-end-close/SKILL.md] \
        [--empty-token-file /tmp/amoeba-conf/visitor.token]

Standard library only, plus PyYAML when present (for nested frontmatter).
Exits 1 with a list of failures. `cargo test --test skills_mcp` runs it
against both endpoints of an in-process gateway; point it at a real gateway
with amoeba-skills installed to check a deployment.
"""

import argparse
import hashlib
import json
import re
import sys
import urllib.request

EXTENSION = "io.modelcontextprotocol/skills"
DIGEST = re.compile(r"^sha256:[0-9a-f]{64}$")
MAX_RESOURCES = 512
MAX_TOTAL = 16 * 1024 * 1024

failures = []


def fail(message):
    failures.append(message)
    print(f"FAIL {message}")


def ok(message):
    print(f"ok   {message}")


class Client:
    def __init__(self, endpoint, token):
        self.endpoint = endpoint
        self.token = token
        self.next_id = 0

    def call(self, method, params=None):
        """One JSON-RPC request; returns (result, error)."""
        self.next_id += 1
        body = json.dumps(
            {"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params or {}}
        ).encode()
        request = urllib.request.Request(
            self.endpoint,
            data=body,
            headers={
                "Authorization": f"Bearer {self.token}",
                "Content-Type": "application/json",
                "Accept": "application/json, text/event-stream",
                "MCP-Protocol-Version": "2025-11-25",
            },
        )
        with urllib.request.urlopen(request, timeout=60) as response:
            reply = json.loads(response.read() or b"null")
        return reply.get("result"), reply.get("error")


def frontmatter(text):
    """The YAML frontmatter of a SKILL.md as a dict, or None."""
    if not text.startswith("---\n"):
        return None
    end = text.find("\n---", 4)
    if end < 0:
        return None
    raw = text[4:end]
    try:
        import yaml  # noqa: PLC0415

        return yaml.safe_load(raw)
    except ImportError:
        out = {}
        for line in raw.splitlines():
            if ":" in line and not line.startswith(" "):
                key, value = line.split(":", 1)
                out[key.strip()] = value.strip().strip('"')
        return out


def check_entry(client, entry, where):
    """Validates one listing entry and verifies every file it lists."""
    uri = entry.get("uri", "")
    fm = entry.get("frontmatter")
    resources = entry.get("resources")
    if not uri.endswith("/SKILL.md"):
        fail(f"{where}: entry uri {uri!r} does not end in /SKILL.md")
        return
    name = uri[: -len("/SKILL.md")].rsplit("/", 1)[-1].replace("skill://", "")
    if not isinstance(fm, dict) or fm.get("name") != name or not fm.get("description"):
        fail(f"{where}: {uri}: frontmatter must carry name {name!r} and a description: {fm!r}")
        return
    if not isinstance(resources, list):
        fail(f"{where}: {uri}: resources must be an array (Amoeba never serves 'dynamic')")
        return
    uris = [r.get("uri") for r in resources]
    if uri not in uris:
        fail(f"{where}: {uri}: resources does not list SKILL.md itself")
    if len(set(uris)) != len(uris):
        fail(f"{where}: {uri}: a file is listed twice")
    if len(resources) > MAX_RESOURCES or sum(r.get("size", 0) for r in resources) > MAX_TOTAL:
        fail(f"{where}: {uri}: over the SEP-2640 limits")
    prefix = uri[: -len("SKILL.md")]
    for r in resources:
        file_uri, digest, size = r.get("uri", ""), r.get("digest", ""), r.get("size")
        if not file_uri.startswith(prefix):
            fail(f"{where}: {file_uri} is outside {prefix}")
            continue
        if not DIGEST.match(digest) or not isinstance(size, int):
            fail(f"{where}: {file_uri}: bad digest or size: {digest!r} {size!r}")
            continue
        result, error = client.call("resources/read", {"uri": file_uri})
        if error:
            fail(f"{where}: resources/read {file_uri}: {error}")
            continue
        text = result["contents"][0].get("text", "")
        raw = text.encode()
        if len(raw) != size:
            fail(f"{where}: {file_uri}: read {len(raw)} bytes, listing says {size}")
        actual = "sha256:" + hashlib.sha256(raw).hexdigest()
        if actual != digest:
            fail(f"{where}: {file_uri}: digest {actual} != listed {digest}")
        if file_uri == uri:
            read_fm = frontmatter(text)
            if read_fm != fm:
                fail(f"{where}: {uri}: SKILL.md frontmatter differs from the listing")
    got, error = client.call("skills/get", {"uri": uri})
    if error or got.get("skill") != entry:
        fail(f"{where}: skills/get {uri} differs from the listing: {error or got}")
    root, error = client.call("resources/directory/read", {"uri": uri[: -len("/SKILL.md")]})
    if error or not any(c.get("uri") == uri for c in root.get("resources", [])):
        fail(f"{where}: directory read of the skill root does not list SKILL.md: {error or root}")
    ok(f"{where}: {uri}: {len(resources)} file(s) verified")


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--endpoint", required=True)
    parser.add_argument("--token-file", required=True)
    parser.add_argument("--hidden", action="append", default=[], help="a skill URI this caller must not see")
    parser.add_argument("--expect", action="append", default=[], help="a skill URI this caller must see")
    parser.add_argument("--empty-token-file", help="a caller with no skill granted")
    args = parser.parse_args()
    where = args.endpoint.rsplit("/", 1)[-1] or args.endpoint
    client = Client(args.endpoint, open(args.token_file).read().strip())

    init, error = client.call(
        "initialize",
        {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "skills-check", "version": "1"}},
    )
    if error:
        fail(f"{where}: initialize: {error}")
        return
    caps = init.get("capabilities", {})
    if EXTENSION not in caps.get("extensions", {}):
        fail(f"{where}: capabilities do not declare {EXTENSION}: {caps}")
        return
    if "resources" not in caps:
        fail(f"{where}: the extension requires the resources capability")
    directory = caps["extensions"][EXTENSION].get("directoryRead") is True
    ok(f"{where}: declares {EXTENSION} (directoryRead={directory})")

    listing, error = client.call("skills/list")
    if error:
        fail(f"{where}: skills/list: {error}")
        return
    entries = listing.get("skills", [])
    listed = [e.get("uri") for e in entries]
    ok(f"{where}: skills/list: {listed}")
    for uri in args.expect:
        if uri not in listed:
            fail(f"{where}: {uri} should be listed")
    for entry in entries:
        check_entry(client, entry, where)

    for uri in args.hidden:
        if uri in listed:
            fail(f"{where}: {uri} is listed to a caller without the grant")
        missing = re.sub(r"skill://[^/]+/", "skill://no-such-skill-xyz/", uri)
        for method in ("skills/get", "resources/read"):
            _, hidden_error = client.call(method, {"uri": uri})
            _, missing_error = client.call(method, {"uri": missing})
            if not hidden_error or not missing_error:
                fail(f"{where}: {method}: expected errors, got {hidden_error} / {missing_error}")
                continue
            same = hidden_error.get("code") == missing_error.get("code") == -32602 and hidden_error.get(
                "message", ""
            ).replace(uri, "<uri>") == missing_error.get("message", "").replace(missing, "<uri>")
            if same:
                ok(f"{where}: {method} {uri}: same error as an unknown skill")
            else:
                fail(f"{where}: {method}: hidden {hidden_error} differs from unknown {missing_error}")

    if args.empty_token_file:
        empty = Client(args.endpoint, open(args.empty_token_file).read().strip())
        listing, error = empty.call("skills/list")
        if error or listing.get("skills"):
            fail(f"{where}: a caller with no grant sees {error or listing}")
        else:
            ok(f"{where}: a caller with no grant sees no skills")


if __name__ == "__main__":
    main()
    if failures:
        print(f"\n{len(failures)} failure(s)")
        sys.exit(1)
    print("\nall skills checks passed")
