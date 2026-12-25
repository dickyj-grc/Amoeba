# Amoeba Scale-to-Zero

Services on Amoeba can scale to zero when idle, saving compute resources.

## How it works
- Each service has a `cooldown_seconds` config (e.g. 300 = 5 minutes).
- When a service has no active connections for the cooldown period, Amoeba stops its container.
- The next request cold-boots it automatically (typically <400ms overhead for simple containers).
- Services with no cooldown set are 'always-on' and never scale down.

## Best practices for AI-deployed services
- Set cooldown_seconds to 300 (5 min) for most tools and APIs.
- For services with heavy model-loading (LLMs), use longer cooldowns (1800s = 30 min).
- Ensure your container starts fast: avoid heavy init scripts, use multi-stage Docker builds.
- Don't write to local disk — containers may be stopped and recreated.
- Use Amoeba secrets for any credentials, never hardcode them.
