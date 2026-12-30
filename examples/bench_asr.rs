use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use tinyasr::{Event, Files, Models, Options, SAMPLE_RATE, Session, Transcription, Word};

const CHUNK_SAMPLES: usize = 640; // 40 ms at 16 kHz
const CHUNK_DURATION: Duration = Duration::from_millis(40);
const VAD_LOCAL_FILE: &str = "silero_vad.onnx";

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

fn models_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("HUSH_MODELS_DIR") {
        return PathBuf::from(dir);
    }
    let home = std::env::var_os("HOME").unwrap_or_default();
    PathBuf::from(home).join("Library/Application Support/Hush/models")
}

fn find_pack_for_lang(dir: &Path, lang: &str) -> Result<PathBuf, String> {
    let entries =
        fs::read_dir(dir).map_err(|e| format!("read models dir {}: {e}", dir.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("tzf") {
            continue;
        }
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            && stem.split('-').any(|code| code == lang)
        {
            return Ok(path);
        }
    }
    Err(format!(
        "No installed .tzf pack containing '{lang}' in {}",
        dir.display()
    ))
}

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
    thread::available_parallelism()
        .map(|n| n.get().clamp(1, 4))
        .unwrap_or(2)
}

fn load_models_for_lang(dir: &Path, lang: &str) -> Result<(PathBuf, Models), String> {
    let asr_path = find_pack_for_lang(dir, lang)?;
    let vad_path = dir.join(VAD_LOCAL_FILE);
    let asr_map = MappedFile::open(&asr_path)?;
    let vad_map = MappedFile::open(&vad_path)?;
    let mut models = Models::load(Files {
        asr: asr_map.as_slice(),
        vad: vad_map.as_slice(),
    })
    .map_err(|e| format!("load tinyasr models: {e}"))?;
    drop(asr_map);
    drop(vad_map);
    models.set_threads(recommended_perf_threads());
    Ok((asr_path, models))
}

fn join_words(words: &[Word]) -> String {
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

fn read_pcm_f32_bytes(bytes: &[u8], label: &str) -> Result<Vec<f32>, String> {
    if !bytes.len().is_multiple_of(4) {
        return Err(format!(
            "PCM file {label} length ({}) is not a multiple of 4 bytes",
            bytes.len()
        ));
    }
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect())
}

#[derive(Debug, Clone, Copy)]
struct WavFormat {
    audio_format: u16,
    channels: u16,
    sample_rate: u32,
    bits_per_sample: u16,
}

/// Walk RIFF chunks to decode a 16 kHz mono PCM16 or IEEE float32 WAV without assuming a 44-byte header.
fn parse_wav_f32(bytes: &[u8], label: &str) -> Result<Vec<f32>, String> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(format!("{label}: not a valid RIFF/WAVE file"));
    }
    let mut offset = 12usize;
    let mut fmt: Option<WavFormat> = None;
    let mut data: Option<&[u8]> = None;

    while offset < bytes.len() {
        if bytes.len() - offset < 8 {
            return Err(format!("{label}: truncated RIFF chunk header at {offset}"));
        }
        let chunk_id = &bytes[offset..offset + 4];
        let chunk_size = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        let payload_start = offset + 8;
        let payload_end = payload_start
            .checked_add(chunk_size)
            .ok_or_else(|| format!("{label}: RIFF chunk size overflow at {offset}"))?;
        if payload_end > bytes.len() {
            return Err(format!(
                "{label}: truncated RIFF chunk '{}' (need {chunk_size} bytes, have {})",
                String::from_utf8_lossy(chunk_id),
                bytes.len() - payload_start
            ));
        }
        let payload = &bytes[payload_start..payload_end];
        match chunk_id {
            b"fmt " => {
                if payload.len() < 16 {
                    return Err(format!(
                        "{label}: fmt chunk too short ({} bytes)",
                        payload.len()
                    ));
                }
                fmt = Some(WavFormat {
                    audio_format: u16::from_le_bytes([payload[0], payload[1]]),
                    channels: u16::from_le_bytes([payload[2], payload[3]]),
                    sample_rate: u32::from_le_bytes([
                        payload[4], payload[5], payload[6], payload[7],
                    ]),
                    bits_per_sample: u16::from_le_bytes([payload[14], payload[15]]),
                });
            }
            b"data" => {
                data = Some(payload);
            }
            _ => {}
        }
        // RIFF chunks are padded to an even byte boundary when chunk_size is odd.
        offset = payload_end
            .checked_add(chunk_size & 1)
            .ok_or_else(|| format!("{label}: RIFF offset overflow"))?;
        if fmt.is_some() && data.is_some() {
            break;
        }
    }

    let fmt = fmt.ok_or_else(|| format!("{label}: missing 'fmt ' chunk"))?;
    let data = data.ok_or_else(|| format!("{label}: missing 'data' chunk"))?;
    if fmt.channels != 1 {
        return Err(format!(
            "{label}: expected mono (1 channel), got {}",
            fmt.channels
        ));
    }
    if fmt.sample_rate != SAMPLE_RATE {
        return Err(format!(
            "{label}: expected {SAMPLE_RATE} Hz, got {} Hz",
            fmt.sample_rate
        ));
    }

    match (fmt.audio_format, fmt.bits_per_sample) {
        (1, 16) => {
            if !data.len().is_multiple_of(2) {
                return Err(format!("{label}: PCM16 data length is not even"));
            }
            Ok(data
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| i16::from_le_bytes(*c) as f32 / 32_768.0)
                .collect())
        }
        (3, 32) => {
            if !data.len().is_multiple_of(4) {
                return Err(format!("{label}: F32 data length is not a multiple of 4"));
            }
            Ok(data
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect())
        }
        (f, b) => Err(format!(
            "{label}: unsupported WAV format={f} bits_per_sample={b} (expected PCM16 or F32)"
        )),
    }
}

fn read_audio_f32(path: &Path) -> Result<Vec<f32>, String> {
    let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let label = path.display().to_string();
    let is_wav = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("wav"))
        || bytes.starts_with(b"RIFF");
    if is_wav {
        parse_wav_f32(&bytes, &label)
    } else {
        read_pcm_f32_bytes(&bytes, &label)
    }
}

fn apply_session_events(committed: &mut Vec<Word>, events: Vec<Event>) {
    for ev in events {
        match ev {
            Event::Commit(words) => committed.extend(words),
            Event::Replace(words) => *committed = words,
            Event::Partial { .. } | Event::Language(_) | Event::Eou { .. } => {}
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum BenchMode {
    Current,
    Session(usize),
    Full(usize),
}

impl BenchMode {
    fn parse(s: &str) -> Result<Self, String> {
        match s.trim() {
            "current" => Ok(Self::Current),
            "session-b2" => Ok(Self::Session(2)),
            "session-b4" => Ok(Self::Session(4)),
            "full-b4" => Ok(Self::Full(4)),
            "full-b8" => Ok(Self::Full(8)),
            "full-b16" => Ok(Self::Full(16)),
            other => Err(format!(
                "Unknown mode '{other}'. Expected current, session-b2, session-b4, full-b4, full-b8, or full-b16."
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Session(2) => "session-b2",
            Self::Session(4) => "session-b4",
            Self::Session(_) => "session",
            Self::Full(4) => "full-b4",
            Self::Full(8) => "full-b8",
            Self::Full(16) => "full-b16",
            Self::Full(_) => "full",
        }
    }
}

fn run_single(
    models: &Models,
    mode: BenchMode,
    lang: &str,
    pcm: &[f32],
    lead_ms: u64,
    realtime: bool,
) -> (String, f64, f64) {
    let lead_samples = (SAMPLE_RATE as u64 * lead_ms / 1000) as usize;
    let mut padded = Vec::with_capacity(lead_samples + pcm.len());
    padded.resize(lead_samples, 0.0);
    padded.extend_from_slice(pcm);

    let single_lang = [lang];
    let live_beam = match mode {
        BenchMode::Current | BenchMode::Session(2) => 2usize,
        BenchMode::Session(b) => b,
        BenchMode::Full(_) => 2usize,
    };

    let stream_start = Instant::now();
    if let BenchMode::Full(beam) = mode {
        let stop_start = Instant::now();
        let mut all_words = Vec::new();
        for piece in Transcription::new(models, &padded, &single_lang, beam) {
            all_words.extend(piece);
        }
        let transcript = join_words(&all_words).trim().to_string();
        let stop_end = Instant::now();
        let ms = stop_end.duration_since(stop_start).as_secs_f64() * 1000.0;
        return (transcript, ms, ms);
    }

    let opts = Options {
        start_lang: lang.to_string(),
        beam: live_beam,
        ..Options::default()
    };
    let mut session = Session::new(models, &single_lang, opts);
    let mut committed: Vec<Word> = Vec::new();

    for (idx, chunk) in padded.chunks(CHUNK_SAMPLES).enumerate() {
        let events = session.push(chunk);
        apply_session_events(&mut committed, events);
        if realtime {
            let target = stream_start + CHUNK_DURATION * (idx as u32 + 1);
            if let Some(remaining) = target.checked_duration_since(Instant::now()) {
                thread::sleep(remaining);
            }
        }
    }

    let stop_start = Instant::now();
    let transcript = if mode == BenchMode::Current {
        let mut all_words = Vec::new();
        for piece in Transcription::new(models, &padded, &single_lang, 4) {
            all_words.extend(piece);
        }
        join_words(&all_words).trim().to_string()
    } else {
        let events = session.finish();
        apply_session_events(&mut committed, events);
        join_words(&committed).trim().to_string()
    };
    let stop_end = Instant::now();
    let stop_ms = stop_end.duration_since(stop_start).as_secs_f64() * 1000.0;
    let total_ms = stop_end.duration_since(stream_start).as_secs_f64() * 1000.0;
    (transcript, stop_ms, total_ms)
}

#[derive(Debug, Deserialize)]
struct Manifest {
    #[serde(default, rename = "case")]
    cases: Vec<ManifestCase>,
}

#[derive(Debug, Clone, Deserialize)]
struct ManifestCase {
    audio: String,
    #[serde(rename = "ref")]
    reference: String,
    lang: String,
    #[serde(default = "default_tag")]
    tag: String,
}

fn default_tag() -> String {
    "untagged".to_string()
}

fn parse_manifest(toml_text: &str) -> Result<Vec<ManifestCase>, String> {
    let manifest: Manifest =
        toml::from_str(toml_text).map_err(|e| format!("parse manifest TOML: {e}"))?;
    Ok(manifest.cases)
}

fn normalize_words(text: &str) -> Vec<String> {
    let mut cleaned = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    for (i, &ch) in chars.iter().enumerate() {
        let keep_apostrophe = ch == '\''
            && i > 0
            && i + 1 < chars.len()
            && chars[i - 1].is_alphanumeric()
            && chars[i + 1].is_alphanumeric();
        if ch.is_alphanumeric() || keep_apostrophe {
            for lc in ch.to_lowercase() {
                cleaned.push(lc);
            }
        } else {
            cleaned.push(' ');
        }
    }
    cleaned.split_whitespace().map(str::to_string).collect()
}

fn normalize_chars(text: &str) -> Vec<char> {
    normalize_words(text).join(" ").chars().collect()
}

fn levenshtein<T: PartialEq>(a: &[T], b: &[T]) -> usize {
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, ac) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, bc) in b.iter().enumerate() {
            let cost = usize::from(ac != bc);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

fn percentile_ms(samples: &[f64], pct: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let rank = ((pct / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.saturating_sub(1).min(sorted.len() - 1)]
}

#[derive(Default)]
struct ScoreBucket {
    cases: usize,
    exact: usize,
    word_edits: usize,
    ref_words: usize,
    char_edits: usize,
    ref_chars: usize,
    stop_ms: Vec<f64>,
}

impl ScoreBucket {
    fn add_case(&mut self, reference: &str, hyp: &str) {
        let rw = normalize_words(reference);
        let hw = normalize_words(hyp);
        let rc = normalize_chars(reference);
        let hc = normalize_chars(hyp);
        self.cases += 1;
        if rw == hw {
            self.exact += 1;
        }
        self.word_edits += levenshtein(&rw, &hw);
        self.ref_words += rw.len();
        self.char_edits += levenshtein(&rc, &hc);
        self.ref_chars += rc.len();
    }

    fn wer_pct(&self) -> f64 {
        if self.ref_words == 0 {
            0.0
        } else {
            self.word_edits as f64 * 100.0 / self.ref_words as f64
        }
    }

    fn cer_pct(&self) -> f64 {
        if self.ref_chars == 0 {
            0.0
        } else {
            self.char_edits as f64 * 100.0 / self.ref_chars as f64
        }
    }

    fn exact_pct(&self) -> f64 {
        if self.cases == 0 {
            0.0
        } else {
            self.exact as f64 * 100.0 / self.cases as f64
        }
    }
}

fn run_manifest(
    manifest_path: &Path,
    modes: &[BenchMode],
    lead_ms_list: &[u64],
    repeats: usize,
    realtime: bool,
) -> Result<(), String> {
    let text = fs::read_to_string(manifest_path)
        .map_err(|e| format!("read manifest {}: {e}", manifest_path.display()))?;
    let all_cases = parse_manifest(&text)?;
    let base_dir = manifest_path.parent().unwrap_or_else(|| Path::new("."));

    let mut cases = Vec::new();
    let mut skipped_empty_ref = 0usize;
    for case in all_cases {
        if case.reference.trim().is_empty() {
            skipped_empty_ref += 1;
            continue;
        }
        if case.lang.trim().is_empty() || case.lang.contains(',') {
            return Err(format!(
                "Invalid language '{}' for {}",
                case.lang, case.audio
            ));
        }
        let audio_path = Path::new(&case.audio);
        let resolved = if audio_path.is_absolute() {
            audio_path.to_path_buf()
        } else {
            base_dir.join(audio_path)
        };
        let pcm = read_audio_f32(&resolved)?;
        let tag = if case.tag.trim().is_empty() {
            default_tag()
        } else {
            case.tag.trim().to_string()
        };
        cases.push((case, pcm, tag));
    }

    if skipped_empty_ref > 0 {
        eprintln!(
            "Skipped {skipped_empty_ref} case(s) with empty ref. Fill 'ref' manually before scoring."
        );
    }
    if cases.is_empty() {
        return Err("No cases with non-empty 'ref' found in manifest.".into());
    }

    let dir = models_dir();
    let mut model_cache: HashMap<PathBuf, Models> = HashMap::new();
    let mut lang_to_pack: HashMap<String, PathBuf> = HashMap::new();
    for (case, _, _) in &cases {
        if !lang_to_pack.contains_key(&case.lang) {
            let pack = find_pack_for_lang(&dir, &case.lang)?;
            if !model_cache.contains_key(&pack) {
                let (loaded_path, models) = load_models_for_lang(&dir, &case.lang)?;
                model_cache.insert(loaded_path, models);
            }
            lang_to_pack.insert(case.lang.clone(), pack);
        }
    }

    println!(
        "{:<12} {:>7} {:<12} {:>7} {:>7} {:>13} {:>10} {:>10}",
        "mode", "lead_ms", "tag", "WER%", "CER%", "exact", "p50_ms", "p95_ms"
    );
    for &mode in modes {
        for &lead_ms in lead_ms_list {
            let mut by_tag: BTreeMap<String, ScoreBucket> = BTreeMap::new();
            let mut overall = ScoreBucket::default();

            for (case, pcm, tag) in &cases {
                let pack = &lang_to_pack[&case.lang];
                let models = &model_cache[pack];
                let mut hyp = String::new();
                let mut case_stops = Vec::with_capacity(repeats);
                for _ in 0..repeats {
                    let (transcript, stop_ms, _) =
                        run_single(models, mode, &case.lang, pcm, lead_ms, realtime);
                    hyp = transcript;
                    case_stops.push(stop_ms);
                }
                let bucket = by_tag.entry(tag.clone()).or_default();
                bucket.add_case(&case.reference, &hyp);
                bucket.stop_ms.extend_from_slice(&case_stops);
                overall.add_case(&case.reference, &hyp);
                overall.stop_ms.extend_from_slice(&case_stops);
            }

            for (tag, b) in &by_tag {
                println!(
                    "{:<12} {:>7} {:<12} {:>6.2}% {:>6.2}% {:>4}/{:<3} ({:>4.0}%) {:>9.2} {:>9.2}",
                    mode.as_str(),
                    lead_ms,
                    tag,
                    b.wer_pct(),
                    b.cer_pct(),
                    b.exact,
                    b.cases,
                    b.exact_pct(),
                    percentile_ms(&b.stop_ms, 50.0),
                    percentile_ms(&b.stop_ms, 95.0),
                );
            }
            println!(
                "{:<12} {:>7} {:<12} {:>6.2}% {:>6.2}% {:>4}/{:<3} ({:>4.0}%) {:>9.2} {:>9.2}",
                mode.as_str(),
                lead_ms,
                "ALL",
                overall.wer_pct(),
                overall.cer_pct(),
                overall.exact,
                overall.cases,
                overall.exact_pct(),
                percentile_ms(&overall.stop_ms, 50.0),
                percentile_ms(&overall.stop_ms, 95.0),
            );
        }
    }
    Ok(())
}

fn parse_csv_u64(s: &str) -> Result<Vec<u64>, String> {
    let mut out = Vec::new();
    for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        out.push(
            part.parse::<u64>()
                .map_err(|_| format!("Invalid integer '{part}'"))?,
        );
    }
    if out.is_empty() {
        return Err("Expected at least one value".into());
    }
    Ok(out)
}

fn print_usage() {
    eprintln!(
        "Usage:\n  bench_asr <current|session-b2|session-b4|full-b4|full-b8|full-b16> <lang> <audio_path>\n  bench_asr --manifest <path> [--mode session-b2,session-b4] [--lead-ms 0] [--repeats 5] [--realtime]"
    );
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--manifest") {
        let mut manifest_path: Option<PathBuf> = None;
        let mut modes = vec![BenchMode::Session(2), BenchMode::Session(4)];
        let mut lead_ms_list = vec![0u64];
        let mut repeats = 5usize;
        let mut realtime = false;

        let mut i = 1usize;
        while i < args.len() {
            match args[i].as_str() {
                "--manifest" => {
                    i += 1;
                    manifest_path = args.get(i).map(PathBuf::from);
                }
                "--mode" => {
                    i += 1;
                    let raw = args.get(i).unwrap_or_else(|| {
                        print_usage();
                        std::process::exit(1);
                    });
                    modes = raw
                        .split(',')
                        .map(BenchMode::parse)
                        .collect::<Result<Vec<_>, _>>()
                        .unwrap_or_else(|e| {
                            eprintln!("{e}");
                            std::process::exit(1);
                        });
                }
                "--lead-ms" => {
                    i += 1;
                    let raw = args.get(i).unwrap_or_else(|| {
                        print_usage();
                        std::process::exit(1);
                    });
                    lead_ms_list = parse_csv_u64(raw).unwrap_or_else(|e| {
                        eprintln!("{e}");
                        std::process::exit(1);
                    });
                }
                "--repeats" => {
                    i += 1;
                    repeats = args
                        .get(i)
                        .and_then(|s| s.parse::<usize>().ok())
                        .filter(|&n| n > 0)
                        .unwrap_or_else(|| {
                            eprintln!("--repeats must be a positive integer");
                            std::process::exit(1);
                        });
                }
                "--realtime" => {
                    realtime = true;
                }
                other => {
                    eprintln!("Unknown argument: {other}");
                    print_usage();
                    std::process::exit(1);
                }
            }
            i += 1;
        }
        let Some(manifest_path) = manifest_path else {
            print_usage();
            std::process::exit(1);
        };
        if let Err(err) = run_manifest(&manifest_path, &modes, &lead_ms_list, repeats, realtime) {
            eprintln!("{err}");
            std::process::exit(1);
        }
        return;
    }

    if args.len() != 4 {
        print_usage();
        std::process::exit(1);
    }
    let mode = BenchMode::parse(&args[1]).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1);
    });
    let lang = args[2].as_str();
    let audio_path = Path::new(&args[3]);
    if lang.trim().is_empty() || lang.contains(',') {
        eprintln!("Invalid language code '{lang}'. Pass a single language code.");
        std::process::exit(1);
    }

    let pcm = read_audio_f32(audio_path).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1);
    });
    let dir = models_dir();
    let (_, models) = load_models_for_lang(&dir, lang).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1);
    });
    let (transcript, stop_phase_ms, total_wall_ms) = run_single(&models, mode, lang, &pcm, 0, true);
    println!("stop_phase_ms={stop_phase_ms:.2}");
    println!("total_wall_ms={total_wall_ms:.2}");
    println!("transcript={transcript}");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_wav(
        audio_format: u16,
        bits: u16,
        extra_chunks: &[(&[u8; 4], &[u8])],
        data: &[u8],
    ) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(b"WAVE");
        for (id, payload) in extra_chunks {
            body.extend_from_slice(*id);
            body.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            body.extend_from_slice(payload);
            if payload.len() & 1 == 1 {
                body.push(0);
            }
        }
        let mut fmt = Vec::new();
        fmt.extend_from_slice(&audio_format.to_le_bytes());
        fmt.extend_from_slice(&1u16.to_le_bytes());
        fmt.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
        let block_align = bits / 8;
        fmt.extend_from_slice(&(SAMPLE_RATE * block_align as u32).to_le_bytes());
        fmt.extend_from_slice(&block_align.to_le_bytes());
        fmt.extend_from_slice(&bits.to_le_bytes());
        body.extend_from_slice(b"fmt ");
        body.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
        body.extend_from_slice(&fmt);

        body.extend_from_slice(b"data");
        body.extend_from_slice(&(data.len() as u32).to_le_bytes());
        body.extend_from_slice(data);

        let mut out = Vec::with_capacity(8 + body.len());
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    #[test]
    fn wav_parser_walks_chunks_with_odd_metadata_and_decodes_pcm16_and_f32() {
        let mut pcm_bytes = Vec::new();
        for s in [0i16, 16_384, -16_384] {
            pcm_bytes.extend_from_slice(&s.to_le_bytes());
        }
        let wav = build_wav(
            1,
            16,
            &[(b"JUNK", b"odd"), (b"LIST", b"123456789")],
            &pcm_bytes,
        );
        let decoded = parse_wav_f32(&wav, "test.wav").unwrap();
        assert_eq!(decoded.len(), 3);
        assert!((decoded[0] - 0.0).abs() < 1e-6);
        assert!((decoded[1] - 0.5).abs() < 1e-6);
        assert!((decoded[2] + 0.5).abs() < 1e-6);

        let mut f32_bytes = Vec::new();
        for s in [0.25f32, -0.75] {
            f32_bytes.extend_from_slice(&s.to_le_bytes());
        }
        let wav_f32 = build_wav(3, 32, &[(b"fact", &[4, 0, 0, 0])], &f32_bytes);
        let decoded_f32 = parse_wav_f32(&wav_f32, "test_f32.wav").unwrap();
        assert_eq!(decoded_f32, vec![0.25, -0.75]);

        let missing_data = b"RIFF\x04\x00\x00\x00WAVE";
        assert!(parse_wav_f32(missing_data, "empty.wav").is_err());
    }

    #[test]
    fn manifest_parser_and_scoring_metrics_work() {
        let toml = r#"
[[case]]
audio = "a.wav"
ref = "Hello, world!"
lang = "en"
tag = "short"

[[case]]
audio = "b.wav"
ref = ""
lang = "en"
tag = "short"
"#;
        let cases = parse_manifest(toml).unwrap();
        assert_eq!(cases.len(), 2);
        assert!(cases[1].reference.is_empty());

        let mut bucket = ScoreBucket::default();
        bucket.add_case("Hello, world!", "hello world");
        assert_eq!(bucket.exact, 1);
        assert_eq!(bucket.word_edits, 0);
        assert_eq!(bucket.char_edits, 0);

        bucket.add_case("don't stop now", "don't go now");
        assert_eq!(bucket.cases, 2);
        assert_eq!(bucket.exact, 1);
        assert_eq!(bucket.word_edits, 1);
        assert_eq!(bucket.ref_words, 5);
        assert!((bucket.wer_pct() - 20.0).abs() < 1e-6);
        assert!((bucket.exact_pct() - 50.0).abs() < 1e-6);
    }

    #[test]
    fn percentile_ms_uses_nearest_rank() {
        let samples = vec![50.0, 10.0, 40.0, 20.0, 30.0];
        assert_eq!(percentile_ms(&samples, 50.0), 30.0);
        assert_eq!(percentile_ms(&samples, 95.0), 50.0);
        assert_eq!(percentile_ms(&[], 50.0), 0.0);
    }
}
