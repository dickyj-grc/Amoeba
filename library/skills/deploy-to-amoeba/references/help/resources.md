# Amoeba Resource Limits

Amoeba enforces declared capacity budgets to prevent resource starvation.

## Declaring limits
- `memory`: Kubernetes-style quantity (e.g. '512Mi', '2Gi', '1Ti').
- `cpu_cores`: Integer count of CPU cores.
- `gpu_vram`: GPU memory (e.g. '8Gi').

## Capacity gating
- Each machine declares its total budget in services.json.
- When a cold-boot is triggered, Amoeba sums currently-occupying siblings.
- If the new service would exceed the budget, the request gets 503 'machine-capacity'.

## Best practices
- Set realistic memory limits: Python services typically need 256Mi-512Mi.
- GPU services should always declare gpu_vram to avoid overcommitting.
- For CPU-bound services, declare cpu_cores to ensure fair scheduling.
