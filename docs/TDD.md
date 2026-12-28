# Technical Design Document (TDD)

## Architecture Overview

Hush is a single-binary native macOS application (`src/main.rs`) composed of 10 focused Rust modules with zero external runtime dependencies beyond standard macOS system frameworks and `tinyasr 0.1.0`.

### Module Map

| Module | Lines | Responsibility |
| :--- | ---: | :--- |
| `src/main.rs` | 102 | Entry point; dispatches `--list-langs`, `--download`, `--cli-transcribe`, or `hud::run()`. |
| `src/hud.rs` | 2,389 | `NSApplication` accessory shell, `NSStatusItem` menu, `ActionHandler` Obj-C class, caret-tracked `NSPanel` (`HudBackgroundView`, `WaveformView`), Language Manager window (`FlippedView`), `AppState`, `decide_stop`, GCD event queue, LaunchAgent plist writer & startup upgrade (`MallocLargeCache=0`), `hush-audio-pump` thread. |
| `src/hotkey.rs` | 547 | Pure `HotkeyStateMachine`, global `CGEventTap` listener thread (`hush-hotkey`), `40 ms` timeout watchdog (`hush-hotkey-timer`), `AXIsProcessTrusted` helpers. |
| `src/audio.rs` | 339 | `cpal` CoreAudio input stream opened only during recording; lock-free `ringbuf::HeapRb<i16>` (8 s headroom) with zero-allocation downmix and fractional linear resampler (`ResamplerState`). |
| `src/asr.rs` | 1,104 | `AsrWorker` (`hush-asr`), `MappedFile` read-only `mmap` loader, `tinyasr` two-pass integration (`LIVE_BEAM = 2`, `FINAL_BEAM = 4`), `MAX_UTTERANCE_SECS = 120` PCM cap (`AsrEvent::MaxLengthStop`), standalone Silero VAD `SilenceTracker`, `hw.perflevel0.physicalcpu` thread clamping, `malloc_zone_pressure_relief`. |
| `src/inject.rs` | `TypeWorker` (`hush-typer`), `TypeBackend` trait (real + `FakeBackend` for tests), injectable `paste_keycode_resolver` (`UCKeyTranslate` over validated `UCKeyboardLayout` on main thread; fake in tests), `CGEvent` Unicode/Backspace/`Return`/layout-aware `Cmd+V` posting with fixed adaptive pacing (`16/10/5 ms`, `+6 ms` Electron/browser), transient `NSPasteboard` snapshot/restore (`hush-pb-restore`), AX caret rect and smart leading space helpers. |
| `src/postprocess.rs` | `PostProcessor` compiling `dictionary.toml` into `AhoCorasick` (`LeftmostLongest`) + `RegexSet`, inline filler/stutter/space/punctuation cleanup (preserving `"um"` in `de`/`pt`; English-only stutter removal with boundary resets and allowlist), stray closing-quote / `.’.` / `.”.` cleanup, `auto_punctuation` stripping preserving replacements and numeric/URL/filename/ellipsis marks, spoken newline commands, chat/IDE/terminal bundle classification, trailing period stripping. |
| `src/romanize.rs` | Pure rule-based Tier 1 transliteration across 17 script groups (10 Indic/Brahmic Unicode blocks + 7 other scripts). |
| `src/models_manifest.rs` | Static catalog of 94 `LanguageEntry` items across 37 `.tzf.gz` archives + `silero_vad.onnx.gz`, pinned Hugging Face commit with verified SHA-256 digests, pack deduplication, `ureq` + `CommonCrypto` streaming verifier + `flate2` atomic downloader, `AppConfig` TOML persistence. |
| `src/diag.rs` | 103 | `UtteranceTrace`: lightweight monotonic-clock `stderr` tracer gated behind `HUSH_DIAG=1` (`OnceLock<bool>`). |

## Thread Topology & Message Flow

```mermaid
flowchart LR
    HK["hush-hotkey (CFRunLoop + CGEventTap)"] -->|UiEvent::Hotkey| Q["EVENT_QUEUE + dispatch_async_f"]
    HT["hush-hotkey-timer (40 ms poll)"] -->|UiEvent::Hotkey Cancel| Q
    DL["hush-download (ephemeral)"] -->|DownloadProgress / Finished| Q
    CA["CoreAudio callback"] -->|lock-free HeapRb i16 + AtomicU32 RMS| AP["hush-audio-pump"]
    AP -->|AsrCommand::PushPcmI16| ASR["hush-asr (AsrWorker)"]
    ASR -->|AsrEvent| Q
    Q --> MAIN["Main Thread (AppState + AppKit)"]
    MAIN -->|AsrCommand| ASR
    MAIN -->|TypeJob FIFO| TYP["hush-typer (TypeWorker)"]
    TYP -->|UiEvent::FocusLost| Q
    TYP -->|CGEvent / NSPasteboard| OS["Target App"]
    TYP -.->|200 ms sleep| PBR["hush-pb-restore (ephemeral)"]
```

- **Zero locks on the audio thread**: `cpal`'s callback only pushes `i16` samples into `ringbuf::HeapRb<i16>` (`128,000` samples = 8 s at 16 kHz) and stores chunk RMS bits via `AtomicU32::store(..., Ordering::Relaxed)`. Fallback resampling uses a stack-allocated `[0.0f32; 256]` scratch buffer.
- **Main-thread confinement**: `AppState` lives in `thread_local!`. Background threads push `UiEvent` into `EVENT_QUEUE: OnceLock<Mutex<VecDeque<UiEvent>>>` and wake the main thread via `dispatch_async_f(&_dispatch_main_q, ...)`, drained inside `objc2::rc::autoreleasepool`.
- **Direct PCM fast path**: `hush-audio-pump` clones `ASR_CMD_TX` (`mpsc::Sender<AsrCommand>`) so audio batches (up to 640 samples / 40 ms, sleeping 12 ms when idle) flow straight to `hush-asr` without hopping through the main thread.
- **Strict FIFO injection ordering**: `TypeWorker` drains a single `mpsc::channel::<TypeJob>()`, guaranteeing backspaces, text/paste, settle delay (`35 ms`), and auto-`Return` execute strictly in order.

## `tinyasr 0.1.0` Two-Pass Integration

1. **Single explicit language**: Both `Session::new` and `Transcription::new` always receive a 1-element slice `&[lang]` (asserted non-empty and comma-free in `transcribe_buffer_full` and `transcribe_buffer_trimmed`).
2. **Same-pack reuse**: Switching between languages inside the same `.tzf` pack (e.g., `ta` ↔ `te` ↔ `kn` ↔ `ml` inside `ta-te-kn-ml.tzf`) reuses the warm `LoadedModel` without reloading. Switching packs explicitly drops the old `LoadedModel` before loading the new one.
3. **Drop-order safety**: `ActiveSession` holds a `'static` reference derived from `Box<LoadedModel>` (`unsafe` pointer cast in `AsrCommand::StartSession`). Safety is maintained by always clearing `active_session = None` before replacing or dropping `loaded` (in `LoadLanguage`, `Unload`, `FinishSession`, `CancelSession`, `Shutdown`, and worker exit).
4. **Thread clamping**: `recommended_perf_threads()` queries macOS `sysctlbyname("hw.perflevel0.physicalcpu")` and clamps to `1..=4` (falling back to `available_parallelism().clamp(1, 4)` or `2`), then calls `models.set_threads(threads)`. This keeps decoding on Apple Silicon performance cores and avoids efficiency-core contention.
5. **Pass 1 (`LIVE_BEAM = 2`) & PCM cap**: Streams during recording while appending samples via `append_capped_pcm` up to `MAX_UTTERANCE_SAMPLES` (`120 s` = `1_920_000` `f32` samples, ~7.7 MB). `Event::Commit` and `Event::Partial` refresh `SilenceTracker::note_activity()` and accumulate `committed_raw` for fallback only—no text is injected mid-utterance. When the cap is reached, `cap_triggered` flips to `true`, further queued PCM chunks are ignored, Silero VAD is skipped, `vad_end("max_length")` is traced (when `HUSH_DIAG=1`), and `resolve_auto_stop_event` emits `AsrEvent::MaxLengthStop { session_id }` once. `FinishSession` also forces `press_enter = press_enter && reason != "max_length"` as defense in depth.
6. **Pass 2 (`FINAL_BEAM = 4`)**: `DEFAULT_BEAM` (`4`) runs once on stop via `Transcription::new(models, &utterance_pcm, &[lang], FINAL_BEAM)`. It uses `tinyasr`'s internal Silero VAD and `0.8 s` tail padding rather than RMS clipping. If pass 2 returns empty, `sess.session.finish()` is drained and appended to `committed_raw`. (CLI mode `--cli-transcribe` calls `transcribe_buffer_trimmed` with RMS threshold `0.01`, 40 ms window, 120 ms pad.)
7. **Standalone Silero VAD**: `load_vad_from_dir` instantiates a separate `tinyasr::Vad` from `silero_vad.onnx` so `SilenceTracker` runs 512-sample (32 ms) frames with hysteresis (`VAD_ON_THRESHOLD = 0.5`, `VAD_OFF_THRESHOLD = 0.35`), `MIN_SPEECH_SAMPLES = 5,120` (320 ms), and `AUTO_STOP_SILENCE_SAMPLES = 35,200` (2.2 s).

## macOS Frameworks & Key APIs

- **`AppKit` (`objc2-app-kit 0.3`, `objc2 0.6`, `block2 0.6`)**: `NSApplication` (`Accessory`), `NSStatusBar`/`NSStatusItem`, `NSMenu`, `NSPanel` (`NonactivatingPanel`), `NSBezierPath` custom views, `NSWindow`/`NSSearchField`/`NSScrollView`/`NSProgressIndicator`, `NSPasteboard`, `NSWorkspace`, `NSAlert`, `NSTimer`.
- **`AVFoundation`** (linked dynamically, invoked via `objc2::msg_send!`): `AVCaptureDevice.authorizationStatusForMediaType:@"soun"` and `requestAccessForMediaType:completionHandler:`.
- **`CoreGraphics` (`core-graphics 0.25`)**: `CGEventTap` (`HID`, `HeadInsertEventTap`), `CGEventSource` (`HIDSystemState`), `CGEvent::set_string_from_utf16_unchecked` (chunked at `UNICODE_CHUNK_UTF16 = 16` without splitting UTF-16 surrogate pairs for bulk helper; per-char in `TypeWorker`).
- **`ApplicationServices` (direct FFI)**: `AXIsProcessTrusted`, `AXIsProcessTrustedWithOptions`, `AXUIElementCreateSystemWide`, `AXUIElementCopyAttributeValue`, `AXUIElementCopyParameterizedAttributeValue` (`AXBoundsForRange`), `AXValueGetValue`.
- **`Carbon` (`HIToolbox`) & `CommonCrypto` (direct FFI)**: `TISCopyCurrentKeyboardLayoutInputSource`, `TISGetInputSourceProperty`, `kTISPropertyUnicodeKeyLayoutData`, `LMGetKbdType`, and `UCKeyTranslate` (called on the main thread only after full `UCKeyboardLayout` bounds/format validation) for layout-aware `Cmd+V`; `CC_SHA256_Init`/`Update`/`Final` (`libSystem`) for streaming download verification.
- **`CoreFoundation` (`core-foundation 0.10`)**: `CFRunLoop`, `CFRunLoopStop`, `kCFRunLoopCommonModes`, `CFString`, `CFDictionary`, `CFBoolean`, `CFDataGetTypeID`/`CFDataGetLength`/`CFDataGetBytePtr`, `CFRelease`.
- **`cpal 0.18`**: CoreAudio input capture supporting `I16`, `F32`, and `U16` stream formats.
- **Autorelease discipline**: `objc2::rc::autoreleasepool` wraps GCD event draining (`drain_events_trampoline`), `capture_frontmost_app()`, `copy_to_clipboard()`, `inject_text()`, `RealTypeBackend::post_paste()`, and `hush-pb-restore`.

## Memory Strategy

1. **Read-only `mmap` model loading**: `MappedFile` maps `.tzf` and `silero_vad.onnx` with `PROT_READ | MAP_PRIVATE` during `Models::load` / `Vad::from_onnx` and calls `munmap` immediately afterward, preventing ~39 MB of transient `Malloc Large` dirty buffers.
2. **Zone pressure relief**: `release_unused_heap_pages()` calls `malloc_zone_pressure_relief(NULL, 0)` after pack loading, VAD loading, `Unload`, `FinishSession`, and `CancelSession`.
3. **`MallocLargeCache = "0"`**: Set via `LSEnvironment` in `Info.plist` (LaunchServices launches) and `EnvironmentVariables` in the generated LaunchAgent plist (Launch at Login) so macOS `libmalloc` stops retaining freed large allocations in cache.
4. **Bounded utterance buffer**: `ActiveSession::utterance_pcm` is capped at `MAX_UTTERANCE_SECS = 120` (~7.7 MB `f32`) to prevent runaway hands-free sessions from growing heap unbounded.
5. **Release profile**: `opt-level = 3`, `lto = "thin"`, `codegen-units = 1`, `strip = true` produces a `5.8 MB` (`6,038,512 B`) arm64 Mach-O bundle.
6. **Single warm pack + zero idle timers**: Only one `.tzf` pack is resident; `utterance_pcm` and `Session` are dropped right after pass 2; `waveform_timer` is invalidated on hide.
7. **Measured footprint**: `68 MB` live `phys_footprint` (`69 MB` peak, `63.0 MiB` RSS) and `~70.6 MB` cold-idle controlled probe with `MallocLargeCache=0`, `0.0%` idle CPU, `0` leaks.

## Security & Privacy Model

- **Zero audio/text egress**: `ureq` (`rustls`, gzip, connect timeout `15 s`, body timeout `300 s`) is invoked strictly inside `download_selected_languages_to` against `https://huggingface.co/TelegramMessenger/TinyASR/resolve/7a22af6ecb5b28aab96afb92be6b528b079a4d7d/models/`.
- **Verified atomic file writes**: Downloads stream through `CommonCrypto` `CC_SHA256_*` and must match the pinned `lfs.oid` digest before decompression; on mismatch, `.gz` is removed and any existing installed pack is untouched. Validated archives gunzip into `<local_file>.tmp`, rename atomically into `<local_file>`, and remove `.gz` unconditionally. LaunchAgent plist writes to `*.plist.tmp` and renames atomically with XML-escaped executable path.
- **Transient pasteboard isolation**: Paste fallback tags entries with `org.nspasteboard.TransientType` so clipboard managers ignore them, and restores all original pasteboard UTIs/bytes after `200 ms` only if `pb.changeCount()` still matches.
- **No persistence of dictation history**: `recent_dictations` keeps at most 5 entries in memory only. Diagnostic `stderr` output (which includes transcript text) is disabled unless `HUSH_DIAG=1` is explicitly set (see [OPERATIONS.md](OPERATIONS.md)).
- **Focus validation**: Every injection step verifies the frontmost `pid` matches the app captured at dictation start.
- **Code signing**: `scripts/bundle.sh` supports `HUSH_SIGN_IDENTITY`, auto-detects `"Hush Dev"`, and falls back to ad-hoc `-`. No hardened runtime entitlements are declared; TCC enforces Microphone and Accessibility.
