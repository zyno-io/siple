#!/bin/sh
# Generate a self-signed TLS cert (if missing), then run Asterisk in the foreground.
set -eu
KEYDIR=/etc/asterisk/keys
mkdir -p "$KEYDIR" /var/log/asterisk
if [ ! -s "$KEYDIR/asterisk.crt" ] || [ ! -s "$KEYDIR/asterisk.key" ]; then
    openssl req -x509 -newkey rsa:2048 -nodes -days 7 -subj /CN=siple-interop \
        -keyout "$KEYDIR/asterisk.key" -out "$KEYDIR/asterisk.crt" 2>/dev/null
    chmod 600 "$KEYDIR/asterisk.key"
fi
exec asterisk -f -vvv
