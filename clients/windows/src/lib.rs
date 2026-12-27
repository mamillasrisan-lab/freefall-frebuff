//! Freefall client for Windows.
//!
//! The session, protocol, safety and privacy rules come from
//! `freefall-client-core`. This crate adds the Windows backends:
//!
//! - capture: Windows.Graphics.Capture. Full screen (the default): one
//!   monitor item. Private mode (opt-in): one item per top-level window of
//!   the bound process (pid plus creation time), composited on black; no
//!   window, no frame ([`frame`], [`winlist`], `win::capture`).
//! - accessibility: UI Automation, one cache request on the target's own
//!   windows; password fields are never read, only listed by role and frame
//!   and focused by element ([`uia`], `win::ax`).
//! - input: UIA patterns (Invoke, Toggle, Select, Value, SetFocus) for
//!   element lines and posted window messages for raw lines in background
//!   mode, never moving the pointer ([`background`]); SendInput tagged with
//!   EVENT_TAG only in drive mode, refused while a modifier is held ([`keys`]).
//! - user monitor: low-level keyboard and mouse hooks; Esc twice stops
//!   everything, user input takes over, Ctrl+Alt+Space toggles voice
//!   listening ([`hooks`], `win::monitor`).
//! - offline voice mode (`--voice`): cpal microphone, Vosk speech-to-text
//!   (model downloaded once with a size and SHA-256 check), Windows SAPI
//!   speech, and a small listening/speaking indicator ([`voice`],
//!   `win::voice`, `win::indicator`). No cloud service and no API key.
//!
//! Everything that decides something is OS-neutral and tested on any OS.
//! The `win` module only calls the Windows APIs and is compiled on Windows
//! (checked from a Mac with `make check-windows`).

pub mod background;
pub mod brain;
pub mod frame;
pub mod hooks;
pub mod keys;
pub mod uia;
pub mod voice;
pub mod winlist;

#[cfg(windows)]
pub mod win;

use std::path::Path;
use std::time::Duration;

use freefall_client_core::consent::Gate;
use freefall_client_core::disclosure;
use freefall_client_core::fakes;
use freefall_client_core::owner;
#[cfg(windows)]
use freefall_client_core::protocol::Mode;
use freefall_client_core::runner::{self, Args, FAKE_TARGET, RunHooks};
use freefall_client_core::session::{Client, ClientConfig, UserMonitor};
use freefall_client_core::transport::{Transport, WsTransport};

pub const CLIENT_NAME: &str = concat!(
    "freefall-windows/",
    env!("CARGO_PKG_VERSION_MAJOR"),
    ".",
    env!("CARGO_PKG_VERSION_MINOR")
);

/// Shown before the first frame: what is shared, with whom, and how to stop.
pub fn disclosure(a: &Args) -> String {
    let what = match &a.private {
        Some(name) => format!("only the windows of {name} (Private mode)"),
        None => "your full screen (display 1)".into(),
    };
    format!(
        "Freefall is sharing {what} with the brain at {} until this run ends. \
         Windows draws a yellow border around what is shared. Press Esc twice to stop everything. \
         Esc twice may not reach Freefall while a window running as administrator has focus; \
         click another window first, or close this terminal to stop.",
        a.brain
    )
}

/// The voice run's disclosure: screen sharing plus the microphone and the
/// local speech parts.
pub fn voice_disclosure(a: &Args) -> String {
    format!(
        "{} Freefall also listens to your microphone while voice mode is on and sends each utterance \
         to the brain when you stop speaking. Speech-to-text (Vosk) and speech (Windows SAPI) stay on \
         this computer and need no API key. If the small English Vosk model is not cached yet, the \
         first voice run downloads it (about 41 MB) from alphacephei.com after a size and SHA-256 \
         check. Press Ctrl+Alt+Space to pause or resume listening.",
        disclosure(a)
    )
}

/// The Windows client's own flag, after the shared ones in `--help`.
pub const VOICE_USAGE: &str = "       [--voice]         live offline voice mode: the microphone stops on silence, Vosk \
transcribes locally, the brain answers, Windows SAPI speaks it; Ctrl+Alt+Space pauses or resumes, Esc twice stops\n\
With --voice, the first real run downloads the small English Vosk model (about 41 MB) once, after a size and \
SHA-256 check. --voice cannot be combined with --text. With --fake it uses a fake microphone, transcriber, \
speaker and indicator; FREEFALL_VOICE_SCRIPT names a file with one scripted utterance per line.";

/// Take the Windows client's own flags (`--voice`) out of the arguments and
/// parse the rest with the shared parser. `--voice` with `--text` is refused.
pub fn parse_cli(args: &[String]) -> Result<(Args, bool), String> {
    let mut voice = false;
    let mut rest = Vec::with_capacity(args.len());
    for arg in args {
        if arg == "--voice" {
            voice = true;
        } else {
            rest.push(arg.clone());
        }
    }
    let a = runner::parse_args(&rest)?;
    if voice && a.text.is_some() {
        return Err("--voice cannot be used with --text: the voice loop listens on the microphone".into());
    }
    Ok((a, voice))
}

/// The binary: `--fake` runs the fake backends on any OS; otherwise the real
/// Windows backends (Windows only).
pub fn main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (a, voice) = match parse_cli(&args) {
        Ok(parsed) => parsed,
        Err(message) => {
            if message == runner::USAGE {
                println!("{message}\n{VOICE_USAGE}");
                return 0;
            }
            eprintln!("{message}");
            return 2;
        }
    };
    let print = |line: String| println!("{line}");
    let result = if voice {
        if a.fake {
            run_voice_fake(&a, print)
        } else {
            run_real_voice(&a, print)
        }
    } else if a.fake {
        // --fake never starts a brain: it is the Start menu entry's check
        // for one that already answers.
        let backends = fakes::backends(a.private.as_ref().map(|_| FAKE_TARGET)).0;
        runner::run_with_output(CLIENT_NAME, &a, backends, RunHooks::fake(), print).map_err(explain)
    } else {
        run_real(&a, print)
    };
    runner::exit_code(result)
}

/// Start the bundled brain when none listens (public #1213), then run. A
/// brain this launch started proves its token; if it died, its own output
/// says why.
fn with_bundled_brain(a: &Args, run: impl FnOnce(&Args, Option<String>) -> Result<(), String>) -> Result<(), String> {
    let exe = std::env::current_exe().unwrap_or_default();
    let ensured = brain::ensure(&a.brain, &exe, brain::START_WAIT)?;
    let mut started = ensured.started;
    if let Some(b) = &started {
        for note in b.notes() {
            eprintln!("brain: {note}");
        }
    }
    // The brain may listen on the next free port (another program held the asked one).
    let a = &Args {
        brain: ensured.url,
        ..a.clone()
    };
    let result = run(a, ensured.owner_token);
    match &mut started {
        // The brain this run started: if it died, its own output says why.
        Some(b) => result.map_err(|e| match b.exited() {
            Some(why) => format!("{e}\n{why}"),
            None => e,
        }),
        None => result.map_err(explain),
    }
}

/// A real run, with the bundled brain started first when none listens.
fn run_real(a: &Args, print: impl FnMut(String)) -> Result<(), String> {
    with_bundled_brain(a, move |a, owner_token| {
        // A run without --text only checks the connection: no capture backend,
        // no input hooks; the fake ones stand in and no frame is sent. It still
        // proves the token of the brain this run started.
        if a.text.is_none() {
            let backends = fakes::backends(None).0;
            let hooks = RunHooks {
                owner_token,
                ..RunHooks::fake()
            };
            runner::run_with_output(CLIENT_NAME, a, backends, hooks, print)
        } else {
            real(a, owner_token, print)
        }
    })
}

/// A real voice run: the bundled brain first when none listens, then the
/// real microphone, Vosk and SAPI.
fn run_real_voice(a: &Args, print: impl FnMut(String)) -> Result<(), String> {
    with_bundled_brain(a, move |a, owner_token| real_voice(a, owner_token, print))
}

/// "cannot reach the brain" alone does not say what to do: add how to start
/// one. Only for a brain this run did not start.
pub fn explain(error: String) -> String {
    if error.starts_with("cannot reach the brain:") {
        format!("{error}\n{}", brain::START_HINT)
    } else {
        error
    }
}

/// How to set the model key the brain is missing (same text as the core
/// runner, whose helper is private).
#[cfg(any(windows, test))]
fn missing_key_fix(env: &str, platform: Option<&str>) -> String {
    let plain = !env.is_empty() && env.len() <= 128 && env.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    let name = if plain { env } else { "the model API key" };
    if platform == Some("windows") || !plain {
        format!(
            "Missing model key. Set {name} in your user environment variables, then restart the brain and Freefall."
        )
    } else {
        format!(
            "Missing model key. Run export {name}=<your key>, then restart the brain and Freefall from that terminal."
        )
    }
}

/// The scripted utterances for `--fake --voice`: `FREEFALL_VOICE_SCRIPT` (a
/// file, one non-empty line per utterance), or one default line.
fn fake_voice_lines() -> Result<Vec<String>, String> {
    match std::env::var_os("FREEFALL_VOICE_SCRIPT").filter(|v| !v.is_empty()) {
        Some(path) => {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("FREEFALL_VOICE_SCRIPT ({}): {e}", Path::new(&path).display()))?;
            let lines = voice::parse_voice_script(&text);
            if lines.is_empty() {
                return Err("FREEFALL_VOICE_SCRIPT has no non-empty line".into());
            }
            Ok(lines)
        }
        None => Ok(vec![voice::DEFAULT_FAKE_SCRIPT.to_string()]),
    }
}

/// Print what a voice run leaves behind, as the core runner does: command
/// results, `say:` lines, the stop line, released input, refusal hints and
/// the session log.
fn finish_voice<T: Transport>(
    c: &mut Client<T>,
    print: &mut dyn FnMut(String),
    outcome: Result<(), String>,
) -> Result<(), String> {
    let released = c.release_input();
    for r in &c.results {
        print(format!(
            "{} ok={} {}",
            r.cmd_id,
            r.ok,
            r.error.as_deref().unwrap_or_default()
        ));
    }
    for s in &c.said {
        print(format!("say: {s}"));
    }
    if c.stopped() {
        print("stopped: Esc pressed twice".into());
    }
    if !released.is_empty() {
        print(format!("released: {}", released.join(", ")));
    }
    for hint in c.refusal_hints() {
        print(hint);
    }
    for line in runner::log_lines("log", c.log.drain(..)) {
        print(line);
    }
    outcome
}

/// `--fake --voice`: fake screen backends and fake voice parts (microphone,
/// transcriber, speaker, indicator) against the real brain connection. On
/// Windows the real keyboard hook still runs, so Esc twice and
/// Ctrl+Alt+Space work as in a real run; on other OSes a timer stops it.
fn run_voice_fake(a: &Args, mut print: impl FnMut(String)) -> Result<(), String> {
    let lines = fake_voice_lines()?;
    let (backends, _handles) = fakes::backends(a.private.as_ref().map(|_| FAKE_TARGET));
    let mut cfg = ClientConfig::new(CLIENT_NAME);
    cfg.owner_token = owner::from_env(&a.brain);
    let verified = cfg.owner_token.is_some();
    cfg.mode = a.mode;
    cfg.hide_password_managers = !a.show_password_managers;
    if let Some(name) = &a.private {
        cfg.scope = freefall_client_core::privacy::CaptureScope::Private {
            display: 1,
            binding: FAKE_TARGET,
            name: name.clone(),
        };
    }
    let t = WsTransport::connect(&a.brain, Duration::from_secs(5))?;
    let mut c = Client::new(cfg, t, backends);
    #[cfg(windows)]
    let monitor = win::monitor::Monitor::start()?;
    #[cfg(windows)]
    let user_events: UserMonitor = Box::new(move || monitor.drain());
    #[cfg(not(windows))]
    let user_events: UserMonitor = fake_esc_after(lines.len());
    c.set_user_monitor(user_events);
    #[cfg(windows)]
    let mut last_hotkey = win::monitor::hotkey_count();
    let mut hotkey = move || -> bool {
        #[cfg(windows)]
        {
            let now = win::monitor::hotkey_count();
            let toggled = now.wrapping_sub(last_hotkey) % 2 == 1;
            last_hotkey = now;
            toggled
        }
        #[cfg(not(windows))]
        {
            false
        }
    };
    let created = c.start(Duration::from_secs(5))?;
    print(format!("session {} with {}", created.session, created.brain));
    if verified {
        print("brain verified: it is the brain this launch started".into());
    } else {
        print(format!("{} at {}", runner::NOT_VERIFIED, a.brain));
    }
    print(disclosure::line(&created, &disclosure::env_base_url));
    print("voice: fake microphone, transcriber and speaker; nothing is recorded or played".into());
    let mut mic = voice::FakeMic::scripted(&lines).with_pace(Duration::from_millis(20));
    let mut asr = voice::FakeAsr::new(&lines);
    let mut speaker = voice::FakeSpeaker::new(Duration::from_millis(150));
    let mut indicator = voice::FakeIndicator::default();
    let outcome = voice::run(
        &mut c,
        voice::VoiceParts {
            mic: &mut mic,
            asr: &mut asr,
            speaker: &mut speaker,
            indicator: &mut indicator,
            hotkey: &mut hotkey,
            output: &mut print,
            task_budget: Duration::from_secs(a.seconds),
        },
    );
    finish_voice(&mut c, &mut print, outcome)
}

/// On OSes without the Windows hook a fake run has no keyboard: press Esc
/// twice from a timer once the scripted utterances have had time to run.
#[cfg(not(windows))]
fn fake_esc_after(utterances: usize) -> UserMonitor {
    use freefall_client_core::safety::{UserEvent, UserEventKind};
    use std::sync::mpsc::{Receiver, channel};
    let (tx, rx): (_, Receiver<UserEvent>) = channel();
    let wait = Duration::from_secs(2 + 3 * utterances as u64);
    std::thread::spawn(move || {
        std::thread::sleep(wait);
        let _ = tx.send(UserEvent {
            kind: UserEventKind::KeyDown { escape: true },
            tag: 0,
            t: 1.0,
        });
        let _ = tx.send(UserEvent {
            kind: UserEventKind::KeyDown { escape: true },
            tag: 0,
            t: 1.05,
        });
    });
    Box::new(move || rx.try_iter().collect())
}

#[cfg(windows)]
pub fn real(a: &Args, owner_token: Option<String>, output: impl FnMut(String)) -> Result<(), String> {
    win::init()?;
    let target = a.private.as_deref().map(win::find_target).transpose()?;
    let backends = win::backends(target, a.mode == Mode::Background)?;
    let monitor = win::monitor::Monitor::start()?;
    let hooks = RunHooks {
        // Unused without --private (full screen binds nothing).
        target: target.unwrap_or(FAKE_TARGET),
        // The session owns the monitor; the hooks come off when it ends.
        user_events: Box::new(move || monitor.drain()),
        // What is shared, printed once the user said yes.
        consent: Some(Gate::terminal(a.yes).sharing(disclosure(a))),
        owner_token,
    };
    runner::run_with_output(CLIENT_NAME, a, backends, hooks, output)
}

#[cfg(not(windows))]
fn real(a: &Args, owner_token: Option<String>, _: impl FnMut(String)) -> Result<(), String> {
    let _ = RunHooks {
        target: FAKE_TARGET,
        user_events: Box::new(Vec::new),
        consent: Some(Gate::terminal(a.yes)),
        owner_token,
    };
    Err("the real Windows backends run on Windows only; use --fake here".into())
}

/// The display showing most of the bound app's top windows (same choice as
/// the core runner's private-mode startup).
#[cfg(windows)]
fn target_display(
    target: freefall_client_core::privacy::TargetBinding,
    displays: &[freefall_client_core::protocol::DisplayInfo],
    windows: &[freefall_client_core::privacy::WindowInfo],
) -> Option<u32> {
    let mut best = None;
    let mut best_area = 0.0;
    for w in windows.iter().filter(|w| w.owner == target && w.on_screen) {
        let [wx, wy, ww, wh] = w.rect;
        for d in displays {
            let [dx, dy] = d.origin;
            let x0 = wx.max(dx);
            let y0 = wy.max(dy);
            let x1 = (wx + ww).min(dx + d.width_pt);
            let y1 = (wy + wh).min(dy + d.height_pt);
            let area = (x1 - x0).max(0.0) * (y1 - y0).max(0.0);
            if area > 0.0 && area > best_area {
                best_area = area;
                best = Some(d.id);
            }
        }
    }
    best
}

#[cfg(windows)]
fn real_voice(a: &Args, owner_token: Option<String>, mut print: impl FnMut(String)) -> Result<(), String> {
    const KEEP_ALIVE_READ: Duration = Duration::from_millis(100);
    win::init()?;
    let target = a.private.as_deref().map(win::find_target).transpose()?;
    let backends = win::backends(target, a.mode == Mode::Background)?;
    let monitor = win::monitor::Monitor::start()?;
    let mut cfg = ClientConfig::new(CLIENT_NAME);
    cfg.owner_token = owner_token.or_else(|| owner::from_env(&a.brain));
    let verified = cfg.owner_token.is_some();
    cfg.mode = a.mode;
    cfg.hide_password_managers = !a.show_password_managers;
    if let Some(name) = &a.private {
        let bound = target.ok_or_else(|| format!("no visible window of {name:?} on any display"))?;
        let displays = backends.capture.displays();
        let display = match displays.as_slice() {
            [] => return Err("no display".into()),
            [only] => only.id,
            _ => target_display(bound, &displays, &backends.capture.windows())
                .ok_or_else(|| format!("no visible window of {name:?} on any display"))?,
        };
        cfg.scope = freefall_client_core::privacy::CaptureScope::Private {
            display,
            binding: bound,
            name: name.clone(),
        };
    }
    let t = WsTransport::connect(&a.brain, Duration::from_secs(5))?;
    let mut c = Client::new(cfg, t, backends);
    let mut last_hotkey = win::monitor::hotkey_count();
    c.set_user_monitor(Box::new(move || monitor.drain()));
    let created = c.start(Duration::from_secs(5))?;
    print(format!("session {} with {}", created.session, created.brain));
    if verified {
        print("brain verified: it is the brain this launch started".into());
    } else {
        print(format!("{} at {}", runner::NOT_VERIFIED, a.brain));
    }
    print(disclosure::line(&created, &disclosure::env_base_url));
    if let Some(env) = created.missing_key_env.as_deref() {
        print(missing_key_fix(env, c.cfg.platform.as_deref()));
    }
    // Ask for consent first. Nothing is recorded or played before the user
    // says yes. The model may download on first use (announced before it
    // starts) and loading Vosk takes a moment: after consent, keep reading the
    // brain socket while that happens so the brain's keepalive pings are
    // answered and the session stays open.
    let mut gate = Gate::terminal(a.yes).sharing(voice_disclosure(a));
    let mut recipients = disclosure::recipients(&created, &disclosure::env_base_url);
    recipients.extend(disclosure::brain_recipient(&a.brain));
    gate.check(&recipients, &mut print, &mut || c.keep_alive(KEEP_ALIVE_READ))?;
    let mut asr = {
        let mut keep_alive = || c.keep_alive(Duration::ZERO);
        win::voice::open_asr(&mut print, &mut keep_alive)?
    };
    // Real microphone, SAPI voice and the indicator only after consent.
    let mut mic = win::voice::CpalMic::new()?;
    let mut speaker = win::voice::SapiSpeaker::new()?;
    let mut indicator = win::indicator::Indicator::start()?;
    let mut hotkey = move || {
        let now = win::monitor::hotkey_count();
        let toggled = now.wrapping_sub(last_hotkey) % 2 == 1;
        last_hotkey = now;
        toggled
    };
    let outcome = voice::run(
        &mut c,
        voice::VoiceParts {
            mic: &mut mic,
            asr: &mut asr,
            speaker: &mut speaker,
            indicator: &mut indicator,
            hotkey: &mut hotkey,
            output: &mut print,
            task_budget: Duration::from_secs(a.seconds),
        },
    );
    finish_voice(&mut c, &mut print, outcome)
}

#[cfg(not(windows))]
fn real_voice(a: &Args, owner_token: Option<String>, _: impl FnMut(String)) -> Result<(), String> {
    let _ = (a, owner_token);
    Err("voice mode with real audio runs on Windows only; use --fake here".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_name_reports_the_package_release() {
        let release = CLIENT_NAME.strip_prefix("freefall-windows/").unwrap();
        assert!(release.split('.').eq(env!("CARGO_PKG_VERSION").split('.').take(2)));
    }

    #[test]
    fn the_disclosure_names_what_is_shared() {
        let full = runner::parse_args(&["--fake".to_string()]).unwrap();
        assert!(disclosure(&full).contains("full screen"));
        assert!(disclosure(&full).contains("Esc twice"));
        assert!(
            disclosure(&full).contains("running as administrator has focus"),
            "the hooks' known gap is said"
        );
        let private = runner::parse_args(&["--private".to_string(), "notepad".to_string()]).unwrap();
        assert!(disclosure(&private).contains("only the windows of notepad"));
        let voice = voice_disclosure(&full);
        assert!(voice.contains("microphone"), "{voice}");
        assert!(voice.contains("stay on this computer"), "{voice}");
        assert!(voice.contains("Ctrl+Alt+Space"), "{voice}");
        assert!(voice.contains("Esc twice"), "{voice}");
    }

    #[test]
    fn voice_flag_is_taken_out_before_the_shared_parser() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let (a, voice) = parse_cli(&args(&["--fake", "--voice", "--seconds", "12"])).unwrap();
        assert!(voice);
        assert!(a.fake);
        assert_eq!(a.seconds, 12);
        let (a, voice) = parse_cli(&args(&["--fake"])).unwrap();
        assert!(!voice);
        assert!(a.fake);
        let err = parse_cli(&args(&["--voice", "--text", "hello"])).unwrap_err();
        assert!(err.contains("--voice cannot be used with --text"), "{err}");
        assert_eq!(parse_cli(&args(&["--voice", "--help"])).unwrap_err(), runner::USAGE);
        assert!(parse_cli(&args(&["--voice", "--mode", "drive"])).is_err());
        assert!(VOICE_USAGE.contains("--voice"));
        assert!(VOICE_USAGE.contains("Ctrl+Alt+Space"));
    }

    #[test]
    fn a_refused_brain_says_how_to_start_one() {
        let refused = "cannot reach the brain: connection refused (os error 10061)".to_string();
        let explained = explain(refused.clone());
        assert!(explained.starts_with(&refused));
        assert!(explained.contains("freefall-brain.cmd"), "{explained}");
        assert!(explained.contains("--port"), "{explained}");
        let other = "handshake failed: bad response".to_string();
        assert_eq!(explain(other.clone()), other);
    }

    #[test]
    fn real_backends_say_where_they_run() {
        #[cfg(not(windows))]
        {
            assert!(
                real(&runner::parse_args(&[]).unwrap(), None, |_| {})
                    .unwrap_err()
                    .contains("Windows only")
            );
            assert!(
                real_voice(&runner::parse_args(&[]).unwrap(), None, |_| {})
                    .unwrap_err()
                    .contains("Windows only")
            );
        }
    }

    #[test]
    fn the_missing_key_hint_names_windows_steps() {
        let hint = missing_key_fix("OPENAI_API_KEY", Some("windows"));
        assert!(hint.contains("OPENAI_API_KEY"), "{hint}");
        assert!(hint.contains("user environment variables"), "{hint}");
        let odd = missing_key_fix("bad name!", Some("windows"));
        assert!(odd.contains("the model API key"));
        assert!(!odd.contains("bad name!"));
    }
}
