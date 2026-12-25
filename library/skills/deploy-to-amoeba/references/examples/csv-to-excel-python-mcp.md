# Example: CSV to Excel, an MCP tool in Python

The request: "a tool that converts CSV to Excel". An agent tool, so an MCP server; Python, because `openpyxl` does the work.

## Scaffold

```bash
amoeba-admin new-app csv-to-excel --kind mcp --lang python
cd csv-to-excel
```

## Code

`requirements.txt`, pinned:

```text
openpyxl==3.1.5
```

In `server.py`, replace `hello` in `TOOLS` and `call_tool`:

```python
import base64, csv, io
from openpyxl import Workbook

TOOLS = [{
    "name": "csv_to_xlsx",
    "description": "Convert CSV text to an Excel workbook. Returns the .xlsx file base64-encoded.",
    "inputSchema": {
        "type": "object",
        "properties": {
            "csv": {"type": "string", "description": "The CSV text, first row as headers."},
            "sheet": {"type": "string", "description": "Sheet name.", "default": "Sheet1"},
        },
        "required": ["csv"],
    },
}]

def call_tool(name, args):
    if name != "csv_to_xlsx":
        return f"Unknown tool: {name}", True
    rows = list(csv.reader(io.StringIO(args.get("csv", ""))))
    if not rows:
        return "The CSV is empty.", True
    wb = Workbook()
    ws = wb.active
    ws.title = (args.get("sheet") or "Sheet1")[:31]
    for row in rows:
        ws.append(row)
    out = io.BytesIO()
    wb.save(out)
    return base64.b64encode(out.getvalue()).decode(), False
```

The workbook is built in memory: the root filesystem is read-only.

`Dockerfile`: install the requirements before copying the server.

```dockerfile
FROM python:3.13-slim
WORKDIR /app
COPY requirements.txt .
RUN pip install --no-cache-dir -r requirements.txt
COPY server.py .
ENV PYTHONUNBUFFERED=1 PORT=8080
EXPOSE 8080
USER 65534
CMD ["python", "server.py"]
```

Update `test_server.py` to call `csv_to_xlsx` with `"a,b\n1,2"` and load the result with `openpyxl.load_workbook(io.BytesIO(base64.b64decode(text)))`.

## Manifest

```yaml
interface:
  type: mcp
  path: /mcp
  summary: "csv_to_xlsx: convert CSV text to an Excel workbook (base64 .xlsx)."
permissions:
  read: [admin, mcp:csv-to-excel]
  add: [admin, analyst, mcp:csv-to-excel]
```

No internet, so `flow: {}` stays and `sandbox` keeps its defaults.

## Check, deploy, cooldown

```bash
python -m unittest && amoeba-admin check-app .
```

`deploy_service` with `name: csv-to-excel`, `source_kind: dockerfile`, the Dockerfile, the folder as `context_b64`, `port: 8080`, `cooldown_seconds: 300`. A slim Python server starts in well under a second, so the boot profile says scale-to-zero is appropriate: keep the cooldown.
