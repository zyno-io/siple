# Asterisk 22 LTS PBX fixture for Siple's interop tests. Runs with --network host in CI.
FROM alpine:3.24@sha256:f59abe656b692d901e184be3445e084786602108599d2a51d229c0f5a48c71bf

RUN apk add --no-cache asterisk asterisk-srtp asterisk-sounds-en asterisk-sounds-moh \
        openssl iproute2 \
    && asterisk -V | tee /dev/stderr | grep -q '^Asterisk 22\.'

COPY conf/ /etc/asterisk/
COPY entrypoint.sh ready.sh /usr/local/bin/
RUN chmod +x /usr/local/bin/entrypoint.sh /usr/local/bin/ready.sh

ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
