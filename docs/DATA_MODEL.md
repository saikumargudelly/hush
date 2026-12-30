# Data Model & State Reference

Hush uses no relational database. All persistent state consists of two TOML files, an optional LaunchAgent plist, and downloaded model files under `~/Library/Application Support/Hush/`.

## 1. Filesystem Layout

```text
~/Library/Application Support/Hush/
├── config.toml          # App preferences and installed pack index
├── dictionary.toml      # Fillers, [replacements], and [[regex]] rules
└── models/
    ├── silero_vad.onnx  # Shared Silero VAD model (2,204,103 B decompressed)
    └── <pack>.tzf       # One or more decompressed TinyASR language packs

~/Library/LaunchAgents/
└── com.saikumargudelly.hush.plist   # Created only when Launch at Login is enabled
```

## 2. `config.toml` Schema (`AppConfig`)

Serialized by `src/models_manifest.rs` using `toml::to_string_pretty`. Missing files or parse errors fall back to `AppConfig::default()`.

| Key | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `active_language` | `Option<String>` | `None` | Active `LanguageEntry::code` (e.g. `"en"`, `"te"`, `"hi"`). |
| `installed_packs` | `Vec<String>` | `[]` | Sorted list of installed `.tzf` filenames synced from `models/`. |
| `auto_enter_on_silence` | `bool` | `true` | Press `Return` after hands-free Silero VAD auto-stop when text is non-empty. |
| `remove_fillers` | `bool` | `true` | Remove fillers (`"um"` preserved for `de`/`pt`), English-only stutters (`en`/`en-*`, preserving `had`, `that`, `very`, `no`, `really`, `so`, `bye` and punctuation/filler boundaries), and normalize sentence-start capitalization (outside terminals/IDEs). |
| `romanize_output` | `bool` | `true` | Enable Tier 1 Latin transliteration. Accepts legacy TOML alias `romanize_telugu`. |
| `auto_punctuation` | `bool` | `true` | Keep ASR-emitted commas and full stops. When `false`, strips word/sentence `,` and `.` in all apps while preserving `?`, `!`, decimals, thousands separators, filenames, URLs, ellipses, and `dictionary.toml` replacement punctuation. |
| `paste_fallback_chars` | `usize` | `120` | Final-emission char threshold for transient `Cmd+V` paste fallback (`0` disables). |

Unknown keys (such as the removed `typing_speed` key from earlier configs) are ignored by `serde` without resetting other settings.

Example:

```toml
active_language = "en"
installed_packs = ["en-ru-uk.tzf", "ta-te-kn-ml.tzf"]
auto_enter_on_silence = true
remove_fillers = true
romanize_output = true
auto_punctuation = true
paste_fallback_chars = 120
```

## 3. `dictionary.toml` Schema (`RawConfig`)

Loaded and compiled once at startup by `PostProcessor::load()` (`src/postprocess.rs`). Clicking **Open Dictionary…** creates a commented starter template if the file does not exist.

| Key | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `fillers` | `Vec<String>` | `["um", "uh", "erm", "hmm"]` | Case-insensitive standalone filler tokens stripped when `remove_fillers = true` (`"um"` is preserved when `language_code`'s primary subtag is `de` or `pt`). |
| `[replacements]` | `BTreeMap<String, String>` | `{}` | Case-insensitive `AhoCorasick` (`LeftmostLongest`) literal substitutions. |
| `[[regex]]` | `Vec<{ pattern, replace }>` | `[]` | Post-Pass-1 regex replacements gated by a `RegexSet`, applied in declaration order. |

Deduplication precedence during compilation: `[replacements]` are inserted first, then `fillers`, then built-in spoken commands (`"new paragraph"`, `"new line"`), keyed by ASCII-lowercased phrase.

## 4. LaunchAgent Plist

Path: `~/Library/LaunchAgents/com.saikumargudelly.hush.plist` (`LAUNCH_AGENT_LABEL = "com.saikumargudelly.hush"`). Written atomically via `*.plist.tmp` + rename in `src/hud.rs`.

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.saikumargudelly.hush</string>
    <key>ProgramArguments</key>
    <array>
        <string>/Applications/Hush.app/Contents/MacOS/hush</string>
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
```

> **Note:** `EnvironmentVariables.MallocLargeCache = "0"` ensures Launch at Login keeps the same low memory footprint as LaunchServices (`open`) launches. At startup, `ensure_launch_agent_env()` checks any existing plist and atomically rewrites it (preserving its `ProgramArguments` path) if `EnvironmentVariables.MallocLargeCache = "0"` is missing or has another value.

## 5. Hugging Face Language Pack Manifest

Base URL: `https://huggingface.co/TelegramMessenger/TinyASR/resolve/7a22af6ecb5b28aab96afb92be6b528b079a4d7d/models/`

- Pinned integrity: `VAD_PACK_SHA256` and `PACK_SHA256` (37 entries) store the verified lowercase SHA-256 (`lfs.oid`) digests for all compressed archives at that commit; downloads must match before decompression.
- Shared VAD: `silero_vad.onnx.gz` → `silero_vad.onnx` (`1,936,861 B` compressed / `2,204,103 B` decompressed).
- Language catalog: `LANGUAGES` in `src/models_manifest.rs` contains **94** `LanguageEntry` records mapped to **37** unique `.tzf.gz` archives (`1,324,374,751 B` total compressed across all 37 packs; each pack is ~30.1–39.7 MB compressed).
- Each `LanguageEntry` defines `code`, `name`, `native_name`, `pack_file` (`<name>.tzf.gz`), `local_file` (`<name>.tzf`), and `pack_bytes` (exact compressed byte count used for progress totals).
- Multiple codes sharing one archive (e.g., `ta`, `te`, `kn`, `ml` → `ta-te-kn-ml.tzf.gz`, `38,749,394 B`) are deduplicated by `pack_file` before download.
- `is_language_installed_in()` requires both `<local_file>` and `silero_vad.onnx` to exist.

## 6. Runtime State Lifecycles

```mermaid
stateDiagram-v2
    state "ActiveSession (hush-asr)" as AS {
        [*] --> NoSession
        NoSession --> Streaming: StartSession (LIVE_BEAM=4)
        Streaming --> Streaming: PushPcmI16 (append pcm <= 120 s, note_activity)
        Streaming --> CapTriggered: utterance_pcm >= 1920000 (emit MaxLengthStop)
        CapTriggered --> CapTriggered: ignore queued PushPcmI16
        CapTriggered --> Finalizing: FinishSession (FINAL_BEAM=4)
        Streaming --> Finalizing: FinishSession (FINAL_BEAM=4)
        Streaming --> NoSession: CancelSession / LoadLanguage / Unload
        CapTriggered --> NoSession: CancelSession / LoadLanguage / Unload
        Finalizing --> NoSession: emit Final + drop pcm + malloc_zone_pressure_relief
    }

    state "SilenceTracker (Silero VAD)" as ST {
        [*] --> Unarmed
        Unarmed --> InSpeech: prob > 0.5
        InSpeech --> PauseBeforeArm: prob <= 0.35 (voiced < 5120)
        PauseBeforeArm --> InSpeech: prob > 0.5
        InSpeech --> Armed: voiced >= 5120 (320 ms) or note_activity()
        Armed --> CountingSilence: prob <= 0.35
        CountingSilence --> Armed: prob > 0.5 or note_activity() (reset silent=0)
        CountingSilence --> Triggered: silent >= 35200 (2.2 s)
        Triggered --> [*]
    }

    state "TypeWorker (hush-typer)" as TW {
        [*] --> Idle
        Idle --> CheckingFocus: TypeJob (Diff / Enter)
        CheckingFocus --> Aborted: frontmost_pid != expected_pid
        Aborted --> Idle: copy full transcript + emit FocusLost
        CheckingFocus --> TypingCGEvent: key-by-key / Shift+Return
        CheckingFocus --> PastingCmdV: is_final & chars >= threshold & !chat_newline
        CheckingFocus --> PressingReturn: Enter (35 ms settle + pid recheck)
        TypingCGEvent --> Idle: done / error
        PastingCmdV --> Idle: spawn hush-pb-restore (200 ms)
        PressingReturn --> Idle: posted
    }
```

> **Note:** `SilenceTracker::Triggered` emits `AsrEvent::SilenceAutoStop`, which `decide_stop` only acts on when `hands_free == true`—it never auto-stops push-to-talk while Right Option is held. By contrast, `AsrEvent::MaxLengthStop` stops **both** push-to-talk and hands-free sessions immediately with `press_enter = false`, resets the hotkey state machine, and ignores any subsequent key release.
