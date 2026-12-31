#!/usr/bin/env bash
# Collects everything needed to debug a "headset not connected" report.
# Usage: ./diagnose.sh > blackshark-diagnostics.txt   (then attach it to the issue)
# Contains no secrets; review before posting if you like.

# USB product IDs of supported dongles (vendor 1532).
PIDS=(0577 0a55 0565)  # V3 Pro, V3 Pro Xbox, V2 HS

section() { printf '\n===== %s =====\n' "$*"; }
run() { printf '$ %s\n' "$*"; "$@" 2>&1; }

section "system"
run uname -srm
grep -E '^(PRETTY_NAME|VERSION_ID)=' /etc/os-release
echo "session: ${XDG_SESSION_TYPE:-?} / ${XDG_CURRENT_DESKTOP:-?}"
run id

section "installed binaries"
for b in blacksharkd blackshark-ctl blackshark-tray blackshark-gui; do
    which -a "$b" 2>/dev/null | awk '!seen[$0]++' | grep . || echo "$b: NOT FOUND"
done
# Not blacksharkd: releases before 0.1.5 have no --version and would start a second daemon.
command -v blackshark-ctl >/dev/null && run blackshark-ctl --version

section "usb (Razer devices)"
lsusb 2>/dev/null | grep -i 1532 || echo "no Razer USB devices found"
for pid in "${PIDS[@]}"; do
    lsusb -d "1532:$pid" -v 2>/dev/null | grep -E 'bcdDevice|iProduct|bInterfaceNumber|bInterfaceClass|bEndpointAddress'
done

section "usb config-descriptor quirk"
usb_quirks=$(cat /sys/module/usbcore/parameters/quirks 2>/dev/null)
echo "usbcore.quirks=$usb_quirks"
for d in /sys/bus/usb/devices/*; do
    [[ "$(cat "$d/idVendor" 2>/dev/null)" == 1532 ]] || continue
    q=$(cat "$d/quirks" 2>/dev/null) || continue
    pid=$(cat "$d/idProduct")
    (( q & 0x80000 )) && state="active" || state="NOT active"
    echo "1532:$pid quirks=$q ($state)"
    # The kernel XORs usbcore.quirks with its built-in table, so setting a built-in quirk removes it.
    if [[ "$state" == "NOT active" && ",$usb_quirks," =~ ,1532:0*${pid#0}:[a-z]*r ]]; then
        echo "  WARNING: usbcore.quirks sets this quirk, but it is not in effect. If your kernel has the fix"
        echo "  built in (7.3.10+, 6.18.69+ or 6.12.123+ for 0577), the setting turns it OFF: remove it from the"
        echo "  kernel command line, reboot and replug. On an older kernel, replug the dongle or update the kernel."
    fi
done

section "hidraw nodes for supported dongles (1532:${PIDS[*]})"
found=0
pid_re=$(IFS='|'; echo "${PIDS[*]}")  # 0577|0a55|...
for n in /dev/hidraw*; do
    props=$(udevadm info -q property "$n" 2>/dev/null)
    grep -qE "^ID_MODEL_ID=($pid_re)$" <<<"$props" || continue
    found=1
    echo "$n pid=$(grep ID_MODEL_ID= <<<"$props" | cut -d= -f2) iface=$(grep ID_USB_INTERFACE_NUM <<<"$props" | cut -d= -f2)"
    ls -l "$n"
    getfacl -p "$n" 2>/dev/null | grep -E '^(user|group):' || true
    [[ -r "$n" && -w "$n" ]] && echo "  access: OK" || echo "  access: DENIED for $(id -un)"
done
(( found )) || echo "no hidraw node found: dongle not plugged in, or udev rule not applied (replug the dongle)"

section "udev rule"
found_rule=0
for r in /etc/udev/rules.d/70-blackshark.rules /etc/udev/rules.d/99-blackshark.rules; do
    [[ -e "$r" ]] && { run cat "$r"; found_rule=1; }
done
(( found_rule )) || echo "no blackshark udev rule installed"

section "audio devices"
(pactl list short sinks 2>/dev/null | grep -i -E 'razer|blackshark') || echo "no BlackShark audio sink (headset audio path not up?)"

section "daemon"
run systemctl --user status blacksharkd --no-pager -l
run busctl --user introspect net.blackshark1 /net/blackshark1/Headset net.blackshark1.Headset
run blackshark-ctl status

section "daemon log (last 80 lines)"
journalctl --user -u blacksharkd -n 80 --no-pager 2>&1

# The service logs at info level; protocol detail only appears at debug level.
# Run the daemon in the foreground with debug logging for a short window.
# The service is stopped first (both can't own the D-Bus name or the dongle) and
# restarted afterwards if it was running.
section "daemon debug run (15s)"
if command -v blacksharkd >/dev/null; then
    was_active=0
    systemctl --user is-active --quiet blacksharkd && was_active=1
    (( was_active )) && systemctl --user stop blacksharkd
    RUST_LOG=blacksharkd=debug,blackshark_device=debug NO_COLOR=1 \
        timeout 15 blacksharkd 2>&1 | sed 's/\x1b\[[0-9;]*m//g'
    (( was_active )) && systemctl --user start blacksharkd
else
    echo "blacksharkd not found on PATH; skipped"
fi
