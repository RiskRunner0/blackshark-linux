#!/usr/bin/env bash
set -euo pipefail

# ---------------------------------------------------------------------------
# blackshark-ctl installer
# If pre-built binaries are present alongside this script, installs them
# directly. Otherwise builds from source (requires Rust/cargo).
# To update, run the new version's install.sh over the old one.
# Usage: ./install.sh [--autostart | --no-autostart]
#   Whether the tray icon starts when you log in. Asks if neither is given.
# ---------------------------------------------------------------------------

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN_DIR="${HOME}/.local/bin"
SYSTEMD_DIR="${HOME}/.config/systemd/user"
UDEV_DIR="/etc/udev/rules.d"
APPS_DIR="${HOME}/.local/share/applications"
AUTOSTART_DIR="${HOME}/.config/autostart"
AUTOSTART_FILE="${AUTOSTART_DIR}/blackshark-tray.desktop"

# Colours
RED='\033[0;31m'
GREEN='\033[0;32m'
BOLD='\033[1m'
NC='\033[0m'

info()  { echo -e "${BOLD}==> $*${NC}"; }
ok()    { echo -e "${GREEN}    ok${NC}"; }
die()   { echo -e "${RED}error: $*${NC}" >&2; exit 1; }

# Installs a .desktop file with the full path to its program, because desktop
# sessions often don't have ~/.local/bin on their PATH.
install_desktop_file() {  # <source> <destination> <program>
    local line
    mkdir -p "$(dirname "$2")"
    while IFS= read -r line; do
        [[ "$line" == Exec=* ]] && line="Exec=\"${BIN_DIR}/$3\""
        printf '%s\n' "$line"
    done < "$1" > "$2"
    echo "    $2"
}

is_running() { pgrep -u "$(id -u)" -x "$1" >/dev/null; }

# Starts a program in its own unit, so it keeps running after this terminal closes.
launch() {
    local var env=()
    for var in DISPLAY WAYLAND_DISPLAY XAUTHORITY XDG_CURRENT_DESKTOP XDG_SESSION_TYPE; do
        [[ -n "${!var:-}" ]] && env+=("--setenv=$var")
    done
    systemd-run --user --quiet --collect "${env[@]}" "${BIN_DIR}/$1" \
        || echo "    could not start $1; start it from your app menu or a terminal"
}

AUTOSTART=ask
case "${1:-}" in
    "") ;;
    --autostart) AUTOSTART=yes ;;
    --no-autostart) AUTOSTART=no ;;
    *) die "unknown option: $1 (use --autostart or --no-autostart)" ;;
esac

# ---------------------------------------------------------------------------
# Detect whether pre-built binaries are present
# ---------------------------------------------------------------------------

PREBUILT=true
for bin in blacksharkd blackshark-ctl blackshark-tray blackshark-gui; do
    if [[ ! -x "${REPO_DIR}/${bin}" ]]; then
        PREBUILT=false
        break
    fi
done

# ---------------------------------------------------------------------------
# Checks
# ---------------------------------------------------------------------------

info "Checking dependencies"

if [[ "$PREBUILT" == false ]]; then
    command -v cargo >/dev/null 2>&1 || die "cargo not found — install Rust from https://rustup.rs, or download a pre-built release"
fi
command -v systemctl >/dev/null 2>&1 || die "systemctl not found — this installer requires systemd"

ok

# ---------------------------------------------------------------------------
# Build (only if no pre-built binaries found)
# ---------------------------------------------------------------------------

if [[ "$PREBUILT" == true ]]; then
    info "Using pre-built binaries"
    ok
else
    info "Building release binaries (this may take a minute)"
    cd "$REPO_DIR"
    cargo build --release -p blacksharkd -p blackshark-ctl -p blackshark-tray -p blackshark-gui
    for bin in blacksharkd blackshark-ctl blackshark-tray blackshark-gui; do
        cp "target/release/${bin}" "${REPO_DIR}/${bin}"
    done
    ok
fi

# ---------------------------------------------------------------------------
# Install binaries
# ---------------------------------------------------------------------------

# Windows and tray icons left over from the old version would keep running next to
# the new ones, so close them now and open them again at the end.
tray_was_running=false
gui_was_running=false
if is_running blackshark-tray; then tray_was_running=true; fi
if is_running blackshark-gui; then gui_was_running=true; fi
if $tray_was_running || $gui_was_running; then
    info "Closing the running BlackShark apps (they reopen at the end)"
    for bin in blackshark-gui blackshark-tray; do
        pkill -u "$(id -u)" -x "$bin" || true
        for _ in {1..20}; do is_running "$bin" || break; sleep 0.1; done
    done
    ok
fi

info "Installing binaries to ${BIN_DIR}"
mkdir -p "$BIN_DIR"

for bin in blacksharkd blackshark-ctl blackshark-tray blackshark-gui; do
    install -m755 "${REPO_DIR}/${bin}" "${BIN_DIR}/${bin}"
    echo "    ${BIN_DIR}/${bin}"
done
ok

# Make sure ~/.local/bin is on PATH (common omission on fresh systems).
if [[ ":$PATH:" != *":${BIN_DIR}:"* ]]; then
    echo ""
    echo -e "${RED}warning: ${BIN_DIR} is not in your PATH.${NC}"
    echo "         Add this to your shell profile (~/.bashrc, ~/.zshrc, etc.):"
    echo "           export PATH=\"\$HOME/.local/bin:\$PATH\""
    echo ""
fi

# ---------------------------------------------------------------------------
# Systemd user service
# ---------------------------------------------------------------------------

info "Installing systemd user service"
mkdir -p "$SYSTEMD_DIR"
install -m644 "${REPO_DIR}/pkg/blacksharkd.service" "${SYSTEMD_DIR}/blacksharkd.service"
echo "    ${SYSTEMD_DIR}/blacksharkd.service"

systemctl --user daemon-reload
systemctl --user enable blacksharkd
systemctl --user restart blacksharkd
echo "    enabled and started blacksharkd"
ok

# ---------------------------------------------------------------------------
# App menu entry and tray at login
# ---------------------------------------------------------------------------

info "Adding BlackShark Control to the app menu"
install_desktop_file "${REPO_DIR}/pkg/blackshark-gui.desktop" "${APPS_DIR}/blackshark-gui.desktop" blackshark-gui
ok

if [[ "$AUTOSTART" == ask ]]; then
    if [[ -e "$AUTOSTART_FILE" ]]; then
        AUTOSTART=yes  # already set up: keep it, with the current path
    elif [[ -t 0 ]]; then
        read -rp "Show the battery tray icon when you log in? [Y/n] " answer || answer=n
        [[ "$answer" =~ ^[Nn] ]] && AUTOSTART=no || AUTOSTART=yes
    else
        AUTOSTART=no
    fi
fi
if [[ "$AUTOSTART" == yes ]]; then
    info "Starting the tray icon at login"
    install_desktop_file "${REPO_DIR}/pkg/blackshark-tray.desktop" "$AUTOSTART_FILE" blackshark-tray
    ok
elif [[ -e "$AUTOSTART_FILE" ]]; then
    info "Not starting the tray icon at login"
    rm -f "$AUTOSTART_FILE"
    ok
fi

# ---------------------------------------------------------------------------
# Start the apps
# ---------------------------------------------------------------------------

# Before the udev step, so that cancelling its password prompt doesn't leave them closed.
# The settings app starts the tray itself.
if $gui_was_running; then
    launch blackshark-gui
elif $tray_was_running || [[ "$AUTOSTART" == yes ]]; then
    launch blackshark-tray
fi

# ---------------------------------------------------------------------------
# udev rule (requires sudo)
# ---------------------------------------------------------------------------

# Most updates don't change the rule, and then no password is needed.
if cmp -s "${REPO_DIR}/pkg/70-blackshark.rules" "${UDEV_DIR}/70-blackshark.rules" \
    && [[ ! -e "${UDEV_DIR}/99-blackshark.rules" ]]; then
    info "udev rule is already up to date"
else
    info "Installing udev rule (requires sudo)"
    sudo install -m644 "${REPO_DIR}/pkg/70-blackshark.rules" "${UDEV_DIR}/70-blackshark.rules"
    echo "    ${UDEV_DIR}/70-blackshark.rules"
    # Releases before 0.1.8 installed it as 99-, where the uaccess tag came too late to apply.
    if [[ -e "${UDEV_DIR}/99-blackshark.rules" ]]; then
        sudo rm -f "${UDEV_DIR}/99-blackshark.rules"
        echo "    removed old ${UDEV_DIR}/99-blackshark.rules"
    fi
    sudo udevadm control --reload-rules
    sudo udevadm trigger
    echo "    udev rules reloaded"
fi
ok

# ---------------------------------------------------------------------------
# Done
# ---------------------------------------------------------------------------

echo ""
echo -e "${GREEN}${BOLD}Installation complete.${NC}"
echo ""
echo "  Next steps:"
echo ""
echo "  1. If this is your first install, unplug the USB dongle and plug it back in."
echo ""
echo "  2. Open BlackShark Control from your app menu (or run blackshark-gui)."
echo "     It also starts the tray icon, which shows the battery level."
echo ""
echo "  Headset not detected? Run pkg/diagnose.sh and attach the output to an issue."
echo "  To update later, run ./install.sh from the new version. To remove everything: ./uninstall.sh"
