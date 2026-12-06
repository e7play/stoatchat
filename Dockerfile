# Build Stage
FROM --platform="${BUILDPLATFORM}" rust:1.92.0-slim-trixie
USER 0:0
WORKDIR /home/rust/src

ARG TARGETARCH

ARG CARGO_BUILD_JOBS=10
ENV CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS}

# Install build requirements
RUN dpkg --add-architecture "${TARGETARCH}"
RUN apt-get update && \
    apt-get install -y \
    make \
    pkg-config \
    libdav1d-dev:"${TARGETARCH}" \
    libssl-dev:"${TARGETARCH}"
COPY scripts/build-image-layer.sh /tmp/
RUN sh /tmp/build-image-layer.sh tools

# Build all dependencies
COPY Cargo.toml Cargo.lock ./
COPY crates/bonfire/Cargo.toml ./crates/bonfire/
COPY crates/delta/Cargo.toml ./crates/delta/
COPY crates/core/config/Cargo.toml ./crates/core/config/
COPY crates/core/database/Cargo.toml ./crates/core/database/
COPY crates/core/files/Cargo.toml ./crates/core/files/
COPY crates/core/models/Cargo.toml ./crates/core/models/
COPY crates/core/parser/Cargo.toml ./crates/core/parser/
COPY crates/core/permissions/Cargo.toml ./crates/core/permissions/
COPY crates/core/presence/Cargo.toml ./crates/core/presence/
COPY crates/core/result/Cargo.toml ./crates/core/result/
COPY crates/core/coalesced/Cargo.toml ./crates/core/coalesced/
COPY crates/core/ratelimits/Cargo.toml ./crates/core/ratelimits/
COPY crates/common/otel/Cargo.toml ./crates/common/otel/
COPY crates/services/autumn/Cargo.toml ./crates/services/autumn/
COPY crates/services/january/Cargo.toml ./crates/services/january/
COPY crates/services/gifbox/Cargo.toml ./crates/services/gifbox/
COPY crates/daemons/crond/Cargo.toml ./crates/daemons/crond/
COPY crates/daemons/pushd/Cargo.toml ./crates/daemons/pushd/
COPY crates/daemons/voice-ingress/Cargo.toml ./crates/daemons/voice-ingress/
# e7: workspace members added by this fork (library crates linked into delta); the list above must cover every member in Cargo.toml
COPY crates/services/e7/Cargo.toml ./crates/services/e7/
COPY crates/services/rooms/Cargo.toml ./crates/services/rooms/
# e7: build-image-layer.sh stubs only the upstream crates; our two are libraries, so an empty lib.rs each is enough for the dependency build
RUN mkdir -p crates/services/e7/src crates/services/rooms/src && \
    touch crates/services/e7/src/lib.rs crates/services/rooms/src/lib.rs
RUN sh /tmp/build-image-layer.sh deps

# Build all apps
COPY crates ./crates
# e7: make sure our crates are recompiled now that the real sources replaced the stubs (same reason as the touch list in build-image-layer.sh)
RUN find crates/services/e7/src crates/services/rooms/src -type f -exec touch -am {} +
RUN sh /tmp/build-image-layer.sh apps
