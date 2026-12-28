# Contributing to Hush

Keep changes small, idiomatic, and directly grounded in the code. Avoid speculative abstractions or unnecessary dependencies—binary size and idle memory are explicit constraints.

## Prerequisites

- macOS 13.0+ on Apple Silicon (arm64)
- Rust toolchain supporting edition `2024` (tested with `rustc 1.98.1`)
- Xcode Command Line Tools (`codesign`, macOS SDK frameworks)

## Setup & Build

```bash
# Run the app from source in release mode
cargo run --release

# Build and package dist/Hush.app (opt-level=3, thin LTO, codegen-units=1, stripped)
./scripts/bundle.sh
```

`scripts/bundle.sh` signs with `HUSH_SIGN_IDENTITY` if set, otherwise looks for a local `"Hush Dev"` code-signing certificate, and otherwise falls back to ad-hoc signing (`-`).

## Verification

Before opening a PR, run the full check suite:

```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

All 37 unit tests run without a microphone, Accessibility permission, or downloaded models.

If your change touches memory allocation, model loading, timers, or AppKit views, also verify idle CPU and `phys_footprint` on the release bundle (see [docs/OPERATIONS.md](docs/OPERATIONS.md)).

## Code Guidelines

- Never weaken compiler or lint checks (`#[allow(...)]`, ignored tests).
- Never hold a CoreAudio stream or repeating `NSTimer` open while idle.
- Wrap background-thread Objective-C / AppKit calls (`NSWorkspace`, `NSPasteboard`, GCD main-queue trampolines) in `objc2::rc::autoreleasepool`.
- Keep new dependencies minimal; check `dist/Hush.app` size before and after adding a crate.
- Always pass a single explicit language code to `tinyasr` (`Session::new` / `Transcription::new`).
- Keep documentation in `README.md` and `docs/` synchronized with any change to config keys, env vars, defaults, or module boundaries.

## Pull Requests

1. Explain the problem and the minimal change that solves it.
2. Include the output of `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`.
3. For behavioral changes affecting hotkey timing, VAD, typing injection, or post-processing, add a targeted unit test in the corresponding module (`HotkeyStateMachine`, `SilenceTracker`, `FakeBackend`, `PostProcessor`, or `romanize`).
4. Note any manual verification performed against real target apps (e.g., Notes, Slack, VS Code, Terminal).
