# rustdesk-server-geo build example
# Produces the same s6 runtime as lejianwen/rustdesk-server-s6 with the geo-patched binaries.
#
# NOTE: the runtime base is Alpine-based, so the build stage must produce a
# STATIC (musl) binary. Verify with `file target/release/hbbs` (expect
# "static-pie linked") before shipping.
#
# Usage:
#   docker build -t rustdesk-server-geo:1.1.14-geo -f Dockerfile.geo .
#
# This Dockerfile has not been wired into CI; the release image was built with
# host cargo + binary overlay (see README). Adjust to your toolchain if needed.

FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev build-base perl
WORKDIR /src
COPY . .
ENV RUSTFLAGS="-C target-feature=+crt-static"
RUN cargo build --release --all-features

FROM lejianwen/rustdesk-server-s6:latest
COPY --from=build /src/target/release/hbbs /usr/bin/hbbs
COPY --from=build /src/target/release/hbbr /usr/bin/hbbr
