# FreeSWITCH fixture for the Siple interop tests (see CONTRIBUTING.md, "Interop tests").
# Alpine's FreeSWITCH 1.10.12 with its vanilla sample config, trimmed and adjusted by the seds
# below. Each sed is followed by a grep that fails the build if the vanilla text drifted, so a
# package update cannot silently bring back the 10 s sleep or the STUN lookup.
FROM alpine:3.24@sha256:f59abe656b692d901e184be3445e084786602108599d2a51d229c0f5a48c71bf

RUN apk add --no-cache freeswitch freeswitch-sample-config \
        freeswitch-sounds-en-us-callie-8000 freeswitch-sounds-music-8000 openssl iproute2
RUN freeswitch -version | grep -q 'FreeSWITCH version: 1\.10\.'

COPY patch-config.sh /tmp/patch-config.sh
RUN sh /tmp/patch-config.sh && rm /tmp/patch-config.sh

# 9999: the 1000 Hz tone extension. Included from default.xml after the stock extensions, none
# of which matches 9999.
COPY conf/dialplan/default/00_siple.xml /etc/freeswitch/dialplan/default/00_siple.xml
COPY entrypoint.sh /entrypoint.sh
COPY ready.sh /usr/local/bin/ready.sh
RUN chmod +x /entrypoint.sh /usr/local/bin/ready.sh

ENTRYPOINT ["/entrypoint.sh"]
