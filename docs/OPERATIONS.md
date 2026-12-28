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
- **Accessibility** *(macOS < 27.3)* / **System & App Protection Override** *(macOS 27.3+)* — required for `CGEventTap`, caret tracking, `AXValue` smart leading space, Unicode `CGEvent` typing, and `Cmd+V` paste fallback.
  - On **macOS 27.3+**: open **System Settings → Privacy & Security → System & App Protection Override**, click **`+`** to add `/Applications/Hush.app`, and choose **Override System Protections**. Optionally click **`ⓘ`** next to Hush and turn **Live Activity** off to shrink the menu-bar banner.
- **Microphone** — required for `cpal` CoreAudio input.

### First-Launch Gatekeeper Step (Self-Signed Releases)

Downloaded release bundles are signed with the self-signed `"Hush Release"` certificate. On first launch, allow Hush via **System Settings → Privacy & Security → Open Anyway**, or run:

```bash
xattr -rd com.apple.quarantine /Applications/Hush.app
```

### Avoiding Re-Prompts Across Rebuilds

Ad-hoc signing (`codesign --sign -`) changes the binary CDHash every build, causing macOS to treat each rebuild as a new app. `./scripts/bundle.sh` uses:
1. `$HUSH_SIGN_IDENTITY`, if set in the environment.
2. When `HUSH_REQUIRE_SIGNED=1` is **not** set: first valid `Apple Development:` identity, then `"Hush Dev"`, then ad-hoc `-`.
3. When `HUSH_REQUIRE_SIGNED=1` **is** set (default for `./scripts/dmg.sh` and CI): fails immediately if `HUSH_SIGN_IDENTITY` is empty or `-`, verifies with `codesign --verify --deep --strict --verbose=2`, rejects `Signature=adhoc`, and asserts exact `Authority=$HUSH_SIGN_IDENTITY`.

For local builds that replace an installed release app, sign with the same self-signed **`"Hush Release"`** certificate:

```bash
HUSH_REQUIRE_SIGNED=1 HUSH_SIGN_IDENTITY="Hush Release" ./scripts/dmg.sh
```

Note: Do not rely on `security find-identity -v -p codesigning` to detect `"Hush Release"`, because untrusted self-signed certificates are omitted by `-v`.

### Release Pipeline & GitHub Actions Secrets

[`.github/workflows/release.yml`](../.github/workflows/release.yml) runs on `macos-15`:
- **`workflow_dispatch`**: runs `fmt`, `clippy`, `test`, imports the `"Hush Release"` `.p12` into a temporary keychain, runs `./scripts/dmg.sh`, and uploads workflow artifacts only (**never** publishes a release).
- **`push` of `v*` tag**: validates that the tag matches `Cargo.toml`'s `version`, runs the same build/sign/verify/package pipeline, and publishes `Hush-macos-aarch64.dmg`, `Hush-macos-aarch64.zip`, and both `.sha256` checksum files to GitHub Releases.

Required repository secrets:
- `HUSH_SIGN_CERT_P12_BASE64` — base64-encoded `.p12` containing the `"Hush Release"` certificate and private key.
- `HUSH_SIGN_CERT_PASSWORD` — password protecting that `.p12`.
- `HUSH_SIGN_IDENTITY` — `"Hush Release"`.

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
