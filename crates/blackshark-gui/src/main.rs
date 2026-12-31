mod activate;
mod pipewire;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::Result;
use blackshark_client::{launch, service, HeadsetProxy};
use slint::{ComponentHandle, ModelRc, VecModel};
use zbus::Connection;

/// Sliders emit every intermediate value while dragging; only send once they settle.
const SLIDER_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(150);

slint::include_modules!();

async fn fetch_streams() -> Vec<SinkInputRow> {
    pipewire::list_sink_inputs()
        .await
        .into_iter()
        .map(|s| SinkInputRow {
            id: s.id as i32,
            name: s.app_name.into(),
            route: s.route.into(),
        })
        .collect()
}

async fn refresh_routing(
    rules: &Arc<Mutex<HashMap<String, String>>>,
    window_weak: &slint::Weak<MainWindow>,
) {
    let streams = fetch_streams().await;
    let rules_vec: Vec<RouteRule> = rules
        .lock()
        .unwrap()
        .iter()
        .map(|(name, route)| RouteRule {
            app_name: name.as_str().into(),
            route: route.as_str().into(),
        })
        .collect();
    let w = window_weak.clone();
    slint::invoke_from_event_loop(move || {
        if let Some(win) = w.upgrade() {
            win.set_streams(ModelRc::new(VecModel::from(streams)));
            win.set_rules(ModelRc::new(VecModel::from(rules_vec)));
        }
    })
    .ok();
}

/// Run a daemon action from the Advanced tab, then show the new status and any error.
async fn control_daemon(action: &str, window_weak: slint::Weak<MainWindow>) {
    let error = service::control(action).await.err().unwrap_or_default();
    let status = service::status().await;
    window_weak
        .upgrade_in_event_loop(move |win| {
            win.set_daemon_status(status.into());
            win.set_daemon_error(error.into());
        })
        .ok();
}

/// D-Bus object that lets a second launch bring this window up instead.
struct GuiService {
    /// Empty until the window is created; it then opens in front anyway.
    window: Arc<OnceLock<slint::Weak<MainWindow>>>,
}

#[zbus::interface(name = "net.blackshark1.Gui")]
impl GuiService {
    fn show(&self, activation_token: String) {
        if let Some(window) = self.window.get() {
            window
                .upgrade_in_event_loop(move |win| activate::bring_to_front(&win, &activation_token))
                .ok();
        }
    }
}

/// Create null sinks and loopbacks; returns the list of module IDs created.
async fn setup_sinks(mix: u8) -> Vec<u32> {
    let mut modules = Vec::new();
    pipewire::cleanup_stale_sinks().await;
    let Some(headset_sink) = pipewire::find_headset_sink().await else {
        eprintln!("blackshark-gui: could not find headset sink — game/chat mix unavailable");
        return modules;
    };
    for (name, desc) in [
        ("blackshark-game", "BlackShark-Game"),
        ("blackshark-chat", "BlackShark-Chat"),
    ] {
        match pipewire::load_null_sink(name, desc).await {
            Ok(id) => modules.push(id),
            Err(e) => {
                eprintln!("blackshark-gui: failed to create {name} sink: {e}");
                return modules;
            }
        }
        let monitor = format!("{name}.monitor");
        match pipewire::load_loopback(&monitor, &headset_sink).await {
            Ok(id) => modules.push(id),
            Err(e) => eprintln!("blackshark-gui: failed to create {name} loopback: {e}"),
        }
    }
    pipewire::apply_mix_volumes(mix).await;
    modules
}

#[tokio::main]
async fn main() -> Result<()> {
    let conn = Connection::session().await?;
    let activation_token = std::env::var(launch::ACTIVATION_TOKEN_VAR).unwrap_or_default();
    // Don't pass the used token on to the programs we start.
    std::env::remove_var(launch::ACTIVATION_TOKEN_VAR);

    // The object must be there before the name is, or a second launch could miss it.
    let shown_window = Arc::new(OnceLock::new());
    let gui_service = GuiService {
        window: shown_window.clone(),
    };
    conn.object_server()
        .at("/net/blackshark1/Gui", gui_service)
        .await?;
    if !launch::claim_name(&conn, launch::GUI_NAME).await? {
        println!("blackshark-gui is already running; showing its window");
        launch::GuiProxy::new(&conn)
            .await?
            .show(&activation_token)
            .await?;
        return Ok(());
    }

    let window = MainWindow::new()?;
    // Matches blackshark-gui.desktop, so the desktop shows the right name and icon.
    slint::set_xdg_app_id(launch::GUI_BIN)?;
    let _ = shown_window.set(window.as_weak());

    // The tray exits by itself if one is already running.
    tokio::spawn(async {
        if let Err(e) = launch::start(launch::TRAY_BIN, None).await {
            eprintln!("blackshark-gui: {e}");
        }
    });

    window.set_app_version(env!("CARGO_PKG_VERSION").into());

    // PipeWire state owned by the GUI process.
    let modules: Arc<Mutex<Vec<u32>>> = Arc::new(Mutex::new(Vec::new()));
    let rules: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));
    let current_mix: Arc<AtomicU8> = Arc::new(AtomicU8::new(50));
    let pipewire_enabled: Arc<AtomicBool> = Arc::new(AtomicBool::new(false));

    // Load initial state from daemon.
    if let Ok(proxy) = HeadsetProxy::new(&conn).await {
        if let Ok(connected) = proxy.connected().await {
            window.set_connected(connected);
            if connected {
                window.set_battery_pct(proxy.battery_percentage().await.unwrap_or(0) as i32);
                window.set_eq_preset(proxy.eq_preset().await.unwrap_or(0) as i32);
                window.set_game_chat_mix(50);
                window.set_sidetone(proxy.sidetone().await.unwrap_or(0) as i32);
                window.set_anc_enabled(proxy.anc_enabled().await.unwrap_or(false));
                window.set_anc_level(proxy.anc_level().await.unwrap_or(1) as i32);
                window.set_power_savings(proxy.power_savings_minutes().await.unwrap_or(0) as i32);
            }
        }
    }

    // Initial routing view.
    window.set_streams(ModelRc::new(VecModel::from(fetch_streams().await)));
    window.set_rules(ModelRc::new(VecModel::from(Vec::<RouteRule>::new())));

    // Initial daemon status.
    window.set_daemon_status(service::status().await.into());

    // Poll daemon status every 5s so the Advanced tab stays current.
    {
        let window_weak = window.as_weak();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
            loop {
                interval.tick().await;
                let status = service::status().await;
                let w = window_weak.clone();
                slint::invoke_from_event_loop(move || {
                    if let Some(win) = w.upgrade() {
                        if status == "active" {
                            win.set_daemon_error("".into());
                        }
                        win.set_daemon_status(status.into());
                    }
                })
                .ok();
            }
        });
    }

    // Tail daemon logs in the background.
    {
        let log_buffer: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
        let window_weak = window.as_weak();
        tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let mut child = match tokio::process::Command::new("journalctl")
                .args([
                    "--user",
                    "-u",
                    "blacksharkd",
                    "-f",
                    "-n",
                    "100",
                    "--no-pager",
                ])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("journalctl spawn failed: {e}");
                    return;
                }
            };

            let stdout = child.stdout.take().unwrap();
            let mut lines = tokio::io::BufReader::new(stdout).lines();

            while let Ok(Some(line)) = lines.next_line().await {
                {
                    let mut buf = log_buffer.lock().unwrap();
                    buf.push_front(line);
                    if buf.len() > 200 {
                        buf.pop_back();
                    }
                }
                let strings: Vec<String> = log_buffer.lock().unwrap().iter().cloned().collect();
                let w = window_weak.clone();
                slint::invoke_from_event_loop(move || {
                    if let Some(win) = w.upgrade() {
                        let items: Vec<LogLine> = strings
                            .iter()
                            .map(|s| LogLine {
                                text: s.as_str().into(),
                            })
                            .collect();
                        win.set_log_lines(ModelRc::new(VecModel::from(items)));
                    }
                })
                .ok();
            }
        });
    }

    // Wire up headset-control callbacks (go via D-Bus as before).
    {
        let conn = conn.clone();
        window.on_set_eq(move |preset| {
            let conn = conn.clone();
            tokio::spawn(async move {
                if let Ok(proxy) = HeadsetProxy::new(&conn).await {
                    let _ = proxy.set_eq(preset as u8).await;
                }
            });
        });
    }

    {
        let conn = conn.clone();
        let generation = Arc::new(AtomicU64::new(0));
        window.on_set_sidetone(move |level| {
            let conn = conn.clone();
            let generation = generation.clone();
            let mine = generation.fetch_add(1, Ordering::SeqCst) + 1;
            tokio::spawn(async move {
                tokio::time::sleep(SLIDER_DEBOUNCE).await;
                if generation.load(Ordering::SeqCst) != mine {
                    return;
                }
                if let Ok(proxy) = HeadsetProxy::new(&conn).await {
                    let _ = proxy.set_sidetone(level as u8).await;
                }
            });
        });
    }

    {
        let conn = conn.clone();
        let generation = Arc::new(AtomicU64::new(0));
        window.on_set_anc(move |enabled, level| {
            let conn = conn.clone();
            let generation = generation.clone();
            let mine = generation.fetch_add(1, Ordering::SeqCst) + 1;
            tokio::spawn(async move {
                tokio::time::sleep(SLIDER_DEBOUNCE).await;
                if generation.load(Ordering::SeqCst) != mine {
                    return;
                }
                if let Ok(proxy) = HeadsetProxy::new(&conn).await {
                    let _ = proxy.set_anc(enabled, level as u8).await;
                }
            });
        });
    }

    {
        let conn = conn.clone();
        window.on_set_power_savings(move |minutes| {
            let conn = conn.clone();
            tokio::spawn(async move {
                if let Ok(proxy) = HeadsetProxy::new(&conn).await {
                    let _ = proxy.set_power_savings(minutes as u8).await;
                }
            });
        });
    }

    // Game/chat mix — handled locally, no D-Bus round-trip needed.
    {
        let current_mix = current_mix.clone();
        window.on_set_game_chat_mix(move |mix| {
            let mix = mix as u8;
            current_mix.store(mix, Ordering::Relaxed);
            tokio::spawn(async move {
                pipewire::apply_mix_volumes(mix).await;
            });
        });
    }

    // Routing callbacks — handled locally.
    {
        let rules = rules.clone();
        let window_weak = window.as_weak();
        window.on_set_route(move |id, route| {
            let rules = rules.clone();
            let window_weak = window_weak.clone();
            tokio::spawn(async move {
                let inputs = pipewire::list_sink_inputs().await;
                let Some(input) = inputs.iter().find(|s| s.id == id as u32) else {
                    return;
                };
                let app_name = input.app_name.clone();

                let sink_name = match route.as_str() {
                    "game" => "blackshark-game",
                    "chat" => "blackshark-chat",
                    "" => {
                        rules.lock().unwrap().remove(&app_name);
                        if let Some(headset) = pipewire::find_headset_sink().await {
                            pipewire::move_sink_input(id as u32, &headset).await;
                        }
                        refresh_routing(&rules, &window_weak).await;
                        return;
                    }
                    _ => return,
                };

                rules
                    .lock()
                    .unwrap()
                    .insert(app_name.clone(), route.to_string());
                for inp in inputs.iter().filter(|s| s.app_name == app_name) {
                    pipewire::move_sink_input(inp.id, sink_name).await;
                }
                refresh_routing(&rules, &window_weak).await;
            });
        });
    }

    {
        let rules = rules.clone();
        let window_weak = window.as_weak();
        window.on_remove_rule(move |name| {
            let rules = rules.clone();
            let window_weak = window_weak.clone();
            tokio::spawn(async move {
                rules.lock().unwrap().remove(name.as_str());
                refresh_routing(&rules, &window_weak).await;
            });
        });
    }

    {
        let rules = rules.clone();
        let window_weak = window.as_weak();
        window.on_refresh_streams(move || {
            let rules = rules.clone();
            let window_weak = window_weak.clone();
            tokio::spawn(async move {
                refresh_routing(&rules, &window_weak).await;
            });
        });
    }

    // Background task: watch D-Bus signals and update UI.
    // Also manages PipeWire sink lifecycle on connect/disconnect.
    {
        let window_weak = window.as_weak();
        let conn = conn.clone();
        let modules = modules.clone();
        let current_mix = current_mix.clone();
        let pipewire_enabled = pipewire_enabled.clone();
        tokio::spawn(async move {
            use futures_util::StreamExt;
            let Ok(proxy) = HeadsetProxy::new(&conn).await else {
                return;
            };

            let mut battery_stream = proxy.receive_battery_changed().await.ok();
            let mut connected_stream = proxy.receive_connected_changed().await;
            let mut eq_stream = proxy.receive_eq_preset_changed().await;
            let mut sidetone_stream = proxy.receive_sidetone_changed().await;
            let mut anc_stream = proxy.receive_anc_enabled_changed().await;
            let mut anc_level_stream = proxy.receive_anc_level_changed().await;
            let mut ps_stream = proxy.receive_power_savings_minutes_changed().await;

            loop {
                tokio::select! {
                    Some(sig) = async { battery_stream.as_mut()?.next().await } => {
                        if let Ok(args) = sig.args() {
                            let pct      = args.percentage as i32;
                            let charging = args.charging;
                            let w = window_weak.clone();
                            slint::invoke_from_event_loop(move || {
                                if let Some(win) = w.upgrade() {
                                    win.set_battery_pct(pct);
                                    win.set_charging(charging);
                                }
                            }).ok();
                        }
                    }
                    Some(change) = connected_stream.next() => {
                        if let Ok(val) = change.get().await {
                            let w = window_weak.clone();
                            slint::invoke_from_event_loop(move || {
                                if let Some(win) = w.upgrade() { win.set_connected(val); }
                            }).ok();

                            if pipewire_enabled.load(Ordering::Relaxed) {
                                let has_modules = !modules.lock().unwrap().is_empty();
                                match (has_modules, val) {
                                    (false, true) => {
                                        let mix = current_mix.load(Ordering::Relaxed);
                                        let new_mods = setup_sinks(mix).await;
                                        let active = !new_mods.is_empty();
                                        modules.lock().unwrap().extend(new_mods);
                                        let w = window_weak.clone();
                                        slint::invoke_from_event_loop(move || {
                                            if let Some(win) = w.upgrade() { win.set_sinks_active(active); }
                                        }).ok();
                                    }
                                    (true, false) => {
                                        let mods: Vec<u32> = modules.lock().unwrap().drain(..).collect();
                                        for id in mods {
                                            pipewire::unload_module(id).await;
                                        }
                                        let w = window_weak.clone();
                                        slint::invoke_from_event_loop(move || {
                                            if let Some(win) = w.upgrade() { win.set_sinks_active(false); }
                                        }).ok();
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    Some(change) = eq_stream.next() => {
                        if let Ok(val) = change.get().await {
                            let w = window_weak.clone();
                            slint::invoke_from_event_loop(move || {
                                if let Some(win) = w.upgrade() { win.set_eq_preset(val as i32); }
                            }).ok();
                        }
                    }
                    Some(change) = sidetone_stream.next() => {
                        if let Ok(val) = change.get().await {
                            let w = window_weak.clone();
                            slint::invoke_from_event_loop(move || {
                                if let Some(win) = w.upgrade() { win.set_sidetone(val as i32); }
                            }).ok();
                        }
                    }
                    Some(change) = anc_stream.next() => {
                        if let Ok(val) = change.get().await {
                            let w = window_weak.clone();
                            slint::invoke_from_event_loop(move || {
                                if let Some(win) = w.upgrade() { win.set_anc_enabled(val); }
                            }).ok();
                        }
                    }
                    Some(change) = anc_level_stream.next() => {
                        if let Ok(val) = change.get().await {
                            let w = window_weak.clone();
                            slint::invoke_from_event_loop(move || {
                                if let Some(win) = w.upgrade() { win.set_anc_level(val as i32); }
                            }).ok();
                        }
                    }
                    Some(change) = ps_stream.next() => {
                        if let Ok(val) = change.get().await {
                            let w = window_weak.clone();
                            slint::invoke_from_event_loop(move || {
                                if let Some(win) = w.upgrade() { win.set_power_savings(val as i32); }
                            }).ok();
                        }
                    }
                }
            }
        });
    }

    // Advanced tab: daemon controls.
    {
        let window_weak = window.as_weak();
        window.on_start_daemon(move || {
            tokio::spawn(control_daemon("start", window_weak.clone()));
        });
    }

    {
        let window_weak = window.as_weak();
        window.on_stop_daemon(move || {
            tokio::spawn(control_daemon("stop", window_weak.clone()));
        });
    }

    {
        let window_weak = window.as_weak();
        window.on_restart_daemon(move || {
            tokio::spawn(control_daemon("restart", window_weak.clone()));
        });
    }

    // Advanced tab: manual sink tear-down.
    {
        let modules = modules.clone();
        let window_weak = window.as_weak();
        window.on_teardown_sinks(move || {
            let modules = modules.clone();
            let window_weak = window_weak.clone();
            tokio::spawn(async move {
                let mods: Vec<u32> = modules.lock().unwrap().drain(..).collect();
                for id in mods {
                    pipewire::unload_module(id).await;
                }
                let w = window_weak.clone();
                slint::invoke_from_event_loop(move || {
                    if let Some(win) = w.upgrade() {
                        win.set_sinks_active(false);
                    }
                })
                .ok();
            });
        });
    }

    // Advanced tab: manual sink rebuild (only when PipeWire feature is enabled).
    {
        let modules = modules.clone();
        let current_mix = current_mix.clone();
        let pipewire_enabled = pipewire_enabled.clone();
        let window_weak = window.as_weak();
        window.on_rebuild_sinks(move || {
            let modules = modules.clone();
            let current_mix = current_mix.clone();
            let pipewire_enabled = pipewire_enabled.clone();
            let window_weak = window_weak.clone();
            tokio::spawn(async move {
                if !pipewire_enabled.load(Ordering::Relaxed) {
                    return;
                }
                // Tear down any existing modules first.
                let mods: Vec<u32> = modules.lock().unwrap().drain(..).collect();
                for id in mods {
                    pipewire::unload_module(id).await;
                }
                let mix = current_mix.load(Ordering::Relaxed);
                let new_mods = setup_sinks(mix).await;
                let active = !new_mods.is_empty();
                modules.lock().unwrap().extend(new_mods);
                let w = window_weak.clone();
                slint::invoke_from_event_loop(move || {
                    if let Some(win) = w.upgrade() {
                        win.set_sinks_active(active);
                    }
                })
                .ok();
            });
        });
    }

    // Toggle PipeWire routing on/off.
    {
        let modules = modules.clone();
        let current_mix = current_mix.clone();
        let pipewire_enabled = pipewire_enabled.clone();
        let window_weak = window.as_weak();
        window.on_toggle_pipewire(move |enable| {
            let modules = modules.clone();
            let current_mix = current_mix.clone();
            let pipewire_enabled = pipewire_enabled.clone();
            let window_weak = window_weak.clone();
            tokio::spawn(async move {
                pipewire_enabled.store(enable, Ordering::Relaxed);
                if enable {
                    // Set up sinks if not already running.
                    let already_up = !modules.lock().unwrap().is_empty();
                    if !already_up {
                        let mix = current_mix.load(Ordering::Relaxed);
                        let new_mods = setup_sinks(mix).await;
                        let active = !new_mods.is_empty();
                        modules.lock().unwrap().extend(new_mods);
                        let w = window_weak.clone();
                        slint::invoke_from_event_loop(move || {
                            if let Some(win) = w.upgrade() {
                                win.set_sinks_active(active);
                            }
                        })
                        .ok();
                    }
                } else {
                    // Tear down sinks immediately.
                    let mods: Vec<u32> = modules.lock().unwrap().drain(..).collect();
                    for id in mods {
                        pipewire::unload_module(id).await;
                    }
                    let w = window_weak.clone();
                    slint::invoke_from_event_loop(move || {
                        if let Some(win) = w.upgrade() {
                            win.set_sinks_active(false);
                        }
                    })
                    .ok();
                }
            });
        });
    }

    // `bring_to_front` may briefly hide the window, which must not end the app, so quit
    // only when the user closes it.
    window.window().on_close_requested(|| {
        let _ = slint::quit_event_loop();
        slint::CloseRequestResponse::HideWindow
    });
    window.show()?;
    slint::run_event_loop_until_quit()?;

    // Tear down PipeWire sinks when the window closes.
    let mods: Vec<u32> = modules.lock().unwrap().drain(..).collect();
    for id in mods {
        pipewire::unload_module(id).await;
    }

    Ok(())
}
