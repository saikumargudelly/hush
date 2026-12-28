use std::ffi::OsStr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static UTTERANCE_SEQ: AtomicU64 = AtomicU64::new(1);
static DIAG_ENABLED: OnceLock<bool> = OnceLock::new();

fn is_enabled_value(val: Option<&OsStr>) -> bool {
    val.is_some_and(|v| v == "1")
}

/// Returns `true` when `HUSH_DIAG=1` is set in the process environment.
pub fn enabled() -> bool {
    *DIAG_ENABLED.get_or_init(|| is_enabled_value(std::env::var_os("HUSH_DIAG").as_deref()))
}

/// Lightweight zero-dependency per-utterance stderr tracer gated behind `HUSH_DIAG=1`.
#[derive(Debug, Clone, Copy)]
pub struct UtteranceTrace {
    id: u64,
    t0: Instant,
}

impl UtteranceTrace {
    pub fn start() -> Self {
        let id = UTTERANCE_SEQ.fetch_add(1, Ordering::Relaxed);
        let t0 = Instant::now();
        if enabled() {
            eprintln!("[hush #{id}] start");
        }
        Self { id, t0 }
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    fn elapsed_ms(&self) -> u128 {
        self.t0.elapsed().as_millis()
    }

    pub fn vad_end(&self, reason: &str) {
        if !enabled() {
            return;
        }
        eprintln!(
            "[hush #{} +{}ms] vad_end reason={reason}",
            self.id,
            self.elapsed_ms()
        );
    }

    pub fn asr_emit(&self, pass: u8, is_final: bool, text: &str) {
        if !enabled() {
            return;
        }
        eprintln!(
            "[hush #{} +{}ms] asr pass={pass} final={is_final} len={} text={text:?}",
            self.id,
            self.elapsed_ms(),
            text.len()
        );
    }

    pub fn postproc(&self, raw: &str, out: &str, elapsed_us: u128) {
        if !enabled() {
            return;
        }
        eprintln!(
            "[hush #{} +{}ms] postproc took={elapsed_us}us changed={} in={raw:?} out={out:?}",
            self.id,
            self.elapsed_ms(),
            raw != out
        );
    }

    pub fn typeworker_enqueue(&self, mode: &str, is_final: bool, text: &str) {
        if !enabled() {
            return;
        }
        eprintln!(
            "[hush #{} +{}ms] typeworker_enqueue mode={mode} final={is_final} len={} text={text:?}",
            self.id,
            self.elapsed_ms(),
            text.len()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diag_env_gate_requires_exact_one() {
        assert!(!is_enabled_value(None));
        assert!(!is_enabled_value(Some(OsStr::new(""))));
        assert!(!is_enabled_value(Some(OsStr::new("0"))));
        assert!(!is_enabled_value(Some(OsStr::new("true"))));
        assert!(is_enabled_value(Some(OsStr::new("1"))));
    }
}
