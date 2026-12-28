use std::cell::RefCell;
use std::collections::{BTreeSet, VecDeque};
use std::ffi::c_void;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject, Bool, NSObject};
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAlert, NSAlertStyle, NSApplication, NSApplicationActivationPolicy, NSBackingStoreType,
    NSBezierPath, NSButton, NSButtonType, NSColor, NSControlStateValueOff, NSControlStateValueOn,
    NSFont, NSImage, NSMenu, NSMenuItem, NSPanel, NSPopUpMenuWindowLevel, NSProgressIndicator,
    NSProgressIndicatorStyle, NSScreen, NSScrollView, NSSearchField, NSStatusBar, NSStatusItem,
    NSTextField, NSVariableStatusItemLength, NSView, NSWindow, NSWindowCollectionBehavior,
    NSWindowStyleMask, NSWorkspace,
};
use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize, NSString, NSTimer, NSURL};
use ringbuf::traits::Consumer;

use crate::asr::{AsrCommand, AsrEvent, AsrWorker};
use crate::audio::AudioCapture;
use crate::diag::UtteranceTrace;
use crate::hotkey::{
    HotkeyAction, HotkeyListener, is_accessibility_trusted, prompt_accessibility_permission,
};
use crate::inject::{
    ActiveApp, TypeWorker, capture_frontmost_app, copy_to_clipboard, focused_input_rect,
    needs_leading_space,
};
use crate::models_manifest::{
    AppConfig, DownloadProgress, DownloadStage, LANGUAGES, TypingSpeed, VAD_LOCAL_FILE,
    VAD_PACK_BYTES, deduplicate_packs_for_download, download_selected_languages, find_language,
    format_mb, installed_languages_in, is_language_installed_in, is_pack_installed_in, load_config,
    models_dir, remove_pack, save_config, total_download_bytes,
};
use crate::postprocess::{PostProcessOptions, ensure_dictionary_file, is_terminal_or_ide};

const INDICATOR_W: f64 = 38.0;
const INDICATOR_H: f64 = 22.0;
const LANG_WIN_WIDTH: f64 = 580.0;
const LANG_WIN_HEIGHT: f64 = 520.0;
const MAX_RECENT_DICTATIONS: usize = 5;
const LAUNCH_AGENT_LABEL: &str = "com.saikumargudelly.hush";

fn launch_agent_plist_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join("Library")
        .join("LaunchAgents")
        .join(format!("{LAUNCH_AGENT_LABEL}.plist"))
}

fn is_launch_at_login_enabled() -> bool {
    launch_agent_plist_path().is_file()
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn plist_has_malloc_large_cache_zero(plist: &str) -> bool {
    let Some(env_pos) = plist.find("<key>EnvironmentVariables</key>") else {
        return false;
    };
    let after_env = &plist[env_pos..];
    let Some(dict_start) = after_env.find("<dict>") else {
        return false;
    };
    let dict_body = &after_env[dict_start + "<dict>".len()..];
    let Some(dict_end) = dict_body.find("</dict>") else {
        return false;
    };
    let env_dict = &dict_body[..dict_end];
    let Some(key_pos) = env_dict.find("<key>MallocLargeCache</key>") else {
        return false;
    };
    let after_key = env_dict[key_pos + "<key>MallocLargeCache</key>".len()..].trim_start();
    after_key.starts_with("<string>0</string>")
}

fn extract_program_argument(plist: &str) -> Option<String> {
    let args_pos = plist.find("<key>ProgramArguments</key>")?;
    let after_args = &plist[args_pos..];
    let arr_start = after_args.find("<array>")?;
    let arr_body = &after_args[arr_start + "<array>".len()..];
    let arr_end = arr_body.find("</array>")?;
    let arr = &arr_body[..arr_end];
    let s_start = arr.find("<string>")? + "<string>".len();
    let s_end = arr[s_start..].find("</string>")?;
    let raw = arr[s_start..s_start + s_end].trim();
    (!raw.is_empty()).then(|| xml_unescape(raw))
}

fn write_plist_atomically(plist_path: &std::path::Path, plist: &str) -> Result<(), String> {
    if let Some(parent) = plist_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create LaunchAgents dir: {e}"))?;
    }
    let tmp_path = plist_path.with_extension("plist.tmp");
    fs::write(&tmp_path, plist).map_err(|e| format!("write launch agent: {e}"))?;
    fs::rename(&tmp_path, plist_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("install launch agent: {e}")
    })
}

fn ensure_launch_agent_has_malloc_env_at(
    plist_path: &std::path::Path,
    fallback_exe: &str,
) -> Result<bool, String> {
    if !plist_path.is_file() {
        return Ok(false);
    }
    let existing = fs::read_to_string(plist_path).map_err(|e| format!("read launch agent: {e}"))?;
    if plist_has_malloc_large_cache_zero(&existing) {
        return Ok(false);
    }
    let exe_path = extract_program_argument(&existing).unwrap_or_else(|| fallback_exe.to_string());
    let updated = render_launch_agent_plist(&exe_path);
    write_plist_atomically(plist_path, &updated)?;
    Ok(true)
}

fn ensure_launch_agent_env() -> Result<bool, String> {
    let plist_path = launch_agent_plist_path();
    if !plist_path.is_file() {
        return Ok(false);
    }
    let exe = std::env::current_exe().map_err(|e| format!("resolve executable: {e}"))?;
    ensure_launch_agent_has_malloc_env_at(&plist_path, &exe.to_string_lossy())
}

fn render_launch_agent_plist(exe_path: &str) -> String {
    let exe_escaped = xml_escape(exe_path);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LAUNCH_AGENT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe_escaped}</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>MallocLargeCache</key>
        <string>0</string>
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
</dict>
</plist>
"#
    )
}

fn set_launch_at_login(enabled: bool) -> Result<(), String> {
    let plist_path = launch_agent_plist_path();
    if !enabled {
        return match fs::remove_file(&plist_path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("remove launch agent: {e}")),
        };
    }
    let exe = std::env::current_exe().map_err(|e| format!("resolve executable: {e}"))?;
    let plist = render_launch_agent_plist(&exe.to_string_lossy());
    write_plist_atomically(&plist_path, &plist)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopEvent {
    PushToTalkRelease,
    HandsFreeStop,
    SilenceAutoStop { session_id: u64 },
    MaxLengthStop { session_id: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StopDecision {
    reset_hotkey: bool,
    press_enter: bool,
    reason: &'static str,
}

/// Pure stop transition shared by hotkey releases, silence auto-stop, and the 120 s cap.
/// Clears `recording` and `hands_free` immediately so a later key release never finishes twice.
fn decide_stop(
    active_session_id: Option<u64>,
    recording: &mut bool,
    hands_free: &mut bool,
    auto_enter_on_silence: bool,
    event: StopEvent,
) -> Option<StopDecision> {
    if !*recording {
        return None;
    }
    let decision = match event {
        StopEvent::PushToTalkRelease => StopDecision {
            reset_hotkey: false,
            press_enter: false,
            reason: "ptt_release",
        },
        StopEvent::HandsFreeStop => StopDecision {
            reset_hotkey: false,
            press_enter: false,
            reason: "manual_stop",
        },
        StopEvent::SilenceAutoStop { session_id } => {
            if active_session_id != Some(session_id) || !*hands_free {
                return None;
            }
            StopDecision {
                reset_hotkey: true,
                press_enter: auto_enter_on_silence,
                reason: "silence",
            }
        }
        StopEvent::MaxLengthStop { session_id } => {
            if active_session_id != Some(session_id) {
                return None;
            }
            StopDecision {
                reset_hotkey: true,
                press_enter: false,
                reason: "max_length",
            }
        }
    };
    *recording = false;
    *hands_free = false;
    Some(decision)
}

#[derive(Debug)]
enum UiEvent {
    Hotkey(HotkeyAction),
    Asr(AsrEvent),
    FocusLost { session_id: u64, copied: bool },
    DownloadProgress(DownloadProgress),
    DownloadFinished(Result<AppConfig, String>),
}

static EVENT_QUEUE: OnceLock<Mutex<VecDeque<UiEvent>>> = OnceLock::new();

fn enqueue_ui_event(event: UiEvent) {
    let q = EVENT_QUEUE.get_or_init(|| Mutex::new(VecDeque::new()));
    if let Ok(mut guard) = q.lock() {
        guard.push_back(event);
    }
    unsafe {
        dispatch_async_f(
            &_dispatch_main_q,
            std::ptr::null_mut(),
            drain_events_trampoline,
        );
    }
}

extern "C" fn drain_events_trampoline(_ctx: *mut c_void) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    autoreleasepool(|_| {
        let events: Vec<UiEvent> = EVENT_QUEUE
            .get_or_init(|| Mutex::new(VecDeque::new()))
            .lock()
            .map(|mut q| q.drain(..).collect())
            .unwrap_or_default();

        APP_STATE.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                for ev in events {
                    state.handle_event(ev, mtm);
                }
            }
        });
    });
}

#[link(name = "System", kind = "framework")]
unsafe extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(
        queue: *const c_void,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MicAuth {
    Authorized,
    NotDetermined,
    Denied,
}

#[link(name = "AVFoundation", kind = "framework")]
unsafe extern "C" {}

fn mic_authorization_status() -> MicAuth {
    let Some(cls) = AnyClass::get(c"AVCaptureDevice") else {
        return MicAuth::Authorized;
    };
    let media = NSString::from_str("soun");
    // AVAuthorizationStatus: 0 = NotDetermined, 1 = Restricted, 2 = Denied, 3 = Authorized
    let status: isize = unsafe { msg_send![cls, authorizationStatusForMediaType: &*media] };
    match status {
        3 => MicAuth::Authorized,
        0 => MicAuth::NotDetermined,
        _ => MicAuth::Denied,
    }
}

fn request_mic_permission() {
    let Some(cls) = AnyClass::get(c"AVCaptureDevice") else {
        return;
    };
    let media = NSString::from_str("soun");
    let block = block2::RcBlock::new(|_granted: Bool| {});
    unsafe {
        let _: () = msg_send![
            cls,
            requestAccessForMediaType: &*media,
            completionHandler: &*block
        ];
    }
}

fn open_system_settings(url_str: &str) {
    let ns_str = NSString::from_str(url_str);
    if let Some(url) = NSURL::URLWithString(&ns_str) {
        let ws = NSWorkspace::sharedWorkspace();
        let _ = ws.openURL(&url);
    }
}

// ---------- Custom Views ----------

struct HudBgIvars;

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = HudBgIvars]
    struct HudBackgroundView;

    impl HudBackgroundView {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty_rect: NSRect) {
            let b = self.bounds();
            let bounds = NSRect::new(
                NSPoint::new(0.5, 0.5),
                NSSize::new((b.size.width - 1.0).max(0.0), (b.size.height - 1.0).max(0.0)),
            );
            let radius = bounds.size.height / 2.0;
            let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(bounds, radius, radius);
            let bg = NSColor::colorWithCalibratedRed_green_blue_alpha(0.07, 0.08, 0.10, 0.88);
            bg.setFill();
            path.fill();

            let border = NSColor::colorWithCalibratedRed_green_blue_alpha(1.0, 1.0, 1.0, 0.18);
            border.setStroke();
            path.setLineWidth(0.75);
            path.stroke();
        }
    }
);

impl HudBackgroundView {
    fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(HudBgIvars);
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }
}

struct WaveformIvars {
    rms: RefCell<Option<Arc<AtomicU32>>>,
    smoothed: RefCell<f32>,
    phase: RefCell<f32>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = WaveformIvars]
    struct WaveformView;

    impl WaveformView {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty_rect: NSRect) {
            let bounds = self.bounds();
            let level = *self.ivars().smoothed.borrow();
            let phase = *self.ivars().phase.borrow();

            let bars = 5usize;
            let bar_w = 2.6;
            let gap = 2.8;
            let total_w = bars as f64 * bar_w + (bars - 1) as f64 * gap;
            let start_x = (bounds.size.width - total_w) / 2.0;
            let center_y = bounds.size.height / 2.0;
            let max_h = bounds.size.height - 8.0;

            let intensity = level.clamp(0.0, 1.0);
            // Smoothly shift from crisp white-silver while listening to soft sky blue while speaking.
            let r = 0.86 - 0.42 * intensity as f64;
            let g = 0.90 - 0.04 * intensity as f64;
            let b = 0.96 + 0.04 * intensity as f64;
            let color = NSColor::colorWithCalibratedRed_green_blue_alpha(r, g, b, 0.95);
            color.setFill();

            for i in 0..bars {
                let dist_center = ((i as f32 - 2.0).abs()) / 2.0;
                let envelope = 1.0 - dist_center * 0.40;
                let breath = 0.65 + 0.35 * (phase + i as f32 * 0.85).sin();
                let active_h = 0.22 + 0.78 * intensity;
                let h = (max_h * (active_h * envelope * breath) as f64).max(3.0);
                let rect = NSRect::new(
                    NSPoint::new(start_x + i as f64 * (bar_w + gap), center_y - h / 2.0),
                    NSSize::new(bar_w, h),
                );
                let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
                    rect,
                    bar_w / 2.0,
                    bar_w / 2.0,
                );
                path.fill();
            }
        }
    }
);

impl WaveformView {
    fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(WaveformIvars {
            rms: RefCell::new(None),
            smoothed: RefCell::new(0.0),
            phase: RefCell::new(0.0),
        });
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    fn set_rms_handle(&self, rms: Option<Arc<AtomicU32>>) {
        *self.ivars().rms.borrow_mut() = rms;
        if self.ivars().rms.borrow().is_none() {
            *self.ivars().smoothed.borrow_mut() = 0.0;
        }
    }

    fn tick(&self) {
        let raw = self
            .ivars()
            .rms
            .borrow()
            .as_ref()
            .map(|a| f32::from_bits(a.load(Ordering::Relaxed)))
            .unwrap_or(0.0);
        // Logarithmic-ish response curves quiet laptop mics nicely without twitching on noise.
        let target = ((raw - 0.004).max(0.0) * 10.5).clamp(0.0, 1.0);
        let mut s = self.ivars().smoothed.borrow_mut();
        let coeff = if target > *s { 0.36 } else { 0.14 };
        *s += (target - *s) * coeff;
        drop(s);

        let mut p = self.ivars().phase.borrow_mut();
        *p = (*p + 0.16) % (std::f32::consts::TAU * 100.0);
        drop(p);
        self.setNeedsDisplay(true);
    }
}

struct FlippedIvars;

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = FlippedIvars]
    struct FlippedView;

    impl FlippedView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }
    }
);

impl FlippedView {
    fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(FlippedIvars);
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }
}

// ---------- Target-Action Handler ----------

struct HandlerIvars;

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = HandlerIvars]
    struct ActionHandler;

    impl ActionHandler {
        #[unsafe(method(onSelectLanguage:))]
        fn on_select_language(&self, sender: &NSMenuItem) {
            let idx = sender.tag() as usize;
            if let (Some(mtm), Some(entry)) = (MainThreadMarker::new(), LANGUAGES.get(idx)) {
                APP_STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.switch_language(entry.code, mtm);
                    }
                });
            }
        }

        #[unsafe(method(onOpenLanguageManager:))]
        fn on_open_language_manager(&self, _sender: Option<&AnyObject>) {
            if let Some(mtm) = MainThreadMarker::new() {
                APP_STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.open_language_window(mtm, false);
                    }
                });
            }
        }

        #[unsafe(method(onToggleAutoEnter:))]
        fn on_toggle_auto_enter(&self, _sender: Option<&AnyObject>) {
            if let Some(mtm) = MainThreadMarker::new() {
                APP_STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.config.auto_enter_on_silence = !state.config.auto_enter_on_silence;
                        let _ = save_config(&state.config);
                        state.rebuild_menu(mtm);
                    }
                });
            }
        }

        #[unsafe(method(onToggleRemoveFillers:))]
        fn on_toggle_remove_fillers(&self, _sender: Option<&AnyObject>) {
            if let Some(mtm) = MainThreadMarker::new() {
                APP_STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.config.remove_fillers = !state.config.remove_fillers;
                        let _ = save_config(&state.config);
                        state.rebuild_menu(mtm);
                    }
                });
            }
        }

        #[unsafe(method(onToggleRomanizeOutput:))]
        fn on_toggle_romanize_output(&self, _sender: Option<&AnyObject>) {
            if let Some(mtm) = MainThreadMarker::new() {
                APP_STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.config.romanize_output = !state.config.romanize_output;
                        let _ = save_config(&state.config);
                        state.rebuild_menu(mtm);
                    }
                });
            }
        }

        #[unsafe(method(onSelectTypingSpeed:))]
        fn on_select_typing_speed(&self, sender: &NSMenuItem) {
            if let Some(mtm) = MainThreadMarker::new() {
                let speed = TypingSpeed::from_u8(sender.tag() as u8);
                APP_STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.config.typing_speed = speed;
                        if let Some(typer) = &state.typer {
                            typer.set_typing_speed(speed);
                        }
                        let _ = save_config(&state.config);
                        state.rebuild_menu(mtm);
                    }
                });
            }
        }

        #[unsafe(method(onToggleLaunchAtLogin:))]
        fn on_toggle_launch_at_login(&self, _sender: Option<&AnyObject>) {
            if let Some(mtm) = MainThreadMarker::new() {
                let next = !is_launch_at_login_enabled();
                if let Err(err) = set_launch_at_login(next) {
                    eprintln!("[hush-login] {err}");
                }
                APP_STATE.with(|slot| {
                    if let Some(state) = slot.borrow().as_ref() {
                        state.rebuild_menu(mtm);
                    }
                });
            }
        }

        #[unsafe(method(onOpenDictionary:))]
        fn on_open_dictionary(&self, _sender: Option<&AnyObject>) {
            let path = ensure_dictionary_file();
            let ns_path = NSString::from_str(&path.to_string_lossy());
            let url = NSURL::fileURLWithPath(&ns_path);
            let _ = NSWorkspace::sharedWorkspace().openURL(&url);
        }

        #[unsafe(method(onCopyLastDictation:))]
        fn on_copy_last_dictation(&self, _sender: Option<&AnyObject>) {
            APP_STATE.with(|slot| {
                if let Some(state) = slot.borrow().as_ref()
                    && let Some(last) = state.recent_dictations.front()
                {
                    copy_to_clipboard(last);
                }
            });
        }

        #[unsafe(method(onOpenAccessibilitySettings:))]
        fn on_open_accessibility_settings(&self, _sender: Option<&AnyObject>) {
            let _ = prompt_accessibility_permission();
            open_system_settings(
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
            );
        }

        #[unsafe(method(onOpenMicrophoneSettings:))]
        fn on_open_microphone_settings(&self, _sender: Option<&AnyObject>) {
            open_system_settings(
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone",
            );
        }

        #[unsafe(method(onQuit:))]
        fn on_quit(&self, _sender: Option<&AnyObject>) {
            if let Some(mtm) = MainThreadMarker::new() {
                APP_STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.shutdown();
                    }
                });
                NSApplication::sharedApplication(mtm).terminate(None);
            }
        }

        #[unsafe(method(onToggleLangCheckbox:))]
        fn on_toggle_lang_checkbox(&self, sender: &NSButton) {
            let idx = sender.tag() as usize;
            let checked = sender.state() == NSControlStateValueOn;
            if let Some(entry) = LANGUAGES.get(idx) {
                APP_STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.toggle_selection(entry.code, checked);
                    }
                });
            }
        }

        #[unsafe(method(onRemovePack:))]
        fn on_remove_pack(&self, sender: &NSButton) {
            let idx = sender.tag() as usize;
            if let (Some(mtm), Some(entry)) = (MainThreadMarker::new(), LANGUAGES.get(idx)) {
                APP_STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.delete_pack(entry.local_file, mtm);
                    }
                });
            }
        }

        #[unsafe(method(onInstallSelected:))]
        fn on_install_selected(&self, _sender: Option<&AnyObject>) {
            APP_STATE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    state.start_download();
                }
            });
        }

        #[unsafe(method(onSearchChanged:))]
        fn on_search_changed(&self, sender: &NSSearchField) {
            let query = sender.stringValue().to_string();
            if let Some(mtm) = MainThreadMarker::new() {
                APP_STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.set_search_query(query, mtm);
                    }
                });
            }
        }

        #[unsafe(method(onWaveformTick:))]
        fn on_waveform_tick(&self, _timer: &NSTimer) {
            APP_STATE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    state.waveform_view.tick();
                }
            });
        }

        #[unsafe(method(onPermissionTick:))]
        fn on_permission_tick(&self, _timer: &NSTimer) {
            if let Some(mtm) = MainThreadMarker::new() {
                APP_STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.poll_permissions(mtm);
                    }
                });
            }
        }
    }
);

impl ActionHandler {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(HandlerIvars);
        unsafe { msg_send![super(this), init] }
    }
}

// ---------- App State ----------

struct AudioPumpHandle {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl AudioPumpHandle {
    fn stop(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.join.take() {
            let _ = h.join();
        }
    }
}

struct LanguageWindow {
    window: Retained<NSWindow>,
    search_field: Retained<NSSearchField>,
    doc_view: Retained<FlippedView>,
    summary_label: Retained<NSTextField>,
    status_label: Retained<NSTextField>,
    progress: Retained<NSProgressIndicator>,
    install_btn: Retained<NSButton>,
    is_onboarding: bool,
}

struct AppState {
    handler: Retained<ActionHandler>,
    status_item: Retained<NSStatusItem>,
    indicator_panel: Retained<NSPanel>,
    waveform_view: Retained<WaveformView>,
    lang_window: Option<LanguageWindow>,

    config: AppConfig,
    asr: Option<AsrWorker>,
    typer: Option<TypeWorker>,
    hotkey: Option<HotkeyListener>,

    // Active dictation state (mic stream opened ONLY while recording).
    recording: bool,
    hands_free: bool,
    session_counter: u64,
    active_session_id: Option<u64>,
    active_trace: Option<UtteranceTrace>,
    focus_lost_session_id: Option<u64>,
    last_finalized_session: Option<(u64, String)>,
    recent_dictations: VecDeque<String>,
    expected_app: Option<ActiveApp>,
    pending_leading_space: bool,
    audio: Option<AudioCapture>,
    audio_pump: Option<AudioPumpHandle>,

    // Timers: invalidated whenever idle so CPU/GPU stay at 0%.
    waveform_timer: Option<Retained<NSTimer>>,
    perm_timer: Option<Retained<NSTimer>>,

    // Language picker state.
    search_query: String,
    selected_codes: BTreeSet<String>,
    downloading: bool,
}

thread_local! {
    static APP_STATE: RefCell<Option<AppState>> = const { RefCell::new(None) };
}

impl AppState {
    fn rebuild_menu(&self, mtm: MainThreadMarker) {
        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);
        let dir = models_dir();
        let installed = installed_languages_in(&dir);
        let active_code = self.config.active_language.as_deref();

        if installed.is_empty() {
            let empty_item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    mtm.alloc(),
                    &NSString::from_str("No language packs installed"),
                    None,
                    &NSString::from_str(""),
                )
            };
            empty_item.setEnabled(false);
            menu.addItem(&empty_item);
        } else {
            let header = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    mtm.alloc(),
                    &NSString::from_str("Active Language"),
                    None,
                    &NSString::from_str(""),
                )
            };
            header.setEnabled(false);
            menu.addItem(&header);

            for entry in installed {
                let title = format!("{} ({})", entry.name, entry.native_name);
                let item = unsafe {
                    NSMenuItem::initWithTitle_action_keyEquivalent(
                        mtm.alloc(),
                        &NSString::from_str(&title),
                        Some(sel!(onSelectLanguage:)),
                        &NSString::from_str(""),
                    )
                };
                if let Some(idx) = LANGUAGES.iter().position(|e| e.code == entry.code) {
                    item.setTag(idx as isize);
                }
                unsafe {
                    item.setTarget(Some(&*self.handler));
                }
                if active_code.is_some_and(|c| c.eq_ignore_ascii_case(entry.code)) {
                    item.setState(NSControlStateValueOn);
                } else {
                    item.setState(NSControlStateValueOff);
                }
                menu.addItem(&item);
            }
        }

        menu.addItem(&NSMenuItem::separatorItem(mtm));

        let manage_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Manage Languages…"),
                Some(sel!(onOpenLanguageManager:)),
                &NSString::from_str("l"),
            )
        };
        unsafe {
            manage_item.setTarget(Some(&*self.handler));
        }
        menu.addItem(&manage_item);

        menu.addItem(&NSMenuItem::separatorItem(mtm));

        let auto_enter_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Auto-Enter on Silence"),
                Some(sel!(onToggleAutoEnter:)),
                &NSString::from_str(""),
            )
        };
        unsafe {
            auto_enter_item.setTarget(Some(&*self.handler));
        }
        auto_enter_item.setState(if self.config.auto_enter_on_silence {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        menu.addItem(&auto_enter_item);

        let fillers_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Remove Fillers & Stutters"),
                Some(sel!(onToggleRemoveFillers:)),
                &NSString::from_str(""),
            )
        };
        unsafe {
            fillers_item.setTarget(Some(&*self.handler));
        }
        fillers_item.setState(if self.config.remove_fillers {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        menu.addItem(&fillers_item);

        let romanize_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Romanize Output (Latin)"),
                Some(sel!(onToggleRomanizeOutput:)),
                &NSString::from_str(""),
            )
        };
        unsafe {
            romanize_item.setTarget(Some(&*self.handler));
        }
        romanize_item.setState(if self.config.romanize_output {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        menu.addItem(&romanize_item);

        let speed_menu = NSMenu::new(mtm);
        speed_menu.setAutoenablesItems(false);
        for speed in TypingSpeed::ALL {
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    mtm.alloc(),
                    &NSString::from_str(speed.label()),
                    Some(sel!(onSelectTypingSpeed:)),
                    &NSString::from_str(""),
                )
            };
            item.setTag(speed.as_u8() as isize);
            unsafe {
                item.setTarget(Some(&*self.handler));
            }
            item.setState(if self.config.typing_speed == speed {
                NSControlStateValueOn
            } else {
                NSControlStateValueOff
            });
            speed_menu.addItem(&item);
        }
        let speed_parent = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Typing Speed"),
                None,
                &NSString::from_str(""),
            )
        };
        speed_parent.setSubmenu(Some(&speed_menu));
        menu.addItem(&speed_parent);

        let launch_login_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Launch at Login"),
                Some(sel!(onToggleLaunchAtLogin:)),
                &NSString::from_str(""),
            )
        };
        unsafe {
            launch_login_item.setTarget(Some(&*self.handler));
        }
        launch_login_item.setState(if is_launch_at_login_enabled() {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        menu.addItem(&launch_login_item);

        let dict_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Open Dictionary…"),
                Some(sel!(onOpenDictionary:)),
                &NSString::from_str(""),
            )
        };
        unsafe {
            dict_item.setTarget(Some(&*self.handler));
        }
        menu.addItem(&dict_item);

        let copy_last_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Copy Last Dictation"),
                Some(sel!(onCopyLastDictation:)),
                &NSString::from_str(""),
            )
        };
        unsafe {
            copy_last_item.setTarget(Some(&*self.handler));
        }
        copy_last_item.setEnabled(!self.recent_dictations.is_empty());
        menu.addItem(&copy_last_item);

        let ax_ok = is_accessibility_trusted();
        let mic_status = mic_authorization_status();
        if !ax_ok || mic_status == MicAuth::Denied {
            menu.addItem(&NSMenuItem::separatorItem(mtm));
            if !ax_ok {
                let item = unsafe {
                    NSMenuItem::initWithTitle_action_keyEquivalent(
                        mtm.alloc(),
                        &NSString::from_str("⚠ Grant Accessibility Permission…"),
                        Some(sel!(onOpenAccessibilitySettings:)),
                        &NSString::from_str(""),
                    )
                };
                unsafe {
                    item.setTarget(Some(&*self.handler));
                }
                menu.addItem(&item);
            }
            if mic_status == MicAuth::Denied {
                let item = unsafe {
                    NSMenuItem::initWithTitle_action_keyEquivalent(
                        mtm.alloc(),
                        &NSString::from_str("⚠ Grant Microphone Permission…"),
                        Some(sel!(onOpenMicrophoneSettings:)),
                        &NSString::from_str(""),
                    )
                };
                unsafe {
                    item.setTarget(Some(&*self.handler));
                }
                menu.addItem(&item);
            }
        }

        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let quit_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Quit Hush"),
                Some(sel!(onQuit:)),
                &NSString::from_str("q"),
            )
        };
        unsafe {
            quit_item.setTarget(Some(&*self.handler));
        }
        menu.addItem(&quit_item);

        self.status_item.setMenu(Some(&menu));
        if let Some(button) = self.status_item.button(mtm) {
            let label = self
                .config
                .active_language
                .as_deref()
                .and_then(find_language)
                .map(|e| format!("Hush — {} (Right ⌥)", e.name))
                .unwrap_or_else(|| "Hush — Setup Required".to_string());
            button.setToolTip(Some(&NSString::from_str(&label)));
        }
    }

    fn switch_language(&mut self, code: &str, mtm: MainThreadMarker) {
        self.config.active_language = Some(code.to_string());
        let _ = save_config(&self.config);
        if let Some(asr) = &self.asr {
            asr.send(AsrCommand::LoadLanguage {
                code: code.to_string(),
            });
        }
        self.rebuild_menu(mtm);
    }

    fn handle_event(&mut self, event: UiEvent, mtm: MainThreadMarker) {
        match event {
            UiEvent::Hotkey(action) => match action {
                HotkeyAction::StartPushToTalk => {
                    if !self.recording {
                        self.start_dictation(false, mtm);
                    }
                }
                HotkeyAction::StartHandsFree => {
                    if !self.recording {
                        self.start_dictation(true, mtm);
                    } else {
                        // Upgraded from initial tap into hands-free mode.
                        self.hands_free = true;
                    }
                }
                HotkeyAction::StopPushToTalk => {
                    self.apply_stop_event(StopEvent::PushToTalkRelease);
                }
                HotkeyAction::StopHandsFree => {
                    self.apply_stop_event(StopEvent::HandsFreeStop);
                }
                HotkeyAction::Cancel => self.cancel_dictation(),
            },
            UiEvent::Asr(asr_ev) => match asr_ev {
                AsrEvent::LanguageReady { .. } => {
                    self.rebuild_menu(mtm);
                }
                AsrEvent::LanguageError { code, message } => {
                    eprintln!("[hush-asr] failed to load {code}: {message}");
                    self.rebuild_menu(mtm);
                }
                AsrEvent::ApplyDiff {
                    session_id,
                    backspaces,
                    mut append,
                } => {
                    if self.active_session_id == Some(session_id)
                        && self.focus_lost_session_id != Some(session_id)
                    {
                        if self.pending_leading_space && !append.is_empty() {
                            self.pending_leading_space = false;
                            if !append.starts_with(char::is_whitespace) {
                                append.insert(0, ' ');
                            }
                        }
                        if let Some(typer) = &self.typer {
                            typer.enqueue_diff_traced(
                                session_id,
                                backspaces,
                                append,
                                self.expected_app.clone(),
                                false,
                                self.active_trace,
                            );
                        }
                        if self.recording {
                            self.position_indicator(mtm);
                        }
                    }
                }
                AsrEvent::SilenceAutoStop { session_id } => {
                    self.apply_stop_event(StopEvent::SilenceAutoStop { session_id });
                }
                AsrEvent::MaxLengthStop { session_id } => {
                    self.apply_stop_event(StopEvent::MaxLengthStop { session_id });
                }
                AsrEvent::Final {
                    session_id,
                    backspaces,
                    mut append,
                    full_text,
                    press_enter,
                    had_text,
                } => {
                    if self.active_session_id != Some(session_id) {
                        return;
                    }
                    self.active_session_id = None;
                    let trace = self.active_trace.take();
                    let prepend_space = self.pending_leading_space;
                    self.pending_leading_space = false;
                    let expected = self.expected_app.take();
                    if had_text {
                        self.record_dictation(&full_text, mtm);
                    }
                    if self.focus_lost_session_id == Some(session_id) {
                        self.focus_lost_session_id = None;
                        if had_text {
                            copy_to_clipboard(&full_text);
                        }
                        self.hide_indicator();
                        return;
                    }
                    if prepend_space
                        && !append.is_empty()
                        && !append.starts_with(char::is_whitespace)
                    {
                        append.insert(0, ' ');
                    }
                    self.last_finalized_session = had_text.then(|| (session_id, full_text.clone()));
                    if let Some(typer) = &self.typer {
                        if had_text {
                            typer.set_session_transcript(session_id, full_text);
                        }
                        if backspaces > 0 || !append.is_empty() {
                            typer.enqueue_diff_traced(
                                session_id,
                                backspaces,
                                append,
                                expected.clone(),
                                true,
                                trace,
                            );
                        }
                        if press_enter && had_text && self.config.auto_enter_on_silence {
                            // Strictly FIFO-ordered after the final diff inside `hush-typer`.
                            typer.enqueue_enter(session_id, expected);
                        }
                    }
                    self.hide_indicator();
                }
                AsrEvent::Cancelled {
                    session_id,
                    backspaces_to_clear,
                } => {
                    if self.active_session_id == Some(session_id) {
                        self.active_session_id = None;
                        self.active_trace = None;
                        self.pending_leading_space = false;
                        let expected = self.expected_app.take();
                        let lost_focus = self.focus_lost_session_id == Some(session_id);
                        if lost_focus {
                            self.focus_lost_session_id = None;
                        }
                        if !lost_focus
                            && backspaces_to_clear > 0
                            && let Some(typer) = &self.typer
                        {
                            typer.enqueue_diff(
                                session_id,
                                backspaces_to_clear,
                                String::new(),
                                expected,
                            );
                        }
                        self.hide_indicator();
                    }
                }
            },
            UiEvent::FocusLost { session_id, copied } => {
                self.hide_indicator();
                if copied {
                    if self
                        .last_finalized_session
                        .as_ref()
                        .is_some_and(|(sid, _)| *sid == session_id)
                    {
                        self.last_finalized_session = None;
                    }
                    return;
                }
                if let Some((_, text)) = self
                    .last_finalized_session
                    .take_if(|(sid, _)| *sid == session_id)
                {
                    copy_to_clipboard(&text);
                } else if self.active_session_id == Some(session_id) {
                    self.focus_lost_session_id = Some(session_id);
                    if self.recording {
                        if let Some(hk) = &self.hotkey {
                            hk.reset_state();
                        }
                        self.stop_audio_pipeline();
                        if let Some(asr) = &self.asr {
                            asr.send(AsrCommand::FinishSession {
                                session_id,
                                press_enter: false,
                                reason: "focus_lost",
                            });
                        }
                    }
                }
            }
            UiEvent::DownloadProgress(p) => {
                if let Some(lw) = &self.lang_window {
                    let frac = if p.overall_total > 0 {
                        (p.overall_done as f64 / p.overall_total as f64).clamp(0.0, 1.0) * 100.0
                    } else {
                        0.0
                    };
                    lw.progress.setDoubleValue(frac);
                    let msg = match p.stage {
                        DownloadStage::Downloading => format!(
                            "Downloading {}… {} / {}",
                            p.file,
                            format_mb(p.bytes_done),
                            format_mb(p.bytes_total)
                        ),
                        DownloadStage::Decompressing => format!("Decompressing {}…", p.file),
                        DownloadStage::Done => format!("Installed {}", p.file),
                    };
                    lw.status_label.setStringValue(&NSString::from_str(&msg));
                }
            }
            UiEvent::DownloadFinished(res) => {
                self.downloading = false;
                match res {
                    Ok(new_cfg) => {
                        self.config = new_cfg;
                        self.selected_codes.clear();
                        if let (Some(code), Some(asr)) =
                            (self.config.active_language.as_deref(), &self.asr)
                        {
                            asr.send(AsrCommand::LoadLanguage {
                                code: code.to_string(),
                            });
                        }
                        self.rebuild_menu(mtm);
                        let close_onboarding =
                            self.lang_window.as_ref().is_some_and(|lw| lw.is_onboarding)
                                && self.config.active_language.is_some();
                        if close_onboarding {
                            if let Some(lw) = self.lang_window.take() {
                                lw.window.close();
                            }
                        } else if let Some(lw) = &self.lang_window {
                            lw.progress.setHidden(true);
                            lw.install_btn.setEnabled(true);
                            lw.status_label
                                .setStringValue(&NSString::from_str("Installed successfully."));
                            self.refresh_language_rows(mtm);
                        }
                    }
                    Err(err) => {
                        if let Some(lw) = &self.lang_window {
                            lw.progress.setHidden(true);
                            lw.install_btn.setEnabled(true);
                            lw.status_label
                                .setStringValue(&NSString::from_str(&format!("Error: {err}")));
                        }
                    }
                }
            }
        }
    }

    fn start_dictation(&mut self, hands_free: bool, mtm: MainThreadMarker) {
        if self.recording {
            return;
        }
        let Some(active_lang) = self.config.active_language.clone() else {
            self.open_language_window(mtm, true);
            return;
        };
        if !is_language_installed_in(&models_dir(), &active_lang) {
            self.open_language_window(mtm, true);
            return;
        }
        if mic_authorization_status() == MicAuth::NotDetermined {
            request_mic_permission();
        }

        let (capture, mut cons) = match AudioCapture::start() {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("[hush-audio] failed to start mic: {err}");
                if let Some(hk) = &self.hotkey {
                    hk.reset_state();
                }
                return;
            }
        };

        self.expected_app = capture_frontmost_app();
        self.pending_leading_space = !is_terminal_or_ide(
            self.expected_app
                .as_ref()
                .and_then(|a| a.bundle_id.as_deref()),
        ) && needs_leading_space();
        self.session_counter += 1;
        let session_id = self.session_counter;
        let trace = UtteranceTrace::start();
        self.active_session_id = Some(session_id);
        self.active_trace = Some(trace);
        self.focus_lost_session_id = None;
        self.last_finalized_session = None;
        self.recording = true;
        self.hands_free = hands_free;

        self.waveform_view
            .set_rms_handle(Some(capture.rms_handle()));
        self.audio = Some(capture);

        if let Some(asr) = &self.asr {
            let postprocess = PostProcessOptions {
                remove_fillers: self.config.remove_fillers,
                romanize_output: self.config.romanize_output,
                language_code: Some(active_lang),
                bundle_id: self.expected_app.as_ref().and_then(|a| a.bundle_id.clone()),
            };
            asr.send(AsrCommand::StartSession {
                session_id,
                postprocess,
                trace,
            });
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop_flag);
        // Drain lock-free ringbuf and push batches to the ASR worker thread.
        let pump_asr = self.asr_sender_handle();
        let join = thread::Builder::new()
            .name("hush-audio-pump".into())
            .spawn(move || {
                let mut batch = Vec::with_capacity(1024);
                while !stop_thread.load(Ordering::Acquire) {
                    while let Some(s) = cons.try_pop() {
                        batch.push(s);
                        if batch.len() >= 640 {
                            break;
                        }
                    }
                    if !batch.is_empty() {
                        let samples = std::mem::take(&mut batch);
                        batch.reserve(640);
                        pump_asr(AsrCommand::PushPcmI16 {
                            session_id,
                            samples,
                        });
                    } else {
                        thread::sleep(Duration::from_millis(12));
                    }
                }
                // Flush any remaining samples captured before stop.
                while let Some(s) = cons.try_pop() {
                    batch.push(s);
                }
                if !batch.is_empty() {
                    pump_asr(AsrCommand::PushPcmI16 {
                        session_id,
                        samples: batch,
                    });
                }
            })
            .ok();

        self.audio_pump = Some(AudioPumpHandle {
            stop: stop_flag,
            join,
        });

        self.show_indicator(mtm);
        self.start_waveform_timer();
    }

    fn asr_sender_handle(&self) -> impl Fn(AsrCommand) + Send + 'static {
        // Send commands back to the ASR worker via a lightweight channel on main-thread state?
        // Instead, forward via global command sender initialized in `run()`.
        let tx = ASR_CMD_TX.get().cloned();
        move |cmd| {
            if let Some(tx) = &tx {
                let _ = tx.send(cmd);
            }
        }
    }

    fn stop_audio_pipeline(&mut self) {
        self.stop_waveform_timer();
        if let Some(pump) = self.audio_pump.take() {
            pump.stop();
        }
        // Dropping `AudioCapture` closes the CoreAudio stream immediately so macOS
        // clears the orange mic indicator right away.
        if let Some(mut cap) = self.audio.take() {
            cap.stop();
        }
        self.waveform_view.set_rms_handle(None);
        self.recording = false;
        self.hands_free = false;
    }

    fn apply_stop_event(&mut self, event: StopEvent) {
        let Some(decision) = decide_stop(
            self.active_session_id,
            &mut self.recording,
            &mut self.hands_free,
            self.config.auto_enter_on_silence,
            event,
        ) else {
            return;
        };
        if decision.reset_hotkey
            && let Some(hk) = &self.hotkey
        {
            hk.reset_state();
        }
        self.stop_audio_pipeline();
        if let Some(session_id) = self.active_session_id {
            if let Some(asr) = &self.asr {
                asr.send(AsrCommand::FinishSession {
                    session_id,
                    press_enter: decision.press_enter,
                    reason: decision.reason,
                });
            }
        } else {
            self.hide_indicator();
        }
    }

    fn record_dictation(&mut self, text: &str, mtm: MainThreadMarker) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        self.recent_dictations.push_front(trimmed.to_string());
        self.recent_dictations.truncate(MAX_RECENT_DICTATIONS);
        self.rebuild_menu(mtm);
    }

    fn cancel_dictation(&mut self) {
        if !self.recording && self.active_session_id.is_none() {
            return;
        }
        self.stop_audio_pipeline();
        if let Some(session_id) = self.active_session_id.take() {
            self.active_trace = None;
            if self.focus_lost_session_id == Some(session_id) {
                self.focus_lost_session_id = None;
            }
            if let Some(asr) = &self.asr {
                asr.send(AsrCommand::CancelSession { session_id });
            }
        }
        self.expected_app = None;
        self.pending_leading_space = false;
        self.hide_indicator();
    }

    fn position_indicator(&self, mtm: MainThreadMarker) {
        let screens = NSScreen::screens(mtm);
        let Some(primary) = screens.firstObject() else {
            return;
        };
        let primary_h = primary.frame().size.height;
        let target_screen = NSScreen::mainScreen(mtm).unwrap_or(primary);
        let visible = target_screen.visibleFrame();

        let (mut x, mut y) = if let Some(ax) = focused_input_rect() {
            if ax.is_caret {
                let cx = ax.x + ax.width + 10.0;
                let cy = primary_h - (ax.y + ax.height / 2.0) - INDICATOR_H / 2.0;
                (cx, cy)
            } else {
                let bx = ax.x + ax.width - INDICATOR_W - 10.0;
                let ax_cy = if ax.height > 100.0 {
                    ax.y + ax.height - 22.0
                } else {
                    ax.y + ax.height / 2.0
                };
                let by = primary_h - ax_cy - INDICATOR_H / 2.0;
                (bx, by)
            }
        } else {
            let fx = visible.origin.x + (visible.size.width - INDICATOR_W) / 2.0;
            let fy = visible.origin.y + 24.0;
            (fx, fy)
        };

        // Keep the tiny animated icon clamped inside the visible screen bounds.
        let min_x = visible.origin.x + 6.0;
        let max_x = visible.origin.x + visible.size.width - INDICATOR_W - 6.0;
        let min_y = visible.origin.y + 6.0;
        let max_y = visible.origin.y + visible.size.height - INDICATOR_H - 6.0;
        x = x.clamp(min_x, max_x.max(min_x));
        y = y.clamp(min_y, max_y.max(min_y));

        self.indicator_panel.setFrame_display(
            NSRect::new(NSPoint::new(x, y), NSSize::new(INDICATOR_W, INDICATOR_H)),
            false,
        );
    }

    fn show_indicator(&self, mtm: MainThreadMarker) {
        self.position_indicator(mtm);
        self.indicator_panel.orderFrontRegardless();
    }

    fn hide_indicator(&mut self) {
        self.stop_waveform_timer();
        self.indicator_panel.orderOut(None);
    }

    fn start_waveform_timer(&mut self) {
        self.stop_waveform_timer();
        let timer = unsafe {
            NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                1.0 / 60.0,
                &self.handler,
                sel!(onWaveformTick:),
                None,
                true,
            )
        };
        self.waveform_timer = Some(timer);
    }

    fn stop_waveform_timer(&mut self) {
        if let Some(t) = self.waveform_timer.take() {
            t.invalidate();
        }
    }

    fn start_permission_watcher(&mut self) {
        if self.perm_timer.is_some() || is_accessibility_trusted() {
            return;
        }
        let timer = unsafe {
            NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                2.0,
                &self.handler,
                sel!(onPermissionTick:),
                None,
                true,
            )
        };
        self.perm_timer = Some(timer);
    }

    fn poll_permissions(&mut self, mtm: MainThreadMarker) {
        if self.hotkey.is_none() && is_accessibility_trusted() {
            self.start_hotkey_listener();
            if let Some(t) = self.perm_timer.take() {
                t.invalidate();
            }
            self.rebuild_menu(mtm);
        }
    }

    fn start_hotkey_listener(&mut self) {
        match HotkeyListener::start(|action| enqueue_ui_event(UiEvent::Hotkey(action))) {
            Ok(hk) => self.hotkey = Some(hk),
            Err(err) => eprintln!("[hush-hotkey] {err}"),
        }
    }

    // ---------- Language Manager / Onboarding ----------

    fn open_language_window(&mut self, mtm: MainThreadMarker, onboarding: bool) {
        if let Some(lw) = &self.lang_window {
            self.refresh_language_rows(mtm);
            lw.window.makeKeyAndOrderFront(None);
            NSApplication::sharedApplication(mtm).activate();
            return;
        }

        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable;
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                mtm.alloc(),
                NSRect::new(
                    NSPoint::new(0.0, 0.0),
                    NSSize::new(LANG_WIN_WIDTH, LANG_WIN_HEIGHT),
                ),
                style,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        let title = if onboarding {
            "Welcome to Hush — Choose Your Languages"
        } else {
            "Manage Languages"
        };
        window.setTitle(&NSString::from_str(title));
        unsafe {
            window.setReleasedWhenClosed(false);
        }
        window.center();

        let content = window.contentView().expect("window content view");

        let header = NSTextField::labelWithString(
            &NSString::from_str(if onboarding {
                "Pick the language(s) you dictate in. No models are bundled — only selected packs are downloaded."
            } else {
                "Add or remove TinyASR language packs. Related languages share one pack automatically."
            }),
            mtm,
        );
        header.setFrame(NSRect::new(
            NSPoint::new(20.0, LANG_WIN_HEIGHT - 44.0),
            NSSize::new(LANG_WIN_WIDTH - 40.0, 22.0),
        ));
        header.setFont(Some(&NSFont::systemFontOfSize(12.5)));
        header.setTextColor(Some(&NSColor::secondaryLabelColor()));
        content.addSubview(&header);

        let search_field = NSSearchField::initWithFrame(
            mtm.alloc(),
            NSRect::new(
                NSPoint::new(20.0, LANG_WIN_HEIGHT - 80.0),
                NSSize::new(LANG_WIN_WIDTH - 40.0, 28.0),
            ),
        );
        search_field.setPlaceholderString(Some(&NSString::from_str(
            "Search languages, scripts, or codes (e.g. English, Telugu, hi)…",
        )));
        unsafe {
            search_field.setTarget(Some(&*self.handler));
            search_field.setAction(Some(sel!(onSearchChanged:)));
        }
        content.addSubview(&search_field);

        let scroll_frame = NSRect::new(
            NSPoint::new(20.0, 92.0),
            NSSize::new(LANG_WIN_WIDTH - 40.0, LANG_WIN_HEIGHT - 184.0),
        );
        let scroll = NSScrollView::initWithFrame(mtm.alloc(), scroll_frame);
        scroll.setHasVerticalScroller(true);
        scroll.setBorderType(objc2_app_kit::NSBorderType::BezelBorder);
        let doc_view = FlippedView::new(
            mtm,
            NSRect::new(
                NSPoint::new(0.0, 0.0),
                NSSize::new(scroll_frame.size.width - 18.0, 100.0),
            ),
        );
        scroll.setDocumentView(Some(&doc_view));
        content.addSubview(&scroll);

        let summary_label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        summary_label.setFrame(NSRect::new(
            NSPoint::new(20.0, 58.0),
            NSSize::new(LANG_WIN_WIDTH - 190.0, 20.0),
        ));
        summary_label.setFont(Some(&NSFont::systemFontOfSize(12.0)));
        content.addSubview(&summary_label);

        let progress = NSProgressIndicator::initWithFrame(
            mtm.alloc(),
            NSRect::new(
                NSPoint::new(20.0, 32.0),
                NSSize::new(LANG_WIN_WIDTH - 190.0, 18.0),
            ),
        );
        progress.setStyle(NSProgressIndicatorStyle::Bar);
        progress.setIndeterminate(false);
        progress.setMinValue(0.0);
        progress.setMaxValue(100.0);
        progress.setHidden(true);
        content.addSubview(&progress);

        let status_label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        status_label.setFrame(NSRect::new(
            NSPoint::new(20.0, 12.0),
            NSSize::new(LANG_WIN_WIDTH - 190.0, 18.0),
        ));
        status_label.setFont(Some(&NSFont::systemFontOfSize(11.5)));
        status_label.setTextColor(Some(&NSColor::secondaryLabelColor()));
        content.addSubview(&status_label);

        let install_btn = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("Install Selected"),
                Some(&*self.handler),
                Some(sel!(onInstallSelected:)),
                mtm,
            )
        };
        install_btn.setFrame(NSRect::new(
            NSPoint::new(LANG_WIN_WIDTH - 155.0, 36.0),
            NSSize::new(135.0, 34.0),
        ));
        install_btn.setKeyEquivalent(&NSString::from_str("\r"));
        content.addSubview(&install_btn);

        window.makeKeyAndOrderFront(None);
        NSApplication::sharedApplication(mtm).activate();

        self.lang_window = Some(LanguageWindow {
            window,
            search_field,
            doc_view,
            summary_label,
            status_label,
            progress,
            install_btn,
            is_onboarding: onboarding,
        });
        self.refresh_language_rows(mtm);
    }

    fn set_search_query(&mut self, query: String, mtm: MainThreadMarker) {
        self.search_query = query;
        self.refresh_language_rows(mtm);
    }

    fn toggle_selection(&mut self, code: &str, checked: bool) {
        if checked {
            self.selected_codes.insert(code.to_string());
        } else {
            self.selected_codes.remove(code);
        }
        self.update_download_summary();
    }

    fn update_download_summary(&self) {
        let Some(lw) = &self.lang_window else {
            return;
        };
        let dir = models_dir();
        let selected: Vec<String> = self.selected_codes.iter().cloned().collect();
        let packs = deduplicate_packs_for_download(&dir, &selected);
        let total = total_download_bytes(&dir, &selected);
        let need_vad = !packs.is_empty() && !dir.join(VAD_LOCAL_FILE).is_file();

        let text = if packs.is_empty() {
            "Select one or more languages to download.".to_string()
        } else if need_vad {
            format!(
                "{} pack(s) + Silero VAD ({}) — {} total",
                packs.len(),
                format_mb(VAD_PACK_BYTES),
                format_mb(total)
            )
        } else {
            format!("{} pack(s) — {} total", packs.len(), format_mb(total))
        };
        lw.summary_label.setStringValue(&NSString::from_str(&text));
        lw.install_btn
            .setEnabled(!packs.is_empty() && !self.downloading);
    }

    fn refresh_language_rows(&self, mtm: MainThreadMarker) {
        let Some(lw) = &self.lang_window else {
            return;
        };
        let subviews = lw.doc_view.subviews();
        for view in subviews.iter() {
            view.removeFromSuperview();
        }

        let dir = models_dir();
        let q = self.search_query.trim().to_lowercase();
        let filtered: Vec<(usize, &_)> = LANGUAGES
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                q.is_empty()
                    || e.name.to_lowercase().contains(&q)
                    || e.native_name.to_lowercase().contains(&q)
                    || e.code.to_lowercase().contains(&q)
                    || e.pack_file.to_lowercase().contains(&q)
            })
            .collect();

        let row_h = 34.0;
        let width = lw.doc_view.frame().size.width;
        let total_h = (filtered.len() as f64 * row_h + 8.0).max(200.0);
        lw.doc_view.setFrameSize(NSSize::new(width, total_h));

        for (row_idx, (lang_idx, entry)) in filtered.iter().enumerate() {
            let y = row_idx as f64 * row_h + 4.0;
            let installed = is_pack_installed_in(&dir, entry.local_file);

            let checkbox = unsafe {
                NSButton::buttonWithTitle_target_action(
                    &NSString::from_str(&format!("{} — {}", entry.name, entry.native_name)),
                    Some(&*self.handler),
                    Some(sel!(onToggleLangCheckbox:)),
                    mtm,
                )
            };
            checkbox.setButtonType(NSButtonType::Switch);
            checkbox.setTag(*lang_idx as isize);
            checkbox.setFrame(NSRect::new(
                NSPoint::new(10.0, y + 4.0),
                NSSize::new(width - 210.0, 24.0),
            ));
            if installed {
                checkbox.setState(NSControlStateValueOn);
                checkbox.setEnabled(false);
            } else {
                checkbox.setState(if self.selected_codes.contains(entry.code) {
                    NSControlStateValueOn
                } else {
                    NSControlStateValueOff
                });
            }
            lw.doc_view.addSubview(&checkbox);

            let meta_text = if installed {
                "Installed".to_string()
            } else {
                format_mb(entry.pack_bytes)
            };
            let meta = NSTextField::labelWithString(&NSString::from_str(&meta_text), mtm);
            meta.setFrame(NSRect::new(
                NSPoint::new(width - 190.0, y + 7.0),
                NSSize::new(82.0, 18.0),
            ));
            meta.setFont(Some(&NSFont::systemFontOfSize(11.5)));
            meta.setTextColor(Some(&NSColor::secondaryLabelColor()));
            lw.doc_view.addSubview(&meta);

            if installed {
                let rm = unsafe {
                    NSButton::buttonWithTitle_target_action(
                        &NSString::from_str("Remove"),
                        Some(&*self.handler),
                        Some(sel!(onRemovePack:)),
                        mtm,
                    )
                };
                rm.setTag(*lang_idx as isize);
                rm.setFrame(NSRect::new(
                    NSPoint::new(width - 102.0, y + 3.0),
                    NSSize::new(84.0, 26.0),
                ));
                rm.setEnabled(!self.downloading);
                lw.doc_view.addSubview(&rm);
            }
        }

        let _ = &lw.search_field;
        self.update_download_summary();
    }

    fn delete_pack(&mut self, local_file: &str, mtm: MainThreadMarker) {
        let was_active_pack = self
            .config
            .active_language
            .as_deref()
            .and_then(find_language)
            .is_some_and(|e| e.local_file == local_file);
        if was_active_pack {
            if self.recording {
                self.cancel_dictation();
            }
            if let Some(asr) = &self.asr {
                asr.send(AsrCommand::Unload);
            }
        }
        match remove_pack(local_file) {
            Ok(cfg) => {
                self.config = cfg;
                if was_active_pack
                    && let (Some(next), Some(asr)) =
                        (self.config.active_language.as_deref(), &self.asr)
                {
                    asr.send(AsrCommand::LoadLanguage {
                        code: next.to_string(),
                    });
                }
                self.rebuild_menu(mtm);
                self.refresh_language_rows(mtm);
            }
            Err(err) => {
                if let Some(lw) = &self.lang_window {
                    lw.status_label
                        .setStringValue(&NSString::from_str(&format!("Remove error: {err}")));
                }
            }
        }
    }

    fn start_download(&mut self) {
        if self.downloading {
            return;
        }
        let selected: Vec<String> = self.selected_codes.iter().cloned().collect();
        if selected.is_empty() {
            return;
        }
        self.downloading = true;
        if let Some(lw) = &self.lang_window {
            lw.install_btn.setEnabled(false);
            lw.progress.setDoubleValue(0.0);
            lw.progress.setHidden(false);
            lw.status_label
                .setStringValue(&NSString::from_str("Starting download…"));
        }
        thread::Builder::new()
            .name("hush-download".into())
            .spawn(move || {
                let res = download_selected_languages(&selected, |progress| {
                    enqueue_ui_event(UiEvent::DownloadProgress(progress));
                });
                enqueue_ui_event(UiEvent::DownloadFinished(res));
            })
            .ok();
    }

    fn shutdown(&mut self) {
        self.stop_audio_pipeline();
        if let Some(t) = self.perm_timer.take() {
            t.invalidate();
        }
        if let Some(mut hk) = self.hotkey.take() {
            hk.stop();
        }
        if let Some(typer) = self.typer.take() {
            typer.shutdown();
        }
        if let Some(asr) = self.asr.take() {
            asr.shutdown();
        }
    }
}

/// Bridge allowing the audio pump thread to push PCM batches to the ASR worker without touching AppKit state.
static ASR_CMD_TX: OnceLock<std::sync::mpsc::Sender<AsrCommand>> = OnceLock::new();

fn build_indicator_panel(mtm: MainThreadMarker) -> (Retained<NSPanel>, Retained<WaveformView>) {
    let frame = NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(INDICATOR_W, INDICATOR_H),
    );
    let style = NSWindowStyleMask::NonactivatingPanel | NSWindowStyleMask::Borderless;
    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
        mtm.alloc(),
        frame,
        style,
        NSBackingStoreType::Buffered,
        false,
    );
    panel.setFloatingPanel(true);
    panel.setBecomesKeyOnlyIfNeeded(true);
    panel.setHidesOnDeactivate(false);
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));
    panel.setHasShadow(true);
    panel.setLevel(NSPopUpMenuWindowLevel);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary
            | NSWindowCollectionBehavior::Transient,
    );
    panel.setIgnoresMouseEvents(true);

    let bg = HudBackgroundView::new(mtm, frame);
    let waveform = WaveformView::new(
        mtm,
        NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(INDICATOR_W, INDICATOR_H),
        ),
    );
    bg.addSubview(&waveform);

    panel.setContentView(Some(&bg));
    panel.orderOut(None);
    (panel, waveform)
}

fn show_missing_permissions_alert(mtm: MainThreadMarker, missing_ax: bool, missing_mic: bool) {
    let mut lines = Vec::new();
    if missing_mic {
        lines.push("• Microphone — required to capture speech locally.");
    }
    if missing_ax {
        lines.push("• Accessibility — required for the Right Option hotkey and Cmd+V paste.");
    }
    let alert = NSAlert::new(mtm);
    alert.setAlertStyle(NSAlertStyle::Informational);
    alert.setMessageText(&NSString::from_str("Hush Permissions Needed"));
    alert.setInformativeText(&NSString::from_str(&format!(
        "Grant these permissions in System Settings:\n\n{}",
        lines.join("\n")
    )));
    alert.addButtonWithTitle(&NSString::from_str("Open Settings"));
    alert.addButtonWithTitle(&NSString::from_str("Later"));
    let resp = alert.runModal();
    if resp == objc2_app_kit::NSAlertFirstButtonReturn {
        if missing_ax {
            let _ = prompt_accessibility_permission();
            open_system_settings(
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
            );
        }
        if missing_mic {
            open_system_settings(
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone",
            );
        }
    }
}

/// Launch the native macOS menu-bar app event loop.
pub fn run() {
    let mtm = MainThreadMarker::new().expect("Hush UI must start on the main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let handler = ActionHandler::new(mtm);
    let status_item =
        NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
    if let Some(button) = status_item.button(mtm) {
        if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
            &NSString::from_str("waveform"),
            Some(&NSString::from_str("Hush")),
        ) {
            img.setTemplate(true);
            button.setImage(Some(&img));
        } else {
            button.setTitle(&NSString::from_str("Hush"));
        }
    }

    let (indicator_panel, waveform_view) = build_indicator_panel(mtm);

    // Spawn the ASR worker and expose its cloneable sender so the audio pump thread
    // pushes PCM batches directly with zero extra hops.
    let _ = ensure_dictionary_file();
    if let Err(err) = ensure_launch_agent_env() {
        eprintln!("[hush-login] {err}");
    }
    let mut config = load_config();
    let asr = AsrWorker::spawn(|ev| enqueue_ui_event(UiEvent::Asr(ev)));
    let _ = ASR_CMD_TX.set(asr.sender());
    let typer = TypeWorker::spawn(config.typing_speed, |session_id, copied| {
        enqueue_ui_event(UiEvent::FocusLost { session_id, copied });
    });
    typer.set_paste_fallback_chars(config.paste_fallback_chars);

    let dir = models_dir();
    let installed = installed_languages_in(&dir);
    if config
        .active_language
        .as_deref()
        .is_none_or(|c| !is_language_installed_in(&dir, c))
    {
        config.active_language = installed.first().map(|e| e.code.to_string());
    }

    let mut state = AppState {
        handler,
        status_item,
        indicator_panel,
        waveform_view,
        lang_window: None,
        config,
        asr: Some(asr),
        typer: Some(typer),
        hotkey: None,
        recording: false,
        hands_free: false,
        session_counter: 0,
        active_session_id: None,
        active_trace: None,
        focus_lost_session_id: None,
        last_finalized_session: None,
        recent_dictations: VecDeque::new(),
        expected_app: None,
        pending_leading_space: false,
        audio: None,
        audio_pump: None,
        waveform_timer: None,
        perm_timer: None,
        search_query: String::new(),
        selected_codes: BTreeSet::new(),
        downloading: false,
    };

    if let (Some(active), Some(asr)) = (state.config.active_language.as_deref(), &state.asr) {
        asr.send(AsrCommand::LoadLanguage {
            code: active.to_string(),
        });
    }

    state.rebuild_menu(mtm);

    // Check Microphone and Accessibility permissions on startup.
    let mic_status = mic_authorization_status();
    if mic_status == MicAuth::NotDetermined {
        request_mic_permission();
    }
    let ax_ok = is_accessibility_trusted();
    if ax_ok {
        state.start_hotkey_listener();
    } else {
        state.start_permission_watcher();
    }

    // Open onboarding window if no language pack is installed yet.
    if installed.is_empty() {
        state.open_language_window(mtm, true);
    } else if !ax_ok || mic_status == MicAuth::Denied {
        show_missing_permissions_alert(mtm, !ax_ok, mic_status == MicAuth::Denied);
    }

    APP_STATE.with(|slot| {
        *slot.borrow_mut() = Some(state);
    });

    app.run();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hotkey::HotkeyStateMachine;
    use std::time::Instant;

    #[test]
    fn launch_agent_plist_sets_malloc_large_cache_zero() {
        let plist = render_launch_agent_plist("/Applications/Hush & Co.app/Contents/MacOS/hush");
        assert!(plist.contains("<string>com.saikumargudelly.hush</string>"));
        assert!(
            plist.contains("<string>/Applications/Hush &amp; Co.app/Contents/MacOS/hush</string>")
        );
        assert!(plist.contains("<key>EnvironmentVariables</key>"));
        assert!(plist.contains("<key>MallocLargeCache</key>"));
        assert!(plist.contains("<string>0</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(plist.contains("<key>KeepAlive</key>\n    <false/>"));
    }

    #[test]
    fn ensure_launch_agent_upgrades_legacy_plist_and_skips_current() {
        let tmp = std::env::temp_dir().join(format!("hush-plist-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let plist_path = tmp.join("com.saikumargudelly.hush.plist");

        // Absent plist is untouched (Launch at Login disabled).
        assert!(
            !ensure_launch_agent_has_malloc_env_at(&plist_path, "/Applications/Hush.app/hush")
                .unwrap()
        );
        assert!(!plist_path.exists());

        // Legacy plist without EnvironmentVariables is rewritten while preserving ProgramArguments.
        let legacy = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.saikumargudelly.hush</string>
    <key>ProgramArguments</key>
    <array>
        <string>/Applications/Hush &amp; Dev.app/Contents/MacOS/hush</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
</dict>
</plist>
"#;
        fs::write(&plist_path, legacy).unwrap();
        assert!(ensure_launch_agent_has_malloc_env_at(&plist_path, "/other/path/hush").unwrap());
        let upgraded = fs::read_to_string(&plist_path).unwrap();
        assert!(plist_has_malloc_large_cache_zero(&upgraded));
        assert!(
            upgraded
                .contains("<string>/Applications/Hush &amp; Dev.app/Contents/MacOS/hush</string>")
        );

        // Already up-to-date plist is not rewritten.
        assert!(!ensure_launch_agent_has_malloc_env_at(&plist_path, "/other/path/hush").unwrap());

        // Plist with wrong value or decoy <string>0</string> outside EnvironmentVariables is upgraded.
        let wrong_val = upgraded.replace("<string>0</string>", "<string>1</string>");
        fs::write(&plist_path, wrong_val).unwrap();
        assert!(ensure_launch_agent_has_malloc_env_at(&plist_path, "/other/path/hush").unwrap());
        assert!(plist_has_malloc_large_cache_zero(
            &fs::read_to_string(&plist_path).unwrap()
        ));

        let decoy = format!("{legacy}<string>0</string>\n");
        fs::write(&plist_path, decoy).unwrap();
        assert!(!plist_has_malloc_large_cache_zero(
            &fs::read_to_string(&plist_path).unwrap()
        ));
        assert!(ensure_launch_agent_has_malloc_env_at(&plist_path, "/other/path/hush").unwrap());
        assert!(plist_has_malloc_large_cache_zero(
            &fs::read_to_string(&plist_path).unwrap()
        ));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn max_length_stop_in_hands_free_never_presses_enter_and_ignores_later_stop() {
        let mut recording = true;
        let mut hands_free = true;

        assert_eq!(
            decide_stop(
                Some(11),
                &mut recording,
                &mut hands_free,
                true,
                StopEvent::MaxLengthStop { session_id: 11 },
            ),
            Some(StopDecision {
                reset_hotkey: true,
                press_enter: false,
                reason: "max_length",
            })
        );
        assert!(!recording);
        assert!(!hands_free);
        assert_eq!(
            decide_stop(
                Some(11),
                &mut recording,
                &mut hands_free,
                true,
                StopEvent::HandsFreeStop,
            ),
            None
        );
    }

    #[test]
    fn max_length_stop_in_push_to_talk_stops_once_never_presses_enter_and_resets_hotkey() {
        let mut sm = HotkeyStateMachine::new();
        let t0 = Instant::now();
        assert_eq!(
            sm.on_right_option_down(t0),
            Some(HotkeyAction::StartPushToTalk)
        );
        let mut recording = true;
        let mut hands_free = false;

        // Cap hits while Right Option is still held.
        let decision = decide_stop(
            Some(5),
            &mut recording,
            &mut hands_free,
            true,
            StopEvent::MaxLengthStop { session_id: 5 },
        );
        assert_eq!(
            decision,
            Some(StopDecision {
                reset_hotkey: true,
                press_enter: false,
                reason: "max_length",
            })
        );
        if decision.is_some_and(|d| d.reset_hotkey) {
            sm.reset();
        }
        assert!(!recording);

        // Releasing Right Option later must neither emit StopPushToTalk nor finish twice.
        assert_eq!(sm.on_right_option_up(t0 + Duration::from_secs(125)), None);
        assert_eq!(
            decide_stop(
                Some(5),
                &mut recording,
                &mut hands_free,
                true,
                StopEvent::PushToTalkRelease,
            ),
            None
        );

        // Next press starts a fresh dictation session cleanly.
        assert_eq!(
            sm.on_right_option_down(t0 + Duration::from_secs(126)),
            Some(HotkeyAction::StartPushToTalk)
        );
    }

    #[test]
    fn silence_auto_stop_respects_mode_stale_ids_and_release_race() {
        // Push-to-talk ignores SilenceAutoStop.
        let mut recording = true;
        let mut hands_free = false;
        assert_eq!(
            decide_stop(
                Some(9),
                &mut recording,
                &mut hands_free,
                true,
                StopEvent::SilenceAutoStop { session_id: 9 },
            ),
            None
        );
        assert!(recording);

        // Release racing ahead of MaxLengthStop prevents a second finish.
        assert_eq!(
            decide_stop(
                Some(9),
                &mut recording,
                &mut hands_free,
                true,
                StopEvent::PushToTalkRelease,
            ),
            Some(StopDecision {
                reset_hotkey: false,
                press_enter: false,
                reason: "ptt_release",
            })
        );
        assert_eq!(
            decide_stop(
                Some(9),
                &mut recording,
                &mut hands_free,
                true,
                StopEvent::MaxLengthStop { session_id: 9 },
            ),
            None
        );

        // Hands-free honors auto_enter_on_silence on SilenceAutoStop, and ignores stale session IDs.
        let mut recording = true;
        let mut hands_free = true;
        assert_eq!(
            decide_stop(
                Some(12),
                &mut recording,
                &mut hands_free,
                true,
                StopEvent::MaxLengthStop { session_id: 11 },
            ),
            None
        );
        assert_eq!(
            decide_stop(
                Some(12),
                &mut recording,
                &mut hands_free,
                true,
                StopEvent::SilenceAutoStop { session_id: 11 },
            ),
            None
        );
        assert_eq!(
            decide_stop(
                Some(12),
                &mut recording,
                &mut hands_free,
                true,
                StopEvent::SilenceAutoStop { session_id: 12 },
            ),
            Some(StopDecision {
                reset_hotkey: true,
                press_enter: true,
                reason: "silence",
            })
        );
    }
}
