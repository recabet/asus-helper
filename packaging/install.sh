#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Build and install asus-helper.
#
#   ./packaging/install.sh              build, install, enable and start the daemon
#   ./packaging/install.sh --uninstall  remove everything except /etc/asus-helper
#   ./packaging/install.sh --dry-run    print what an installation would do
#
# Run it as your normal user: it builds without root and asks sudo only for
# the installation steps. Running the whole script with sudo works too; the
# build is then done as the user who called sudo. In a release archive, which
# has the binaries in bin/, nothing is built.
#
# An installation of Kestrel (the name this project had before) is replaced:
# its daemon is stopped and removed and its configuration is copied over.
set -euo pipefail

PREFIX=/usr/local
# The unit goes with the package, under the prefix; /etc/systemd/system is left
# to the administrator (drop-ins from `systemctl edit asus-helperd`), so an
# upgrade never overwrites local changes.
UNIT_DIR=$PREFIX/lib/systemd/system
# Where earlier versions installed the unit (and still look for Kestrel's).
ETC_UNIT_DIR=/etc/systemd/system
# sha256 of every unit earlier versions shipped: a copy in /etc that matches
# one of them was installed by this script and never edited.
SHIPPED_UNIT_SUMS=(
    23496bbfe59a5169c54c969b499d22fd03828fd7ff4e0ae4628cea24ffc281f6
    35de5b1acfadc708f2664412dd41ce6ae4137082dceda4e8db11fbf9f680b7ad
    3694290d2ffecbc89208779154faadebe9f8a7090b02acfd3e895bac578b38b9
    5c990c0c91596e7e14cf4c40f0bfb41dc5c3f356ecfa1d717e93a777a53af332
    ca191f5b5c00ae382d76ab7967e3edcdef098dcbe93d15a4bcbb195dc1de24c0
)
BINARIES=(asus-helperd asus-helper asus-helper-gui)
OLD_BINARIES=(kestreld kestrel kestrel-gui)

cd "$(dirname "$(readlink -f "$0")")/.."

# A release archive carries the binaries in bin/; a source tree builds them.
if [[ -x bin/asus-helperd ]]; then
    BIN_DIR=bin
else
    BIN_DIR=target/release
fi

DRY_RUN=no
if [[ ${1:-} == --dry-run ]]; then
    DRY_RUN=yes
    shift
fi

if [[ $DRY_RUN == yes ]]; then
    as_root() { printf '    [root] %s\n' "$*"; }
    build_user=${SUDO_USER:-$USER}
elif [[ $EUID -eq 0 ]]; then
    as_root() { "$@"; }
    build_user=${SUDO_USER:-root}
else
    as_root() { sudo "$@"; }
    build_user=$USER
fi

say() { printf '\n==> %s\n' "$*"; }
note() { printf '    %s\n' "$*"; }

uninstall() {
    # The NVIDIA blacklist written in Eco keeps the boot working while the
    # firmware holds the dGPU off. Turn the dGPU back on before removing it.
    local blacklist=/etc/modprobe.d/asus-helper-gpu.conf
    local dgpu_disable=/sys/class/firmware-attributes/asus-armoury/attributes/dgpu_disable/current_value
    if [[ -e $blacklist ]]; then
        say "Switching the dGPU back on (Standard) before uninstalling"
        if [[ $DRY_RUN == yes ]]; then
            say "would run: $PREFIX/bin/asus-helper gpu set standard"
        else
            "$PREFIX/bin/asus-helper" gpu set standard 2>/dev/null || true
        fi
        if [[ $DRY_RUN == yes || ! -e $dgpu_disable || $(cat "$dgpu_disable") == 0 ]]; then
            as_root rm -f "$blacklist"
        else
            note "The dGPU is still off, so $blacklist was kept: without it the"
            note "NVIDIA driver fails at boot. Remove it after switching the dGPU on."
        fi
    fi
    say "Stopping and removing the asus-helper daemon"
    as_root systemctl disable --now asus-helperd.service 2>/dev/null || true
    as_root rm -f "$UNIT_DIR/asus-helperd.service"
    if [[ -e $ETC_UNIT_DIR/asus-helperd.service ]]; then
        if unit_is_shipped "$ETC_UNIT_DIR/asus-helperd.service"; then
            as_root rm -f "$ETC_UNIT_DIR/asus-helperd.service"
        else
            note "$ETC_UNIT_DIR/asus-helperd.service has local changes and was kept."
        fi
    fi
    as_root systemctl daemon-reload
    for bin in "${BINARIES[@]}"; do
        as_root rm -f "$PREFIX/bin/$bin"
    done
    as_root rm -f "$PREFIX/share/applications/asus-helper.desktop" \
        "$PREFIX/share/icons/hicolor/scalable/apps/asus-helper.svg" \
        "$PREFIX/share/licenses/asus-helper/LICENSE"
    as_root rm -rf "$PREFIX/share/doc/asus-helper"
    as_root rm -rf /run/asus-helper
    note "Kept /etc/asus-helper (your modes and settings). Remove it by hand if you want."
    note "The firmware keeps whatever was applied last until the next reboot."
}

build() {
    if [[ $BIN_DIR == bin ]]; then
        say "Using the prebuilt binaries in bin/"
        return
    fi
    say "Building release binaries (as $build_user)"
    if [[ $DRY_RUN == yes ]]; then
        note "[$build_user] cargo build --release --locked"
        return
    fi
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

# Kestrel is what this project was called before. Whatever its installer
# put on the machine goes away, the settings come along.
kestrel_installed() {
    [[ -e $ETC_UNIT_DIR/kestreld.service || -e /etc/kestrel ]] && return 0
    local bin
    for bin in "${OLD_BINARIES[@]}"; do
        [[ -e $PREFIX/bin/$bin ]] && return 0
    done
    return 1
}

migrate_from_kestrel() {
    kestrel_installed || return 0
    say "Replacing the Kestrel installation (the earlier name of asus-helper)"
    as_root systemctl disable --now kestreld.service 2>/dev/null || true

    # Settings: only when asus-helper has none of its own yet.
    if [[ -f /etc/kestrel/config.toml && ! -e /etc/asus-helper/config.toml ]]; then
        as_root install -Dm644 /etc/kestrel/config.toml /etc/asus-helper/config.toml
        note "Copied /etc/kestrel/config.toml to /etc/asus-helper/config.toml."
    elif [[ -f /etc/kestrel/config.toml ]]; then
        note "/etc/asus-helper/config.toml exists already; /etc/kestrel/config.toml was not copied."
    fi

    # State of the running boot: the GPU MUX position the machine booted
    # with, and the power limits that were written and still have to be
    # taken back on a reset. Losing them would make the new daemon guess.
    local state
    for state in boot_mux limits_written; do
        if [[ -f /run/kestrel/$state && ! -e /run/asus-helper/$state ]]; then
            as_root install -Dm644 "/run/kestrel/$state" "/run/asus-helper/$state"
        fi
    done

    as_root rm -f "$ETC_UNIT_DIR/kestreld.service"
    local bin
    for bin in "${OLD_BINARIES[@]}"; do
        as_root rm -f "$PREFIX/bin/$bin"
    done
    as_root rm -f "$PREFIX/share/applications/kestrel.desktop" \
        "$PREFIX/share/icons/hicolor/scalable/apps/kestrel.svg"
    as_root rm -rf "$PREFIX/share/doc/kestrel"
    as_root rm -rf /run/kestrel
    as_root systemctl daemon-reload

    # A tray icon or window of the old program would only show "not
    # reachable" from here on.
    local user=${SUDO_USER:-$USER}
    if pgrep -u "$user" -x kestrel-gui >/dev/null 2>&1; then
        if [[ $DRY_RUN == yes ]]; then
            note "[$user] pkill -x kestrel-gui"
        else
            pkill -u "$user" -x kestrel-gui || true
        fi
        note "Stopped the running kestrel-gui. Start the new one with: asus-helper-gui --tray"
    fi

    note "/etc/kestrel was left in place. Once asus-helper works for you: sudo rm -r /etc/kestrel"
    note "Replace kestrel, kestrel-gui and kestrel-toggle in your autostart and key"
    note "bindings: the commands are now asus-helper and asus-helper-gui, and the"
    note "window class is asus-helper. 'asus-helper-gui' alone toggles the panel."
}

install_files() {
    say "Installing to $PREFIX (needs root)"
    for bin in "${BINARIES[@]}"; do
        as_root install -Dm755 "$BIN_DIR/$bin" "$PREFIX/bin/$bin"
    done
    as_root install -Dm644 packaging/asus-helper.desktop "$PREFIX/share/applications/asus-helper.desktop"
    as_root install -Dm644 packaging/asus-helper.svg "$PREFIX/share/icons/hicolor/scalable/apps/asus-helper.svg"
    as_root install -Dm644 README.md "$PREFIX/share/doc/asus-helper/README.md"
    as_root install -Dm644 CHANGELOG.md "$PREFIX/share/doc/asus-helper/CHANGELOG.md"
    as_root install -Dm644 packaging/asus-helper-tray.desktop "$PREFIX/share/doc/asus-helper/asus-helper-tray.desktop"
    as_root install -Dm644 LICENSE "$PREFIX/share/licenses/asus-helper/LICENSE"
    as_root install -dm755 /etc/asus-helper
    as_root install -Dm644 packaging/asus-helperd.service "$UNIT_DIR/asus-helperd.service"
    migrate_etc_unit
}

unit_is_shipped() {
    local sum
    sum=$(sha256sum "$1" | cut -d' ' -f1)
    [[ " ${SHIPPED_UNIT_SUMS[*]} " == *" $sum "* ]]
}

# Earlier versions installed the unit to /etc/systemd/system, where it hides
# the one under the prefix. An unedited copy is removed; an edited one is kept
# (it still wins) with a hint, since its edits cannot be merged automatically.
migrate_etc_unit() {
    local old=$ETC_UNIT_DIR/asus-helperd.service
    [[ -e $old ]] || return 0
    if unit_is_shipped "$old"; then
        as_root rm -f "$old"
    else
        note "WARNING: $old has local changes and overrides the new unit in $UNIT_DIR,"
        note "         so this upgrade's unit changes do not apply. Move your changes to a"
        note "         drop-in (sudo systemctl edit asus-helperd) and remove $old."
    fi
}

enable_service() {
    say "Enabling and starting asus-helperd"
    as_root systemctl daemon-reload
    as_root systemctl enable asus-helperd.service
    # restart: also picks up a new binary when upgrading.
    as_root systemctl restart asus-helperd.service
    [[ $DRY_RUN == yes ]] && return
    sleep 1
    if as_root systemctl is-active --quiet asus-helperd.service; then
        note "asus-helperd is running."
    else
        echo "error: asus-helperd did not start. Check: journalctl -u asus-helperd -b" >&2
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
        note "         or use another group with a drop-in (sudo systemctl edit asus-helperd):"
        note "           [Service]"
        note "           ExecStart="
        note "           ExecStart=$PREFIX/bin/asus-helperd --group <group>"
    fi
    for unit in asusd.service supergfxd.service; do
        if systemctl is-active --quiet "$unit" 2>/dev/null; then
            note "WARNING: $unit is running. It controls the same hardware and will"
            note "         fight with asus-helper; disable one of the two."
        fi
    done
    if systemctl is-active --quiet power-profiles-daemon.service 2>/dev/null; then
        note "power-profiles-daemon is running; that is fine. asus-helper follows profile"
        note "changes made through it and re-applies its own limits and fan curves."
    fi
}

next_steps() {
    say "Done"
    note "Try:       asus-helper status"
    note "Panel:     asus-helper-gui        (run it again to close it; bind it to a key)"
    note "Tray:      asus-helper-gui --tray (add it to your session autostart)"
    note "Hotkeys:   'asus-helper mode next' cycles the modes (see README.md)"
    note "Report:    asus-helper report     (what was found on this machine)"
    note "Logs:      journalctl -u asus-helperd -b"
}

case "${1:-}" in
    --uninstall)
        uninstall
        ;;
    "")
        build
        migrate_from_kestrel
        install_files
        enable_service
        check_environment
        next_steps
        ;;
    *)
        echo "usage: $0 [--dry-run] [--uninstall]" >&2
        exit 2
        ;;
esac
