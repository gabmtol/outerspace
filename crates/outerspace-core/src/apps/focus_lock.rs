//! Focus lock: makes an app on the virtual display believe it is still the active one while the
//! user works elsewhere. Some apps slow down when they lose activation (Roblox Studio renders at a
//! quarter of its frame rate), which is the wrong thing for a window an agent is driving.
//!
//! Only the app's *idea* of being active changes: after Windows tells it it lost activation, it is
//! sent the notifications of getting it back (WM_ACTIVATEAPP, WM_NCACTIVATE, WM_SETFOCUS — Qt apps
//! take the window with the last WM_SETFOCUS as their active one). The real foreground window, the
//! keyboard focus and the mouse stay with the user; nothing here calls SetForegroundWindow or
//! attaches input queues. Apps that ask Windows directly (GetForegroundWindow) see through it, so a
//! lock is a request, not a guarantee.
//!
//! WM_ACTIVATE is left out on purpose: its default handling calls SetFocus, and an app allowed to
//! take the foreground (one the user clicked last) then really takes it. Should an app still answer
//! a notification by taking the foreground, it goes straight back to the user's window and that
//! lock falls back to WM_ACTIVATEAPP and WM_NCACTIVATE alone.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowThreadProcessId, IsWindow, SendNotifyMessageW, WM_ACTIVATEAPP, WM_KILLFOCUS,
    WM_NCACTIVATE, WM_SETFOCUS,
};

use super::{AppError, Hwnd, frame_rect, give_foreground_to, handle};
use crate::geom::Rect;
use crate::system::dpi_aware;

const TICK: Duration = Duration::from_millis(50);
/// The app may still be working through Windows' own deactivation when the first notification
/// arrives; say it again a moment later.
const AGAIN: Duration = Duration::from_millis(300);
/// The app taking the foreground this soon after a notification took it because of it.
const STEAL: Duration = Duration::from_millis(500);
const ON_DISPLAY: f64 = 0.5;

#[derive(Debug, Clone, Copy)]
struct Locked {
    pid: u32,
    /// The user has this app in the foreground themselves: nothing to pretend.
    really_active: bool,
    again_at: Option<Instant>,
    /// When the app was last told it is active, and whose window had the foreground then.
    notified: Option<(Instant, Hwnd)>,
    /// No WM_SETFOCUS: the app answered one by taking the foreground.
    gentle: bool,
}

impl Locked {
    /// What Windows sends a window that becomes active, in the same order, but without making it so.
    fn pretend_active(&mut self, window: HWND) -> Result<(), AppError> {
        let foreground = unsafe { GetForegroundWindow() };
        notify(window, WM_ACTIVATEAPP, WPARAM(1), LPARAM(owner(foreground).1 as isize))?;
        notify(window, WM_NCACTIVATE, WPARAM(1), LPARAM(0))?;
        if !self.gentle {
            notify(window, WM_SETFOCUS, WPARAM(0), LPARAM(0))?;
        }
        self.notified = Some((Instant::now(), id(foreground)));
        Ok(())
    }
}

pub struct FocusLock {
    locks: Arc<Mutex<HashMap<Hwnd, Locked>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl FocusLock {
    /// `display` reports where the virtual display is, or `None` while it is off. A lock ends when
    /// its window leaves the display (given back, minimized, display off) or closes.
    pub fn start(display: impl Fn() -> Option<Rect> + Send + 'static) -> Self {
        let locks: Arc<Mutex<HashMap<Hwnd, Locked>>> = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = std::thread::Builder::new()
            .name("focus-lock".into())
            .spawn({
                let (locks, stop) = (locks.clone(), stop.clone());
                move || {
                    dpi_aware();
                    while !stop.load(Ordering::Relaxed) {
                        let display = display();
                        let mut locks = lock(&locks);
                        if !locks.is_empty() {
                            tick(&mut locks, display);
                        }
                        drop(locks);
                        std::thread::sleep(TICK);
                    }
                }
            })
            .expect("spawn focus lock");
        FocusLock { locks, stop, thread: Some(thread) }
    }

    /// Locks a window's activation. Idempotent. Fails when the window is gone or Windows refuses the
    /// notifications (an app running as administrator, while OuterSpace is not).
    pub fn lock(&self, hwnd: Hwnd) -> Result<(), AppError> {
        let window = handle(hwnd)?;
        let pid = owner(window).0;
        let mut locks = lock(&self.locks);
        if locks.get(&hwnd).is_some_and(|l| l.pid == pid) {
            return Ok(());
        }
        let really_active = owner(unsafe { GetForegroundWindow() }).0 == pid;
        let mut locked = Locked { pid, really_active, again_at: None, notified: None, gentle: false };
        if !really_active {
            locked.pretend_active(window)?;
        }
        locks.insert(hwnd, locked);
        tracing::info!(hwnd, pid, really_active, "focus locked");
        Ok(())
    }

    /// Ends a lock without activating anything: the app is told the truth again. Returns whether
    /// there was one.
    pub fn unlock(&self, hwnd: Hwnd) -> bool {
        let Some(locked) = lock(&self.locks).remove(&hwnd) else { return false };
        release(hwnd, locked, "unlocked");
        true
    }

    pub fn is_locked(&self, hwnd: Hwnd) -> bool {
        lock(&self.locks).contains_key(&hwnd)
    }

    pub fn locked(&self) -> Vec<Hwnd> {
        let mut hwnds: Vec<Hwnd> = lock(&self.locks).keys().copied().collect();
        hwnds.sort_unstable();
        hwnds
    }

    /// Ends every lock, as OuterSpace quits.
    pub fn unlock_all(&self) {
        for (hwnd, locked) in lock(&self.locks).drain() {
            release(hwnd, locked, "OuterSpace is quitting");
        }
    }
}

impl Drop for FocusLock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.unlock_all();
    }
}

fn tick(locks: &mut HashMap<Hwnd, Locked>, display: Option<Rect>) {
    let foreground_pid = owner(unsafe { GetForegroundWindow() }).0;
    let now = Instant::now();
    locks.retain(|&hwnd, locked| {
        let window = match handle(hwnd) {
            // A recycled handle belongs to another process: never touch it.
            Ok(window) if owner(window).0 == locked.pid => window,
            _ => {
                tracing::info!(hwnd, "focus lock ended: the window closed");
                return false;
            }
        };
        if !display.is_some_and(|display| frame_rect(window).fraction_inside(&display) > ON_DISPLAY) {
            release(hwnd, *locked, "the window left the virtual display");
            return false;
        }
        let really_active = foreground_pid == locked.pid;
        if really_active && !locked.really_active {
            // Not the user's doing (they have not touched mouse or keyboard since): the app took the
            // foreground right after being told it had it.
            if let Some((at, user)) = locked.notified.filter(|&(at, _)| now - at < STEAL && !input_since(at)) {
                let restored = handle(user).is_ok_and(give_foreground_to);
                locked.gentle = true;
                locked.again_at = Some(now + AGAIN);
                tracing::warn!(hwnd, after = ?now - at, restored, "the app took the foreground; focus lock goes gentle");
                return true;
            }
        }
        if locked.really_active && !really_active {
            // The user just switched away from it: Windows is deactivating it right now.
            locked.again_at = Some(now + AGAIN);
            if let Err(err) = locked.pretend_active(window) {
                tracing::warn!(hwnd, %err, "focus lock ended");
                return false;
            }
        } else if !really_active && locked.again_at.is_some_and(|at| now >= at) {
            locked.again_at = None;
            let _ = locked.pretend_active(window);
        }
        locked.really_active = really_active;
        true
    });
}

/// Tells an app it is not active after all, unless the user has made it so in the meantime.
fn release(hwnd: Hwnd, locked: Locked, why: &str) {
    tracing::info!(hwnd, why, "focus lock ended");
    let Ok(window) = handle(hwnd) else { return };
    let (foreground_pid, foreground_thread) = owner(unsafe { GetForegroundWindow() });
    if foreground_pid == locked.pid || owner(window).0 != locked.pid {
        return;
    }
    let _ = notify(window, WM_NCACTIVATE, WPARAM(0), LPARAM(0));
    let _ = notify(window, WM_ACTIVATEAPP, WPARAM(0), LPARAM(foreground_thread as isize));
    if !locked.gentle {
        let _ = notify(window, WM_KILLFOCUS, WPARAM(0), LPARAM(0));
    }
}

/// Sent asynchronously: a hung app must not stall the lock.
fn notify(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> Result<(), AppError> {
    unsafe { SendNotifyMessageW(window, message, wparam, lparam) }.map_err(|err| {
        AppError::Failed(format!(
            "Windows would not pass the window the activation messages ({}); it may be running as administrator",
            err.message()
        ))
    })
}

/// Whether the user pressed a key or moved the mouse after `at` (or the answer is unknown).
fn input_since(at: Instant) -> bool {
    let mut info = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    if !unsafe { GetLastInputInfo(&mut info) }.as_bool() {
        return true;
    }
    let idle = Duration::from_millis(u64::from(unsafe { GetTickCount() }.wrapping_sub(info.dwTime)));
    idle < at.elapsed()
}

/// (process id, thread id) of a window; zeros for none.
fn owner(window: HWND) -> (u32, u32) {
    if window.is_invalid() || !unsafe { IsWindow(Some(window)) }.as_bool() {
        return (0, 0);
    }
    let mut pid = 0u32;
    let thread = unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    (pid, thread)
}

fn id(window: HWND) -> Hwnd {
    window.0 as isize as Hwnd
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::mpsc;

    use windows::Win32::Foundation::LRESULT;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, RegisterClassW,
        SW_SHOWNOACTIVATE, ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WM_ACTIVATE, WNDCLASSW, WS_OVERLAPPEDWINDOW,
    };
    use windows::core::w;

    use super::*;

    static SEEN: Mutex<Vec<(u32, usize)>> = Mutex::new(Vec::new());

    unsafe extern "system" fn record(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if [WM_ACTIVATEAPP, WM_NCACTIVATE, WM_ACTIVATE, WM_SETFOCUS, WM_KILLFOCUS].contains(&message) {
            SEEN.lock().unwrap().push((message, wparam.0));
        }
        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
    }

    /// Locks a real app's window (wherever it is) for `OUTERSPACE_LOCK_SECS` seconds (default 15), to
    /// compare its frame rate with and without the lock while you work in another window:
    /// `$env:OUTERSPACE_LOCK_HWND=...; cargo test --release -p outerspace-core lock_a_real_window -- --ignored --nocapture`
    #[test]
    #[ignore = "locks a window of a running app"]
    fn lock_a_real_window() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let hwnd: Hwnd = std::env::var("OUTERSPACE_LOCK_HWND").expect("OUTERSPACE_LOCK_HWND").parse().unwrap();
        let secs: u64 = std::env::var("OUTERSPACE_LOCK_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(15);
        let foreground = unsafe { GetForegroundWindow() };
        let focus = FocusLock::start(|| Some(Rect::new(-100_000, -100_000, 200_000, 200_000)));
        focus.lock(hwnd).expect("lock");
        println!("locked {hwnd} for {secs} s");
        std::thread::sleep(Duration::from_secs(secs));
        let still_locked = focus.is_locked(hwnd);
        focus.unlock(hwnd);
        println!("unlocked (still locked at the end: {still_locked})");
        assert_eq!(unsafe { GetForegroundWindow() }, foreground, "the foreground window changed");
    }

    /// Opens an inactive window on this PC's screen for a second (on its own thread, as another app
    /// would have), locks it and checks that it heard it was active while the foreground stayed put.
    /// `cargo test --release -p outerspace-core focus_lock_leaves_the_foreground -- --ignored --nocapture`
    #[test]
    #[ignore = "opens a window on this PC's screen"]
    fn focus_lock_leaves_the_foreground_alone() {
        let foreground = unsafe { GetForegroundWindow() };
        let (sender, receiver) = mpsc::channel();
        let (quit, quitting) = mpsc::channel::<()>();
        let app = std::thread::spawn(move || unsafe {
            let instance = GetModuleHandleW(None).unwrap().into();
            let class = WNDCLASSW {
                lpfnWndProc: Some(record),
                hInstance: instance,
                lpszClassName: w!("OuterSpaceFocusLockTest"),
                ..Default::default()
            };
            RegisterClassW(&class);
            let window = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("OuterSpaceFocusLockTest"),
                w!("Focus lock test"),
                WS_OVERLAPPEDWINDOW,
                100,
                100,
                400,
                300,
                None,
                None,
                Some(instance),
                None,
            )
            .unwrap();
            let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
            sender.send(window.0 as isize as Hwnd).unwrap();
            let mut msg = MSG::default();
            while quitting.try_recv().is_err() {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = DestroyWindow(window);
        });
        let hwnd = receiver.recv().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        SEEN.lock().unwrap().clear();

        // The whole screen counts as "the display" here.
        let focus = FocusLock::start(|| Some(Rect::new(-100_000, -100_000, 200_000, 200_000)));
        focus.lock(hwnd).expect("lock");
        std::thread::sleep(Duration::from_millis(600));
        let locked = SEEN.lock().unwrap().clone();
        let foreground_while_locked = unsafe { GetForegroundWindow() };
        assert!(focus.unlock(hwnd));
        std::thread::sleep(Duration::from_millis(300));
        let released = SEEN.lock().unwrap()[locked.len()..].to_vec();
        quit.send(()).unwrap();
        app.join().unwrap();

        println!("locked: {locked:x?}\nreleased: {released:x?}");
        assert_eq!(foreground_while_locked, foreground, "the foreground window changed");
        assert_eq!(locked, [(WM_ACTIVATEAPP, 1), (WM_NCACTIVATE, 1), (WM_SETFOCUS, 0)]);
        assert_eq!(released, [(WM_NCACTIVATE, 0), (WM_ACTIVATEAPP, 0), (WM_KILLFOCUS, 0)]);
    }
}
