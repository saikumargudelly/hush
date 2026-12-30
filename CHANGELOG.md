# Changelog

All notable changes to Hush are documented in this file.
Format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and versioning follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.3] - 2026-12-30

### Added
- Opt-in native-script English loanword normalization (`builtin_loanwords = false` by default, **Normalize Loanwords (Beta)** menu toggle) with a Telugu (`te`) table (`src/loanwords.rs`) matched before romanization so it works with `romanize_output` both on and off, plus a tested single-suffix allowlist handling optional ZWNJ/ZWJ joiners (`డిస్కషన్‌లో` → `discussionలో` / `discussionlo`).
- Language-scoped dictionary rules via `[lang.<code>.replacements]` in `dictionary.toml`, taking precedence over global `[replacements]` and built-in loanwords (overriding/disabling a built-in stem inherits its suffix matching; exact `key = key` disables the built-in so it romanizes normally).
- Zero-restart `dictionary.toml` hot reload via `mtime` check on session start, with a non-focus-stealing **`⚠ Dictionary Error — Open Dictionary…`** menu-bar warning (emitted on both startup load errors and reload errors, keeping previous valid rules active).
- Hotkey-to-PCM cold-start instrumentation under `HUSH_DIAG=1` (`mic_open_ms`, `ax_probe_ms`, `first_pcm_ms`, `first_nonzero_ms`) and lock-free `dropped_samples` ring-buffer counter (`src/audio.rs`, `src/hotkey.rs`, `src/hud.rs`).
- Multi-process real-time ASR benchmark example (`examples/bench_asr.rs`) comparing `current`, `session-b2`, and `session-b4` modes.

### Changed
- **Single-session paste restore & safer paste sequence (`src/inject.rs`):** replaced per-paste detached `hush-pb-restore` threads with a single serialized `PasteRestoreSlot` (`RESTORE_DELAY = 750 ms`), enforced Write → Wait for physical Right Option (keycode 61) release → Re-verify PID → Post `Cmd+V` order, preserved user copies made between quick pastes, and cached `CGEventSource` on `RealTypeBackend`.
- **Session-only `FinishSession` (`src/asr.rs`):** removed the Pass-2 `Transcription::new` full-buffer re-decode (which dropped most of long Telugu utterances and added ~1 s stop latency), handled `Event::Replace` alongside `Event::Commit`, and replaced the ~7.7 MB `utterance_pcm` buffer with a `total_samples` counter for the 120 s cap.
- **Faster cold-start (`src/hud.rs`):** moved `AudioCapture::start()` ahead of frontmost-app capture and AX `needs_leading_space()` probe (~30–63 ms saved per dictation on verified logs).
- **Global `[replacements]` now also runs after romanization** (so rules like `"diskashan" = "discussion"` work without `[[regex]]`). If a global rule written for English happens to match a romanized non-Latin word, move it into `[lang.en.replacements]`. Note: a romanized rule cannot override a built-in loanword because built-ins match in native script first — override built-ins using the native-script key.
- **Tighter Indic word boundaries:** `is_adjacent_word_char` now treats Indic virama, nukta, ZWNJ (`\u{200C}`), and ZWJ (`\u{200D}`) as word continuation characters across all 10 supported Indic scripts so dictionary rules and fillers never split conjuncts or nukta forms.
- **Known beta limits (`builtin_loanwords`):** stacked suffixes (e.g., `డిస్కషన్లలో`, `డిస్కషన్లకు`) are not matched by the single-suffix list, and changed stems (e.g., `మీటింగుకి` vs `మీటింగ్`) require separate entries.

### Fixed
- Normalized `Event::Partial` text (stripping trailing ellipses, punctuation, and whitespace) before updating `SilenceTracker` so preview flicker during silence does not prevent hands-free auto-stop (`src/asr.rs`).

## [0.1.2] - 2026-12-28

### Added
- Tag-triggered (`v*`) GitHub Actions release workflow (`.github/workflows/release.yml`) and DMG/ZIP packaging script (`scripts/dmg.sh`) producing `Hush-macos-aarch64.dmg`, `Hush-macos-aarch64.zip`, and `.sha256` checksums, signed with a dedicated self-signed `"Hush Release"` `.p12` certificate imported into a temporary keychain (`workflow_dispatch` uploads artifacts only; only `v*` tags publish a GitHub Release).
- Fail-closed signing verification in `scripts/bundle.sh` (`--locked`, `SKIP_BUILD=1`, `HUSH_REQUIRE_SIGNED=1`, `codesign --verify --deep --strict`, and `Authority=` check rejecting ad-hoc signatures).
- Zero-dependency GitHub Releases update checker (`src/updates.rs`) using existing `ureq` (`rustls`), treating HTTP `404` as up to date, validating top-level release URLs against `https://github.com/saikumargudelly/hush/releases/tag/`, running once silently on startup, and exposing **`Check for Updates…`** / **`Update Available (<tag>)…`** in the menu bar (no startup popup, no polling, no auto-updater).

### Changed
- Made permission alerts and menu items version-aware via `NSProcessInfo` (`src/hud.rs`): macOS 27.3+ shows **System & App Protection Override** (including clicking **`+`** to add `/Applications/Hush.app` and the optional **Live Activity** toggle under `ⓘ`), macOS < 27.3 shows **Accessibility** only, and both accurately describe Unicode `CGEvent` typing and caret/`AXValue` reads.
- Deferred the first-launch permission alert until the onboarding language window closes when no language pack is installed yet, and fixed the double `open_system_settings` call when both permissions are missing so Microphone no longer overrides the Accessibility/Override pane.
- Wrapped modal `NSAlert`s behind `PendingAlert` so they run after releasing the `APP_STATE` borrow in `drain_events_trampoline`.

## [0.1.1] - 2026-12-28

### Added
- **Auto Punctuation** menu toggle (`config.auto_punctuation`, default `true`): when disabled, removes unprotected word/sentence-ending `,` and `.` across all apps while preserving `?`, `!`, decimals, thousands separators, filenames/dotfiles, URLs, ellipses, and punctuation from `dictionary.toml` `[replacements]`.
- Language-aware filler exclusion: `"um"` is preserved for German (`de`) and Portuguese (`pt`), including regional BCP-47 subtags (`de-*`, `pt-*`).
- Keyboard-layout-aware `Cmd+V` keycode resolution via `Carbon`/`HIToolbox` (`UCKeyTranslate`) on the main thread with full `UCKeyboardLayout` bounds/format validation before any FFI call and an injectable resolver on `TypeWorker` so unit tests never call TIS APIs.
- Pinned `TelegramMessenger/TinyASR` Hugging Face commit (`7a22af6ecb5b28aab96afb92be6b528b079a4d7d`) and streaming `CommonCrypto` SHA-256 verification for all 37 `.tzf.gz` archives and `silero_vad.onnx.gz` before decompression (leaving any existing installed pack untouched on mismatch).

### Changed
- Redesigned the floating HUD pill (`src/hud.rs`) into a `68×24 pt` `#0f1020` CoreAnimation **Dust Orb / Settling Dust** capsule with four distinct stages (`Idle` breathing orb, `Speaking` RMS-reactive scatter, `Pause` suspended dimmed ribbon, and `Transcribing` dust funneling into an I-beam cursor), subtle Hands-Free amber-peach / rose-lavender tint shift, `120 ms` appear / `100 ms` dismiss curves, and `autoreleasepool`-wrapped timer ticks (`0.0%` idle CPU).
- Hardened stutter removal: enabled only for `en` and `en-*` (disabled when `language_code` is `None` or non-English, preserving Hindi/Telugu reduplication and German/French repeats), stops collapsing across punctuation (`,`, `;`, `:`, dashes, etc.) and removed fillers, and preserves valid English repeats (`had`, `that`, `very`, `no`, `really`, `so`, `bye`).
- Modifier-aware `Escape` cancellation: `Shift+Escape`, `Control+Escape`, and `Command+Escape` now pass through to the focused app without cancelling active dictation (`Option+Escape` remains allowed during push-to-talk).
- Gated `UtteranceTrace` (`src/diag.rs`) and `[hush-timing]` (`src/asr.rs`) `stderr` output behind `HUSH_DIAG=1` (silent by default).
- Fixed `CGEvent` character pacing at `16 / 10 / 5 ms` (previously the `fast` preset), retaining the `+6 ms`/char Electron/browser bump.

### Removed
- Removed the **Typing Speed** menu submenu, `TypingSpeed` enum, and `typing_speed` config key (existing `config.toml` files containing `typing_speed` continue to load cleanly without resetting other settings).

### Fixed
- Cleaned stray unmatched closing quotes (curly `’`/`”` and straight `'`,`"`) and double-stop endings (`.’.`, `.”.`, `.'.`, `.".`) while preserving matched quote pairs and word-internal apostrophes.
- Fixed Telugu-only (`U+0C00..=U+0C7F`) anusvara (`ం`) romanization to emit `m` before `ల`, `వ`, `ర`, `స`, `ష`, `శ`, and `హ` (e.g., `ప్రపంచంలో` → `prapanchamlo`, `లోకంలోనే` → `lokamlone`), leaving other consonants and languages unchanged.
- Stopped Pass 1 inline punctuation spacing cleanup from trimming spaces before leading-dot tokens such as `.5` and `.env`.
- Added `EnvironmentVariables.MallocLargeCache = "0"` to generated `~/Library/LaunchAgents/com.saikumargudelly.hush.plist` and automatically upgrade existing LaunchAgent plists missing it at startup (preserving `ProgramArguments`).
- Capped `ActiveSession::utterance_pcm` at `MAX_UTTERANCE_SECS = 120` (`1,920,000` `f32` samples / ~7.7 MB) using a dedicated `AsrEvent::MaxLengthStop` event that finishes both push-to-talk and hands-free sessions immediately, resets the hotkey state so a later release never finishes twice, and never presses `Return`.

## [0.1.0] - 2026-12-28

### Added
- Native macOS menu-bar dictation app (`com.saikumargudelly.hush`, `LSUIElement = true`) built in Rust with `objc2`/`AppKit`, `CoreGraphics`, `ApplicationServices` Accessibility, `cpal`, and `tinyasr 0.1.0` (macOS 13.0+, Apple Silicon).
- Global hotkey state machine (`CGEventTap` on Right Option `0x3D` + Escape `0x35`): hold for push-to-talk, double-tap for hands-free, Escape to cancel, chord cancellation for normal Option shortcuts, and auto-re-enable on tap timeout.
- Non-activating floating waveform pill (`38×22 pt`) anchored near the focused text caret (falling back to the focused element edge or bottom center of the active screen), driven by a 60 fps `NSTimer` that is invalidated whenever idle.
- Two-pass `tinyasr` pipeline: live streaming pass at `LIVE_BEAM = 2` (for low-latency activity tracking and fallback) followed by a full-context `FINAL_BEAM = 4` pass on session stop, with performance-core thread clamping (`hw.perflevel0.physicalcpu` in `1..=4`).
- Standalone Silero VAD (`silero_vad.onnx`) hysteresis detector (`vad_on = 0.5`, `vad_off = 0.35`, 512-sample / 32 ms chunks) with `320 ms` minimum speech arming and `2.2 s` silence auto-stop (optional auto-`Return`).
- Final-only text injection via dedicated `TypeWorker` thread (`CGEvent` Unicode typing + transient `NSPasteboard` `Cmd+V` fallback with `org.nspasteboard.TransientType` and `200 ms` restore), live-adjustable `Fast` / `Natural` / `Slow` adaptive typing presets, Electron/browser pacing (`+6 ms`/char), and mid-utterance focus-loss abort with clipboard fallback.
- Smart leading space detection via `AXSelectedTextRange` and `AXValue` (skipped in terminals and IDEs).
- Single-pass `AhoCorasick` post-processor with filler/stutter removal, inline punctuation spacing cleanup, personal `dictionary.toml` `[replacements]` and `RegexSet`-gated `[[regex]]` rules, chat-app single-sentence trailing period stripping, and spoken newline commands (`new line` → `\n`, `new paragraph` → `\n\n`, rendered as `Shift+Return` in chat apps).
- Offline rule-based Tier 1 transliteration (`src/romanize.rs`) for Indic/Brahmic (10 Unicode blocks including Telugu and Hindi), Cyrillic (with `uk`/`be`/`bg` rules), Greek, Georgian, Armenian, Korean Hangul, Japanese Hiragana/Katakana, and Ethiopic/Amharic scripts, togglable from the menu bar.
- On-demand Hugging Face language pack manager covering 94 language/dialect/script entries across 37 deduplicated `.tzf.gz` archives plus `silero_vad.onnx.gz` (`--list-langs`, `--download`, `--cli-transcribe` CLI modes included).
- Launch at Login toggle writing `~/Library/LaunchAgents/com.saikumargudelly.hush.plist` atomically.
- Memory optimizations: read-only `mmap` during model load, `malloc_zone_pressure_relief(NULL, 0)` after pack load/unload and utterance teardown, and `LSEnvironment.MallocLargeCache = "0"` in `Info.plist`.
