# Home Assistant app: the openmailbox-web image (web/Dockerfile, multi-arch amd64 + arm64) with the
# Supervisor's conventions. mail-web reads /data/options.json itself (HA_OPTIONS): option
# `oidc_issuer` sets OIDC_ISSUER, and so on.
FROM ghcr.io/louis73cr/openmailbox-web:1.4.0

# The Supervisor's /data belongs to root. Mail lives in /data/mail so a user can't be named
# like options.json.
USER root
ENV HA_OPTIONS=/data/options.json \
    DATA_DIR=/data/mail \
    LISTEN=0.0.0.0:8080 \
    USER_HEADER=x-remote-user-name \
    TRUSTED_PROXIES=172.30.32.2

LABEL io.hass.version="1.4.0" \
      io.hass.type="app" \
      io.hass.arch="aarch64|amd64"
