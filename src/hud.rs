use std::cell::RefCell;
use std::collections::{BTreeSet, VecDeque};
use std::ffi::c_void;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject, Bool, NSObject};
use objc2::{DefinedClass, Encode, Encoding, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAlert, NSAlertStyle, NSApplication, NSApplicationActivationPolicy, NSBackingStoreType,
    NSButton, NSButtonType, NSColor, NSControlStateValueOff, NSControlStateValueOn, NSFont,
    NSImage, NSMenu, NSMenuItem, NSPanel, NSPopUpMenuWindowLevel, NSProgressIndicator,
    NSProgressIndicatorStyle, NSScreen, NSScrollView, NSSearchField, NSStatusBar, NSStatusItem,
    NSTextField, NSVariableStatusItemLength, NSView, NSWindow, NSWindowCollectionBehavior,
    NSWindowStyleMask, NSWorkspace,
};
use objc2_foundation::{
    MainThreadMarker, NSPoint, NSProcessInfo, NSRect, NSSize, NSString, NSTimer, NSURL,
};
use ringbuf::traits::Consumer;

use crate::asr::{AsrCommand, AsrEvent, AsrWorker};
use crate::audio::{AudioCapture, list_input_devices, resolve_active_mic, select_input_device};
use crate::diag::UtteranceTrace;
use crate::hotkey::{
    HotkeyAction, HotkeyListener, is_accessibility_trusted, prompt_accessibility_permission,
};
use crate::inject::{
    ActiveApp, CaretContext, ContinuationState, MAX_CONTINUATION_SUFFIX_CHARS, TypeWorker,
    apply_continuation_join, capture_caret_context, capture_frontmost_app, copy_to_clipboard,
    focused_input_rect, is_continuation_match, tail_chars,
};
use crate::models_manifest::{
    AppConfig, DownloadProgress, DownloadStage, LANGUAGES, VAD_LOCAL_FILE, VAD_PACK_BYTES,
    deduplicate_packs_for_download, download_selected_languages, find_language, format_mb,
    installed_languages_in, is_language_installed_in, is_pack_installed_in, load_config,
    models_dir, remove_pack, save_config, total_download_bytes,
};
use crate::postprocess::{
    PostProcessOptions, ensure_dictionary_file, is_chat_app, is_terminal_or_ide,
};
use crate::updates::{ReleaseInfo, check_latest_release};

const INDICATOR_W: f64 = 68.0;
const INDICATOR_H: f64 = 24.0;
const LANG_WIN_WIDTH: f64 = 580.0;
const LANG_WIN_HEIGHT: f64 = 520.0;
const MAX_RECENT_DICTATIONS: usize = 5;
const LAUNCH_AGENT_LABEL: &str = "com.saikumargudelly.hush";

#[cfg(debug_assertions)]
fn debug_save_clips_dir() -> Option<PathBuf> {
    let val = std::env::var_os("HUSH_DEBUG_SAVE_CLIPS_DIR")?;
    if val.is_empty() {
        return None;
    }
    Some(PathBuf::from(val))
}

#[cfg(debug_assertions)]
fn write_wav_pcm16(
    path: &std::path::Path,
    samples: &[i16],
    sample_rate: u32,
) -> std::io::Result<()> {
    use std::io::Write;
    let data_len = (samples.len() as u32)
        .checked_mul(2)
        .ok_or_else(|| std::io::Error::other("clip exceeds WAV size limit"))?;
    let riff_len = 36u32
        .checked_add(data_len)
        .ok_or_else(|| std::io::Error::other("clip exceeds RIFF size limit"))?;
    let mut file = fs::File::create(path)?;
    file.write_all(b"RIFF")?;
    file.write_all(&riff_len.to_le_bytes())?;
    file.write_all(b"WAVE")?;
    file.write_all(b"fmt ")?;
    file.write_all(&16u32.to_le_bytes())?; // PCM fmt chunk size
    file.write_all(&1u16.to_le_bytes())?; // PCM format
    file.write_all(&1u16.to_le_bytes())?; // mono
    file.write_all(&sample_rate.to_le_bytes())?;
    file.write_all(&(sample_rate * 2).to_le_bytes())?; // byte rate
    file.write_all(&2u16.to_le_bytes())?; // block align
    file.write_all(&16u16.to_le_bytes())?; // bits per sample
    file.write_all(b"data")?;
    file.write_all(&data_len.to_le_bytes())?;
    for &s in samples {
        file.write_all(&s.to_le_bytes())?;
    }
    Ok(())
}

#[cfg(debug_assertions)]
fn save_debug_clip_and_manifest(
    dir: &std::path::Path,
    session_id: u64,
    lang: &str,
    samples: &[i16],
) {
    use std::io::Write;
    static MANIFEST_LOCK: Mutex<()> = Mutex::new(());

    if let Err(err) = fs::create_dir_all(dir) {
        eprintln!("[hush-clip] create {}: {err}", dir.display());
        return;
    }
    let ts_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let safe_lang: String = lang
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    let filename = format!("clip-{session_id:04}-{safe_lang}-{ts_ms}.wav");
    let wav_path = dir.join(&filename);
    if let Err(err) = write_wav_pcm16(&wav_path, samples, 16_000) {
        eprintln!("[hush-clip] write {}: {err}", wav_path.display());
        return;
    }
    let Ok(_guard) = MANIFEST_LOCK.lock() else {
        return;
    };
    let manifest_path = dir.join("manifest.toml");
    let mut file = match fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&manifest_path)
    {
        Ok(f) => f,
        Err(err) => {
            eprintln!("[hush-clip] open {}: {err}", manifest_path.display());
            return;
        }
    };
    let escaped_file = filename.replace('\\', "\\\\").replace('"', "\\\"");
    let escaped_lang = lang.replace('\\', "\\\\").replace('"', "\\\"");
    if let Err(err) = write!(
        file,
        "\n[[case]]\naudio = \"{escaped_file}\"\nref = \"\"\nlang = \"{escaped_lang}\"\ntag = \"\"\n"
    ) {
        eprintln!("[hush-clip] append {}: {err}", manifest_path.display());
        return;
    }
    eprintln!(
        "[hush-clip] saved {} ({:.2}s)",
        wav_path.display(),
        samples.len() as f64 / 16_000.0
    );
}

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
    Hotkey(HotkeyAction, Instant),
    Asr(AsrEvent),
    FocusLost {
        session_id: u64,
        copied: bool,
    },
    DownloadProgress(DownloadProgress),
    DownloadFinished(Result<AppConfig, String>),
    UpdateCheckFinished {
        manual: bool,
        result: Result<Option<ReleaseInfo>, String>,
    },
    ShowOnboardingPermissions,
}

enum PendingAlert {
    Permissions { missing_ax: bool, missing_mic: bool },
    UpToDate,
    UpdateError(String),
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

        let mut alerts = Vec::new();
        APP_STATE.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                for ev in events {
                    if let Some(alert) = state.handle_event(ev, mtm) {
                        alerts.push(alert);
                    }
                }
            }
        });
        for alert in alerts {
            match alert {
                PendingAlert::Permissions {
                    missing_ax,
                    missing_mic,
                } => show_missing_permissions_alert(mtm, missing_ax, missing_mic),
                PendingAlert::UpToDate => show_update_status_alert(
                    mtm,
                    "You’re Up to Date",
                    &format!("Hush v{} is the latest version.", env!("CARGO_PKG_VERSION")),
                ),
                PendingAlert::UpdateError(err) => show_update_status_alert(
                    mtm,
                    "Update Check Failed",
                    &format!("Could not check for updates:\n\n{err}"),
                ),
            }
        }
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

// ---------- CoreAnimation / HUD Indicator ----------

#[link(name = "QuartzCore", kind = "framework")]
unsafe extern "C" {}

#[repr(C)]
struct CGColor {
    _private: [u8; 0],
}

unsafe impl objc2::RefEncode for CGColor {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("CGColor", &[]));
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGColorCreateSRGB(red: f64, green: f64, blue: f64, alpha: f64) -> *mut CGColor;
    fn CGColorRelease(color: *mut CGColor);
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CATransform3D {
    m11: f64,
    m12: f64,
    m13: f64,
    m14: f64,
    m21: f64,
    m22: f64,
    m23: f64,
    m24: f64,
    m31: f64,
    m32: f64,
    m33: f64,
    m34: f64,
    m41: f64,
    m42: f64,
    m43: f64,
    m44: f64,
}

impl CATransform3D {
    fn scale(s: f64) -> Self {
        Self {
            m11: s,
            m12: 0.0,
            m13: 0.0,
            m14: 0.0,
            m21: 0.0,
            m22: s,
            m23: 0.0,
            m24: 0.0,
            m31: 0.0,
            m32: 0.0,
            m33: 1.0,
            m34: 0.0,
            m41: 0.0,
            m42: 0.0,
            m43: 0.0,
            m44: 1.0,
        }
    }
}

unsafe impl Encode for CATransform3D {
    const ENCODING: Encoding = Encoding::Struct(
        "CATransform3D",
        &[
            f64::ENCODING,
            f64::ENCODING,
            f64::ENCODING,
            f64::ENCODING,
            f64::ENCODING,
            f64::ENCODING,
            f64::ENCODING,
            f64::ENCODING,
            f64::ENCODING,
            f64::ENCODING,
            f64::ENCODING,
            f64::ENCODING,
            f64::ENCODING,
            f64::ENCODING,
            f64::ENCODING,
            f64::ENCODING,
        ],
    );
}

struct OwnedCgColor(*mut CGColor);

impl OwnedCgColor {
    fn srgb(rgb: [f64; 3], alpha: f64) -> Self {
        let ptr = unsafe { CGColorCreateSRGB(rgb[0], rgb[1], rgb[2], alpha) };
        Self(ptr)
    }

    fn as_ptr(&self) -> *const CGColor {
        self.0
    }
}

impl Drop for OwnedCgColor {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CGColorRelease(self.0) };
        }
    }
}

const HUD_PARTICLE_COUNT: usize = 36;
const HUD_CURSOR_X: f64 = 57.0;
const HUD_CURSOR_STEM_W: f64 = 1.25;
const HUD_CURSOR_STEM_H: f64 = 9.6;
const HUD_CURSOR_SERIF_W: f64 = 4.2;
const HUD_CURSOR_SERIF_H: f64 = 1.1;
const HUD_SPEAK_ON_TARGET: f32 = 0.08;
const HUD_SPEAK_HOLD_TARGET: f32 = 0.05;
const HUD_PAUSE_DELAY_SECS: f32 = 0.32;
const HUD_APPEAR_SECS: f32 = 0.120;
const HUD_DISMISS_SECS: f32 = 0.100;
const HUD_APPEAR_START_SCALE: f32 = 0.90;
const HUD_DISMISS_END_SCALE: f32 = 0.92;

// Midnight-navy capsule (#0f1020) with soft sky/lavender particles for Push-to-Talk
// (#8cc4ff / #c7b5ff) and warm amber-peach / rose-lavender for Hands-Free (#ffbe8a / #f4a8d0).
const CAPSULE_BG: [f64; 3] = [
    0x0F as f64 / 255.0,
    0x10 as f64 / 255.0,
    0x20 as f64 / 255.0,
];
const PTT_PRIMARY: [f64; 3] = [
    0x8C as f64 / 255.0,
    0xC4 as f64 / 255.0,
    0xFF as f64 / 255.0,
];
const PTT_SECONDARY: [f64; 3] = [
    0xC7 as f64 / 255.0,
    0xB5 as f64 / 255.0,
    0xFF as f64 / 255.0,
];
const PTT_CURSOR: [f64; 3] = [
    0xF4 as f64 / 255.0,
    0xF8 as f64 / 255.0,
    0xFF as f64 / 255.0,
];
const PTT_RIM: [f64; 3] = [1.0, 1.0, 1.0];

const HF_PRIMARY: [f64; 3] = [
    0xFF as f64 / 255.0,
    0xBE as f64 / 255.0,
    0x8A as f64 / 255.0,
];
const HF_SECONDARY: [f64; 3] = [
    0xF4 as f64 / 255.0,
    0xA8 as f64 / 255.0,
    0xD0 as f64 / 255.0,
];
const HF_CURSOR: [f64; 3] = [
    0xFF as f64 / 255.0,
    0xF6 as f64 / 255.0,
    0xEE as f64 / 255.0,
];
const HF_RIM: [f64; 3] = [1.0, 0.84, 0.70];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HudMode {
    Hidden,
    Listening,
    HandsFree,
    Processing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HudStage {
    Idle,
    Speaking,
    Pause,
    Transcribing,
}

#[derive(Debug, Clone, Copy)]
struct ParticleSeed {
    h0: f32,
    h1: f32,
    h2: f32,
    h3: f32,
    h4: f32,
    h5: f32,
    h6: f32,
    is_secondary: bool,
}

#[derive(Debug, Clone, Copy)]
struct ParticleSnapshot {
    x: f64,
    y: f64,
    r: f64,
    opacity: f32,
    is_secondary: bool,
}

#[derive(Debug, Clone, Copy)]
struct HudFrameSnapshot {
    visible: bool,
    alpha: f64,
    scale: f64,
    rim_color: [f64; 3],
    rim_alpha: f64,
    primary_color: [f64; 3],
    secondary_color: [f64; 3],
    cursor_color: [f64; 3],
    cursor_opacity: f32,
    particles: [ParticleSnapshot; HUD_PARTICLE_COUNT],
}

fn dust_hash(n: f32) -> f32 {
    let v = (n * 91.7).sin() * 4375.5;
    v - v.floor()
}

fn make_particle_seeds() -> [ParticleSeed; HUD_PARTICLE_COUNT] {
    let mut seeds = [ParticleSeed {
        h0: 0.0,
        h1: 0.0,
        h2: 0.0,
        h3: 0.0,
        h4: 0.0,
        h5: 0.0,
        h6: 0.0,
        is_secondary: false,
    }; HUD_PARTICLE_COUNT];
    for (j, seed) in seeds.iter_mut().enumerate() {
        let jf = j as f32;
        *seed = ParticleSeed {
            h0: dust_hash(jf),
            h1: dust_hash(jf + 1.0),
            h2: dust_hash(jf + 2.0),
            h3: dust_hash(jf + 3.0),
            h4: dust_hash(jf + 4.0),
            h5: dust_hash(jf + 5.0),
            h6: dust_hash(jf + 7.0),
            is_secondary: j.is_multiple_of(3),
        };
    }
    seeds
}

fn ease_out_cubic(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u
}

fn lerp_f64(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

fn lerp_rgb(a: [f64; 3], b: [f64; 3], t: f64) -> [f64; 3] {
    let k = t.clamp(0.0, 1.0);
    [
        lerp_f64(a[0], b[0], k),
        lerp_f64(a[1], b[1], k),
        lerp_f64(a[2], b[2], k),
    ]
}

struct HudAnimState {
    mode: HudMode,
    stage: HudStage,
    dismissing: bool,
    alpha: f32,
    scale: f32,
    transition_t: f32,
    transition_start_alpha: f32,
    transition_start_scale: f32,
    smoothed_rms: f32,
    has_spoken: bool,
    since_speech: f32,
    mode_blend: f32,
    // Convex blend weights for [Idle, Speaking, Pause, Transcribing]; always sum to 1.0.
    stage_w: [f32; 4],
    time: f32,
    orb_time: f32,
    pause_time: f32,
    trans_time: f32,
    seeds: [ParticleSeed; HUD_PARTICLE_COUNT],
    last_tick: Option<Instant>,
}

impl HudAnimState {
    fn new() -> Self {
        Self {
            mode: HudMode::Hidden,
            stage: HudStage::Idle,
            dismissing: false,
            alpha: 0.0,
            scale: HUD_APPEAR_START_SCALE,
            transition_t: 1.0,
            transition_start_alpha: 0.0,
            transition_start_scale: HUD_APPEAR_START_SCALE,
            smoothed_rms: 0.0,
            has_spoken: false,
            since_speech: 0.0,
            mode_blend: 0.0,
            stage_w: [1.0, 0.0, 0.0, 0.0],
            time: 0.0,
            orb_time: 0.0,
            pause_time: 0.0,
            trans_time: 0.0,
            seeds: make_particle_seeds(),
            last_tick: None,
        }
    }

    fn begin_show(&mut self, mode: HudMode, now: Instant) {
        let resuming = self.mode != HudMode::Hidden;
        if resuming {
            self.transition_start_alpha = self.alpha;
            self.transition_start_scale = self.scale;
        } else {
            self.alpha = 0.0;
            self.scale = HUD_APPEAR_START_SCALE;
            self.transition_start_alpha = 0.0;
            self.transition_start_scale = HUD_APPEAR_START_SCALE;
            self.smoothed_rms = 0.0;
            self.time = 0.0;
            self.orb_time = 0.0;
            self.pause_time = 0.0;
            self.trans_time = 0.0;
            self.mode_blend = if mode == HudMode::HandsFree { 1.0 } else { 0.0 };
        }
        self.mode = mode;
        self.stage = HudStage::Idle;
        self.stage_w = [1.0, 0.0, 0.0, 0.0];
        self.has_spoken = false;
        self.since_speech = 0.0;
        self.dismissing = false;
        self.transition_t = 0.0;
        self.last_tick = Some(now);
    }

    fn set_mode(&mut self, mode: HudMode) {
        if self.mode == HudMode::Hidden || self.dismissing {
            return;
        }
        self.mode = mode;
        if mode == HudMode::Processing {
            self.stage = HudStage::Transcribing;
        }
    }

    /// Returns `true` if a fade-out transition is now running.
    fn begin_dismiss(&mut self, now: Instant) -> bool {
        if self.mode == HudMode::Hidden {
            return false;
        }
        if !self.dismissing {
            self.dismissing = true;
            self.transition_t = 0.0;
            self.transition_start_alpha = self.alpha;
            self.transition_start_scale = self.scale;
            self.last_tick = Some(now);
        }
        true
    }

    fn reset_hidden(&mut self) {
        *self = Self::new();
    }

    fn advance(&mut self, raw_rms: f32, now: Instant) -> HudFrameSnapshot {
        let dt = self
            .last_tick
            .map(|prev| now.saturating_duration_since(prev).as_secs_f32())
            .unwrap_or(1.0 / 60.0)
            .clamp(0.001, 0.05);
        self.last_tick = Some(now);

        if self.mode == HudMode::Hidden {
            return self.snapshot();
        }

        if self.dismissing {
            self.transition_t = (self.transition_t + dt / HUD_DISMISS_SECS).min(1.0);
            let e = ease_out_cubic(self.transition_t);
            self.alpha = self.transition_start_alpha * (1.0 - e);
            self.scale = self.transition_start_scale
                + (HUD_DISMISS_END_SCALE - self.transition_start_scale) * e;
            if self.transition_t >= 1.0 {
                self.reset_hidden();
                return self.snapshot();
            }
        } else if self.transition_t < 1.0 {
            self.transition_t = (self.transition_t + dt / HUD_APPEAR_SECS).min(1.0);
            let e = ease_out_cubic(self.transition_t);
            self.alpha = self.transition_start_alpha + (1.0 - self.transition_start_alpha) * e;
            self.scale = self.transition_start_scale + (1.0 - self.transition_start_scale) * e;
        } else {
            self.alpha = 1.0;
            self.scale = 1.0;
        }

        // Smooth mode tint shift (Sky/Lavender <-> Soft Amber/Rose); Processing preserves prior tint.
        let target_mode_blend = match self.mode {
            HudMode::Listening => Some(0.0),
            HudMode::HandsFree => Some(1.0),
            HudMode::Processing | HudMode::Hidden => None,
        };
        if let Some(target_mb) = target_mode_blend {
            let mb_coeff = 1.0 - (-14.0 * dt).exp();
            self.mode_blend += (target_mb - self.mode_blend) * mb_coeff;
        }

        // Quiet laptop-mic curve with frame-rate-independent fast attack / smooth decay.
        let target_rms = if self.mode == HudMode::Processing || self.dismissing {
            0.0
        } else {
            ((raw_rms - 0.004).max(0.0) * 10.5).clamp(0.0, 1.0)
        };
        let rms_rate = if target_rms > self.smoothed_rms {
            24.0
        } else {
            7.5
        };
        let rms_coeff = 1.0 - (-rms_rate * dt).exp();
        self.smoothed_rms += (target_rms - self.smoothed_rms) * rms_coeff;
        if target_rms == 0.0 && self.smoothed_rms < 0.004 {
            self.smoothed_rms = 0.0;
        }

        // Derive distinct visual stage: Idle -> Speaking <-> Pause -> Transcribing.
        if !self.dismissing {
            if self.mode == HudMode::Processing {
                self.stage = HudStage::Transcribing;
            } else if target_rms >= HUD_SPEAK_ON_TARGET {
                self.has_spoken = true;
                self.since_speech = 0.0;
                self.stage = HudStage::Speaking;
            } else if self.has_spoken {
                if target_rms < HUD_SPEAK_HOLD_TARGET {
                    self.since_speech += dt;
                }
                self.stage = if self.since_speech >= HUD_PAUSE_DELAY_SECS {
                    HudStage::Pause
                } else {
                    HudStage::Speaking
                };
            } else {
                self.stage = HudStage::Idle;
            }
        }

        let target_w = match self.stage {
            HudStage::Idle => [1.0, 0.0, 0.0, 0.0],
            HudStage::Speaking => [0.0, 1.0, 0.0, 0.0],
            HudStage::Pause => [0.0, 0.0, 1.0, 0.0],
            HudStage::Transcribing => [0.0, 0.0, 0.0, 1.0],
        };
        let blend_rate = match self.stage {
            HudStage::Speaking => 16.0,
            HudStage::Transcribing => 12.0,
            HudStage::Pause => 7.5,
            HudStage::Idle => 10.0,
        };
        let k = 1.0 - (-blend_rate * dt).exp();
        for (w, target) in self.stage_w.iter_mut().zip(target_w.iter()) {
            *w += (target - *w) * k;
        }

        let tau_wrap = std::f32::consts::TAU * 100.0;
        self.time = (self.time + dt) % tau_wrap;
        self.orb_time = (self.orb_time + dt) % tau_wrap;
        self.pause_time = (self.pause_time + dt) % tau_wrap;
        if self.stage == HudStage::Transcribing || self.stage_w[3] > 0.01 {
            self.trans_time = (self.trans_time + dt) % 1000.0;
        }

        self.snapshot()
    }

    fn snapshot(&self) -> HudFrameSnapshot {
        let mb = self.mode_blend as f64;
        let primary_color = lerp_rgb(PTT_PRIMARY, HF_PRIMARY, mb);
        let secondary_color = lerp_rgb(PTT_SECONDARY, HF_SECONDARY, mb);
        let cursor_color = lerp_rgb(PTT_CURSOR, HF_CURSOR, mb);
        let rim_color = lerp_rgb(PTT_RIM, HF_RIM, mb);

        let [w_idle, w_speak, w_pause, w_trans] = self.stage_w;
        let amp = self.smoothed_rms.clamp(0.0, 1.0);
        let cx = INDICATOR_W as f32 / 2.0;
        let cy = INDICATOR_H as f32 / 2.0;

        let mut particles = [ParticleSnapshot {
            x: cx as f64,
            y: cy as f64,
            r: 0.7,
            opacity: 0.0,
            is_secondary: false,
        }; HUD_PARTICLE_COUNT];

        for (j, (out, seed)) in particles.iter_mut().zip(self.seeds.iter()).enumerate() {
            let jf = j as f32;

            // 1. Idle: calm centered Dust Orb slowly orbiting and breathing.
            let orb_angle =
                seed.h0 * std::f32::consts::TAU + self.orb_time * (0.45 + seed.h1 * 0.45);
            let orb_rad =
                (2.0 + seed.h2 * 5.0) * (0.85 + 0.15 * (self.orb_time * 2.0 + seed.h3 * 3.0).sin());
            let ix = cx + orb_angle.cos() * orb_rad;
            let iy = cy + orb_angle.sin() * orb_rad * 0.88;
            let ir = 0.55 + seed.h4 * 0.60;
            let ia = 0.48 + 0.42 * (0.5 + 0.5 * (self.orb_time * 1.6 + jf).sin());

            // 2. Speaking: lively full-width dust scatter bouncing with voice RMS.
            let speak_bx = 10.0 + seed.h0 * 48.0;
            let sx = speak_bx + (self.time * (1.4 + seed.h1 * 2.2) + jf).sin() * (1.8 + amp * 2.6);
            let sy = cy
                + (self.time * (3.6 + seed.h2 * 4.4) + jf * 1.9).sin()
                    * (2.0 + amp * 7.6 * (0.35 + 0.65 * seed.h5));
            let sr = 0.60 + seed.h4 * 0.72 + amp * 0.36;
            let sa = 0.74 + 0.26 * amp;

            // 3. Pause: hushed, suspended horizontal ribbon holding still between words.
            let px_p = 13.0 + seed.h0 * 42.0 + (self.pause_time * 0.65 + jf).sin() * 0.35;
            let py_p =
                cy + (seed.h3 - 0.5) * 2.6 + (self.pause_time * 0.85 + jf * 0.7).sin() * 0.35;
            let pr = 0.52 + seed.h4 * 0.46;
            let pa = 0.22 + 0.26 * (0.5 + 0.5 * (self.pause_time * 1.1 + seed.h1 * 6.0).sin());

            // 4. Transcribing: settling dust funneling rightward into the white I-beam cursor.
            let trans_bx = 9.0 + seed.h0 * 41.0;
            let p = (seed.h6 + self.trans_time * 0.95).fract();
            let tx = trans_bx + (54.5 - trans_bx) * p * p;
            let ty = cy + (seed.h3 - 0.5) * 14.0 * (1.0 - p);
            let tr = (0.58 + seed.h4 * 0.75) * (1.0 - 0.35 * p);
            let fade_in = (p / 0.14).clamp(0.0, 1.0);
            let fade_out = ((1.0 - p) / 0.14).clamp(0.0, 1.0);
            let ta = (0.28 + 0.72 * fade_in) * fade_out;

            let x = (ix * w_idle + sx * w_speak + px_p * w_pause + tx * w_trans).clamp(4.0, 64.0);
            let y = (iy * w_idle + sy * w_speak + py_p * w_pause + ty * w_trans).clamp(3.6, 20.4);
            let r = (ir * w_idle + sr * w_speak + pr * w_pause + tr * w_trans).max(0.45);
            let opacity =
                (ia * w_idle + sa * w_speak + pa * w_pause + ta * w_trans).clamp(0.0, 1.0);

            *out = ParticleSnapshot {
                x: x as f64,
                y: y as f64,
                r: r as f64,
                opacity,
                is_secondary: seed.is_secondary,
            };
        }

        let cursor_pulse = 0.72 + 0.28 * (self.trans_time * 6.5).sin().abs();
        let cursor_opacity = (w_trans * cursor_pulse).clamp(0.0, 1.0);
        let base_rim_alpha =
            (0.15 * w_idle + (0.21 + 0.06 * amp) * w_speak + 0.10 * w_pause + 0.20 * w_trans)
                as f64;
        let rim_alpha = base_rim_alpha + 0.05 * mb;

        HudFrameSnapshot {
            visible: self.mode != HudMode::Hidden,
            alpha: self.alpha as f64,
            scale: self.scale as f64,
            rim_color,
            rim_alpha,
            primary_color,
            secondary_color,
            cursor_color,
            cursor_opacity,
            particles,
        }
    }
}

fn ca_transaction_disable_actions<F: FnOnce()>(f: F) {
    let Some(cls) = AnyClass::get(c"CATransaction") else {
        return;
    };
    unsafe {
        let _: () = msg_send![cls, begin];
        let _: () = msg_send![cls, setDisableActions: Bool::YES];
        f();
        let _: () = msg_send![cls, commit];
    }
}

fn create_ca_layer(class_name: &std::ffi::CStr) -> Option<Retained<AnyObject>> {
    let cls = AnyClass::get(class_name)?;
    unsafe { msg_send![cls, layer] }
}

struct HudViewIvars {
    rms: RefCell<Option<Arc<AtomicU32>>>,
    anim: RefCell<HudAnimState>,
    pill_layer: Retained<AnyObject>,
    particle_layers: Vec<Retained<AnyObject>>,
    cursor_layers: [Retained<AnyObject>; 3],
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = HudViewIvars]
    struct HudView;

    impl HudView {}
);

impl HudView {
    fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
        let root_layer = create_ca_layer(c"CALayer").expect("CALayer available");
        let pill_layer = create_ca_layer(c"CALayer").expect("CALayer available");
        let mut particle_layers = Vec::with_capacity(HUD_PARTICLE_COUNT);
        for _ in 0..HUD_PARTICLE_COUNT {
            particle_layers.push(create_ca_layer(c"CALayer").expect("CALayer available"));
        }
        let cursor_layers = [
            create_ca_layer(c"CALayer").expect("CALayer available"),
            create_ca_layer(c"CALayer").expect("CALayer available"),
            create_ca_layer(c"CALayer").expect("CALayer available"),
        ];

        let center = NSPoint::new(INDICATOR_W / 2.0, INDICATOR_H / 2.0);
        let pill_bounds = NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(INDICATOR_W, INDICATOR_H),
        );
        let bg_color = OwnedCgColor::srgb(CAPSULE_BG, 0.94);

        autoreleasepool(|_| {
            ca_transaction_disable_actions(|| unsafe {
                let _: () = msg_send![&*root_layer, setBounds: pill_bounds];
                let _: () = msg_send![&*pill_layer, setBounds: pill_bounds];
                let _: () = msg_send![&*pill_layer, setPosition: center];
                let _: () = msg_send![&*pill_layer, setCornerRadius: INDICATOR_H / 2.0];
                let _: () = msg_send![&*pill_layer, setBorderWidth: 0.75_f64];
                let _: () = msg_send![&*pill_layer, setMasksToBounds: Bool::YES];
                let _: () = msg_send![&*pill_layer, setBackgroundColor: bg_color.as_ptr()];
                let _: () = msg_send![&*root_layer, addSublayer: &*pill_layer];

                for dot in &particle_layers {
                    let _: () = msg_send![&**dot, setOpacity: 0.0_f32];
                    let _: () = msg_send![&*pill_layer, addSublayer: &**dot];
                }

                // I-beam text cursor: stem + top serif + bottom serif.
                let stem_bounds = NSRect::new(
                    NSPoint::new(0.0, 0.0),
                    NSSize::new(HUD_CURSOR_STEM_W, HUD_CURSOR_STEM_H),
                );
                let serif_bounds = NSRect::new(
                    NSPoint::new(0.0, 0.0),
                    NSSize::new(HUD_CURSOR_SERIF_W, HUD_CURSOR_SERIF_H),
                );
                let serif_offset = (HUD_CURSOR_STEM_H - HUD_CURSOR_SERIF_H) / 2.0;
                let parts = [
                    (
                        &cursor_layers[0],
                        stem_bounds,
                        NSPoint::new(HUD_CURSOR_X, INDICATOR_H / 2.0),
                    ),
                    (
                        &cursor_layers[1],
                        serif_bounds,
                        NSPoint::new(HUD_CURSOR_X, INDICATOR_H / 2.0 + serif_offset),
                    ),
                    (
                        &cursor_layers[2],
                        serif_bounds,
                        NSPoint::new(HUD_CURSOR_X, INDICATOR_H / 2.0 - serif_offset),
                    ),
                ];
                for (layer, bounds, pos) in parts {
                    let _: () = msg_send![&**layer, setBounds: bounds];
                    let _: () = msg_send![&**layer, setPosition: pos];
                    let _: () = msg_send![&**layer, setCornerRadius: 0.4_f64];
                    let _: () = msg_send![&**layer, setOpacity: 0.0_f32];
                    let _: () = msg_send![&*pill_layer, addSublayer: &**layer];
                }
            });
        });

        let this = mtm.alloc::<Self>().set_ivars(HudViewIvars {
            rms: RefCell::new(None),
            anim: RefCell::new(HudAnimState::new()),
            pill_layer,
            particle_layers,
            cursor_layers,
        });
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        unsafe {
            let _: () = msg_send![&*view, setLayer: &*root_layer];
        }
        view.setWantsLayer(true);
        view
    }

    fn set_contents_scale(&self, scale: f64) {
        let s = scale.max(1.0);
        autoreleasepool(|_| {
            ca_transaction_disable_actions(|| unsafe {
                let iv = self.ivars();
                let _: () = msg_send![&*iv.pill_layer, setContentsScale: s];
                for dot in &iv.particle_layers {
                    let _: () = msg_send![&**dot, setContentsScale: s];
                }
                for part in &iv.cursor_layers {
                    let _: () = msg_send![&**part, setContentsScale: s];
                }
            });
        });
    }

    fn set_rms_handle(&self, rms: Option<Arc<AtomicU32>>) {
        *self.ivars().rms.borrow_mut() = rms;
    }

    fn begin_show(&self, mode: HudMode, panel: &NSPanel) {
        let snap = {
            let mut anim = self.ivars().anim.borrow_mut();
            anim.begin_show(mode, Instant::now());
            anim.snapshot()
        };
        self.apply_snapshot(&snap, panel);
    }

    fn set_mode(&self, mode: HudMode) {
        self.ivars().anim.borrow_mut().set_mode(mode);
    }

    fn begin_dismiss(&self) -> bool {
        self.ivars().anim.borrow_mut().begin_dismiss(Instant::now())
    }

    fn reset_hidden(&self, panel: &NSPanel) {
        let snap = {
            let mut anim = self.ivars().anim.borrow_mut();
            anim.reset_hidden();
            anim.snapshot()
        };
        self.apply_snapshot(&snap, panel);
    }

    fn tick(&self, panel: &NSPanel) -> bool {
        let raw = self
            .ivars()
            .rms
            .borrow()
            .as_ref()
            .map(|a| f32::from_bits(a.load(Ordering::Relaxed)))
            .unwrap_or(0.0);
        let snap = self.ivars().anim.borrow_mut().advance(raw, Instant::now());
        self.apply_snapshot(&snap, panel);
        snap.visible
    }

    fn apply_snapshot(&self, snap: &HudFrameSnapshot, panel: &NSPanel) {
        let iv = self.ivars();
        let rim = OwnedCgColor::srgb(snap.rim_color, snap.rim_alpha);
        let primary = OwnedCgColor::srgb(snap.primary_color, 1.0);
        let secondary = OwnedCgColor::srgb(snap.secondary_color, 1.0);
        let cursor = OwnedCgColor::srgb(snap.cursor_color, 1.0);

        autoreleasepool(|_| {
            panel.setAlphaValue(snap.alpha);
            ca_transaction_disable_actions(|| unsafe {
                let pill_tx = CATransform3D::scale(snap.scale);
                let _: () = msg_send![&*iv.pill_layer, setTransform: pill_tx];
                let _: () = msg_send![&*iv.pill_layer, setBorderColor: rim.as_ptr()];

                for (layer, p) in iv.particle_layers.iter().zip(snap.particles.iter()) {
                    let d = p.r * 2.0;
                    let bounds = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(d, d));
                    let pos = NSPoint::new(p.x, p.y);
                    let color = if p.is_secondary {
                        secondary.as_ptr()
                    } else {
                        primary.as_ptr()
                    };
                    let _: () = msg_send![&**layer, setBounds: bounds];
                    let _: () = msg_send![&**layer, setPosition: pos];
                    let _: () = msg_send![&**layer, setCornerRadius: p.r];
                    let _: () = msg_send![&**layer, setBackgroundColor: color];
                    let _: () = msg_send![&**layer, setOpacity: p.opacity];
                }

                for layer in &iv.cursor_layers {
                    let _: () = msg_send![&**layer, setBackgroundColor: cursor.as_ptr()];
                    let _: () = msg_send![&**layer, setOpacity: snap.cursor_opacity];
                }
            });
        });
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

        #[unsafe(method(onToggleAutoPunctuation:))]
        fn on_toggle_auto_punctuation(&self, _sender: Option<&AnyObject>) {
            if let Some(mtm) = MainThreadMarker::new() {
                APP_STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.config.auto_punctuation = !state.config.auto_punctuation;
                        let _ = save_config(&state.config);
                        state.rebuild_menu(mtm);
                    }
                });
            }
        }

        #[unsafe(method(onSelectMicrophone:))]
        fn on_select_microphone(&self, sender: &NSMenuItem) {
            if let Some(mtm) = MainThreadMarker::new() {
                let tag = sender.tag();
                APP_STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        if tag < 0 {
                            state.config.input_device_id = None;
                        } else if let Some(id) = state.mic_menu_ids.get(tag as usize) {
                            state.config.input_device_id = Some(id.clone());
                        }
                        let _ = save_config(&state.config);
                        state.rebuild_menu(mtm);
                    }
                });
            }
        }

        #[unsafe(method(menuWillOpen:))]
        fn menu_will_open(&self, menu: &NSMenu) {
            if let Some(mtm) = MainThreadMarker::new() {
                APP_STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.populate_mic_menu(menu, mtm);
                    }
                });
            }
        }

        #[unsafe(method(onToggleBuiltinLoanwords:))]
        fn on_toggle_builtin_loanwords(&self, _sender: Option<&AnyObject>) {
            if let Some(mtm) = MainThreadMarker::new() {
                APP_STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.config.builtin_loanwords = !state.config.builtin_loanwords;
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

        #[unsafe(method(onCheckForUpdates:))]
        fn on_check_for_updates(&self, _sender: Option<&AnyObject>) {
            if let Some(mtm) = MainThreadMarker::new() {
                APP_STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.start_update_check(true, mtm);
                    }
                });
            }
        }

        #[unsafe(method(onOpenUpdate:))]
        fn on_open_update(&self, _sender: Option<&AnyObject>) {
            let url = APP_STATE.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .and_then(|state| state.available_update.as_ref().map(|u| u.url.clone()))
            });
            if let Some(url) = url {
                open_system_settings(&url);
            }
        }

        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &AnyObject) {
            APP_STATE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut()
                    && state.pending_onboarding_permissions
                {
                    state.pending_onboarding_permissions = false;
                    state.lang_window = None;
                    enqueue_ui_event(UiEvent::ShowOnboardingPermissions);
                }
            });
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
            autoreleasepool(|_| {
                APP_STATE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut()
                        && !state.hud_view.tick(&state.indicator_panel)
                    {
                        state.finish_hide_indicator();
                    }
                });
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
    hud_view: Retained<HudView>,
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
    continuation: Option<ContinuationState>,
    pending_continuation: Option<bool>,
    pending_caret: Option<CaretContext>,
    audio: Option<AudioCapture>,
    audio_pump: Option<AudioPumpHandle>,

    // Timers: invalidated whenever idle so CPU/GPU stay at 0%.
    waveform_timer: Option<Retained<NSTimer>>,
    perm_timer: Option<Retained<NSTimer>>,

    // Language picker state.
    search_query: String,
    selected_codes: BTreeSet<String>,
    downloading: bool,
    pending_onboarding_permissions: bool,

    // Update checker state (one-shot on startup + manual menu action, no polling).
    available_update: Option<ReleaseInfo>,
    checking_update: bool,
    dictionary_error: Option<String>,
    mic_menu_ids: Vec<String>,
}

thread_local! {
    static APP_STATE: RefCell<Option<AppState>> = const { RefCell::new(None) };
}

impl AppState {
    fn populate_mic_menu(&mut self, submenu: &NSMenu, mtm: MainThreadMarker) {
        submenu.removeAllItems();
        let (devices, default_id) = list_input_devices();
        let selected = select_input_device(
            &devices,
            self.config.input_device_id.as_deref(),
            default_id.as_deref(),
        );
        let auto_label = match selected
            .as_ref()
            .and_then(|s| devices.iter().find(|d| d.id == s.id))
        {
            Some(info) if selected.as_ref().is_some_and(|s| s.avoided_bluetooth) => {
                format!("Auto — Avoid Bluetooth ({})", info.name)
            }
            Some(info) => format!("Auto ({})", info.name),
            None => "Auto — Avoid Bluetooth".to_string(),
        };
        let auto_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str(&auto_label),
                Some(sel!(onSelectMicrophone:)),
                &NSString::from_str(""),
            )
        };
        auto_item.setTag(-1);
        unsafe {
            auto_item.setTarget(Some(&*self.handler));
        }
        auto_item.setState(if self.config.input_device_id.is_none() {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        submenu.addItem(&auto_item);

        if !devices.is_empty() {
            submenu.addItem(&NSMenuItem::separatorItem(mtm));
        }
        self.mic_menu_ids.clear();
        for (idx, dev) in devices.into_iter().enumerate() {
            self.mic_menu_ids.push(dev.id.clone());
            let title = if dev.transport == crate::audio::MicTransport::Bluetooth {
                format!("{} (Bluetooth)", dev.name)
            } else {
                dev.name
            };
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    mtm.alloc(),
                    &NSString::from_str(&title),
                    Some(sel!(onSelectMicrophone:)),
                    &NSString::from_str(""),
                )
            };
            item.setTag(idx as isize);
            unsafe {
                item.setTarget(Some(&*self.handler));
            }
            item.setState(
                if self.config.input_device_id.as_deref() == Some(dev.id.as_str()) {
                    NSControlStateValueOn
                } else {
                    NSControlStateValueOff
                },
            );
            submenu.addItem(&item);
        }
    }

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

        let mic_title = match resolve_active_mic(self.config.input_device_id.as_deref()) {
            Some((info, sel)) if sel.avoided_bluetooth => {
                format!("Microphone: {} (Auto)", info.name)
            }
            Some((info, _)) => format!("Microphone: {}", info.name),
            None => "Microphone".to_string(),
        };
        let mic_parent = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str(&mic_title),
                None,
                &NSString::from_str(""),
            )
        };
        let mic_submenu = NSMenu::new(mtm);
        mic_submenu.setAutoenablesItems(false);
        unsafe {
            let _: () = msg_send![&*mic_submenu, setDelegate: &*self.handler];
        }
        mic_parent.setSubmenu(Some(&mic_submenu));
        menu.addItem(&mic_parent);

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

        let auto_punct_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Auto Punctuation"),
                Some(sel!(onToggleAutoPunctuation:)),
                &NSString::from_str(""),
            )
        };
        unsafe {
            auto_punct_item.setTarget(Some(&*self.handler));
        }
        auto_punct_item.setState(if self.config.auto_punctuation {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        menu.addItem(&auto_punct_item);

        let loanwords_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Normalize Loanwords (Beta)"),
                Some(sel!(onToggleBuiltinLoanwords:)),
                &NSString::from_str(""),
            )
        };
        unsafe {
            loanwords_item.setTarget(Some(&*self.handler));
        }
        loanwords_item.setState(if self.config.builtin_loanwords {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        menu.addItem(&loanwords_item);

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

        if let Some(err) = &self.dictionary_error {
            let warn_item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    mtm.alloc(),
                    &NSString::from_str("⚠ Dictionary Error — Open Dictionary…"),
                    Some(sel!(onOpenDictionary:)),
                    &NSString::from_str(""),
                )
            };
            unsafe {
                warn_item.setTarget(Some(&*self.handler));
            }
            menu.addItem(&warn_item);

            let first_line = err.lines().next().unwrap_or("Invalid dictionary.toml");
            let truncated: String = if first_line.chars().count() > 72 {
                format!("  {}…", first_line.chars().take(72).collect::<String>())
            } else {
                format!("  {first_line}")
            };
            let detail_item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    mtm.alloc(),
                    &NSString::from_str(&truncated),
                    None,
                    &NSString::from_str(""),
                )
            };
            detail_item.setEnabled(false);
            menu.addItem(&detail_item);
        }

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
        let is_27_3_plus = running_macos_is_27_3_or_later();
        if !ax_ok || mic_status == MicAuth::Denied {
            menu.addItem(&NSMenuItem::separatorItem(mtm));
            if !ax_ok {
                let ax_title = if is_27_3_plus {
                    "⚠ Grant System & App Protection Override…"
                } else {
                    "⚠ Grant Accessibility Permission…"
                };
                let item = unsafe {
                    NSMenuItem::initWithTitle_action_keyEquivalent(
                        mtm.alloc(),
                        &NSString::from_str(ax_title),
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
        if let Some(info) = &self.available_update {
            let update_title = format!("Update Available ({})…", info.tag);
            let update_item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    mtm.alloc(),
                    &NSString::from_str(&update_title),
                    Some(sel!(onOpenUpdate:)),
                    &NSString::from_str(""),
                )
            };
            unsafe {
                update_item.setTarget(Some(&*self.handler));
            }
            menu.addItem(&update_item);
        }
        let check_title = if self.checking_update {
            "Checking for Updates…"
        } else {
            "Check for Updates…"
        };
        let check_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str(check_title),
                Some(sel!(onCheckForUpdates:)),
                &NSString::from_str(""),
            )
        };
        unsafe {
            check_item.setTarget(Some(&*self.handler));
        }
        check_item.setEnabled(!self.checking_update);
        menu.addItem(&check_item);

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

    fn handle_event(&mut self, event: UiEvent, mtm: MainThreadMarker) -> Option<PendingAlert> {
        match event {
            UiEvent::Hotkey(action, at) => match action {
                HotkeyAction::StartPushToTalk => {
                    if !self.recording {
                        self.start_dictation(false, at, mtm);
                    }
                }
                HotkeyAction::StartHandsFree => {
                    if !self.recording {
                        self.start_dictation(true, at, mtm);
                    } else {
                        // Upgraded from initial tap into hands-free mode.
                        self.hands_free = true;
                        self.hud_view.set_mode(HudMode::HandsFree);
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
                AsrEvent::DictionaryStatus { error } => {
                    self.dictionary_error = error;
                    self.rebuild_menu(mtm);
                }
                AsrEvent::ApplyDiff {
                    session_id,
                    backspaces,
                    mut append,
                    leading_is_replacement,
                } => {
                    if self.active_session_id == Some(session_id)
                        && self.focus_lost_session_id != Some(session_id)
                    {
                        if let Some(ended_sentence) = self.pending_continuation
                            && !append.is_empty()
                        {
                            append = apply_continuation_join(
                                &append,
                                ended_sentence,
                                leading_is_replacement,
                            );
                        }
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
                    raw_ended_sentence,
                    leading_is_replacement,
                } => {
                    if self.active_session_id != Some(session_id) {
                        return None;
                    }
                    self.active_session_id = None;
                    let trace = self.active_trace.take();
                    let prepend_space = self.pending_leading_space;
                    self.pending_leading_space = false;
                    let pending_cont = self.pending_continuation.take();
                    let start_caret = self.pending_caret.take();
                    let expected = self.expected_app.take();
                    if had_text {
                        self.record_dictation(&full_text, mtm);
                    }
                    if self.focus_lost_session_id == Some(session_id) {
                        self.focus_lost_session_id = None;
                        self.continuation = None;
                        if had_text {
                            copy_to_clipboard(&full_text);
                        }
                        self.hide_indicator();
                        return None;
                    }
                    if let Some(ended_sentence) = pending_cont
                        && !append.is_empty()
                    {
                        append = apply_continuation_join(
                            &append,
                            ended_sentence,
                            leading_is_replacement,
                        );
                    }
                    if prepend_space
                        && !append.is_empty()
                        && !append.starts_with(char::is_whitespace)
                    {
                        append.insert(0, ' ');
                    }
                    let bundle_id = expected.as_ref().and_then(|a| a.bundle_id.as_deref());
                    self.continuation = if had_text
                        && !press_enter
                        && !is_chat_app(bundle_id)
                        && !is_terminal_or_ide(bundle_id)
                        && let Some(exp) = &expected
                        && let Some(caret) = start_caret
                        && let Some(el) = caret.element
                        && let Some(start_pos) = caret.caret_utf16_pos
                    {
                        Some(ContinuationState {
                            pid: exp.pid,
                            element: el,
                            expected_caret_utf16: start_pos
                                + append.encode_utf16().count() as isize,
                            suffix: tail_chars(&append, MAX_CONTINUATION_SUFFIX_CHARS),
                            ended_at: Instant::now(),
                            ended_sentence: raw_ended_sentence,
                        })
                    } else {
                        None
                    };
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
                    return None;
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
                            if self.pending_onboarding_permissions {
                                self.pending_onboarding_permissions = false;
                                enqueue_ui_event(UiEvent::ShowOnboardingPermissions);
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
            UiEvent::UpdateCheckFinished { manual, result } => {
                self.checking_update = false;
                let alert = match result {
                    Ok(Some(info)) => {
                        self.available_update = Some(info);
                        None
                    }
                    Ok(None) => {
                        self.available_update = None;
                        manual.then_some(PendingAlert::UpToDate)
                    }
                    Err(err) => {
                        if manual {
                            Some(PendingAlert::UpdateError(err))
                        } else {
                            None
                        }
                    }
                };
                self.rebuild_menu(mtm);
                return alert;
            }
            UiEvent::ShowOnboardingPermissions => {
                let ax_ok = is_accessibility_trusted();
                let mic_denied = mic_authorization_status() == MicAuth::Denied;
                if !ax_ok || mic_denied {
                    return Some(PendingAlert::Permissions {
                        missing_ax: !ax_ok,
                        missing_mic: mic_denied,
                    });
                }
            }
        }
        None
    }

    fn start_update_check(&mut self, manual: bool, mtm: MainThreadMarker) {
        if self.checking_update {
            return;
        }
        self.checking_update = true;
        self.rebuild_menu(mtm);
        thread::Builder::new()
            .name("hush-update-check".into())
            .spawn(move || {
                let result = check_latest_release(env!("CARGO_PKG_VERSION"));
                enqueue_ui_event(UiEvent::UpdateCheckFinished { manual, result });
            })
            .ok();
    }

    fn start_dictation(&mut self, hands_free: bool, t0: Instant, mtm: MainThreadMarker) {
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

        let mic_start = Instant::now();
        let (capture, mut cons) =
            match AudioCapture::start_with_device(self.config.input_device_id.as_deref()) {
                Ok(pair) => pair,
                Err(err) => {
                    eprintln!("[hush-audio] failed to start mic: {err}");
                    if let Some(hk) = &self.hotkey {
                        hk.reset_state();
                    }
                    return;
                }
            };
        let mic_done = Instant::now();

        let expected_app = capture_frontmost_app();
        let expected_bundle = expected_app.as_ref().and_then(|a| a.bundle_id.as_deref());
        let caret_ctx = capture_caret_context();
        let pending_leading_space =
            !is_terminal_or_ide(expected_bundle) && caret_ctx.needs_leading_space;
        let pending_continuation = self.continuation.take().and_then(|prev| {
            let elements_equal = match (&caret_ctx.element, Some(&prev.element)) {
                (Some(cur_el), Some(prev_el)) => cur_el.same_element(prev_el),
                _ => false,
            };
            is_continuation_match(
                t0.saturating_duration_since(prev.ended_at),
                expected_app.as_ref().map(|a| a.pid),
                expected_bundle,
                elements_equal,
                caret_ctx.caret_utf16_pos,
                caret_ctx.text_before_caret.as_deref(),
                prev.pid,
                prev.expected_caret_utf16,
                &prev.suffix,
            )
            .then_some(prev.ended_sentence)
        });
        let ax_done = Instant::now();

        self.expected_app = expected_app;
        self.pending_leading_space = pending_leading_space;
        self.pending_continuation = pending_continuation;
        self.pending_caret = Some(caret_ctx);
        self.session_counter += 1;
        let session_id = self.session_counter;
        let trace = UtteranceTrace::start();
        if crate::diag::enabled() {
            eprintln!(
                "[hush-coldstart] session={session_id} mic_open_ms={:.2} ax_probe_ms={:.2}",
                mic_done.duration_since(mic_start).as_secs_f64() * 1000.0,
                ax_done.duration_since(mic_done).as_secs_f64() * 1000.0,
            );
        }
        self.active_session_id = Some(session_id);
        self.active_trace = Some(trace);
        self.focus_lost_session_id = None;
        self.last_finalized_session = None;
        self.recording = true;
        self.hands_free = hands_free;

        self.hud_view.set_rms_handle(Some(capture.rms_handle()));
        self.audio = Some(capture);

        #[cfg(debug_assertions)]
        let debug_clip_lang = active_lang.clone();

        if let Some(asr) = &self.asr {
            let postprocess = PostProcessOptions {
                remove_fillers: self.config.remove_fillers,
                romanize_output: self.config.romanize_output,
                auto_punctuation: self.config.auto_punctuation,
                builtin_loanwords: self.config.builtin_loanwords,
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
                #[cfg(debug_assertions)]
                let mut debug_clip_samples: Option<(PathBuf, Vec<i16>)> =
                    debug_save_clips_dir().map(|dir| (dir, Vec::with_capacity(16_000 * 8)));

                let mut batch = Vec::with_capacity(1024);
                let mut logged_first_pcm = false;
                let mut logged_first_nonzero = false;
                let mut record_sample = |s: i16| {
                    if !logged_first_pcm {
                        logged_first_pcm = true;
                        if crate::diag::enabled() {
                            eprintln!(
                                "[hush-coldstart] session={session_id} first_pcm_ms={:.2}",
                                t0.elapsed().as_secs_f64() * 1000.0
                            );
                        }
                    }
                    if !logged_first_nonzero && s != 0 {
                        logged_first_nonzero = true;
                        if crate::diag::enabled() {
                            eprintln!(
                                "[hush-coldstart] session={session_id} first_nonzero_ms={:.2}",
                                t0.elapsed().as_secs_f64() * 1000.0
                            );
                        }
                    }
                };
                while !stop_thread.load(Ordering::Acquire) {
                    while let Some(s) = cons.try_pop() {
                        record_sample(s);
                        #[cfg(debug_assertions)]
                        if let Some((_, buf)) = &mut debug_clip_samples {
                            buf.push(s);
                        }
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
                    record_sample(s);
                    #[cfg(debug_assertions)]
                    if let Some((_, buf)) = &mut debug_clip_samples {
                        buf.push(s);
                    }
                    batch.push(s);
                }
                if !batch.is_empty() {
                    pump_asr(AsrCommand::PushPcmI16 {
                        session_id,
                        samples: batch,
                    });
                }
                #[cfg(debug_assertions)]
                if let Some((dir, buf)) = debug_clip_samples
                    && !buf.is_empty()
                {
                    save_debug_clip_and_manifest(&dir, session_id, &debug_clip_lang, &buf);
                }
            })
            .ok();

        self.audio_pump = Some(AudioPumpHandle {
            stop: stop_flag,
            join,
        });

        let mode = if hands_free {
            HudMode::HandsFree
        } else {
            HudMode::Listening
        };
        self.show_indicator(mode, mtm);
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
        if let Some(pump) = self.audio_pump.take() {
            pump.stop();
        }
        // Dropping `AudioCapture` closes the CoreAudio stream immediately so macOS
        // clears the orange mic indicator right away.
        if let Some(mut cap) = self.audio.take() {
            cap.stop();
            let dropped = cap.dropped_samples();
            if crate::diag::enabled() {
                let sid = self.active_session_id.unwrap_or(0);
                eprintln!("[hush-audio] session={sid} dropped_samples={dropped}");
            }
        }
        self.hud_view.set_rms_handle(None);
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
            self.hud_view.set_mode(HudMode::Processing);
            if self.waveform_timer.is_none() {
                self.start_waveform_timer();
            }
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
        self.continuation = None;
        self.pending_continuation = None;
        self.pending_caret = None;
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
        self.hud_view
            .set_contents_scale(target_screen.backingScaleFactor());
    }

    fn show_indicator(&mut self, mode: HudMode, mtm: MainThreadMarker) {
        autoreleasepool(|_| {
            self.position_indicator(mtm);
            self.hud_view.begin_show(mode, &self.indicator_panel);
            self.indicator_panel.orderFrontRegardless();
            if self.waveform_timer.is_none() {
                self.start_waveform_timer();
            }
        });
    }

    fn hide_indicator(&mut self) {
        autoreleasepool(|_| {
            if self.hud_view.begin_dismiss() {
                if self.waveform_timer.is_none() {
                    self.start_waveform_timer();
                }
            } else {
                self.finish_hide_indicator();
            }
        });
    }

    fn finish_hide_indicator(&mut self) {
        autoreleasepool(|_| {
            self.stop_waveform_timer();
            self.indicator_panel.orderOut(None);
            self.hud_view.reset_hidden(&self.indicator_panel);
        });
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
        match HotkeyListener::start(|action, at| enqueue_ui_event(UiEvent::Hotkey(action, at))) {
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
            let _: () = msg_send![&*window, setDelegate: &*self.handler];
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
        self.finish_hide_indicator();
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

fn build_indicator_panel(mtm: MainThreadMarker) -> (Retained<NSPanel>, Retained<HudView>) {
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
    panel.setAlphaValue(0.0);
    panel.setHasShadow(true);
    panel.setLevel(NSPopUpMenuWindowLevel);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary
            | NSWindowCollectionBehavior::Transient,
    );
    panel.setIgnoresMouseEvents(true);

    let hud_view = HudView::new(mtm, frame);
    hud_view.set_contents_scale(panel.backingScaleFactor());

    panel.setContentView(Some(&hud_view));
    panel.orderOut(None);
    (panel, hud_view)
}

fn is_macos_27_3_or_later(major: isize, minor: isize, _patch: isize) -> bool {
    (major, minor) >= (27, 3)
}

fn running_macos_is_27_3_or_later() -> bool {
    let v = NSProcessInfo::processInfo().operatingSystemVersion();
    is_macos_27_3_or_later(v.majorVersion, v.minorVersion, v.patchVersion)
}

fn permission_alert_copy(
    missing_ax: bool,
    missing_mic: bool,
    is_27_3_plus: bool,
) -> (String, String) {
    let mut lines = Vec::new();
    if missing_mic {
        lines.push("• Microphone — required to capture speech locally.");
    }
    if missing_ax {
        if is_27_3_plus {
            lines.push(
                "• System & App Protection Override — required for the Right Option hotkey, reading the active text caret/context (AXValue), typing via Unicode CGEvents, and Cmd+V paste fallback. Click + to add /Applications/Hush.app and choose Override System Protections.\n  Tip: You can click ⓘ next to Hush and turn Live Activity off to shrink the menu-bar banner.",
            );
        } else {
            lines.push(
                "• Accessibility — required for the Right Option hotkey, reading the active text caret/context (AXValue), typing via Unicode CGEvents, and Cmd+V paste fallback.",
            );
        }
    }
    let footer = if missing_ax && missing_mic {
        "\n\nOpen Settings opens the first required pane; open Microphone from Hush’s menu bar afterward if needed."
    } else {
        ""
    };
    (
        "Hush Permissions Needed".to_string(),
        format!(
            "Grant these permissions in System Settings:\n\n{}{}",
            lines.join("\n\n"),
            footer
        ),
    )
}

fn show_update_status_alert(mtm: MainThreadMarker, title: &str, body: &str) {
    let alert = NSAlert::new(mtm);
    alert.setAlertStyle(NSAlertStyle::Informational);
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(body));
    alert.addButtonWithTitle(&NSString::from_str("OK"));
    let _ = alert.runModal();
}

fn show_missing_permissions_alert(mtm: MainThreadMarker, missing_ax: bool, missing_mic: bool) {
    let (title, body) =
        permission_alert_copy(missing_ax, missing_mic, running_macos_is_27_3_or_later());
    let alert = NSAlert::new(mtm);
    alert.setAlertStyle(NSAlertStyle::Informational);
    alert.setMessageText(&NSString::from_str(&title));
    alert.setInformativeText(&NSString::from_str(&body));
    alert.addButtonWithTitle(&NSString::from_str("Open Settings"));
    alert.addButtonWithTitle(&NSString::from_str("Later"));
    let resp = alert.runModal();
    if resp == objc2_app_kit::NSAlertFirstButtonReturn {
        if missing_ax {
            let _ = prompt_accessibility_permission();
            open_system_settings(
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
            );
        } else if missing_mic {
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
        if let Some(img) = NSImage::imageNamed(&NSString::from_str("MenuBarIconTemplate")) {
            img.setSize(NSSize::new(18.0, 18.0));
            img.setTemplate(true);
            img.setAccessibilityDescription(Some(&NSString::from_str("Hush")));
            button.setImage(Some(&img));
        } else {
            button.setTitle(&NSString::from_str("Hush"));
        }
    }

    let (indicator_panel, hud_view) = build_indicator_panel(mtm);

    // Spawn the ASR worker and expose its cloneable sender so the audio pump thread
    // pushes PCM batches directly with zero extra hops.
    let _ = ensure_dictionary_file();
    if let Err(err) = ensure_launch_agent_env() {
        eprintln!("[hush-login] {err}");
    }
    let mut config = load_config();
    let asr = AsrWorker::spawn(|ev| enqueue_ui_event(UiEvent::Asr(ev)));
    let _ = ASR_CMD_TX.set(asr.sender());
    let typer = TypeWorker::spawn(|session_id, copied| {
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
        hud_view,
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
        continuation: None,
        pending_continuation: None,
        pending_caret: None,
        audio: None,
        audio_pump: None,
        waveform_timer: None,
        perm_timer: None,
        search_query: String::new(),
        selected_codes: BTreeSet::new(),
        downloading: false,
        pending_onboarding_permissions: false,
        available_update: None,
        checking_update: false,
        dictionary_error: None,
        mic_menu_ids: Vec::new(),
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

    // Open onboarding window if no language pack is installed yet; defer permission alert until it closes.
    if installed.is_empty() {
        state.pending_onboarding_permissions = true;
        state.open_language_window(mtm, true);
    } else if !ax_ok || mic_status == MicAuth::Denied {
        show_missing_permissions_alert(mtm, !ax_ok, mic_status == MicAuth::Denied);
    }

    // Silent one-shot background update check on launch (menu item only, no popup).
    state.start_update_check(false, mtm);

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
    fn macos_version_threshold_matches_27_3() {
        assert!(!is_macos_27_3_or_later(15, 7, 0));
        assert!(!is_macos_27_3_or_later(27, 2, 9));
        assert!(is_macos_27_3_or_later(27, 3, 0));
        assert!(is_macos_27_3_or_later(27, 3, 1));
        assert!(is_macos_27_3_or_later(28, 0, 0));
    }

    #[test]
    fn permission_alert_copy_matches_running_macos_version() {
        let (_, body_27) = permission_alert_copy(true, true, true);
        assert!(body_27.contains("System & App Protection Override"));
        assert!(body_27.contains("Click +"));
        assert!(body_27.contains("Live Activity"));
        assert!(body_27.contains("Unicode CGEvents"));
        assert!(body_27.contains("AXValue"));
        assert!(body_27.contains("Microphone"));
        assert!(!body_27.contains("• Accessibility"));

        let (_, body_old) = permission_alert_copy(true, false, false);
        assert!(body_old.contains("• Accessibility"));
        assert!(body_old.contains("Unicode CGEvents"));
        assert!(body_old.contains("AXValue"));
        assert!(!body_old.contains("System & App Protection Override"));
        assert!(!body_old.contains("Live Activity"));
    }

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

    #[test]
    fn hud_appear_dismiss_and_retrigger_curves() {
        let mut anim = HudAnimState::new();
        let t0 = Instant::now();
        anim.begin_show(HudMode::Listening, t0);
        let s0 = anim.snapshot();
        assert!(s0.visible);
        assert_eq!(s0.alpha, 0.0);
        assert!((s0.scale - HUD_APPEAR_START_SCALE as f64).abs() < 1e-5);

        let mut now = t0;
        let mut s = s0;
        for _ in 0..4 {
            now += Duration::from_millis(40);
            s = anim.advance(0.0, now);
        }
        assert!(s.visible);
        assert!((s.alpha - 1.0).abs() < 1e-5);
        assert!((s.scale - 1.0).abs() < 1e-5);

        // Retrigger mid-dismiss preserves partial alpha/scale rather than flashing from 0.
        assert!(anim.begin_dismiss(now));
        now += Duration::from_millis(30);
        let mid = anim.advance(0.0, now);
        assert!(mid.visible);
        assert!(mid.alpha > 0.0 && mid.alpha < 1.0);
        assert!(mid.scale > HUD_DISMISS_END_SCALE as f64 && mid.scale < 1.0);

        anim.begin_show(HudMode::HandsFree, now);
        let resumed = anim.snapshot();
        assert!((resumed.alpha - mid.alpha).abs() < 1e-5);
        assert!((resumed.scale - mid.scale).abs() < 1e-5);

        // Complete dismiss hides the HUD cleanly.
        assert!(anim.begin_dismiss(now));
        let mut last = resumed;
        for _ in 0..5 {
            now += Duration::from_millis(25);
            last = anim.advance(0.0, now);
        }
        assert!(!last.visible);
        assert_eq!(last.alpha, 0.0);
        assert!(!anim.begin_dismiss(now));
    }

    #[test]
    fn hud_four_stages_idle_speaking_pause_transcribing_and_hands_free() {
        let mut anim = HudAnimState::new();
        let mut now = Instant::now();
        anim.begin_show(HudMode::Listening, now);
        let mut s = anim.snapshot();

        // 1. Idle: tight centered Dust Orb, cool #8cc4ff palette, cursor hidden.
        assert_eq!(anim.stage, HudStage::Idle);
        assert!(s.primary_color[2] > s.primary_color[0]);
        assert_eq!(s.cursor_opacity, 0.0);
        let idle_spread: f64 = s
            .particles
            .iter()
            .map(|p| (p.x - INDICATOR_W / 2.0).abs())
            .sum::<f64>()
            / HUD_PARTICLE_COUNT as f64;
        assert!(idle_spread < 6.0);

        // 2. Speaking: expands wide across the pill with higher vertical energy and opacity.
        for _ in 0..18 {
            now += Duration::from_millis(16);
            s = anim.advance(0.09, now);
        }
        assert_eq!(anim.stage, HudStage::Speaking);
        let speak_x_spread: f64 = s
            .particles
            .iter()
            .map(|p| (p.x - INDICATOR_W / 2.0).abs())
            .sum::<f64>()
            / HUD_PARTICLE_COUNT as f64;
        let speak_y_spread: f64 = s
            .particles
            .iter()
            .map(|p| (p.y - INDICATOR_H / 2.0).abs())
            .sum::<f64>()
            / HUD_PARTICLE_COUNT as f64;
        let speak_opacity: f32 =
            s.particles.iter().map(|p| p.opacity).sum::<f32>() / HUD_PARTICLE_COUNT as f32;
        assert!(speak_x_spread > idle_spread * 1.6);
        assert!(speak_y_spread > 2.0);
        assert!(s.cursor_opacity < 0.01);

        // 3. Pause: after brief silence post-speech, particles flatten and dim into a hushed line.
        for _ in 0..55 {
            now += Duration::from_millis(16);
            s = anim.advance(0.0, now);
        }
        assert_eq!(anim.stage, HudStage::Pause);
        let pause_y_spread: f64 = s
            .particles
            .iter()
            .map(|p| (p.y - INDICATOR_H / 2.0).abs())
            .sum::<f64>()
            / HUD_PARTICLE_COUNT as f64;
        let pause_opacity: f32 =
            s.particles.iter().map(|p| p.opacity).sum::<f32>() / HUD_PARTICLE_COUNT as f32;
        assert!(pause_y_spread < 1.2);
        assert!(pause_opacity < speak_opacity * 0.65);
        assert!(s.cursor_opacity < 0.01);

        // Hands-Free shifts particle tint smoothly toward warm amber-peach/rose-lavender.
        anim.set_mode(HudMode::HandsFree);
        for _ in 0..25 {
            now += Duration::from_millis(16);
            s = anim.advance(0.05, now);
        }
        assert_eq!(anim.stage, HudStage::Speaking);
        assert!(s.primary_color[0] > s.primary_color[2]);

        // 4. Transcribing: cursor fades in and dust funnels rightward while keeping Hands-Free tint.
        anim.set_mode(HudMode::Processing);
        for _ in 0..30 {
            now += Duration::from_millis(16);
            s = anim.advance(0.0, now);
        }
        assert_eq!(anim.stage, HudStage::Transcribing);
        assert!(s.primary_color[0] > s.primary_color[2]);
        assert!(s.cursor_opacity > 0.65);
        let mean_x: f64 = s.particles.iter().map(|p| p.x).sum::<f64>() / HUD_PARTICLE_COUNT as f64;
        assert!(mean_x > INDICATOR_W / 2.0);
    }
}
