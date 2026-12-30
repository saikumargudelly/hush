use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use tinyasr::{Event, Files, Models, Options, Session, Transcription, Word};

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

fn read_pcm_f32(path: &Path) -> Result<Vec<f32>, String> {
    let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    if !bytes.len().is_multiple_of(4) {
        return Err(format!(
            "PCM file {} length ({}) is not a multiple of 4 bytes",
            path.display(),
            bytes.len()
        ));
    }
    let samples = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect();
    Ok(samples)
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

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 4 {
        eprintln!("Usage: bench_asr <current|session-b2|session-b4> <lang> <pcm_f32_path>");
        std::process::exit(1);
    }
    let mode = args[1].as_str();
    let lang = args[2].as_str();
    let pcm_path = Path::new(&args[3]);

    let live_beam = match mode {
        "current" | "session-b2" => 2usize,
        "session-b4" => 4usize,
        other => {
            eprintln!("Unknown mode '{other}'. Expected current, session-b2, or session-b4.");
            std::process::exit(1);
        }
    };
    if lang.trim().is_empty() || lang.contains(',') {
        eprintln!("Invalid language code '{lang}'. Pass a single language code.");
        std::process::exit(1);
    }

    let pcm = read_pcm_f32(pcm_path).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1);
    });
    let dir = models_dir();
    let asr_path = find_pack_for_lang(&dir, lang).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1);
    });
    let vad_path = dir.join(VAD_LOCAL_FILE);

    let asr_map = MappedFile::open(&asr_path).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1);
    });
    let vad_map = MappedFile::open(&vad_path).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1);
    });
    let mut models = Models::load(Files {
        asr: asr_map.as_slice(),
        vad: vad_map.as_slice(),
    })
    .unwrap_or_else(|e| {
        eprintln!("load tinyasr models: {e}");
        std::process::exit(1);
    });
    drop(asr_map);
    drop(vad_map);
    models.set_threads(recommended_perf_threads());

    let single_lang = [lang];
    let opts = Options {
        start_lang: lang.to_string(),
        beam: live_beam,
        ..Options::default()
    };
    let mut session = Session::new(&models, &single_lang, opts);
    let mut committed: Vec<Word> = Vec::new();

    let stream_start = Instant::now();
    for (idx, chunk) in pcm.chunks(CHUNK_SAMPLES).enumerate() {
        let events = session.push(chunk);
        apply_session_events(&mut committed, events);
        let target = stream_start + CHUNK_DURATION * (idx as u32 + 1);
        if let Some(remaining) = target.checked_duration_since(Instant::now()) {
            thread::sleep(remaining);
        }
    }

    let stop_start = Instant::now();
    let transcript = if mode == "current" {
        let mut all_words = Vec::new();
        for piece in Transcription::new(&models, &pcm, &single_lang, 4) {
            all_words.extend(piece);
        }
        join_words(&all_words).trim().to_string()
    } else {
        let events = session.finish();
        apply_session_events(&mut committed, events);
        join_words(&committed).trim().to_string()
    };
    let stop_end = Instant::now();

    let stop_phase_ms = stop_end.duration_since(stop_start).as_secs_f64() * 1000.0;
    let total_wall_ms = stop_end.duration_since(stream_start).as_secs_f64() * 1000.0;
    println!("stop_phase_ms={stop_phase_ms:.2}");
    println!("total_wall_ms={total_wall_ms:.2}");
    println!("transcript={transcript}");
}
