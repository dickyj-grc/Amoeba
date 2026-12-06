# The reference MCP "everything" server over Streamable HTTP, installed at
# build time so a start downloads nothing. The same image is benchmarked
# directly and behind each gateway.
FROM node:22-alpine
ARG EVERYTHING_VERSION=2.4.1
RUN apk add --no-cache tini \
 && npm install -g "@modelcontextprotocol/server-everything@${EVERYTHING_VERSION}" \
 && npm cache clean --force
ENV HOST=0.0.0.0 PORT=3001 NODE_ENV=production
USER node
EXPOSE 3001
# Node as process 1 ignores SIGTERM, so every stop would wait out Docker's
# 10 s timeout; tini passes the signal on and the server exits at once.
ENTRYPOINT ["/sbin/tini", "--"]
CMD ["mcp-server-everything", "streamableHttp"]
