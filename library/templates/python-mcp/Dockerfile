# Standard library only, so there is nothing to install.
FROM python:3.13-slim
WORKDIR /app
COPY server.py .
ENV PYTHONUNBUFFERED=1 PORT=8080
EXPOSE 8080
# Amoeba runs apps as a non-root user on a read-only root filesystem.
USER 65534
CMD ["python", "server.py"]
