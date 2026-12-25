# Example: page titles, an MCP tool in Rust that needs the internet

The request: "a tool that fetches a list of URLs and returns each page's title". An agent tool that reaches the internet; Rust, because the user asked for it.

## Scaffold

```bash
amoeba-admin new-app page-titles --kind mcp --lang rust
cd page-titles
```

## Code

Add a blocking HTTP client to `Cargo.toml` and commit the `Cargo.lock`:

```toml
[dependencies]
serde_json = "1"
ureq = "3"
```

Replace `hello` in `tools()` and `call_tool` with `page_titles`, taking `urls` (an array of strings, at most 20). For each URL, `ureq::get(url).call()`, read at most 1 MB of the body, and take the text of the first `<title>`. Return one line per URL; a URL that fails gets its error on its line instead of failing the call.

Test the title extraction as a plain function (no network in tests), and keep the HTTP round-trip tests the template has.

Copy `Cargo.lock` in the `Dockerfile` (`COPY Cargo.toml Cargo.lock ./`) so the build uses the tested versions.

## Manifest

It fetches arbitrary pages, so it needs outbound access, and the flow guard must know it handles untrusted input and sends requests out:

```yaml
sandbox:
  egress: true
flow:
  untrusted_input: true
  sends_out: true
interface:
  type: mcp
  path: /mcp
  summary: "page_titles: fetch up to 20 URLs and return each page's title."
```

## Check, deploy, cooldown

```bash
cargo test && amoeba-admin check-app .
```

`deploy_service` with `allow_internet: true` and `cooldown_seconds: 300`. A static Rust binary on Alpine starts in milliseconds, so the boot profile says scale-to-zero is appropriate.
