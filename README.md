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

Requires Linux with a systemd user session. Tested on Arch/CachyOS (KDE, Wayland).

1. Download the latest tarball from [Releases](https://github.com/RiskRunner0/blackshark-linux/releases).
2. Run:
   ```bash
   tar xzf blackshark-ctl-*.tar.gz && cd blackshark-ctl-*
   ./install.sh
   ```
3. Unplug and re-plug the dongle.

To build from source instead, clone the repo and run `./install.sh` (needs [Rust](https://rustup.rs)).
The script installs binaries to `~/.local/bin`, starts `blacksharkd` as a systemd user service, and
installs the udev rule (needs `sudo`).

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

`blackshark-gui` opens the settings panel (its Advanced tab has daemon controls, a log viewer and the
experimental PipeWire game/chat mix). `blackshark-tray` shows battery and quick toggles; to start it on
login: `install -m644 pkg/blackshark-tray.desktop ~/.config/autostart/`.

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
| `dongle itself is not responding` | The dongle is mute, not the headset. On the Xbox edition (`1532:0a55`) this is almost always the missing USB quirk — see below. |
| `headset connected` | Working. |

If it's stuck on "waiting for headset", the dongle isn't linked to the headset (audio can still play,
because the dongle is also a USB sound card). Check that the headset is on, in 2.4GHz mode (green LED,
not white/Bluetooth), and on firmware 1.3.x+. If it lost its pairing, re-pair it with Razer's pairing
tool on Windows ([#7](https://github.com/RiskRunner0/blackshark-linux/issues/7)).

### Xbox receiver (`1532:0a55`) stays mute

Symptom: the log reaches `dongle opened, waiting for wireless link`, then every attempt logs
`dongle itself is not responding`, while audio plays fine and a replug changes nothing. The headset may
be on, linked and at full charge.

The Xbox receiver does not serve the control interface at all until it has been enumerated with the
255-byte configuration-descriptor workaround. Select it with a USB quirk — on the kernel command line
for a permanent fix:

```
usbcore.quirks=1532:0a55:r
```

or at runtime, followed by a physical replug so the dongle re-enumerates:

```bash
echo 1532:0a55:r | sudo tee /sys/module/usbcore/parameters/quirks
```

Check that it took effect — the device's own attribute must gain the `0x80000` bit:

```bash
cat /sys/bus/usb/devices/*/quirks          # 0x80000 on the right device
```

Measured here on `1532:0a55`, firmware 1.4.4.0, headset linked: without the quirk, both `blacksharkd`
and a raw report-`0x02` probe receive **zero** bytes on endpoint `0x84`; with the quirk applied at
enumeration, `blackshark-ctl status` returns the real battery level and the daemon restores the saved
config normally. The audio interface is unaffected either way.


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

The udev rule (`pkg/99-blackshark.rules`) matches the USB IDs below, tags the device `uaccess` and grants the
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
