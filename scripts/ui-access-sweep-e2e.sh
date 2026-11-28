#!/usr/bin/env bash

# One private stand, two real accounts, one scenario matrix. The browser runner
# refuses non-loopback URLs as a second boundary under the stand's mktemp+trap
# ownership, because these scenarios create repositories and mutate data.

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FIXTURE_DIR="$(mktemp -d "${TMPDIR:-/tmp}/plombir-git-ui-ldap.XXXXXX")"
FIXTURE_PID=""

cleanup_fixture() {
  if [[ -n "${FIXTURE_PID}" ]]; then
    kill -s TERM "${FIXTURE_PID}" 2>/dev/null || true
    wait "${FIXTURE_PID}" 2>/dev/null || true
  fi
  rm -rf "${FIXTURE_DIR}"
}
trap cleanup_fixture EXIT INT TERM

# The fixture process serves LDAP and the stand's public address (see
# `startPublicAddressFixture`), and prints both ports, one per line. The sweep
# tells the public address where the server listens through this file.
PUBLIC_TARGET="${FIXTURE_DIR}/public-target"
UI_ACCESS_SWEEP_PUBLIC_TARGET="${PUBLIC_TARGET}" \
  node "${ROOT_DIR}/scripts/ui-access-sweep-e2e.mjs" --ldap-fixture \
  >"${FIXTURE_DIR}/port" 2>"${FIXTURE_DIR}/fixture.log" &
FIXTURE_PID=$!

for _ in $(seq 1 80); do
  [[ "$(wc -l <"${FIXTURE_DIR}/port")" -ge 2 ]] && break
  if ! kill -0 "${FIXTURE_PID}" 2>/dev/null; then
    echo "LDAP fixture exited before publishing its port" >&2
    cat "${FIXTURE_DIR}/fixture.log" >&2 || true
    exit 1
  fi
  sleep 0.05
done
if [[ "$(wc -l <"${FIXTURE_DIR}/port")" -lt 2 ]]; then
  echo "LDAP fixture did not publish its ports" >&2
  exit 1
fi
LDAP_PORT="$(sed -n 1p "${FIXTURE_DIR}/port")"
PUBLIC_PORT="$(sed -n 2p "${FIXTURE_DIR}/port")"

# Owner-only, or the server refuses to read it: a config may carry secrets, and
# a group- or world-readable one is refused at startup whatever it holds.
(
  umask 077
  printf '[auth]\nallow_insecure_ldap_endpoints = ["ldap://127.0.0.1:%s"]\n' \
    "${LDAP_PORT}" >"${FIXTURE_DIR}/plombir-git.toml"
  # Agent runs on, so assigning an issue to a bot queues a run the
  # `agent-run-cancel` scenario cancels (card_c0dbf246d601). A run starts only
  # where Docker or external runners can take it and a container could reach
  # the server: external runners are accepted (none registers, so the job
  # waits), and the public address is the fixture's relay to the server: the
  # config names it before the server picks its own port, and it answers,
  # which it has to because LFS hands out action URLs built from it. The
  # preview proxies the API through the same relay, so the pages it serves
  # reach the server under the address the server publishes — a WebSocket
  # handshake carries no `Sec-Fetch-Site`, and its `Origin` must be that one.
  printf '\n[server]\nexternal_url = "http://127.0.0.1:%s"\n\n[ci]\nexternal_runners = true\n\n[agents]\nenabled = true\n' \
    "${PUBLIC_PORT}" >>"${FIXTURE_DIR}/plombir-git.toml"
)

# CI already built the explicit binary. --build would compile an unused release
# binary for another 25 minutes before stand_resolve_binary selects that override.
BUILD_ARGS=()
if [[ -z "${PLOMBIR_GIT_BIN:-}" ]]; then
  BUILD_ARGS=(--build)
fi

STAND_REBUILD_FRONTEND=1 \
UI_ACCESS_SWEEP_PUBLIC_TARGET="${PUBLIC_TARGET}" \
STAND_FRONTEND_BACKEND_ORIGIN="http://127.0.0.1:${PUBLIC_PORT}" \
STAND_CONFIG_PATH="${FIXTURE_DIR}/plombir-git.toml" \
UI_ACCESS_SWEEP_LDAP_PORT="${LDAP_PORT}" \
"${ROOT_DIR}/scripts/ephemeral-stand.sh" \
  "${BUILD_ARGS[@]}" \
  --frontend \
  --no-founder \
  -- \
  node "${ROOT_DIR}/scripts/ui-access-sweep-e2e.mjs"
