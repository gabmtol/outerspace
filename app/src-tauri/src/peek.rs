//! "Peek": a live, view-only window onto the virtual display, for the user. The page pulls each
//! frame from the `peek://` protocol, so the display is only captured while the window is open, and
//! only as fast as the window can show it.
//!
//! Frames come from Desktop Duplication ([`LiveCapture`]): a request waits until the display shows
//! something new, so a still display costs nothing and a moving one streams. GDI stays as the
//! fallback, should duplication be unavailable.

use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use outerspace_core::capture::{self, Format, Screenshot};
use outerspace_core::live::LiveCapture;
use outerspace_core::{DisplayInfo, PowerState};
use tauri::http::{Request, Response, StatusCode};
use tauri::{
    AppHandle, Manager, UriSchemeContext, UriSchemeResponder, WebviewUrl, WebviewWindowBuilder, WindowEvent, Wry,
};

use crate::commands::AppState;

pub const LABEL: &str = "peek";
pub const SCHEME: &str = "peek";
/// How long a request waits for the display to change before answering "nothing new".
const WAIT: Duration = Duration::from_millis(250);
const QUALITY: u8 = 90;

/// The duplication behind the open peek window; none while it is closed.
static LIVE: LazyLock<Mutex<Option<LiveCapture>>> = LazyLock::new(Mutex::default);

/// Shows the peek window, creating it on the async runtime if needed: on Windows, building a
/// WebView2 window from an event handler or a synchronous command deadlocks the app.
pub fn open(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(LABEL) {
        return crate::tray::reveal(&window);
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let built = WebviewWindowBuilder::new(&app, LABEL, WebviewUrl::App("peek.html".into()))
            .title("OuterSpace — Virtual display")
            .inner_size(800.0, 490.0)
            .min_inner_size(400.0, 265.0)
            .decorations(false)
            .shadow(true)
            .center()
            .build();
        match built {
            Ok(window) => {
                window.on_window_event(|event| {
                    if let WindowEvent::Destroyed = event {
                        live().take();
                    }
                });
                crate::tray::reveal(&window)
            }
            Err(err) => tracing::warn!(%err, "could not open the peek window"),
        }
    });
}

/// `peek://localhost/frame?w=<pixels>&since=<frame>`: the virtual display as a JPEG about that
/// wide, as soon as there is a picture newer than `since` (its number is in `X-Frame`); 202 with no
/// body when none came in a moment; 204 while the display is off.
pub fn serve(ctx: UriSchemeContext<'_, Wry>, request: Request<Vec<u8>>, responder: UriSchemeResponder) {
    let app = ctx.app_handle().clone();
    let query = request.uri().query().unwrap_or_default().to_owned();
    let param = |name: &str| {
        query.split('&').find_map(|pair| pair.strip_prefix(name)?.strip_prefix('=')).and_then(|v| v.parse::<u64>().ok())
    };
    let (width, since) = (param("w").unwrap_or(960) as u32, param("since").unwrap_or(0));
    tauri::async_runtime::spawn_blocking(move || responder.respond(frame(&app, width, since)));
}

fn frame(app: &AppHandle, width: u32, since: u64) -> Response<Vec<u8>> {
    let PowerState::On { display } = app.state::<AppState>().power.state() else {
        live().take();
        return empty(StatusCode::NO_CONTENT);
    };
    let mut live = live();
    if live.as_ref().is_none_or(|capture| capture.device_name() != display.device_name) {
        *live = LiveCapture::open(&display.device_name)
            .inspect_err(|err| tracing::warn!(%err, "peek falls back to GDI"))
            .ok();
    }
    let Some(capture) = live.as_mut() else { return gdi_frame(&display, width) };
    if capture.frame() <= since {
        match capture.next(WAIT) {
            Ok(true) => {}
            Ok(false) => return empty(StatusCode::ACCEPTED),
            // The display changed mode, or something took over the screen: a new duplication next time.
            Err(err) => {
                tracing::info!(%err, "peek duplication ended");
                *live = None;
                return gdi_frame(&display, width);
            }
        }
    }
    match capture.jpeg(width, QUALITY) {
        Ok(Some(shot)) => jpeg(shot, capture.frame()),
        Ok(None) => empty(StatusCode::ACCEPTED),
        Err(err) => {
            tracing::warn!(%err, "peek frame failed");
            empty(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// The old way, one GDI copy per request: no frame numbers, so the page paces itself.
fn gdi_frame(display: &DisplayInfo, width: u32) -> Response<Vec<u8>> {
    match capture::grab_scaled(display.rect(), width as i32)
        .and_then(|image| capture::encode(&image, 1.0, Format::Jpeg))
    {
        Ok(shot) => jpeg(shot, 0),
        Err(err) => {
            tracing::warn!(%err, "peek frame failed");
            empty(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

fn jpeg(shot: Screenshot, frame: u64) -> Response<Vec<u8>> {
    Response::builder()
        .header("Content-Type", shot.mime)
        .header("Cache-Control", "no-store")
        .header("X-Frame", frame)
        // The page lives on another origin (tauri.localhost, or the dev server) than peek.localhost.
        // Only the app's own webviews can reach this protocol, so any origin is fine.
        .header("Access-Control-Allow-Origin", "*")
        .header("Access-Control-Expose-Headers", "X-Frame")
        .body(shot.bytes)
        .unwrap_or_else(|_| empty(StatusCode::INTERNAL_SERVER_ERROR))
}

fn empty(status: StatusCode) -> Response<Vec<u8>> {
    Response::builder().status(status).header("Access-Control-Allow-Origin", "*").body(Vec::new()).unwrap_or_default()
}

fn live() -> MutexGuard<'static, Option<LiveCapture>> {
    LIVE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}
