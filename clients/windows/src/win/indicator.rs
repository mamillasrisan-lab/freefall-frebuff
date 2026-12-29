//! The small voice indicator: a top-most, no-activate tool window on its own
//! UI thread, bottom-right of the primary screen. It shows "Listening..." or
//! "Speaking..." while voice mode runs and is hidden otherwise. It is kept out
//! of screen capture (`WDA_EXCLUDEFROMCAPTURE`, best effort) so the indicator
//! never appears in a frame sent to the brain.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::channel;
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DEFAULT_GUI_FONT, DT_CENTER, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DrawTextW,
    EndPaint, FillRect, GetStockObject, InvalidateRect, PAINTSTRUCT, SelectObject, SetBkMode, SetTextColor,
    TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW, GetSystemMetrics,
    HWND_TOPMOST, MSG, PostMessageW, PostQuitMessage, RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetWindowDisplayAffinity, SetWindowPos, ShowWindow, TranslateMessage,
    WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_CLOSE, WM_DESTROY, WM_PAINT, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::w;

use crate::hooks::{self, Pumped};
use crate::voice::{self, IndicatorState};

/// Posted to the indicator window with the new state in wparam.
const WM_VOICE_STATE: u32 = WM_APP + 0x51;
const WIDTH: i32 = 340;
const HEIGHT: i32 = 36;
/// 0 hidden, 1 listening, 2 speaking (read by WM_PAINT).
static STATE: AtomicU8 = AtomicU8::new(0);

fn state_number(state: IndicatorState) -> u8 {
    match state {
        IndicatorState::Hidden => 0,
        IndicatorState::Listening => 1,
        IndicatorState::Speaking => 2,
    }
}

fn state_from_number(n: u8) -> IndicatorState {
    match n {
        1 => IndicatorState::Listening,
        2 => IndicatorState::Speaking,
        _ => IndicatorState::Hidden,
    }
}

/// Background colour (COLORREF is 0x00BBGGRR).
fn background(state: IndicatorState) -> COLORREF {
    match state {
        IndicatorState::Speaking => COLORREF(0x0010_3EAA), // warm orange
        _ => COLORREF(0x008C_4418),                        // deep blue
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_VOICE_STATE => {
            let n = state_number(state_from_number(wparam.0 as u8));
            STATE.store(n, Ordering::SeqCst);
            // SAFETY: our own indicator window, created on this thread.
            unsafe {
                if n == 0 {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                } else {
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                    let _ = InvalidateRect(Some(hwnd), None, true);
                }
            }
            LRESULT(0)
        }
        WM_PAINT => {
            // SAFETY: standard paint of our own window; GDI objects are freed here.
            unsafe {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let state = state_from_number(STATE.load(Ordering::SeqCst));
                let mut rect = RECT::default();
                let _ = GetClientRect(hwnd, &mut rect);
                let brush = CreateSolidBrush(background(state));
                FillRect(hdc, &rect, brush);
                let _ = windows::Win32::Graphics::Gdi::DeleteObject(brush.into());
                let _ = SetBkMode(hdc, TRANSPARENT);
                SetTextColor(hdc, COLORREF(0x00FF_FFFF));
                let font = GetStockObject(DEFAULT_GUI_FONT);
                let old = SelectObject(hdc, font);
                let mut text: Vec<u16> = voice::indicator_text(state).encode_utf16().collect();
                if !text.is_empty() {
                    DrawTextW(
                        hdc,
                        &mut text,
                        &mut rect,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                    );
                }
                SelectObject(hdc, old);
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: closes our own window; WM_DESTROY ends the message loop.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: stops this thread's message loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: default handling for every other message.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// SAFETY: called on the indicator window's own UI thread.
unsafe fn create_window() -> Result<HWND, String> {
    // SAFETY: plain Win32 window creation on this thread.
    unsafe {
        let inst = GetModuleHandleW(None).map_err(|e| format!("voice indicator: {e}"))?;
        let class = w!("FreefallVoiceIndicator");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: HINSTANCE(inst.0),
            lpszClassName: class,
            ..Default::default()
        };
        // A second indicator in the same process reuses the registered class.
        let _ = RegisterClassW(&wc);
        let screen_w = GetSystemMetrics(windows::Win32::UI::WindowsAndMessaging::SM_CXSCREEN);
        let screen_h = GetSystemMetrics(windows::Win32::UI::WindowsAndMessaging::SM_CYSCREEN);
        let x = (screen_w - WIDTH - 24).max(0);
        let y = (screen_h - HEIGHT - 96).max(0);
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class,
            w!("Freefall voice"),
            WS_POPUP,
            x,
            y,
            WIDTH,
            HEIGHT,
            None,
            None,
            Some(HINSTANCE(inst.0)),
            None,
        )
        .map_err(|e| format!("voice indicator: cannot create the indicator window: {e}"))?;
        // Best effort: never in a screenshot sent to the brain. Older Windows
        // builds do not know it; the window is small and hidden while idle.
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        Ok(hwnd)
    }
}

/// Owns the indicator window thread. Drop closes the window and joins.
pub struct Indicator {
    hwnd: isize,
    join: Option<JoinHandle<()>>,
}

impl Indicator {
    /// Create the hidden indicator window on its own UI thread.
    pub fn start() -> Result<Indicator, String> {
        let (tx, rx) = channel::<Result<isize, String>>();
        let join = std::thread::Builder::new()
            .name("freefall-voice-indicator".into())
            .spawn(move || {
                // SAFETY: message loop for the window created on this thread.
                unsafe {
                    match create_window() {
                        Ok(hwnd) => {
                            let _ = tx.send(Ok(hwnd.0 as isize));
                            let mut msg = MSG::default();
                            while hooks::pumped(GetMessageW(&mut msg, None, 0, 0).0) == Pumped::Message {
                                let _ = TranslateMessage(&msg);
                                DispatchMessageW(&msg);
                            }
                        }
                        Err(e) => {
                            let _ = tx.send(Err(e));
                        }
                    }
                }
            })
            .map_err(|e| format!("voice indicator: {e}"))?;
        let hwnd = rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "voice indicator: window thread did not start".to_string())??;
        Ok(Indicator { hwnd, join: Some(join) })
    }

    /// Ask the window thread to show a state (or hide for Hidden).
    pub fn set(&self, state: IndicatorState) {
        // SAFETY: posts to our own window; the window exists until Drop.
        unsafe {
            let _ = PostMessageW(
                Some(HWND(self.hwnd as *mut _)),
                WM_VOICE_STATE,
                WPARAM(state_number(state) as usize),
                LPARAM(0),
            );
        }
    }

    #[cfg(test)]
    fn is_visible(&self) -> bool {
        // SAFETY: plain query on our own window.
        unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(HWND(self.hwnd as *mut _)).as_bool() }
    }
}

impl voice::Indicator for Indicator {
    fn show(&mut self, state: IndicatorState) {
        self.set(state);
    }
}

impl Drop for Indicator {
    fn drop(&mut self) {
        // SAFETY: closes our own window; the thread ends on WM_DESTROY.
        unsafe {
            let _ = PostMessageW(Some(HWND(self.hwnd as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desktop() -> bool {
        if std::env::var("FREEFALL_WINDOWS_E2E").as_deref() != Ok("1") {
            eprintln!("skipped: set FREEFALL_WINDOWS_E2E=1 on a Windows desktop you can give to the test");
            return false;
        }
        true
    }

    #[test]
    fn indicator_window_shows_and_hides_without_stealing_focus() {
        if !desktop() {
            return;
        }
        let indicator = Indicator::start().unwrap();
        assert!(!indicator.is_visible(), "hidden when created");
        let wait_visible = |want: bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while indicator.is_visible() != want && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(indicator.is_visible(), want, "indicator visibility");
        };
        indicator.set(IndicatorState::Listening);
        wait_visible(true);
        indicator.set(IndicatorState::Speaking);
        std::thread::sleep(Duration::from_millis(100));
        assert!(indicator.is_visible());
        indicator.set(IndicatorState::Hidden);
        wait_visible(false);
        drop(indicator);
    }
}
