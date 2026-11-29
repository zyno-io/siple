#!/usr/bin/env bash
# Writes the interop env file for a fixture PBX (the keys are documented in CONTRIBUTING.md).
# Usage: write-env.sh <freeswitch|asterisk> <container-name> <pbx-ip> <output-file>
set -euo pipefail

pbx=${1:?usage: write-env.sh <pbx> <container> <ip> <file>}
container=${2:?}
ip=${3:?}
out=${4:?}
cat > "$out" <<ENV
PBX_KIND=$pbx
PBX_HOST=$ip
PBX_DOMAIN=$ip
PBX_PASSWORD=siple-interop
PBX_ECHO_EXT=9196
PBX_TONE_EXT=9999
PBX_SSH=local
PBX_CONTAINER=$container
PBX_CLI_REQUIRED=1
ENV
echo "wrote $out"
