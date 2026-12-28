//! # System key grab (viewer side)
//!
//! ## Responsibility
//! While a full-screen remote session has the focus, a low-level keyboard hook takes every
//! key before this PC acts on it (Win, Alt+Tab, Ctrl+Esc …) and hands the scancodes to the
//! caller, which sends them to the remote PC. One path for all keys keeps their order.
//!
//! ## Scope Boundaries
//! - Active only while a window of this process is in the foreground; every other key passes.
//! - Injected keys pass, so an agent on the same PC cannot feed the hook its own output.
//! - Ctrl+Alt+Del never reaches a hook (Windows reserves it).
//!
//! ## Dependencies
//! `desk-error`, user32.

use desk_error::{DeskError, DeskResult};
use std::collections::BTreeSet;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, PeekMessageW,
    PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, KBDLLHOOKSTRUCT, LLKHF_EXTENDED,
    LLKHF_INJECTED, LLKHF_UP, MSG, PM_NOREMOVE, WH_KEYBOARD_LL, WM_QUIT,
};

/// What the grab saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrabEvent {
    /// A key for the remote PC (set 1 scancode, `0xE0xx` for extended keys).
    Key { scancode: u32, down: bool },
    /// The user pressed the exit chord, Ctrl+Alt+Enter.
    Exit,
}

const CTRL: [u32; 2] = [0x1D, 0xE01D];
const ALT: [u32; 2] = [0x38, 0xE038];
const ENTER: [u32; 2] = [0x1C, 0xE01C];
const VK_PAUSE: u32 = 0x13;

/// The hook's view of a key as a wire scancode. Right Shift and Num Lock carry the extended
/// flag without being extended scancodes.
fn wire_scancode(scan: u32, extended: bool) -> u32 {
    let low = scan & 0xFF;
    if extended && low != 0x36 && low != 0x45 {
        0xE000 | low
    } else {
        low
    }
}

/// Keys handed to the remote PC and not released yet.
#[derive(Debug, Default)]
struct GrabState {
    held: BTreeSet<u32>,
}

impl GrabState {
    /// Decides one key: `true` swallows it here; `out` gets what the remote PC must receive.
    fn on_key(
        &mut self,
        scancode: u32,
        down: bool,
        foreground: bool,
        out: &mut Vec<GrabEvent>,
    ) -> bool {
        if !foreground {
            self.release(out);
            return false;
        }
        if !down {
            // A key pressed before the grab started belongs to this PC.
            let ours = self.held.remove(&scancode);
            if ours {
                out.push(GrabEvent::Key { scancode, down });
            }
            return ours;
        }
        let holds = |keys: [u32; 2]| keys.iter().any(|k| self.held.contains(k));
        if ENTER.contains(&scancode) && holds(CTRL) && holds(ALT) {
            self.release(out);
            out.push(GrabEvent::Exit);
        } else {
            self.held.insert(scancode);
            out.push(GrabEvent::Key { scancode, down });
        }
        true
    }

    fn release(&mut self, out: &mut Vec<GrabEvent>) {
        out.extend(
            std::mem::take(&mut self.held)
                .into_iter()
                .map(|scancode| GrabEvent::Key {
                    scancode,
                    down: false,
                }),
        );
    }
}

struct Active {
    state: GrabState,
    events: Sender<GrabEvent>,
}

/// The hook procedure has no context argument; one grab exists at a time.
static ACTIVE: Mutex<Option<Active>> = Mutex::new(None);

fn active() -> MutexGuard<'static, Option<Active>> {
    ACTIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn own_window_in_front() -> bool {
    let mut owner = 0u32;
    // SAFETY: a null window yields owner 0; the out-pointer is valid.
    unsafe {
        GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut owner));
        owner == GetCurrentProcessId()
    }
}

unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        // SAFETY: for a non-negative code `lparam` points at the key description.
        let key = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let flags = key.flags;
        if !flags.contains(LLKHF_INJECTED) && key.vkCode != VK_PAUSE {
            if let Some(grab) = active().as_mut() {
                let mut out = Vec::new();
                let swallow = grab.state.on_key(
                    wire_scancode(key.scanCode, flags.contains(LLKHF_EXTENDED)),
                    !flags.contains(LLKHF_UP),
                    own_window_in_front(),
                    &mut out,
                );
                for event in out {
                    let _ = grab.events.send(event);
                }
                if swallow {
                    return LRESULT(1);
                }
            }
        }
    }
    // SAFETY: passes the unchanged arguments on.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// A running grab; dropping it removes the hook and releases every key it handed on.
pub struct KeyGrab {
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
    sender: Option<JoinHandle<()>>,
}

impl KeyGrab {
    /// Installs the hook on its own thread. `sink` runs on a second thread, so a slow link
    /// never delays the keyboard (Windows drops hooks that answer late).
    pub fn start(mut sink: impl FnMut(GrabEvent) + Send + 'static) -> DeskResult<Self> {
        let fail = |what: &str| DeskError::Input(format!("key grab: {what}"));
        let (events, received) = channel();
        let sender = std::thread::Builder::new()
            .name("desk-key-grab-send".into())
            .spawn(move || received.into_iter().for_each(&mut sink))
            .map_err(|e| fail(&e.to_string()))?;
        let (ready, started) = channel();
        let thread = std::thread::Builder::new()
            .name("desk-key-grab".into())
            .spawn(move || {
                let mut msg = MSG::default();
                // SAFETY: the peek creates this thread's message queue before anyone posts to
                // it; the hook is removed on this thread when the loop ends.
                unsafe {
                    let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                    let module = GetModuleHandleW(None).ok().map(Into::into);
                    let installed = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook), module, 0);
                    let _ = ready.send((GetCurrentThreadId(), installed.is_ok()));
                    if let Ok(handle) = installed {
                        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {}
                        let _ = UnhookWindowsHookEx(handle);
                    }
                }
            })
            .map_err(|e| fail(&e.to_string()))?;
        *active() = Some(Active {
            state: GrabState::default(),
            events,
        });
        match started.recv() {
            Ok((thread_id, true)) => Ok(Self {
                thread_id,
                thread: Some(thread),
                sender: Some(sender),
            }),
            _ => {
                *active() = None;
                Err(fail("cannot install the keyboard hook"))
            }
        }
    }
}

impl Drop for KeyGrab {
    fn drop(&mut self) {
        if let Some(mut grab) = active().take() {
            let mut out = Vec::new();
            grab.state.release(&mut out);
            for event in out {
                let _ = grab.events.send(event);
            }
        }
        // SAFETY: posts to the hook thread's queue, which exists (see `start`).
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        // The sender drains the releases before this returns, so they leave ahead of whatever
        // the caller does to the session next.
        for thread in [self.thread.take(), self.sender.take()]
            .into_iter()
            .flatten()
        {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(state: &mut GrabState, code: u32, down: bool) -> (bool, Vec<GrabEvent>) {
        let mut out = Vec::new();
        let swallow = state.on_key(code, down, true, &mut out);
        (swallow, out)
    }

    fn key(scancode: u32, down: bool) -> GrabEvent {
        GrabEvent::Key { scancode, down }
    }

    #[test]
    fn keys_go_to_the_remote_pc_and_only_its_own_releases_are_swallowed() {
        let mut state = GrabState::default();
        let win = 0xE05B;
        assert_eq!(press(&mut state, win, true), (true, vec![key(win, true)]));
        assert_eq!(press(&mut state, win, false), (true, vec![key(win, false)]));
        // Pressed before the grab: this PC saw the press, so it gets the release.
        assert_eq!(press(&mut state, 0x2A, false), (false, vec![]));
    }

    #[test]
    fn ctrl_alt_enter_leaves_and_releases_what_was_held() {
        let mut state = GrabState::default();
        press(&mut state, 0x1D, true);
        press(&mut state, 0x38, true);
        let (swallow, out) = press(&mut state, 0x1C, true);
        assert!(swallow);
        assert_eq!(out, [key(0x1D, false), key(0x38, false), GrabEvent::Exit]);
        assert!(state.held.is_empty());
    }

    #[test]
    fn losing_the_foreground_releases_everything_and_passes_the_key() {
        let mut state = GrabState::default();
        press(&mut state, 0x38, true);
        let mut out = Vec::new();
        assert!(!state.on_key(0x0F, true, false, &mut out));
        assert_eq!(out, [key(0x38, false)]);
    }

    /// The test process has no window in front, so the hook passes every key.
    #[test]
    fn the_hook_installs_and_is_removed() {
        let grab = KeyGrab::start(|_| {});
        assert!(grab.is_ok());
        drop(grab);
        assert!(active().is_none());
    }

    #[test]
    fn hook_scancodes_match_the_wire() {
        assert_eq!(wire_scancode(0x5B, true), 0xE05B);
        assert_eq!(wire_scancode(0x36, true), 0x36);
        assert_eq!(wire_scancode(0x45, true), 0x45);
        // AltGr's synthetic left Ctrl.
        assert_eq!(wire_scancode(0x21D, false), 0x1D);
    }
}
