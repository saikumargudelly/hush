# Operations, Profiling & Troubleshooting

## 1. Diagnostic Logging (`HUSH_DIAG=1`)

Per-utterance diagnostic output from `src/diag.rs` (`UtteranceTrace`) and `[hush-timing]` in `src/asr.rs` is **silent by default** and enabled only when `HUSH_DIAG=1` is set in the environment (exact value `"1"`, cached once per process via `OnceLock<bool>`):

```text
[hush #1] start
[hush #1 +2410ms] vad_end reason=ptt_release
[hush #1 +2410ms] asr pass=1 final=false len=11 text="hello world"
[hush #1 +2620ms] asr pass=2 final=true len=12 text="Hello world."
[hush #1 +2620ms] postproc took=18us changed=false in="Hello world." out="Hello world."
[hush #1 +2620ms] typeworker_enqueue mode=cgevent final=true len=12 text="Hello world."
[hush-timing] session=1 src=manual vad_to_finish_ms=0.45 asr_final_ms=210.12 postproc_us=18 total_ms=210.65
```

> **Note:** When `HUSH_DIAG=1` is active, trace lines include transcript text (`text=`, `in=`, `out=`). Do not commit or share raw `hush.log` files. Subsystem errors (`[hush-audio]`, `[hush-asr]`, `[hush-hotkey]`, `[hush-login]`, `[hush-postproc]`) always print to `stderr`.

To capture logs during a session:

```bash
HUSH_DIAG=1 MallocLargeCache=0 ./dist/Hush.app/Contents/MacOS/hush 2>&1 | tee ~/Library/Logs/hush.log
```

## 2. `MallocLargeCache=0` Behavior

macOS `libmalloc` normally retains freed large allocations (such as ~39 MB temporary buffers during model deserialization) in a per-process cache, inflating `phys_footprint`. Hush disables this with `MallocLargeCache=0`, but how it takes effect depends on launch method:

| Launch Method | Reads `Info.plist` `LSEnvironment`? | `MallocLargeCache=0` Active? |
| :--- | :--- | :--- |
| `open /Applications/Hush.app` or Finder | Yes (LaunchServices) | Yes |
| `MallocLargeCache=0 ./dist/Hush.app/Contents/MacOS/hush` | No (direct exec) | Yes (manual env) |
| `./dist/Hush.app/Contents/MacOS/hush` (no prefix) | No (direct exec) | **No** |
| LaunchAgent plist (`~/Library/LaunchAgents/com.saikumargudelly.hush.plist`) | No (`launchd` direct exec) | Yes (`EnvironmentVariables`) |

At startup, Hush checks any existing LaunchAgent plist and atomically rewrites it (preserving its `ProgramArguments` path) if `EnvironmentVariables.MallocLargeCache = "0"` is missing or set to another value.

## 3. Memory & CPU Profiling Commands

Find the running PID first:

```bash
PID=$(pgrep -x hush)
ps -o pid,rss,%cpu,etime,command -p "$PID"
```

### Footprint & Virtual Memory Regions

```bash
footprint "$PID"
vmmap -summary "$PID"
```

Expected idle profile on Apple M2 with one pack loaded and `MallocLargeCache=0`:
- `%CPU`: `0.0`
- `phys_footprint`: `~68–71 MB` (`~68 MB` live / `~69 MB` peak, `~70.6 MB` cold-idle controlled probe)
- `Malloc Large`: absent or minimal (if tens of MB remain pinned in `Malloc Large`, confirm `MallocLargeCache=0` was set for that launch)

### Leak Check

```bash
# Briefly suspends the process while scanning allocations
leaks "$PID"
```

Controlled probe result: `0 leaks`.

## 4. TCC Permissions & Code-Signing Troubleshooting

Hush relies on two macOS TCC grants keyed to `com.saikumargudelly.hush`:
- **Accessibility** (required for `CGEventTap`, caret tracking, smart leading space, and synthetic typing/paste)
- **Microphone** (required for `cpal` CoreAudio input)

### Avoiding Re-Prompts Across Rebuilds

Ad-hoc signing (`codesign --sign -`) changes the binary CDHash every build, causing macOS to treat each rebuild as a new app. `./scripts/bundle.sh` automatically selects:
1. `$HUSH_SIGN_IDENTITY`, if set in the environment.
2. A local Keychain code-signing certificate named `"Hush Dev"`, if present.
3. Ad-hoc signing (`-`) as a fallback.

Create a self-signed `"Hush Dev"` certificate in Keychain Access (Certificate Assistant → Create a Certificate → Code Signing) so rebuilds retain TCC trust.

### Resetting Stale TCC Entries

If System Settings shows Hush enabled but `CGEventTap` fails (`[hush-hotkey] Failed to create CGEventTap`) or mic access stays denied:

```bash
tccutil reset Accessibility com.saikumargudelly.hush
tccutil reset Microphone com.saikumargudelly.hush
```

Then quit and relaunch `/Applications/Hush.app` and re-grant both permissions.

## 5. Common Issues

- **Launch at Login starts wrong path / fails after moving app**: Disable Launch at Login, move `Hush.app` to `/Applications/Hush.app`, relaunch from `/Applications/Hush.app`, and re-enable Launch at Login. Remove any stale plist with `rm ~/Library/LaunchAgents/com.saikumargudelly.hush.plist`.
- **Dictionary edits not taking effect**: `dictionary.toml` is compiled once at startup inside `hush-asr`. Quit and reopen Hush after editing.
- **Orange microphone dot stays on**: It clears immediately when `AudioCapture` is dropped on stop/cancel. If a session appears stuck, press `Esc` or quit Hush (`⌘Q`).
- **Text copied to clipboard instead of typed**: Focus changed mid-dictation or mid-typing (PID mismatch), or `CGEvent` posting failed. Check `hush.log` for focus-loss timing and verify Accessibility permission.
- **Large download interrupted**: Remove partial `.gz` / `.tmp` files under `~/Library/Application Support/Hush/models/` and retry via **Manage Languages…** or `hush --download <code>`.
- **CLI sanity check (no Accessibility required)**:
  ```bash
  ./dist/Hush.app/Contents/MacOS/hush --list-langs
  ./dist/Hush.app/Contents/MacOS/hush --cli-transcribe en 5
  ```
