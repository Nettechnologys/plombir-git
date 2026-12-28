# syntax=docker/dockerfile:1@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183
# ^ Must stay the first line: once any other comment or instruction has been
# read, a parser directive is just a comment. It selects the external BuildKit
# Dockerfile frontend, which stage 2a needs for `COPY --parents` — the flag is
# stable there, but the daemon's builtin parser rejects it outright
# (`unknown flag: --parents`). Dependabot does not update a parser directive,
# so the same reference is pinned in ci/images/Dockerfile, which it
# does read; scripts/ci-image-pins-contract-check.mjs keeps the two equal.
#
# === Plombir Git Dockerfile ===
# Multi-stage build: frontend (SvelteKit) + Rust builder + minimal runtime.
#
# Build:
#   docker build -t plombir-git:latest .
#
# Try it (a throwaway instance, nothing to prepare — not for production):
#   docker run --rm -p 8080:8080 -p 2222:2222 plombir-git:latest plombir-git trial
#
# Run:
#   docker run -d -p 8080:8080 -p 2222:2222 \
#     -e PLOMBIR_GIT_JWT_SECRET=your-secret \
#     -v plombir-git-data:/data \
#     plombir-git:latest

# ── Stage 1: Frontend (SvelteKit SPA) ────────────────────────
FROM node:26-alpine@sha256:143494b1da2945f061539253adc65e4f1569ddf07da2d384c022c791a9d90a4a AS frontend-builder
WORKDIR /build/web

# Cache npm deps
COPY web/package.json web/package-lock.json* ./
RUN npm ci

# Build the SPA (static adapter, output to ./build/)
COPY web/kit.config.js web/tsconfig.json web/vite.config.ts ./
COPY web/src/ ./src/
COPY web/static/ ./static/
RUN npm run build
# Output: /build/web/build/ (static adapter with fallback: index.html)

# ── Stage 2: Rust builder ───────────────────────────────────
# The compiler is whatever `rust-toolchain.toml` names — the same one CI and the
# local push gates use. Keep this tag on the same version and the toolchain is
# already in the image; let the two differ and the install below downloads the
# right one on every build. scripts/ci-image-pins-contract-check.mjs keeps them
# equal, so a Dependabot bump of this line needs `rust-toolchain.toml` with it.
FROM rust:1.100.1-slim-bookworm@sha256:47145dcd375f5f2a29b245a79009b5a341c6001cf42e9bff5f5e5ab9f4abf16a AS builder
WORKDIR /build

RUN apt-get update && apt-get install -y --no-install-recommends \
    libsqlite3-dev \
    libssl-dev \
    pkg-config \
    jq \
    # curl + ca-certificates are needed at build time: utoipa-swagger-ui's
    # build script downloads the Swagger UI assets via the curl CLI.
    curl \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# Install the toolchain `rust-toolchain.toml` names before anything compiles,
# in a layer of its own so a manifest change does not repeat it. Explicit rather
# than left to rustup's implicit install on the first cargo call, which is a
# setting rather than a guarantee.
COPY rust-toolchain.toml ./
RUN rustup toolchain install --no-self-update \
    && rustc --version

# 2a. Copy workspace manifests for dependency caching.
#
#     `--parents` is what makes the wildcard usable: a plain
#     `COPY crates/*/Cargo.toml crates/` flattens every match onto the single
#     destination path, so all nine manifests land in `crates/Cargo.toml` and
#     the last one wins. That is why this used to be nine hand-written lines
#     that a tenth workspace member would have silently missed.
#
#     Only the manifests are copied on purpose — this layer is the cache key of
#     stage 2c, so it must not see a single `.rs` file, or every source edit
#     would rebuild the whole dependency tree.
COPY Cargo.toml Cargo.lock ./
COPY --parents crates/*/Cargo.toml ./

# 2b. Stub out every workspace member so cargo can resolve the graph before the
#     real sources exist.
#
#     Both target files are written for each crate, rather than deciding per
#     crate which one it needs: that decision is exactly the per-crate list this
#     stage is trying not to have. The cost is a handful of extra empty targets
#     compiled once (an auto-discovered `rg-core` bin, an `rg_cli` lib, and so
#     on); the stubs are deleted again in 2d before the real sources arrive.
RUN for manifest in crates/*/Cargo.toml; do \
      src="$(dirname "${manifest}")/src"; \
      mkdir -p "${src}"; \
      : > "${src}/lib.rs"; \
      echo 'fn main() {}' > "${src}/main.rs"; \
    done

# 2c. Cache all crate dependencies (the stubs are valid Rust and compile)
RUN cargo build --release -j 6

# 2d. Drop the stubs, copy the real sources, and compile for real.
#
#     The stubs are removed first because `COPY` overwrites but never deletes:
#     a stub `main.rs` left in a lib-only crate would stay in the tree as an
#     auto-discovered binary target built from `fn main() {}`.
#
#     `touch` is not cosmetic — cargo's fingerprint is mtime-based and `COPY`
#     preserves the build context's timestamps, so without it cargo can consider
#     the artifacts built from the stubs newer than the sources that replaced
#     them and skip the rebuild entirely.
#
#     PLOMBIR_GIT_SOURCE_COMMIT is the commit these sources are, recorded into the
#     binary so every page can link the exact code it runs (AGPL §13; see
#     `rg_http::build_info`). It is declared here, after 2c, on purpose: an ARG
#     is part of the cache key of every later RUN, so declaring it above the
#     dependency build would rebuild every dependency on every commit. Pass
#     `--build-arg PLOMBIR_GIT_SOURCE_COMMIT=$(git rev-parse HEAD)`; left empty,
#     the server links the repository instead and warns about it at startup.
ARG PLOMBIR_GIT_SOURCE_COMMIT=
ARG PLOMBIR_GIT_VERSION=
RUN find crates -name '*.rs' -delete
COPY crates/ crates/
COPY scripts/build-version.rs scripts/build-version.rs
RUN find crates -name '*.rs' -exec touch {} + \
    && cargo build --release --workspace --bins -j 6

# Derive the runtime payload from Cargo's target graph. Keeping this as a
# separate directory prevents `*.d`, `deps/` and other release-build outputs
# from leaking into the image while making every new workspace binary opt-out
# rather than opt-in.
RUN set -eu; \
    mkdir -p /out; \
    cargo metadata --format-version 1 --no-deps \
      | jq -r '[.packages[].targets[] | select(.kind | index("bin")) | .name] | unique[]' \
      | while IFS= read -r binary; do \
          artifact="target/release/${binary}"; \
          if [ ! -x "${artifact}" ]; then \
            echo "Cargo binary target has no executable release artifact: ${binary}" >&2; \
            exit 1; \
          fi; \
          strip "${artifact}"; \
          cp "${artifact}" "/out/${binary}"; \
        done; \
    test -n "$(find /out -maxdepth 1 -type f -print -quit)"

# ── Stage 3: Runtime ────────────────────────────────────────
FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c
LABEL org.opencontainers.image.source="https://github.com/Nettechnologys/plombir-git"

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    # git 2.38 or newer, which bookworm's 2.39 satisfies: the server refuses to
    # start below it, because the DNS pin on import/mirror clones
    # (`http.curloptResolve`) only exists from 2.38 — see
    # `rg_git::cli_gateway::MIN_GIT_VERSION`. Changing the base image means
    # re-checking this.
    git \
    gnupg \
    curl \
    libsqlite3-0 \
    openssh-client \
    # The container's PID 1 — see the ENTRYPOINT below.
    tini \
    && rm -rf /var/lib/apt/lists/*

# Create non-root user.
#
# The uid/gid are pinned (and overridable) on purpose: with a bind-mounted data
# directory the *number* is what matters, not the name — the container's
# `plombir-git` user has nothing to do with a host user of the same name. Build
# with `--build-arg PLOMBIR_GIT_UID=$(id -u)` to match the host owner of the
# bind-mount and skip the `chown` step entirely.
ARG PLOMBIR_GIT_UID=1000
ARG PLOMBIR_GIT_GID=1000
RUN groupadd --gid ${PLOMBIR_GIT_GID} plombir-git \
    && useradd --uid ${PLOMBIR_GIT_UID} --gid ${PLOMBIR_GIT_GID} \
       --create-home --shell /bin/bash plombir-git

# Copy the complete Cargo-derived runtime payload.
COPY --from=builder /out/ /usr/local/bin/

# Copy frontend static assets (served at web/build relative to WORKDIR)
COPY --from=frontend-builder /build/web/build /app/web/build
COPY LICENSE NOTICE /app/

# Create data directories.
#
# `chmod 700 /data` is the named-volume half of the same decision the host
# quick-start makes with `install -d -m 700 data`: a fresh named volume is
# seeded from this path, modes included, so `mkdir`'s 0755 would follow the
# private repositories and the database into the volume. Only `/data` needs it —
# what is below an unreadable directory cannot be reached whatever its own mode
# — and `/app` stays as it is, since the static assets there are served to
# anyone anyway.
RUN mkdir -p /data/repos /data/config /data/logs \
    && chown -R plombir-git:plombir-git /data /app \
    && chmod 700 /data

WORKDIR /app
USER plombir-git

# Expose ports
EXPOSE 8080 2222

# Health check: /readyz — the database answers and the repository storage is
# readable. Not /health, whose full report includes optional dependencies
# (SMTP) that must not mark the container unhealthy.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -f http://localhost:8080/readyz || exit 1

# PID 1 is an init, not the server. The kernel hands every orphan in the
# container to PID 1, and the server orphans some by design: a git process it
# kills on a timeout leaves its own children (`pack-objects` under
# `upload-pack`, `git-remote-https` under a mirror fetch) to be reparented. The
# server never waits for processes it did not spawn, so as PID 1 it collected
# them as zombies for the life of the instance, up to the container's
# `pids.max` (card_ca2b5f84cb69). `tini` reaps them and forwards signals, so
# `docker stop` still reaches the server's graceful shutdown.
#
# `--` and nothing else: whatever `CMD` or `docker run <image> …` supplies is
# still the program, so `docker compose run --rm plombir-git plombir-git
# migrate` reads exactly as before. `scripts/server-image-init-contract-check.mjs`
# holds both halves.
ENTRYPOINT ["/usr/bin/tini", "--"]

# Default command: serve with config via env vars.
# Set PLOMBIR_GIT_JWT_SECRET env var before running.
# `--host-key` keeps every file the server creates for itself on the `/data`
# volume: the SSH host key, and beside it the at-rest encryption key
# (`resolve_encryption_key_file` puts `encryption_key` next to the host key).
# Without it both defaulted to `$HOME/.ssh` — the container layer — so
# recreating the container (any image upgrade) dropped the key that decrypts
# TOTP seeds, CI secrets and SSO/LDAP passwords, and the next start refused the
# database it no longer matched.
# No --log-file: the log goes to stdout, which is what `docker compose logs`
# and every Docker log driver read. A file here left `docker compose logs`
# empty while deploy/README.md told operators to look there.
CMD ["plombir-git", "serve", \
     "--repo-root", "/data/repos", \
     "--http-addr", "0.0.0.0:8080", \
     "--ssh-addr", "0.0.0.0:2222", \
     "--host-key", "/data/ssh_host_key", \
     "--db-url", "sqlite:///data/plombir-git.db?mode=rwc"]
