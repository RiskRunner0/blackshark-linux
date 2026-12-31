use std::time::{Duration, Instant};

use anyhow::Result;
use hidapi::HidDevice;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use blackshark_device as device;
use blackshark_protocol::{cmd, Report};

use crate::config::Config;
use crate::state::SharedState;

// ---------------------------------------------------------------------------
// Public command API
// ---------------------------------------------------------------------------

pub struct BatteryState {
    pub percentage: u8,
    pub charging: bool,
}

pub enum HidCommand {
    SetSidetone {
        level: u8,
        reply: oneshot::Sender<Result<()>>,
    },
    GetBattery {
        reply: oneshot::Sender<Result<BatteryState>>,
    },
    SetAnc {
        enabled: bool,
        level: u8,
        reply: oneshot::Sender<Result<()>>,
    },
    SetPowerSavings {
        minutes: u8,
        reply: oneshot::Sender<Result<()>>,
    },
    SetEq {
        preset: u8,
        reply: oneshot::Sender<Result<()>>,
    },
    /// Sent when config changes — restores all settings to the device.
    ApplyConfig { config: Config },
    /// Periodic wakeup sent by a tokio timer — drives reconnect + battery poll.
    Tick,
}

// ---------------------------------------------------------------------------
// Actor entry point
// ---------------------------------------------------------------------------

const BATTERY_POLL_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// After the RF link comes up the headset ACKs Set commands but throws them
/// away for the first few seconds (measured on the V3 Pro Xbox: a restore sent
/// 37 ms after "headset connected" reads back as untouched, the same writes
/// 20 s later stick). So the post-connect restore is deferred, then verified
/// against the device read-back and retried when it did not take.
const RESTORE_SETTLE: Duration = Duration::from_secs(6);
const RESTORE_RETRY: Duration = Duration::from_secs(4);
const RESTORE_ATTEMPTS: u8 = 3;

/// Spawn the HID actor on a dedicated OS thread.
///
/// `HidDevice` is not `Send`, so all HID I/O stays on this thread.
/// Communication with async callers is via the mpsc channel + oneshot replies.
pub fn spawn(
    rx: mpsc::Receiver<HidCommand>,
    state_tx: watch::Sender<SharedState>,
    initial_config: Config,
) {
    std::thread::Builder::new()
        .name("hid-actor".into())
        .spawn(move || run(rx, state_tx, initial_config))
        .expect("failed to spawn hid-actor thread");
}

fn run(
    mut rx: mpsc::Receiver<HidCommand>,
    state_tx: watch::Sender<SharedState>,
    // Latest known config, kept current by ApplyConfig so a reconnect restores
    // what the user last chose rather than what was on disk at daemon start.
    mut config: Config,
) {
    let mut open_err_logged = false;
    let mut dev: Option<HidDevice> = try_open(&mut open_err_logged);
    let mut next_battery_poll = Instant::now(); // poll immediately on first tick
    let mut device_ready = false; // true after first successful battery poll
    let mut rf_wait_count: u32 = 0;
    // Post-connect restore is deferred until the link has settled; see RESTORE_SETTLE.
    let mut restore_at: Option<Instant> = None;
    let mut restore_left: u8 = RESTORE_ATTEMPTS;

    while let Some(cmd) = rx.blocking_recv() {
        match cmd {
            HidCommand::Tick => {
                // Deferred post-connect restore: once the link has settled, apply
                // the config, verify it against the device and retry what did not
                // stick (the headset ignores everything written too early).
                if let Some(at) = restore_at {
                    if Instant::now() >= at {
                        restore_at = None;
                        if let Some(d) = &dev {
                            restore_config(d, &config);
                            let matched = sync_from_device(d, &config, &state_tx);
                            if matched {
                                info!("config restored to the headset");
                            } else if restore_left > 1 {
                                restore_left -= 1;
                                restore_at = Some(Instant::now() + RESTORE_RETRY);
                                warn!(
                                    attempts_left = restore_left,
                                    "config did not take on the headset; retrying"
                                );
                            } else {
                                warn!(
                                    "could not confirm the config on the device after {RESTORE_ATTEMPTS} attempts"
                                );
                            }
                        }
                    }
                }
                if dev.is_none() {
                    if let Some(d) = try_open(&mut open_err_logged) {
                        dev = Some(d);
                        device_ready = false;
                        // Re-armed once the headset answers.
                        restore_at = None;
                        // Probe the new handle now; the old schedule may be minutes away
                        // when the handle was dropped by a failed Set* (e.g. after a replug).
                        next_battery_poll = Instant::now();
                    }
                }
                if Instant::now() >= next_battery_poll {
                    if let Some(d) = &dev {
                        match query_battery(d) {
                            Ok(b) => {
                                next_battery_poll = Instant::now() + BATTERY_POLL_INTERVAL;
                                debug!(
                                    percentage = b.percentage,
                                    charging = b.charging,
                                    "battery poll"
                                );
                                if !device_ready {
                                    // First successful battery poll = wireless link established.
                                    device_ready = true;
                                    rf_wait_count = 0;
                                    let firmware = query_firmware(d)
                                        .inspect_err(|e| {
                                            warn!("firmware version read failed: {e:#}")
                                        })
                                        .unwrap_or_default();
                                    info!(percentage = b.percentage, firmware, "headset connected");
                                    state_tx.send_modify(|s| {
                                        s.connected = true;
                                        s.battery_pct = b.percentage;
                                        s.charging = b.charging;
                                        s.firmware_version = firmware;
                                    });
                                    // Not now: the headset drops writes for a few
                                    // seconds after link-up. Arm the deferred restore
                                    // and let the next ticks do it, verified.
                                    restore_left = RESTORE_ATTEMPTS;
                                    restore_at = Some(Instant::now() + RESTORE_SETTLE);
                                    info!(
                                        delay_secs = RESTORE_SETTLE.as_secs(),
                                        "deferring config restore until the link settles"
                                    );
                                } else {
                                    state_tx.send_modify(|s| {
                                        // A failed Set* may have cleared this while the
                                        // link was briefly down; a good poll proves it's back.
                                        s.connected = true;
                                        s.battery_pct = b.percentage;
                                        s.charging = b.charging;
                                    });
                                }
                            }
                            Err(e) => {
                                // Only a hidapi I/O error means the dongle is gone. Anything
                                // else (bad status, odd payload) is the dongle talking to us,
                                // so keep the handle — and always log it, it's diagnostic.
                                let io_error = is_io_error(&e);
                                if !io_error && !is_link_down(&e) {
                                    warn!("unexpected battery poll response: {e:#}");
                                }
                                let attempt = if device_ready { 1 } else { rf_wait_count + 1 };
                                debug!(attempt, error = %e, "battery poll failed");
                                // On the first failure and periodically after, ask the dongle
                                // itself whether it is alive — this separates "headset off /
                                // not linked" from "dongle stuck" in the log.
                                if !io_error && (attempt == 1 || attempt % 12 == 0) {
                                    log_dongle_probe(d, attempt);
                                }
                                if io_error {
                                    dev = None;
                                }
                                if device_ready {
                                    warn!("headset disconnected: {e}");
                                    device_ready = false;
                                    restore_at = None;
                                    rf_wait_count = 0;
                                    state_tx.send_modify(|s| s.connected = false);
                                } else {
                                    rf_wait_count += 1;
                                    if rf_wait_count == 1 || rf_wait_count.is_multiple_of(12) {
                                        info!(
                                            attempt = rf_wait_count,
                                            error = %e,
                                            "waiting for headset (is it powered on and paired to the dongle?)"
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }

            HidCommand::SetSidetone { level, reply } => {
                info!(level, "set_sidetone");
                let result = with_dev(&mut dev, &state_tx, |d| set_sidetone(d, level));
                match &result {
                    Ok(()) => {
                        info!(level, "set_sidetone ok");
                        state_tx.send_modify(|s| s.sidetone = level);
                    }
                    Err(e) => warn!("set_sidetone failed: {e}"),
                }
                let _ = reply.send(result);
            }

            HidCommand::SetAnc {
                enabled,
                level,
                reply,
            } => {
                info!(enabled, level, "set_anc");
                let result = with_dev(&mut dev, &state_tx, |d| set_anc(d, enabled, level));
                match &result {
                    Ok(()) => {
                        info!(enabled, level, "set_anc ok");
                        state_tx.send_modify(|s| {
                            s.anc_enabled = enabled;
                            s.anc_level = level;
                        });
                    }
                    Err(e) => warn!("set_anc failed: {e}"),
                }
                let _ = reply.send(result);
            }

            HidCommand::SetPowerSavings { minutes, reply } => {
                info!(minutes, "set_power_savings");
                let result = with_dev(&mut dev, &state_tx, |d| set_power_savings(d, minutes));
                match &result {
                    Ok(()) => {
                        info!(minutes, "set_power_savings ok");
                        state_tx.send_modify(|s| s.power_savings_minutes = minutes);
                    }
                    Err(e) => warn!("set_power_savings failed: {e}"),
                }
                let _ = reply.send(result);
            }

            HidCommand::SetEq { preset, reply } => {
                info!(preset, "set_eq");
                let result = with_dev(&mut dev, &state_tx, |d| set_eq_preset(d, preset));
                match &result {
                    Ok(()) => {
                        info!(preset, "set_eq ok");
                        state_tx.send_modify(|s| s.eq_preset = preset);
                    }
                    Err(e) => warn!("set_eq failed: {e}"),
                }
                let _ = reply.send(result);
            }

            HidCommand::GetBattery { reply } => {
                info!("get_battery");
                let result = with_dev(&mut dev, &state_tx, query_battery);
                match &result {
                    Ok(b) => {
                        info!(
                            percentage = b.percentage,
                            charging = b.charging,
                            "get_battery ok"
                        );
                        state_tx.send_modify(|s| {
                            s.battery_pct = b.percentage;
                            s.charging = b.charging;
                        });
                    }
                    Err(e) => warn!("get_battery failed: {e}"),
                }
                let _ = reply.send(result);
            }

            HidCommand::ApplyConfig { config: new_config } => {
                config = new_config;
                if let Some(d) = &dev {
                    restore_config(d, &config);
                    sync_from_device(d, &config, &state_tx);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Open the dongle's hidraw control interface.
/// Does NOT wait for the wireless RF link — the Tick handler detects readiness via
/// battery poll and restores config then. Open failures are logged once per outage
/// (a missing device is normal; a permission error is not).
fn try_open(err_logged: &mut bool) -> Option<HidDevice> {
    match device::open() {
        Err(e) => {
            if !*err_logged {
                warn!("cannot open dongle: {e:#}");
                *err_logged = true;
            }
            None
        }
        Ok(d) => {
            *err_logged = false;
            info!("dongle opened, waiting for wireless link");
            Some(d)
        }
    }
}

/// Ask the dongle itself (not the headset) for its edition ID and log the outcome.
///
/// Read-only; Synapse sends the same command routinely. The point is the log line:
/// if the dongle answers, the headset is off/unpaired; if even the dongle is silent,
/// it is in the stuck state that only a physical replug has been seen to clear.
fn log_dongle_probe(dev: &HidDevice, attempt: u32) {
    let report = Report::new_with_flags(
        0x60,
        cmd::FLAGS_DONGLE,
        cmd::EDITION_CLASS,
        cmd::EDITION_ID,
        &[0x00, 0x00],
    );
    match device::send(dev, &report) {
        Ok(r) => info!(
            attempt,
            edition = r.args().first().copied().unwrap_or(0),
            "dongle responds, headset does not (headset off, out of range, or not paired to this dongle)"
        ),
        Err(e) if is_link_down(&e) => {
            if let Some(id) = dongle_missing_usb_quirk() {
                if usbcore_quirks_set(id) {
                    warn!(
                        attempt,
                        "dongle itself is not responding; usbcore.quirks={id}:r is set but not \
                         in effect. Kernels with this fix built in treat the setting as a toggle, \
                         so there it turns the fix off: remove it and replug the dongle. \
                         On an older kernel, replug the dongle or update the kernel \
                         (see Troubleshooting in the README)"
                    )
                } else {
                    warn!(
                        attempt,
                        "dongle itself is not responding; {id} was enumerated without the USB \
                         config-descriptor quirk it needs: update your kernel, or set \
                         usbcore.quirks={id}:r until your kernel has it built in, and replug \
                         the dongle (see Troubleshooting in the README)"
                    )
                }
            } else {
                warn!(
                    attempt,
                    "dongle itself is not responding; unplug the dongle for ~10s and plug it back in \
                     (a reboot is not enough, USB power stays on)"
                )
            }
        }
        Err(e) => warn!(attempt, "dongle probe failed: {e:#}"),
    }
}

/// True when the error means the dongle is alive but the headset is not linked,
/// as opposed to an I/O failure on the hidraw handle.
fn is_link_down(e: &anyhow::Error) -> bool {
    e.downcast_ref::<device::NoResponse>().is_some()
}

/// `USB_QUIRK_WINDOWS_CONFIG_REQ_SIZE` (quirk letter `r`) in the kernel's
/// `include/linux/usb/quirks.h`.
const USB_QUIRK_WINDOWS_CONFIG_REQ_SIZE: u32 = 1 << 19;

/// The USB ID of a plugged-in V3 Pro dongle that was enumerated without the
/// 255-byte config-descriptor read, if there is one.
///
/// Without it these dongles can ignore every command on interface 5, even their own
/// edition query, while audio keeps working. A replug alone does not help, so the
/// log should point at the quirk. The device's own `quirks` attribute covers both
/// ways of getting it: the kernel's built-in table and `usbcore.quirks`.
fn dongle_missing_usb_quirk() -> Option<&'static str> {
    let entries = std::fs::read_dir("/sys/bus/usb/devices").ok()?;
    entries.flatten().find_map(|entry| {
        let read = |name: &str| std::fs::read_to_string(entry.path().join(name)).ok();
        let id = match (read("idVendor")?.trim(), read("idProduct")?.trim()) {
            ("1532", "0577") => "1532:0577",
            ("1532", "0a55") => "1532:0a55",
            _ => return None,
        };
        lacks_config_req_quirk(&read("quirks")?).then_some(id)
    })
}

/// Whether a sysfs `quirks` value (e.g. `0x80000`) lacks the quirk. Unparsable
/// values count as "not lacking" so we never give advice we can't back up.
fn lacks_config_req_quirk(attr: &str) -> bool {
    u32::from_str_radix(attr.trim().trim_start_matches("0x"), 16)
        .is_ok_and(|bits| bits & USB_QUIRK_WINDOWS_CONFIG_REQ_SIZE == 0)
}

/// Whether the user set the quirk for `id` ("1532:0577") through `usbcore.quirks`.
///
/// The kernel XORs that setting with its built-in table, so if it is set and the device
/// still lacks the quirk, the setting is most likely what turned the built-in one off.
fn usbcore_quirks_set(id: &str) -> bool {
    std::fs::read_to_string("/sys/module/usbcore/parameters/quirks")
        .is_ok_and(|param| lists_config_req_quirk(&param, id))
}

/// Whether a `usbcore.quirks` value (`vid:pid:letters,...`) has the letter `r` for `id`.
fn lists_config_req_quirk(param: &str, id: &str) -> bool {
    let hex = |s: &str| u16::from_str_radix(s.trim(), 16).ok();
    let Some((vid, pid)) = id.split_once(':') else {
        return false;
    };
    param.split(',').any(|entry| {
        let mut fields = entry.trim().splitn(3, ':');
        let mut next = || fields.next().unwrap_or_default();
        hex(next()) == hex(vid) && hex(next()) == hex(pid) && next().contains('r')
    })
}

/// True when the hidraw handle itself failed (dongle unplugged) and must be reopened.
fn is_io_error(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<hidapi::HidError>())
}

/// Apply all config values to the device. Logs but does not fail on errors —
/// best-effort restore so a single bad command doesn't block the rest.
fn restore_config(dev: &HidDevice, config: &Config) {
    info!(
        sidetone = config.sidetone,
        anc = config.anc_enabled,
        power_savings = config.power_savings_minutes,
        "restoring config to device"
    );

    if let Err(e) = set_sidetone(dev, config.sidetone) {
        warn!("restore sidetone failed: {e}");
    }
    if config.eq_preset > 0 {
        if let Err(e) = set_eq_preset(dev, config.eq_preset) {
            warn!("restore eq failed: {e}");
        }
    }
    if let Err(e) = set_anc(dev, config.anc_enabled, config.anc_level) {
        warn!("restore anc failed: {e}");
    }
    if let Err(e) = set_power_savings(dev, config.power_savings_minutes) {
        warn!("restore power_savings failed: {e}");
    }
}

/// Read sidetone, ANC and auto power-off back from the headset and publish them,
/// so D-Bus/`status` show what the device actually has rather than what we sent.
/// Warns when a value differs from `expected`. Returns `false` then, or when nothing
/// could be read, so the caller can retry a restore that did not take.
fn sync_from_device(
    dev: &HidDevice,
    expected: &Config,
    state_tx: &watch::Sender<SharedState>,
) -> bool {
    let sidetone = query_sidetone(dev)
        .inspect_err(|e| warn!("sidetone read failed: {e:#}"))
        .ok();
    let anc = query_anc(dev)
        .inspect_err(|e| warn!("anc read failed: {e:#}"))
        .ok();
    let power_off = query_power_savings(dev)
        .inspect_err(|e| warn!("auto power-off read failed: {e:#}"))
        .ok();
    debug!(?sidetone, ?anc, ?power_off, "read back device state");

    // Reading nothing back verifies nothing. A single unreadable value is fine:
    // some headsets lack a feature (e.g. no ANC on the V2 X HyperSpeed).
    let mut matched = sidetone.is_some() || anc.is_some() || power_off.is_some();
    if sidetone.is_some_and(|v| v != expected.sidetone) {
        warn!(device = ?sidetone, config = expected.sidetone, "sidetone on device differs from config");
        matched = false;
    }
    if anc.is_some_and(|(on, lvl)| on != expected.anc_enabled || (on && lvl != expected.anc_level))
    {
        warn!(device = ?anc, config_enabled = expected.anc_enabled, config_level = expected.anc_level,
              "ANC on device differs from config");
        matched = false;
    }
    if power_off.is_some_and(|v| v != expected.power_savings_minutes) {
        warn!(device = ?power_off, config = expected.power_savings_minutes,
              "auto power-off on device differs from config");
        matched = false;
    }

    state_tx.send_modify(|s| {
        if let Some(v) = sidetone {
            s.sidetone = v;
        }
        if let Some((on, lvl)) = anc {
            s.anc_enabled = on;
            s.anc_level = lvl;
        }
        if let Some(v) = power_off {
            s.power_savings_minutes = v;
        }
    });
    matched
}

/// Run `f` with the current device, clearing it on I/O failure.
fn with_dev<T, F>(
    dev: &mut Option<HidDevice>,
    state_tx: &watch::Sender<SharedState>,
    f: F,
) -> Result<T>
where
    F: FnOnce(&HidDevice) -> Result<T>,
{
    match dev {
        None => anyhow::bail!("headset not connected"),
        Some(d) => {
            let result = f(d);
            if let Err(e) = &result {
                if is_link_down(e) {
                    warn!("headset not responding");
                    state_tx.send_modify(|s| s.connected = false);
                } else if is_io_error(e) {
                    warn!("dongle I/O error, closing handle: {e:#}");
                    *dev = None;
                    state_tx.send_modify(|s| s.connected = false);
                } else if e.downcast_ref::<device::DeviceStatusError>().is_some() {
                    warn!("headset returned command error: {e}");
                }
            }
            result
        }
    }
}

// ---------------------------------------------------------------------------
// HID operations
// ---------------------------------------------------------------------------

fn set_sidetone(dev: &HidDevice, level: u8) -> Result<()> {
    // "Set Sidetone status" = on; Synapse sends this before setting the volume.
    let enable = Report::new(
        0x60,
        cmd::SIDETONE_ENABLE_CLASS,
        cmd::SIDETONE_ID,
        &[0x01, 0x00],
    );
    device::send(dev, &enable)?;
    let set = Report::new(
        0x60,
        cmd::SIDETONE_SET_CLASS,
        cmd::SIDETONE_ID,
        &[level, 0x00],
    );
    device::send(dev, &set)?;
    Ok(())
}

fn query_battery(dev: &HidDevice) -> Result<BatteryState> {
    let report = Report::new(0x60, cmd::BATTERY_CLASS, cmd::BATTERY_ID, &[0x00]);
    let response = device::send(dev, &report)?;
    let args = response.args();
    anyhow::ensure!(args.len() >= 2, "battery response too short");
    // 0xff is the dongle's "no headset linked" sentinel (headset off or out of range).
    // Still a link-down (NoResponse downcasts through the context), but worded
    // differently from true silence so logs can tell the two apart.
    if args[0] == 0xff {
        return Err(anyhow::Error::new(device::NoResponse)
            .context("dongle reports no headset linked (battery=0xff)"));
    }
    anyhow::ensure!(
        args[0] <= 100,
        "battery percentage out of range: {}",
        args[0]
    );
    Ok(BatteryState {
        percentage: args[0],
        charging: args[1] != 0x00,
    })
}

fn set_anc(dev: &HidDevice, enabled: bool, level: u8) -> Result<()> {
    let level = level.clamp(cmd::ANC_LEVEL_MIN, cmd::ANC_LEVEL_MAX);
    let report = Report::new(
        0x60,
        cmd::ANC_CLASS,
        cmd::ANC_ID,
        &[enabled as u8, level, 0x00],
    );
    device::send(dev, &report)?;
    Ok(())
}

fn set_power_savings(dev: &HidDevice, minutes: u8) -> Result<()> {
    let report = Report::new(
        0x60,
        cmd::POWER_SAVINGS_CLASS,
        cmd::POWER_SAVINGS_ID,
        &[minutes, 0x00],
    );
    device::send(dev, &report)?;
    Ok(())
}

/// Band data per preset (confirmed from Synapse pcap captures).
/// Format: [preset_idx, b0..b8, extra, padding] — 12 bytes total.
/// Band values use sign-magnitude encoding: 0x00=0dB, 0x01=+1dB, 0x81=−1dB.
/// Bands: 60Hz, 170Hz, 310Hz, 600Hz, 1kHz, 3kHz, 6kHz, 12kHz, 16kHz.
const EQ_BANDS: [[u8; 12]; 5] = [
    [
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ], // 0: Flat
    [
        0x01, 0x02, 0x02, 0x05, 0x05, 0x01, 0x81, 0x02, 0x03, 0x03, 0x03, 0x00,
    ], // 1
    [
        0x02, 0x03, 0x03, 0x03, 0x81, 0x84, 0x84, 0x02, 0x03, 0x03, 0x03, 0x00,
    ], // 2
    [
        0x03, 0x02, 0x02, 0x00, 0x00, 0x01, 0x81, 0x81, 0x03, 0x03, 0x03, 0x00,
    ], // 3
    [
        0x04, 0x01, 0x01, 0x81, 0x00, 0x02, 0x00, 0x04, 0x04, 0x04, 0x83, 0x00,
    ], // 4
];

/// Meta args per preset (7 bytes, from captures).
const EQ_META: [[u8; 7]; 5] = [
    [0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00],
    [0x01, 0x01, 0x01, 0x00, 0x01, 0x00, 0x00],
    [0x02, 0x03, 0x01, 0x00, 0x03, 0x00, 0x00],
    [0x03, 0x02, 0x01, 0x00, 0x02, 0x00, 0x00],
    [0x04, 0x04, 0x01, 0x00, 0x0b, 0x00, 0x00],
];

/// Commit args per preset (12 bytes, from captures).
const EQ_COMMIT: [[u8; 12]; 5] = [
    [
        0x00, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
    [
        0x01, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
    [
        0x02, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
    [
        0x03, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
    [
        0x04, 0x00, 0x00, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ],
];

fn set_eq_preset(dev: &HidDevice, preset: u8) -> Result<()> {
    anyhow::ensure!(
        preset < cmd::EQ_PRESET_COUNT,
        "preset index out of range (0–8)"
    );

    // Only presets 0–4 have captured data; 5–8 use flat band data with their index.
    let idx = preset as usize;
    let (bands, meta, commit) = if idx < EQ_BANDS.len() {
        (EQ_BANDS[idx], EQ_META[idx], EQ_COMMIT[idx])
    } else {
        let mut b = EQ_BANDS[0];
        b[0] = preset;
        let mut m = EQ_META[0];
        m[0] = preset;
        let mut c = EQ_COMMIT[0];
        c[0] = preset;
        (b, m, c)
    };

    // 1. GET current state
    device::send(
        dev,
        &Report::new(0x60, cmd::EQ_STATE_CLASS, cmd::EQ_STATE_ID, &[0x01, 0x00]),
    )?;

    // 2. SET bands
    device::send(
        dev,
        &Report::new(0x60, cmd::EQ_BANDS_CLASS, cmd::EQ_BANDS_ID, &bands),
    )?;

    // 3. SET meta
    device::send(
        dev,
        &Report::new(0x60, cmd::EQ_META_CLASS, cmd::EQ_META_ID, &meta),
    )?;

    // 4. APPLY
    device::send(
        dev,
        &Report::new(0x60, cmd::EQ_STATE_CLASS, cmd::EQ_STATE_ID, &[0x02, 0x00]),
    )?;

    // 5. COMMIT
    device::send(
        dev,
        &Report::new(0x60, cmd::EQ_COMMIT_CLASS, cmd::EQ_COMMIT_ID, &commit),
    )?;

    Ok(())
}

fn query_anc(dev: &HidDevice) -> Result<(bool, u8)> {
    let report = Report::new(0x60, cmd::ANC_GET_CLASS, cmd::ANC_ID, &[0x00, 0x00, 0x00]);
    let response = device::send(dev, &report)?;
    let args = response.args();
    anyhow::ensure!(args.len() >= 2, "anc response too short");
    anyhow::ensure!(args[0] <= 1, "anc enabled flag out of range: {}", args[0]);
    anyhow::ensure!(
        (cmd::ANC_LEVEL_MIN..=cmd::ANC_LEVEL_MAX).contains(&args[1]),
        "anc level out of range: {}",
        args[1]
    );
    Ok((args[0] == 1, args[1]))
}

fn query_power_savings(dev: &HidDevice) -> Result<u8> {
    let report = Report::new(
        0x60,
        cmd::POWER_SAVINGS_GET_CLASS,
        cmd::POWER_SAVINGS_ID,
        &[0x00, 0x00],
    );
    let response = device::send(dev, &report)?;
    let args = response.args();
    anyhow::ensure!(!args.is_empty(), "auto power-off response empty");
    Ok(args[0])
}

/// Firmware as "1.4.4", or "1.4.4 / 1.3.3" when the two reported components differ.
fn query_firmware(dev: &HidDevice) -> Result<String> {
    let report = Report::new(0x60, cmd::FIRMWARE_CLASS, cmd::FIRMWARE_ID, &[0x00; 9]);
    let response = device::send(dev, &report)?;
    let args = response.args();
    anyhow::ensure!(args.len() >= 8, "firmware response too short");
    let fmt = |v: &[u8]| {
        if v[3] == 0 {
            format!("{}.{}.{}", v[0], v[1], v[2])
        } else {
            format!("{}.{}.{}.{}", v[0], v[1], v[2], v[3])
        }
    };
    let (a, b) = (fmt(&args[0..4]), fmt(&args[4..8]));
    Ok(if a == b { a } else { format!("{a} / {b}") })
}

fn query_sidetone(dev: &HidDevice) -> Result<u8> {
    let report = Report::new(
        0x60,
        cmd::SIDETONE_GET_CLASS,
        cmd::SIDETONE_ID,
        &[0x00, 0x00],
    );
    let response = device::send(dev, &report)?;
    let args = response.args();
    anyhow::ensure!(!args.is_empty(), "sidetone response empty");
    anyhow::ensure!(
        args[0] <= cmd::SIDETONE_MAX,
        "sidetone out of range: {}",
        args[0]
    );
    Ok(args[0])
}

#[cfg(test)]
mod tests {
    use super::{lacks_config_req_quirk, lists_config_req_quirk};

    #[test]
    fn detects_missing_config_req_quirk() {
        assert!(lacks_config_req_quirk("0x0\n"));
        assert!(lacks_config_req_quirk("0x400\n"));
        assert!(!lacks_config_req_quirk("0x80000\n"));
        assert!(!lacks_config_req_quirk("0x80400\n"));
        assert!(!lacks_config_req_quirk(""));
    }

    #[test]
    fn finds_quirk_in_usbcore_setting() {
        let id = "1532:0577";
        assert!(lists_config_req_quirk("1532:0577:r\n", id));
        assert!(lists_config_req_quirk("046d:c08b:k,1532:577:gr\n", id));
        assert!(!lists_config_req_quirk("1532:0a55:r", id));
        assert!(!lists_config_req_quirk("1532:0577:k", id));
        assert!(!lists_config_req_quirk("(null)\n", id));
        assert!(!lists_config_req_quirk("", id));
    }
}
