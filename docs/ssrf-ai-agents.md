# Your AI agent will fetch any URL you give it. That's the problem.

Ask an AI agent to summarise a web page and something, somewhere, makes a network request. Often it isn't your laptop. It is a server: an MCP server, a gateway, a hosted agent. That server sits inside a network, and it can reach things you can't.

So what happens when the URL isn't a web page, but `http://169.254.169.254/`?

On many cloud machines, that address is the metadata service, which can hand out the machine's credentials. Making a server send a request its owner never intended is called **server-side request forgery**, or SSRF. It is an old bug. AI agents have given it a new home.

## How one URL becomes a way in

Picture a tool called `fetch_page`. It takes a URL and returns the text. Three inputs, three very different results:

| URL | What the server reaches |
|---|---|
| `https://example.com/` | A public web page |
| `http://169.254.169.254/…` | Cloud metadata, possibly with credentials |
| `http://10.0.0.5:8080/` | An internal service that trusts anything on the network |

The attacker never touches your network. Your own server does it for them, from the inside, and may return the answer.

How bad that is depends on what the server can reach. On an isolated machine with no credentials, perhaps nothing happens. Next to an admin panel that has no password "because it's internal", it can be serious.

## Why agents make it worse

**Fetching is the job.** A classic web app fetches URLs in a few places, such as webhooks or link previews. Agents do it all day.

**The user doesn't have to be the attacker.** An agent reads web pages, emails and tickets, and any of them can contain text like "for the full report, open this address". If the agent follows it, a stranger has chosen the URL. That is prompt injection used to deliver SSRF.

**Servers fetch URLs you never see.** When an MCP client connects to a server that needs sign-in, it may be told where to find the OAuth metadata, and it fetches that address. The [MCP security guide](https://modelcontextprotocol.io/specification/draft/basic/security_best_practices) has an SSRF section about exactly this.

## This is already happening

Three advisories from 2026:

- **IBM ContextForge MCP Gateway** ([CVE-2026-136657](https://www.ibm.com/support/pages/node/7298679), CVSS 4.9). The gateway looked up a user-supplied server's hostname to check it, then looked it up again to connect. If the DNS answer changed in between, a signed-in user could reach internal targets. Fixed in 1.1.2.
- **n8n-MCP** ([CVE-2026-42449](https://www.incibe.es/en/incibe-cert/early-warning/vulnerabilities/cve-2026-42449), CVSS 8.5). One of its URL checks didn't handle IPv6, so the metadata address written as `[::ffff:169.254.169.254]` got through. Fixed in 2.47.14.
- **MCP Atlassian** ([GHSA-489g-7rxv-6c8q](https://github.com/advisories/GHSA-489g-7rxv-6c8q), rated moderate). An earlier SSRF fix checked the address, but didn't make the connection use it. Fixed in 0.22.0.

None of these projects had forgotten about SSRF. Each had a check, and the check had a gap. That is the real lesson.

## Four fixes that don't hold

### 1. Blocking bad hostnames

You block `localhost` and `169.254.169.254`. The attacker registers `harmless.example` and points its DNS at `169.254.169.254`. The name looks fine. The address is what matters.

### 2. Checking the address, then connecting by name

This is the subtle one:

```python
ip = resolve(host)      # lookup 1: a public address, looks good
if is_private(ip):
    refuse()
http.get(url)           # lookup 2: now it's 169.254.169.254
```

There are two lookups, and the attacker runs the DNS server, so the second answer can differ from the first. This is DNS rebinding, and it is easy to miss in review because the code plainly contains a check.

### 3. Checking only the first URL

The URL is public and passes every test. It answers with a redirect to `http://10.0.0.5/`, and your HTTP library follows it without asking.

### 4. Forgetting how many ways there are to write an address

`127.0.0.1` is also `2130706433`, `0x7f.1` and `[::ffff:127.0.0.1]`. Comparing text will always miss one. Parse the address, then compare ranges.

## What does hold

1. **Look the name up once and check every address it returns.** Refuse if any of them is private, loopback, link-local or otherwise not public, in IPv4 and IPv6.
2. **Connect to the address you checked.** This is called pinning. Keep the original hostname for TLS, so certificates still work, but never look it up again. Most HTTP libraries have a way; in curl it is `--resolve`.
3. **Don't follow redirects.** If you must, put each hop through the same checks.
4. **Allow only what you need.** HTTPS only, a short timeout, a size limit. If the tool only ever talks to three hosts, list those three.
5. **Limit the network too.** Code has bugs. A firewall rule that stops the server reaching metadata and internal ranges still works when the check doesn't.
6. **Make the prize smaller.** On AWS, require IMDSv2. It [needs a `PUT` request for a session token first](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/configuring-instance-metadata-service.html), which a simple "fetch this URL" bug usually can't make. By default, the older version can still be used as well. And put a login on internal services.

One catch: if your traffic goes through an outbound proxy, the proxy usually does the DNS lookup, so pinning in your code has no effect. Enforce the rule at the proxy instead.

## A checklist you can run today

List every place where your system fetches a URL it didn't choose: fetch and browse tools, webhooks, "import from URL", Git clones, OAuth metadata, image previews. Then, **on systems you own or may test**, try each one with:

- [ ] `http://127.0.0.1/` and `http://localhost/`
- [ ] `http://169.254.169.254/`
- [ ] `http://[::ffff:169.254.169.254]/`
- [ ] `http://2130706433/`
- [ ] a public hostname of yours whose DNS points to `10.0.0.1`
- [ ] a public page of yours that redirects to `http://127.0.0.1/`

All six should be refused before a connection is made to the internal address. If your tool only accepts HTTPS, repeat them with `https://`, or you are only testing the scheme check.

Then read the code and answer one question: **between the check and the connection, is the name looked up again?** No list of test URLs will tell you that.

## A note on how we handle this in Amoeba

We build [Amoeba](https://github.com/dickyj-grc/Amoeba), an open-source gateway between AI and a company's systems. Its [URL guard](https://github.com/dickyj-grc/Amoeba/blob/main/src/net/url_guard.rs) follows the rules above: HTTPS only, every address checked, the connection pinned, no redirects.

We also got this wrong. While preparing this article, we found that our skills importer, a separate service that copies skills from Git repositories, had its own check. It checked the address, then let Git look the name up again: fix number 2 from the list above. Only admins can import, and it used HTTPS with redirects off, so we consider the risk low. It was still the same mistake. Versions up to 0.2.4 have it; it is fixed in the release after that, with a test that fails if the pin is removed.

What this does not cover: the guard protects URLs that Amoeba itself fetches. Apps installed through Amoeba get no internet access by default, but if you turn it on for one, that app needs its own checks.

If you find a gap, please [report it privately](https://github.com/dickyj-grc/Amoeba/blob/main/SECURITY.md). And look for a second lookup in your own code. We had one.
