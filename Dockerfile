# syntax=docker/dockerfile:1
FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY web web
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked && cp target/release/sharetop /sharetop

FROM debian:bookworm-slim
# du and ionice, for the disk breakdown
RUN apt-get update && apt-get install -y --no-install-recommends coreutils util-linux && rm -rf /var/lib/apt/lists/*
COPY --from=build /sharetop /usr/local/bin/sharetop
ENTRYPOINT ["/usr/local/bin/sharetop"]
