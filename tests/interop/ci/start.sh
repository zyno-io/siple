#!/usr/bin/env bash
# Builds and starts a PBX fixture container on the host network (Docker NAT would rewrite the
# source address and break the interop tests' no-NAT assertion).
# Usage: start.sh <freeswitch|asterisk> <container-name>
# Env: PBX_LOG_DIR (default: $RUNNER_TEMP/pbx-logs, else /tmp/siple-interop-logs-<pbx>).
# Prints the PBX IP on the last line of stdout; also exports PBX_IP to $GITHUB_ENV in CI.
set -euo pipefail

pbx=${1:?usage: start.sh <freeswitch|asterisk> <container-name>}
container=${2:?usage: start.sh <freeswitch|asterisk> <container-name>}
case "$pbx" in
    freeswitch | asterisk) ;;
    *) echo "unknown PBX: $pbx" >&2; exit 2 ;;
esac
root=$(cd "$(dirname "$0")/../../.." && pwd)
logs=${PBX_LOG_DIR:-${RUNNER_TEMP:+$RUNNER_TEMP/pbx-logs}}
logs=${logs:-/tmp/siple-interop-logs-$pbx}
mkdir -p "$logs"

docker build -t "siple-$pbx:ci" "$root/tests/interop/$pbx" >&2

# The address the test PBX is reached on: the host's primary IPv4 (no packets are sent).
ip=$(ip -4 route get 1.1.1.1 | sed -n 's/.* src \([0-9.]*\).*/\1/p' | head -n 1)
[ -n "$ip" ] || { echo "cannot determine the host IPv4 address" >&2; exit 1; }

# Replace an earlier fixture of the same name, but never some other container (e.g. a private PBX).
if docker inspect "$container" >/dev/null 2>&1; then
    if [ "$(docker inspect -f '{{index .Config.Labels "siple.interop-fixture"}}' "$container")" != 1 ]; then
        echo "container $container exists and is not a Siple interop fixture; refusing to replace it" >&2
        exit 1
    fi
    docker rm -f "$container" >/dev/null
fi
docker run -d --name "$container" --label siple.interop-fixture=1 --network host \
    -v "$logs:/var/log/$pbx" "siple-$pbx:ci" >&2

if [ -n "${GITHUB_ENV:-}" ]; then
    echo "PBX_IP=$ip" >> "$GITHUB_ENV"
fi
echo "$ip"
