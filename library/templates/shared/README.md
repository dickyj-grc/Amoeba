# __APP_NAME__

Scaffolded by `amoeba-admin new-app __APP_NAME__ --kind __KIND__ --lang __LANG__`.

| | |
|---|---|
| Run the tests | `__TEST_COMMAND__` |
| Run it locally | `__RUN_COMMAND__` (listens on `$PORT`, default 8080) |
| Check the package | `amoeba-admin check-app .` |
| Deploy | `deploy_service` from amoeba-mcp, with `source_kind: dockerfile`, this `Dockerfile` and the folder as `context_b64`; port 8080 |

`GET /healthz` answers 200. Add your own __WHAT__ next to `hello`, and keep `amoeba.yaml` in step: the permissions, the cooldown and the `interface.try` request.
The deploy-to-amoeba skill walks an agent through the whole flow.
