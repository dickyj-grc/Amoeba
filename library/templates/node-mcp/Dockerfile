# Node built-ins only, so there is nothing to install.
FROM node:22-alpine
WORKDIR /app
COPY package.json server.js ./
ENV NODE_ENV=production PORT=8080
EXPOSE 8080
# Amoeba runs apps as a non-root user on a read-only root filesystem.
USER node
CMD ["node", "server.js"]
