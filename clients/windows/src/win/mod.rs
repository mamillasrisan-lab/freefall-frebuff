//! The real Windows backends. Compiled on Windows only; every decision they
//! make lives in the OS-neutral modules next to this one, tested on any OS.

pub mod ax;
pub mod capture;
pub mod indicator;
pub mod input;
pub mod jpeg;
pub mod monitor;
pub mod probe;
pub mod voice;

use freefall_client_core::backend::Backends;
use freefall_client_core::privacy::TargetBinding;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoIncrementMTAUsage, CoInitializeEx,
};
use windows::Win32::UI::Accessibility::{CUIAutomation, CUIAutomation8, IUIAutomation, IUIAutomation2};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::core::Interface;

use crate::winlist;

/// UIA connection and transaction timeout for this client's own calls: a hung
/// target app must not hold a read or a press for UIA's default 20 s.
const UIA_TIMEOUT_MS: u32 = 2_000;

/// The client's UI Automation object: CUIAutomation8, or CUIAutomation on a
/// system without it, with the short timeouts above.
pub fn uia_client() -> windows::core::Result<IUIAutomation> {
    // SAFETY: COM (MTA) is initialized by win::init.
    let uia: IUIAutomation = unsafe {
        CoCreateInstance::<_, IUIAutomation>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
            .or_else(|_| CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER))
    }?;
    if let Ok(uia2) = uia.cast::<IUIAutomation2>() {
        // SAFETY: plain setters on this client's own UIA object.
        unsafe {
            let _ = uia2.SetConnectionTimeout(UIA_TIMEOUT_MS);
            let _ = uia2.SetTransactionTimeout(UIA_TIMEOUT_MS);
        }
    }
    Ok(uia)
}

/// Once per process, on the thread that runs the session: per-monitor DPI
/// awareness (every coordinate is a physical pixel) and a COM apartment.
pub fn init() -> Result<(), String> {
    // SAFETY: process-wide settings, called before any window or COM object.
    unsafe {
        // Fails when already set (by a manifest): fine either way.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        if hr.is_err() {
            return Err(format!("COM: {}", windows::core::Error::from(hr)));
        }
        // The apartment must outlive this thread. windows-rs keeps the WinRT
        // factories it has used for the whole process, and the apartment
        // ends with the last thread that initialized it: the next thread to
        // call through one of them then crashes (an access violation in the
        // second end-to-end test, each on a thread of its own). A usage count
        // that is never given back keeps the apartment for the process.
        let _ = CoIncrementMTAUsage();
    }
    Ok(())
}

/// The app instance for `--private NAME`: the process of the topmost visible
/// window whose executable is NAME.exe (a Store app's through its frame).
/// When none matches, the error lists the windows that were considered.
pub fn find_target(name: &str) -> Result<TargetBinding, String> {
    winlist::find_target_in(
        &probe::raw_windows(),
        name,
        &probe::memo_start_time(),
        &probe::image_path,
        &probe::title,
    )
}

/// Capture, UI Automation, input and the process probe. `target` is the
/// bound instance in Private mode; None for full screen.
pub fn backends(target: Option<TargetBinding>, background: bool) -> Result<Backends, String> {
    Ok(Backends {
        capture: Box::new(capture::WinCapture::new(target)?),
        ax: Box::new(ax::WinAx::new(background)?),
        input: Box::new(input::WinInput::default()),
        probe: Box::new(probe::WinProbe),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The client's own UIA object carries the short timeouts: a hung target
    /// app must not hold a read or a press for UIA's default 20 s.
    #[test]
    fn the_uia_client_uses_short_connection_and_transaction_timeouts() {
        init().unwrap();
        let uia = uia_client().unwrap();
        let uia2: IUIAutomation2 = uia.cast().expect("IUIAutomation2");
        // SAFETY: plain getters on this client's own UIA object.
        unsafe {
            assert_eq!(uia2.ConnectionTimeout().unwrap(), UIA_TIMEOUT_MS);
            assert_eq!(uia2.TransactionTimeout().unwrap(), UIA_TIMEOUT_MS);
        }
    }
}
