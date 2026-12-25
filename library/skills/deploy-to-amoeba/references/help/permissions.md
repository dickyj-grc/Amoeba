# Amoeba Permission System

Every service has a permission matrix mapping operations to allowed roles.

## Operations
- `read` — GET, HEAD requests
- `add` — POST requests
- `update` — PUT, PATCH requests
- `delete` — DELETE requests

## Configuring permissions
```yaml
permissions:
  read: [admin, viewer, analyst]
  add: [admin]
  update: [admin]
  delete: [admin]
```

## Public services
Set `public: true` to skip authentication entirely. The service is open to anyone who can reach the gateway. Use with caution.

## Best practices
- Default-deny: if an operation isn't listed, no role can perform it.
- Create dedicated roles for AI-deployed services (e.g. 'mcp-user').
- Use the `update_policy` tool to adjust permissions after deployment.
