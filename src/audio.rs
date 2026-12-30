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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicTransport {
    BuiltIn,
    Bluetooth,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputDeviceInfo {
    /// Stable `cpal::DeviceId` string (`"coreaudio:<uid>"` on macOS).
    pub id: String,
    pub name: String,
    pub transport: MicTransport,
    /// True when the device exposes at least one valid input configuration
    /// (e.g., `false` for an unavailable built-in mic in lid-closed clamshell mode).
    pub usable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceSelection {
    pub id: String,
    pub avoided_bluetooth: bool,
    pub fell_back_from_missing: bool,
}

/// Pure input-device selection rule:
/// - Explicit `saved_id` always wins when present and usable (even if Bluetooth).
/// - Missing/unusable `saved_id` falls back to Auto.
/// - Auto avoids a Bluetooth default by preferring a usable built-in mic, falling back
///   to the Bluetooth default when no built-in mic is usable (e.g., lid-closed mode).
pub fn select_input_device(
    devices: &[InputDeviceInfo],
    saved_id: Option<&str>,
    default_id: Option<&str>,
) -> Option<DeviceSelection> {
    let mut fell_back_from_missing = false;
    if let Some(sid) = saved_id.filter(|s| !s.is_empty()) {
        if devices.iter().any(|d| d.id == sid && d.usable) {
            return Some(DeviceSelection {
                id: sid.to_string(),
                avoided_bluetooth: false,
                fell_back_from_missing: false,
            });
        }
        fell_back_from_missing = true;
    }

    let default = default_id.and_then(|id| devices.iter().find(|d| d.id == id && d.usable));
    if let Some(def) = default {
        if def.transport == MicTransport::Bluetooth
            && let Some(builtin) = devices
                .iter()
                .find(|d| d.transport == MicTransport::BuiltIn && d.usable)
        {
            return Some(DeviceSelection {
                id: builtin.id.clone(),
                avoided_bluetooth: true,
                fell_back_from_missing,
            });
        }
        return Some(DeviceSelection {
            id: def.id.clone(),
            avoided_bluetooth: false,
            fell_back_from_missing,
        });
    }

    devices
        .iter()
        .find(|d| d.transport == MicTransport::BuiltIn && d.usable)
        .or_else(|| {
            devices
                .iter()
                .find(|d| d.transport != MicTransport::Bluetooth && d.usable)
        })
        .or_else(|| devices.iter().find(|d| d.usable))
        .map(|d| DeviceSelection {
            id: d.id.clone(),
            avoided_bluetooth: false,
            fell_back_from_missing,
        })
}

fn classify_transport_from_name(name: &str) -> MicTransport {
    let lower = name.to_ascii_lowercase();
    if lower.contains("airpods")
        || lower.contains("bluetooth")
        || lower.contains("beats")
        || lower.contains("buds")
        || lower.contains("headset")
        || lower.contains("headphones")
    {
        MicTransport::Bluetooth
    } else if lower.contains("macbook") || lower.contains("built-in") || lower.contains("internal")
    {
        MicTransport::BuiltIn
    } else {
        MicTransport::Other
    }
}

#[cfg(target_os = "macos")]
fn query_coreaudio_transport(device_id: &str) -> Option<MicTransport> {
    use core_foundation::base::TCFType;
    use core_foundation::string::CFString;
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::ptr;

    #[repr(C)]
    struct AudioObjectPropertyAddress {
        selector: u32,
        scope: u32,
        element: u32,
    }

    #[repr(C)]
    struct AudioValueTranslation {
        input_data: *const c_void,
        input_data_size: u32,
        output_data: *mut c_void,
        output_data_size: u32,
    }

    const K_AUDIO_OBJECT_SYSTEM_OBJECT: u32 = 1;
    const K_AUDIO_HARDWARE_PROPERTY_TRANSLATE_UID_TO_DEVICE: u32 = u32::from_be_bytes(*b"uidd");
    const K_AUDIO_DEVICE_PROPERTY_TRANSPORT_TYPE: u32 = u32::from_be_bytes(*b"tran");
    const K_AUDIO_DEVICE_TRANSPORT_TYPE_BUILT_IN: u32 = u32::from_be_bytes(*b"bltn");
    const K_AUDIO_DEVICE_TRANSPORT_TYPE_BLUETOOTH: u32 = u32::from_be_bytes(*b"blue");
    const K_AUDIO_DEVICE_TRANSPORT_TYPE_BLUETOOTH_LE: u32 = u32::from_be_bytes(*b"blea");
    const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: u32 = u32::from_be_bytes(*b"glob");
    const K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: u32 = 0;

    #[link(name = "CoreAudio", kind = "framework")]
    unsafe extern "C" {
        fn AudioObjectGetPropertyData(
            object_id: u32,
            address: *const AudioObjectPropertyAddress,
            qualifier_data_size: u32,
            qualifier_data: *const c_void,
            data_size: *mut u32,
            data: *mut c_void,
        ) -> i32;
    }

    let uid = device_id.strip_prefix("coreaudio:").unwrap_or(device_id);
    if uid.is_empty() {
        return None;
    }
    let cf_uid = CFString::new(uid);
    let cf_ref = cf_uid.as_concrete_TypeRef();
    let mut audio_obj_id: u32 = 0;
    let mut translation = AudioValueTranslation {
        input_data: std::ptr::from_ref(&cf_ref).cast::<c_void>(),
        input_data_size: size_of::<*const c_void>() as u32,
        output_data: (&mut audio_obj_id as *mut u32).cast::<c_void>(),
        output_data_size: size_of::<u32>() as u32,
    };
    let translate_addr = AudioObjectPropertyAddress {
        selector: K_AUDIO_HARDWARE_PROPERTY_TRANSLATE_UID_TO_DEVICE,
        scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut size = size_of::<AudioValueTranslation>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &translate_addr,
            0,
            ptr::null(),
            &mut size,
            (&mut translation as *mut AudioValueTranslation).cast::<c_void>(),
        )
    };
    if status != 0 || audio_obj_id == 0 {
        return None;
    }

    let transport_addr = AudioObjectPropertyAddress {
        selector: K_AUDIO_DEVICE_PROPERTY_TRANSPORT_TYPE,
        scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut transport: u32 = 0;
    let mut t_size = size_of::<u32>() as u32;
    let t_status = unsafe {
        AudioObjectGetPropertyData(
            audio_obj_id,
            &transport_addr,
            0,
            ptr::null(),
            &mut t_size,
            (&mut transport as *mut u32).cast::<c_void>(),
        )
    };
    if t_status != 0 {
        return None;
    }
    Some(match transport {
        K_AUDIO_DEVICE_TRANSPORT_TYPE_BLUETOOTH | K_AUDIO_DEVICE_TRANSPORT_TYPE_BLUETOOTH_LE => {
            MicTransport::Bluetooth
        }
        K_AUDIO_DEVICE_TRANSPORT_TYPE_BUILT_IN => MicTransport::BuiltIn,
        _ => MicTransport::Other,
    })
}

#[cfg(not(target_os = "macos"))]
fn query_coreaudio_transport(_device_id: &str) -> Option<MicTransport> {
    None
}

fn describe_device(device: &cpal::Device) -> Option<InputDeviceInfo> {
    let id = device.id().ok()?.to_string();
    let desc = device.description().ok()?;
    let name = desc.name().to_string();
    let usable = device
        .default_input_config()
        .is_ok_and(|cfg| cfg.channels() > 0 && cfg.sample_rate() > 0);
    let transport =
        query_coreaudio_transport(&id).unwrap_or_else(|| classify_transport_from_name(&name));
    Some(InputDeviceInfo {
        id,
        name,
        transport,
        usable,
    })
}

/// Enumerate available input devices lazily (called only on menu open or recording start).
pub fn list_input_devices() -> (Vec<InputDeviceInfo>, Option<String>) {
    let host = cpal::default_host();
    let default_id = host
        .default_input_device()
        .and_then(|d| d.id().ok())
        .map(|id| id.to_string());
    let mut out = Vec::new();
    if let Ok(devs) = host.input_devices() {
        for dev in devs {
            if let Some(info) = describe_device(&dev)
                && info.usable
            {
                out.push(info);
            }
        }
    }
    (out, default_id)
}

pub fn resolve_active_mic(saved_id: Option<&str>) -> Option<(InputDeviceInfo, DeviceSelection)> {
    let (devices, default_id) = list_input_devices();
    let sel = select_input_device(&devices, saved_id, default_id.as_deref())?;
    let info = devices.into_iter().find(|d| d.id == sel.id)?;
    Some((info, sel))
}

impl AudioCapture {
    /// Open the default input device (using `Auto` selection with no saved override).
    pub fn start() -> Result<(Self, PcmConsumer), String> {
        Self::start_with_device(None)
    }

    /// Open the preferred input device by stable `cpal::DeviceId` (or Auto with Bluetooth
    /// avoidance when `None`), streaming 16 kHz mono `i16` PCM into a lock-free ring buffer.
    pub fn start_with_device(saved_id: Option<&str>) -> Result<(Self, PcmConsumer), String> {
        let host = cpal::default_host();
        let default_dev = host.default_input_device();
        let default_id = default_dev
            .as_ref()
            .and_then(|d| d.id().ok())
            .map(|id| id.to_string());

        let mut infos = Vec::new();
        let mut live_devices = Vec::new();
        if let Ok(devs) = host.input_devices() {
            for dev in devs {
                if let Some(info) = describe_device(&dev) {
                    infos.push(info);
                    live_devices.push(dev);
                }
            }
        }

        let selected = select_input_device(&infos, saved_id, default_id.as_deref());
        let device = selected
            .as_ref()
            .and_then(|sel| {
                infos
                    .iter()
                    .position(|info| info.id == sel.id)
                    .map(|idx| live_devices.swap_remove(idx))
            })
            .or(default_dev)
            .ok_or_else(|| "No usable microphone input device found.".to_string())?;

        if crate::diag::enabled()
            && let Some(sel) = &selected
        {
            eprintln!(
                "[hush-audio] selected={} avoided_bt={} fell_back_missing={}",
                sel.id, sel.avoided_bluetooth, sel.fell_back_from_missing
            );
        }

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

    fn mic(id: &str, name: &str, transport: MicTransport, usable: bool) -> InputDeviceInfo {
        InputDeviceInfo {
            id: id.to_string(),
            name: name.to_string(),
            transport,
            usable,
        }
    }

    #[test]
    fn select_input_device_avoids_bt_default_when_builtin_is_usable() {
        let devs = vec![
            mic(
                "coreaudio:bt-1",
                "AirPods Pro",
                MicTransport::Bluetooth,
                true,
            ),
            mic(
                "coreaudio:bi-1",
                "MacBook Air Mic",
                MicTransport::BuiltIn,
                true,
            ),
        ];
        let sel = select_input_device(&devs, None, Some("coreaudio:bt-1")).unwrap();
        assert_eq!(sel.id, "coreaudio:bi-1");
        assert!(sel.avoided_bluetooth);
        assert!(!sel.fell_back_from_missing);
    }

    #[test]
    fn select_input_device_falls_back_to_bt_default_in_lid_closed_mode() {
        // Lid closed: no usable built-in mic available; must fall back to Bluetooth default.
        let devs = vec![
            mic(
                "coreaudio:bt-1",
                "AirPods Pro",
                MicTransport::Bluetooth,
                true,
            ),
            mic(
                "coreaudio:bi-1",
                "MacBook Air Mic",
                MicTransport::BuiltIn,
                false,
            ),
        ];
        let sel = select_input_device(&devs, None, Some("coreaudio:bt-1")).unwrap();
        assert_eq!(sel.id, "coreaudio:bt-1");
        assert!(!sel.avoided_bluetooth);
    }

    #[test]
    fn select_input_device_honors_explicit_bt_and_recovers_from_unplugged_id() {
        let devs = vec![
            mic(
                "coreaudio:bt-1",
                "AirPods Pro",
                MicTransport::Bluetooth,
                true,
            ),
            mic(
                "coreaudio:bi-1",
                "MacBook Air Mic",
                MicTransport::BuiltIn,
                true,
            ),
        ];
        let explicit_bt =
            select_input_device(&devs, Some("coreaudio:bt-1"), Some("coreaudio:bi-1")).unwrap();
        assert_eq!(explicit_bt.id, "coreaudio:bt-1");
        assert!(!explicit_bt.avoided_bluetooth);
        assert!(!explicit_bt.fell_back_from_missing);

        let missing =
            select_input_device(&devs, Some("coreaudio:usb-gone"), Some("coreaudio:bi-1")).unwrap();
        assert_eq!(missing.id, "coreaudio:bi-1");
        assert!(missing.fell_back_from_missing);
    }

    #[test]
    fn select_input_device_keeps_non_bt_default_and_prefers_builtin_when_no_default() {
        let devs = vec![
            mic(
                "coreaudio:bt-1",
                "AirPods Pro",
                MicTransport::Bluetooth,
                true,
            ),
            mic("coreaudio:usb-1", "USB Mic", MicTransport::Other, true),
            mic(
                "coreaudio:bi-1",
                "MacBook Air Mic",
                MicTransport::BuiltIn,
                true,
            ),
        ];
        let usb = select_input_device(&devs, None, Some("coreaudio:usb-1")).unwrap();
        assert_eq!(usb.id, "coreaudio:usb-1");
        assert!(!usb.avoided_bluetooth);

        let no_default = select_input_device(&devs, None, None).unwrap();
        assert_eq!(no_default.id, "coreaudio:bi-1");
    }
}
