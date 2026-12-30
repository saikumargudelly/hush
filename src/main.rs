pub mod asr;
pub mod audio;
pub mod diag;
pub mod hotkey;
pub mod hud;
pub mod inject;
pub mod loanwords;
pub mod models_manifest;
pub mod postprocess;
pub mod romanize;
pub mod updates;

use std::io::{self, Write};
use std::time::{Duration, Instant};

use ringbuf::traits::Consumer;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("--list-langs") => {
            for entry in models_manifest::LANGUAGES {
                println!(
                    "{:<16} {:<30} {} ({})",
                    entry.code,
                    entry.name,
                    entry.pack_file,
                    models_manifest::format_mb(entry.pack_bytes)
                );
            }
        }
        Some("--download") => {
            let codes: Vec<String> = args[2..].to_vec();
            if codes.is_empty() {
                eprintln!("Usage: hush --download <lang_code> [more_codes...]");
                std::process::exit(1);
            }
            let mut last_pct: u64 = u64::MAX;
            match models_manifest::download_selected_languages(&codes, |p| {
                let pct = (p.overall_done * 100)
                    .checked_div(p.overall_total)
                    .unwrap_or(0)
                    .min(100);
                if pct != last_pct || p.stage != models_manifest::DownloadStage::Downloading {
                    last_pct = pct;
                    print!("\r[{pct:3}%] {:?}: {}", p.stage, p.file);
                    let _ = io::stdout().flush();
                }
            }) {
                Ok(cfg) => {
                    println!(
                        "\nDone. Active={:?}, Installed={:?}",
                        cfg.active_language, cfg.installed_packs
                    );
                }
                Err(err) => {
                    eprintln!("\nDownload failed: {err}");
                    std::process::exit(1);
                }
            }
        }
        Some("--cli-transcribe") => {
            let lang = args.get(2).map(String::as_str).unwrap_or("en");
            let secs: u64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(5);
            let Some(entry) = models_manifest::find_language(lang) else {
                eprintln!("Unknown language code: {lang}");
                std::process::exit(1);
            };
            let dir = models_manifest::models_dir();
            if !models_manifest::is_language_installed_in(&dir, entry.code) {
                eprintln!(
                    "Language '{}' ({}) is not installed. Run: hush --download {}",
                    entry.name, entry.local_file, entry.code
                );
                std::process::exit(1);
            }
            println!("Loading {} ({})...", entry.name, entry.local_file);
            let models = asr::load_pack_from_dir(&dir, entry.local_file)
                .unwrap_or_else(|e| panic!("failed to load model: {e}"));
            println!("Speak now for {secs}s...");
            let (mut capture, mut cons) =
                audio::AudioCapture::start().unwrap_or_else(|e| panic!("failed to start mic: {e}"));
            let start = Instant::now();
            let mut pcm_f32 = Vec::with_capacity(16_000 * secs as usize);
            while start.elapsed() < Duration::from_secs(secs) {
                while let Some(s) = cons.try_pop() {
                    pcm_f32.push(s as f32 / 32_768.0);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            capture.stop();
            while let Some(s) = cons.try_pop() {
                pcm_f32.push(s as f32 / 32_768.0);
            }
            println!(
                "Transcribing ({:.2}s captured)...",
                pcm_f32.len() as f32 / 16_000.0
            );
            let text = asr::transcribe_buffer_trimmed(&models, &pcm_f32, entry.code);
            println!("Transcript: {text}");
        }
        _ => hud::run(),
    }
}
