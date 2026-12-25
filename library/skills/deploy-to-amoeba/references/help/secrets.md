# Amoeba Secrets

Secrets are stored as plain files on the Amoeba host, readable only by Amoeba (mode 0600), and injected into containers at startup. They are not encrypted at rest; protect the host and its disk accordingly.

## How to use
1. Pass secrets in the `secrets` field of `deploy_service`.
2. Amoeba writes them to `/etc/amoeba/secrets/<service>/<key>`.
3. At container start, secrets are injected as environment variables via `env_from_secret`.

## Security properties
- Secrets never appear in services.json or compose files.
- Secret files have 0600 permissions.
- Secrets are resolved fresh on every cold-boot.
- The container sees them as regular env vars, but the gateway never logs them.

## Best practices
- Never put secrets in Dockerfiles or source code.
- Use different secrets per service, even if they have the same value.
- Rotate secrets by re-deploying with new values.
