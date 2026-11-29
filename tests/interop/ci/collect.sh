#!/usr/bin/env bash
# Collects PBX-side diagnostics into the log directory (best effort, never fails). The PBX's own
# log files are already in the mounted log directory.
# Usage: collect.sh <freeswitch|asterisk> <container-name> [log-dir]
set -uo pipefail

pbx=${1:?usage: collect.sh <pbx> <container> [log-dir]}
container=${2:?}
logs=${3:-${PBX_LOG_DIR:-${RUNNER_TEMP:+$RUNNER_TEMP/pbx-logs}}}
logs=${logs:-/tmp/siple-interop-logs-$pbx}
mkdir -p "$logs"

docker logs "$container" > "$logs/container.log" 2>&1
# The PBX writes as root inside the container; let the runner user read (upload) and delete them.
docker exec "$container" chmod -R a+rwX "/var/log/$pbx" 2>/dev/null
case "$pbx" in
    freeswitch)
        docker exec "$container" fs_cli -x 'sofia status profile internal reg' > "$logs/registrations.txt" 2>&1
        docker exec "$container" fs_cli -x 'show channels' > "$logs/channels.txt" 2>&1
        ;;
    asterisk)
        docker exec "$container" asterisk -rx 'database show registrar' > "$logs/registrations.txt" 2>&1
        docker exec "$container" asterisk -rx 'core show channels' > "$logs/channels.txt" 2>&1
        ;;
esac
exit 0
