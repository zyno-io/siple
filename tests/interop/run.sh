#!/usr/bin/env bash
# Runs the gated interop tests against a containerized PBX fixture, the same way CI does.
# Needs Linux with docker and host networking (not Docker Desktop / colima on a Mac).
# Usage: tests/interop/run.sh <freeswitch|asterisk> [extra cargo test args...]
# Env: PBX_CONTAINER (default siple-fixture-fs / siple-fixture-asterisk), KEEP=1 leaves the container running.
set -euo pipefail

pbx=${1:?usage: run.sh <freeswitch|asterisk> [cargo test args...]}
shift
case "$pbx" in
    freeswitch) container=${PBX_CONTAINER:-siple-fixture-fs} ;;
    asterisk) container=${PBX_CONTAINER:-siple-fixture-asterisk} ;;
    *) echo "unknown PBX: $pbx" >&2; exit 2 ;;
esac
here=$(cd "$(dirname "$0")" && pwd)
cd "$here/../.."

logs=${PBX_LOG_DIR:-$here/logs-$pbx}
export PBX_LOG_DIR=$logs
cleanup() {
    "$here/ci/collect.sh" "$pbx" "$container" "$logs" || true
    if [ "${KEEP:-0}" != 1 ]; then
        # Only a container start.sh created (labeled); never a same-named private PBX.
        if [ "$(docker inspect -f '{{index .Config.Labels "siple.interop-fixture"}}' "$container" 2>/dev/null)" = 1 ]; then
            docker rm -f "$container" > /dev/null 2>&1 || true
        fi
    fi
}
trap cleanup EXIT

ip=$("$here/ci/start.sh" "$pbx" "$container" | tail -n 1)
"$here/ci/wait-ready.sh" "$container"
"$here/ci/write-env.sh" "$pbx" "$container" "$ip" "$here/fixture.$pbx.env"

export SIPLE_INTEROP_PBX_ENV="$here/fixture.$pbx.env"
export SIPLE_INTEROP=1 SIPLE_INTEROP_VM=1 SIPLE_INTEROP_RTP_RANGE=20000-20999
cargo test -p siple-sip -p siple-core --locked --test '*interop*' "$@" \
    -- --test-threads=1 --nocapture
