# The Uptime Fish image: one static-ish binary on distroless/cc.
#
# Build from the repository root:
#
#   docker buildx build -f deploy/Dockerfile -t uptimefish .
#
# The builder always runs on the build machine's own architecture and
# cross-compiles for the target, so an arm64 image builds at native speed on
# an amd64 runner instead of under QEMU.
#
# Base images are pinned by digest. Update the tag and the digest together.

ARG RUST_IMAGE=rust:1.100.0-slim-trixie@sha256:24516ae4487ab804e3db145c93f7240e58e225587ab9b7c62ea31a218727bf67
ARG RUNTIME_IMAGE=gcr.io/distroless/cc-debian13@sha256:2ff50a5ca32d33e00b1889977ea63e1baec14ae20cc6e0d4eb7559cf788934a0

# --- chef: the pinned toolchain, cross compilers and cargo-chef -------------
FROM --platform=$BUILDPLATFORM ${RUST_IMAGE} AS chef
ARG TARGETARCH
WORKDIR /src
# A C cross compiler for the C parts of the build (aws-lc, ring and the
# bundled SQLite), when the target differs from the build machine. The base
# image's own gcc covers a native build.
RUN set -eux; \
    case "$TARGETARCH" in \
      amd64) pkgs="gcc-x86-64-linux-gnu libc6-dev-amd64-cross" ;; \
      arm64) pkgs="gcc-aarch64-linux-gnu libc6-dev-arm64-cross" ;; \
      *) echo "unsupported architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    if [ "$TARGETARCH" != "$(dpkg --print-architecture)" ]; then \
      apt-get update; \
      apt-get install -y --no-install-recommends $pkgs; \
      rm -rf /var/lib/apt/lists/*; \
    fi
# rust-toolchain.toml is the single source of the toolchain version. The base
# image already carries that version, so this normally downloads nothing but
# the target's standard library.
COPY rust-toolchain.toml ./
RUN set -eux; \
    case "$TARGETARCH" in \
      amd64) target=x86_64-unknown-linux-gnu ;; \
      arm64) target=aarch64-unknown-linux-gnu ;; \
    esac; \
    rustup toolchain install; \
    rustup target add "$target"; \
    echo "$target" > /target
RUN cargo install cargo-chef --version 0.1.78 --locked
ENV CC_x86_64_unknown_linux_gnu=x86_64-linux-gnu-gcc \
    AR_x86_64_unknown_linux_gnu=x86_64-linux-gnu-ar \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
    CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc \
    AR_aarch64_unknown_linux_gnu=aarch64-linux-gnu-ar \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    CARGO_PROFILE_RELEASE_STRIP=symbols

# --- planner: the dependency recipe -----------------------------------------
FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

# --- builder: dependencies first, then the workspace ------------------------
FROM chef AS builder
COPY --from=planner /src/recipe.json recipe.json
# This layer changes only when Cargo.toml or Cargo.lock does.
RUN cargo chef cook --release --locked --target "$(cat /target)" \
      --package uptimefish-server --recipe-path recipe.json
COPY . .
RUN set -eux; \
    target="$(cat /target)"; \
    cargo build --release --locked --target "$target" --package uptimefish-server; \
    mkdir -p /out/data /out/twingate; \
    : > /out/twingate/service_key.json; \
    chmod 700 /out/twingate; \
    chmod 600 /out/twingate/service_key.json; \
    cp "target/$target/release/uptimefish" /out/uptimefish

# --- runtime ----------------------------------------------------------------
FROM ${RUNTIME_IMAGE}
ARG VERSION=dev
ARG REVISION=unknown
LABEL org.opencontainers.image.title="Uptime Fish" \
      org.opencontainers.image.description="Uptime monitoring in a single binary." \
      org.opencontainers.image.source="https://github.com/esaueng/uptimefish" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.revision="${REVISION}"
COPY --from=builder /out/uptimefish /usr/local/bin/uptimefish
# The data directory must exist and belong to the runtime user, so a new
# named volume mounted here inherits that ownership.
COPY --from=builder --chown=10001:10001 /out/data /var/lib/uptimefish
# The Twingate overlay's key volume starts from this: an empty service key
# file, owned by the runtime user, which the Twingate client's container
# mounts and an owner's upload replaces. See docker-compose.twingate.yml.
COPY --from=builder --chown=10001:10001 /out/twingate /var/lib/uptimefish-twingate
USER 10001:10001
WORKDIR /var/lib/uptimefish
VOLUME ["/var/lib/uptimefish"]
EXPOSE 8080
# distroless has no shell or HTTP client, so there is no HEALTHCHECK here.
# Probe GET /healthz from the orchestrator or the reverse proxy instead.
ENTRYPOINT ["uptimefish"]
CMD ["serve"]
