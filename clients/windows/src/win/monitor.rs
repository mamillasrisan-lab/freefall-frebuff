//! The user-input monitor: WH_KEYBOARD_LL and WH_MOUSE_LL on a thread of its
//! own with a message loop. Every event is passed on (CallNextHookEx); a copy
//! goes to the session through a channel, via [`crate::hooks`]. Esc twice
//! stops everything; other user input while the agent works takes over.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use freefall_client_core::safety::UserEvent;
use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE,
    PeekMessageW, PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL,
    WH_MOUSE_LL, WM_QUIT,
};

use crate::hooks::{self, Pumped};

static SINK: OnceLock<Mutex<Option<Sender<UserEvent>>>> = OnceLock::new();
/// Set when GetMessageW fails on the hook thread (the hooks are gone).
static LOST: AtomicBool = AtomicBool::new(false);
static CLOCK: OnceLock<Instant> = OnceLock::new();
/// Ctrl+Alt+Space presses seen by the keyboard hook (voice mode). The voice
/// loop polls this count next to the session's Esc twice.
static HOTKEYS: AtomicU64 = AtomicU64::new(0);
static VOICE_KEY: Mutex<hooks::VoiceHotkey> = Mutex::new(hooks::VoiceHotkey::new());

fn now() -> f64 {
    CLOCK.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// Key or button presses and scrolls by the user (not the agent's own
/// tagged input), counted on the hook thread. Drive mode reads it between
/// typed characters to stop a long line at once (`keys::TypingWatch`); the
/// events still go to the session, which decides Esc twice or a takeover.
static USER_INPUT: AtomicU64 = AtomicU64::new(0);

/// The user-input count; `u64::MAX` once the hooks are lost (Esc twice can
/// no longer be seen, so typing stops).
pub fn user_input_count() -> u64 {
    if LOST.load(Ordering::SeqCst) {
        return u64::MAX;
    }
    USER_INPUT.load(Ordering::SeqCst)
}

/// How many times the user pressed Ctrl+Alt+Space since the monitor started.
pub fn hotkey_count() -> u64 {
    HOTKEYS.load(Ordering::SeqCst)
}

fn forward(e: Option<UserEvent>) {
    if let Some(e) = &e
        && hooks::counts_as_user_input(e)
    {
        USER_INPUT.fetch_add(1, Ordering::SeqCst);
    }
    if let (Some(e), Some(sink)) = (e, SINK.get())
        && let Ok(guard) = sink.lock()
        && let Some(tx) = guard.as_ref()
    {
        let _ = tx.send(e);
    }
}

unsafe extern "system" fn keyboard(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points to a KBDLLHOOKSTRUCT.
        let k = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let wparam = wparam.0 as u32;
        forward(hooks::keyboard(wparam, k.vkCode, k.dwExtraInfo, now()));
        if let Ok(mut key) = VOICE_KEY.lock()
            && key.feed(wparam, k.vkCode, k.dwExtraInfo)
        {
            HOTKEYS.fetch_add(1, Ordering::SeqCst);
        }
    }
    // SAFETY: always pass the event on; the monitor never swallows input.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn mouse(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points to an MSLLHOOKSTRUCT.
        let m = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        forward(hooks::mouse(wparam.0 as u32, m.dwExtraInfo, now()));
    }
    // SAFETY: as above.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

pub struct Monitor {
    rx: Receiver<UserEvent>,
    thread: u32,
    join: Option<std::thread::JoinHandle<()>>,
}

impl Monitor {
    /// Install both hooks. One monitor per process.
    pub fn start() -> Result<Monitor, String> {
        let (tx, rx) = channel();
        let sink = SINK.get_or_init(|| Mutex::new(None));
        *sink.lock().map_err(|_| "monitor: poisoned")? = Some(tx);
        LOST.store(false, Ordering::SeqCst);
        if let Ok(mut key) = VOICE_KEY.lock() {
            key.reset();
        }
        now();
        let (ready_tx, ready_rx) = channel::<Result<u32, String>>();
        let handle = std::thread::Builder::new()
            .name("freefall-input-monitor".into())
            .spawn(move || {
                // SAFETY: hooks are installed and removed on this thread, which
                // runs the message loop they need.
                unsafe {
                    let module = GetModuleHandleW(None).ok().map(|m| HINSTANCE(m.0));
                    let kb = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard), module, 0);
                    let ms = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse), module, 0);
                    let (kb, ms) = match (kb, ms) {
                        (Ok(kb), Ok(ms)) => (kb, ms),
                        (kb, ms) => {
                            if let Ok(h) = kb {
                                let _ = UnhookWindowsHookEx(h);
                            }
                            if let Ok(h) = ms {
                                let _ = UnhookWindowsHookEx(h);
                            }
                            let _ = ready_tx.send(Err("monitor: cannot install the low-level hooks".into()));
                            return;
                        }
                    };
                    // Create this thread's message queue before saying it is
                    // ready, so a quick Drop can never post WM_QUIT before the
                    // queue exists (PostThreadMessageW would fail and the hook
                    // thread would never end).
                    let mut msg = MSG::default();
                    let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                    let _ = ready_tx.send(Ok(GetCurrentThreadId()));
                    loop {
                        match hooks::pumped(GetMessageW(&mut msg, None, 0, 0).0) {
                            Pumped::Message => {
                                let _ = TranslateMessage(&msg);
                                DispatchMessageW(&msg);
                            }
                            Pumped::Quit => break,
                            Pumped::Failed => {
                                // Never spin on -1: end the loop and stop the session.
                                LOST.store(true, Ordering::SeqCst);
                                break;
                            }
                        }
                    }
                    let _ = UnhookWindowsHookEx(kb);
                    let _ = UnhookWindowsHookEx(ms);
                }
            })
            .map_err(|e| format!("monitor: {e}"))?;
        let thread = ready_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "monitor: hook thread did not start")??;
        Ok(Monitor {
            rx,
            thread,
            join: Some(handle),
        })
    }

    /// Everything the user did since the last call. If the hook thread died,
    /// Esc twice can no longer be seen: report it as pressed (fail-safe).
    pub fn drain(&self) -> Vec<UserEvent> {
        let mut events: Vec<UserEvent> = self.rx.try_iter().collect();
        if LOST.swap(false, Ordering::SeqCst) {
            events.extend(hooks::hooks_lost(now()));
        }
        events
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        if let Some(sink) = SINK.get()
            && let Ok(mut g) = sink.lock()
        {
            *g = None;
        }
        // SAFETY: ends the hook thread's message loop; it unhooks itself.
        unsafe {
            let _ = PostThreadMessageW(self.thread, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        // Wait for the hooks to come off before the session goes away.
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use freefall_client_core::safety::{Decision, InputArbiter, UserEventKind};
    use windows::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows::Win32::System::Threading::{GetExitCodeThread, OpenThread, THREAD_QUERY_INFORMATION};

    /// Whether thread `tid` still runs (exit code STILL_ACTIVE); a thread that
    /// is gone (no thread to open any more) does not.
    fn thread_active(tid: u32) -> bool {
        // SAFETY: a query-only handle to another thread, closed before return.
        unsafe {
            let Ok(handle) = OpenThread(THREAD_QUERY_INFORMATION, false, tid) else {
                return false;
            };
            let mut code = 0u32;
            let ok = GetExitCodeThread(handle, &mut code).is_ok();
            let _ = CloseHandle(handle);
            ok && code == STILL_ACTIVE.0 as u32
        }
    }

    /// The monitor's state (hooks, SINK, LOST, USER_INPUT, CLOCK) is one per
    /// process, so all of it is checked in this one test: a monitor dropped at
    /// once never hangs (its message queue exists before start returns); Drop
    /// takes the hooks off and joins the thread; a failed hook thread returns
    /// Esc twice once, makes typing stop (u64::MAX) and a new monitor clears
    /// the lost state.
    fn desktop() -> bool {
        if std::env::var("FREEFALL_WINDOWS_E2E").as_deref() != Ok("1") {
            eprintln!("skipped: set FREEFALL_WINDOWS_E2E=1 on a Windows desktop you can give to the test");
            return false;
        }
        true
    }

    #[test]
    fn monitor_threads_end_on_drop_and_a_lost_hook_stops_once() {
        if !desktop() {
            return;
        }
        // Dropped the moment it is made, many times: the hook thread's message
        // queue exists before `start` returns, so WM_QUIT is never posted into
        // the void and Drop never hangs in join.
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for _ in 0..20 {
                let monitor = Monitor::start().unwrap();
                drop(monitor);
            }
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_secs(30))
            .expect("a monitor dropped at once hung in join");

        let monitor = Monitor::start().unwrap();
        let tid = monitor.thread;
        assert!(thread_active(tid), "the hook thread runs");
        // The hook thread failed (GetMessageW error): typing stops and Esc
        // twice is reported, once, as the session's stop.
        LOST.store(true, Ordering::SeqCst);
        assert_eq!(user_input_count(), u64::MAX);
        let events = monitor.drain();
        let escapes = events
            .iter()
            .filter(|e| e.kind == UserEventKind::KeyDown { escape: true })
            .count();
        assert_eq!(escapes, 2, "Esc twice is reported: {events:?}");
        let mut arbiter = InputArbiter::new();
        let decisions: Vec<Decision> = events.into_iter().map(|e| arbiter.observe(e, true)).collect();
        assert!(decisions.contains(&Decision::KillAll), "{decisions:?}");
        let again = monitor.drain();
        assert!(
            !again.iter().any(|e| e.kind == UserEventKind::KeyDown { escape: true }),
            "the lost hook is reported once: {again:?}"
        );
        assert_ne!(user_input_count(), u64::MAX, "the count is back after the report");
        // Drop takes the hooks off and joins the hook thread.
        drop(monitor);
        let deadline = Instant::now() + Duration::from_secs(30);
        while thread_active(tid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!thread_active(tid), "the hook thread still runs after Drop");
        // A new monitor clears the lost state.
        LOST.store(true, Ordering::SeqCst);
        let fresh = Monitor::start().unwrap();
        assert_ne!(user_input_count(), u64::MAX, "start clears the lost state");
        drop(fresh);
    }
}
