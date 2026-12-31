# blackshark-ctl

Linux userspace driver for the **Razer BlackShark V3 Pro** (PC and Xbox editions) and
**Razer BlackShark V2 X HyperSpeed (V2 HS)** wireless headsets.
Controls sidetone, EQ presets, ANC and power savings without Razer Synapse or Windows.

![Device tab showing battery, connection status and audio controls](assets/Device_page.png)

## Features

- Sidetone (0–15), EQ presets (9), ANC (on/off, level 1–4), power-savings timeout
- Battery percentage and charging state
- Settings persist in `~/.config/blackshark/config.toml` and are restored on reconnect
- System tray, settings GUI and a scriptable CLI (`status` prints JSON for waybar)

![System tray menu with headset controls and daemon status](assets/tray_icon.png)

## Install

Requires Linux with a systemd user session. Tested on Arch/CachyOS and Bazzite (KDE, Wayland).

1. Download the latest tarball from [Releases](https://github.com/RiskRunner0/blackshark-linux/releases).
2. Run:
   ```bash
   tar xzf blackshark-ctl-*.tar.gz && cd blackshark-ctl-*
   ./install.sh
   ```
3. Unplug and re-plug the dongle.
4. Open **BlackShark Control** from your app menu.

To update, do steps 1 and 2 with the new version. Your settings are kept, and a running tray or settings
window is replaced by the new one.

To build from source instead, clone the repo and run `./install.sh` (needs [Rust](https://rustup.rs)).
The script installs binaries to `~/.local/bin`, starts `blacksharkd` as a systemd user service, adds the app
menu entry, asks whether to show the tray icon at login (or pass `--autostart` / `--no-autostart`), and installs
the udev rule (needs `sudo`).

**Firmware 1.3.x or later is required** on both the headset and the dongle (update via Synapse on Windows).

To remove everything: `./uninstall.sh` (add `--purge` to also delete your settings).

## Usage

```bash
blackshark-ctl status                         # JSON
blackshark-ctl battery
blackshark-ctl sidetone <0-15>
blackshark-ctl eq <0-8>                       # 0 = Flat
blackshark-ctl anc <on|off> [level 1-4]
blackshark-ctl power-savings <0|15|30|45|60>  # minutes
blackshark-ctl monitor                        # stream live changes
```

**BlackShark Control** (`blackshark-gui`) is the settings window. Its Advanced tab has daemon controls, a log
viewer and the experimental PipeWire game/chat mix. Opening it also starts the tray icon (`blackshark-tray`), which
shows battery and quick toggles and stays when you close the window. Click the icon to get the window back.
Only one copy of each runs. On GNOME, the tray icon needs the AppIndicator extension.

## Troubleshooting

`blackshark-ctl status` says "headset is not connected"? Check the daemon log:

```bash
journalctl --user -u blacksharkd -f
```

| Log line | Meaning |
|---|---|
| `cannot open dongle: ... not visible` | Dongle unplugged, or no permission on `/dev/hidraw*`. Replug it after installing. |
| `cannot open dongle: ... no HID interface 5` | Different interface layout on your firmware. Please open an issue. |
| `waiting for headset ...` | Dongle is fine but the headset isn't answering. See below. |
| `dongle itself is not responding` | The dongle is ignoring commands, usually because of a missing USB quirk. See [below](#dongle-ignores-commands-but-audio-works). |
| `headset connected` | Working. |

If it's stuck on "waiting for headset", first rule out the [USB quirk](#dongle-ignores-commands-but-audio-works).
Otherwise the dongle isn't linked to the headset (audio can still play,
because the dongle is also a USB sound card). Check that the headset is on, in 2.4GHz mode (green LED,
not white/Bluetooth), and on firmware 1.3.x+. If it lost its pairing, re-pair it with Razer's pairing
tool on Windows ([#7](https://github.com/RiskRunner0/blackshark-linux/issues/7)).

### Dongle ignores commands but audio works

V3 Pro dongles can ignore every command when Linux reads their USB configuration in its usual way instead of
the way Windows does. Audio still works, and replugging doesn't help. A kernel quirk switches to the Windows way.

- **PC dongle (`1532:0577`):** built into kernels 7.3.10, 6.18.69 and 6.12.123, and later releases of those series.
  On those kernels, don't set it yourself (see the warning below). On older ones, use `1532:0577:r`.
- **Xbox dongle (`1532:0a55`):** not built in. Use `1532:0a55:r`.

Check your kernel with `uname -r`. The quirk can be set on kernels 7.2+, 7.1.9+, 6.18.45+ and 6.12.118+. To try it
until the next reboot, run this with the value for your dongle (it replaces any other `usbcore` quirks you set), then
unplug and re-plug the dongle:

```bash
echo '1532:0577:r' | sudo tee /sys/module/usbcore/parameters/quirks
```

To keep it, add `usbcore.quirks=1532:0577:r` to your kernel command line and reboot. On Bazzite and other
Fedora Atomic systems:

```bash
sudo rpm-ostree kargs --append-if-missing=usbcore.quirks=1532:0577:r
```

> [!WARNING]
> **Remove the setting once your kernel has the quirk built in.** The kernel treats it as a toggle, so on those
> kernels it turns the quirk *off* and the dongle stops responding again. Take it out of your kernel command line and
> reboot. On Bazzite and other Fedora Atomic systems:
>
> ```bash
> sudo rpm-ostree kargs --delete-if-present=usbcore.quirks=1532:0577:r
> ```

`pkg/diagnose.sh` shows whether the quirk is active on your dongle, and warns if the setting is cancelling it.

When opening an issue, attach the output of:

```bash
pkg/diagnose.sh > blackshark-diagnostics.txt
```

For protocol-level logs, run the daemon in the foreground:

```bash
systemctl --user stop blacksharkd
RUST_LOG=blacksharkd=debug,blackshark_device=debug blacksharkd
```

## How it works

```
blackshark-ctl / -tray / -gui ──D-Bus (net.blackshark1, session bus)──> blacksharkd ──hidapi──> dongle (USB)
```

`blacksharkd` is the only process that touches `/dev/hidraw*`; everything else talks to it over D-Bus.
Crates live in `crates/` (`protocol`, `device`, `blackshark-client`, `blacksharkd`, and the three front ends).

The udev rule (`pkg/70-blackshark.rules`) matches the USB IDs below, tags the device `uaccess` and grants the
`users` group access. The control interface takes 64-byte reports (report ID `0x02`) in Razer's custom protocol.

## Supported headsets

| | V3 Pro (PC, Xbox) | V2 X HyperSpeed |
|---|---|---|
| USB ID | `1532:0577`, `1532:0a55` | `1532:0565` |
| HID control interface | 5 | 3 |
| Battery, sidetone, power savings | Yes | Yes (sidetone can be quiet) |
| EQ presets | Yes (no effect reported on Xbox, [#43](https://github.com/RiskRunner0/blackshark-linux/issues/43)) | No, the dongle times out; use EasyEffects instead |
| ANC | Yes | No ANC hardware |

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
