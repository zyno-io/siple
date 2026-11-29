#!/bin/sh
# Build-time edits of the vanilla FreeSWITCH config. Every edit is verified with grep -q, so
# drift in the package's sample config fails the image build instead of changing behavior.
set -eu
cd /etc/freeswitch

# Every user shares this password. The stock 1234 makes the dialplan sleep 10 s per call.
sed -i 's|data="default_password=1234"|data="default_password=siple-interop"|' vars.xml
grep -q 'default_password=siple-interop' vars.xml

# No STUN lookups at startup (no internet needed; the PBX is never behind NAT).
sed -i 's|cmd="stun-set" data="external_rtp_ip=stun:stun.freeswitch.org"|cmd="set" data="external_rtp_ip=$${local_ip_v4}"|' vars.xml
sed -i 's|cmd="stun-set" data="external_sip_ip=stun:stun.freeswitch.org"|cmd="set" data="external_sip_ip=$${local_ip_v4}"|' vars.xml
grep -qF 'external_rtp_ip=$${local_ip_v4}' vars.xml
grep -qF 'external_sip_ip=$${local_ip_v4}' vars.xml

# TLS (5061) on the internal profile, with the certificate from entrypoint.sh.
sed -i 's|data="sip_tls_version=tlsv1,tlsv1.1,tlsv1.2"|data="sip_tls_version=tlsv1.2"|' vars.xml
grep -qF 'sip_tls_version=tlsv1.2"' vars.xml
sed -i 's|data="internal_ssl_enable=false"|data="internal_ssl_enable=true"|' vars.xml
grep -qF 'internal_ssl_enable=true' vars.xml
sed -i 's|<!--<param name="tls-cert-dir" value=""/>-->|<param name="tls-cert-dir" value="/etc/freeswitch/tls"/>|' sip_profiles/internal.xml
grep -qF 'tls-cert-dir" value="/etc/freeswitch/tls"' sip_profiles/internal.xml

# RTP 16384-16683: clear of siple-core's 20000-20999 and Asterisk's 10000-10999.
sed -i 's|<!-- <param name="rtp-start-port" value="16384"/> -->|<param name="rtp-start-port" value="16384"/>|' autoload_configs/switch.conf.xml
sed -i 's|<!-- <param name="rtp-end-port" value="32768"/> -->|<param name="rtp-end-port" value="16683"/>|' autoload_configs/switch.conf.xml
grep -q '^ *<param name="rtp-start-port" value="16384"/>' autoload_configs/switch.conf.xml
grep -q '^ *<param name="rtp-end-port" value="16683"/>' autoload_configs/switch.conf.xml

# No hold music. A peer that holds (sendonly re-INVITE) makes FreeSWITCH play music to the other
# leg; if the holder then hangs up within a few hundred ms (as the tests do), the other leg can
# stay stuck in the bridge and never receive the BYE. Alpine also ships no 48 kHz music.
sed -i 's|data="hold_music=local_stream://moh"|data="hold_music=silence"|' vars.xml
grep -qF 'hold_music=silence' vars.xml

# fs_cli reaches the event socket over IPv4 only.
sed -i 's|<param name="listen-ip" value="::"/>|<param name="listen-ip" value="127.0.0.1"/>|' autoload_configs/event_socket.conf.xml
grep -qF 'listen-ip" value="127.0.0.1"' autoload_configs/event_socket.conf.xml

# Modules that reach the cloud, bind extra ports or are not needed.
for m in mod_signalwire mod_verto mod_rtc mod_enum mod_av mod_cdr_csv; do
    grep -qF "<load module=\"$m\"/>" autoload_configs/modules.conf.xml
    sed -i "s|<load module=\"$m\"/>|<!-- <load module=\"$m\"/> -->|" autoload_configs/modules.conf.xml
done

# Only the internal profile (5060 UDP/TCP + 5061 TLS) is used.
rm -f sip_profiles/external.xml sip_profiles/external-ipv6.xml sip_profiles/internal-ipv6.xml
rm -rf sip_profiles/external sip_profiles/external-ipv6

mkdir -p /etc/freeswitch/tls /var/log/freeswitch
