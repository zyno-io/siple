#!/bin/sh
# Generates a throwaway self-signed TLS certificate (agent.pem = cert + key, cafile.pem = cert),
# then runs FreeSWITCH in the foreground without NAT detection. Logs go to /var/log/freeswitch.
set -eu
tls=/etc/freeswitch/tls
if [ ! -f "$tls/agent.pem" ]; then
    mkdir -p "$tls"
    openssl req -x509 -newkey rsa:2048 -nodes -days 7 -subj /CN=siple-interop \
        -keyout "$tls/key.pem" -out "$tls/cert.pem" 2>/dev/null
    cat "$tls/cert.pem" "$tls/key.pem" > "$tls/agent.pem"
    cp "$tls/cert.pem" "$tls/cafile.pem"
fi
exec freeswitch -nonat -nf -c
