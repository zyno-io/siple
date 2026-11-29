#!/usr/bin/env bash
# Waits (default 120 s) until the PBX fixture container reports ready: both images ship
# /usr/local/bin/ready.sh, which prints READY and exits 0 once the SIP transports, the modules
# the tests need and (Asterisk) the sounds are all in place.
# Usage: wait-ready.sh <container-name> [timeout-seconds]
set -euo pipefail

container=${1:?usage: wait-ready.sh <container-name> [timeout-seconds]}
timeout=${2:-120}
deadline=$((SECONDS + timeout))
last=""
while [ "$SECONDS" -lt "$deadline" ]; do
    if ! docker inspect -f '{{.State.Running}}' "$container" 2>/dev/null | grep -q true; then
        echo "container $container is not running" >&2
        docker logs --tail 50 "$container" >&2 || true
        exit 1
    fi
    if last=$(timeout 15 docker exec "$container" ready.sh 2>&1); then
        echo "$last"
        exit 0
    fi
    sleep 2
done
echo "$container not ready after ${timeout}s: $last" >&2
docker logs --tail 100 "$container" >&2 || true
exit 1
