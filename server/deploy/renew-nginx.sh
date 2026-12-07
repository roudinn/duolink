#!/bin/sh
set -eu
DOMAIN="${DUOLINK_DOMAIN:-link.example.net}"
NGINX="${NGINX_BIN:-$(command -v nginx || echo /usr/sbin/nginx)}"
SYSTEMCTL="${SYSTEMCTL_BIN:-$(command -v systemctl || echo /usr/bin/systemctl)}"
case " ${RENEWED_DOMAINS:-} " in
    *" ${DOMAIN} "*)
        "$NGINX" -qt
        "$SYSTEMCTL" reload nginx
        ;;
esac
