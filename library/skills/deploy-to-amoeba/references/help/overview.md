# Amoeba Overview for AI Agents

Amoeba is a scale-to-zero compute gateway. Think of it as 'serverless containers' that you control.

## Key concepts
- **Services** are containers (or compose stacks) that handle HTTP requests.
- **Scale-to-zero** means containers stop when idle and start on demand.
- **Zero-trust auth** means every request is authenticated and authorized.
- **Capacity gating** prevents overcommitting machine resources.

## Service URL pattern
```
http://<gateway>/v1/<service_name>/<path>
```

## Typical workflow for AI-deployed services
1. `deploy_service` — ship the code/image.
2. `get_build_logs` — check the build succeeded.
3. `get_service_status` — verify it's ready.
4. `get_runtime_logs` — debug any runtime issues.
5. `update_policy` — set who can access it.
6. `delete_service` — remove when no longer needed.

## The sandbox your app runs in
Apps you deploy are confined by default, so write them for it:
- The root filesystem is read-only. Write to `/tmp` (or `/run`, `/var/tmp`) only.
- An image that runs as root runs as user 65534 instead. Don't rely on root, and listen on a port of 1024 or above.
- No outbound network: the app reaches only the gateway. Pass `allow_internet: true` to `deploy_service` when it must call the internet or an outside database.
- To call another Amoeba service as the person who called yours, list it in `calls` and send the `x-amoeba-caller-token` header as `Authorization: Bearer <token>` to `http://<gateway>/v1/<service>/`.
- Requests carry `x-amoeba-identity`, a token signed by the gateway with the caller's user, org and roles; verify it with the public key in `AMOEBA_IDENTITY_PUBLIC_KEY` instead of trusting the plain `x-amoeba-*` headers.

## The 'one-shot' loop
If deployment fails, the model can read the error via `get_build_logs` or `get_runtime_logs`, fix the code, and deploy again — all in one conversation. This is the core value prop of AI + Amoeba.
