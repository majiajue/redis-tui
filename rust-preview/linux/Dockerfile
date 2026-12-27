FROM rust:1.96.0-alpine3.23@sha256:5dc2af9dd547c33f64d5fc1d299ab93b51f39eaa16c426c476b990ce6caf5b3e AS build

ADD --checksum=sha256:a9a118bbe84d8764da0ea0d28b3ab3fae8477fc7e4085d90102b8596fc7c75e4 https://distfiles.alpinelinux.org/distfiles/v3.23/musl-1.2.5.tar.gz /tmp/musl.tar.gz
RUN apk add --no-cache binutils python3 && rustup component add rust-docs
RUN mkdir -p /usr/share/licenses/musl && tar -xOf /tmp/musl.tar.gz musl-1.2.5/COPYRIGHT > /usr/share/licenses/musl/COPYRIGHT
ADD --checksum=sha256:b5efebcaca80879234098e52d1725e6d9eb8fb96a19fce625d39184b705f7b6d https://raw.githubusercontent.com/llvm/llvm-project/llvmorg-22.1.2/libunwind/LICENSE.TXT /usr/share/licenses/libunwind/LICENSE.TXT
ARG TARGETARCH
WORKDIR /source
COPY Cargo.toml Cargo.lock third_party_notices.py ./
COPY src ./src
COPY linux/package.sh ./linux/package.sh
# Cargo compares source mtimes against the cached build time. Refresh them after locking the cache.
RUN --mount=type=cache,id=redis-tui-linux-registry-${TARGETARCH},target=/usr/local/cargo/registry \
    --mount=type=cache,id=redis-tui-linux-target-${TARGETARCH},target=/source/target,sharing=locked \
    find src -type f -exec touch {} + && sh linux/package.sh /out

FROM scratch
COPY --from=build /out/ /
