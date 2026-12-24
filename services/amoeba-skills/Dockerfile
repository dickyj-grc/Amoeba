# --- Build ---
FROM rust:alpine AS builder
WORKDIR /usr/src/amoeba-skills
# libgit2 is vendored and built from C, so the image needs a C toolchain.
RUN apk add --no-cache musl-dev build-base cmake perl
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --bin amoeba-skills

# --- Runtime ---
FROM alpine:3.25
RUN apk add --no-cache ca-certificates tzdata && adduser -D -u 10001 amoeba
COPY --from=builder /usr/src/amoeba-skills/target/release/amoeba-skills /usr/local/bin/amoeba-skills
USER amoeba
EXPOSE 8080
CMD ["amoeba-skills"]
