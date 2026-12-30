use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use core_foundation::base::{CFGetTypeID, CFRelease, CFTypeRef, TCFType};
use core_foundation::string::CFString;
use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation, KeyCode};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::{CGPoint, CGSize};
use objc2::rc::{Retained, autoreleasepool};
use objc2_app_kit::{NSPasteboard, NSPasteboardItem, NSPasteboardTypeString, NSWorkspace};
use objc2_foundation::{NSArray, NSData, NSString};

use crate::diag::UtteranceTrace;
use crate::models_manifest::DEFAULT_PASTE_FALLBACK_CHARS;
use crate::postprocess::{
    NewlinePolicy, apply_newline_policy, is_chat_app, is_terminal_or_ide, newline_policy,
};

/// Marker UTI recognized by macOS clipboard managers to skip recording transient pasteboard writes.
pub const TRANSIENT_PASTEBOARD_TYPE: &str = "org.nspasteboard.TransientType";
/// Delay before restoring the user's previous clipboard contents after synthetic `Cmd+V`.
pub const RESTORE_DELAY: Duration = Duration::from_millis(750);
/// macOS virtual keycode for physical Right Option (`kVK_RightOption`).
const RIGHT_OPTION_KEYCODE: u16 = 61;
/// Maximum wait for physical Right Option release before aborting synthetic `Cmd+V`.
const MODIFIER_RELEASE_TIMEOUT: Duration = Duration::from_millis(200);
/// Poll interval while waiting for physical Right Option release.
const MODIFIER_RELEASE_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// Brief pause after `Cmd+V` so Electron/Chromium editors commit pasted text before `Return`.
const PASTE_SETTLE_DELAY: Duration = Duration::from_millis(35);
/// Adaptive per-character `CGEvent` delays `(<=12, 13..=28, >28 pending chars)`.
const CHAR_DELAY_NORMAL: Duration = Duration::from_millis(16);
const CHAR_DELAY_MEDIUM: Duration = Duration::from_millis(10);
const CHAR_DELAY_FAST: Duration = Duration::from_millis(5);
/// Extra inter-key delay added for Electron/browser apps that drop rapid synthetic events.
const ELECTRON_EXTRA_KEY_DELAY: Duration = Duration::from_millis(6);
/// Pacing between synthetic Backspace keystrokes.
const BACKSPACE_DELAY: Duration = Duration::from_millis(8);
/// Settle gap between Backspaces and replacement characters.
const BACKSPACE_SETTLE_DELAY: Duration = Duration::from_millis(5);
/// macOS documented limit per `CGEventKeyboardSetUnicodeString` event.
const UNICODE_CHUNK_UTF16: usize = 16;

const ELECTRON_OR_BROWSER_BUNDLE_IDS: &[&str] = &[
    "com.google.chrome",
    "com.google.chrome.canary",
    "org.chromium.chromium",
    "company.thebrowser.browser",
    "com.brave.browser",
    "com.microsoft.edgemac",
    "com.vivaldi.vivaldi",
    "com.operasoftware.opera",
    "org.mozilla.firefox",
    "com.apple.safari",
    "com.tinyspeck.slackmacgap",
    "com.hnc.discord",
    "com.microsoft.vscode",
    "com.microsoft.vscodeinsiders",
    "com.vscodium",
    "com.todesktop.230313mzl4w4u92",
    "com.exafunction.windsurf",
    "com.google.antigravity",
    "notion.id",
    "md.obsidian",
    "com.linear",
    "com.figma.desktop",
    "org.telegram.desktop",
    "desktop.whatsapp",
    "org.tabby",
    "dev.tabby",
    "co.zeit.hyper",
    "com.spotify.client",
];

pub fn is_electron_or_browser(bundle_id: Option<&str>) -> bool {
    bundle_id.is_some_and(|id| {
        let lower = id.to_ascii_lowercase();
        ELECTRON_OR_BROWSER_BUNDLE_IDS.contains(&lower.as_str())
    })
}

/// Decide whether to inject `append` via transient `NSPasteboard` + `Cmd+V` instead of key-by-key events.
pub fn should_paste_fallback(append: &str, bundle_id: Option<&str>, threshold: usize) -> bool {
    if threshold == 0 || append.is_empty() {
        return false;
    }
    if append.contains('\n') && newline_policy(bundle_id) != NewlinePolicy::PlainReturn {
        return false;
    }
    append.chars().count() >= threshold
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveApp {
    pub pid: i32,
    pub bundle_id: Option<String>,
}

/// Rectangle in macOS Accessibility global coordinates (origin at top-left of primary screen).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AxRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    /// True when the rect is an exact text caret position; false when it is a full text-box element.
    pub is_caret: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InjectOutcome {
    Empty,
    /// Typed directly into the focused input box via Unicode `CGEvent`s.
    Typed,
    /// Wrote transient transcript, posted `Cmd+V`, and scheduled pasteboard restore.
    Pasted,
    /// Frontmost app changed mid-dictation; skipped typing and left text on clipboard.
    CopiedFallback,
    /// Failed to post events; left text on clipboard for manual paste.
    CopiedError,
}

/// Snapshot of a single pasteboard item (all UTI types and raw bytes) for lossless restore.
struct SavedPasteboardItem {
    entries: Vec<(String, Vec<u8>)>,
}

/// Capture the currently frontmost application when dictation starts.
pub fn capture_frontmost_app() -> Option<ActiveApp> {
    autoreleasepool(|_| {
        let ws = NSWorkspace::sharedWorkspace();
        let app = ws.frontmostApplication()?;
        let pid = app.processIdentifier();
        let bundle_id = app.bundleIdentifier().map(|s| s.to_string());
        Some(ActiveApp { pid, bundle_id })
    })
}

/// Locate the focused text caret (preferred) or focused text input element bounds
/// using macOS Accessibility APIs.
pub fn focused_input_rect() -> Option<AxRect> {
    unsafe {
        let sys = AXUIElementCreateSystemWide();
        if sys.is_null() {
            return None;
        }
        let focused = copy_ax_attr(sys, "AXFocusedUIElement");
        CFRelease(sys);
        if focused.is_null() {
            return None;
        }

        // 1. Prefer the exact caret bounding box inside text inputs.
        let caret = caret_rect_for_element(focused);
        let result = caret.or_else(|| element_bounds(focused));
        CFRelease(focused);
        result
    }
}

unsafe fn caret_rect_for_element(element: CFTypeRef) -> Option<AxRect> {
    unsafe {
        let range_val = copy_ax_attr(element, "AXSelectedTextRange");
        if range_val.is_null() {
            return None;
        }
        let attr = CFString::new("AXBoundsForRange");
        let mut bounds_val: CFTypeRef = ptr::null();
        let err = AXUIElementCopyParameterizedAttributeValue(
            element,
            attr.as_concrete_TypeRef().cast(),
            range_val,
            &mut bounds_val,
        );
        CFRelease(range_val);
        if err != 0 || bounds_val.is_null() {
            return None;
        }
        let mut rect = CGRectRaw {
            origin: CGPoint::new(0.0, 0.0),
            size: CGSize::new(0.0, 0.0),
        };
        let ok = AXValueGetValue(
            bounds_val,
            AX_VALUE_CGRECT,
            (&mut rect as *mut CGRectRaw).cast(),
        );
        CFRelease(bounds_val);
        if ok && rect.size.height > 0.0 && rect.size.height < 120.0 {
            Some(AxRect {
                x: rect.origin.x,
                y: rect.origin.y,
                width: rect.size.width,
                height: rect.size.height,
                is_caret: true,
            })
        } else {
            None
        }
    }
}

unsafe fn element_bounds(element: CFTypeRef) -> Option<AxRect> {
    unsafe {
        let pos_val = copy_ax_attr(element, "AXPosition");
        let size_val = copy_ax_attr(element, "AXSize");
        if pos_val.is_null() || size_val.is_null() {
            if !pos_val.is_null() {
                CFRelease(pos_val);
            }
            if !size_val.is_null() {
                CFRelease(size_val);
            }
            return None;
        }
        let mut origin = CGPoint::new(0.0, 0.0);
        let mut size = CGSize::new(0.0, 0.0);
        let ok_pos = AXValueGetValue(
            pos_val,
            AX_VALUE_CGPOINT,
            (&mut origin as *mut CGPoint).cast(),
        );
        let ok_size = AXValueGetValue(size_val, AX_VALUE_CGSIZE, (&mut size as *mut CGSize).cast());
        CFRelease(pos_val);
        CFRelease(size_val);
        if ok_pos && ok_size && size.width > 0.0 && size.height > 0.0 {
            Some(AxRect {
                x: origin.x,
                y: origin.y,
                width: size.width,
                height: size.height,
                is_caret: false,
            })
        } else {
            None
        }
    }
}

/// Maximum trailing text kept for heuristic AX continuation matching.
pub const MAX_CONTINUATION_SUFFIX_CHARS: usize = 32;
/// Maximum idle gap between back-to-back dictations eligible for continuation join.
pub const CONTINUATION_TIMEOUT: Duration = Duration::from_secs(20);

/// Allowlisted function words that may be lowercased when continuing mid-sentence.
const CONTINUATION_FUNCTION_WORDS: &[&str] = &[
    "and", "but", "or", "so", "nor", "yet", "because", "which", "that", "who", "whom", "whose",
    "where", "when", "while", "if", "then", "for", "to", "with", "of", "in", "on", "at", "from",
    "by", "as", "about", "into", "onto", "upon", "over", "under", "after", "before", "since",
    "until", "unless", "though", "although", "whereas", "whether", "than",
];

/// Retained `AXUIElement` token kept on the main thread for `CFEqual` identity comparison.
pub struct AxElementRef(CFTypeRef);

impl AxElementRef {
    /// Safety: `raw` must be a valid non-null `AXUIElement` with +1 retain count owned by caller.
    unsafe fn from_owned(raw: CFTypeRef) -> Self {
        Self(raw)
    }

    pub fn same_element(&self, other: &AxElementRef) -> bool {
        unsafe { CFEqual(self.0, other.0) != 0 }
    }
}

impl Clone for AxElementRef {
    fn clone(&self) -> Self {
        let retained = unsafe { CFRetain(self.0) };
        Self(retained)
    }
}

impl Drop for AxElementRef {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

#[derive(Default)]
pub struct CaretContext {
    pub needs_leading_space: bool,
    pub caret_utf16_pos: Option<isize>,
    pub text_before_caret: Option<String>,
    pub element: Option<AxElementRef>,
}

/// Snapshot stored on the main thread to heuristically confirm back-to-back continuation.
pub struct ContinuationState {
    pub pid: i32,
    pub element: AxElementRef,
    pub expected_caret_utf16: isize,
    pub suffix: String,
    pub ended_at: Instant,
    pub ended_sentence: bool,
}

pub fn tail_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    s.chars().skip(count - max_chars).collect()
}

/// Heuristically confirm continuation using all required signals (no global mouse/key tap).
#[allow(clippy::too_many_arguments)]
pub fn is_continuation_match(
    elapsed: Duration,
    current_pid: Option<i32>,
    current_bundle_id: Option<&str>,
    elements_equal: bool,
    current_caret_utf16: Option<isize>,
    current_text_before_caret: Option<&str>,
    prev_pid: i32,
    prev_expected_caret_utf16: isize,
    prev_suffix: &str,
) -> bool {
    if elapsed > CONTINUATION_TIMEOUT {
        return false;
    }
    if is_chat_app(current_bundle_id) || is_terminal_or_ide(current_bundle_id) {
        return false;
    }
    if current_pid != Some(prev_pid) || !elements_equal {
        return false;
    }
    if current_caret_utf16 != Some(prev_expected_caret_utf16) {
        return false;
    }
    if prev_suffix.is_empty() {
        return false;
    }
    current_text_before_caret.is_some_and(|before| before.ends_with(prev_suffix))
}

/// Lowercase the leading word only when continuing mid-sentence, the leading word did not
/// come from a dictionary/vocab/regex replacement, and the word is in
/// `CONTINUATION_FUNCTION_WORDS` (never acronyms, camelCase, or `"I"`).
pub fn apply_continuation_join(
    text: &str,
    ended_sentence: bool,
    leading_is_replacement: bool,
) -> String {
    if ended_sentence || leading_is_replacement || text.is_empty() {
        return text.to_string();
    }
    let lead_ws = text
        .char_indices()
        .find(|&(_, ch)| !ch.is_whitespace())
        .map(|(idx, _)| idx);
    let Some(word_start) = lead_ws else {
        return text.to_string();
    };
    let rest = &text[word_start..];
    let word_end = word_start
        + rest
            .char_indices()
            .find(|&(_, ch)| !ch.is_alphabetic())
            .map(|(idx, _)| idx)
            .unwrap_or(rest.len());
    let word = &text[word_start..word_end];
    if word.is_empty() {
        return text.to_string();
    }
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return text.to_string();
    };
    if !first.is_uppercase() {
        return text.to_string();
    }
    // Leave ALL-CAPS acronyms and internal-uppercase terms untouched.
    if chars.any(|c| c.is_uppercase()) {
        return text.to_string();
    }
    let lower = word.to_ascii_lowercase();
    if !CONTINUATION_FUNCTION_WORDS.contains(&lower.as_str()) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..word_start]);
    out.push_str(&lower);
    out.push_str(&text[word_end..]);
    out
}

/// Capture leading-space decision, caret UTF-16 position, trailing text before caret, and
/// focused `AXUIElement` identity in a single Accessibility round-trip.
pub fn capture_caret_context() -> CaretContext {
    unsafe {
        let sys = AXUIElementCreateSystemWide();
        if sys.is_null() {
            return CaretContext::default();
        }
        let focused = copy_ax_attr(sys, "AXFocusedUIElement");
        CFRelease(sys);
        if focused.is_null() {
            return CaretContext::default();
        }

        let ctx = caret_context_for_element(focused);
        CaretContext {
            element: Some(AxElementRef::from_owned(focused)),
            ..ctx
        }
    }
}

/// Returns true if a single leading space should be prepended before dictating into the
/// currently focused Accessibility text element. Fails silently (`false`) when the app
/// does not expose `AXValue` / `AXSelectedTextRange`.
#[allow(dead_code)]
pub fn needs_leading_space() -> bool {
    capture_caret_context().needs_leading_space
}

unsafe fn caret_context_for_element(element: CFTypeRef) -> CaretContext {
    unsafe {
        let range_val = copy_ax_attr(element, "AXSelectedTextRange");
        if range_val.is_null() {
            return CaretContext::default();
        }
        let mut range = CFRangeRaw {
            location: 0,
            length: 0,
        };
        let ok = AXValueGetValue(
            range_val,
            AX_VALUE_CFRANGE,
            (&mut range as *mut CFRangeRaw).cast(),
        );
        CFRelease(range_val);
        if !ok || range.location < 0 {
            return CaretContext::default();
        }

        let value_val = copy_ax_attr(element, "AXValue");
        if value_val.is_null() {
            return CaretContext {
                caret_utf16_pos: Some(range.location),
                ..CaretContext::default()
            };
        }
        if CFGetTypeID(value_val) != CFString::type_id() {
            CFRelease(value_val);
            return CaretContext {
                caret_utf16_pos: Some(range.location),
                ..CaretContext::default()
            };
        }
        let cf_text = CFString::wrap_under_create_rule(value_val.cast());
        let text = cf_text.to_string();
        let needs_space = should_prepend_leading_space(&text, range.location);
        let text_before =
            slice_before_utf16_caret(&text, range.location, MAX_CONTINUATION_SUFFIX_CHARS);
        CaretContext {
            needs_leading_space: needs_space,
            caret_utf16_pos: Some(range.location),
            text_before_caret: text_before,
            element: None,
        }
    }
}

fn slice_before_utf16_caret(
    value: &str,
    caret_utf16_pos: isize,
    max_chars: usize,
) -> Option<String> {
    if caret_utf16_pos < 0 {
        return None;
    }
    let target = caret_utf16_pos as usize;
    let mut utf16_pos = 0usize;
    let mut byte_end = 0usize;
    for (idx, ch) in value.char_indices() {
        if utf16_pos == target {
            byte_end = idx;
            break;
        }
        let next_pos = utf16_pos + ch.len_utf16();
        if next_pos > target {
            return None;
        }
        utf16_pos = next_pos;
        byte_end = idx + ch.len_utf8();
    }
    if utf16_pos != target {
        return None;
    }
    Some(tail_chars(&value[..byte_end], max_chars))
}

/// Pure decision helper for smart leading space using `AXSelectedTextRange.location` (UTF-16 index).
pub fn should_prepend_leading_space(value: &str, caret_utf16_pos: isize) -> bool {
    if caret_utf16_pos <= 0 {
        return false;
    }
    let target = caret_utf16_pos as usize;
    let mut utf16_pos = 0usize;
    let mut prev_char = None;
    for ch in value.chars() {
        let next_pos = utf16_pos + ch.len_utf16();
        if next_pos > target {
            return false;
        }
        prev_char = Some(ch);
        utf16_pos = next_pos;
        if utf16_pos == target {
            break;
        }
    }
    let Some(prev) = prev_char else {
        return false;
    };
    if utf16_pos != target {
        return false;
    }
    !prev.is_whitespace() && !matches!(prev, '(' | '[' | '{' | '"' | '\'')
}

unsafe fn copy_ax_attr(element: CFTypeRef, name: &str) -> CFTypeRef {
    let attr = CFString::new(name);
    let mut value: CFTypeRef = ptr::null();
    let err = unsafe {
        AXUIElementCopyAttributeValue(element, attr.as_concrete_TypeRef().cast(), &mut value)
    };
    if err == 0 { value } else { ptr::null() }
}

/// Copy `text` onto the general pasteboard (non-transient, kept for manual pasting).
pub fn copy_to_clipboard(text: &str) {
    autoreleasepool(|_| {
        let pb = NSPasteboard::generalPasteboard();
        pb.clearContents();
        let ns_text = NSString::from_str(text);
        unsafe {
            let _ = pb.setString_forType(&ns_text, NSPasteboardTypeString);
        }
    });
}

/// Apply an incremental diff (`backspaces` then Unicode `append`) directly into the
/// focused text input box without touching the clipboard.
pub fn apply_text_diff(
    backspaces: usize,
    append: &str,
    expected_app: Option<&ActiveApp>,
) -> InjectOutcome {
    if backspaces == 0 && append.is_empty() {
        return InjectOutcome::Empty;
    }

    if let Some(expected) = expected_app {
        let current = capture_frontmost_app();
        if current.map(|a| a.pid) != Some(expected.pid) {
            if !append.is_empty() {
                copy_to_clipboard(append);
            }
            return InjectOutcome::CopiedFallback;
        }
    }

    if backspaces > 0 && post_backspaces(backspaces).is_err() {
        return InjectOutcome::CopiedError;
    }
    if backspaces > 0 && !append.is_empty() {
        thread::sleep(BACKSPACE_SETTLE_DELAY);
    }
    if !append.is_empty() && post_unicode_text(append).is_err() {
        copy_to_clipboard(append);
        return InjectOutcome::CopiedError;
    }

    InjectOutcome::Typed
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PasteError {
    /// Physical Right Option (keycode 61) stayed held past `MODIFIER_RELEASE_TIMEOUT`.
    ModifierHeld,
    /// Frontmost application PID changed while waiting for modifier release.
    FocusChanged,
    /// Failed to synthesize `Cmd+V` events.
    PostFailed,
}

trait PasteboardOps: Send + 'static {
    type Snapshot: Send + 'static;

    fn change_count(&self) -> isize;
    fn snapshot(&self) -> Self::Snapshot;
    fn write_transient_text(&mut self, text: &str) -> isize;
    fn restore(&mut self, snapshot: &Self::Snapshot);
}

struct RealPasteboard;

impl PasteboardOps for RealPasteboard {
    type Snapshot = Vec<SavedPasteboardItem>;

    fn change_count(&self) -> isize {
        autoreleasepool(|_| NSPasteboard::generalPasteboard().changeCount())
    }

    fn snapshot(&self) -> Self::Snapshot {
        autoreleasepool(|_| snapshot_pasteboard(&NSPasteboard::generalPasteboard()))
    }

    fn write_transient_text(&mut self, text: &str) -> isize {
        autoreleasepool(|_| write_transient_text(&NSPasteboard::generalPasteboard(), text))
    }

    fn restore(&mut self, snapshot: &Self::Snapshot) {
        autoreleasepool(|_| restore_pasteboard(&NSPasteboard::generalPasteboard(), snapshot));
    }
}

struct PendingRestore<S> {
    snapshot: S,
    expected_change_count: isize,
    deadline: Option<Instant>,
}

struct RestoreInner<P: PasteboardOps> {
    pb: P,
    pending: Option<PendingRestore<P::Snapshot>>,
    timer_started: bool,
    shutdown: bool,
}

enum TimerStep {
    Idle,
    Wait(Duration),
    Restored,
    Skipped,
    Shutdown,
}

fn step_restore<P: PasteboardOps>(inner: &mut RestoreInner<P>, now: Instant) -> TimerStep {
    if inner.shutdown {
        return TimerStep::Shutdown;
    }
    let Some(pending) = &inner.pending else {
        return TimerStep::Idle;
    };
    let Some(deadline) = pending.deadline else {
        return TimerStep::Idle;
    };
    if now < deadline {
        return TimerStep::Wait(deadline - now);
    }
    let pending = inner.pending.take().expect("checked above");
    if inner.pb.change_count() == pending.expected_change_count {
        inner.pb.restore(&pending.snapshot);
        TimerStep::Restored
    } else {
        TimerStep::Skipped
    }
}

fn restore_timer_loop<P: PasteboardOps>(shared: Arc<(Mutex<RestoreInner<P>>, Condvar)>) {
    let (lock, cvar) = &*shared;
    let mut inner = lock.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        match step_restore(&mut inner, Instant::now()) {
            TimerStep::Shutdown => break,
            TimerStep::Idle => {
                inner = cvar.wait(inner).unwrap_or_else(|e| e.into_inner());
            }
            TimerStep::Wait(dur) => {
                let (guard, _) = cvar
                    .wait_timeout(inner, dur)
                    .unwrap_or_else(|e| e.into_inner());
                inner = guard;
            }
            TimerStep::Restored | TimerStep::Skipped => continue,
        }
    }
}

struct PasteRestoreSlot<P: PasteboardOps> {
    shared: Arc<(Mutex<RestoreInner<P>>, Condvar)>,
    timer_thread: Mutex<Option<JoinHandle<()>>>,
    restore_delay: Duration,
}

impl<P: PasteboardOps> PasteRestoreSlot<P> {
    fn new(pb: P, restore_delay: Duration) -> Self {
        Self {
            shared: Arc::new((
                Mutex::new(RestoreInner {
                    pb,
                    pending: None,
                    timer_started: false,
                    shutdown: false,
                }),
                Condvar::new(),
            )),
            timer_thread: Mutex::new(None),
            restore_delay,
        }
    }

    fn begin_paste(&self, text: &str) -> isize {
        let (lock, cvar) = &*self.shared;
        let mut inner = lock.lock().unwrap_or_else(|e| e.into_inner());
        let current_count = inner.pb.change_count();
        let keep_existing = inner
            .pending
            .as_ref()
            .is_some_and(|p| p.expected_change_count == current_count);

        let written_count = if keep_existing {
            let count = inner.pb.write_transient_text(text);
            if let Some(pending) = inner.pending.as_mut() {
                pending.expected_change_count = count;
                pending.deadline = None;
            }
            count
        } else {
            let snapshot = inner.pb.snapshot();
            let count = inner.pb.write_transient_text(text);
            inner.pending = Some(PendingRestore {
                snapshot,
                expected_change_count: count,
                deadline: None,
            });
            count
        };
        cvar.notify_all();
        written_count
    }

    fn cancel_pending(&self, written_count: isize) {
        let (lock, cvar) = &*self.shared;
        let mut inner = lock.lock().unwrap_or_else(|e| e.into_inner());
        if inner
            .pending
            .as_ref()
            .is_some_and(|p| p.expected_change_count == written_count)
        {
            inner.pending = None;
            cvar.notify_all();
        }
    }

    fn arm_restore(&self, written_count: isize) {
        self.arm_restore_at(written_count, Instant::now() + self.restore_delay, true);
    }

    fn arm_restore_at(&self, written_count: isize, deadline: Instant, spawn_timer: bool) {
        let (lock, cvar) = &*self.shared;
        let mut inner = lock.lock().unwrap_or_else(|e| e.into_inner());
        let Some(pending) = inner.pending.as_mut() else {
            return;
        };
        if pending.expected_change_count != written_count {
            return;
        }
        pending.deadline = Some(deadline);
        let should_spawn = spawn_timer && !inner.timer_started;
        if should_spawn {
            inner.timer_started = true;
        }
        cvar.notify_all();
        drop(inner);

        if should_spawn {
            let shared = Arc::clone(&self.shared);
            let handle = thread::Builder::new()
                .name("hush-pb-restore".into())
                .spawn(move || restore_timer_loop(shared))
                .ok();
            let mut slot = self.timer_thread.lock().unwrap_or_else(|e| e.into_inner());
            *slot = handle;
        }
    }

    #[cfg(test)]
    fn fire_if_due(&self, now: Instant) -> TimerStep {
        let (lock, _) = &*self.shared;
        let mut inner = lock.lock().unwrap_or_else(|e| e.into_inner());
        step_restore(&mut inner, now)
    }

    #[cfg(test)]
    fn has_pending(&self) -> bool {
        let (lock, _) = &*self.shared;
        lock.lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .is_some()
    }
}

impl<P: PasteboardOps> Drop for PasteRestoreSlot<P> {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.shared;
        {
            let mut inner = lock.lock().unwrap_or_else(|e| e.into_inner());
            inner.shutdown = true;
            cvar.notify_all();
        }
        if let Some(handle) = self
            .timer_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }
}

static PASTE_RESTORE: OnceLock<PasteRestoreSlot<RealPasteboard>> = OnceLock::new();

fn global_paste_restore() -> &'static PasteRestoreSlot<RealPasteboard> {
    PASTE_RESTORE.get_or_init(|| PasteRestoreSlot::new(RealPasteboard, RESTORE_DELAY))
}

fn is_right_option_key_down() -> bool {
    #[cfg(target_os = "macos")]
    unsafe {
        CGEventSourceKeyState(CGEventSourceStateID::HIDSystemState, RIGHT_OPTION_KEYCODE)
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

fn wait_for_right_option_release(
    mut is_down: impl FnMut() -> bool,
    sleep: impl Fn(Duration),
    timeout: Duration,
    poll: Duration,
) -> bool {
    if !is_down() {
        return true;
    }
    let mut waited = Duration::ZERO;
    while waited < timeout {
        let step = poll.min(timeout - waited);
        sleep(step);
        waited += step;
        if !is_down() {
            return true;
        }
    }
    false
}

struct PasteHooks<K, P, V, C, S> {
    is_right_option_down: K,
    frontmost_pid: P,
    post_cmd_v: V,
    copy_fallback: C,
    sleep: S,
}

fn execute_paste_sequence<PB, K, P, V, C, S>(
    restore_slot: &PasteRestoreSlot<PB>,
    text: &str,
    paste_keycode: u16,
    expected_pid: Option<i32>,
    hooks: PasteHooks<K, P, V, C, S>,
    arm_timer: bool,
) -> Result<(), PasteError>
where
    PB: PasteboardOps,
    K: FnMut() -> bool,
    P: Fn() -> Option<i32>,
    V: FnOnce(u16) -> Result<(), ()>,
    C: FnOnce(&str),
    S: Fn(Duration),
{
    let written_count = restore_slot.begin_paste(text);

    if !wait_for_right_option_release(
        hooks.is_right_option_down,
        &hooks.sleep,
        MODIFIER_RELEASE_TIMEOUT,
        MODIFIER_RELEASE_POLL_INTERVAL,
    ) {
        restore_slot.cancel_pending(written_count);
        eprintln!(
            "[hush-inject] Right Option still held after {}ms; transcript left on clipboard",
            MODIFIER_RELEASE_TIMEOUT.as_millis()
        );
        return Err(PasteError::ModifierHeld);
    }

    if !pid_matches_fn(&hooks.frontmost_pid, expected_pid) {
        restore_slot.cancel_pending(written_count);
        return Err(PasteError::FocusChanged);
    }

    if (hooks.post_cmd_v)(paste_keycode).is_err() {
        restore_slot.cancel_pending(written_count);
        (hooks.copy_fallback)(text);
        return Err(PasteError::PostFailed);
    }

    if arm_timer {
        restore_slot.arm_restore(written_count);
    } else {
        restore_slot.arm_restore_at(
            written_count,
            Instant::now() + restore_slot.restore_delay,
            false,
        );
    }
    Ok(())
}

trait TypeBackend: 'static {
    fn frontmost_pid(&self) -> Option<i32>;
    fn frontmost_app(&self) -> Option<ActiveApp> {
        self.frontmost_pid().map(|pid| ActiveApp {
            pid,
            bundle_id: None,
        })
    }
    fn post_backspace(&mut self) -> Result<(), ()>;
    fn post_char(&mut self, ch: char) -> Result<(), ()>;
    fn post_paste(
        &mut self,
        text: &str,
        paste_keycode: u16,
        expected_pid: Option<i32>,
    ) -> Result<(), PasteError>;
    fn post_newline(&mut self, shift: bool) -> Result<(), ()>;
    fn post_return(&mut self) -> Result<(), ()>;
    fn copy_to_clipboard(&mut self, text: &str);
    fn on_focus_lost(&mut self, session_id: u64, copied: bool);
    fn sleep(&self, dur: Duration);
}

struct RealTypeBackend<F> {
    on_focus_lost: F,
    event_source: Option<CGEventSource>,
}

impl<F: Fn(u64, bool) + 'static> RealTypeBackend<F> {
    fn new(on_focus_lost: F) -> Self {
        Self {
            on_focus_lost,
            event_source: None,
        }
    }

    fn event_source(&mut self) -> Result<CGEventSource, ()> {
        if let Some(source) = &self.event_source {
            return Ok(source.clone());
        }
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)?;
        self.event_source = Some(source.clone());
        Ok(source)
    }
}

impl<F: Fn(u64, bool) + 'static> TypeBackend for RealTypeBackend<F> {
    fn frontmost_pid(&self) -> Option<i32> {
        capture_frontmost_app().map(|a| a.pid)
    }

    fn frontmost_app(&self) -> Option<ActiveApp> {
        capture_frontmost_app()
    }

    fn post_backspace(&mut self) -> Result<(), ()> {
        post_backspaces(1)
    }

    fn post_char(&mut self, ch: char) -> Result<(), ()> {
        let source = self.event_source()?;
        let mut utf16_buf = [0u16; 2];
        let chunk = ch.encode_utf16(&mut utf16_buf);
        let down = CGEvent::new_keyboard_event(source.clone(), 0, true)?;
        let up = CGEvent::new_keyboard_event(source, 0, false)?;
        down.set_flags(CGEventFlags::empty());
        up.set_flags(CGEventFlags::empty());
        down.set_string_from_utf16_unchecked(chunk);
        up.set_string_from_utf16_unchecked(chunk);
        down.post(CGEventTapLocation::HID);
        up.post(CGEventTapLocation::HID);
        Ok(())
    }

    fn post_paste(
        &mut self,
        text: &str,
        paste_keycode: u16,
        expected_pid: Option<i32>,
    ) -> Result<(), PasteError> {
        execute_paste_sequence(
            global_paste_restore(),
            text,
            paste_keycode,
            expected_pid,
            PasteHooks {
                is_right_option_down: is_right_option_key_down,
                frontmost_pid: || self.frontmost_pid(),
                post_cmd_v,
                copy_fallback: copy_to_clipboard,
                sleep: |dur| self.sleep(dur),
            },
            true,
        )
    }

    fn post_newline(&mut self, shift: bool) -> Result<(), ()> {
        if post_return_key(shift) {
            Ok(())
        } else {
            Err(())
        }
    }

    fn post_return(&mut self) -> Result<(), ()> {
        if post_return() { Ok(()) } else { Err(()) }
    }

    fn copy_to_clipboard(&mut self, text: &str) {
        copy_to_clipboard(text);
    }

    fn on_focus_lost(&mut self, session_id: u64, copied: bool) {
        (self.on_focus_lost)(session_id, copied);
    }

    fn sleep(&self, dur: Duration) {
        thread::sleep(dur);
    }
}

enum TypeJob {
    SetTranscript {
        session_id: u64,
        text: String,
    },
    Diff {
        session_id: u64,
        backspaces: usize,
        append: String,
        expected_app: Option<ActiveApp>,
        effective_policy: NewlinePolicy,
        shift_return: bool,
        slow_app: bool,
        use_paste: bool,
        paste_keycode: u16,
    },
    Enter {
        session_id: u64,
        expected_app: Option<ActiveApp>,
        effective_policy: NewlinePolicy,
    },
    Shutdown,
}

/// Dedicated background worker that types text smoothly character-by-character
/// (with transient `Cmd+V` fallback for long or Electron/browser utterances) without
/// blocking the 60 fps indicator thread, guaranteeing strict FIFO ordering before `Return`.
pub struct TypeWorker {
    tx: Sender<TypeJob>,
    pending_chars: Arc<AtomicUsize>,
    paste_fallback_chars: Arc<AtomicUsize>,
    paste_keycode_resolver: fn() -> u16,
    join: Option<JoinHandle<()>>,
}

impl TypeWorker {
    pub fn spawn(on_focus_lost: impl Fn(u64, bool) + Send + 'static) -> Self {
        Self::spawn_with_backend_factory(
            move || RealTypeBackend::new(on_focus_lost),
            current_paste_keycode,
        )
    }

    #[cfg(test)]
    fn spawn_with_backend(backend: impl TypeBackend + Send) -> Self {
        Self::spawn_with_backend_and_resolver(backend, default_paste_keycode)
    }

    #[cfg(test)]
    fn spawn_with_backend_and_resolver(
        backend: impl TypeBackend + Send,
        paste_keycode_resolver: fn() -> u16,
    ) -> Self {
        Self::spawn_with_backend_factory(move || backend, paste_keycode_resolver)
    }

    fn spawn_with_backend_factory<B: TypeBackend>(
        make_backend: impl FnOnce() -> B + Send + 'static,
        paste_keycode_resolver: fn() -> u16,
    ) -> Self {
        let (tx, rx) = mpsc::channel::<TypeJob>();
        let pending_chars = Arc::new(AtomicUsize::new(0));
        let pending_bg = Arc::clone(&pending_chars);
        let paste_fallback_chars = Arc::new(AtomicUsize::new(DEFAULT_PASTE_FALLBACK_CHARS));

        let join = thread::Builder::new()
            .name("hush-typer".into())
            .spawn(move || {
                let mut backend = make_backend();
                let mut aborted_session: Option<u64> = None;
                let mut session_transcript: Option<(u64, String)> = None;

                while let Ok(job) = rx.recv() {
                    match job {
                        TypeJob::SetTranscript { session_id, text } => {
                            if aborted_session != Some(session_id) {
                                session_transcript = Some((session_id, text));
                            }
                        }
                        TypeJob::Diff {
                            session_id,
                            backspaces,
                            append,
                            expected_app,
                            effective_policy,
                            shift_return,
                            slow_app,
                            use_paste,
                            paste_keycode,
                        } => {
                            let expected_pid = expected_app.as_ref().map(|a| a.pid);
                            let mut remaining = append.chars().count();
                            if aborted_session == Some(session_id) {
                                sub_pending(&pending_bg, remaining);
                                continue;
                            }

                            let mut lost_focus = false;
                            for _ in 0..backspaces {
                                if !target_matches(
                                    &backend,
                                    expected_app.as_ref(),
                                    effective_policy,
                                ) {
                                    abort_session(
                                        &mut backend,
                                        &mut aborted_session,
                                        &mut session_transcript,
                                        session_id,
                                    );
                                    sub_pending(&pending_bg, remaining);
                                    lost_focus = true;
                                    break;
                                }
                                if backend.post_backspace().is_err() {
                                    break;
                                }
                                backend.sleep(BACKSPACE_DELAY);
                            }
                            if lost_focus {
                                continue;
                            }

                            if backspaces > 0 && !append.is_empty() {
                                backend.sleep(BACKSPACE_SETTLE_DELAY);
                            }

                            if use_paste && !append.is_empty() {
                                if !target_matches(
                                    &backend,
                                    expected_app.as_ref(),
                                    effective_policy,
                                ) {
                                    abort_session(
                                        &mut backend,
                                        &mut aborted_session,
                                        &mut session_transcript,
                                        session_id,
                                    );
                                    sub_pending(&pending_bg, remaining);
                                    continue;
                                }
                                match backend.post_paste(&append, paste_keycode, expected_pid) {
                                    Ok(()) => {
                                        sub_pending(&pending_bg, remaining);
                                        backend.sleep(PASTE_SETTLE_DELAY);
                                    }
                                    Err(PasteError::FocusChanged) => {
                                        abort_session(
                                            &mut backend,
                                            &mut aborted_session,
                                            &mut session_transcript,
                                            session_id,
                                        );
                                        sub_pending(&pending_bg, remaining);
                                    }
                                    Err(PasteError::ModifierHeld) => {
                                        abort_modifier_timeout(
                                            &mut backend,
                                            &mut aborted_session,
                                            &mut session_transcript,
                                            session_id,
                                        );
                                        sub_pending(&pending_bg, remaining);
                                    }
                                    Err(PasteError::PostFailed) => {
                                        sub_pending(&pending_bg, remaining);
                                    }
                                }
                                continue;
                            }

                            for ch in append.chars() {
                                if !target_matches(
                                    &backend,
                                    expected_app.as_ref(),
                                    effective_policy,
                                ) {
                                    abort_session(
                                        &mut backend,
                                        &mut aborted_session,
                                        &mut session_transcript,
                                        session_id,
                                    );
                                    sub_pending(&pending_bg, remaining);
                                    break;
                                }
                                let posted = if ch == '\n' {
                                    backend.post_newline(shift_return)
                                } else {
                                    backend.post_char(ch)
                                };
                                if posted.is_err() {
                                    sub_pending(&pending_bg, remaining);
                                    break;
                                }
                                remaining -= 1;
                                let rem_total = saturating_sub_atomic(&pending_bg, 1);
                                backend.sleep(char_delay_for_app(rem_total, slow_app));
                            }
                        }
                        TypeJob::Enter {
                            session_id,
                            expected_app,
                            effective_policy,
                        } => {
                            if aborted_session == Some(session_id) {
                                continue;
                            }
                            if !target_matches(&backend, expected_app.as_ref(), effective_policy) {
                                abort_session(
                                    &mut backend,
                                    &mut aborted_session,
                                    &mut session_transcript,
                                    session_id,
                                );
                                continue;
                            }
                            backend.sleep(Duration::from_millis(35));
                            if !target_matches(&backend, expected_app.as_ref(), effective_policy) {
                                abort_session(
                                    &mut backend,
                                    &mut aborted_session,
                                    &mut session_transcript,
                                    session_id,
                                );
                                continue;
                            }
                            let _ = backend.post_return();
                        }
                        TypeJob::Shutdown => break,
                    }
                }
            })
            .expect("failed to spawn typer thread");

        Self {
            tx,
            pending_chars,
            paste_fallback_chars,
            paste_keycode_resolver,
            join: Some(join),
        }
    }

    pub fn set_paste_fallback_chars(&self, threshold: usize) {
        self.paste_fallback_chars
            .store(threshold, Ordering::Relaxed);
    }

    pub fn set_session_transcript(&self, session_id: u64, text: String) {
        let _ = self.tx.send(TypeJob::SetTranscript { session_id, text });
    }

    pub fn enqueue_diff(
        &self,
        session_id: u64,
        backspaces: usize,
        append: String,
        expected_app: Option<ActiveApp>,
    ) {
        self.enqueue_diff_traced(session_id, backspaces, append, expected_app, false, None);
    }

    pub fn enqueue_diff_traced(
        &self,
        session_id: u64,
        backspaces: usize,
        append: String,
        expected_app: Option<ActiveApp>,
        is_final: bool,
        trace: Option<UtteranceTrace>,
    ) {
        if backspaces == 0 && append.is_empty() {
            return;
        }
        let bundle_id = expected_app.as_ref().and_then(|a| a.bundle_id.as_deref());
        let policy = newline_policy(bundle_id);
        let append = apply_newline_policy(&append, policy);
        let shift_return = policy == NewlinePolicy::ShiftReturn;
        let slow_app = is_electron_or_browser(bundle_id);
        let threshold = self.paste_fallback_chars.load(Ordering::Relaxed);
        let use_paste = is_final && should_paste_fallback(&append, bundle_id, threshold);
        let paste_keycode = if use_paste {
            (self.paste_keycode_resolver)()
        } else {
            KeyCode::ANSI_V
        };
        if let Some(t) = trace {
            let mode = if use_paste { "paste" } else { "cgevent" };
            t.typeworker_enqueue(mode, is_final, &append);
        }
        self.pending_chars
            .fetch_add(append.chars().count(), Ordering::Relaxed);
        let _ = self.tx.send(TypeJob::Diff {
            session_id,
            backspaces,
            append,
            expected_app,
            effective_policy: policy,
            shift_return,
            slow_app,
            use_paste,
            paste_keycode,
        });
    }

    pub fn enqueue_enter(&self, session_id: u64, expected_app: Option<ActiveApp>) {
        let effective_policy =
            newline_policy(expected_app.as_ref().and_then(|a| a.bundle_id.as_deref()));
        let _ = self.tx.send(TypeJob::Enter {
            session_id,
            expected_app,
            effective_policy,
        });
    }

    pub fn shutdown(mut self) {
        let _ = self.tx.send(TypeJob::Shutdown);
        if let Some(h) = self.join.take() {
            let _ = h.join();
        }
    }
}

impl Drop for TypeWorker {
    fn drop(&mut self) {
        let _ = self.tx.send(TypeJob::Shutdown);
        if let Some(h) = self.join.take() {
            let _ = h.join();
        }
    }
}

fn policy_strictness(policy: NewlinePolicy) -> u8 {
    match policy {
        NewlinePolicy::PlainReturn => 0,
        NewlinePolicy::ShiftReturn => 1,
        NewlinePolicy::ReplaceWithSpace => 2,
    }
}

/// Returns `true` when injection must abort because the focused app no longer matches
/// `expected` (PID or bundle ID mismatch, or unknown target now focused on a stricter policy).
fn should_abort_for_target_change(
    expected: Option<&ActiveApp>,
    current: Option<&ActiveApp>,
    effective_policy: NewlinePolicy,
) -> bool {
    match (expected, current) {
        (Some(exp), Some(cur)) => {
            if cur.pid != exp.pid {
                return true;
            }
            if let Some(cur_bundle) = cur.bundle_id.as_deref() {
                !exp.bundle_id
                    .as_deref()
                    .is_some_and(|exp_bundle| cur_bundle.eq_ignore_ascii_case(exp_bundle))
            } else {
                false
            }
        }
        (Some(_), None) => true,
        (None, Some(cur)) => {
            let cur_policy = newline_policy(cur.bundle_id.as_deref());
            policy_strictness(cur_policy) > policy_strictness(effective_policy)
        }
        (None, None) => false,
    }
}

fn target_matches(
    backend: &impl TypeBackend,
    expected: Option<&ActiveApp>,
    effective_policy: NewlinePolicy,
) -> bool {
    let current = backend.frontmost_app();
    !should_abort_for_target_change(expected, current.as_ref(), effective_policy)
}

fn pid_matches_fn(frontmost_pid: &impl Fn() -> Option<i32>, expected_pid: Option<i32>) -> bool {
    expected_pid.is_none_or(|exp| frontmost_pid() == Some(exp))
}

fn saturating_sub_atomic(atomic: &AtomicUsize, count: usize) -> usize {
    let mut current = atomic.load(Ordering::Relaxed);
    loop {
        let next = current.saturating_sub(count);
        match atomic.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(actual) => current = actual,
        }
    }
}

fn sub_pending(pending: &AtomicUsize, count: usize) {
    if count > 0 {
        let _ = saturating_sub_atomic(pending, count);
    }
}

fn abort_session(
    backend: &mut impl TypeBackend,
    aborted_session: &mut Option<u64>,
    session_transcript: &mut Option<(u64, String)>,
    session_id: u64,
) {
    if *aborted_session == Some(session_id) {
        return;
    }
    *aborted_session = Some(session_id);
    let copied = if let Some((sid, text)) = session_transcript.take() {
        if sid == session_id && !text.is_empty() {
            backend.copy_to_clipboard(&text);
            true
        } else {
            false
        }
    } else {
        false
    };
    backend.on_focus_lost(session_id, copied);
}

fn abort_modifier_timeout(
    backend: &mut impl TypeBackend,
    aborted_session: &mut Option<u64>,
    session_transcript: &mut Option<(u64, String)>,
    session_id: u64,
) {
    if *aborted_session == Some(session_id) {
        return;
    }
    *aborted_session = Some(session_id);
    if let Some((sid, text)) = session_transcript.take()
        && sid == session_id
        && !text.is_empty()
    {
        backend.copy_to_clipboard(&text);
    }
    backend.on_focus_lost(session_id, true);
}

/// Adaptive typing delay keeps short phrases responsive while catching up on longer queues.
fn char_delay(pending: usize) -> Duration {
    if pending > 28 {
        CHAR_DELAY_FAST
    } else if pending > 12 {
        CHAR_DELAY_MEDIUM
    } else {
        CHAR_DELAY_NORMAL
    }
}

fn char_delay_for_app(pending: usize, slow_app: bool) -> Duration {
    let base = char_delay(pending);
    if slow_app {
        base + ELECTRON_EXTRA_KEY_DELAY
    } else {
        base
    }
}

fn post_backspaces(count: usize) -> Result<(), ()> {
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)?;
    for _ in 0..count {
        let down = CGEvent::new_keyboard_event(source.clone(), KeyCode::DELETE, true)?;
        let up = CGEvent::new_keyboard_event(source.clone(), KeyCode::DELETE, false)?;
        down.set_flags(CGEventFlags::empty());
        up.set_flags(CGEventFlags::empty());
        down.post(CGEventTapLocation::HID);
        up.post(CGEventTapLocation::HID);
    }
    Ok(())
}

/// Type `text` directly into the focused text input box using Unicode `CGEvent`s,
/// without touching the user's clipboard.
///
/// Split normalized text into Unicode runs and newline key events according to `policy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextSegment<'a> {
    Unicode(&'a str),
    Newline { shift: bool },
}

fn split_text_for_newline_policy(text: &str, policy: NewlinePolicy) -> Vec<TextSegment<'_>> {
    if policy == NewlinePolicy::PlainReturn || !text.contains('\n') {
        return if text.is_empty() {
            Vec::new()
        } else {
            vec![TextSegment::Unicode(text)]
        };
    }
    let shift = policy == NewlinePolicy::ShiftReturn;
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(pos) = rest.find('\n') {
        if pos > 0 {
            out.push(TextSegment::Unicode(&rest[..pos]));
        }
        out.push(TextSegment::Newline { shift });
        rest = &rest[pos + 1..];
    }
    if !rest.is_empty() {
        out.push(TextSegment::Unicode(rest));
    }
    out
}

fn post_text_with_newline_policy(text: &str, policy: NewlinePolicy) -> Result<(), ()> {
    for seg in split_text_for_newline_policy(text, policy) {
        match seg {
            TextSegment::Unicode(s) => post_unicode_text(s)?,
            TextSegment::Newline { shift } => {
                if !post_return_key(shift) {
                    return Err(());
                }
            }
        }
    }
    Ok(())
}

/// Type finalized `text` directly as Unicode `CGEvent`s into the currently focused field.
/// Clears modifier flags on each synthetic event so a held Right Option key never
/// mangles typed letters into Option-key symbols.
pub fn type_text_inline(text: &str, expected_app: Option<&ActiveApp>) -> InjectOutcome {
    if text.is_empty() {
        return InjectOutcome::Empty;
    }

    let bundle_id = expected_app.as_ref().and_then(|a| a.bundle_id.as_deref());
    let policy = newline_policy(bundle_id);
    let text = apply_newline_policy(text, policy);
    if text.is_empty() {
        return InjectOutcome::Empty;
    }

    if should_abort_for_target_change(expected_app, capture_frontmost_app().as_ref(), policy) {
        copy_to_clipboard(&text);
        return InjectOutcome::CopiedFallback;
    }

    if post_text_with_newline_policy(&text, policy).is_err() {
        copy_to_clipboard(&text);
        return InjectOutcome::CopiedError;
    }

    InjectOutcome::Typed
}

fn post_unicode_text(text: &str) -> Result<(), ()> {
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)?;
    let utf16: Vec<u16> = text.encode_utf16().collect();
    if utf16.is_empty() {
        return Ok(());
    }

    let mut idx = 0usize;
    while idx < utf16.len() {
        let mut end = (idx + UNICODE_CHUNK_UTF16).min(utf16.len());
        // Never split a UTF-16 surrogate pair across two events.
        if end < utf16.len() && (0xD800..=0xDBFF).contains(&utf16[end - 1]) {
            end -= 1;
            if end == idx {
                end = (idx + 2).min(utf16.len());
            }
        }
        let chunk = &utf16[idx..end];
        let down = CGEvent::new_keyboard_event(source.clone(), 0, true)?;
        let up = CGEvent::new_keyboard_event(source.clone(), 0, false)?;
        down.set_flags(CGEventFlags::empty());
        up.set_flags(CGEventFlags::empty());
        down.set_string_from_utf16_unchecked(chunk);
        up.set_string_from_utf16_unchecked(chunk);
        down.post(CGEventTapLocation::HID);
        up.post(CGEventTapLocation::HID);
        idx = end;
    }
    Ok(())
}

/// Post a plain `Return` (Enter) keypress to submit the focused text input box.
pub fn post_return() -> bool {
    post_return_key(false)
}

fn post_return_key(shift: bool) -> bool {
    let Ok(source) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) else {
        return false;
    };
    let Ok(down) = CGEvent::new_keyboard_event(source.clone(), KeyCode::RETURN, true) else {
        return false;
    };
    let Ok(up) = CGEvent::new_keyboard_event(source, KeyCode::RETURN, false) else {
        return false;
    };
    let flags = if shift {
        CGEventFlags::CGEventFlagShift
    } else {
        CGEventFlags::empty()
    };
    down.set_flags(flags);
    up.set_flags(flags);
    down.post(CGEventTapLocation::HID);
    up.post(CGEventTapLocation::HID);
    true
}

/// Inject finalized `text` into the target app via transient pasteboard + `Cmd+V`,
/// restoring the previous pasteboard after `RESTORE_DELAY`.
pub fn inject_text(text: &str, expected_app: Option<&ActiveApp>) -> InjectOutcome {
    if text.is_empty() {
        return InjectOutcome::Empty;
    }

    let bundle_id = expected_app.as_ref().and_then(|a| a.bundle_id.as_deref());
    let policy = newline_policy(bundle_id);
    let text = apply_newline_policy(text, policy);
    if text.is_empty() {
        return InjectOutcome::Empty;
    }
    if policy == NewlinePolicy::ShiftReturn && text.contains('\n') {
        return type_text_inline(&text, expected_app);
    }

    let expected_pid = expected_app.map(|a| a.pid);
    if should_abort_for_target_change(expected_app, capture_frontmost_app().as_ref(), policy) {
        copy_to_clipboard(&text);
        return InjectOutcome::CopiedFallback;
    }

    match execute_paste_sequence(
        global_paste_restore(),
        &text,
        current_paste_keycode(),
        expected_pid,
        PasteHooks {
            is_right_option_down: is_right_option_key_down,
            frontmost_pid: || capture_frontmost_app().map(|a| a.pid),
            post_cmd_v,
            copy_fallback: copy_to_clipboard,
            sleep: thread::sleep,
        },
        true,
    ) {
        Ok(()) => InjectOutcome::Pasted,
        Err(PasteError::ModifierHeld | PasteError::FocusChanged) => InjectOutcome::CopiedFallback,
        Err(PasteError::PostFailed) => InjectOutcome::CopiedError,
    }
}

fn snapshot_pasteboard(pb: &NSPasteboard) -> Vec<SavedPasteboardItem> {
    let Some(items) = pb.pasteboardItems() else {
        return Vec::new();
    };
    let mut saved = Vec::with_capacity(items.len());
    for item in items.iter() {
        let types = item.types();
        let mut entries = Vec::with_capacity(types.len());
        for t in types.iter() {
            if let Some(data) = item.dataForType(&t) {
                entries.push((t.to_string(), data.to_vec()));
            }
        }
        if !entries.is_empty() {
            saved.push(SavedPasteboardItem { entries });
        }
    }
    saved
}

fn write_transient_text(pb: &NSPasteboard, text: &str) -> isize {
    pb.clearContents();
    let ns_text = NSString::from_str(text);
    let transient_type = NSString::from_str(TRANSIENT_PASTEBOARD_TYPE);
    let empty_data = NSData::new();
    unsafe {
        let _ = pb.setString_forType(&ns_text, NSPasteboardTypeString);
    }
    let _ = pb.setData_forType(Some(&empty_data), &transient_type);
    pb.changeCount()
}

fn restore_pasteboard(pb: &NSPasteboard, saved_items: &[SavedPasteboardItem]) {
    pb.clearContents();
    if saved_items.is_empty() {
        return;
    }
    let mut new_items: Vec<Retained<NSPasteboardItem>> = Vec::with_capacity(saved_items.len());
    for saved in saved_items {
        let item = NSPasteboardItem::new();
        for (uti, bytes) in &saved.entries {
            let ns_type = NSString::from_str(uti);
            let ns_data = NSData::with_bytes(bytes);
            let _ = item.setData_forType(&ns_data, &ns_type);
        }
        new_items.push(item);
    }
    let refs: Vec<&objc2::runtime::ProtocolObject<dyn objc2_app_kit::NSPasteboardWriting>> =
        new_items
            .iter()
            .map(|it| objc2::runtime::ProtocolObject::from_ref(&**it))
            .collect();
    let writing_array = NSArray::from_slice(&refs);
    let _ = pb.writeObjects(&writing_array);
}

const K_UC_KEY_LAYOUT_HEADER_FORMAT: u16 = 0x1002;
const K_UC_KEY_LAYOUT_FEATURE_INFO_FORMAT: u16 = 0x2001;
const K_UC_KEY_MODIFIERS_TO_TABLE_NUM_FORMAT: u16 = 0x3001;
const K_UC_KEY_TO_CHAR_TABLE_INDEX_FORMAT: u16 = 0x4001;
const K_UC_KEY_STATE_RECORDS_INDEX_FORMAT: u16 = 0x5001;
const K_UC_KEY_STATE_TERMINATORS_FORMAT: u16 = 0x6001;
const K_UC_KEY_SEQUENCE_DATA_INDEX_FORMAT: u16 = 0x7001;
const K_UC_KEY_ACTION_DOWN: u16 = 0;
const K_UC_KEY_TRANSLATE_NO_DEAD_KEYS_MASK: u32 = 1;
const CMD_KEY_MODIFIER: u32 = 1; // (cmdKey >> 8) & 0xFF, where cmdKey = 1 << 8.

#[cfg(test)]
fn default_paste_keycode() -> u16 {
    KeyCode::ANSI_V
}

fn read_u16_ne(bytes: &[u8], offset: usize) -> Option<u16> {
    let end = offset.checked_add(2)?;
    let slice = bytes.get(offset..end)?;
    Some(u16::from_ne_bytes([slice[0], slice[1]]))
}

fn read_u32_ne(bytes: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let slice = bytes.get(offset..end)?;
    Some(u32::from_ne_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn validate_keyboard_layout(layout_bytes: &[u8]) -> bool {
    let len = layout_bytes.len();
    if len < 40 || !(layout_bytes.as_ptr() as usize).is_multiple_of(std::mem::align_of::<u32>()) {
        return false;
    }
    if read_u16_ne(layout_bytes, 0) != Some(K_UC_KEY_LAYOUT_HEADER_FORMAT) {
        return false;
    }
    let Some(feature_off) = read_u32_ne(layout_bytes, 4).map(|v| v as usize) else {
        return false;
    };
    if feature_off != 0
        && (feature_off.checked_add(8).is_none_or(|end| end > len)
            || read_u16_ne(layout_bytes, feature_off) != Some(K_UC_KEY_LAYOUT_FEATURE_INFO_FORMAT))
    {
        return false;
    }
    let Some(type_count) = read_u32_ne(layout_bytes, 8).map(|v| v as usize) else {
        return false;
    };
    if type_count == 0 {
        return false;
    }
    let Some(headers_end) = type_count
        .checked_mul(28)
        .and_then(|bytes| bytes.checked_add(12))
    else {
        return false;
    };
    if headers_end > len {
        return false;
    }

    for idx in 0..type_count {
        let base = 12 + idx * 28;
        let Some(mod_off) = read_u32_ne(layout_bytes, base + 8).map(|v| v as usize) else {
            return false;
        };
        let Some(char_idx_off) = read_u32_ne(layout_bytes, base + 12).map(|v| v as usize) else {
            return false;
        };
        let Some(state_rec_off) = read_u32_ne(layout_bytes, base + 16).map(|v| v as usize) else {
            return false;
        };
        let Some(state_term_off) = read_u32_ne(layout_bytes, base + 20).map(|v| v as usize) else {
            return false;
        };
        let Some(seq_off) = read_u32_ne(layout_bytes, base + 24).map(|v| v as usize) else {
            return false;
        };

        // Required UCKeyModifiersToTableNum table.
        if mod_off == 0
            || read_u16_ne(layout_bytes, mod_off) != Some(K_UC_KEY_MODIFIERS_TO_TABLE_NUM_FORMAT)
        {
            return false;
        }
        let Some(mod_count) = read_u32_ne(layout_bytes, mod_off + 4).map(|v| v as usize) else {
            return false;
        };
        if mod_off
            .checked_add(8)
            .and_then(|s| s.checked_add(mod_count))
            .is_none_or(|end| end > len)
        {
            return false;
        }

        // Required UCKeyToCharTableIndex and its referenced keyToCharData tables.
        if char_idx_off == 0
            || read_u16_ne(layout_bytes, char_idx_off) != Some(K_UC_KEY_TO_CHAR_TABLE_INDEX_FORMAT)
        {
            return false;
        }
        let Some(table_size) = read_u16_ne(layout_bytes, char_idx_off + 2).map(|v| v as usize)
        else {
            return false;
        };
        let Some(table_count) = read_u32_ne(layout_bytes, char_idx_off + 4).map(|v| v as usize)
        else {
            return false;
        };
        if table_size == 0 || table_count == 0 {
            return false;
        }
        let Some(offsets_end) = table_count
            .checked_mul(4)
            .and_then(|b| b.checked_add(8))
            .and_then(|b| char_idx_off.checked_add(b))
        else {
            return false;
        };
        if offsets_end > len {
            return false;
        }
        let Some(table_bytes) = table_size.checked_mul(2) else {
            return false;
        };
        for t in 0..table_count {
            let Some(t_off) =
                read_u32_ne(layout_bytes, char_idx_off + 8 + t * 4).map(|v| v as usize)
            else {
                return false;
            };
            if t_off.checked_add(table_bytes).is_none_or(|end| end > len) {
                return false;
            }
        }

        // Optional UCKeyStateRecordsIndex.
        if state_rec_off != 0 {
            if read_u16_ne(layout_bytes, state_rec_off) != Some(K_UC_KEY_STATE_RECORDS_INDEX_FORMAT)
            {
                return false;
            }
            let Some(rec_count) = read_u16_ne(layout_bytes, state_rec_off + 2).map(|v| v as usize)
            else {
                return false;
            };
            let Some(recs_end) = rec_count
                .checked_mul(4)
                .and_then(|b| b.checked_add(4))
                .and_then(|b| state_rec_off.checked_add(b))
            else {
                return false;
            };
            if recs_end > len {
                return false;
            }
            for r in 0..rec_count {
                let Some(r_off) =
                    read_u32_ne(layout_bytes, state_rec_off + 4 + r * 4).map(|v| v as usize)
                else {
                    return false;
                };
                if r_off >= len {
                    return false;
                }
            }
        }

        // Optional UCKeyStateTerminators.
        if state_term_off != 0 {
            if read_u16_ne(layout_bytes, state_term_off) != Some(K_UC_KEY_STATE_TERMINATORS_FORMAT)
            {
                return false;
            }
            let Some(term_count) =
                read_u16_ne(layout_bytes, state_term_off + 2).map(|v| v as usize)
            else {
                return false;
            };
            let Some(terms_end) = term_count
                .checked_mul(2)
                .and_then(|b| b.checked_add(4))
                .and_then(|b| state_term_off.checked_add(b))
            else {
                return false;
            };
            if terms_end > len {
                return false;
            }
        }

        // Optional UCKeySequenceDataIndex.
        if seq_off != 0 {
            if read_u16_ne(layout_bytes, seq_off) != Some(K_UC_KEY_SEQUENCE_DATA_INDEX_FORMAT) {
                return false;
            }
            let Some(seq_count) = read_u16_ne(layout_bytes, seq_off + 2).map(|v| v as usize) else {
                return false;
            };
            let Some(offsets_count) = seq_count.checked_add(1) else {
                return false;
            };
            let Some(seq_hdr_end) = offsets_count
                .checked_mul(2)
                .and_then(|b| b.checked_add(4))
                .and_then(|b| seq_off.checked_add(b))
            else {
                return false;
            };
            if seq_hdr_end > len {
                return false;
            }
            let max_rel = len - seq_off;
            for s in 0..offsets_count {
                let Some(rel_off) =
                    read_u16_ne(layout_bytes, seq_off + 4 + s * 2).map(|v| v as usize)
                else {
                    return false;
                };
                if rel_off > max_rel {
                    return false;
                }
            }
        }
    }

    true
}

fn resolve_paste_keycode_with(
    layout_bytes: &[u8],
    mut translate: impl FnMut(u16) -> Option<char>,
) -> u16 {
    if !validate_keyboard_layout(layout_bytes) {
        return KeyCode::ANSI_V;
    }
    if translate(KeyCode::ANSI_V) == Some('v') {
        return KeyCode::ANSI_V;
    }
    for keycode in 0..128u16 {
        if keycode == KeyCode::ANSI_V {
            continue;
        }
        if translate(keycode) == Some('v') {
            return keycode;
        }
    }
    KeyCode::ANSI_V
}

/// Resolve the virtual keycode that produces `'v'` under Command for the active keyboard layout.
/// Must be called on the main thread (never from `hush-typer` or unit tests).
pub fn current_paste_keycode() -> u16 {
    #[cfg(target_os = "macos")]
    unsafe {
        let source = TISCopyCurrentKeyboardLayoutInputSource();
        if source.is_null() {
            return KeyCode::ANSI_V;
        }
        let prop = TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData);
        let result = if !prop.is_null() && CFGetTypeID(prop) == CFDataGetTypeID() {
            let len = CFDataGetLength(prop);
            let ptr = CFDataGetBytePtr(prop);
            if len > 0 && !ptr.is_null() {
                let bytes = std::slice::from_raw_parts(ptr, len as usize);
                let kbd_type = u32::from(LMGetKbdType());
                resolve_paste_keycode_with(bytes, |keycode| {
                    let mut dead_key_state: u32 = 0;
                    let mut actual_len: usize = 0;
                    let mut chars = [0u16; 4];
                    let status = UCKeyTranslate(
                        bytes.as_ptr() as *const c_void,
                        keycode,
                        K_UC_KEY_ACTION_DOWN,
                        CMD_KEY_MODIFIER,
                        kbd_type,
                        K_UC_KEY_TRANSLATE_NO_DEAD_KEYS_MASK,
                        &mut dead_key_state,
                        chars.len(),
                        &mut actual_len,
                        chars.as_mut_ptr(),
                    );
                    if status == 0 && actual_len == 1 {
                        char::from_u32(u32::from(chars[0]))
                    } else {
                        None
                    }
                })
            } else {
                KeyCode::ANSI_V
            }
        } else {
            KeyCode::ANSI_V
        };
        CFRelease(source);
        result
    }
    #[cfg(not(target_os = "macos"))]
    {
        KeyCode::ANSI_V
    }
}

fn post_cmd_v(keycode: u16) -> Result<(), ()> {
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)?;
    let key_down = CGEvent::new_keyboard_event(source.clone(), keycode, true)?;
    let key_up = CGEvent::new_keyboard_event(source, keycode, false)?;
    key_down.set_flags(CGEventFlags::CGEventFlagCommand);
    key_up.set_flags(CGEventFlags::CGEventFlagCommand);
    key_down.post(CGEventTapLocation::HID);
    key_up.post(CGEventTapLocation::HID);
    Ok(())
}

#[repr(C)]
struct CGRectRaw {
    origin: CGPoint,
    size: CGSize,
}

#[repr(C)]
struct CFRangeRaw {
    location: isize,
    length: isize,
}

const AX_VALUE_CGPOINT: u32 = 1;
const AX_VALUE_CGSIZE: u32 = 2;
const AX_VALUE_CGRECT: u32 = 3;
const AX_VALUE_CFRANGE: u32 = 4;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXUIElementCreateSystemWide() -> CFTypeRef;
    fn AXUIElementCopyAttributeValue(
        element: CFTypeRef,
        attribute: *const c_void,
        value: *mut CFTypeRef,
    ) -> i32;
    fn AXUIElementCopyParameterizedAttributeValue(
        element: CFTypeRef,
        parameterized_attribute: *const c_void,
        parameter: CFTypeRef,
        result: *mut CFTypeRef,
    ) -> i32;
    fn AXValueGetValue(value: CFTypeRef, value_type: u32, value_ptr: *mut c_void) -> bool;
}

#[cfg(target_os = "macos")]
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceKeyState(state_id: CGEventSourceStateID, key: u16) -> bool;
}

#[cfg(target_os = "macos")]
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFEqual(cf1: CFTypeRef, cf2: CFTypeRef) -> u8;
    fn CFDataGetTypeID() -> usize;
    fn CFDataGetLength(the_data: CFTypeRef) -> isize;
    fn CFDataGetBytePtr(the_data: CFTypeRef) -> *const u8;
}

#[cfg(target_os = "macos")]
#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    static kTISPropertyUnicodeKeyLayoutData: CFTypeRef;
    fn TISCopyCurrentKeyboardLayoutInputSource() -> CFTypeRef;
    fn TISGetInputSourceProperty(input_source: CFTypeRef, property_key: CFTypeRef) -> CFTypeRef;
    fn LMGetKbdType() -> u8;
    fn UCKeyTranslate(
        key_layout_ptr: *const c_void,
        virtual_key_code: u16,
        key_action: u16,
        modifier_key_state: u32,
        keyboard_type: u32,
        key_translate_options: u32,
        dead_key_state: *mut u32,
        max_string_length: usize,
        actual_string_length: *mut usize,
        unicode_string: *mut u16,
    ) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicI32;

    #[derive(Clone, Default)]
    struct MockPasteboardState {
        content: String,
        change_count: isize,
        restores: Vec<String>,
    }

    struct MockPasteboard {
        state: Arc<Mutex<MockPasteboardState>>,
    }

    impl MockPasteboard {
        fn new(initial: &str) -> (Self, Arc<Mutex<MockPasteboardState>>) {
            let state = Arc::new(Mutex::new(MockPasteboardState {
                content: initial.to_string(),
                change_count: 1,
                restores: Vec::new(),
            }));
            (
                Self {
                    state: Arc::clone(&state),
                },
                state,
            )
        }
    }

    impl PasteboardOps for MockPasteboard {
        type Snapshot = String;

        fn change_count(&self) -> isize {
            self.state.lock().unwrap().change_count
        }

        fn snapshot(&self) -> Self::Snapshot {
            self.state.lock().unwrap().content.clone()
        }

        fn write_transient_text(&mut self, text: &str) -> isize {
            let mut st = self.state.lock().unwrap();
            st.content = text.to_string();
            st.change_count += 1;
            st.change_count
        }

        fn restore(&mut self, snapshot: &Self::Snapshot) {
            let mut st = self.state.lock().unwrap();
            st.content = snapshot.clone();
            st.change_count += 1;
            st.restores.push(snapshot.clone());
        }
    }

    #[derive(Default)]
    struct RecordedOps {
        backspaces: usize,
        chars: String,
        newlines: Vec<bool>,
        returns: usize,
        trace: Vec<String>,
        copied: Vec<String>,
        paste_keycodes: Vec<u16>,
        focus_lost_events: Vec<(u64, bool)>,
        sleeps: Vec<Duration>,
    }

    struct FakeBackend {
        pid: Arc<AtomicI32>,
        switch_after_chars: Option<(usize, i32)>,
        switch_after_backspaces: Option<(usize, i32)>,
        ops: Arc<Mutex<RecordedOps>>,
    }

    impl TypeBackend for FakeBackend {
        fn frontmost_pid(&self) -> Option<i32> {
            Some(self.pid.load(Ordering::SeqCst))
        }

        fn post_backspace(&mut self) -> Result<(), ()> {
            let mut ops = self.ops.lock().unwrap();
            ops.backspaces += 1;
            ops.trace.push("bs".into());
            if let Some((limit, next_pid)) = self.switch_after_backspaces
                && ops.backspaces == limit
            {
                self.pid.store(next_pid, Ordering::SeqCst);
            }
            Ok(())
        }

        fn post_char(&mut self, ch: char) -> Result<(), ()> {
            let mut ops = self.ops.lock().unwrap();
            ops.chars.push(ch);
            ops.trace.push(format!("ch:{ch}"));
            if let Some((limit, next_pid)) = self.switch_after_chars
                && ops.chars.chars().count() == limit
            {
                self.pid.store(next_pid, Ordering::SeqCst);
            }
            Ok(())
        }

        fn post_paste(
            &mut self,
            text: &str,
            paste_keycode: u16,
            _expected_pid: Option<i32>,
        ) -> Result<(), PasteError> {
            let mut ops = self.ops.lock().unwrap();
            ops.chars.push_str(text);
            ops.paste_keycodes.push(paste_keycode);
            ops.trace.push(format!("paste:{text}"));
            Ok(())
        }

        fn post_newline(&mut self, shift: bool) -> Result<(), ()> {
            let mut ops = self.ops.lock().unwrap();
            ops.newlines.push(shift);
            ops.trace.push("nl".into());
            Ok(())
        }

        fn post_return(&mut self) -> Result<(), ()> {
            let mut ops = self.ops.lock().unwrap();
            ops.returns += 1;
            ops.trace.push("enter".into());
            Ok(())
        }

        fn copy_to_clipboard(&mut self, text: &str) {
            self.ops.lock().unwrap().copied.push(text.to_string());
        }

        fn on_focus_lost(&mut self, session_id: u64, copied: bool) {
            self.ops
                .lock()
                .unwrap()
                .focus_lost_events
                .push((session_id, copied));
        }

        fn sleep(&self, dur: Duration) {
            self.ops.lock().unwrap().sleeps.push(dur);
        }
    }

    #[test]
    fn char_delay_uses_fixed_adaptive_thresholds() {
        assert_eq!(char_delay(0), Duration::from_millis(16));
        assert_eq!(char_delay(12), Duration::from_millis(16));
        assert_eq!(char_delay(13), Duration::from_millis(10));
        assert_eq!(char_delay(28), Duration::from_millis(10));
        assert_eq!(char_delay(29), Duration::from_millis(5));
    }

    #[test]
    fn smart_leading_space_decision_handles_boundaries() {
        // Empty field or start of line.
        assert!(!should_prepend_leading_space("", 0));
        assert!(!should_prepend_leading_space("hello", 0));
        assert!(!should_prepend_leading_space("hello", -1));

        // Preceded by whitespace.
        assert!(!should_prepend_leading_space("hello ", 6));
        assert!(!should_prepend_leading_space("hello\n", 6));
        assert!(!should_prepend_leading_space("hello\t", 6));

        // Preceded by opening bracket or quote.
        assert!(!should_prepend_leading_space("(", 1));
        assert!(!should_prepend_leading_space("[", 1));
        assert!(!should_prepend_leading_space("{", 1));
        assert!(!should_prepend_leading_space("\"", 1));
        assert!(!should_prepend_leading_space("'", 1));

        // Preceded by period, letter, or emoji (UTF-16 surrogate pair).
        assert!(should_prepend_leading_space("hello.", 6));
        assert!(should_prepend_leading_space("hello", 5));
        assert!(should_prepend_leading_space("hello world", 5));
        assert!(should_prepend_leading_space("🎉", 2));

        // Out-of-bounds or mid-surrogate caret fails safely.
        assert!(!should_prepend_leading_space("hi", 99));
        assert!(!should_prepend_leading_space("🎉", 1));
    }

    #[test]
    fn type_worker_translates_newlines_with_fixed_app_pacing() {
        let pid = Arc::new(AtomicI32::new(10));
        let ops = Arc::new(Mutex::new(RecordedOps::default()));
        let worker = TypeWorker::spawn_with_backend(FakeBackend {
            pid,
            switch_after_chars: None,
            switch_after_backspaces: None,
            ops: Arc::clone(&ops),
        });
        worker.enqueue_diff(
            1,
            0,
            "a\nb".into(),
            Some(ActiveApp {
                pid: 10,
                bundle_id: Some("com.apple.Notes".into()),
            }),
        );
        worker.enqueue_diff(
            1,
            0,
            "c\nd".into(),
            Some(ActiveApp {
                pid: 10,
                bundle_id: Some("com.tinyspeck.slackmacgap".into()),
            }),
        );
        worker.shutdown();

        let ops = ops.lock().unwrap();
        assert_eq!(ops.chars, "abcd");
        assert_eq!(ops.newlines, vec![false, true]);
        assert_eq!(
            ops.sleeps,
            vec![
                Duration::from_millis(16),
                Duration::from_millis(16),
                Duration::from_millis(16),
                Duration::from_millis(22),
                Duration::from_millis(22),
                Duration::from_millis(22),
            ]
        );
    }

    #[test]
    fn type_worker_aborts_mid_chars_and_copies_full_transcript() {
        let pid = Arc::new(AtomicI32::new(100));
        let ops = Arc::new(Mutex::new(RecordedOps::default()));
        let worker = TypeWorker::spawn_with_backend(FakeBackend {
            pid: Arc::clone(&pid),
            switch_after_chars: Some((3, 200)),
            switch_after_backspaces: None,
            ops: Arc::clone(&ops),
        });
        let app = Some(ActiveApp {
            pid: 100,
            bundle_id: None,
        });
        worker.set_session_transcript(7, "hello world".into());
        worker.enqueue_diff(7, 0, "hello ".into(), app.clone());
        worker.enqueue_diff(7, 0, "world".into(), app.clone());
        worker.enqueue_enter(7, app);
        worker.shutdown();

        let ops = ops.lock().unwrap();
        assert_eq!(ops.chars, "hel");
        assert_eq!(ops.backspaces, 0);
        assert_eq!(ops.returns, 0);
        assert_eq!(ops.copied, vec!["hello world"]);
        assert_eq!(ops.focus_lost_events, vec![(7, true)]);
    }

    #[test]
    fn type_worker_aborts_mid_backspaces_and_drops_replacement_and_enter() {
        let pid = Arc::new(AtomicI32::new(42));
        let ops = Arc::new(Mutex::new(RecordedOps::default()));
        let worker = TypeWorker::spawn_with_backend(FakeBackend {
            pid: Arc::clone(&pid),
            switch_after_chars: None,
            switch_after_backspaces: Some((1, 99)),
            ops: Arc::clone(&ops),
        });
        let app = Some(ActiveApp {
            pid: 42,
            bundle_id: None,
        });
        worker.set_session_transcript(3, "fixed text".into());
        worker.enqueue_diff(3, 3, "fixed".into(), app.clone());
        worker.enqueue_enter(3, app);
        worker.shutdown();

        let ops = ops.lock().unwrap();
        assert_eq!(ops.backspaces, 1);
        assert!(ops.chars.is_empty());
        assert_eq!(ops.returns, 0);
        assert_eq!(ops.copied, vec!["fixed text"]);
        assert_eq!(ops.focus_lost_events, vec![(3, true)]);
    }

    #[test]
    fn type_worker_applies_final_diff_before_enter() {
        let pid = Arc::new(AtomicI32::new(77));
        let ops = Arc::new(Mutex::new(RecordedOps::default()));
        let worker = TypeWorker::spawn_with_backend(FakeBackend {
            pid,
            switch_after_chars: None,
            switch_after_backspaces: None,
            ops: Arc::clone(&ops),
        });
        let app = Some(ActiveApp {
            pid: 77,
            bundle_id: None,
        });
        worker.set_session_transcript(9, "run cargo test".into());
        worker.enqueue_diff_traced(9, 0, "hi".into(), app.clone(), true, None);
        worker.enqueue_enter(9, app);
        worker.shutdown();

        let ops = ops.lock().unwrap();
        assert_eq!(ops.backspaces, 0);
        assert_eq!(ops.chars, "hi");
        assert_eq!(ops.returns, 1);
        assert_eq!(ops.trace, vec!["ch:h", "ch:i", "enter"]);
    }

    #[test]
    fn paste_fallback_and_electron_pacing_rules() {
        let short = "hello world";
        let medium = "this phrase is longer than twenty four chars but under 120 chars";
        let long = "a".repeat(DEFAULT_PASTE_FALLBACK_CHARS);

        assert!(!should_paste_fallback(short, Some("com.apple.Notes"), 120));
        assert!(!should_paste_fallback(medium, Some("com.apple.Notes"), 120));
        assert!(!should_paste_fallback(
            medium,
            Some("com.microsoft.VSCode"),
            120
        ));
        assert!(should_paste_fallback(&long, Some("com.apple.Notes"), 120));
        assert!(should_paste_fallback(
            &long,
            Some("com.microsoft.VSCode"),
            120
        ));
        // Threshold 0 disables paste fallback everywhere.
        assert!(!should_paste_fallback(
            &long,
            Some("com.microsoft.VSCode"),
            0
        ));
        // Chat apps with newlines type char-by-char to preserve Shift+Return.
        let long_with_nl = format!("{}\n{}", "a".repeat(60), "b".repeat(60));
        for bundle in [
            Some("com.tinyspeck.slackmacgap"),
            Some("com.google.Chrome"),
            Some("com.example.unknown"),
            Some("com.apple.Terminal"),
            Some("com.jetbrains.intellij"),
            None,
        ] {
            assert!(
                !should_paste_fallback(&long_with_nl, bundle, 120),
                "expected no raw paste fallback for {bundle:?} with newline"
            );
        }
        assert!(should_paste_fallback(
            &long_with_nl,
            Some("com.apple.TextEdit"),
            120
        ));

        assert_eq!(char_delay_for_app(0, false), Duration::from_millis(16));
        assert_eq!(char_delay_for_app(0, true), Duration::from_millis(22));
    }

    #[test]
    fn type_worker_and_inline_segments_enforce_newline_policy_everywhere() {
        let pid = Arc::new(AtomicI32::new(10));
        let ops = Arc::new(Mutex::new(RecordedOps::default()));
        let worker = TypeWorker::spawn_with_backend(FakeBackend {
            pid,
            switch_after_chars: None,
            switch_after_backspaces: None,
            ops: Arc::clone(&ops),
        });
        worker.set_paste_fallback_chars(10);
        // Terminal & IDE: replaced with space, never emits Return (even past paste threshold).
        for bundle in ["com.apple.Terminal", "com.jetbrains.intellij"] {
            worker.enqueue_diff_traced(
                1,
                0,
                "echo\n\nhello".into(),
                Some(ActiveApp {
                    pid: 10,
                    bundle_id: Some(bundle.into()),
                }),
                true,
                None,
            );
        }
        // Browser, unlisted app, and None: Shift+Return, never plain Return.
        for bundle in [
            Some("com.google.Chrome".into()),
            Some("com.example.unknown".into()),
            None,
        ] {
            worker.enqueue_diff_traced(
                1,
                0,
                "x\ny".into(),
                Some(ActiveApp {
                    pid: 10,
                    bundle_id: bundle,
                }),
                true,
                None,
            );
        }
        // Explicit native editor: PlainReturn allowed.
        worker.enqueue_diff_traced(
            1,
            0,
            "m\nn".into(),
            Some(ActiveApp {
                pid: 10,
                bundle_id: Some("com.apple.TextEdit".into()),
            }),
            true,
            None,
        );
        worker.shutdown();

        let ops = ops.lock().unwrap();
        // Both terminal and IDE paste normalized text without any raw newlines.
        let pasted: Vec<&str> = ops
            .trace
            .iter()
            .filter_map(|t| t.strip_prefix("paste:"))
            .collect();
        assert_eq!(pasted, vec!["echo hello", "echo hello"]);
        assert_eq!(ops.newlines, vec![true, true, true, false]);

        assert_eq!(
            split_text_for_newline_policy("a\nb", NewlinePolicy::ShiftReturn),
            vec![
                TextSegment::Unicode("a"),
                TextSegment::Newline { shift: true },
                TextSegment::Unicode("b"),
            ]
        );
        assert_eq!(
            split_text_for_newline_policy("a\nb", NewlinePolicy::PlainReturn),
            vec![TextSegment::Unicode("a\nb")]
        );
    }

    #[test]
    fn target_change_aborts_on_pid_bundle_or_stricter_policy_mismatch() {
        let notes = ActiveApp {
            pid: 10,
            bundle_id: Some("com.apple.Notes".into()),
        };
        let term_same_pid = ActiveApp {
            pid: 10,
            bundle_id: Some("com.apple.Terminal".into()),
        };
        let notes_other_pid = ActiveApp {
            pid: 11,
            bundle_id: Some("com.apple.Notes".into()),
        };
        let chrome = ActiveApp {
            pid: 12,
            bundle_id: Some("com.google.Chrome".into()),
        };

        assert!(!should_abort_for_target_change(
            Some(&notes),
            Some(&notes),
            NewlinePolicy::PlainReturn
        ));
        assert!(should_abort_for_target_change(
            Some(&notes),
            Some(&notes_other_pid),
            NewlinePolicy::PlainReturn
        ));
        // PID reuse / bundle change aborts (including stricter policy target).
        assert!(should_abort_for_target_change(
            Some(&notes),
            Some(&term_same_pid),
            NewlinePolicy::PlainReturn
        ));
        // Unknown start target aborts when frontmost app has a stricter policy than ShiftReturn.
        assert!(should_abort_for_target_change(
            None,
            Some(&term_same_pid),
            NewlinePolicy::ShiftReturn
        ));
        assert!(!should_abort_for_target_change(
            None,
            Some(&chrome),
            NewlinePolicy::ShiftReturn
        ));
    }

    #[test]
    fn continuation_match_requires_all_signals_and_lowercases_allowlist_only() {
        assert!(is_continuation_match(
            Duration::from_secs(5),
            Some(10),
            Some("com.apple.TextEdit"),
            true,
            Some(12),
            Some("Hello world..."),
            10,
            12,
            "world..."
        ));
        // Any single mismatch disables continuation.
        assert!(!is_continuation_match(
            Duration::from_secs(21),
            Some(10),
            Some("com.apple.TextEdit"),
            true,
            Some(12),
            Some("Hello world..."),
            10,
            12,
            "world..."
        ));
        assert!(!is_continuation_match(
            Duration::from_secs(5),
            Some(11),
            Some("com.apple.TextEdit"),
            true,
            Some(12),
            Some("Hello world..."),
            10,
            12,
            "world..."
        ));
        assert!(!is_continuation_match(
            Duration::from_secs(5),
            Some(10),
            Some("com.apple.TextEdit"),
            false,
            Some(12),
            Some("Hello world..."),
            10,
            12,
            "world..."
        ));
        assert!(!is_continuation_match(
            Duration::from_secs(5),
            Some(10),
            Some("com.apple.TextEdit"),
            true,
            Some(13),
            Some("Hello world..."),
            10,
            12,
            "world..."
        ));
        assert!(!is_continuation_match(
            Duration::from_secs(5),
            Some(10),
            Some("com.apple.TextEdit"),
            true,
            Some(12),
            None,
            10,
            12,
            "world..."
        ));
        assert!(!is_continuation_match(
            Duration::from_secs(5),
            Some(10),
            Some("com.tinyspeck.slackmacgap"),
            true,
            Some(12),
            Some("Hello world..."),
            10,
            12,
            "world..."
        ));
        assert!(!is_continuation_match(
            Duration::from_secs(5),
            Some(10),
            Some("com.apple.Terminal"),
            true,
            Some(12),
            Some("Hello world..."),
            10,
            12,
            "world..."
        ));
        // Changed suffix, missing caret position, and IDE exclusions must disable continuation.
        assert!(!is_continuation_match(
            Duration::from_secs(5),
            Some(10),
            Some("com.apple.TextEdit"),
            true,
            Some(12),
            Some("different!"),
            10,
            12,
            "world..."
        ));
        assert!(!is_continuation_match(
            Duration::from_secs(5),
            Some(10),
            Some("com.apple.TextEdit"),
            true,
            None,
            Some("Hello world..."),
            10,
            12,
            "world..."
        ));
        for ide in ["com.microsoft.VSCode", "com.jetbrains.intellij"] {
            assert!(!is_continuation_match(
                Duration::from_secs(5),
                Some(10),
                Some(ide),
                true,
                Some(12),
                Some("Hello world..."),
                10,
                12,
                "world..."
            ));
        }

        // Allowlisted function words lowercase only when continuing mid-sentence.
        assert_eq!(
            apply_continuation_join("And then we ship", false, false),
            "and then we ship"
        );
        assert_eq!(
            apply_continuation_join(" Because it works", false, false),
            " because it works"
        );
        assert_eq!(
            apply_continuation_join("And then we ship", true, false),
            "And then we ship"
        );
        // Leading replacement preserves its explicit casing even during continuation.
        assert_eq!(
            apply_continuation_join("And then we ship", false, true),
            "And then we ship"
        );
        // Non-allowlisted words, "I", "I'm", acronyms, and camelCase stay untouched.
        assert_eq!(
            apply_continuation_join("Alice arrived", false, false),
            "Alice arrived"
        );
        assert_eq!(
            apply_continuation_join("I think so", false, false),
            "I think so"
        );
        assert_eq!(
            apply_continuation_join("I'm ready", false, false),
            "I'm ready"
        );
        assert_eq!(
            apply_continuation_join("API call", false, false),
            "API call"
        );
        assert_eq!(
            apply_continuation_join("TinyDictate", false, false),
            "TinyDictate"
        );
    }

    #[test]
    fn type_worker_uses_paste_fallback_before_enter_and_respects_focus() {
        let pid = Arc::new(AtomicI32::new(55));
        let ops = Arc::new(Mutex::new(RecordedOps::default()));
        let worker = TypeWorker::spawn_with_backend(FakeBackend {
            pid: Arc::clone(&pid),
            switch_after_chars: None,
            switch_after_backspaces: None,
            ops: Arc::clone(&ops),
        });
        worker.set_paste_fallback_chars(20);
        let app = Some(ActiveApp {
            pid: 55,
            bundle_id: Some("com.apple.Notes".into()),
        });
        let text = "hello world from paste fallback";
        worker.set_session_transcript(12, text.into());
        // Non-final commits must stay on CGEvent even when longer than the paste threshold.
        worker.enqueue_diff_traced(12, 0, "draft ".into(), app.clone(), false, None);
        worker.enqueue_diff_traced(12, 1, text.into(), app.clone(), true, None);
        worker.enqueue_enter(12, app);
        worker.shutdown();

        let ops = ops.lock().unwrap();
        assert_eq!(
            ops.trace,
            vec![
                "ch:d".to_string(),
                "ch:r".to_string(),
                "ch:a".to_string(),
                "ch:f".to_string(),
                "ch:t".to_string(),
                "ch: ".to_string(),
                "bs".to_string(),
                format!("paste:{text}"),
                "enter".to_string()
            ]
        );

        // Non-final diff in Electron also stays on CGEvent even past the Electron threshold.
        let pid_el = Arc::new(AtomicI32::new(66));
        let ops_el = Arc::new(Mutex::new(RecordedOps::default()));
        let worker_el = TypeWorker::spawn_with_backend(FakeBackend {
            pid: pid_el,
            switch_after_chars: None,
            switch_after_backspaces: None,
            ops: Arc::clone(&ops_el),
        });
        worker_el.set_paste_fallback_chars(10);
        let electron_app = Some(ActiveApp {
            pid: 66,
            bundle_id: Some("com.microsoft.VSCode".into()),
        });
        worker_el.enqueue_diff_traced(
            14,
            0,
            "committed sentence past threshold".into(),
            electron_app,
            false,
            None,
        );
        worker_el.shutdown();
        let ops_el = ops_el.lock().unwrap();
        assert!(ops_el.trace.iter().all(|e| !e.starts_with("paste:")));

        // Changing PID before final paste aborts without pasting or pressing Enter.
        let pid2 = Arc::new(AtomicI32::new(10));
        let ops2 = Arc::new(Mutex::new(RecordedOps::default()));
        let worker2 = TypeWorker::spawn_with_backend(FakeBackend {
            pid: pid2,
            switch_after_chars: None,
            switch_after_backspaces: None,
            ops: Arc::clone(&ops2),
        });
        worker2.set_paste_fallback_chars(10);
        let expected_app = Some(ActiveApp {
            pid: 99,
            bundle_id: Some("com.google.Chrome".into()),
        });
        worker2.set_session_transcript(13, "never paste this".into());
        worker2.enqueue_diff_traced(
            13,
            0,
            "never paste this".into(),
            expected_app.clone(),
            true,
            None,
        );
        worker2.enqueue_enter(13, expected_app);
        worker2.shutdown();

        let ops2 = ops2.lock().unwrap();
        assert!(ops2.trace.is_empty());
        assert_eq!(ops2.copied, vec!["never paste this"]);
        assert_eq!(ops2.focus_lost_events, vec![(13, true)]);
    }

    fn build_minimal_valid_layout() -> Vec<u32> {
        // Offsets in bytes:
        // 0..12: UCKeyboardLayout header (format=0x1002, version=0x0100, feature_off=0, type_count=1)
        // 12..40: UCKeyboardTypeHeader (mod_off=40, char_idx_off=52, optional offsets=0)
        // 40..52: UCKeyModifiersToTableNum (format=0x3001, default=0, count=1, tableNum=[0] + 3 pad)
        // 52..64: UCKeyToCharTableIndex (format=0x4001, table_size=1, table_count=1, table_off=[64])
        // 64..68: keyToCharData (1 u16 entry + 2 pad)
        let mut buf = [0u8; 68];
        buf[0..2].copy_from_slice(&K_UC_KEY_LAYOUT_HEADER_FORMAT.to_ne_bytes());
        buf[2..4].copy_from_slice(&0x0100u16.to_ne_bytes());
        buf[8..12].copy_from_slice(&1u32.to_ne_bytes());
        // UCKeyboardTypeHeader at 12
        buf[20..24].copy_from_slice(&40u32.to_ne_bytes()); // keyModifiersToTableNumOffset
        buf[24..28].copy_from_slice(&52u32.to_ne_bytes()); // keyToCharTableIndexOffset
        // UCKeyModifiersToTableNum at 40
        buf[40..42].copy_from_slice(&K_UC_KEY_MODIFIERS_TO_TABLE_NUM_FORMAT.to_ne_bytes());
        buf[44..48].copy_from_slice(&1u32.to_ne_bytes());
        // UCKeyToCharTableIndex at 52
        buf[52..54].copy_from_slice(&K_UC_KEY_TO_CHAR_TABLE_INDEX_FORMAT.to_ne_bytes());
        buf[54..56].copy_from_slice(&1u16.to_ne_bytes()); // keyToCharTableSize
        buf[56..60].copy_from_slice(&1u32.to_ne_bytes()); // keyToCharTableCount
        buf[60..64].copy_from_slice(&64u32.to_ne_bytes()); // keyToCharTableOffsets[0]
        // Pack into Vec<u32> to guarantee 4-byte alignment.
        buf.as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_ne_bytes(*c))
            .collect()
    }

    fn as_bytes(words: &[u32]) -> &[u8] {
        unsafe { std::slice::from_raw_parts(words.as_ptr() as *const u8, words.len() * 4) }
    }

    #[test]
    fn layout_validation_rejects_invalid_bytes_before_translate() {
        let mut called = 0usize;
        let assert_rejected = |bytes: &[u8], called: &mut usize| {
            let key = resolve_paste_keycode_with(bytes, |_| {
                *called += 1;
                Some('v')
            });
            assert_eq!(key, KeyCode::ANSI_V);
        };

        assert_rejected(&[], &mut called);
        assert_rejected(&[0x02, 0x10, 0x00, 0x01], &mut called);

        let mut bad_magic = build_minimal_valid_layout();
        bad_magic[0] = 0x0100_DEAD;
        assert_rejected(as_bytes(&bad_magic), &mut called);

        let mut bad_type_count = build_minimal_valid_layout();
        bad_type_count[2] = 100;
        assert_rejected(as_bytes(&bad_type_count), &mut called);

        let mut bad_table_off = build_minimal_valid_layout();
        bad_table_off[15] = 9999; // keyToCharTableOffsets[0] out of bounds
        assert_rejected(as_bytes(&bad_table_off), &mut called);

        let mut bad_mod_off = build_minimal_valid_layout();
        bad_mod_off[5] = 9999; // keyModifiersToTableNumOffset out of bounds
        assert_rejected(as_bytes(&bad_mod_off), &mut called);

        // Misaligned valid bytes must also be rejected before translate.
        let valid_words = build_minimal_valid_layout();
        let valid_bytes = as_bytes(&valid_words);
        let mut shifted = vec![0u8; valid_bytes.len() + 1];
        shifted[1..].copy_from_slice(valid_bytes);
        assert_rejected(&shifted[1..], &mut called);

        assert_eq!(
            called, 0,
            "translator must never be called for invalid layout bytes"
        );
    }

    #[test]
    fn layout_resolver_checks_ansi_v_first_and_supports_remapped_key() {
        let valid_words = build_minimal_valid_layout();
        let valid_bytes = as_bytes(&valid_words);

        let mut probed = Vec::new();
        let qwerty = resolve_paste_keycode_with(valid_bytes, |kc| {
            probed.push(kc);
            (kc == KeyCode::ANSI_V).then_some('v')
        });
        assert_eq!(qwerty, KeyCode::ANSI_V);
        assert_eq!(probed, vec![KeyCode::ANSI_V]);

        let mut probed_dvorak = Vec::new();
        let dvorak = resolve_paste_keycode_with(valid_bytes, |kc| {
            probed_dvorak.push(kc);
            (kc == 47).then_some('v')
        });
        assert_eq!(dvorak, 47);
        assert_eq!(probed_dvorak[0], KeyCode::ANSI_V);
    }

    #[test]
    fn type_worker_uses_injected_paste_keycode_resolver() {
        fn fake_dvorak_keycode() -> u16 {
            47
        }

        let pid = Arc::new(AtomicI32::new(77));
        let ops = Arc::new(Mutex::new(RecordedOps::default()));
        let worker = TypeWorker::spawn_with_backend_and_resolver(
            FakeBackend {
                pid: Arc::clone(&pid),
                switch_after_chars: None,
                switch_after_backspaces: None,
                ops: Arc::clone(&ops),
            },
            fake_dvorak_keycode,
        );
        worker.set_paste_fallback_chars(5);
        let app = Some(ActiveApp {
            pid: 77,
            bundle_id: Some("com.apple.Notes".into()),
        });
        worker.enqueue_diff_traced(21, 0, "paste this text".into(), app, true, None);
        worker.shutdown();

        let ops = ops.lock().unwrap();
        assert_eq!(ops.paste_keycodes, vec![47]);
    }

    #[test]
    fn quick_pastes_inside_restore_window_restore_original_clipboard_once() {
        let (pb, pb_state) = MockPasteboard::new("original clipboard");
        let slot = PasteRestoreSlot::new(pb, Duration::from_millis(750));
        let t0 = Instant::now();

        let count1 = slot.begin_paste("dictation 1");
        slot.arm_restore_at(count1, t0 + Duration::from_millis(750), false);
        assert_eq!(pb_state.lock().unwrap().content, "dictation 1");

        // Second paste arrives 200ms later (inside the 750ms restore window).
        let t1 = t0 + Duration::from_millis(200);
        let count2 = slot.begin_paste("dictation 2");
        slot.arm_restore_at(count2, t1 + Duration::from_millis(750), false);
        assert_eq!(pb_state.lock().unwrap().content, "dictation 2");

        // Original deadline (t0 + 750ms) must NOT restore yet.
        assert!(matches!(
            slot.fire_if_due(t0 + Duration::from_millis(750)),
            TimerStep::Wait(_)
        ));
        assert_eq!(pb_state.lock().unwrap().content, "dictation 2");
        assert!(pb_state.lock().unwrap().restores.is_empty());

        // Settled deadline (t1 + 750ms) restores the original clipboard once and clears the slot.
        assert!(matches!(
            slot.fire_if_due(t1 + Duration::from_millis(750)),
            TimerStep::Restored
        ));
        let st = pb_state.lock().unwrap();
        assert_eq!(st.content, "original clipboard");
        assert_eq!(st.restores, vec!["original clipboard"]);
        assert!(!slot.has_pending());
    }

    #[test]
    fn user_copy_between_quick_pastes_restores_new_copy_not_stale_snapshot() {
        let (pb, pb_state) = MockPasteboard::new("stale pre-burst");
        let slot = PasteRestoreSlot::new(pb, Duration::from_millis(750));
        let t0 = Instant::now();

        let count1 = slot.begin_paste("dictation 1");
        slot.arm_restore_at(count1, t0 + Duration::from_millis(750), false);

        // User copies something new while Dictation 1's restore is pending.
        {
            let mut st = pb_state.lock().unwrap();
            st.content = "user newly copied".to_string();
            st.change_count += 1;
        }

        let t1 = t0 + Duration::from_millis(150);
        let count2 = slot.begin_paste("dictation 2");
        slot.arm_restore_at(count2, t1 + Duration::from_millis(750), false);
        assert_eq!(pb_state.lock().unwrap().content, "dictation 2");

        assert!(matches!(
            slot.fire_if_due(t1 + Duration::from_millis(750)),
            TimerStep::Restored
        ));
        let st = pb_state.lock().unwrap();
        assert_eq!(st.content, "user newly copied");
        assert_eq!(st.restores, vec!["user newly copied"]);
        assert!(!slot.has_pending());
    }

    #[test]
    fn focus_switch_during_modifier_wait_aborts_paste_and_keeps_transcript() {
        let (pb, pb_state) = MockPasteboard::new("previous clipboard");
        let slot = PasteRestoreSlot::new(pb, Duration::from_millis(750));
        let pid = Arc::new(AtomicI32::new(100));
        let mut polls = 0usize;
        let mut posted = false;
        let mut fallback_copied = Vec::new();

        // Simulate initial pid_matches check passing before write.
        assert!(pid_matches_fn(
            &|| Some(pid.load(Ordering::SeqCst)),
            Some(100)
        ));

        let result = execute_paste_sequence(
            &slot,
            "dictated transcript",
            KeyCode::ANSI_V,
            Some(100),
            PasteHooks {
                is_right_option_down: || {
                    polls += 1;
                    if polls == 2 {
                        // User switches apps while holding Right Option.
                        pid.store(200, Ordering::SeqCst);
                    }
                    polls < 3
                },
                frontmost_pid: || Some(pid.load(Ordering::SeqCst)),
                post_cmd_v: |_kc| {
                    posted = true;
                    Ok(())
                },
                copy_fallback: |text: &str| fallback_copied.push(text.to_string()),
                sleep: |_dur| {},
            },
            false,
        );

        assert_eq!(result, Err(PasteError::FocusChanged));
        assert!(!posted, "Cmd+V must be skipped after focus mismatch");
        assert!(
            !slot.has_pending(),
            "pending restore must be cancelled on focus mismatch"
        );
        assert!(fallback_copied.is_empty());
        let st = pb_state.lock().unwrap();
        assert_eq!(st.content, "dictated transcript");
        assert!(st.restores.is_empty());
    }

    #[test]
    fn modifier_held_timeout_aborts_paste_cancels_restore_and_notifies_hud() {
        let (pb, pb_state) = MockPasteboard::new("previous clipboard");
        let slot = Arc::new(PasteRestoreSlot::new(pb, Duration::from_millis(750)));
        let pid = Arc::new(AtomicI32::new(100));
        let ops = Arc::new(Mutex::new(RecordedOps::default()));

        struct TimeoutPasteBackend {
            slot: Arc<PasteRestoreSlot<MockPasteboard>>,
            pid: Arc<AtomicI32>,
            ops: Arc<Mutex<RecordedOps>>,
        }

        impl TypeBackend for TimeoutPasteBackend {
            fn frontmost_pid(&self) -> Option<i32> {
                Some(self.pid.load(Ordering::SeqCst))
            }
            fn post_backspace(&mut self) -> Result<(), ()> {
                Ok(())
            }
            fn post_char(&mut self, _ch: char) -> Result<(), ()> {
                Ok(())
            }
            fn post_paste(
                &mut self,
                text: &str,
                paste_keycode: u16,
                expected_pid: Option<i32>,
            ) -> Result<(), PasteError> {
                let ops = Arc::clone(&self.ops);
                execute_paste_sequence(
                    &self.slot,
                    text,
                    paste_keycode,
                    expected_pid,
                    PasteHooks {
                        is_right_option_down: || true,
                        frontmost_pid: || self.frontmost_pid(),
                        post_cmd_v: |kc| {
                            ops.lock().unwrap().paste_keycodes.push(kc);
                            Ok(())
                        },
                        copy_fallback: |fallback: &str| {
                            ops.lock().unwrap().copied.push(fallback.to_string())
                        },
                        sleep: |_dur| {},
                    },
                    false,
                )
            }
            fn post_newline(&mut self, _shift: bool) -> Result<(), ()> {
                Ok(())
            }
            fn post_return(&mut self) -> Result<(), ()> {
                self.ops.lock().unwrap().returns += 1;
                Ok(())
            }
            fn copy_to_clipboard(&mut self, text: &str) {
                self.ops.lock().unwrap().copied.push(text.to_string());
            }
            fn on_focus_lost(&mut self, session_id: u64, copied: bool) {
                self.ops
                    .lock()
                    .unwrap()
                    .focus_lost_events
                    .push((session_id, copied));
            }
            fn sleep(&self, _dur: Duration) {}
        }

        let worker = TypeWorker::spawn_with_backend(TimeoutPasteBackend {
            slot: Arc::clone(&slot),
            pid,
            ops: Arc::clone(&ops),
        });
        worker.set_paste_fallback_chars(5);
        let app = Some(ActiveApp {
            pid: 100,
            bundle_id: Some("com.apple.Notes".into()),
        });
        worker.enqueue_diff_traced(42, 0, "kept on clipboard".into(), app.clone(), true, None);
        worker.enqueue_enter(42, app);
        worker.shutdown();

        let ops = ops.lock().unwrap();
        assert!(ops.paste_keycodes.is_empty());
        assert_eq!(ops.returns, 0);
        assert_eq!(ops.focus_lost_events, vec![(42, true)]);
        assert!(!slot.has_pending());
        let st = pb_state.lock().unwrap();
        assert_eq!(st.content, "kept on clipboard");
        assert!(st.restores.is_empty());
    }
}
