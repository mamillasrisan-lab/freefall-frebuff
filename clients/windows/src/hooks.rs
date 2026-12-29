//! Low-level keyboard and mouse hook data to the core's user events, pure.
//! The real monitor (`win::monitor`) installs WH_KEYBOARD_LL and WH_MOUSE_LL
//! on a thread of its own, never swallows an event (always CallNextHookEx),
//! and feeds these to the session: Esc twice stops everything, other user
//! input while the agent works takes over.
//!
//! The agent's own SendInput records carry `EVENT_TAG` in dwExtraInfo, so the
//! arbiter ignores them. Input injected by any other program has another tag
//! and counts as the user's, which is the safe side. Background mode posts
//! window messages that never pass through these hooks.

use freefall_client_core::safety::{UserEvent, UserEventKind};

pub const WM_KEYDOWN: u32 = 0x0100;
pub const WM_KEYUP: u32 = 0x0101;
pub const WM_SYSKEYDOWN: u32 = 0x0104;
pub const WM_SYSKEYUP: u32 = 0x0105;
pub const WM_MOUSEMOVE: u32 = 0x0200;
pub const WM_LBUTTONDOWN: u32 = 0x0201;
pub const WM_LBUTTONUP: u32 = 0x0202;
pub const WM_RBUTTONDOWN: u32 = 0x0204;
pub const WM_RBUTTONUP: u32 = 0x0205;
pub const WM_MBUTTONDOWN: u32 = 0x0207;
pub const WM_MBUTTONUP: u32 = 0x0208;
pub const WM_MOUSEWHEEL: u32 = 0x020A;
pub const WM_XBUTTONDOWN: u32 = 0x020B;
pub const WM_XBUTTONUP: u32 = 0x020C;
pub const WM_MOUSEHWHEEL: u32 = 0x020E;
pub const VK_ESCAPE: u32 = 0x1B;
pub const VK_SPACE: u32 = 0x20;
pub const VK_CONTROL: u32 = 0x11;
pub const VK_MENU: u32 = 0x12;
pub const VK_LCONTROL: u32 = 0xA2;
pub const VK_RCONTROL: u32 = 0xA3;
pub const VK_LMENU: u32 = 0xA4;
pub const VK_RMENU: u32 = 0xA5;

/// The voice mode shortcut: pause or resume listening.
pub const VOICE_SHORTCUT: &str = "Ctrl+Alt+Space";

/// Detects `Ctrl+Alt+Space` in the low-level keyboard hook, pure. One `true`
/// per press of Space while Ctrl and Alt are held; auto-repeat and the
/// agent's own tagged input never trigger it.
#[derive(Debug, Default)]
pub struct VoiceHotkey {
    ctrl: bool,
    alt: bool,
    space_down: bool,
}

impl VoiceHotkey {
    pub const fn new() -> Self {
        VoiceHotkey {
            ctrl: false,
            alt: false,
            space_down: false,
        }
    }

    pub fn reset(&mut self) {
        *self = VoiceHotkey::new();
    }

    /// Feed one keyboard hook event (wparam, virtual key, dwExtraInfo).
    pub fn feed(&mut self, wparam: u32, vk: u32, extra: usize) -> bool {
        if extra as i64 == freefall_client_core::safety::EVENT_TAG {
            return false;
        }
        let down = matches!(wparam, WM_KEYDOWN | WM_SYSKEYDOWN);
        let up = matches!(wparam, WM_KEYUP | WM_SYSKEYUP);
        if !down && !up {
            return false;
        }
        match vk {
            VK_CONTROL | VK_LCONTROL | VK_RCONTROL => self.ctrl = down,
            VK_MENU | VK_LMENU | VK_RMENU => self.alt = down,
            VK_SPACE if down => {
                if self.ctrl && self.alt && !self.space_down {
                    self.space_down = true;
                    return true;
                }
            }
            VK_SPACE => self.space_down = false,
            _ => {}
        }
        false
    }
}

/// What a GetMessageW return value means for a message loop: a message to
/// dispatch (non-zero), WM_QUIT (0), or an error (-1). Treating -1 as a
/// message, as `BOOL::as_bool` does, spins the loop forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pumped {
    Message,
    Quit,
    Failed,
}

pub fn pumped(get_message: i32) -> Pumped {
    match get_message {
        0 => Pumped::Quit,
        -1 => Pumped::Failed,
        _ => Pumped::Message,
    }
}

/// When the hook thread dies, Esc twice can no longer be seen: the session
/// stops as if the user pressed it (fail-safe), and the run ends.
pub fn hooks_lost(t: f64) -> [UserEvent; 2] {
    let esc = |t| UserEvent {
        kind: UserEventKind::KeyDown { escape: true },
        tag: 0,
        t,
    };
    [esc(t), esc(t + 0.01)]
}

/// Input that stops a typed line in drive mode: a key or button press or a
/// scroll by the user, not the agent's own tagged input. Releases and plain
/// pointer moves do not count.
pub fn counts_as_user_input(e: &UserEvent) -> bool {
    e.tag != freefall_client_core::safety::EVENT_TAG
        && matches!(
            e.kind,
            UserEventKind::KeyDown { .. } | UserEventKind::MouseDown | UserEventKind::Scroll
        )
}

/// KBDLLHOOKSTRUCT fields to an event. `extra` is dwExtraInfo.
pub fn keyboard(wparam: u32, vk: u32, extra: usize, t: f64) -> Option<UserEvent> {
    let kind = match wparam {
        WM_KEYDOWN | WM_SYSKEYDOWN => UserEventKind::KeyDown {
            escape: vk == VK_ESCAPE,
        },
        WM_KEYUP | WM_SYSKEYUP => UserEventKind::KeyUp,
        _ => return None,
    };
    Some(UserEvent {
        kind,
        tag: extra as i64,
        t,
    })
}

/// MSLLHOOKSTRUCT fields to an event. `extra` is dwExtraInfo.
pub fn mouse(wparam: u32, extra: usize, t: f64) -> Option<UserEvent> {
    let kind = match wparam {
        WM_MOUSEMOVE => UserEventKind::MouseMove,
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => UserEventKind::MouseDown,
        WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP | WM_XBUTTONUP => UserEventKind::MouseUp,
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => UserEventKind::Scroll,
        _ => return None,
    };
    Some(UserEvent {
        kind,
        tag: extra as i64,
        t,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::EXTRA_INFO;
    use freefall_client_core::safety::{Decision, InputArbiter};

    #[test]
    fn user_escape_twice_kills_and_agent_input_is_ignored() {
        let mut a = InputArbiter::new();
        let esc = |t| keyboard(WM_KEYDOWN, VK_ESCAPE, 0, t).unwrap();
        assert_eq!(a.observe(esc(0.0), true), Decision::Interrupt);
        assert_eq!(a.observe(esc(0.4), true), Decision::KillAll);
        // The agent's own Esc (tagged) never counts toward Esc twice.
        let mut a = InputArbiter::new();
        let ours = |t| keyboard(WM_KEYDOWN, VK_ESCAPE, EXTRA_INFO, t).unwrap();
        assert_eq!(a.observe(ours(0.0), true), Decision::Ignore);
        assert_eq!(a.observe(ours(0.1), true), Decision::Ignore);
        assert!(!a.kill.stopped());
    }

    #[test]
    fn a_failed_message_loop_stops_instead_of_spinning() {
        assert_eq!(pumped(1), Pumped::Message);
        assert_eq!(pumped(0), Pumped::Quit);
        assert_eq!(pumped(-1), Pumped::Failed, "-1 is an error, not a message");
        let mut a = InputArbiter::new();
        let d: Vec<Decision> = hooks_lost(5.0).into_iter().map(|e| a.observe(e, false)).collect();
        assert_eq!(d.last(), Some(&Decision::KillAll), "losing the hooks stops the session");
    }

    #[test]
    fn user_clicks_take_over_and_unknown_messages_are_skipped() {
        let mut a = InputArbiter::new();
        assert_eq!(
            a.observe(mouse(WM_LBUTTONDOWN, 0, 1.0).unwrap(), true),
            Decision::Interrupt
        );
        assert_eq!(
            a.observe(mouse(WM_LBUTTONDOWN, EXTRA_INFO, 1.1).unwrap(), true),
            Decision::Ignore
        );
        assert_eq!(
            keyboard(WM_SYSKEYDOWN, 0x12, 0, 0.0).unwrap().kind,
            UserEventKind::KeyDown { escape: false }
        );
        assert_eq!(mouse(WM_MOUSEHWHEEL, 0, 0.0).unwrap().kind, UserEventKind::Scroll);
        assert!(mouse(0x0999, 0, 0.0).is_none());
        assert!(keyboard(0x0999, VK_ESCAPE, 0, 0.0).is_none());
    }

    #[test]
    fn ctrl_alt_space_toggles_once_per_press_and_ignores_agent_input() {
        let mut h = VoiceHotkey::new();
        let key = |h: &mut VoiceHotkey, wparam, vk, extra| h.feed(wparam, vk, extra);
        assert!(!key(&mut h, WM_KEYDOWN, VK_SPACE, 0), "Space alone does nothing");
        key(&mut h, WM_KEYUP, VK_SPACE, 0);
        assert!(!key(&mut h, WM_SYSKEYDOWN, VK_MENU, 0), "Alt alone does nothing");
        assert!(
            !key(&mut h, WM_SYSKEYDOWN, VK_SPACE, 0),
            "Alt+Space alone is not the shortcut"
        );
        key(&mut h, WM_SYSKEYUP, VK_SPACE, 0);
        key(&mut h, WM_SYSKEYUP, VK_MENU, 0);
        assert!(!key(&mut h, WM_KEYDOWN, VK_LCONTROL, 0), "Ctrl alone does nothing");
        assert!(!key(&mut h, WM_KEYDOWN, VK_SPACE, 0), "Ctrl+Space is not the shortcut");
        key(&mut h, WM_KEYUP, VK_SPACE, 0);
        key(&mut h, WM_SYSKEYDOWN, VK_MENU, 0);
        // Alt+Space arrives as WM_SYSKEYDOWN: it still toggles.
        assert!(key(&mut h, WM_SYSKEYDOWN, VK_SPACE, 0), "Ctrl+Alt+Space toggles");
        assert!(
            !key(&mut h, WM_SYSKEYDOWN, VK_SPACE, 0),
            "auto-repeat does not toggle again"
        );
        key(&mut h, WM_SYSKEYUP, VK_SPACE, 0);
        assert!(key(&mut h, WM_KEYDOWN, VK_SPACE, 0), "a second press toggles again");
        key(&mut h, WM_KEYUP, VK_SPACE, 0);
        // The agent's own tagged keys never toggle voice mode.
        assert!(!key(&mut h, WM_KEYDOWN, VK_SPACE, EXTRA_INFO));
        // Releasing Alt ends the chord.
        key(&mut h, WM_SYSKEYUP, VK_MENU, 0);
        key(&mut h, WM_KEYUP, VK_LCONTROL, 0);
        key(&mut h, WM_KEYDOWN, VK_LCONTROL, 0);
        assert!(!key(&mut h, WM_KEYDOWN, VK_SPACE, 0), "Alt is up");
        // Right-side modifiers work too.
        key(&mut h, WM_KEYUP, VK_SPACE, 0);
        key(&mut h, WM_SYSKEYDOWN, VK_RMENU, 0);
        key(&mut h, WM_KEYUP, VK_LCONTROL, 0);
        key(&mut h, WM_KEYDOWN, VK_RCONTROL, 0);
        assert!(key(&mut h, WM_KEYDOWN, VK_SPACE, 0));
        h.reset();
        key(&mut h, WM_KEYUP, VK_SPACE, 0);
        assert!(!key(&mut h, WM_KEYDOWN, VK_SPACE, 0), "reset forgets held modifiers");
    }

    #[test]
    fn only_the_users_presses_and_scrolls_stop_a_typed_line() {
        let user = |e: Option<UserEvent>| counts_as_user_input(&e.unwrap());
        assert!(user(keyboard(WM_KEYDOWN, VK_ESCAPE, 0, 0.0)));
        assert!(user(keyboard(WM_SYSKEYDOWN, 0x12, 0, 0.0)));
        assert!(user(mouse(WM_RBUTTONDOWN, 0, 0.0)));
        assert!(user(mouse(WM_MOUSEWHEEL, 0, 0.0)));
        // The agent's own typing is tagged and never stops itself.
        assert!(!user(keyboard(WM_KEYDOWN, 0x41, EXTRA_INFO, 0.0)));
        assert!(!user(mouse(WM_LBUTTONDOWN, EXTRA_INFO, 0.0)));
        // Releases and a bumped mouse do not count.
        assert!(!user(keyboard(WM_KEYUP, 0x10, 0, 0.0)));
        assert!(!user(mouse(WM_LBUTTONUP, 0, 0.0)));
        assert!(!user(mouse(WM_MOUSEMOVE, 0, 0.0)));
    }
}
