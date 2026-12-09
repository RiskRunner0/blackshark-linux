use anyhow::{bail, Context, Result};
use hidapi::{HidApi, HidDevice};
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use tracing::{debug, info};

use blackshark_protocol::{Report, ResponseStatus, REPORT_LEN};

const VID: u16 = 0x1532;

/// Product IDs for the dongle, covering both the PC and Xbox editions —
/// they share the same proprietary HID protocol.
const PIDS: &[u16] = &[
    0x0577, // BlackShark V3 Pro
    0x0a55, // BlackShark V3 Pro for Xbox
    0x057a, // BlackShark V3 (RZ04-0541, dongle RC30-0540)
];

/// Open the BlackShark V3 Pro HID device.
///
/// Must open interface 5 specifically — the dongle exposes multiple HID interfaces
/// and api.open(VID, PID) picks the first enumerated, which varies across systems.
/// Interface 5 is the proprietary control interface (interrupt IN, endpoint 0x84).
pub fn open() -> Result<HidDevice> {
    let api = HidApi::new().context("failed to initialise hidapi")?;

    let mut target = None;
    let mut seen = Vec::new();
    for info in api.device_list() {
        if info.vendor_id() == VID && PIDS.contains(&info.product_id()) {
            let path = info.path().to_string_lossy();
            debug!(
                interface = info.interface_number(),
                path = %path,
                "found BlackShark hidraw interface"
            );
            seen.push(format!("{}=if{}", path, info.interface_number()));
            if info.interface_number() == 5 {
                target = Some(info.clone());
            }
        }
    }

    match target {
        None if seen.is_empty() => bail!(
            "BlackShark V3 / V3 Pro (1532:0577, 1532:0a55 Xbox or 1532:057a) not visible to hidapi — is the dongle plugged in, \
             and does your user have access to /dev/hidraw* (udev rule installed, dongle replugged)?"
        ),
        None => bail!(
            "BlackShark V3 dongle found but has no HID interface 5 (saw: {}) — \
             firmware may use a different interface layout; please report this",
            seen.join(", ")
        ),
        Some(info) => {
            let path = info.path().to_string_lossy().into_owned();
            let dev = info.open_device(&api).with_context(|| {
                format!("found {path} but failed to open it — check udev permissions (ls -l {path})")
            })?;
            info!(
                path = %path,
                release = format_args!("{:#06x}", info.release_number()),
                product = info.product_string().unwrap_or("?"),
                "opened BlackShark control interface"
            );
            Ok(dev)
        }
    }
}

/// The device accepted the write but sent no matching response within the timeout.
///
/// Distinct from an I/O error: the hidraw handle is still valid, but the dongle's
/// wireless link to the headset is not up (headset off, unpaired, or on Bluetooth).
#[derive(Debug)]
pub struct NoResponse;

impl std::fmt::Display for NoResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no response from dongle")
    }
}

impl std::error::Error for NoResponse {}

const RESPONSE_TIMEOUT: Duration = Duration::from_secs(2);
const BUSY_RETRIES: u32 = 3;

/// Last unsolicited charging notification seen (0 = not charging, 1 = charging,
/// 0xff = none pending). Set by `drain`/`read_response`/`poll_pushes`, consumed by
/// `take_charging_push`.
static CHARGING_PUSH: AtomicU8 = AtomicU8::new(0xff);

/// Unsolicited "charging state changed" report: sub=0x02, class=0x2a, cmd=0x01,
/// args[0]=1/0 (see kernel/hid-blackshark.c). Synapse reacts to this instantly.
fn note_push(buf: &[u8]) -> bool {
    if buf.len() == REPORT_LEN
        && buf[0] == 0x02
        && buf[11] == 0x02
        && buf[10] == 0x2a
        && buf[12] == 0x01
    {
        let charging = buf[13] != 0;
        info!(charging, "charging push from headset");
        CHARGING_PUSH.store(charging as u8, Ordering::SeqCst);
        return true;
    }
    false
}

/// Take the most recent charging push, if one arrived since the last call.
pub fn take_charging_push() -> Option<bool> {
    match CHARGING_PUSH.swap(0xff, Ordering::SeqCst) {
        0xff => None,
        v => Some(v != 0),
    }
}

/// Non-blocking: process every report currently queued (pushes are recorded,
/// everything else is dropped). Cheap enough to call every second.
pub fn poll_pushes(dev: &HidDevice) -> Result<()> {
    let mut buf = [0u8; REPORT_LEN];
    loop {
        let n = dev.read_timeout(&mut buf, 0).context("HID read failed")?;
        if n == 0 {
            return Ok(());
        }
        if !note_push(&buf[..n]) {
            debug!(rx = %hex(&buf[..n.min(16)]), "ignoring queued report");
        }
    }
}

/// Discard any reports already queued on the interrupt IN endpoint.
///
/// The headset pushes unsolicited reports (e.g. charging-state changes), which would
/// otherwise be read as the reply to the next command.
fn drain(dev: &HidDevice) {
    let mut buf = [0u8; REPORT_LEN];
    while let Ok(n) = dev.read_timeout(&mut buf, 0) {
        if n == 0 {
            break;
        }
        if note_push(&buf[..n]) {
            continue;
        }
        // A late reply to an earlier timed-out command shows up here — worth seeing.
        debug!(rx = %hex(&buf[..n.min(16)]), "discarding queued report");
    }
}

/// Read until a response to `request` arrives (same class, sub=0x01), skipping
/// unsolicited pushes and malformed reports. `Ok(None)` means the deadline passed.
fn read_response(dev: &HidDevice, request: &Report) -> Result<Option<Report>> {
    let class = request.as_bytes()[10];
    let deadline = Instant::now() + RESPONSE_TIMEOUT;
    let mut buf = [0u8; REPORT_LEN];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        let n = dev
            .read_timeout(&mut buf, remaining.as_millis().max(1) as i32)
            .context("HID read failed")?;
        if n == 0 {
            return Ok(None);
        }
        if n != REPORT_LEN {
            debug!(len = n, "ignoring short report");
            continue;
        }
        if note_push(&buf[..n]) {
            continue;
        }
        if buf[10] == class && buf[11] == 0x01 {
            return Ok(Some(Report::from_bytes(buf)));
        }
        debug!(rx = %hex(&buf[..16]), "ignoring unrelated report");
    }
}

/// Space-separated hex of the report header (enough to see status, class, id, first args).
fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Send a report and read back the matching response.
///
/// Errors: an `NoResponse` source means the link is silent; any other error is an
/// I/O failure (device unplugged) or a device-reported failure status.
pub fn send(dev: &HidDevice, report: &Report) -> Result<Report> {
    for _ in 0..BUSY_RETRIES {
        drain(dev);
        debug!(tx = %hex(&report.as_bytes()[..16]), "send");
        dev.write(report.as_bytes()).context("HID write failed")?;
        let Some(response) = read_response(dev, report)? else {
            debug!(
                class = format_args!("{:#04x}", report.as_bytes()[10]),
                "no response within timeout"
            );
            return Err(NoResponse.into());
        };
        debug!(rx = %hex(&response.as_bytes()[..16]), "recv");
        match response.status() {
            ResponseStatus::Ok => return Ok(response),
            ResponseStatus::Busy => std::thread::sleep(Duration::from_millis(150)),
            other => bail!(
                "device returned error status: {other:?} (raw=0x{:02x})",
                response.as_bytes()[1]
            ),
        }
    }
    bail!("device busy")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push(class: u8, sub: u8, cmd: u8, arg: u8) -> [u8; REPORT_LEN] {
        let mut b = [0u8; REPORT_LEN];
        b[0] = 0x02;
        b[10] = class;
        b[11] = sub;
        b[12] = cmd;
        b[13] = arg;
        b
    }

    // One test so the shared static isn't raced by parallel test threads.
    #[test]
    fn charging_push_detection() {
        let _ = take_charging_push();
        assert_eq!(take_charging_push(), None);

        assert!(note_push(&push(0x2a, 0x02, 0x01, 0x01)));
        assert_eq!(take_charging_push(), Some(true));
        assert_eq!(take_charging_push(), None, "push is consumed");

        assert!(note_push(&push(0x2a, 0x02, 0x01, 0x00)));
        assert_eq!(take_charging_push(), Some(false));

        // latest push wins
        note_push(&push(0x2a, 0x02, 0x01, 0x00));
        note_push(&push(0x2a, 0x02, 0x01, 0x01));
        assert_eq!(take_charging_push(), Some(true));

        // responses (sub=0x01), other classes/cmds, wrong report id and short reads are not pushes
        assert!(!note_push(&push(0x2a, 0x01, 0x00, 0x01)));
        assert!(!note_push(&push(0x21, 0x02, 0x01, 0x01)));
        assert!(!note_push(&push(0x2a, 0x02, 0x00, 0x01)));
        let mut bad_id = push(0x2a, 0x02, 0x01, 0x01);
        bad_id[0] = 0x01;
        assert!(!note_push(&bad_id));
        assert!(!note_push(&push(0x2a, 0x02, 0x01, 0x01)[..16]));
        assert_eq!(take_charging_push(), None);
    }
}
