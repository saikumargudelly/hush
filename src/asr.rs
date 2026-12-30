use std::fs;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};

use std::time::Instant;

use tinyasr::{
    DEFAULT_BEAM, Event, Files, Models, Options, SAMPLE_RATE, Session, Transcription, Vad,
    VadState, Word,
};

use crate::diag::UtteranceTrace;
use crate::models_manifest::{VAD_LOCAL_FILE, find_language, is_language_installed_in, models_dir};
use crate::postprocess::{
    NewlinePolicy, PostProcessOptions, PostProcessor, apply_newline_policy, dictionary_path,
    finalize_transcript, newline_policy, raw_ended_sentence,
};

/// RMS energy threshold for trailing-silence trimming (~-40 dBFS).
pub const SILENCE_RMS_THRESHOLD: f32 = 0.01;
/// Audio window size for trailing-silence detection (40 ms at 16 kHz, matching tinyasr frames).
pub const SILENCE_WINDOW_SAMPLES: usize = 640;
/// Short tail cushion preserved after the last voiced window (120 ms) to avoid clipping soft releases.
pub const TRAILING_PAD_SAMPLES: usize = 1920;

/// Silero VAD hysteresis thresholds matching `tinyasr`'s defaults (`vad_on` / `vad_off`).
pub const VAD_ON_THRESHOLD: f32 = 0.5;
pub const VAD_OFF_THRESHOLD: f32 = 0.35;
/// Silero VAD 16 kHz chunk size (32 ms; matches `tinyasr::vad::CHUNK`).
pub const VAD_CHUNK_SAMPLES: usize = 512;
/// Minimum voiced duration (samples at 16 kHz) before silence auto-stop arms (320 ms).
pub const MIN_SPEECH_SAMPLES: usize = SAMPLE_RATE as usize * 320 / 1000;
/// Trailing silence duration (samples at 16 kHz) that stops hands-free dictation and presses Enter (2.2 s).
pub const AUTO_STOP_SILENCE_SAMPLES: usize = SAMPLE_RATE as usize * 2200 / 1000;
/// Hard cap on utterance duration per session (120 s at 16 kHz).
pub const MAX_UTTERANCE_SECS: usize = 120;
pub const MAX_UTTERANCE_SAMPLES: usize = SAMPLE_RATE as usize * MAX_UTTERANCE_SECS;
/// Beam width for live sessions (selected by 91-clip realtime bench: -1.51 pt WER, +31.84 ms p95 vs beam 2).
const LIVE_BEAM: usize = 4;
/// Beam width for offline CLI transcription (`--cli-transcribe`).
pub const FINAL_BEAM: usize = DEFAULT_BEAM;

/// Sample-accurate Silero VAD silence detector used to auto-stop hands-free dictation and submit with Enter.
#[derive(Debug, Default)]
pub struct SilenceTracker {
    pending: Vec<f32>,
    in_speech: bool,
    voiced_samples: usize,
    silent_samples: usize,
    triggered: bool,
}

impl SilenceTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reset silence accumulation whenever ASR actively emits new text (protects soft-spoken voices).
    pub fn note_activity(&mut self) {
        self.voiced_samples = self.voiced_samples.max(MIN_SPEECH_SAMPLES);
        self.silent_samples = 0;
    }

    /// Feed a chunk of 16 kHz `f32` audio through `tinyasr`'s Silero VAD in 512-sample (32 ms)
    /// frames; returns `true` once when post-speech silence reaches `AUTO_STOP_SILENCE_SAMPLES`.
    pub fn observe(&mut self, samples: &[f32], vad: &Vad, state: &mut VadState) -> bool {
        if self.triggered || samples.is_empty() {
            return false;
        }
        self.pending.extend_from_slice(samples);
        let mut offset = 0usize;
        while self.pending.len() - offset >= VAD_CHUNK_SAMPLES {
            let prob = vad.chunk(state, &self.pending[offset..offset + VAD_CHUNK_SAMPLES]);
            offset += VAD_CHUNK_SAMPLES;
            if self.observe_probability(VAD_CHUNK_SAMPLES, prob) {
                self.pending.drain(..offset);
                return true;
            }
        }
        if offset > 0 {
            self.pending.drain(..offset);
        }
        false
    }

    /// Advance the silence state machine from a Silero VAD speech probability using hysteresis.
    pub fn observe_probability(&mut self, sample_count: usize, speech_prob: f32) -> bool {
        let voiced =
            speech_prob > VAD_ON_THRESHOLD || (self.in_speech && speech_prob > VAD_OFF_THRESHOLD);
        self.in_speech = voiced;
        self.observe_voiced(sample_count, voiced)
    }

    fn observe_voiced(&mut self, sample_count: usize, voiced: bool) -> bool {
        if self.triggered || sample_count == 0 {
            return false;
        }
        if voiced {
            self.voiced_samples = self.voiced_samples.saturating_add(sample_count);
            self.silent_samples = 0;
            false
        } else if self.voiced_samples >= MIN_SPEECH_SAMPLES {
            self.silent_samples = self.silent_samples.saturating_add(sample_count);
            if self.silent_samples >= AUTO_STOP_SILENCE_SAMPLES {
                self.triggered = true;
                return true;
            }
            false
        } else {
            false
        }
    }
}

#[derive(Debug, Clone)]
pub enum AsrCommand {
    /// Load (or switch to) the single active language pack and language code.
    LoadLanguage { code: String },
    /// Unload the currently loaded model pack from RAM.
    Unload,
    /// Begin a new live streaming dictation session.
    StartSession {
        session_id: u64,
        postprocess: PostProcessOptions,
        trace: UtteranceTrace,
    },
    /// Feed 16 kHz mono signed 16-bit PCM samples for the active session.
    PushPcmI16 { session_id: u64, samples: Vec<i16> },
    /// End the active session and emit any remaining finalized text.
    FinishSession {
        session_id: u64,
        press_enter: bool,
        reason: &'static str,
    },
    /// Abort the active session immediately without typing remaining text.
    CancelSession { session_id: u64 },
    /// Shut down the worker thread cleanly.
    Shutdown,
}

#[derive(Debug, Clone)]
pub enum AsrEvent {
    LanguageReady {
        code: String,
        pack_file: String,
    },
    LanguageError {
        code: String,
        message: String,
    },
    /// Non-blocking status update from startup load or `dictionary.toml` hot reload.
    DictionaryStatus {
        error: Option<String>,
    },
    /// Incremental live typing diff (send `backspaces` then type `append`).
    ApplyDiff {
        session_id: u64,
        backspaces: usize,
        append: String,
        /// True when the leading non-whitespace token came from a replacement.
        leading_is_replacement: bool,
    },
    /// Fired once when silence exceeds `AUTO_STOP_SILENCE_SAMPLES` after speech.
    SilenceAutoStop {
        session_id: u64,
    },
    /// Fired once when session audio hits `MAX_UTTERANCE_SAMPLES`; never presses Return.
    MaxLengthStop {
        session_id: u64,
    },
    Final {
        session_id: u64,
        /// Final diff backspaces to reconcile the open text on screen.
        backspaces: usize,
        /// Final diff text to append after backspaces.
        append: String,
        /// Full post-processed transcript for this dictation session.
        full_text: String,
        /// True when `FinishSession` came from silence auto-stop and should press Enter (never true for `max_length`).
        press_enter: bool,
        /// True if any text was emitted during the session (so Enter never fires on empty speech).
        had_text: bool,
        /// Sentence-end state computed from raw ASR text before post-processing stripped punctuation.
        raw_ended_sentence: bool,
        /// True when the leading non-whitespace token came from a dictionary/vocab/regex replacement.
        leading_is_replacement: bool,
    },
    Cancelled {
        session_id: u64,
        /// Uncommitted partial characters currently on screen to remove cleanly on Esc.
        backspaces_to_clear: usize,
    },
}

struct LoadedModel {
    pack_file: &'static str,
    models: Models,
}

struct ActiveSession {
    id: u64,
    session: Session<'static>,
    vad_state: VadState,
    silence: SilenceTracker,
    postprocess: PostProcessOptions,
    /// Total 16 kHz mono samples accepted in this session (enforces `MAX_UTTERANCE_SAMPLES`).
    total_samples: usize,
    /// True once `total_samples` reached `MAX_UTTERANCE_SAMPLES` and auto-finish was emitted.
    cap_triggered: bool,
    /// Accumulated committed transcript text (replaced in full on `Event::Replace`).
    committed_raw: String,
    /// True when a streaming commit ended with a newline under `ReplaceWithSpace`, so the next
    /// non-empty commit gets a single separating space even if `Word::join` is true.
    pending_nl_sep: bool,
    /// Latest normalized partial text seen from `tinyasr`, used to refresh silence activity tracking.
    last_partial_raw: String,
    /// Timestamp when Silero VAD triggered end-of-turn (if stopped automatically).
    vad_end: Option<Instant>,
    /// Per-utterance diagnostic tracer.
    trace: UtteranceTrace,
}

/// Handle to the dedicated ASR worker thread.
///
/// Only a single `.tzf` language pack is ever kept warm in RAM (~45–55 MB settled RSS).
pub struct AsrWorker {
    cmd_tx: Sender<AsrCommand>,
    join: Option<JoinHandle<()>>,
}

impl AsrWorker {
    pub fn spawn(on_event: impl Fn(AsrEvent) + Send + 'static) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let join = thread::Builder::new()
            .name("hush-asr".into())
            .spawn(move || worker_loop(cmd_rx, on_event))
            .expect("failed to spawn ASR worker thread");
        Self {
            cmd_tx,
            join: Some(join),
        }
    }

    pub fn send(&self, cmd: AsrCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn sender(&self) -> Sender<AsrCommand> {
        self.cmd_tx.clone()
    }

    pub fn shutdown(mut self) {
        let _ = self.cmd_tx.send(AsrCommand::Shutdown);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AsrWorker {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(AsrCommand::Shutdown);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

fn worker_loop(cmd_rx: Receiver<AsrCommand>, on_event: impl Fn(AsrEvent)) {
    let dir = models_dir();
    let (mut postproc, init_err) = PostProcessor::load_with_status(dictionary_path());
    if let Some(message) = init_err {
        eprintln!("[hush-postproc] {message}");
        on_event(AsrEvent::DictionaryStatus {
            error: Some(message),
        });
    }
    let mut loaded: Option<Box<LoadedModel>> = None;
    let mut vad: Option<Vad> = None;
    let mut active_lang: Option<String> = None;

    // We never let `active_session` outlive the `loaded` box; whenever `loaded` is
    // replaced or dropped, we always drop `active_session` first.
    let mut active_session: Option<ActiveSession> = None;

    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            AsrCommand::LoadLanguage { code } => {
                // Cancel any active session before swapping language/model.
                active_session = None;
                let Some(entry) = find_language(&code) else {
                    on_event(AsrEvent::LanguageError {
                        code,
                        message: "Unknown language code.".into(),
                    });
                    continue;
                };
                if !is_language_installed_in(&dir, entry.code) {
                    on_event(AsrEvent::LanguageError {
                        code: entry.code.to_string(),
                        message: format!("Language pack {} is not installed.", entry.local_file),
                    });
                    continue;
                }

                // Reuse the warm model if the new language lives inside the same .tzf pack.
                let same_pack = loaded
                    .as_ref()
                    .is_some_and(|m| m.pack_file == entry.local_file);
                if !same_pack {
                    // Explicitly drop the previous pack first so peak RAM stays minimal.
                    drop(loaded.take());
                    match load_pack_from_dir(&dir, entry.local_file) {
                        Ok(models) => {
                            loaded = Some(Box::new(LoadedModel {
                                pack_file: entry.local_file,
                                models,
                            }));
                        }
                        Err(message) => {
                            active_lang = None;
                            on_event(AsrEvent::LanguageError {
                                code: entry.code.to_string(),
                                message,
                            });
                            continue;
                        }
                    }
                }
                if vad.is_none() {
                    match load_vad_from_dir(&dir) {
                        Ok(v) => vad = Some(v),
                        Err(message) => {
                            drop(loaded.take());
                            active_lang = None;
                            on_event(AsrEvent::LanguageError {
                                code: entry.code.to_string(),
                                message,
                            });
                            continue;
                        }
                    }
                }
                active_lang = Some(entry.code.to_string());
                on_event(AsrEvent::LanguageReady {
                    code: entry.code.to_string(),
                    pack_file: entry.local_file.to_string(),
                });
            }

            AsrCommand::Unload => {
                active_session = None;
                drop(loaded.take());
                drop(vad.take());
                active_lang = None;
                release_unused_heap_pages();
            }

            AsrCommand::StartSession {
                session_id,
                postprocess,
                trace,
            } => {
                active_session = None;
                match postproc.reload_if_changed() {
                    Ok(true) => on_event(AsrEvent::DictionaryStatus { error: None }),
                    Ok(false) => {}
                    Err(message) => {
                        eprintln!("[hush-postproc] {message}");
                        on_event(AsrEvent::DictionaryStatus {
                            error: Some(message),
                        });
                    }
                }
                let (Some(model_box), Some(lang)) = (loaded.as_ref(), active_lang.as_deref())
                else {
                    on_event(AsrEvent::Final {
                        session_id,
                        backspaces: 0,
                        append: String::new(),
                        full_text: String::new(),
                        press_enter: false,
                        had_text: false,
                        raw_ended_sentence: false,
                        leading_is_replacement: false,
                    });
                    continue;
                };
                if lang.is_empty() {
                    on_event(AsrEvent::Final {
                        session_id,
                        backspaces: 0,
                        append: String::new(),
                        full_text: String::new(),
                        press_enter: false,
                        had_text: false,
                        raw_ended_sentence: false,
                        leading_is_replacement: false,
                    });
                    continue;
                }
                // SAFETY: `active_session` is always dropped before `loaded` is dropped
                // or mutated (in `LoadLanguage`, `Unload`, `FinishSession`, `CancelSession`,
                // `Shutdown`, and at function exit before `loaded` goes out of scope).
                let models_ref: &'static Models = unsafe { &*(&model_box.models as *const Models) };
                let single_lang = [lang];
                let opts = Options {
                    start_lang: lang.to_string(),
                    beam: LIVE_BEAM,
                    ..Options::default()
                };
                let session = Session::new(models_ref, &single_lang, opts);
                active_session = Some(ActiveSession {
                    id: session_id,
                    session,
                    vad_state: VadState::new(),
                    silence: SilenceTracker::new(),
                    postprocess,
                    total_samples: 0,
                    cap_triggered: false,
                    committed_raw: String::new(),
                    pending_nl_sep: false,
                    last_partial_raw: String::new(),
                    vad_end: None,
                    trace,
                });
            }

            AsrCommand::PushPcmI16 {
                session_id,
                samples,
            } => {
                let Some(sess) = active_session.as_mut().filter(|s| s.id == session_id) else {
                    continue;
                };
                if samples.is_empty() || sess.cap_triggered {
                    continue;
                }
                let f32_chunk: Vec<f32> = samples.iter().map(|&s| s as f32 / 32_768.0).collect();
                let (accepted_len, hit_cap) = consume_capped_samples(
                    &mut sess.total_samples,
                    &mut sess.cap_triggered,
                    f32_chunk.len(),
                    MAX_UTTERANCE_SAMPLES,
                );
                let accepted = &f32_chunk[..accepted_len];

                let events = sess.session.push(accepted);
                let nl_policy = newline_policy(sess.postprocess.bundle_id.as_deref());

                for event in events {
                    match event {
                        Event::Commit(words) => {
                            let raw = apply_newline_policy(&join_words(&words), nl_policy);
                            sess.trace.asr_emit(1, false, &raw);
                            if !raw.is_empty() {
                                sess.silence.note_activity();
                            }
                            apply_commit_text_with_policy(
                                &mut sess.committed_raw,
                                &mut sess.pending_nl_sep,
                                &words,
                                false,
                                nl_policy,
                            );
                            sess.last_partial_raw.clear();
                        }
                        Event::Replace(words) => {
                            let raw = apply_newline_policy(&join_words(&words), nl_policy);
                            sess.trace.asr_emit(1, false, &raw);
                            if !raw.is_empty() {
                                sess.silence.note_activity();
                            }
                            apply_commit_text_with_policy(
                                &mut sess.committed_raw,
                                &mut sess.pending_nl_sep,
                                &words,
                                true,
                                nl_policy,
                            );
                            sess.last_partial_raw.clear();
                        }
                        Event::Partial { open, tail } => {
                            let mut partial_words = Vec::with_capacity(open.len() + tail.len());
                            partial_words.extend_from_slice(&open);
                            partial_words.extend_from_slice(&tail);
                            let partial_raw = join_words(&partial_words);
                            sess.trace.asr_emit(1, false, &partial_raw);
                            note_partial_activity(
                                &partial_raw,
                                &mut sess.last_partial_raw,
                                &mut sess.silence,
                            );
                        }
                        Event::Language(_) | Event::Eou { .. } => {}
                    }
                }

                let vad_triggered = !hit_cap
                    && vad
                        .as_ref()
                        .is_some_and(|m| sess.silence.observe(accepted, m, &mut sess.vad_state));
                if let Some((ev, reason)) =
                    resolve_auto_stop_event(session_id, hit_cap, vad_triggered)
                {
                    sess.vad_end = Some(Instant::now());
                    sess.trace.vad_end(reason);
                    on_event(ev);
                }
            }

            AsrCommand::FinishSession {
                session_id,
                press_enter,
                reason,
            } => {
                let press_enter = press_enter && reason != "max_length";
                let Some(mut sess) = active_session.take().filter(|s| s.id == session_id) else {
                    continue;
                };
                let finish_started = Instant::now();
                let (vad_end, vad_src) = match sess.vad_end {
                    Some(t) => (t, "vad"),
                    None => {
                        sess.trace.vad_end(reason);
                        (finish_started, "manual")
                    }
                };
                let finish_events = sess.session.finish();
                let nl_policy = newline_policy(sess.postprocess.bundle_id.as_deref());
                apply_final_events_with_policy(
                    &mut sess.committed_raw,
                    &mut sess.pending_nl_sep,
                    &finish_events,
                    nl_policy,
                );
                let asr_final = Instant::now();
                let raw_final = std::mem::take(&mut sess.committed_raw);
                let ended_sentence = raw_ended_sentence(&raw_final);
                sess.trace.asr_emit(1, true, &raw_final);
                let pp_t0 = Instant::now();
                let processed_meta = postproc.process_with_meta(&raw_final, &sess.postprocess);
                let processed = processed_meta.text;
                let leading_is_replacement = processed_meta.leading_is_replacement;
                sess.trace
                    .postproc(&raw_final, &processed, pp_t0.elapsed().as_micros());
                let full_text = finalize_transcript(&processed, &sess.postprocess);
                let postproc_done = Instant::now();
                if crate::diag::enabled() {
                    eprintln!(
                        "[hush-timing] session={} src={} vad_to_finish_ms={:.2} asr_final_ms={:.2} postproc_us={} total_ms={:.2}",
                        session_id,
                        vad_src,
                        finish_started.duration_since(vad_end).as_secs_f64() * 1000.0,
                        asr_final.duration_since(finish_started).as_secs_f64() * 1000.0,
                        postproc_done.duration_since(asr_final).as_micros(),
                        postproc_done.duration_since(vad_end).as_secs_f64() * 1000.0,
                    );
                }
                let had_text = !full_text.trim().is_empty();
                let append = if had_text {
                    full_text.clone()
                } else {
                    String::new()
                };
                drop(sess.session);
                release_unused_heap_pages();

                on_event(AsrEvent::Final {
                    session_id,
                    backspaces: 0,
                    append,
                    full_text,
                    press_enter,
                    had_text,
                    raw_ended_sentence: ended_sentence,
                    leading_is_replacement,
                });
            }

            AsrCommand::CancelSession { session_id } => {
                if let Some(sess) = active_session.take().filter(|s| s.id == session_id) {
                    drop(sess.session);
                    release_unused_heap_pages();
                    on_event(AsrEvent::Cancelled {
                        session_id,
                        backspaces_to_clear: 0,
                    });
                }
            }

            AsrCommand::Shutdown => {
                active_session = None;
                break;
            }
        }
    }

    // Enforce drop order: session before model weights.
    drop(active_session);
    drop(loaded);
    drop(vad);
}

/// Load a single `.tzf` model pack and `silero_vad.onnx` from `dir`.
///
/// Files are read-only `mmap`'d for the duration of `Models::load` and unmapped
/// immediately after, avoiding ~39 MB of transient `Malloc Large` dirty pages.
pub fn load_pack_from_dir(dir: &Path, local_tzf: &str) -> Result<Models, String> {
    let asr_path = dir.join(local_tzf);
    let vad_path = dir.join(VAD_LOCAL_FILE);
    let asr_map = MappedFile::open(&asr_path)?;
    let vad_map = MappedFile::open(&vad_path)?;
    let mut models = Models::load(Files {
        asr: asr_map.as_slice(),
        vad: vad_map.as_slice(),
    })
    .map_err(|e| format!("load tinyasr model {local_tzf}: {e}"))?;
    drop(asr_map);
    drop(vad_map);
    let threads = recommended_perf_threads();
    models.set_threads(threads);
    release_unused_heap_pages();
    Ok(models)
}

/// Load a standalone Silero VAD instance from `silero_vad.onnx` so hands-free silence
/// tracking reads `tinyasr`'s built-in Silero VAD probabilities directly.
pub fn load_vad_from_dir(dir: &Path) -> Result<Vad, String> {
    let vad_path = dir.join(VAD_LOCAL_FILE);
    let vad_map = MappedFile::open(&vad_path)?;
    let vad = Vad::from_onnx(vad_map.as_slice()).map_err(|e| format!("load silero VAD: {e}"))?;
    drop(vad_map);
    release_unused_heap_pages();
    Ok(vad)
}

/// Read-only `mmap` wrapper so large `.tzf` weights never hit `malloc` during loading.
struct MappedFile {
    ptr: *mut std::ffi::c_void,
    len: usize,
}

impl MappedFile {
    fn open(path: &Path) -> Result<Self, String> {
        use std::os::unix::io::AsRawFd;
        let file = fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
        let len = file
            .metadata()
            .map_err(|e| format!("stat {}: {e}", path.display()))?
            .len() as usize;
        if len == 0 {
            return Err(format!("empty model file: {}", path.display()));
        }
        const PROT_READ: i32 = 1;
        const MAP_PRIVATE: i32 = 2;
        const MAP_FAILED: *mut std::ffi::c_void = !0usize as *mut std::ffi::c_void;
        unsafe extern "C" {
            fn mmap(
                addr: *mut std::ffi::c_void,
                len: usize,
                prot: i32,
                flags: i32,
                fd: i32,
                offset: i64,
            ) -> *mut std::ffi::c_void;
        }
        let ptr = unsafe {
            mmap(
                std::ptr::null_mut(),
                len,
                PROT_READ,
                MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == MAP_FAILED {
            return Err(format!(
                "mmap {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        Ok(Self { ptr, len })
    }

    fn as_slice(&self) -> &[u8] {
        // SAFETY: `ptr` is a valid read-only mapping of length `len` until `Drop`.
        unsafe { std::slice::from_raw_parts(self.ptr.cast::<u8>(), self.len) }
    }
}

impl Drop for MappedFile {
    fn drop(&mut self) {
        unsafe extern "C" {
            fn munmap(addr: *mut std::ffi::c_void, len: usize) -> i32;
        }
        unsafe {
            let _ = munmap(self.ptr, self.len);
        }
    }
}

/// Normalize a partial transcript for silence-activity comparison by stripping
/// trailing ellipses, punctuation, and whitespace so preview flicker does not reset `SilenceTracker`.
fn normalize_partial_for_activity(text: &str) -> String {
    text.trim_end_matches(|c: char| {
        c.is_whitespace()
            || c.is_ascii_punctuation()
            || matches!(c, '…' | '。' | '、' | '？' | '！')
    })
    .to_string()
}

fn note_partial_activity(
    partial_raw: &str,
    last_partial_norm: &mut String,
    silence: &mut SilenceTracker,
) {
    let norm = normalize_partial_for_activity(partial_raw);
    if !norm.is_empty() && norm != *last_partial_norm {
        silence.note_activity();
        *last_partial_norm = norm;
    }
}

/// Apply `Event::Commit` (append) or `Event::Replace` (overwrite entire transcript),
/// normalizing newlines per `policy` before live text is tracked or diffed.
/// `pending_nl_sep` carries a deferred single space across split-commit newline runs under
/// `ReplaceWithSpace` so `Word::join` chunks never fuse while trailing breaks stay clean.
fn apply_commit_text_with_policy(
    committed_raw: &mut String,
    pending_nl_sep: &mut bool,
    words: &[Word],
    replace: bool,
    policy: NewlinePolicy,
) {
    let raw = join_words(words);
    if replace {
        *committed_raw = apply_newline_policy(&raw, policy);
        *pending_nl_sep = false;
        return;
    }
    if raw.is_empty() {
        return;
    }
    let first_join = words
        .iter()
        .find(|w| !w.text.is_empty())
        .is_some_and(|w| w.join);
    if policy == NewlinePolicy::ReplaceWithSpace {
        let ends_with_nl = raw.ends_with(['\n', '\r']);
        let starts_with_nl = raw.starts_with(['\n', '\r']);
        let normalized = apply_newline_policy(&raw, policy);
        if normalized.is_empty() {
            if !committed_raw.is_empty() && (ends_with_nl || starts_with_nl) {
                *pending_nl_sep = true;
            }
            return;
        }
        let need_space = !committed_raw.is_empty()
            && !committed_raw.ends_with([' ', '\t'])
            && (*pending_nl_sep || !first_join || starts_with_nl);
        if need_space {
            committed_raw.push(' ');
        }
        committed_raw.push_str(&normalized);
        *pending_nl_sep = ends_with_nl;
        return;
    }
    if !committed_raw.is_empty() && !first_join {
        committed_raw.push(' ');
    }
    committed_raw.push_str(&raw);
}

fn apply_final_events_with_policy(
    committed_raw: &mut String,
    pending_nl_sep: &mut bool,
    events: &[Event],
    policy: NewlinePolicy,
) {
    for event in events {
        match event {
            Event::Commit(words) => {
                apply_commit_text_with_policy(committed_raw, pending_nl_sep, words, false, policy);
            }
            Event::Replace(words) => {
                apply_commit_text_with_policy(committed_raw, pending_nl_sep, words, true, policy);
            }
            Event::Partial { .. } | Event::Language(_) | Event::Eou { .. } => {}
        }
    }
}

#[cfg(test)]
fn apply_final_events(committed_raw: &mut String, events: &[Event]) {
    let mut pending = false;
    apply_final_events_with_policy(
        committed_raw,
        &mut pending,
        events,
        NewlinePolicy::PlainReturn,
    );
}

/// Count `chunk_len` samples against `max_samples`. Returns `(accepted_len, hit_cap)`,
/// where `hit_cap` is `true` only on the push that first reaches `max_samples`.
fn consume_capped_samples(
    total_samples: &mut usize,
    cap_triggered: &mut bool,
    chunk_len: usize,
    max_samples: usize,
) -> (usize, bool) {
    if *cap_triggered || chunk_len == 0 {
        return (0, false);
    }
    let remaining = max_samples.saturating_sub(*total_samples);
    let accepted = chunk_len.min(remaining);
    *total_samples = total_samples.saturating_add(accepted);
    if *total_samples >= max_samples {
        *cap_triggered = true;
        (accepted, true)
    } else {
        (accepted, false)
    }
}

fn resolve_auto_stop_event(
    session_id: u64,
    hit_cap: bool,
    vad_triggered: bool,
) -> Option<(AsrEvent, &'static str)> {
    if hit_cap {
        Some((AsrEvent::MaxLengthStop { session_id }, "max_length"))
    } else if vad_triggered {
        Some((AsrEvent::SilenceAutoStop { session_id }, "silence"))
    } else {
        None
    }
}

/// Hint macOS `libmalloc` to return freed scratch pages from model loading back to the OS.
fn release_unused_heap_pages() {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
        }
        unsafe {
            let _ = malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
        }
    }
}

/// Trim trailing silence using a lightweight RMS energy threshold, then run
/// `tinyasr`'s full-context pass using a single explicit language code.
pub fn transcribe_buffer_trimmed(models: &Models, pcm: &[f32], lang_code: &str) -> String {
    assert!(
        !lang_code.trim().is_empty() && !lang_code.contains(','),
        "tinyasr must always receive a single explicit language code"
    );
    let trimmed = trim_trailing_silence(
        pcm,
        SILENCE_RMS_THRESHOLD,
        SILENCE_WINDOW_SAMPLES,
        TRAILING_PAD_SAMPLES,
    );
    if trimmed.len() < SILENCE_WINDOW_SAMPLES * 2 {
        return String::new();
    }
    let single_lang = [lang_code];
    let mut all_words: Vec<Word> = Vec::new();
    for piece in Transcription::new(models, trimmed, &single_lang, FINAL_BEAM) {
        all_words.extend(piece);
    }
    join_words(&all_words).trim().to_string()
}

/// Trim trailing windows whose RMS energy is below `threshold`, keeping a short
/// `pad_samples` tail after the last active window. Returns an empty slice if the
/// entire buffer is below `threshold`.
pub fn trim_trailing_silence(
    samples: &[f32],
    threshold: f32,
    window_samples: usize,
    pad_samples: usize,
) -> &[f32] {
    if samples.is_empty() || window_samples == 0 {
        return &[];
    }
    let mut end = samples.len();
    while end > 0 {
        let start = end.saturating_sub(window_samples);
        let rms = compute_rms_f32(&samples[start..end]);
        if rms >= threshold {
            let padded_end = (end + pad_samples).min(samples.len());
            return &samples[..padded_end];
        }
        end = start;
    }
    &[]
}

pub fn compute_rms_f32(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f32 = samples.iter().map(|&s| s * s).sum();
    (sum_sq / samples.len() as f32).sqrt()
}

/// Join `tinyasr` words respecting `Word::join` (no leading space for CJK chars, Khmer syllables, etc.).
pub fn join_words(words: &[Word]) -> String {
    let mut out = String::new();
    for w in words {
        if w.text.is_empty() {
            continue;
        }
        if !out.is_empty() && !w.join {
            out.push(' ');
        }
        out.push_str(&w.text);
    }
    out
}

/// Format a newly committed word slice for incremental typing after prior chunks.
pub fn format_chunk_for_append(words: &[Word], emitted_any: bool) -> String {
    let body = join_words(words);
    if body.is_empty() {
        return String::new();
    }
    let first_join = words
        .iter()
        .find(|w| !w.text.is_empty())
        .is_some_and(|w| w.join);
    if emitted_any && !first_join {
        format!(" {body}")
    } else {
        body
    }
}

/// Format live `open` + `tail` words for incremental typing, stripping temporary `"..."`
/// pause-continuation markers that `tinyasr` emits only for preview.
pub fn format_partial_for_append(open: &[Word], tail: &[Word], emitted_any: bool) -> String {
    let mut combined = Vec::with_capacity(open.len() + tail.len());
    combined.extend_from_slice(open);
    combined.extend_from_slice(tail);
    let mut body = join_words(&combined);
    if let Some(stripped) = body.strip_suffix("...") {
        body = stripped.to_string();
    }
    if body.is_empty() {
        return String::new();
    }
    let first_join = combined
        .iter()
        .find(|w| !w.text.is_empty())
        .is_some_and(|w| w.join);
    if emitted_any && !first_join {
        format!(" {body}")
    } else {
        body
    }
}

/// Compute `(backspaces_needed, text_to_append)` to transform `current` into `desired`
/// using the longest common Unicode scalar (`char`) prefix.
pub fn compute_text_diff(current: &str, desired: &str) -> (usize, String) {
    let mut cur_chars = current.chars().peekable();
    let mut des_chars = desired.chars().peekable();
    let mut common_bytes = 0usize;
    while let (Some(&c1), Some(&c2)) = (cur_chars.peek(), des_chars.peek()) {
        if c1 == c2 {
            common_bytes += c1.len_utf8();
            cur_chars.next();
            des_chars.next();
        } else {
            break;
        }
    }
    let backspaces = cur_chars.count();
    let to_append = desired[common_bytes..].to_string();
    (backspaces, to_append)
}

/// Query Apple Silicon performance-core count (`hw.perflevel0.physicalcpu`), clamped to 1..=4.
fn recommended_perf_threads() -> usize {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn sysctlbyname(
                name: *const std::ffi::c_char,
                oldp: *mut std::ffi::c_void,
                oldlenp: *mut usize,
                newp: *const std::ffi::c_void,
                newlen: usize,
            ) -> i32;
        }
        let mut count: i32 = 0;
        let mut size = std::mem::size_of::<i32>();
        let rc = unsafe {
            sysctlbyname(
                c"hw.perflevel0.physicalcpu".as_ptr(),
                (&mut count as *mut i32).cast(),
                &mut size,
                std::ptr::null(),
                0,
            )
        };
        if rc == 0 && count > 0 {
            return (count as usize).clamp(1, 4);
        }
    }
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 4))
        .unwrap_or(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_trailing_silence_strips_quiet_tail() {
        let mut buf = vec![0.0f32; 640]; // leading silence
        buf.extend(std::iter::repeat_n(0.15f32, 640 * 3)); // speech
        buf.extend(std::iter::repeat_n(0.001f32, 640 * 10)); // trailing silence
        let trimmed = trim_trailing_silence(&buf, 0.01, 640, 1280);
        // Leading (640) + speech (1920) + pad (1280) = 3840
        assert_eq!(trimmed.len(), 640 * 4 + 1280);
    }

    #[test]
    fn trim_trailing_silence_returns_empty_for_all_silence() {
        let buf = vec![0.002f32; 640 * 5];
        assert!(trim_trailing_silence(&buf, 0.01, 640, 640).is_empty());
    }

    #[test]
    fn join_words_respects_join_flag() {
        let words = vec![
            Word {
                text: "Hello,".into(),
                start: 0.0,
                end: 0.3,
                join: false,
            },
            Word {
                text: "world!".into(),
                start: 0.3,
                end: 0.7,
                join: false,
            },
        ];
        assert_eq!(join_words(&words), "Hello, world!");

        let cjk = vec![
            Word {
                text: "你".into(),
                start: 0.0,
                end: 0.2,
                join: false,
            },
            Word {
                text: "好".into(),
                start: 0.2,
                end: 0.4,
                join: true,
            },
        ];
        assert_eq!(join_words(&cjk), "你好");
    }

    #[test]
    fn silence_tracker_requires_speech_then_triggers_once() {
        let mut tracker = SilenceTracker::new();
        let frame = VAD_CHUNK_SAMPLES; // 512 samples = 32 ms

        // Sub-threshold probabilities never arm or trigger (matches vad_on = 0.5).
        for _ in 0..80 {
            assert!(!tracker.observe_probability(frame, 0.45));
        }
        // 320 ms of speech (10 * 512 = 5120 samples) arms the tracker.
        for _ in 0..10 {
            assert!(!tracker.observe_probability(frame, 0.8));
        }
        // Hysteresis keeps speech active while prob > vad_off (0.35).
        for _ in 0..100 {
            assert!(!tracker.observe_probability(frame, 0.4));
        }
        // Drop to vad_off (0.35) exits speech; brief pause does not trigger.
        for _ in 0..12 {
            assert!(!tracker.observe_probability(frame, 0.35));
        }
        // Resuming speech resets silence counter.
        assert!(!tracker.observe_probability(frame, 0.7));
        for _ in 0..68 {
            assert!(!tracker.observe_probability(frame, 0.05)); // 2.176 s
        }
        // ASR activity resets silence even during quiet speech.
        tracker.note_activity();
        for _ in 0..68 {
            assert!(!tracker.observe_probability(frame, 0.05)); // 2.176 s
        }
        // Crossing 2.2 s (69 * 512 = 35_328 >= 35_200) triggers once.
        assert!(tracker.observe_probability(frame, 0.05));
        assert!(!tracker.observe_probability(frame, 0.05));
    }

    #[test]
    fn format_chunk_for_append_handles_spacing_and_join() {
        let w1 = vec![Word {
            text: "Hello.".into(),
            start: 0.0,
            end: 0.4,
            join: false,
        }];
        let w2 = vec![Word {
            text: "How".into(),
            start: 0.6,
            end: 0.8,
            join: false,
        }];
        let w_join = vec![Word {
            text: "好".into(),
            start: 0.9,
            end: 1.0,
            join: true,
        }];
        assert_eq!(format_chunk_for_append(&w1, false), "Hello.");
        assert_eq!(format_chunk_for_append(&w2, true), " How");
        assert_eq!(format_chunk_for_append(&w_join, true), "好");
    }

    #[test]
    fn compute_text_diff_replaces_only_changed_suffix() {
        assert_eq!(
            compute_text_diff("Hello wor", "Hello world!"),
            (0, "ld!".into())
        );
        assert_eq!(
            compute_text_diff("a bit lattens", "a bit latency"),
            (4, "ency".into())
        );
        assert_eq!(compute_text_diff("same", "same"), (0, "".into()));
    }

    #[test]
    fn beam_widths_match_two_pass_config() {
        assert_eq!(LIVE_BEAM, 4);
        assert_eq!(FINAL_BEAM, 4);
    }

    #[test]
    fn format_partial_strips_preview_ellipsis() {
        let open = vec![Word {
            text: "Hello...".into(),
            start: 0.0,
            end: 0.4,
            join: false,
        }];
        assert_eq!(format_partial_for_append(&open, &[], false), "Hello");
        assert_eq!(format_partial_for_append(&open, &[], true), " Hello");
    }

    #[test]
    fn sample_cap_stops_growth_and_triggers_once() {
        assert_eq!(MAX_UTTERANCE_SECS, 120);
        assert_eq!(MAX_UTTERANCE_SAMPLES, 1_920_000);

        let mut total_samples = 0usize;
        let mut triggered = false;
        let max = 100;

        assert_eq!(
            consume_capped_samples(&mut total_samples, &mut triggered, 60, max),
            (60, false)
        );
        assert_eq!(total_samples, 60);
        assert!(!triggered);

        assert_eq!(
            consume_capped_samples(&mut total_samples, &mut triggered, 80, max),
            (40, true)
        );
        assert_eq!(total_samples, max);
        assert!(triggered);

        // Subsequent pushes after hitting the cap neither advance the counter nor re-trigger finalize.
        assert_eq!(
            consume_capped_samples(&mut total_samples, &mut triggered, 50, max),
            (0, false)
        );
        assert_eq!(total_samples, max);
    }

    #[test]
    fn multiple_commit_events_concatenate_across_push_and_finish() {
        let mut committed_raw = String::new();
        let word = |text: &str, join: bool| Word {
            text: text.into(),
            start: 0.0,
            end: 0.1,
            join,
        };

        // Simulated push() commits followed by finish() commits.
        apply_final_events(
            &mut committed_raw,
            &[
                Event::Commit(vec![word("hello", false), word("world", false)]),
                Event::Commit(vec![word("!", true)]),
            ],
        );
        apply_final_events(
            &mut committed_raw,
            &[
                Event::Commit(vec![word("next", false)]),
                Event::Commit(vec![word("sentence", false)]),
            ],
        );

        assert_eq!(committed_raw, "hello world! next sentence");
    }

    #[test]
    fn replace_during_finish_replaces_all_prior_committed_text() {
        let mut committed_raw = String::new();
        let word = |text: &str, join: bool| Word {
            text: text.into(),
            start: 0.0,
            end: 0.1,
            join,
        };

        apply_final_events(
            &mut committed_raw,
            &[
                Event::Commit(vec![word("draft", false), word("one", false)]),
                Event::Commit(vec![word("draft", false), word("two", false)]),
            ],
        );
        assert_eq!(committed_raw, "draft one draft two");

        apply_final_events(
            &mut committed_raw,
            &[Event::Replace(vec![
                word("Final", false),
                word("formatted", false),
                word("transcript.", false),
            ])],
        );

        assert_eq!(committed_raw, "Final formatted transcript.");
    }

    #[test]
    fn resolve_auto_stop_event_prefers_max_length_over_silence() {
        assert!(matches!(
            resolve_auto_stop_event(7, true, false),
            Some((AsrEvent::MaxLengthStop { session_id: 7 }, "max_length"))
        ));
        assert!(matches!(
            resolve_auto_stop_event(7, true, true),
            Some((AsrEvent::MaxLengthStop { session_id: 7 }, "max_length"))
        ));
        assert!(matches!(
            resolve_auto_stop_event(7, false, true),
            Some((AsrEvent::SilenceAutoStop { session_id: 7 }, "silence"))
        ));
        assert!(resolve_auto_stop_event(7, false, false).is_none());
    }

    #[test]
    fn partial_ellipsis_and_punctuation_flicker_does_not_reset_silence_tracker() {
        let mut tracker = SilenceTracker::new();
        let mut last_norm = String::new();
        let frame = VAD_CHUNK_SAMPLES; // 512 samples = 32 ms

        note_partial_activity("hello world", &mut last_norm, &mut tracker);
        assert_eq!(last_norm, "hello world");

        // Accumulate 2.176 s (68 frames) of silence.
        for _ in 0..68 {
            assert!(!tracker.observe_probability(frame, 0.05));
        }

        // Flickering trailing ellipses, punctuation, and whitespace must not reset silence.
        for flicker in [
            "hello world...",
            "hello world.",
            "hello world, ",
            "hello world… ",
            "...",
            "hello world",
        ] {
            note_partial_activity(flicker, &mut last_norm, &mut tracker);
        }

        // One more 32 ms silent frame crosses 2.2 s and triggers immediately.
        assert!(tracker.observe_probability(frame, 0.05));
    }

    #[test]
    fn replace_event_spanning_double_newline_matches_terminal_backspace_count() {
        let word = |text: &str, join: bool| Word {
            text: text.into(),
            start: 0.0,
            end: 0.0,
            join,
        };
        let mut committed = String::new();
        let mut pending_nl_sep = false;
        let initial = vec![
            word("first", false),
            word("para", false),
            word("\n\n", true),
            word("second", true),
            word("para", false),
        ];
        apply_final_events_with_policy(
            &mut committed,
            &mut pending_nl_sep,
            &[Event::Commit(initial)],
            NewlinePolicy::ReplaceWithSpace,
        );
        // Terminal actually received "first para second para" (22 chars, not 24).
        assert_eq!(committed, "first para second para");

        let mut next = committed.clone();
        let mut next_pending = pending_nl_sep;
        let replacement = vec![word("first", false), word("end", false)];
        apply_final_events_with_policy(
            &mut next,
            &mut next_pending,
            &[Event::Replace(replacement)],
            NewlinePolicy::ReplaceWithSpace,
        );
        assert_eq!(next, "first end");

        // Backspace count must match the normalized string typed in the terminal.
        let (backspaces, append) = compute_text_diff(&committed, &next);
        assert_eq!(backspaces, "para second para".chars().count());
        assert_eq!(append, "end");
    }

    #[test]
    fn split_newline_commits_and_finish_session_keep_tracked_text_equal_to_typed() {
        let word = |text: &str, join: bool| Word {
            text: text.into(),
            start: 0.0,
            end: 0.0,
            join,
        };
        let policy = NewlinePolicy::ReplaceWithSpace;

        // Case A: "\n" at end of commit 1 + "\n" at start of commit 2.
        let mut tracked = String::new();
        let mut pending = false;
        let mut typed = String::new();
        for batch in [
            vec![word("first", false), word("para", false), word("\n", true)],
            vec![word("\n", true), word("second", true), word("para", false)],
        ] {
            let prev = tracked.clone();
            apply_commit_text_with_policy(&mut tracked, &mut pending, &batch, false, policy);
            let (bs, add) = compute_text_diff(&prev, &tracked);
            for _ in 0..bs {
                typed.pop();
            }
            typed.push_str(&add);
        }
        assert_eq!(tracked, "first para second para");
        assert_eq!(typed, tracked);

        // Case B: standalone "\n\n" commit followed by a join=true commit, then FinishSession.
        let mut tracked_b = String::new();
        let mut pending_b = false;
        let mut typed_b = String::new();
        for ev in [
            Event::Commit(vec![word("alpha", false)]),
            Event::Commit(vec![word("\n\n", true)]),
            Event::Commit(vec![word("beta", true)]),
            Event::Commit(vec![word("\n\n", true)]),
        ] {
            let prev = tracked_b.clone();
            apply_final_events_with_policy(&mut tracked_b, &mut pending_b, &[ev], policy);
            let (bs, add) = compute_text_diff(&prev, &tracked_b);
            for _ in 0..bs {
                typed_b.pop();
            }
            typed_b.push_str(&add);
        }
        assert_eq!(tracked_b, "alpha beta");
        assert_eq!(typed_b, tracked_b);

        // FinishSession adds a final sentence after live output; postprocess + finalize match typed.
        let prev = tracked_b.clone();
        apply_final_events_with_policy(
            &mut tracked_b,
            &mut pending_b,
            &[Event::Commit(vec![word("gamma.", false)])],
            policy,
        );
        let (bs, add) = compute_text_diff(&prev, &tracked_b);
        for _ in 0..bs {
            typed_b.pop();
        }
        typed_b.push_str(&add);
        let opts = PostProcessOptions {
            bundle_id: Some("com.apple.Terminal".into()),
            ..Default::default()
        };
        let finalized = finalize_transcript(&tracked_b, &opts);
        assert_eq!(finalized, "alpha beta gamma.");
        assert_eq!(typed_b, finalized);
    }

    #[test]
    fn commit_newline_then_replace_rewriting_alpha_then_commit_matches_typed() {
        let word = |text: &str, join: bool| Word {
            text: text.into(),
            start: 0.0,
            end: 0.0,
            join,
        };
        let policy = NewlinePolicy::ReplaceWithSpace;

        let mut tracked = String::new();
        let mut pending = false;
        let mut typed = String::new();
        for ev in [
            Event::Commit(vec![word("alpha", false)]),
            Event::Commit(vec![word("\n\n", true)]),
            Event::Replace(vec![word("alpha-revised", false)]),
            Event::Commit(vec![word("beta", false)]),
        ] {
            let prev = tracked.clone();
            apply_final_events_with_policy(&mut tracked, &mut pending, &[ev], policy);
            let (bs, add) = compute_text_diff(&prev, &tracked);
            for _ in 0..bs {
                typed.pop();
            }
            typed.push_str(&add);
        }
        assert_eq!(tracked, "alpha-revised beta");
        assert_eq!(typed, tracked);
        assert!(!tracked.contains("  "));
        assert!(!pending);
    }

    #[test]
    fn continuation_across_live_commits_replace_first_word_and_finish_matches_typed() {
        let word = |text: &str, join: bool| Word {
            text: text.into(),
            start: 0.0,
            end: 0.0,
            join,
        };
        let policy = NewlinePolicy::PlainReturn;
        let opts = PostProcessOptions {
            language_code: Some("en".into()),
            bundle_id: Some("com.apple.TextEdit".into()),
            ..Default::default()
        };
        let mut postproc = PostProcessor::default();

        // Previous utterance ended with ellipsis => continuation (ended_sentence = false).
        let ended_sentence = raw_ended_sentence("Wait...");
        assert!(!ended_sentence);

        // Next utterance: live commit "And", commit "then", Replace rewriting first word "But", then FinishSession "we go."
        let mut tracked = String::new();
        let mut pending = false;
        let mut typed = String::new();
        for ev in [
            Event::Commit(vec![word("And", false)]),
            Event::Commit(vec![word("then", false)]),
            Event::Replace(vec![word("But", false), word("then", false)]),
            Event::Commit(vec![word("we", false), word("go.", false)]),
        ] {
            let prev = tracked.clone();
            apply_final_events_with_policy(&mut tracked, &mut pending, &[ev], policy);
            let (bs, add) = compute_text_diff(&prev, &tracked);
            for _ in 0..bs {
                typed.pop();
            }
            typed.push_str(&add);
        }
        assert_eq!(tracked, "But then we go.");
        assert_eq!(typed, tracked);

        let processed = postproc.process_with_meta(&tracked, &opts);
        let finalized = finalize_transcript(&processed.text, &opts);
        let joined = crate::inject::apply_continuation_join(
            &finalized,
            ended_sentence,
            processed.leading_is_replacement,
        );
        assert_eq!(joined, "but then we go.");
        // Reconciling live tracked text with final joined output matches exact backspaces.
        let (bs, add) = compute_text_diff(&tracked, &joined);
        for _ in 0..bs {
            typed.pop();
        }
        typed.push_str(&add);
        assert_eq!(typed, joined);
    }

    #[test]
    fn replacement_producing_and_during_continuation_preserves_casing_across_live_replace_and_finish()
     {
        let word = |text: &str, join: bool| Word {
            text: text.into(),
            start: 0.0,
            end: 0.0,
            join,
        };
        let policy = NewlinePolicy::PlainReturn;
        let mut postproc = PostProcessor::from_toml(
            r#"
vocab = ["TinyDictate"]

[replacements]
"ampersand" = "And"
"#,
        )
        .unwrap();
        let opts = PostProcessOptions {
            language_code: Some("en".into()),
            bundle_id: Some("com.apple.TextEdit".into()),
            ..Default::default()
        };
        let ended_sentence = raw_ended_sentence("Wait...");
        assert!(!ended_sentence);

        let mut raw_tracked = String::new();
        let mut pending = false;
        let mut typed = String::new();
        let mut screen_tracked = String::new();

        // Exercise live commit, live Replace, and FinishSession step by step.
        for ev in [
            Event::Commit(vec![word("ampersand", false)]),
            Event::Commit(vec![word("then", false)]),
            Event::Replace(vec![
                word("ampersand", false),
                word("then", false),
                word("we", false),
                word("ship.", false),
            ]),
        ] {
            apply_final_events_with_policy(&mut raw_tracked, &mut pending, &[ev], policy);
            let meta = postproc.process_with_meta(&raw_tracked, &opts);
            assert!(meta.leading_is_replacement);
            let fin = finalize_transcript(&meta.text, &opts);
            let desired = crate::inject::apply_continuation_join(
                &fin,
                ended_sentence,
                meta.leading_is_replacement,
            );
            let (bs, add) = compute_text_diff(&screen_tracked, &desired);
            for _ in 0..bs {
                typed.pop();
            }
            typed.push_str(&add);
            screen_tracked = desired;
        }

        assert_eq!(screen_tracked, "And then we ship.");
        assert_eq!(typed, screen_tracked);

        // Non-leading vocab hit must NOT mark "And" as protected — "And" still lowercases.
        let non_leading = postproc.process_with_meta("And then tiny dictate", &opts);
        assert!(!non_leading.leading_is_replacement);
        assert_eq!(
            crate::inject::apply_continuation_join(
                &non_leading.text,
                ended_sentence,
                non_leading.leading_is_replacement
            ),
            "and then TinyDictate"
        );
    }

    #[test]
    fn vocab_phrase_split_across_two_commits_matches_tracked_and_final() {
        let word = |text: &str, join: bool| Word {
            text: text.into(),
            start: 0.0,
            end: 0.0,
            join,
        };
        let policy = NewlinePolicy::PlainReturn;
        let mut postproc = PostProcessor::from_toml(r#"vocab = ["TinyDictate"]"#).unwrap();
        let opts = PostProcessOptions {
            language_code: Some("en".into()),
            bundle_id: Some("com.apple.TextEdit".into()),
            ..Default::default()
        };

        let mut tracked = String::new();
        let mut pending = false;
        let mut typed = String::new();
        for ev in [
            Event::Commit(vec![word("tiny", false)]),
            Event::Commit(vec![word("dictate", false)]),
        ] {
            let prev = tracked.clone();
            apply_final_events_with_policy(&mut tracked, &mut pending, &[ev], policy);
            let (bs, add) = compute_text_diff(&prev, &tracked);
            for _ in 0..bs {
                typed.pop();
            }
            typed.push_str(&add);
        }
        assert_eq!(tracked, "tiny dictate");
        assert_eq!(typed, tracked);

        let processed = postproc.process(&tracked, &opts);
        let finalized = finalize_transcript(&processed, &opts);
        assert_eq!(finalized, "TinyDictate");
        let (bs, add) = compute_text_diff(&tracked, &finalized);
        for _ in 0..bs {
            typed.pop();
        }
        typed.push_str(&add);
        assert_eq!(typed, finalized);
    }
}
