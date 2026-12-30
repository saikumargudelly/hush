<img src="assets/logo.png" width="96" height="96" alt="Hush" />

# Hush

Offline native macOS menu-bar dictation powered by Rust and [`tinyasr`](https://crates.io/crates/tinyasr). No cloud API, no bundled models, no Electron.

Hold **Right Option (`⌥`)** to dictate, release to transcribe and type into the focused app. Double-tap **Right Option** for hands-free dictation with Silero VAD silence auto-stop. Press **Esc** to cancel.

## Key Features

- **Two-pass `tinyasr 0.1.0` pipeline**: Streams at `beam = 4` (`LIVE_BEAM = 4`, selected by 91-clip realtime bench) during speech for activity tracking and fallback, with `FINAL_BEAM = 4` on CLI transcription and performance-core thread clamping (`hw.perflevel0.physicalcpu` clamped to `1..=4`).
- **Silero VAD end-of-turn**: Standalone `silero_vad.onnx` hysteresis tracker (`0.5` on / `0.35` off, 32 ms frames) arms after `320 ms` of speech and auto-stops hands-free dictation after `2.2 s` of silence (optionally pressing `Return`). A separate `120 s` hard recording cap (`AsrEvent::MaxLengthStop`) finishes both push-to-talk and hands-free sessions cleanly without ever pressing `Return`.
- **94 languages on demand**: Downloads only selected `.tzf.gz` packs from a pinned `TelegramMessenger/TinyASR` commit (37 deduplicated archives) plus `silero_vad.onnx.gz`, verified via streaming SHA-256 (`CommonCrypto`) before decompressing. Only one pack is kept loaded in RAM at a time.
- **Tier 1 offline romanization**: Rule-based transliteration (`src/romanize.rs`) to Latin script for Indic/Brahmic (10 Unicode blocks including Telugu/Tenglish and Hindi/Hinglish), Cyrillic, Greek, Georgian, Armenian, Korean Hangul, Japanese Kana, and Ethiopic/Amharic. Togglable from the menu bar.
- **Safe text injection**: Final-only typing via `CGEvent` Unicode events with fixed adaptive pacing (`16 / 10 / 5 ms`, `+6 ms`/char for Electron/browser apps), layout-aware transient `NSPasteboard` + `Cmd+V` fallback at `>= 120` chars (resolved via validated `UCKeyTranslate` layout data, restored after `200 ms`), and mid-utterance focus-loss abort that copies the full transcript to the clipboard.
- **Smart leading space & spoken commands**: Inserts a leading space when dictating after non-whitespace text (except after `( [ { " '` and in terminals/IDEs). Supports `new line` (`\n`) and `new paragraph` (`\n\n`), emitted as `Shift+Return` in chat apps.
- **Personal dictionary & cleanup**: Precompiled `AhoCorasick` filler/stutter removal (preserving `"um"` in German/Portuguese; English-only stutter removal preserving `had`, `that`, `very`, `no`, `really`, `so`, `bye` and punctuation/filler boundaries), inline punctuation spacing, stray closing-quote / `.’.` / `.”.` double-stop cleanup (preserving matched quotes and word-internal apostrophes), an **Auto Punctuation** toggle (default on; when off, strips word/sentence `,` and `.` in all apps while keeping `?`, `!`, decimals, thousands separators, filenames, URLs, ellipses, and `dictionary.toml` replacement punctuation), `[replacements]`, and `RegexSet`-gated `[[regex]]` rules in `dictionary.toml`. Strips trailing periods from single-sentence messages in chat apps.
- **Zero-idle-cost menu-bar shell**: `LSUIElement` app with a `68×24 pt` caret-tracked CoreAnimation **Dust Orb / Settling Dust** pill (`Idle`, `Speaking`, `Pause`, and `Transcribing` stages, subtle warm tint for Hands-Free). The CoreAudio stream is opened only while recording; the 60 fps `NSTimer` is invalidated immediately when hidden.
- **Launch at Login**: Menu toggle that atomically writes `~/Library/LaunchAgents/com.saikumargudelly.hush.plist` with `MallocLargeCache=0` (and upgrades legacy plists missing it at startup).

## Resource Footprint & Benchmarks

Measured on macOS 27.3.1 (Apple M2, 4 P-cores), release profile (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`, `strip = true`), with one language pack loaded:

| Metric | Value | Source |
| :--- | :--- | :--- |
| App bundle size (`dist/Hush.app`) | `~4.6–5.8 MB` (`5.8 MB` / `6,038,512 B` binary on disk) | `du -sh dist/Hush.app` |
| Idle CPU usage | `0.0%` | `ps -o %cpu -p <pid>` (live) |
| Cold idle `phys_footprint` (`MallocLargeCache=0`) | `~70.6 MB` (`68 MB` live / `69 MB` peak, `63.0 MiB` RSS) | Controlled probe / `footprint <pid>` |
| Memory leaks (controlled probe) | `0` | `leaks` |
| Unit tests | `59 passed` (`0.01 s`, no hardware or models needed) | `cargo test` |

## Install & Build

### Download from GitHub Releases

1. Download **`Hush-macos-aarch64.dmg`** (or **`Hush-macos-aarch64.zip`**) from the [Releases](https://github.com/saikumargudelly/hush/releases) page (optionally verify with the matching `.sha256` file).
2. Open the `.dmg` and drag **Hush.app** into **`/Applications/`**.
3. On first launch (self-signed build), allow Hush via **System Settings → Privacy & Security → Open Anyway**, or run:
   ```bash
   xattr -rd com.apple.quarantine /Applications/Hush.app
   ```

Hush silently checks GitHub Releases once on launch and shows **`Update Available (vX.Y.Z)…`** in the menu bar when a newer release exists (plus a manual **Check for Updates…** item). No startup popup and no auto-updater.

### Build from Source

Requirements: macOS 13.0+ on Apple Silicon, Rust (edition `2024`), Xcode Command Line Tools.

```bash
./scripts/bundle.sh
mv dist/Hush.app /Applications/Hush.app
open /Applications/Hush.app
```

For local builds that replace an installed release app, sign with the same **`"Hush Release"`** certificate so macOS preserves permissions across updates:

```bash
HUSH_REQUIRE_SIGNED=1 HUSH_SIGN_IDENTITY="Hush Release" ./scripts/dmg.sh
```

Move `Hush.app` into `/Applications/` **before** enabling **Launch at Login**, because the generated LaunchAgent plist records the exact path returned by `std::env::current_exe()`.

On first launch with no models installed, the language picker opens automatically, and the one-time permissions alert appears once onboarding closes. You can also manage packs or test transcription from the CLI:

```bash
./dist/Hush.app/Contents/MacOS/hush --list-langs
./dist/Hush.app/Contents/MacOS/hush --download en
./dist/Hush.app/Contents/MacOS/hush --cli-transcribe en 5
```

### Launching the Binary Directly

- **`MallocLargeCache=0`**: `Info.plist` sets `LSEnvironment.MallocLargeCache = "0"`, which macOS applies automatically when launched via LaunchServices (`open /Applications/Hush.app` or Finder). When invoking `Contents/MacOS/hush` directly from a shell, prefix the command so large transient decoder allocations are returned to the OS:
  ```bash
  MallocLargeCache=0 ./dist/Hush.app/Contents/MacOS/hush
  ```
- **Diagnostic output (`HUSH_DIAG=1`)**: Per-utterance stage traces (`[hush #<id> ...]`) and timing summaries (`[hush-timing] ...`) are silent by default. Set `HUSH_DIAG=1` to emit them to `stderr` (see [docs/OPERATIONS.md](docs/OPERATIONS.md)):
  ```bash
  HUSH_DIAG=1 MallocLargeCache=0 ./dist/Hush.app/Contents/MacOS/hush
  ```

## Permissions & Code Signing

Hush requires two macOS permissions (instructions adapt automatically to the running macOS version):

- **Microphone**: Captures audio locally only while actively dictating (orange indicator turns off immediately on stop).
- **Accessibility** *(macOS < 27.3)* / **System & App Protection Override** *(macOS 27.3+)*: Required for the global Right Option / Escape `CGEventTap` (passing `Shift`/`Control`/`Command`+`Escape` through to the focused app), reading caret bounds and `AXValue` context for smart spacing, typing via Unicode `CGEvent`s, and layout-aware `Cmd+V` fallback.
  - On **macOS 27.3+**, go to **System Settings → Privacy & Security → System & App Protection Override**, click **`+`** to add `/Applications/Hush.app`, and choose **Override System Protections**. *(Optional: click **`ⓘ`** next to Hush and toggle **Live Activity** off to shrink the menu-bar banner.)*

By default, `./scripts/bundle.sh` checks `HUSH_SIGN_IDENTITY`, then a valid `Apple Development:` identity, then `"Hush Dev"`, and otherwise falls back to ad-hoc signing (`-`). Ad-hoc rebuilds change the binary CDHash and trigger fresh permission prompts. Set `HUSH_REQUIRE_SIGNED=1 HUSH_SIGN_IDENTITY="Hush Release"` (as [`.github/workflows/release.yml`](.github/workflows/release.yml) and `./scripts/dmg.sh` do) to fail closed if signing fails or uses a different identity.

## Configuration

User files live under `~/Library/Application Support/Hush/`:

- **`config.toml`** — App preferences (`active_language`, `installed_packs`, `auto_enter_on_silence`, `remove_fillers`, `romanize_output`, `auto_punctuation`, `paste_fallback_chars`). Legacy key `romanize_telugu` is accepted as an alias for `romanize_output`; removed keys such as `typing_speed` are ignored without resetting other settings.
- **`dictionary.toml`** — Compiled once at startup (restart Hush after editing). Supports `fillers`, `[replacements]`, and `[[regex]]` entries. Open it via **Open Dictionary…** in the menu bar.
- **`models/`** — Downloaded `.tzf` language packs and `silero_vad.onnx`.

See [docs/DATA_MODEL.md](docs/DATA_MODEL.md) for full schemas and defaults.

## Documentation

- [docs/PRD.md](docs/PRD.md) — Problem statement, goals, non-goals, user flows, and budgets
- [docs/FDD.md](docs/FDD.md) — Functional specification for every user-facing feature
- [docs/TDD.md](docs/TDD.md) — Module architecture, threading, `tinyasr` integration, macOS APIs, and memory strategy
- [docs/DATA_MODEL.md](docs/DATA_MODEL.md) — TOML schemas, LaunchAgent plist, model manifest, and state diagram
- [docs/OPERATIONS.md](docs/OPERATIONS.md) — Logging, `footprint`/`vmmap`/`leaks` profiling, TCC resets, and `MallocLargeCache=0` behavior
- [CONTRIBUTING.md](CONTRIBUTING.md) · [CHANGELOG.md](CHANGELOG.md) · [LICENSE](LICENSE) (GPL-3.0-or-later)
