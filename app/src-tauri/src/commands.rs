use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use base64::Engine;
use outerspace_core::apps::{FocusLock, Keeper, WindowInfo};
use outerspace_core::display::scale::Scales;
use outerspace_core::input::fence::Fence;
use outerspace_core::setup::{self, Client, ClientInfo};
use outerspace_core::{DisplayMode, MCP_PORT, PowerController, PowerState, apps, config, paths, system};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_autostart::ManagerExt;

use crate::tray;

pub struct AppState {
    pub power: Arc<PowerController>,
    pub keeper: Arc<Keeper>,
    pub focus: Arc<FocusLock>,
    pub installing: AtomicBool,
    /// Mirrors `turn_on_at_start` in config.json.
    pub turn_on_at_start: AtomicBool,
    /// Stops the MCP server on exit.
    pub mcp_stop: outerspace_mcp::CancellationToken,
    /// Keeps the user's mouse out of the virtual display for as long as the app runs.
    pub _fence: Fence,
}

/// Everything the UI renders. Mirrored by `Status` in app/ui/src/types.ts.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    power: PowerState,
    installing: bool,
    port: u16,
    version: String,
    autostart: bool,
    transparency: bool,
    /// Windows mostly on the virtual display, front to back (none while it is off).
    windows: Vec<DisplayWindow>,
    /// The chosen resolution, and the ones to choose from.
    mode: DisplayMode,
    modes: Vec<DisplayMode>,
    /// The display's scale and the ones it allows, while it is on.
    scales: Option<Scales>,
    turn_on_at_start: bool,
    fence: bool,
}

/// A window on the virtual display, as the UI lists it.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayWindow {
    hwnd: i64,
    title: String,
    process: String,
    /// `data:` URL of its icon.
    icon: Option<String>,
    /// An agent locked its focus (`lock_focus`).
    focus_locked: bool,
}

/// Icons by window, so the UI's refresh every few seconds doesn't draw them all again.
static ICONS: LazyLock<Mutex<HashMap<i64, Option<String>>>> = LazyLock::new(Mutex::default);

fn with_icons(windows: Vec<WindowInfo>, focus: &FocusLock) -> Vec<DisplayWindow> {
    let mut icons = ICONS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    icons.retain(|hwnd, _| windows.iter().any(|w| w.hwnd == *hwnd));
    windows
        .into_iter()
        .map(|w| DisplayWindow {
            icon: icons
                .entry(w.hwnd)
                .or_insert_with(|| {
                    let png = apps::icon_png(w.hwnd)?;
                    Some(format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(png)))
                })
                .clone(),
            focus_locked: focus.is_locked(w.hwnd),
            hwnd: w.hwnd,
            title: w.title,
            process: w.process,
        })
        .collect()
}

pub fn snapshot(app: &AppHandle) -> Status {
    let state = app.state::<AppState>();
    let power = state.power.state();
    let windows = match &power {
        PowerState::On { display } => {
            let rect = display.rect();
            with_icons(apps::list().into_iter().filter(|w| w.rect.fraction_inside(&rect) > 0.5).collect(), &state.focus)
        }
        _ => Vec::new(),
    };
    Status {
        power,
        installing: state.installing.load(Ordering::Relaxed),
        port: MCP_PORT,
        version: app.package_info().version.to_string(),
        autostart: app.autolaunch().is_enabled().unwrap_or(false),
        transparency: system::transparency_enabled(),
        windows,
        mode: state.power.mode(),
        modes: state.power.modes().to_vec(),
        scales: state.power.scales(),
        turn_on_at_start: state.turn_on_at_start.load(Ordering::Relaxed),
        fence: Fence::enabled(),
    }
}

/// Pushes the current status to the window and the tray.
pub fn publish(app: &AppHandle) {
    let _ = app.emit("status", snapshot(app));
    tray::refresh(app);
}

/// Shared by the switch and the tray menu. Runs the blocking driver work off the async runtime.
pub async fn switch_power(app: &AppHandle, on: bool) {
    let power = app.state::<AppState>().power.clone();
    let _ = tauri::async_runtime::spawn_blocking(move || if on { power.turn_on() } else { power.turn_off() }).await;
}

/// Turns the display on as OuterSpace starts, when the user asked for it. Right after logging in
/// the display driver may not be up yet, so a failed attempt is tried again for about a minute.
pub async fn turn_on_at_start(app: &AppHandle) {
    const ATTEMPTS: u32 = 7;
    for attempt in 1..=ATTEMPTS {
        switch_power(app, true).await;
        let state = app.state::<AppState>().power.state();
        match state {
            PowerState::Error { .. } if attempt < ATTEMPTS => {
                tracing::warn!(attempt, ?state, "could not turn on at startup; trying again in 10 s");
                let _ = tauri::async_runtime::spawn_blocking(|| std::thread::sleep(Duration::from_secs(10))).await;
            }
            _ => {
                tracing::info!(attempt, ?state, "turn on at startup");
                return;
            }
        }
    }
}

/// Whether the display turns on when OuterSpace starts; shared by the window and the tray.
pub fn store_turn_on_at_start(app: &AppHandle, enabled: bool) {
    app.state::<AppState>().turn_on_at_start.store(enabled, Ordering::Relaxed);
    let mut settings = config::load_or_create();
    settings.turn_on_at_start = enabled;
    config::save(&settings);
    tracing::info!(enabled, "turn on at startup");
    publish(app);
}

/// Keeps the user's mouse out of the virtual display, or lets it in; shared by the window and the tray.
pub fn store_fence(app: &AppHandle, enabled: bool) {
    Fence::set_enabled(enabled);
    let mut settings = config::load_or_create();
    settings.fence = enabled;
    config::save(&settings);
    tracing::info!(enabled, "mouse fence toggled");
    publish(app);
}

#[tauri::command]
pub fn set_fence(app: AppHandle, enabled: bool) -> Status {
    store_fence(&app, enabled);
    snapshot(&app)
}

#[tauri::command]
pub fn set_turn_on_at_start(app: AppHandle, enabled: bool) -> Status {
    store_turn_on_at_start(&app, enabled);
    snapshot(&app)
}

/// Async so the window list and its icons are gathered off the UI thread.
#[tauri::command]
pub async fn status(app: AppHandle) -> Status {
    snapshot(&app)
}

/// Moves a window off the virtual display onto the user's main monitor and brings it to the front:
/// the user picked it in the window list.
#[tauri::command]
pub async fn bring_back(app: AppHandle, hwnd: i64) -> Result<Status, String> {
    let state = app.state::<AppState>();
    state.keeper.forget(hwnd);
    state.focus.unlock(hwnd);
    tauri::async_runtime::spawn_blocking(move || apps::bring_back(hwnd, true))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    tracing::info!(hwnd, "window brought back to the main monitor");
    Ok(snapshot(&app))
}

#[tauri::command]
pub async fn set_power(app: AppHandle, on: bool) -> Result<Status, String> {
    switch_power(&app, on).await;
    Ok(snapshot(&app))
}

#[tauri::command]
pub async fn install_driver(app: AppHandle) -> Result<Status, String> {
    let state = app.state::<AppState>();
    if state.installing.swap(true, Ordering::Relaxed) {
        return Ok(snapshot(&app));
    }
    publish(&app);
    let power = state.power.clone();
    let _ = tauri::async_runtime::spawn_blocking(move || power.install_driver()).await;
    state.installing.store(false, Ordering::Relaxed);
    publish(&app);
    Ok(snapshot(&app))
}

/// Restarts a crashed driver through a UAC prompt; shares the "installing" flag, which the UI
/// shows as busy.
#[tauri::command]
pub async fn restart_driver(app: AppHandle) -> Result<Status, String> {
    let state = app.state::<AppState>();
    if state.installing.swap(true, Ordering::Relaxed) {
        return Ok(snapshot(&app));
    }
    publish(&app);
    let power = state.power.clone();
    let _ = tauri::async_runtime::spawn_blocking(move || power.restart_driver()).await;
    state.installing.store(false, Ordering::Relaxed);
    publish(&app);
    Ok(snapshot(&app))
}

/// Chooses the virtual display's resolution, remembered across restarts. A display that is on
/// switches right away.
#[tauri::command]
pub async fn set_resolution(app: AppHandle, width: u32, height: u32) -> Result<Status, String> {
    let power = app.state::<AppState>().power.clone();
    let mode = power
        .modes()
        .iter()
        .copied()
        .find(|m| (m.width, m.height) == (width, height))
        .ok_or_else(|| format!("{width}×{height} is not an available resolution"))?;
    tauri::async_runtime::spawn_blocking(move || power.set_mode(mode))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    let mut settings = config::load_or_create();
    settings.mode = mode;
    config::save(&settings);
    tracing::info!(width, height, "resolution chosen");
    publish(&app);
    Ok(snapshot(&app))
}

/// Chooses the virtual display's scale, remembered across restarts and resolution changes.
#[tauri::command]
pub async fn set_scale(app: AppHandle, percent: u32) -> Result<Status, String> {
    let power = app.state::<AppState>().power.clone();
    tauri::async_runtime::spawn_blocking(move || power.set_scale(percent))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    let mut settings = config::load_or_create();
    settings.scale = Some(percent);
    config::save(&settings);
    tracing::info!(percent, "scale chosen");
    publish(&app);
    Ok(snapshot(&app))
}

#[tauri::command]
pub fn set_autostart(app: AppHandle, enabled: bool) -> Result<Status, String> {
    let launcher = app.autolaunch();
    let result = if enabled { launcher.enable() } else { launcher.disable() };
    result.map_err(|e| e.to_string())?;
    publish(&app);
    Ok(snapshot(&app))
}

#[tauri::command]
pub async fn client_snippets() -> Result<Vec<ClientInfo>, String> {
    // Reads three config files; keep it off the UI thread.
    tauri::async_runtime::spawn_blocking(clients).await.map_err(|e| e.to_string())
}

/// Adds OuterSpace to one client's config. Returns what was done and the refreshed list.
#[tauri::command]
pub async fn add_client(id: String) -> Result<(String, Vec<ClientInfo>), String> {
    let client = Client::parse(&id).ok_or_else(|| format!("unknown client {id}"))?;
    tauri::async_runtime::spawn_blocking(move || {
        let done = setup::add(client, &setup::shim_path()).map_err(|e| e.to_string());
        tracing::info!(client = id, ok = done.is_ok(), "add client");
        done.map(|message| (message, clients()))
    })
    .await
    .map_err(|e| e.to_string())?
}

fn clients() -> Vec<ClientInfo> {
    let shim = setup::shim_path();
    Client::ALL.into_iter().map(|client| setup::describe(client, &shim)).collect()
}

/// Async on purpose: on Windows, building a WebView2 window from a synchronous command deadlocks
/// (the command runs on the main thread, which the new webview needs).
#[tauri::command]
pub async fn open_peek(app: AppHandle) -> Result<(), String> {
    crate::peek::open(&app);
    Ok(())
}

#[tauri::command]
pub fn open_logs() -> Result<(), String> {
    std::process::Command::new("explorer.exe").arg(paths::logs_dir()).spawn().map(drop).map_err(|e| e.to_string())
}
