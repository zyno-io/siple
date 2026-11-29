#!/bin/sh
# Runs INSIDE the container. Exit 0 only when Asterisk is fully booted with
# udp/tcp/tls transports, required modules, and sounds resolvable.
fail() { echo "NOT READY: $*" >&2; exit 1; }
ast() { asterisk -rx "$1" 2>/dev/null; }

ast 'core waitfullybooted' >/dev/null || fail "asterisk not reachable / not fully booted"
ast 'core waitfullybooted' | grep -qi 'fully booted' || fail "core not fully booted"

ast 'core show version' | grep -q '^Asterisk 22\.' || fail "not Asterisk 22"

T=$(ast 'pjsip show transports')
for t in transport-udp transport-tcp transport-tls; do
    echo "$T" | grep -q "$t" || fail "pjsip transport $t missing"
done
ss -Hltn 'sport = :5061' | grep -q . || fail "TCP 5061 (TLS) not listening"
ss -Hltn 'sport = :5060' | grep -q . || fail "TCP 5060 not listening"
ss -Hlun 'sport = :5060' | grep -q . || fail "UDP 5060 not listening"

for m in res_srtp app_voicemail app_echo res_pjsip_refer res_pjsip_mwi \
         res_pjsip_dialog_info_body_generator chan_pjsip; do
    ast "module show like $m" | grep -q "^$m\.so" || fail "module $m not loaded"
done

ast 'pjsip show endpoints' | grep -q 'Endpoint: *1019' || fail "endpoints not loaded"
ast 'voicemail show users' | grep -q ' 1017 ' || fail "voicemail user 1017 missing"

DATA=$(ast 'core show settings' | sed -n 's/^ *Data directory: *//p')
[ -n "$DATA" ] || fail "cannot determine Asterisk data directory"
[ -f "$DATA/sounds/en/demo-congrats.gsm" ] || fail "demo-congrats not found under $DATA/sounds/en"
[ -f "$DATA/sounds/en/vm-intro.gsm" ] || fail "vm-intro not found under $DATA/sounds/en"
ast 'core show file formats' >/dev/null

echo "READY"
