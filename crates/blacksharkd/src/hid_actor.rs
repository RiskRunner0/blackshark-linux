use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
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
    /// Fast (1 s) non-blocking check for unsolicited headset reports (charging pushes).
    PollPushes,
}

// ---------------------------------------------------------------------------
// Actor entry point
// ---------------------------------------------------------------------------

const BATTERY_POLL_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// While charging the percentage moves ~1 %/min, so poll faster to keep the UI current.
const BATTERY_POLL_INTERVAL_CHARGING: Duration = Duration::from_secs(60);
/// Fallback charging poll for firmware that never sends pushes; stops once a push is seen.
const CHARGING_POLL_INTERVAL: Duration = Duration::from_secs(10);
/// Give up on the cls=0x2a charging query after this many consecutive failures, so
/// firmware that ignores it can't stall the actor with repeated response timeouts.
const CHARGING_QUERY_MAX_FAILURES: u8 = 3;

/// Charging-query bookkeeping, reset whenever the headset (re)connects.
static CHARGING_PRIMED: AtomicBool = AtomicBool::new(false);
static CHARGING_FAILURES: AtomicU8 = AtomicU8::new(0);

fn reset_charging_query() {
    CHARGING_PRIMED.store(false, Ordering::Relaxed);
    CHARGING_FAILURES.store(0, Ordering::Relaxed);
}

fn charging_query_enabled() -> bool {
    CHARGING_FAILURES.load(Ordering::Relaxed) < CHARGING_QUERY_MAX_FAILURES
}

fn battery_poll_interval(state_tx: &watch::Sender<SharedState>) -> Duration {
    if state_tx.borrow().charging {
        BATTERY_POLL_INTERVAL_CHARGING
    } else {
        BATTERY_POLL_INTERVAL
    }
}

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
    initial_config: Config,
) {
    let mut open_err_logged = false;
    let mut dev: Option<HidDevice> = try_open(&mut open_err_logged);
    let mut next_battery_poll = Instant::now(); // poll immediately on first tick
    let mut device_ready = false; // true after first successful battery poll
    let mut rf_wait_count: u32 = 0;
    let mut pushes_seen = false;
    let mut next_charging_poll = Instant::now();

    while let Some(cmd) = rx.blocking_recv() {
        match cmd {
            HidCommand::PollPushes => {
                if let (true, Some(d)) = (device_ready, &dev) {
                    if let Err(e) = device::poll_pushes(d) {
                        if is_io_error(&e) {
                            warn!("dongle gone while polling pushes: {e:#}");
                            dev = None;
                            device_ready = false;
                            reset_charging_query();
                            state_tx.send_modify(|s| s.connected = false);
                        }
                    }
                }
                if let Some(c) = device::take_charging_push() {
                    pushes_seen = true;
                    state_tx.send_if_modified(|s| {
                        let changed = s.charging != c;
                        s.charging = c;
                        changed
                    });
                    // percentage jumps when the charger is attached/removed — refresh soon
                    next_battery_poll = Instant::now();
                }
            }

            HidCommand::Tick => {
                if device_ready
                    && !pushes_seen
                    && charging_query_enabled()
                    && Instant::now() >= next_charging_poll
                {
                    if let Some(d) = &dev {
                        next_charging_poll = Instant::now() + CHARGING_POLL_INTERVAL;
                        if let Some(c) = query_charging(d) {
                            state_tx.send_if_modified(|s| {
                                let changed = s.charging != c;
                                s.charging = c;
                                changed
                            });
                        }
                    }
                }
                if dev.is_none() {
                    if let Some(d) = try_open(&mut open_err_logged) {
                        dev = Some(d);
                        device_ready = false;
                        reset_charging_query();
                    }
                }
                if Instant::now() >= next_battery_poll {
                    if let Some(d) = &dev {
                        match query_battery(d) {
                            Ok(b) => {
                                next_battery_poll =
                                    Instant::now() + battery_poll_interval(&state_tx);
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
                                    restore_config(d, &initial_config);
                                    sync_from_device(d, &initial_config, &state_tx);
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
                                    reset_charging_query();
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

            HidCommand::ApplyConfig { config } => {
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
        Err(e) if is_link_down(&e) => warn!(
            attempt,
            "dongle itself is not responding; unplug the dongle for ~10s and plug it back in \
             (a reboot is not enough, USB power stays on)"
        ),
        Err(e) => warn!(attempt, "dongle probe failed: {e:#}"),
    }
}

/// True when the error means the dongle is alive but the headset is not linked,
/// as opposed to an I/O failure on the hidraw handle.
fn is_link_down(e: &anyhow::Error) -> bool {
    e.downcast_ref::<device::NoResponse>().is_some()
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
/// Warns when a value differs from `expected` (a restore that didn't take).
fn sync_from_device(dev: &HidDevice, expected: &Config, state_tx: &watch::Sender<SharedState>) {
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

    if sidetone.is_some_and(|v| v != expected.sidetone) {
        warn!(device = ?sidetone, config = expected.sidetone, "sidetone on device differs from config");
    }
    if anc.is_some_and(|(on, lvl)| on != expected.anc_enabled || (on && lvl != expected.anc_level))
    {
        warn!(device = ?anc, config_enabled = expected.anc_enabled, config_level = expected.anc_level,
              "ANC on device differs from config");
    }
    if power_off.is_some_and(|v| v != expected.power_savings_minutes) {
        warn!(device = ?power_off, config = expected.power_savings_minutes,
              "auto power-off on device differs from config");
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
    let percentage = args[0];
    let mut charging = args[1] != 0x00;
    // BlackShark V3 (057a) always reports args[1]=0 here; the real state comes from
    // cls=0x2a (see kernel/hid-blackshark.c). Synapse primes it with two flag=0x00
    // GETs first, otherwise the device may ignore the 0x2a query.
    if let Some(c) = query_charging(dev) {
        charging |= c;
    }
    Ok(BatteryState {
        percentage,
        charging,
    })
}

/// Read the charging state via cls=0x2a. Returns `None` if unsupported/unavailable.
///
/// The Synapse priming sequence (two flag=0x00 GETs) is sent once per connection.
/// After `CHARGING_QUERY_MAX_FAILURES` consecutive failures the query is skipped
/// until the headset reconnects; charging pushes still update the state.
fn query_charging(dev: &HidDevice) -> Option<bool> {
    if !charging_query_enabled() {
        return None;
    }
    if !CHARGING_PRIMED.swap(true, Ordering::Relaxed) {
        let _ = device::send(
            dev,
            &Report::new_with_flags(0x61, 0x00, 0x02, 0x00, &[0x00]),
        );
        let _ = device::send(
            dev,
            &Report::new_with_flags(0x62, 0x00, 0x2a, 0x00, &[0x00]),
        );
    }
    match device::send(dev, &Report::new(0x63, 0x2a, 0x00, &[0x00])) {
        Ok(r) => {
            CHARGING_FAILURES.store(0, Ordering::Relaxed);
            r.args().first().map(|&b| b != 0x00)
        }
        Err(e) => {
            let n = CHARGING_FAILURES.fetch_add(1, Ordering::Relaxed) + 1;
            if n >= CHARGING_QUERY_MAX_FAILURES {
                info!("charging query unsupported or failing ({e:#}); disabled until reconnect");
            } else {
                debug!(attempt = n, "charging query failed: {e:#}");
            }
            None
        }
    }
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
