#!/usr/bin/env bash
# Pull images from their registries, trying again when a registry does not answer.
#
#   scripts/docker-pull.sh <image>...
#
# `docker run` pulls an image it does not have once, and one TLS timeout of a
# registry then reads as a failure of whatever the container was started for: a
# test, a config check (card_8df2811e1bdd). Pulled here first, a short outage is
# waited out, and a long one names the image. An image the daemon has already is
# not asked for.
#
# Everything is said on stderr: the output of some callers is read by a shell.
set -euo pipefail

if [ "$#" -eq 0 ]; then
  echo "usage: scripts/docker-pull.sh <image>..." >&2
  exit 2
fi

PAUSES=(5 15 45)
# A connection that hangs would otherwise take the whole time of the job.
ATTEMPT_SECS="${DOCKER_PULL_ATTEMPT_SECS:-300}"

# Run a command, and end it when it takes longer than so many seconds. `timeout` is of
# GNU coreutils, which macOS does not come with.
within() {
  local secs="$1"
  shift
  if command -v timeout >/dev/null 2>&1; then
    timeout "${secs}" "$@"
    return
  fi
  "$@" &
  local running=$!
  local deadline=$((SECONDS + secs))
  while kill -0 "${running}" 2>/dev/null; do
    if [ "${SECONDS}" -ge "${deadline}" ]; then
      kill "${running}" 2>/dev/null || true
      wait "${running}" 2>/dev/null || true
      return 124
    fi
    sleep 1
  done
  wait "${running}"
}

for image in "$@"; do
  if [ -z "${image}" ]; then
    echo "scripts/docker-pull.sh was given an empty image name." >&2
    exit 2
  fi
  if docker image inspect "${image}" >/dev/null 2>&1; then
    continue
  fi
  attempt=0
  until within "${ATTEMPT_SECS}" docker pull --quiet "${image}" >&2; do
    if [ "${attempt}" -eq "${#PAUSES[@]}" ]; then
      echo "❌ ${image} could not be pulled in $((attempt + 1)) attempts. The reason docker gives is above; nothing was started from the image." >&2
      exit 1
    fi
    echo "${image} was not pulled; trying again in ${PAUSES[attempt]} s." >&2
    sleep "${PAUSES[attempt]}"
    attempt=$((attempt + 1))
  done
done
