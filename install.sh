#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
BIN_SRC="${1:-$HOME/.local/bin/lapmode}"
INVOKING_USER="${SUDO_USER:-$USER}"
INVOKING_HOME="$(getent passwd "$INVOKING_USER" | cut -d: -f6 || echo "$HOME")"

if [[ ! -x "$BIN_SRC" ]]; then
    echo "ERROR: binary not found or not executable at $BIN_SRC" >&2
    exit 1
fi

if [[ "${EUID:-$(id -u)}" -ne 0 ]]; then
    exec sudo "$0" "$BIN_SRC"
fi

echo "==> Installing lapmode binary to /usr/local/bin/lapmode"
install -Dm0755 "$BIN_SRC" /usr/local/bin/lapmode

echo "==> Installing config to /etc/lapmode/config.toml"
mkdir -p /etc/lapmode
if [[ ! -f /etc/lapmode/config.toml ]]; then
    install -m0644 "$ROOT/config/config.toml" /etc/lapmode/config.toml
else
    echo "    Keeping existing /etc/lapmode/config.toml (default saved to /etc/lapmode/config.toml.example)"
    install -m0644 "$ROOT/config/config.toml" /etc/lapmode/config.toml.example
fi

echo "==> Installing custom TuneD profiles to /etc/tuned/profiles/"
for prof in lapmode-powersave lapmode-balanced lapmode-balanced-battery lapmode-performance; do
    install -Dm0644 "$ROOT/tuned/$prof/tuned.conf" "/etc/tuned/profiles/$prof/tuned.conf"
done

if [[ -f /etc/tuned/ppd.conf && ! -f /etc/tuned/ppd.conf.lapmode-orig ]]; then
    echo "==> Backing up original /etc/tuned/ppd.conf to /etc/tuned/ppd.conf.lapmode-orig"
    cp -a /etc/tuned/ppd.conf /etc/tuned/ppd.conf.lapmode-orig
fi

echo "==> Installing /etc/tuned/ppd.conf"
install -m0644 "$ROOT/tuned/ppd.conf" /etc/tuned/ppd.conf

# Guard against a stale /etc/tuned/active_profile (for example a removed custom profile),
# which causes tuned.service to start with "No tunings will be enabled".
if [[ -f /etc/tuned/active_profile ]]; then
    CUR_TUNED="$(cat /etc/tuned/active_profile || true)"
    STALE_TUNED=""
    for prof_name in $CUR_TUNED; do
        if [[ ! -d "/etc/tuned/profiles/$prof_name" \
           && ! -d "/usr/lib/tuned/profiles/$prof_name" \
           && ! -d "/etc/tuned/$prof_name" \
           && ! -d "/usr/lib/tuned/$prof_name" ]]; then
            STALE_TUNED="$prof_name"
            break
        fi
    done
    if [[ -n "$STALE_TUNED" ]]; then
        echo "==> Resetting stale /etc/tuned/active_profile ('$STALE_TUNED') to lapmode-balanced"
        printf 'lapmode-balanced\n' > /etc/tuned/active_profile
    fi
fi

echo "==> Installing and enabling systemd service lapmode.service"
install -Dm0644 "$ROOT/systemd/lapmode.service" /etc/systemd/system/lapmode.service
systemctl daemon-reload

echo "==> Restarting tuned and tuned-ppd"
systemctl restart tuned.service
systemctl restart tuned-ppd.service

echo "==> Starting lapmode.service"
systemctl enable --now lapmode.service
systemctl restart lapmode.service

EXT_UUID="lapmode@perkelelabs.github.io"
EXT_SRC="$ROOT/gnome-extension/$EXT_UUID"
if [[ -d "$EXT_SRC" && -n "$INVOKING_HOME" && "$INVOKING_USER" != "root" ]]; then
    EXT_DST="$INVOKING_HOME/.local/share/gnome-shell/extensions/$EXT_UUID"
    echo "==> Installing optional GNOME Shell Quick Settings extension ($EXT_UUID)"
    install -d -o "$INVOKING_USER" -g "$INVOKING_USER" "$(dirname "$EXT_DST")"
    rm -rf "$EXT_DST"
    cp -r "$EXT_SRC" "$EXT_DST"
    chown -R "$INVOKING_USER:$INVOKING_USER" "$EXT_DST"
fi

echo "==> Switching GNOME Power Mode to balanced (clean top bar, Daily Driver active)"
if command -v busctl >/dev/null 2>&1; then
    busctl set-property org.freedesktop.UPower.PowerProfiles \
        /org/freedesktop/UPower/PowerProfiles \
        org.freedesktop.UPower.PowerProfiles \
        ActiveProfile s balanced || true
elif command -v powerprofilesctl >/dev/null 2>&1; then
    powerprofilesctl set balanced || true
fi

sleep 1
echo ""
/usr/local/bin/lapmode status
