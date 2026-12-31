use std::sync::{Arc, Mutex};

use anyhow::Result;
use blackshark_client::{launch, service, HeadsetProxy, EQ_PRESET_NAMES};
use ksni::{self, menu::*, Icon, OfflineReason, Tray, TrayMethods};
use zbus::Connection;

#[derive(Clone, Debug)]
struct HeadsetState {
    connected: bool,
    battery_pct: u8,
    charging: bool,
    eq_preset: u8,
    sidetone: u8,
    anc_enabled: bool,
    anc_level: u8,
    power_savings: u8,
    daemon_status: String,
}

impl Default for HeadsetState {
    fn default() -> Self {
        Self {
            connected: false,
            battery_pct: 0,
            charging: false,
            eq_preset: 0,
            sidetone: 0,
            anc_enabled: false,
            anc_level: 0,
            power_savings: 0,
            daemon_status: "unknown".into(),
        }
    }
}

// ---------------------------------------------------------------------------
// Tray
// ---------------------------------------------------------------------------

struct BlacksharkTray {
    state: Arc<Mutex<HeadsetState>>,
    conn: Connection,
    rt: tokio::runtime::Handle,
}

impl Tray for BlacksharkTray {
    fn id(&self) -> String {
        "blackshark-v3-pro".into()
    }

    fn icon_name(&self) -> String {
        "audio-headset".into()
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        vec![]
    }

    /// Left click.
    fn activate(&mut self, _x: i32, _y: i32) {
        self.open_settings();
    }

    fn watcher_offline(&self, reason: OfflineReason) -> bool {
        eprintln!(
            "blackshark-tray: no system tray available yet ({reason:?}); the icon appears \
             once there is one. GNOME needs the AppIndicator extension."
        );
        true
    }

    fn title(&self) -> String {
        "BlackShark V3 Pro".into()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        let s = self.state.lock().unwrap();
        let description = if !s.connected {
            "Disconnected".into()
        } else {
            let charging = if s.charging { " (charging)" } else { "" };
            format!("{}%{} — Sidetone {}", s.battery_pct, charging, s.sidetone)
        };
        ksni::ToolTip {
            icon_name: String::new(),
            icon_pixmap: vec![],
            title: "BlackShark V3 Pro".into(),
            description,
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let s = self.state.lock().unwrap().clone();

        let battery_label = if !s.connected {
            "Not connected".into()
        } else {
            let charging = if s.charging { " (charging)" } else { "" };
            format!("Battery: {}%{}", s.battery_pct, charging)
        };

        let mut items: Vec<MenuItem<Self>> = vec![
            MenuItem::Standard(StandardItem {
                label: battery_label,
                enabled: false,
                ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: "Open settings".into(),
                activate: Box::new(|tray: &mut Self| tray.open_settings()),
                ..Default::default()
            }),
            MenuItem::Separator,
        ];

        if s.connected {
            // Sidetone submenu
            let sidetone = s.sidetone;
            items.push(MenuItem::SubMenu(SubMenu {
                label: format!("Sidetone: {sidetone}"),
                submenu: (0u8..=15)
                    .map(|lvl| {
                        MenuItem::Standard(StandardItem {
                            label: if lvl == sidetone {
                                format!("• {lvl}")
                            } else {
                                format!("  {lvl}")
                            },
                            icon_name: String::new(),
                            activate: Box::new(move |tray: &mut Self| {
                                tray.state.lock().unwrap().sidetone = lvl;
                                let conn = tray.conn.clone();
                                tray.rt.spawn(async move {
                                    if let Ok(proxy) = HeadsetProxy::new(&conn).await {
                                        let _ = proxy.set_sidetone(lvl).await;
                                    }
                                });
                            }),
                            ..Default::default()
                        })
                    })
                    .collect(),

                ..Default::default()
            }));

            // EQ preset submenu
            let eq = s.eq_preset;
            items.push(MenuItem::SubMenu(SubMenu {
                label: format!(
                    "EQ: {}",
                    EQ_PRESET_NAMES
                        .get(eq as usize)
                        .copied()
                        .unwrap_or("Custom")
                ),
                submenu: EQ_PRESET_NAMES
                    .iter()
                    .enumerate()
                    .map(|(i, name)| {
                        let i = i as u8;
                        MenuItem::Standard(StandardItem {
                            label: if i == eq {
                                format!("• {name}")
                            } else {
                                format!("  {name}")
                            },
                            activate: Box::new(move |tray: &mut Self| {
                                tray.state.lock().unwrap().eq_preset = i;
                                let conn = tray.conn.clone();
                                tray.rt.spawn(async move {
                                    if let Ok(proxy) = HeadsetProxy::new(&conn).await {
                                        let _ = proxy.set_eq(i).await;
                                    }
                                });
                            }),
                            ..Default::default()
                        })
                    })
                    .collect(),
                ..Default::default()
            }));

            // ANC submenu — toggle + level
            let anc = s.anc_enabled;
            let anc_lvl = s.anc_level.max(1);
            let mut anc_submenu: Vec<MenuItem<Self>> = vec![
                MenuItem::Standard(StandardItem {
                    label: if anc {
                        "Enabled ✓".into()
                    } else {
                        "Disabled".into()
                    },
                    activate: Box::new(move |tray: &mut Self| {
                        tray.state.lock().unwrap().anc_enabled = !anc;
                        let conn = tray.conn.clone();
                        tray.rt.spawn(async move {
                            if let Ok(proxy) = HeadsetProxy::new(&conn).await {
                                let _ = proxy.set_anc(!anc, anc_lvl).await;
                            }
                        });
                    }),
                    ..Default::default()
                }),
                MenuItem::Separator,
            ];
            for lvl in 1u8..=4 {
                let label = format!(
                    "{} Level {lvl}",
                    if lvl == anc_lvl && anc { "•" } else { " " }
                );
                anc_submenu.push(MenuItem::Standard(StandardItem {
                    label,
                    activate: Box::new(move |tray: &mut Self| {
                        {
                            let mut s = tray.state.lock().unwrap();
                            s.anc_level = lvl;
                            s.anc_enabled = true;
                        }
                        let conn = tray.conn.clone();
                        tray.rt.spawn(async move {
                            if let Ok(proxy) = HeadsetProxy::new(&conn).await {
                                let _ = proxy.set_anc(true, lvl).await;
                            }
                        });
                    }),
                    ..Default::default()
                }));
            }
            items.push(MenuItem::SubMenu(SubMenu {
                label: format!(
                    "ANC: {}",
                    if anc {
                        format!("On (level {anc_lvl})")
                    } else {
                        "Off".into()
                    }
                ),
                submenu: anc_submenu,
                ..Default::default()
            }));

            // Power savings submenu
            let ps = s.power_savings;
            items.push(MenuItem::SubMenu(SubMenu {
                label: format!(
                    "Power savings: {}",
                    if ps == 0 {
                        "Off".into()
                    } else {
                        format!("{ps} min")
                    }
                ),
                submenu: [0u8, 15, 30, 45, 60]
                    .iter()
                    .map(|&m| {
                        let base = if m == 0 {
                            "Off".into()
                        } else {
                            format!("{m} min")
                        };
                        let label = if m == ps {
                            format!("• {base}")
                        } else {
                            format!("  {base}")
                        };
                        MenuItem::Standard(StandardItem {
                            label,
                            icon_name: String::new(),
                            activate: Box::new(move |tray: &mut Self| {
                                tray.state.lock().unwrap().power_savings = m;
                                let conn = tray.conn.clone();
                                tray.rt.spawn(async move {
                                    if let Ok(proxy) = HeadsetProxy::new(&conn).await {
                                        let _ = proxy.set_power_savings(m).await;
                                    }
                                });
                            }),
                            ..Default::default()
                        })
                    })
                    .collect(),
                ..Default::default()
            }));

            items.push(MenuItem::Separator);
        }

        let daemon_status = s.daemon_status.clone();
        items.push(MenuItem::SubMenu(SubMenu {
            label: format!("Daemon: {daemon_status}"),
            submenu: vec![
                MenuItem::Standard(StandardItem {
                    label: format!("Status: {daemon_status}"),
                    enabled: false,
                    ..Default::default()
                }),
                MenuItem::Separator,
                MenuItem::Standard(StandardItem {
                    label: "Start".into(),
                    activate: Box::new(|tray: &mut Self| tray.control_daemon("start")),
                    ..Default::default()
                }),
                MenuItem::Standard(StandardItem {
                    label: "Stop".into(),
                    activate: Box::new(|tray: &mut Self| tray.control_daemon("stop")),
                    ..Default::default()
                }),
                MenuItem::Standard(StandardItem {
                    label: "Restart".into(),
                    activate: Box::new(|tray: &mut Self| tray.control_daemon("restart")),
                    ..Default::default()
                }),
            ],
            ..Default::default()
        }));

        items.push(MenuItem::Standard(StandardItem {
            label: format!("v{}", env!("CARGO_PKG_VERSION")),
            enabled: false,
            ..Default::default()
        }));

        items.push(MenuItem::Standard(StandardItem {
            label: "Quit".into(),
            activate: Box::new(|_| std::process::exit(0)),
            ..Default::default()
        }));

        items
    }
}

impl BlacksharkTray {
    /// Open the settings app, or bring its window up if it is already open.
    fn open_settings(&self) {
        let token = activation_token();
        let conn = self.conn.clone();
        self.rt.spawn(async move {
            if let Err(e) = launch::start(launch::GUI_BIN, token.as_deref()).await {
                notify_error(&conn, &e).await;
            }
        });
    }

    /// Run a daemon action, refresh the status, and notify the user if it failed.
    fn control_daemon(&self, action: &'static str) {
        let state = self.state.clone();
        let conn = self.conn.clone();
        self.rt.spawn(async move {
            let result = service::control(action).await;
            let status = service::status().await;
            state.lock().unwrap().daemon_status = status;
            if let Err(e) = result {
                notify_error(&conn, &e).await;
            }
        });
    }
}

/// The token for the click being handled. It can arrive just after the click itself, so
/// wait for it briefly; not every desktop sends one.
fn activation_token() -> Option<String> {
    for _ in 0..20 {
        if let Some(token) = ksni::current_xdg_activation_token() {
            return Some(token);
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    None
}

/// Show an error as a desktop notification: the tray has no window of its own.
async fn notify_error(conn: &Connection, message: &str) {
    eprintln!("blackshark-tray: {message}");
    let hints: std::collections::HashMap<&str, zbus::Variant> = Default::default();
    let actions: [&str; 0] = [];
    let result = conn
        .call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &(
                "BlackShark",
                0u32,
                "audio-headset",
                "BlackShark",
                message,
                actions.as_slice(),
                hints,
                -1i32,
            ),
        )
        .await;
    if let Err(e) = result {
        eprintln!("blackshark-tray: could not show a notification: {e}");
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() -> Result<()> {
    let conn = Connection::session().await?;
    if !launch::claim_name(&conn, launch::TRAY_NAME).await? {
        println!("blackshark-tray is already running");
        return Ok(());
    }
    let state = Arc::new(Mutex::new(HeadsetState::default()));

    // Load initial daemon status.
    state.lock().unwrap().daemon_status = service::status().await;

    // Load initial state from daemon — fetch all values before locking.
    if let Ok(proxy) = HeadsetProxy::new(&conn).await {
        if let Ok(connected) = proxy.connected().await {
            let (battery_pct, eq_preset, sidetone, anc_enabled, anc_level, power_savings) =
                if connected {
                    (
                        proxy.battery_percentage().await.unwrap_or(0),
                        proxy.eq_preset().await.unwrap_or(0),
                        proxy.sidetone().await.unwrap_or(0),
                        proxy.anc_enabled().await.unwrap_or(false),
                        proxy.anc_level().await.unwrap_or(1),
                        proxy.power_savings_minutes().await.unwrap_or(0),
                    )
                } else {
                    (0, 0, 0, false, 0, 0)
                };
            let mut s = state.lock().unwrap();
            s.connected = connected;
            if connected {
                s.battery_pct = battery_pct;
                s.eq_preset = eq_preset;
                s.sidetone = sidetone;
                s.anc_enabled = anc_enabled;
                s.anc_level = anc_level;
                s.power_savings = power_savings;
            }
        }
    }

    // Register the tray on the session bus; the handle drives redraws.
    let handle = BlacksharkTray {
        state: state.clone(),
        conn: conn.clone(),
        rt: tokio::runtime::Handle::current(),
    }
    // At login the tray can start before the panel does; wait for it instead of exiting.
    .assume_sni_available(true)
    .spawn()
    .await?;

    // Poll daemon status every 5s so it stays current.
    {
        let state3 = state.clone();
        let handle3 = handle.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
            loop {
                interval.tick().await;
                let status = service::status().await;
                state3.lock().unwrap().daemon_status = status;
                handle3.update(|_| {}).await;
            }
        });
    }

    // Watch D-Bus signals and update tray state
    let state2 = state.clone();
    tokio::spawn(async move {
        use futures_util::StreamExt;
        let Ok(proxy) = HeadsetProxy::new(&conn).await else {
            return;
        };

        let mut battery_stream = proxy.receive_battery_changed().await.ok();
        let mut connected_stream = proxy.receive_connected_changed().await;
        let mut sidetone_stream = proxy.receive_sidetone_changed().await;
        let mut eq_stream = proxy.receive_eq_preset_changed().await;
        let mut anc_stream = proxy.receive_anc_enabled_changed().await;
        let mut anc_level_stream = proxy.receive_anc_level_changed().await;
        let mut ps_stream = proxy.receive_power_savings_minutes_changed().await;

        loop {
            tokio::select! {
                Some(sig) = async { battery_stream.as_mut()?.next().await } => {
                    if let Ok(args) = sig.args() {
                        let mut s = state2.lock().unwrap();
                        s.battery_pct = args.percentage;
                        s.charging    = args.charging;
                    }
                    handle.update(|_| {}).await;
                }
                Some(change) = connected_stream.next() => {
                    if let Ok(val) = change.get().await {
                        state2.lock().unwrap().connected = val;
                    }
                    handle.update(|_| {}).await;
                }
                Some(change) = sidetone_stream.next() => {
                    if let Ok(val) = change.get().await {
                        state2.lock().unwrap().sidetone = val;
                    }
                    handle.update(|_| {}).await;
                }
                Some(change) = eq_stream.next() => {
                    if let Ok(val) = change.get().await {
                        state2.lock().unwrap().eq_preset = val;
                    }
                    handle.update(|_| {}).await;
                }
                Some(change) = anc_stream.next() => {
                    if let Ok(val) = change.get().await {
                        state2.lock().unwrap().anc_enabled = val;
                    }
                    handle.update(|_| {}).await;
                }
                Some(change) = anc_level_stream.next() => {
                    if let Ok(val) = change.get().await {
                        state2.lock().unwrap().anc_level = val;
                    }
                    handle.update(|_| {}).await;
                }
                Some(change) = ps_stream.next() => {
                    if let Ok(val) = change.get().await {
                        state2.lock().unwrap().power_savings = val;
                    }
                    handle.update(|_| {}).await;
                }
            }
        }
    });

    std::future::pending::<()>().await;
    Ok(())
}
