---
lat:
  require-code-mention: true
---
# Security

Cross-cutting safeguards that more than one feature relies on. [[security-classes]] maps the attack classes they answer.

## URL guard

Any URL someone else chose is fetched through one guard, so a client, manifest or request cannot point the gateway at its own network or cloud metadata.

[[src/net/url_guard.rs#fetch]] allows HTTPS only, no credentials or fragment, an optional host allow list, and refuses the URL if any resolved address is not public ([[src/net/url_guard.rs#is_public_ip]]). It connects to the address it checked ([[src/net/url_guard.rs#pinned_client]]), so a DNS answer that changes in between cannot slip through, and it follows no redirects, uses no proxy, times out after 5 seconds and stops at 64 KB by default.

### Private addresses are refused

Loopback, private, link-local, carrier-grade NAT, unique local, documentation, reserved and NAT64 addresses, and IPv4 written as IPv6, are all refused.

### Git sources are pinned

A Git URL for a source build must pass the same checks; git is then run with the checked address pinned (`http.curloptResolve`), redirects off and only HTTPS allowed.

[[src/net/url_guard.rs#git_pinning_args]] builds those `git -c` options. An internal Git server can be allowed with `AMOEBA_PRIVATE_HOSTS_ALLOWED` ([[src/net/url_guard.rs#operator_allowed_private_hosts]]); it skips the address check but stays pinned.
