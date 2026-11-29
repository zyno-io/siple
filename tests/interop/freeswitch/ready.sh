#!/bin/sh
# Runs INSIDE the container. Exit 0 only when FreeSWITCH is up with the internal profile
# (UDP/TCP 5060, TLS 5061) and the modules the tests need are loaded.
fail() { echo "NOT READY: $*" >&2; exit 1; }
fsc() { fs_cli -x "$1" 2>/dev/null; }

fsc status | grep -q 'UP ' || fail "freeswitch not reachable / not up"

fsc 'sofia status' | grep -q 'internal.*profile.*RUNNING' || fail "sofia profile internal not running"
fsc 'sofia status profile internal' | grep -q '^TLS-URL' || fail "sofia profile internal has no TLS listener"

for m in mod_sofia mod_voicemail mod_tone_stream mod_loopback mod_dptools mod_dialplan_xml; do
    [ "$(fsc "module_exists $m")" = "true" ] || fail "module $m not loaded"
done

ss -Hltn 'sport = :5061' | grep -q . || fail "TCP 5061 (TLS) not listening"
ss -Hltn 'sport = :5060' | grep -q . || fail "TCP 5060 not listening"
ss -Hlun 'sport = :5060' | grep -q . || fail "UDP 5060 not listening"

fsc 'sofia global siptrace on' >/dev/null
echo "READY"
