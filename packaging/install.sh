#!/usr/bin/env bash
# Build and install Kestrel.
#
#   ./packaging/install.sh              build, install, enable and start the daemon
#   ./packaging/install.sh --uninstall  remove everything except /etc/kestrel
#
# Run it as your normal user: it builds without root and asks sudo only for
# the installation steps. Running the whole script with sudo works too; the
# build is then done as the user who called sudo.
set -euo pipefail

PREFIX=/usr/local
UNIT_DIR=/etc/systemd/system
BINARIES=(kestreld kestrel kestrel-gui)

cd "$(dirname "$(readlink -f "$0")")/.."

if [[ $EUID -eq 0 ]]; then
    as_root() { "$@"; }
    build_user=${SUDO_USER:-root}
else
    as_root() { sudo "$@"; }
    build_user=$USER
fi

say() { printf '\n==> %s\n' "$*"; }
note() { printf '    %s\n' "$*"; }

uninstall() {
    say "Stopping and removing the Kestrel daemon"
    as_root systemctl disable --now kestreld.service 2>/dev/null || true
    as_root rm -f "$UNIT_DIR/kestreld.service"
    as_root systemctl daemon-reload
    for bin in "${BINARIES[@]}"; do
        as_root rm -f "$PREFIX/bin/$bin"
    done
    as_root rm -f "$PREFIX/share/applications/kestrel.desktop" \
        "$PREFIX/share/icons/hicolor/scalable/apps/kestrel.svg"
    as_root rm -rf "$PREFIX/share/doc/kestrel"
    note "Kept /etc/kestrel (your modes and settings). Remove it by hand if you want."
    note "The firmware keeps whatever was applied last until the next reboot."
}

build() {
    say "Building release binaries (as $build_user)"
    if [[ $EUID -eq 0 && $build_user != root ]]; then
        # Do not leave root-owned files in the build directory. sudo resets
        # PATH, so add the user's rustup directory back.
        local home
        home=$(getent passwd "$build_user" | cut -d: -f6)
        sudo -u "$build_user" -H env "PATH=$home/.cargo/bin:$PATH" \
            cargo build --release --locked
    else
        command -v cargo >/dev/null || { echo "error: cargo not found; install Rust first" >&2; exit 1; }
        cargo build --release --locked
    fi
    for bin in "${BINARIES[@]}"; do
        [[ -x target/release/$bin ]] || { echo "error: target/release/$bin was not built" >&2; exit 1; }
    done
}

install_files() {
    say "Installing to $PREFIX (needs root)"
    for bin in "${BINARIES[@]}"; do
        as_root install -Dm755 "target/release/$bin" "$PREFIX/bin/$bin"
    done
    as_root install -Dm644 packaging/kestrel.desktop "$PREFIX/share/applications/kestrel.desktop"
    as_root install -Dm644 packaging/kestrel.svg "$PREFIX/share/icons/hicolor/scalable/apps/kestrel.svg"
    as_root install -Dm644 README.md "$PREFIX/share/doc/kestrel/README.md"
    as_root install -Dm644 packaging/kestrel-tray.desktop "$PREFIX/share/doc/kestrel/kestrel-tray.desktop"
    as_root install -dm755 /etc/kestrel
    as_root install -Dm644 packaging/kestreld.service "$UNIT_DIR/kestreld.service"
}

enable_service() {
    say "Enabling and starting kestreld"
    as_root systemctl daemon-reload
    as_root systemctl enable kestreld.service
    # restart: also picks up a new binary when upgrading.
    as_root systemctl restart kestreld.service
    sleep 1
    if as_root systemctl is-active --quiet kestreld.service; then
        note "kestreld is running."
    else
        echo "error: kestreld did not start. Check: journalctl -u kestreld -b" >&2
        exit 1
    fi
}

check_environment() {
    say "Checks"
    local user=${SUDO_USER:-$USER}
    if id -nG "$user" 2>/dev/null | tr ' ' '\n' | grep -qx wheel; then
        note "$user is in the wheel group and may control the daemon."
    else
        note "WARNING: $user is not in the wheel group and cannot talk to the daemon."
        note "         Add the user (sudo usermod -aG wheel $user) and log in again,"
        note "         or change --group in $UNIT_DIR/kestreld.service."
    fi
    for unit in asusd.service supergfxd.service; do
        if systemctl is-active --quiet "$unit" 2>/dev/null; then
            note "WARNING: $unit is running. It controls the same hardware and will"
            note "         fight with Kestrel; disable one of the two."
        fi
    done
    if systemctl is-active --quiet power-profiles-daemon.service 2>/dev/null; then
        note "power-profiles-daemon is running; that is fine. Kestrel follows profile"
        note "changes made through it and re-applies its own limits and fan curves."
    fi
}

next_steps() {
    say "Done"
    note "Try:       kestrel status"
    note "Window:    kestrel-gui        (also in the application launcher)"
    note "Tray:      kestrel-gui --tray (add it to your session autostart)"
    note "Hotkey:    bind a key to 'kestrel mode next' (see README.md)"
    note "Logs:      journalctl -u kestreld -b"
}

case "${1:-}" in
    --uninstall)
        uninstall
        ;;
    "")
        build
        install_files
        enable_service
        check_environment
        next_steps
        ;;
    *)
        echo "usage: $0 [--uninstall]" >&2
        exit 2
        ;;
esac
