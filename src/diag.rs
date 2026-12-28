use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static UTTERANCE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Lightweight zero-dependency per-utterance stderr tracer for stage latency and overlap diagnosis.
#[derive(Debug, Clone, Copy)]
pub struct UtteranceTrace {
    id: u64,
    t0: Instant,
}

impl UtteranceTrace {
    pub fn start() -> Self {
        let id = UTTERANCE_SEQ.fetch_add(1, Ordering::Relaxed);
        let t0 = Instant::now();
        eprintln!("[hush #{id}] start");
        Self { id, t0 }
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    fn elapsed_ms(&self) -> u128 {
        self.t0.elapsed().as_millis()
    }

    pub fn vad_end(&self, reason: &str) {
        eprintln!(
            "[hush #{} +{}ms] vad_end reason={reason}",
            self.id,
            self.elapsed_ms()
        );
    }

    pub fn asr_emit(&self, pass: u8, is_final: bool, text: &str) {
        eprintln!(
            "[hush #{} +{}ms] asr pass={pass} final={is_final} len={} text={text:?}",
            self.id,
            self.elapsed_ms(),
            text.len()
        );
    }

    pub fn postproc(&self, raw: &str, out: &str, elapsed_us: u128) {
        eprintln!(
            "[hush #{} +{}ms] postproc took={elapsed_us}us changed={} in={raw:?} out={out:?}",
            self.id,
            self.elapsed_ms(),
            raw != out
        );
    }

    pub fn typeworker_enqueue(&self, mode: &str, is_final: bool, text: &str) {
        eprintln!(
            "[hush #{} +{}ms] typeworker_enqueue mode={mode} final={is_final} len={} text={text:?}",
            self.id,
            self.elapsed_ms(),
            text.len()
        );
    }
}
