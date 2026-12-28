FROM rust:1.96.0-slim-bookworm@sha256:4732ca96fd086cb9be682050c3f0176288eebaac2b80aa2bcefccfaf198e1950 AS build

RUN apt-get update && apt-get install -y --no-install-recommends gcc libc6-dev gcc-mingw-w64-x86-64-win32 python3 zip && rm -rf /var/lib/apt/lists/*
RUN rustup target add x86_64-pc-windows-gnu && rustup component add rust-docs
ARG TARGETARCH
WORKDIR /source
COPY Cargo.toml Cargo.lock third_party_notices.py ./
COPY src ./src
COPY windows/package.sh windows/Start-Redis-TUI.cmd ./windows/
# Cargo compares source mtimes against the cached build time. Refresh them after locking the cache.
RUN --mount=type=cache,id=redis-tui-windows-registry-${TARGETARCH},target=/usr/local/cargo/registry \
    --mount=type=cache,id=redis-tui-windows-target-${TARGETARCH},target=/source/target,sharing=locked \
    find src -type f -exec touch {} + && sh windows/package.sh /out

FROM scratch
COPY --from=build /out/ /
