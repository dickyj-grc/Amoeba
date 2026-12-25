FROM rust:1.100-alpine3.22 AS build
WORKDIR /src
COPY Cargo.toml ./
COPY src ./src
RUN cargo build --release && cp target/release/__APP_NAME__ /app

FROM alpine:3.22
COPY --from=build /app /usr/local/bin/app
ENV PORT=8080
EXPOSE 8080
# Amoeba runs apps as a non-root user on a read-only root filesystem.
USER 65534
CMD ["app"]
