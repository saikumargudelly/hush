# Functional Design Document (FDD)

This document specifies the exact implemented behavior of every user-facing feature in Hush `v0.1.1`.

## 1. Global Hotkeys & Cancellation

Implemented in `src/hotkey.rs` via a `CGEventTap` listening to `FlagsChanged` and `KeyDown` for **Right Option** (`KEYCODE_RIGHT_OPTION = 0x3D`, `NX_DEVICERALTKEYMASK = 0x40`) and **Escape** (`KEYCODE_ESCAPE = 0x35`).

| Input | Condition | Action | Event Disposition |
| :--- | :--- | :--- | :--- |
| Right Option down (from `Idle`) | — | `StartPushToTalk` | Pass through (`Keep`) |
| Right Option up (in `PushToTalk`) | Held `>= 250 ms`, no other key | `StopPushToTalk` | Pass through (`Keep`) |
| Right Option up (in `PushToTalk`) | Held `< 250 ms`, no other key | Enter `AwaitSecondTap` | Pass through (`Keep`) |
| Right Option down (in `AwaitSecondTap`) | Within `450 ms` of release | `StartHandsFree` (upgrades active session) | Pass through (`Keep`) |
| Right Option down (in `AwaitSecondTap`) | After `450 ms` (if timer hasn't fired) | `StartPushToTalk` | Pass through (`Keep`) |
| Watchdog poll (in `AwaitSecondTap`) | `> 450 ms` since release (`40 ms` tick) | `Cancel` (single quick tap) | N/A |
| Right Option down (in `HandsFree`) | — | `StopHandsFree` (waits for release) | Pass through (`Keep`) |
| Escape down (no `Shift`/`Control`/`Command`) | Any active mode (`PushToTalk`, `AwaitSecondTap`, `HandsFree`) | `Cancel` | Swallowed (`Drop`) |
| Escape down (with `Shift`, `Control`, or `Command`) | Any mode | Ignored (app shortcut) | Pass through (`Keep`) |
| Any other key (except `KeyCode::FUNCTION` and Right Option) | Within `300 ms` of Right Option down in `PushToTalk` | `Cancel` (preserves Option+key shortcuts) | Pass through (`Keep`) |

If macOS disables the tap (`TAP_DISABLED_BY_TIMEOUT = 0xFFFF_FFFE` or `TAP_DISABLED_BY_USER_INPUT = 0xFFFF_FFFF`), the listener immediately calls `CGEventTapEnable(port, true)`.

## 2. Menu Bar Shell & Controls

Hush runs as an `LSUIElement = true` accessory app (`NSApplicationActivationPolicy::Accessory`) using the SF Symbol `waveform` template image.

Menu items (in order):
- **Active Language** section listing installed languages (`<name> (<native_name>)`), checkmark on `config.active_language`.
- **Manage Languages…** (`⌘L`) — opens the searchable pack manager window.
- **Auto-Enter on Silence** — toggles `config.auto_enter_on_silence` (default `true`).
- **Remove Fillers & Stutters** — toggles `config.remove_fillers` (default `true`).
- **Romanize Output (Latin)** — toggles `config.romanize_output` (default `true`).
- **Auto Punctuation** — toggles `config.auto_punctuation` (default `true`); when off, strips word/sentence `,` and `.` across all apps while preserving `?`, `!`, decimals, thousands separators, filenames, URLs, ellipses, and `dictionary.toml` replacement punctuation.
- **Launch at Login** — toggles presence of `~/Library/LaunchAgents/com.saikumargudelly.hush.plist`.
- **Open Dictionary…** — ensures starter `dictionary.toml` exists and opens it in the default editor.
- **Copy Last Dictation** — copies the most recent entry of the in-memory ring buffer (max `5` entries). Disabled when empty.
- Conditional warning items if Accessibility is untrusted or Microphone is denied (open System Settings panes; Accessibility also calls `AXIsProcessTrustedWithOptions`).
- **Quit Hush** (`⌘Q`) — stops audio, invalidates timers, stops hotkey tap, joins `TypeWorker` and `AsrWorker`, and terminates.

## 3. Caret-Tracked HUD Pill

A borderless, non-activating `NSPanel` (`68×24 pt`, `NSPopUpMenuWindowLevel`, `ignoresMouseEvents = true`, `CanJoinAllSpaces | FullScreenAuxiliary | Transient`) renders 36 pure CoreAnimation particle layers and a minimal I-beam text cursor in a `#0f1020` capsule with a `0.75 pt` hairline border. Stages transition smoothly across **Idle** (centered breathing dust orb), **Speaking** (RMS-reactive full-width scatter), **Pause** (suspended dimmed horizontal ribbon after `≥ 0.32 s` post-speech silence), and **Transcribing** (dust funneling rightward into the white I-beam cursor). Push-to-Talk uses `#8cc4ff` / `#c7b5ff` particles; Hands-Free shifts smoothly to warm `#ffbe8a` / `#f4a8d0`.

Positioning priority (`position_indicator` in `src/hud.rs`):
1. **Exact text caret** (`AXSelectedTextRange` → `AXBoundsForRange`, height `0 < h < 120 pt`): placed `10 pt` to the right of the caret, vertically centered.
2. **Focused text element bounds** (`AXPosition` + `AXSize`): placed inset `10 pt` from the right edge; vertically `22 pt` above bottom if `height > 100 pt`, else centered.
3. **Fallback**: horizontally centered, `24 pt` above the bottom of the active screen's `visibleFrame`.

Coordinates are converted from Accessibility top-left origin to AppKit bottom-left origin using the primary screen height, then clamped `6 pt` inside `visibleFrame`. The 60 fps `NSTimer` runs only while visible and is invalidated immediately on `hide_indicator()`.

## 4. Two-Pass Transcription & Final-Only Injection

During active recording:
- `hush-asr` feeds 16 kHz `f32` audio into `Session::push` at `LIVE_BEAM = 2` solely to refresh `SilenceTracker::note_activity()` (protecting quiet speakers from premature auto-stop) and accumulate `committed_raw` as a fallback. **No `AsrEvent::ApplyDiff` is emitted during live capture.**
- Audio is simultaneously appended to `utterance_pcm` (`Vec<f32>`), hard-capped at `MAX_UTTERANCE_SECS = 120` (`MAX_UTTERANCE_SAMPLES = 1_920_000`, ~7.7 MB at 16 kHz). Reaching the cap stops further appending, logs `vad_end reason=max_length`, skips Silero VAD, and emits a dedicated `AsrEvent::MaxLengthStop { session_id }` once. In **both** push-to-talk and hands-free modes, `decide_stop` immediately clears `recording`/`hands_free`, resets `HotkeyStateMachine`, drops the mic (clearing macOS's orange mic indicator), and finalizes with `press_enter = false` (enforced again in `asr.rs` for `reason == "max_length"`). A cap stop never presses `Return`, and a later key release or tap is ignored.

When recording stops (`FinishSession`):
- `hush-asr` runs `transcribe_buffer_full` (`FINAL_BEAM = 4`) over the entire `utterance_pcm`, relying on `tinyasr::Transcription`'s built-in Silero VAD and `0.8 s` tail padding (no RMS trimming in GUI mode; `--cli-transcribe` uses `transcribe_buffer_trimmed`).
- If pass 2 returns empty, Hush falls back to draining `sess.session.finish()` concatenated with `committed_raw`.
- Text passes through `PostProcessor::process` and `finalize_transcript`.
- Non-empty text is emitted as a single `AsrEvent::Final` with `backspaces = 0` and queued on `TypeWorker`.

### Paste Fallback Threshold & App Pacing

`should_paste_fallback(append, bundle_id, threshold)` returns `true` only on the final emission (`is_final == true`) when:
- `threshold > 0` (default `paste_fallback_chars = 120`; `0` disables),
- `append.chars().count() >= threshold`, and
- it is **not** a chat app containing `'\n'` (chat apps with newlines always type char-by-char so `'\n'` emits `Shift+Return`).

| Mode | Mechanism | Restore / Pacing |
| :--- | :--- | :--- |
| Key-by-key (`CGEvent`) | One Unicode `CGEvent` pair per `char` with cleared modifier flags | Adaptive per-char delay based on remaining queued chars; `+6 ms` for 27 Electron/browser bundle IDs |
| Transient paste (`Cmd+V`) | Snapshots all `NSPasteboardItem` UTIs/bytes, writes string + `org.nspasteboard.TransientType`, posts layout-aware `Cmd+V` (`UCKeyTranslate` over validated `UCKeyboardLayout`, fallback `KeyCode::ANSI_V`) | Sleeps `35 ms` settle before optional `Return`; restores snapshot after `200 ms` if `pb.changeCount()` is unchanged |

Fixed adaptive `CGEvent` per-character delays `(<=12 pending, 13..=28 pending, >28 pending)`:

| App class | Normal | Medium | Fast catch-up |
| :--- | :--- | :--- | :--- |
| Native macOS apps | `16 ms` | `10 ms` | `5 ms` |
| Electron / browsers (`+6 ms`) | `22 ms` | `16 ms` | `11 ms` |

Backspace delay (if any diff uses backspaces) is `8 ms` per backspace with a `5 ms` settle gap before replacement text.

## 5. Smart Leading Space Rules

At dictation start, `hud.rs` skips leading-space detection for terminals and IDEs (`is_terminal_or_ide`: 22 explicit bundle IDs plus `com.jetbrains.*`). Otherwise `inject::needs_leading_space()` queries `AXFocusedUIElement`, `AXSelectedTextRange`, and `AXValue`.

`should_prepend_leading_space(value, caret_utf16_pos)` returns `true` iff:
- `caret_utf16_pos > 0` and lands cleanly on a UTF-8 scalar boundary (never mid-surrogate, never out of bounds), and
- the immediately preceding `char` is **not** whitespace and **not** one of `( [ { " '`.

If `true` and the emitted text does not already start with whitespace, a single `' '` is prepended before typing/pasting. Any missing AX attribute fails silently to `false`.

## 6. Post-Processing, Dictionary & Spoken Commands

`PostProcessor` (`src/postprocess.rs`) compiles `dictionary.toml` once at startup:

1. **Pass 1 (`AhoCorasick`, `ascii_case_insensitive`, `LeftmostLongest`)**: Single scan over `[replacements]`, `fillers` (default `["um", "uh", "erm", "hmm"]`), and built-in spoken commands. Partial-word matches are rejected and advance by one Unicode scalar so inner valid words remain matchable.
   - When `remove_fillers = true`: removes listed fillers (respecting `-` and `'` as word-adjacent chars, except `"um"` when `language_code`'s primary subtag is `de` or `pt`), removes consecutive case-insensitive duplicate words (stutters) **only** for `en` and `en-*` (disabled when `language_code` is `None` or non-English; does not collapse across `,`, `;`, `:`, other non-space separators, or removed fillers; preserves `had`, `that`, `very`, `no`, `really`, `so`, `bye`), and preserves sentence-start capitalization for the following word unless the target app is a terminal or IDE.
   - Inline spacing cleanup collapses duplicate spaces and trims whitespace before `, . ? ! ; :`.
   - **Spoken commands** (always active even when `remove_fillers = false`):
     - `"new paragraph"` → `"\n\n"`
     - `"new line"` → `"\n"`
     - Strips preceding spaces, tabs, `,`, `;`, `:` and trailing spaces, tabs, `,`, `;`, `:`, `.`, `!`, `?` around the command.
   - **Newlines in chat apps**: `TypeWorker` emits `Shift+Return` (`CGEventFlagShift`) for `'\n'` in `CHAT_BUNDLE_IDS` (`com.tinyspeck.slackmacgap`, `com.apple.mobilesms`, `net.whatsapp.whatsapp`, `desktop.whatsapp`, `com.hnc.discord`, `ru.keepcoder.telegram`, `org.telegram.desktop`), and plain `Return` everywhere else.
2. **Tier 1 Romanization** (when `romanize_output = true` and input contains a supported script code point): see Section 7.
3. **Quote & Punctuation Cleanup**: Always removes unmatched curly and straight closing quotes (`’`/`”`/`'`/`"`, never word-internal apostrophes between alphanumerics) and collapses `.’.` / `.”.` / `.'.` / `.".` (and redundant `.` after `?.`/`!.`/`….`) to a single terminator. When `auto_punctuation = false`, also removes unprotected word/sentence-ending `,` and `.` across all apps while keeping `?`, `!`, decimals, thousands separators, filenames, URLs, ellipses, and punctuation emitted by `dictionary.toml` `[replacements]`.
4. **Pass 2 (`RegexSet` fast gate)**: Runs only matching `[[regex]]` rules in declaration order; unmatched utterances allocate nothing extra for regex replacement.
5. **Finalize (`finalize_transcript`)**: In chat apps (`CHAT_BUNDLE_IDS`), strips a single trailing `.` on single-sentence utterances (leaving `...`, `!`, `?`, and multi-sentence text ending with `. ` / `! ` / `? ` intact).

## 7. Tier 1 Romanization Matrix

Implemented in `src/romanize.rs` as zero-allocation-table rule-based transliteration.

| Script / Family | Unicode Block | Handling Highlights |
| :--- | :--- | :--- |
| Devanagari (Hindi, Marathi) | `U+0900..=U+097F` | Vocalic `r` → `ri`/`ree`, nukta consonants, word-final schwa deletion, Hindi nasalized `n` after `e`/`ai`/`o`/`au` (`मैं` → `main`, `हैं` → `hain`) |
| Bengali / Assamese | `U+0980..=U+09FF` | Vocalic `r` → `ri`/`ree`, word-final schwa deletion, anusvara → `ng`, khanda ta → `t` |
| Gurmukhi (Punjabi) | `U+0A00..=U+0A7F` | Nukta consonants, word-final schwa deletion, tippi nasal, addak gemination |
| Gujarati | `U+0A80..=U+0AFF` | Vocalic `r` → `ru`/`roo`, word-final schwa deletion |
| Odia | `U+0B00..=U+0B7F` | Vocalic `r` → `ru`/`roo`, preserves inherent `a`, special consonants `d`/`dh`/`y`/`w` |
| Tamil | `U+0B80..=U+0BFF` | Dedicated mapper with pulli suppression and Tamil digits |
| Telugu | `U+0C00..=U+0C7F` | Vocalic `r` → `ru`/`roo`, preserves inherent `a`, anusvara → `m` before `ర`, `ల`, `వ`, `శ`, `ష`, `స`, `హ` (and labials/word-end), historic `ts`/`dz`, Telugu digits |
| Kannada | `U+0C80..=U+0CFF` | Vocalic `r` → `ru`/`roo`, preserves inherent `a` |
| Malayalam | `U+0D00..=U+0D7F` | Vocalic `r` → `ru`/`roo`, chillu `n`/`r`/`l`/`k` |
| Sinhala | `U+0D80..=U+0DFF` | Dedicated mapper with al-lakuna suppression and contextual anusvara |
| Cyrillic | `U+0400..=U+04FF` | Language-specific rules: `uk`/`be` `г` → `h`, `uk` `и` → `y`, `bg` `щ` → `sht` and `ъ` → `a` |
| Greek | `U+0370..=U+03FF` | Digraphs `ου` → `ou`, `αυ`/`ευ` → `av`/`af`/`ev`/`ef`, word-initial `μπ`/`ντ` → `b`/`d` |
| Georgian | `U+10A0..=U+10FF` | Direct letter mapping |
| Armenian | `U+0530..=U+058F` | Case-preserving; `ու` → `u` |
| Korean Hangul | `U+AC00..=U+D7AF` | Algorithmic Choseong/Jungseong/Jongseong decomposition |
| Japanese Kana | `U+3040..=U+30FF` | Hiragana & Katakana, digraphs, sokuon `っ`/`ッ` gemination, prolonged mark `ー` |
| Ethiopic / Amharic | `U+1200..=U+137F` | 7-order syllable matrix, Ethiopic punctuation, `qwa`/`kwa`/`gwa` |

**Pass-through (unchanged):** Latin, Arabic/Persian/Urdu/Sorani Kurdish, Hebrew, CJK Han/Kanji, Thai, Lao, Khmer, Burmese, emoji, and symbols.

## 8. Error & Focus-Loss Handling

- **No language pack installed**: Starting dictation opens the onboarding window instead of recording.
- **Missing Microphone device or stream error**: Logs `[hush-audio] ...` to `stderr` and resets `HotkeyStateMachine` to `Idle`.
- **Missing Accessibility permission**: Hotkey tap is not started; a `2.0 s` watcher polls `AXIsProcessTrusted()` and attaches the tap automatically once granted, then invalidates the timer.
- **Focus change during typing or paste**: Before every backspace, character, paste, and `Return` job, `TypeWorker` checks `frontmost_pid() == expected_pid`. On mismatch, it marks the session aborted, skips remaining keystrokes and `Return`, copies the full session transcript to the general pasteboard, and sends `UiEvent::FocusLost { session_id, copied: true }`. If focus changed *before* finalization completed, `hud.rs` cancels recording via `FinishSession { press_enter: false, reason: "focus_lost" }` and copies the resulting transcript to the clipboard.
- **`CGEvent` posting failure**: Falls back to `copy_to_clipboard` (`CopiedError`).
- **Invalid `dictionary.toml`**: Logs `[hush-postproc] failed to load ...` and falls back to `PostProcessor::default()` (default fillers + spoken commands).
- **Corrupt `config.toml`**: Falls back silently to `AppConfig::default()`.
- **Language pack download error**: Removes partial `.gz` and `.tmp` files and surfaces the error message inside the Language Manager status label.
