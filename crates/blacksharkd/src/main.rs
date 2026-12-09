use std::borrow::Cow;
mod config;
mod dbus;
mod hid_actor;
mod state;

use std::time::Duration;

use anyhow::Result;
use std::collections::HashMap;
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};
use zbus::connection;
use zbus::fdo::Properties;
use zbus::Variant;

use config::Config;
use state::SharedState;

const TICK_INTERVAL: Duration = Duration::from_secs(5);
const DEBOUNCE_INTERVAL: Duration = Duration::from_millis(500);
const DBUS_PATH: &str = "/net/blackshark1/Headset";
const DBUS_NAME: &str = "net.blackshark1";

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::args().any(|a| a == "--version" || a == "-V") {
        println!("blacksharkd {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "blacksharkd=info,blackshark_device=info".into()),
        )
        .init();

    info!(
        version = env!("CARGO_PKG_VERSION"),
        "starting blacksharkd (set RUST_LOG=blacksharkd=debug,blackshark_device=debug for protocol detail)"
    );

    // Load config from disk (or create defaults).
    let initial_config = match config::load() {
        Ok(c) => {
            info!(path = %config::config_path().unwrap().display(), "loaded config");
            c
        }
        Err(e) => {
            warn!("could not load config, using defaults: {e}");
            Config::default()
        }
    };

    // Config watch channel — D-Bus methods send updated configs here.
    let (config_tx, mut config_rx) = watch::channel(initial_config.clone());

    let (cmd_tx, cmd_rx) = mpsc::channel::<hid_actor::HidCommand>(32);
    let (state_tx, state_rx) = watch::channel(SharedState::default());

    // Spawn HID actor. Pass initial config so it can restore on first connect.
    hid_actor::spawn(cmd_rx, state_tx.clone(), initial_config);

    // Periodic tick → drives reconnect attempts and battery polling.
    let tick_tx = cmd_tx.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(TICK_INTERVAL);
        loop {
            interval.tick().await;
            if tick_tx.send(hid_actor::HidCommand::Tick).await.is_err() {
                break;
            }
        }
    });

    // Fast push poll → charging state within ~1 s, like Synapse.
    let push_tx = cmd_tx.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        loop {
            interval.tick().await;
            if push_tx
                .send(hid_actor::HidCommand::PollPushes)
                .await
                .is_err()
            {
                break;
            }
        }
    });

    // Debounced config writer + apply-to-device task.
    let apply_tx = cmd_tx.clone();
    tokio::spawn(async move {
        loop {
            if config_rx.changed().await.is_err() {
                break;
            }
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(DEBOUNCE_INTERVAL) => break,
                    res = config_rx.changed() => {
                        if res.is_err() { return; }
                    }
                }
            }
            let cfg = config_rx.borrow().clone();
            if let Err(e) = config::save(&cfg) {
                warn!("failed to save config: {e}");
            } else {
                info!("config saved");
            }
            let _ = apply_tx
                .send(hid_actor::HidCommand::ApplyConfig { config: cfg })
                .await;
        }
    });

    // D-Bus service.
    let iface = dbus::HeadsetInterface::new(
        cmd_tx,
        state_rx.clone(),
        state_tx.clone(),
        config_tx.clone(),
    );

    let conn = connection::Builder::session()
        .name(DBUS_NAME)
        .serve_at(DBUS_PATH, iface)
        .build()
        .await?;

    info!("running on {DBUS_NAME}");

    // Watch state changes and emit D-Bus signals + PropertiesChanged.
    let mut watch_rx = state_rx;
    let conn2 = conn.clone();
    tokio::spawn(async move {
        let mut prev = state::SharedState::default();
        loop {
            if watch_rx.changed().await.is_err() {
                break;
            }
            let state = watch_rx.borrow().clone();
            let iface_ref = conn2
                .object_server()
                .interface::<_, dbus::HeadsetInterface>(DBUS_PATH)
                .await;
            let Ok(iface_ref) = iface_ref else { continue };
            let ctxt = iface_ref.signal_emitter();

            // Battery signal
            if state.connected
                && (state.battery_pct != prev.battery_pct || state.charging != prev.charging)
            {
                dbus::HeadsetInterface::battery_changed(ctxt, state.battery_pct, state.charging)
                    .await
                    .ok();
            }

            // Emit PropertiesChanged for any state that changed.
            let mut changed: HashMap<&str, Variant<'_>> = HashMap::new();
            if state.connected != prev.connected {
                changed.insert("Connected", Variant::from(state.connected));
            }
            if state.battery_pct != prev.battery_pct {
                changed.insert("BatteryPercentage", Variant::from(state.battery_pct));
            }
            if state.charging != prev.charging {
                changed.insert("Charging", Variant::from(state.charging));
            }
            if state.sidetone != prev.sidetone {
                changed.insert("Sidetone", Variant::from(state.sidetone));
            }
            if state.eq_preset != prev.eq_preset {
                changed.insert("EqPreset", Variant::from(state.eq_preset));
            }
            if state.anc_enabled != prev.anc_enabled {
                changed.insert("AncEnabled", Variant::from(state.anc_enabled));
            }
            if state.anc_level != prev.anc_level {
                changed.insert("AncLevel", Variant::from(state.anc_level));
            }
            if state.power_savings_minutes != prev.power_savings_minutes {
                changed.insert(
                    "PowerSavingsMinutes",
                    Variant::from(state.power_savings_minutes),
                );
            }
            if state.firmware_version != prev.firmware_version {
                changed.insert(
                    "FirmwareVersion",
                    Variant::from(state.firmware_version.as_str()),
                );
            }
            if !changed.is_empty() {
                Properties::properties_changed(
                    ctxt,
                    "net.blackshark1.Headset".try_into().unwrap(),
                    changed,
                    Cow::Borrowed(&[]),
                )
                .await
                .ok();
            }

            prev = state;
        }
    });

    std::future::pending::<()>().await;
    Ok(())
}
