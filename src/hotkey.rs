use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use core_foundation::base::TCFType;
use core_foundation::runloop::{CFRunLoop, kCFRunLoopCommonModes};
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
    CGEventType, CallbackResult, EventField, KeyCode,
};

/// macOS virtual keycode for Right Option (`kVK_RightOption`).
pub const KEYCODE_RIGHT_OPTION: i64 = 0x3D;
/// macOS virtual keycode for Escape (`kVK_Escape`).
pub const KEYCODE_ESCAPE: i64 = 0x35;
/// Device-dependent right Option (Alt) modifier mask from `IOLLEvent.h`.
pub const NX_DEVICERALTKEYMASK: u64 = 0x0000_0040;

const TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

/// Quick tap shorter than this can initiate a double-tap for hands-free mode.
const HOLD_THRESHOLD: Duration = Duration::from_millis(250);
/// Second tap within this window toggles hands-free recording ON.
const DOUBLE_TAP_WINDOW: Duration = Duration::from_millis(450);
/// If another key is pressed quickly after Right Option down, treat it as a normal shortcut.
const CHORD_CANCEL_WINDOW: Duration = Duration::from_millis(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    StartPushToTalk,
    StopPushToTalk,
    StartHandsFree,
    StopHandsFree,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HotkeyMode {
    Idle,
    /// User pressed Right Option; push-to-talk has started.
    PushToTalk {
        pressed_at: Instant,
        saw_other_key: bool,
    },
    /// User tapped Right Option briefly; waiting to see if a second tap enters hands-free mode.
    AwaitSecondTap {
        released_at: Instant,
    },
    /// Hands-free dictation active until next Right Option tap or Esc.
    HandsFree,
    /// Swallowing release of the Right Option tap that turned off hands-free or aborted chord.
    WaitRelease {
        ignore_next_up: bool,
    },
}

/// Pure, testable state machine for Right Option (hold = push-to-talk, double-tap = hands-free)
/// and Esc (cancel active dictation).
#[derive(Debug)]
pub struct HotkeyStateMachine {
    mode: HotkeyMode,
}

impl Default for HotkeyStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl HotkeyStateMachine {
    pub fn new() -> Self {
        Self {
            mode: HotkeyMode::Idle,
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.mode,
            HotkeyMode::PushToTalk { .. }
                | HotkeyMode::AwaitSecondTap { .. }
                | HotkeyMode::HandsFree
        )
    }

    pub fn on_right_option_down(&mut self, now: Instant) -> Option<HotkeyAction> {
        match self.mode {
            HotkeyMode::Idle => {
                self.mode = HotkeyMode::PushToTalk {
                    pressed_at: now,
                    saw_other_key: false,
                };
                Some(HotkeyAction::StartPushToTalk)
            }
            HotkeyMode::AwaitSecondTap { released_at } => {
                if now.duration_since(released_at) <= DOUBLE_TAP_WINDOW {
                    self.mode = HotkeyMode::HandsFree;
                    Some(HotkeyAction::StartHandsFree)
                } else {
                    self.mode = HotkeyMode::PushToTalk {
                        pressed_at: now,
                        saw_other_key: false,
                    };
                    Some(HotkeyAction::StartPushToTalk)
                }
            }
            HotkeyMode::HandsFree => {
                self.mode = HotkeyMode::WaitRelease {
                    ignore_next_up: true,
                };
                Some(HotkeyAction::StopHandsFree)
            }
            HotkeyMode::PushToTalk { .. } | HotkeyMode::WaitRelease { .. } => None,
        }
    }

    pub fn on_right_option_up(&mut self, now: Instant) -> Option<HotkeyAction> {
        match self.mode {
            HotkeyMode::PushToTalk {
                pressed_at,
                saw_other_key,
            } => {
                if saw_other_key {
                    self.mode = HotkeyMode::Idle;
                    return None;
                }
                if now.duration_since(pressed_at) < HOLD_THRESHOLD {
                    // Quick tap: cancel tentative push-to-talk only if no 2nd tap arrives.
                    self.mode = HotkeyMode::AwaitSecondTap { released_at: now };
                    None
                } else {
                    self.mode = HotkeyMode::Idle;
                    Some(HotkeyAction::StopPushToTalk)
                }
            }
            HotkeyMode::WaitRelease { .. } => {
                self.mode = HotkeyMode::Idle;
                None
            }
            HotkeyMode::Idle | HotkeyMode::AwaitSecondTap { .. } | HotkeyMode::HandsFree => None,
        }
    }

    /// Returns true if the Esc event should be swallowed (i.e., active dictation was cancelled).
    pub fn on_escape(&mut self, _now: Instant) -> Option<HotkeyAction> {
        match self.mode {
            HotkeyMode::PushToTalk { .. } => {
                self.mode = HotkeyMode::WaitRelease {
                    ignore_next_up: true,
                };
                Some(HotkeyAction::Cancel)
            }
            HotkeyMode::AwaitSecondTap { .. } | HotkeyMode::HandsFree => {
                self.mode = HotkeyMode::Idle;
                Some(HotkeyAction::Cancel)
            }
            HotkeyMode::Idle | HotkeyMode::WaitRelease { .. } => None,
        }
    }

    /// If user uses Right Option as a normal modifier chord (e.g. Option+Left), cancel dictation.
    pub fn on_other_key_down(&mut self, now: Instant) -> Option<HotkeyAction> {
        if let HotkeyMode::PushToTalk {
            pressed_at,
            saw_other_key: false,
        } = self.mode
            && now.duration_since(pressed_at) <= CHORD_CANCEL_WINDOW
        {
            self.mode = HotkeyMode::PushToTalk {
                pressed_at,
                saw_other_key: true,
            };
            return Some(HotkeyAction::Cancel);
        }
        None
    }

    /// Call periodically (or on timeout) so a lone quick tap cleanly cancels instead of hanging.
    pub fn poll_timeout(&mut self, now: Instant) -> Option<HotkeyAction> {
        if let HotkeyMode::AwaitSecondTap { released_at } = self.mode
            && now.duration_since(released_at) > DOUBLE_TAP_WINDOW
        {
            self.mode = HotkeyMode::Idle;
            return Some(HotkeyAction::Cancel);
        }
        None
    }

    /// Reset state externally (e.g., if recording failed to start or was stopped elsewhere).
    pub fn reset(&mut self) {
        self.mode = HotkeyMode::Idle;
    }
}

/// Returns `true` when `Escape` with these `CGEventFlags` bits should cancel active dictation.
/// `Option` stays allowed because Right Option may still be held during push-to-talk;
/// `Shift`, `Control`, and `Command` belong to shortcuts for the focused app.
pub fn is_escape_cancel(flags_bits: u64) -> bool {
    let disallowed = CGEventFlags::CGEventFlagShift.bits()
        | CGEventFlags::CGEventFlagControl.bits()
        | CGEventFlags::CGEventFlagCommand.bits();
    (flags_bits & disallowed) == 0
}

/// Handle to the running global hotkey `CGEventTap` thread.
pub struct HotkeyListener {
    stop_flag: Arc<AtomicBool>,
    runloop_ptr: Arc<AtomicPtr<c_void>>,
    state: Arc<Mutex<HotkeyStateMachine>>,
    join: Option<JoinHandle<()>>,
}

impl HotkeyListener {
    pub fn start(
        on_action: impl Fn(HotkeyAction, Instant) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        if !is_accessibility_trusted() {
            return Err(
                "Accessibility permission is required to listen for the global Right Option hotkey."
                    .into(),
            );
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        let runloop_ptr = Arc::new(AtomicPtr::new(std::ptr::null_mut()));
        let state = Arc::new(Mutex::new(HotkeyStateMachine::new()));
        let on_action = Arc::new(on_action);

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();

        let stop_thread = Arc::clone(&stop_flag);
        let rl_thread = Arc::clone(&runloop_ptr);
        let state_thread = Arc::clone(&state);
        let action_thread = Arc::clone(&on_action);

        // Background watchdog cleans up single quick taps after DOUBLE_TAP_WINDOW expires.
        let stop_watch = Arc::clone(&stop_flag);
        let state_watch = Arc::clone(&state);
        let action_watch = Arc::clone(&on_action);
        thread::Builder::new()
            .name("hush-hotkey-timer".into())
            .spawn(move || {
                while !stop_watch.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(40));
                    let now = Instant::now();
                    let action = state_watch
                        .lock()
                        .ok()
                        .and_then(|mut sm| sm.poll_timeout(now));
                    if let Some(a) = action {
                        action_watch(a, now);
                    }
                }
            })
            .map_err(|e| format!("spawn hotkey timer: {e}"))?;

        let join = thread::Builder::new()
            .name("hush-hotkey".into())
            .spawn(move || {
                let current_rl = CFRunLoop::get_current();
                rl_thread.store(
                    current_rl.as_concrete_TypeRef() as *mut c_void,
                    Ordering::Release,
                );

                let tap_port_ptr = Arc::new(AtomicPtr::new(std::ptr::null_mut()));
                let tap_port_cb = Arc::clone(&tap_port_ptr);
                let right_opt_down = Arc::new(AtomicBool::new(false));

                let events = vec![CGEventType::FlagsChanged, CGEventType::KeyDown];
                let tap_res = unsafe {
                    CGEventTap::new_unchecked(
                        CGEventTapLocation::HID,
                        CGEventTapPlacement::HeadInsertEventTap,
                        CGEventTapOptions::Default,
                        events,
                        move |_proxy, etype, event: &CGEvent| {
                            let raw_type = etype as u32;
                            if raw_type == TAP_DISABLED_BY_TIMEOUT
                                || raw_type == TAP_DISABLED_BY_USER_INPUT
                            {
                                let port: *mut c_void = tap_port_cb.load(Ordering::Acquire);
                                if !port.is_null() {
                                    CGEventTapEnable(port, true);
                                }
                                return CallbackResult::Keep;
                            }

                            let now = Instant::now();
                            let keycode =
                                event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE);

                            if raw_type == CGEventType::FlagsChanged as u32 {
                                if keycode == KEYCODE_RIGHT_OPTION {
                                    let flags = event.get_flags().bits();
                                    let is_down = (flags & NX_DEVICERALTKEYMASK) != 0
                                        || ((flags & CGEventFlags::CGEventFlagAlternate.bits())
                                            != 0
                                            && !right_opt_down.load(Ordering::Relaxed));
                                    let prev = right_opt_down.swap(is_down, Ordering::Relaxed);
                                    if is_down != prev {
                                        let action = state_thread.lock().ok().and_then(|mut sm| {
                                            if is_down {
                                                sm.on_right_option_down(now)
                                            } else {
                                                sm.on_right_option_up(now)
                                            }
                                        });
                                        if let Some(a) = action {
                                            action_thread(a, now);
                                        }
                                    }
                                }
                                return CallbackResult::Keep;
                            }

                            if raw_type == CGEventType::KeyDown as u32 {
                                if keycode == KEYCODE_ESCAPE {
                                    if is_escape_cancel(event.get_flags().bits()) {
                                        let action = state_thread
                                            .lock()
                                            .ok()
                                            .and_then(|mut sm| sm.on_escape(now));
                                        if let Some(a) = action {
                                            action_thread(a, now);
                                            return CallbackResult::Drop;
                                        }
                                    }
                                    return CallbackResult::Keep;
                                } else if keycode != KEYCODE_RIGHT_OPTION
                                    && keycode != KeyCode::FUNCTION as i64
                                {
                                    let action = state_thread
                                        .lock()
                                        .ok()
                                        .and_then(|mut sm| sm.on_other_key_down(now));
                                    if let Some(a) = action {
                                        action_thread(a, now);
                                    }
                                }
                            }

                            CallbackResult::Keep
                        },
                    )
                };

                let event_tap = match tap_res {
                    Ok(tap) => tap,
                    Err(()) => {
                        let _ = ready_tx.send(Err(
                            "Failed to create CGEventTap (check Accessibility permission).".into(),
                        ));
                        return;
                    }
                };

                tap_port_ptr.store(
                    event_tap.mach_port().as_concrete_TypeRef() as *mut c_void,
                    Ordering::Release,
                );

                let Ok(source) = event_tap.mach_port().create_runloop_source(0) else {
                    let _ = ready_tx.send(Err("Failed to create CFRunLoopSource.".into()));
                    return;
                };
                current_rl.add_source(&source, unsafe { kCFRunLoopCommonModes });
                event_tap.enable();
                let _ = ready_tx.send(Ok(()));

                while !stop_thread.load(Ordering::Relaxed) {
                    CFRunLoop::run_current();
                }

                drop(event_tap);
            })
            .map_err(|e| format!("spawn hotkey thread: {e}"))?;

        ready_rx
            .recv()
            .map_err(|_| "hotkey thread exited before initializing".to_string())??;

        Ok(Self {
            stop_flag,
            runloop_ptr,
            state,
            join: Some(join),
        })
    }

    pub fn reset_state(&self) {
        if let Ok(mut sm) = self.state.lock() {
            sm.reset();
        }
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        let rl = self.runloop_ptr.load(Ordering::Acquire);
        if !rl.is_null() {
            unsafe {
                CFRunLoopStop(rl);
            }
        }
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for HotkeyListener {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Check macOS Accessibility permission (`AXIsProcessTrusted`) without prompting.
pub fn is_accessibility_trusted() -> bool {
    #[cfg(target_os = "macos")]
    unsafe {
        AXIsProcessTrusted()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Prompt macOS to show the Accessibility permission sheet / System Settings link.
pub fn prompt_accessibility_permission() -> bool {
    #[cfg(target_os = "macos")]
    unsafe {
        use core_foundation::base::TCFType;
        use core_foundation::boolean::CFBoolean;
        use core_foundation::dictionary::CFDictionary;
        use core_foundation::string::CFString;

        let key = CFString::new("AXTrustedCheckOptionPrompt");
        let val = CFBoolean::true_value();
        let dict = CFDictionary::from_CFType_pairs(&[(key.as_CFType(), val.as_CFType())]);
        AXIsProcessTrustedWithOptions(dict.as_concrete_TypeRef() as *const c_void)
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventTapEnable(tap: *mut c_void, enable: bool);
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRunLoopStop(rl: *mut c_void);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hold_starts_and_stops_push_to_talk() {
        let mut sm = HotkeyStateMachine::new();
        let t0 = Instant::now();
        assert_eq!(
            sm.on_right_option_down(t0),
            Some(HotkeyAction::StartPushToTalk)
        );
        assert_eq!(
            sm.on_right_option_up(t0 + Duration::from_millis(600)),
            Some(HotkeyAction::StopPushToTalk)
        );
        assert!(!sm.is_active());
    }

    #[test]
    fn double_tap_toggles_hands_free_and_third_tap_stops() {
        let mut sm = HotkeyStateMachine::new();
        let t0 = Instant::now();
        assert_eq!(
            sm.on_right_option_down(t0),
            Some(HotkeyAction::StartPushToTalk)
        );
        assert_eq!(sm.on_right_option_up(t0 + Duration::from_millis(90)), None);
        assert_eq!(
            sm.on_right_option_down(t0 + Duration::from_millis(200)),
            Some(HotkeyAction::StartHandsFree)
        );
        assert_eq!(sm.on_right_option_up(t0 + Duration::from_millis(260)), None);
        assert!(sm.is_active());

        // Single tap stops hands-free.
        assert_eq!(
            sm.on_right_option_down(t0 + Duration::from_millis(1500)),
            Some(HotkeyAction::StopHandsFree)
        );
        assert_eq!(
            sm.on_right_option_up(t0 + Duration::from_millis(1580)),
            None
        );
        assert!(!sm.is_active());
    }

    #[test]
    fn single_quick_tap_times_out_and_cancels() {
        let mut sm = HotkeyStateMachine::new();
        let t0 = Instant::now();
        assert_eq!(
            sm.on_right_option_down(t0),
            Some(HotkeyAction::StartPushToTalk)
        );
        assert_eq!(sm.on_right_option_up(t0 + Duration::from_millis(80)), None);
        assert_eq!(sm.poll_timeout(t0 + Duration::from_millis(200)), None);
        assert_eq!(
            sm.poll_timeout(t0 + Duration::from_millis(600)),
            Some(HotkeyAction::Cancel)
        );
        assert!(!sm.is_active());
    }

    #[test]
    fn escape_cancels_active_session() {
        let mut sm = HotkeyStateMachine::new();
        let t0 = Instant::now();
        assert_eq!(
            sm.on_right_option_down(t0),
            Some(HotkeyAction::StartPushToTalk)
        );
        assert_eq!(
            sm.on_escape(t0 + Duration::from_millis(400)),
            Some(HotkeyAction::Cancel)
        );
        assert_eq!(sm.on_right_option_up(t0 + Duration::from_millis(450)), None);
        assert!(!sm.is_active());
    }

    #[test]
    fn chord_with_other_key_cancels_push_to_talk() {
        let mut sm = HotkeyStateMachine::new();
        let t0 = Instant::now();
        assert_eq!(
            sm.on_right_option_down(t0),
            Some(HotkeyAction::StartPushToTalk)
        );
        assert_eq!(
            sm.on_other_key_down(t0 + Duration::from_millis(100)),
            Some(HotkeyAction::Cancel)
        );
        assert_eq!(sm.on_right_option_up(t0 + Duration::from_millis(200)), None);
        assert!(!sm.is_active());
    }

    #[test]
    fn escape_cancel_respects_modifiers() {
        assert!(is_escape_cancel(0));
        assert!(is_escape_cancel(CGEventFlags::CGEventFlagAlternate.bits()));
        assert!(is_escape_cancel(
            CGEventFlags::CGEventFlagAlphaShift.bits()
                | CGEventFlags::CGEventFlagSecondaryFn.bits()
                | CGEventFlags::CGEventFlagNumericPad.bits()
        ));
        assert!(!is_escape_cancel(CGEventFlags::CGEventFlagShift.bits()));
        assert!(!is_escape_cancel(CGEventFlags::CGEventFlagControl.bits()));
        assert!(!is_escape_cancel(CGEventFlags::CGEventFlagCommand.bits()));
        assert!(!is_escape_cancel(
            CGEventFlags::CGEventFlagAlternate.bits() | CGEventFlags::CGEventFlagCommand.bits()
        ));
    }
}
