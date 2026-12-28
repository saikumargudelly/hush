# Product Requirements Document (PRD)

**Product:** Hush (`com.saikumargudelly.hush`)
**Version:** `0.1.0`
**Platform:** macOS 13.0+ (Apple Silicon)
**License:** GPL-3.0-or-later

## Problem Statement

System dictation and desktop speech tools on macOS typically carry one or more compromises: audio sent to remote servers, multi-hundred-megabyte Electron/Python runtimes, persistent idle CPU/memory overhead, poor handling of code-switched Indic/non-Latin input typed in Latin script, or destructive clipboard overwrites and misdirected keystrokes when switching apps.

Hush provides fast, local-only, menu-bar dictation that stays completely idle when not invoked, keeps a minimal native footprint, downloads only the language packs a user actually selects, and injects text safely into the originating application.

## Target Users

- macOS Apple Silicon users who dictate frequently across editors, terminals, browsers, Notes, and chat apps.
- Multilingual speakers (including Telugu/Tenglish, Hindi/Hinglish, and other Indic/Cyrillic/Greek/Kana/Hangul/Amharic speakers) who want optional offline Latin transliteration without switching IMEs.
- Privacy-conscious and resource-sensitive developers who want zero cloud traffic, zero idle GPU/CPU drain, and deterministic local post-processing.

## Goals

1. **Fully offline inference**: Speech capture, Silero VAD, ASR (`tinyasr 0.1.0`), romanization, and post-processing execute locally. Network access occurs strictly on explicit user-triggered language pack downloads from Hugging Face.
2. **Low idle cost**: `0.0%` idle CPU, no open CoreAudio stream outside active recording, no active timers when idle, and a single loaded `.tzf` model pack in RAM (`~68–70.6 MB` `phys_footprint` with `MallocLargeCache=0`).
3. **Predictable injection**: Final-only typing after a full-context `beam = 4` pass prevents mid-utterance flicker/backspacing; focus-loss checks prevent typing into the wrong app; transient `Cmd+V` fallback avoids slow key-by-key typing on long dictations while preserving the clipboard.
4. **Effortless multilingual setup**: Searchable onboarding and language manager covering 94 language/script/dialect entries deduplicated to 37 archives plus `silero_vad.onnx`.
5. **Fast personal customization**: Plain TOML `config.toml` and `dictionary.toml` with zero GUI bloat.

## Non-Goals (`v0.1.0`)

- Cloud ASR fallback, accounts, telemetry, or automatic background updates.
- Cross-platform Windows or Linux builds.
- Bundling ASR or VAD models inside `Hush.app`.
- Keeping multiple `.tzf` language packs resident in RAM simultaneously or auto-detecting language across packs.
- Neural/dictionary-based transliteration or support for Arabic, Hebrew, CJK Han/Kanji, Thai, Lao, Khmer, or Burmese romanization (Tier 1 is rule-based Unicode transliteration only).
- Rebindable global hotkeys in the UI (Right Option + Escape are fixed in `v0.1.0`).
- Live partial text streaming into the target app (live pass runs only for activity tracking and pass-2 empty fallback).

## Core User Flows

### 1. Push-to-Talk Dictation
1. User places focus in any text field and holds **Right Option (`⌥`)**.
2. Hush opens the CoreAudio input stream, snapshots the frontmost app (`pid`, `bundle_id`), evaluates smart leading space, starts `tinyasr` live pass (`beam = 2`), and displays the `38×22 pt` waveform pill near the caret.
3. User releases **Right Option** (after `>= 250 ms`).
4. Hush closes the mic immediately (clearing macOS's orange mic indicator), runs full-context pass 2 (`beam = 4`), post-processes/romanizes text, hides the pill, and types (or pastes if `>= paste_fallback_chars`) into the original app.

### 2. Hands-Free Dictation with Silence Auto-Stop
1. User double-taps **Right Option** within `450 ms` (each tap `< 250 ms`).
2. Dictation locks into hands-free mode (`hands_free = true`).
3. User speaks at least `320 ms` (arming Silero VAD) and pauses for `2.2 s`.
4. `SilenceTracker` triggers auto-stop; Hush closes the mic, runs pass 2, injects the text, and—if **Auto-Enter on Silence** is enabled and text is non-empty—appends `Return` strictly after injection completes.
5. Pressing **Right Option** once or **Esc** cancels/stops manually before silence triggers.

### 3. First-Run Onboarding & Language Pack Download
1. On launch with no installed packs (or no `silero_vad.onnx`), Hush opens **Welcome to Hush — Choose Your Languages**.
2. User searches by name, native script, code, or archive filename and checks one or more languages.
3. UI deduplicates shared packs (e.g., Tamil/Telugu/Kannada/Malayalam share `ta-te-kn-ml.tzf.gz`) and shows total compressed size including `silero_vad.onnx.gz` (`1.9 MB`).
4. Clicking **Install Selected** downloads `.gz` archives from Hugging Face on a background thread, streams progress, atomically decompresses to `.tzf` / `.onnx`, deletes `.gz` files, updates `config.toml`, loads the active pack, and closes onboarding.

### 4. Romanization Toggle
1. User toggles **Romanize Output (Latin)** from the menu bar.
2. Setting persists immediately to `config.toml` (`romanize_output`).
3. Subsequent utterances transliterate supported Tier 1 scripts (e.g., Telugu, Hindi, Russian, Greek, Kana, Hangul, Amharic) to Latin after Pass 1 cleanup and before `[[regex]]` rules.

### 5. Launch at Login
1. User moves `Hush.app` to `/Applications/Hush.app` and toggles **Launch at Login** in the menu bar.
2. Hush atomically writes (or deletes) `~/Library/LaunchAgents/com.saikumargudelly.hush.plist` pointing at the running executable path with `RunAtLoad = true` and `KeepAlive = false`.

## Non-Functional Budgets

| Dimension | Target / Measured (`v0.1.0`) | Notes |
| :--- | :--- | :--- |
| Privacy | 0 outbound audio/text network calls | `ureq` only used on explicit pack download |
| Bundle size | `< 10 MB` (`5.8 MB` measured, `6,038,512 B` binary) | Stripped, thin LTO, zero bundled models |
| Idle CPU | `0.0%` | Timers invalidated & mic dropped when idle |
| Idle `phys_footprint` | `< 100 MB` (`~70.6 MB` cold idle probe, `68 MB` live) | Requires `MallocLargeCache=0` |
| Leaks | `0` in controlled probe | `autoreleasepool` on background Obj-C paths |
| Testability | Pure unit tests without mic/AX/models | `37 passed` in `0.01 s` |

## Future Backlog (Not Implemented in `v0.1.0`)

- Gate `UtteranceTrace` (`src/diag.rs`) and `[hush-timing]` stderr logs behind an opt-in `HUSH_DIAG=1` environment variable.
- LaunchAgent `MallocLargeCache=0` propagation (launch via `open` or include `EnvironmentVariables` in the generated plist).
- Live hot-reload of `dictionary.toml` without restarting Hush.
- Configurable global hotkey binding and silence timeout in `config.toml`.
- Optional LaunchAgent registration/unregistration via `launchctl` or `SMAppService` instead of plist file presence alone.
