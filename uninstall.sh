#!/usr/bin/env bash
set -euo pipefail

if [[ "${EUID:-$(id -u)}" -ne 0 ]]; then
    exec sudo "$0" "$@"
fi

echo "==> Stopping and removing lapmode.service"
systemctl disable --now lapmode.service 2>/dev/null || true
rm -f /etc/systemd/system/lapmode.service
systemctl daemon-reload

echo "==> Restoring /etc/tuned/ppd.conf"
if [[ -f /etc/tuned/ppd.conf.lapmode-orig ]]; then
    mv -f /etc/tuned/ppd.conf.lapmode-orig /etc/tuned/ppd.conf
fi

echo "==> Removing custom TuneD profiles"
rm -rf /etc/tuned/profiles/lapmode-powersave \
       /etc/tuned/profiles/lapmode-balanced \
       /etc/tuned/profiles/lapmode-balanced-battery \
       /etc/tuned/profiles/lapmode-performance

echo "==> Removing /usr/local/bin/lapmode"
rm -f /usr/local/bin/lapmode

echo "==> Restarting tuned and tuned-ppd"
systemctl restart tuned.service
systemctl restart tuned-ppd.service

echo "Uninstalled lapmode cleanly (config left in /etc/lapmode if you want to remove it manually)."
