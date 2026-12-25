# Dockerfile Tips for AI-Deployed Services on Amoeba

Since Amoeba cold-boots services on demand, fast startup is critical.

## Do
- Use multi-stage builds to keep images small.
- Use slim/alpine base images when possible.
- Copy only what's needed (use .dockerignore).
- HEALTHCHECK for complex services (Amoeba probes TCP port).
- EXPOSE the correct port.

## Don't
- Don't install build tools in the final image.
- Don't run database migrations at container start (do it at deploy time).
- Don't write to local disk — use external volumes or object storage.
- Don't use 'latest' tag for production dependencies.

## Example: Fast Python service
```dockerfile
FROM python:3.12-slim
WORKDIR /app
COPY requirements.txt .
RUN pip install --no-cache-dir -r requirements.txt
COPY . .
EXPOSE 8080
CMD ["uvicorn", "main:app", "--host", "0.0.0.0", "--port", "8080"]
```

## Cold-boot profiling
After deploying, check startup time with `get_runtime_logs`. If it's >10s, consider:
- Using a smaller base image.
- Pre-downloading model weights in the image.
- Removing unnecessary dependencies.
