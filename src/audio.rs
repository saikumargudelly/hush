use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, Sample, SampleFormat, Stream, StreamConfig};
use ringbuf::HeapRb;
use ringbuf::traits::{Producer, Split};

pub const TARGET_SAMPLE_RATE: u32 = 16_000;
/// 8 seconds of 16 kHz mono i16 ring buffer headroom.
pub const RING_BUFFER_CAPACITY: usize = TARGET_SAMPLE_RATE as usize * 8;

pub type PcmProducer = ringbuf::HeapProd<i16>;
pub type PcmConsumer = ringbuf::HeapCons<i16>;

/// Active CoreAudio input capture stream.
///
/// The underlying `cpal::Stream` is opened ONLY while recording and dropped immediately
/// on `stop()` / `Drop` so macOS clears the orange microphone indicator.
pub struct AudioCapture {
    stream: Option<Stream>,
    rms_bits: Arc<AtomicU32>,
    dropped_samples: Arc<AtomicUsize>,
    input_sample_rate: u32,
    input_channels: usize,
}

impl AudioCapture {
    /// Open the default input device and begin streaming 16 kHz mono `i16` PCM into
    /// a lock-free ring buffer. Returns the capture handle (drop to close the mic)
    /// and the consumer end of the ring buffer.
    pub fn start() -> Result<(Self, PcmConsumer), String> {
        let host = cpal::default_host();
        let device = host
            .default_input_device()
            .ok_or_else(|| "No default microphone input device found.".to_string())?;

        let rb = HeapRb::<i16>::new(RING_BUFFER_CAPACITY);
        let (prod, cons) = rb.split();
        let rms_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let dropped_samples = Arc::new(AtomicUsize::new(0));

        // Prefer native 16 kHz mono i16 directly from CoreAudio.
        let desired = StreamConfig {
            channels: 1,
            sample_rate: TARGET_SAMPLE_RATE,
            buffer_size: BufferSize::Default,
        };

        let (stream, input_sample_rate, input_channels) = match build_mono_i16_stream(
            &device,
            desired,
            SampleFormat::I16,
            prod,
            Arc::clone(&rms_bits),
            Arc::clone(&dropped_samples),
        ) {
            Ok(s) => (s, TARGET_SAMPLE_RATE, 1usize),
            Err(_) => {
                // Fall back to the device's default input config and downmix/resample
                // inside the callback with zero allocations and zero locks.
                let rb = HeapRb::<i16>::new(RING_BUFFER_CAPACITY);
                let (prod, fallback_cons) = rb.split();
                let supported = device
                    .default_input_config()
                    .map_err(|e| format!("query default mic config: {e}"))?;
                let sr = supported.sample_rate();
                let ch = supported.channels() as usize;
                let format = supported.sample_format();
                let cfg: StreamConfig = supported.into();
                let s = build_mono_i16_stream(
                    &device,
                    cfg,
                    format,
                    prod,
                    Arc::clone(&rms_bits),
                    Arc::clone(&dropped_samples),
                )?;
                s.play().map_err(|e| format!("start mic stream: {e}"))?;
                return Ok((
                    Self {
                        stream: Some(s),
                        rms_bits,
                        dropped_samples,
                        input_sample_rate: sr,
                        input_channels: ch,
                    },
                    fallback_cons,
                ));
            }
        };

        stream
            .play()
            .map_err(|e| format!("start mic stream: {e}"))?;

        Ok((
            Self {
                stream: Some(stream),
                rms_bits,
                dropped_samples,
                input_sample_rate,
                input_channels,
            },
            cons,
        ))
    }

    /// Lightweight RMS amplitude in `[0.0, 1.0]` for the HUD waveform.
    pub fn rms(&self) -> f32 {
        f32::from_bits(self.rms_bits.load(Ordering::Relaxed))
    }

    pub fn rms_handle(&self) -> Arc<AtomicU32> {
        Arc::clone(&self.rms_bits)
    }

    pub fn dropped_samples(&self) -> usize {
        self.dropped_samples.load(Ordering::Relaxed)
    }

    pub fn input_sample_rate(&self) -> u32 {
        self.input_sample_rate
    }

    pub fn input_channels(&self) -> usize {
        self.input_channels
    }

    /// Close the CoreAudio stream immediately so macOS clears the orange mic indicator.
    pub fn stop(&mut self) {
        self.stream = None;
        self.rms_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Lock-free downmixer + fractional linear resampler state kept purely inside the
/// CoreAudio callback closure (stack/struct fields only — zero heap allocations).
struct ResamplerState {
    src_rate: u32,
    channels: usize,
    phase: f64,
    prev: f32,
    has_prev: bool,
}

impl ResamplerState {
    fn new(src_rate: u32, channels: usize) -> Self {
        Self {
            src_rate: src_rate.max(1),
            channels: channels.max(1),
            phase: 0.0,
            prev: 0.0,
            has_prev: false,
        }
    }

    /// Convert an interleaved buffer of samples into 16 kHz mono `i16`, push into `prod`,
    /// and return the chunk RMS in `[0.0, 1.0]`.
    #[inline]
    fn process_and_push(
        &mut self,
        frames_data: &[f32],
        prod: &mut PcmProducer,
        dropped: &AtomicUsize,
    ) -> f32 {
        if self.src_rate == TARGET_SAMPLE_RATE && self.channels == 1 {
            let mut sum_sq = 0.0f32;
            for &s in frames_data {
                let clamped = s.clamp(-1.0, 1.0);
                sum_sq += clamped * clamped;
                let pcm = (clamped * 32_767.0) as i16;
                if prod.try_push(pcm).is_err() {
                    dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
            return if frames_data.is_empty() {
                0.0
            } else {
                (sum_sq / frames_data.len() as f32).sqrt()
            };
        }

        let step = self.src_rate as f64 / TARGET_SAMPLE_RATE as f64;
        let ch = self.channels;
        let n_frames = frames_data.len() / ch;
        let mut sum_sq = 0.0f32;
        let mut out_count = 0usize;

        for i in 0..n_frames {
            let mut mono = 0.0f32;
            let base = i * ch;
            for c in 0..ch {
                mono += frames_data[base + c];
            }
            mono /= ch as f32;

            if !self.has_prev {
                self.prev = mono;
                self.has_prev = true;
            }

            while self.phase < 1.0 {
                let t = self.phase as f32;
                let sample = (self.prev + (mono - self.prev) * t).clamp(-1.0, 1.0);
                sum_sq += sample * sample;
                out_count += 1;
                if prod.try_push((sample * 32_767.0) as i16).is_err() {
                    dropped.fetch_add(1, Ordering::Relaxed);
                }
                self.phase += step;
            }
            self.phase -= 1.0;
            self.prev = mono;
        }

        if out_count == 0 {
            0.0
        } else {
            (sum_sq / out_count as f32).sqrt()
        }
    }
}

fn build_mono_i16_stream(
    device: &cpal::Device,
    config: StreamConfig,
    format: SampleFormat,
    mut prod: PcmProducer,
    rms_bits: Arc<AtomicU32>,
    dropped_samples: Arc<AtomicUsize>,
) -> Result<Stream, String> {
    let src_rate = config.sample_rate;
    let channels = config.channels as usize;
    let err_fn = |err| {
        eprintln!("[hush-audio] stream error: {err}");
    };

    match format {
        SampleFormat::I16 => {
            if src_rate == TARGET_SAMPLE_RATE && channels == 1 {
                device
                    .build_input_stream(
                        config,
                        move |data: &[i16], _: &cpal::InputCallbackInfo| {
                            let mut sum_sq = 0.0f32;
                            for &s in data {
                                let norm = s as f32 / 32_768.0;
                                sum_sq += norm * norm;
                                if prod.try_push(s).is_err() {
                                    dropped_samples.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                            if !data.is_empty() {
                                let rms = (sum_sq / data.len() as f32).sqrt();
                                rms_bits.store(rms.to_bits(), Ordering::Relaxed);
                            }
                        },
                        err_fn,
                        None,
                    )
                    .map_err(|e| format!("build i16 input stream: {e}"))
            } else {
                let mut rs = ResamplerState::new(src_rate, channels);
                let mut scratch = [0.0f32; 256];
                device
                    .build_input_stream(
                        config,
                        move |data: &[i16], _: &cpal::InputCallbackInfo| {
                            let frame_cap = (scratch.len() / rs.channels).max(1);
                            let sample_cap = frame_cap * rs.channels;
                            let mut last_rms = 0.0f32;
                            for chunk in data.chunks(sample_cap) {
                                for (dst, &src) in scratch.iter_mut().zip(chunk.iter()) {
                                    *dst = src as f32 / 32_768.0;
                                }
                                last_rms = rs.process_and_push(
                                    &scratch[..chunk.len()],
                                    &mut prod,
                                    &dropped_samples,
                                );
                            }
                            if !data.is_empty() {
                                rms_bits.store(last_rms.to_bits(), Ordering::Relaxed);
                            }
                        },
                        err_fn,
                        None,
                    )
                    .map_err(|e| format!("build i16 resampled stream: {e}"))
            }
        }
        SampleFormat::F32 => {
            let mut rs = ResamplerState::new(src_rate, channels);
            device
                .build_input_stream(
                    config,
                    move |data: &[f32], _: &cpal::InputCallbackInfo| {
                        let rms = rs.process_and_push(data, &mut prod, &dropped_samples);
                        if !data.is_empty() {
                            rms_bits.store(rms.to_bits(), Ordering::Relaxed);
                        }
                    },
                    err_fn,
                    None,
                )
                .map_err(|e| format!("build f32 input stream: {e}"))
        }
        SampleFormat::U16 => {
            let mut rs = ResamplerState::new(src_rate, channels);
            let mut scratch = [0.0f32; 256];
            device
                .build_input_stream(
                    config,
                    move |data: &[u16], _: &cpal::InputCallbackInfo| {
                        let frame_cap = (scratch.len() / rs.channels).max(1);
                        let sample_cap = frame_cap * rs.channels;
                        let mut last_rms = 0.0f32;
                        for chunk in data.chunks(sample_cap) {
                            for (dst, &src) in scratch.iter_mut().zip(chunk.iter()) {
                                *dst = f32::from_sample(src);
                            }
                            last_rms = rs.process_and_push(
                                &scratch[..chunk.len()],
                                &mut prod,
                                &dropped_samples,
                            );
                        }
                        if !data.is_empty() {
                            rms_bits.store(last_rms.to_bits(), Ordering::Relaxed);
                        }
                    },
                    err_fn,
                    None,
                )
                .map_err(|e| format!("build u16 input stream: {e}"))
        }
        other => Err(format!("Unsupported microphone sample format: {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ringbuf::traits::Consumer;

    #[test]
    fn resampler_48k_stereo_to_16k_mono_preserves_length_and_amplitude() {
        let rb = HeapRb::<i16>::new(1024);
        let (mut prod, mut cons) = rb.split();
        let mut rs = ResamplerState::new(48_000, 2);

        // 480 stereo frames (960 samples) = 10 ms at 48 kHz => ~160 samples at 16 kHz.
        let input: Vec<f32> = std::iter::repeat_n(0.5f32, 480 * 2).collect();
        let dropped = AtomicUsize::new(0);
        let rms = rs.process_and_push(&input, &mut prod, &dropped);
        assert_eq!(dropped.load(Ordering::Relaxed), 0);

        let mut out = Vec::new();
        while let Some(s) = cons.try_pop() {
            out.push(s);
        }
        assert!(
            (159..=161).contains(&out.len()),
            "got {} samples",
            out.len()
        );
        assert!((rms - 0.5).abs() < 0.02, "got rms={rms}");
        assert!(out.iter().all(|&s| (s - 16_383).abs() < 200));
    }
}
