use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use nnnoiseless::DenoiseState;
use serde::{Deserialize, Serialize};
use ringbuf::{HeapRb, traits::*};

use super::activation::{ActivationMode, TransmissionGate, TransmissionStamp};
use super::codec::{AudioEncoder, OPUS_FRAME_SAMPLES, OPUS_SAMPLE_RATE};
use super::mixer::compute_rms_level;
use super::resample::MonoResampler;
use super::stream::{Direction, StreamWorker, device_changed, needs_restart, select_device};

pub const RNNOISE_CHUNK_SAMPLES: usize = 480; // 10ms at 48kHz
pub const VAD_HANGOVER_FRAMES: u32 = 10; // 200ms hangover after speech stops

pub type AudioPacketSender = Arc<dyn Fn(u64, Vec<u8>, TransmitPermit) + Send + Sync>;
pub type AudioLoopbackSender = Arc<dyn Fn(&[f32]) + Send + Sync>;

/// Rechecked after the encoder and network queues to discard audio from a released key.
pub struct TransmitPermit {
    gate: Arc<TransmissionGate>,
    stamp: TransmissionStamp,
    is_muted: Arc<AtomicBool>,
}

impl TransmitPermit {
    pub(crate) fn is_valid(&self) -> bool {
        !self.is_muted.load(Ordering::Acquire) && self.gate.permits(self.stamp)
    }
}

/// Scale factor between our [-1, 1] float PCM and the i16 range that RNNoise (`nnnoiseless`) expects.
const RNNOISE_PCM_SCALE: f32 = 32768.0;

/// Runs one 960-sample frame through RNNoise (two 480-sample chunks). Returns the denoised frame
/// in [-1, 1] and the speech probability reported by the network.
fn denoise_frame(
    denoiser: &mut DenoiseState<'static>,
    pcm: &[f32; OPUS_FRAME_SAMPLES],
) -> ([f32; OPUS_FRAME_SAMPLES], f32) {
    let mut out = [0.0f32; OPUS_FRAME_SAMPLES];
    let mut vad_max = 0.0f32;
    let (input_chunks, _) = pcm.as_chunks::<RNNOISE_CHUNK_SAMPLES>();
    let (output_chunks, _) = out.as_chunks_mut::<RNNOISE_CHUNK_SAMPLES>();
    for (chunk_in, chunk_out) in input_chunks.iter().zip(output_chunks) {
        let mut scaled_in = [0.0f32; RNNOISE_CHUNK_SAMPLES];
        for (dst, src) in scaled_in.iter_mut().zip(chunk_in) {
            *dst = src * RNNOISE_PCM_SCALE;
        }
        let mut scaled_out = [0.0f32; RNNOISE_CHUNK_SAMPLES];
        let vad = denoiser.process_frame(&mut scaled_out, &scaled_in);
        vad_max = vad_max.max(vad);
        for (dst, src) in chunk_out.iter_mut().zip(scaled_out.iter()) {
            *dst = src / RNNOISE_PCM_SCALE;
        }
    }
    (out, vad_max)
}

/// Decides whether a frame is speech. With RNNoise the network probability is authoritative;
/// without it the energy gate is the only signal, so it must be a real energy threshold.
fn is_speech(vad_prob: f32, rms: f32, threshold: f32, rnnoise_enabled: bool) -> bool {
    if rnnoise_enabled {
        vad_prob >= threshold
    } else {
        rms >= (threshold * 0.1).max(0.001)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioCaptureConfig {
    pub device_id: Option<String>,
    pub enable_noise_suppression: bool,
    pub input_gain: f32,
    pub voice_activation_threshold: f32,
}

impl Default for AudioCaptureConfig {
    fn default() -> Self {
        Self {
            device_id: None,
            enable_noise_suppression: true,
            input_gain: 1.0,
            voice_activation_threshold: 0.45,
        }
    }
}

/// Helper to store f32 in AtomicU32
fn f32_to_atomic(val: f32) -> u32 {
    val.to_bits()
}

fn atomic_to_f32(atomic: u32) -> f32 {
    f32::from_bits(atomic)
}

/// Lists all available microphone input devices on the system.
pub fn list_input_devices() -> Vec<AudioDeviceInfo> {
    let mut result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let host = cpal::default_host();
        let default_name = host
            .default_input_device()
            .and_then(|d| d.description().map(|desc| desc.name().to_string()).ok());
        let mut devices_list = Vec::new();

        if let Ok(devices) = host.input_devices() {
            for (idx, dev) in devices.enumerate() {
                let name = dev
                    .description()
                    .map(|desc| desc.name().to_string())
                    .unwrap_or_else(|_| format!("Microphone {}", idx + 1));
                let is_default = default_name.as_deref() == Some(&name)
                    || (default_name.is_none() && idx == 0);
                devices_list.push(AudioDeviceInfo {
                    id: name.clone(),
                    name,
                    is_default,
                });
            }
        }
        devices_list
    }))
    .unwrap_or_else(|_| {
        tracing::warn!("Panic caught while enumerating input devices");
        Vec::new()
    });

    if result.is_empty() {
        result.push(AudioDeviceInfo {
            id: "default_in".to_string(),
            name: "Default System Microphone".to_string(),
            is_default: true,
        });
    }

    result
}

/// Microphone capture pipeline with RNNoise noise suppression, VAD, and Opus encoding.
pub struct AudioCapturePipeline {
    pub config: Arc<RwLock<AudioCaptureConfig>>,
    is_running: Arc<AtomicBool>,
    is_muted: Arc<AtomicBool>,
    gate: Arc<TransmissionGate>,
    mic_level: Arc<AtomicU32>,
    mic_test_level: Arc<AtomicU32>,
    is_mic_test: Arc<AtomicBool>,
    packet_seq: Arc<AtomicU64>,
    hangover_frames: Arc<AtomicU32>,
    denoise_state: Arc<Mutex<Box<DenoiseState<'static>>>>,
    encoder: Arc<Mutex<Option<AudioEncoder>>>,
    packet_sender: Arc<RwLock<Option<AudioPacketSender>>>,
    loopback_sender: Arc<RwLock<Option<AudioLoopbackSender>>>,
    local_node_id: Arc<RwLock<String>>,
    stream: Option<cpal::Stream>,
    worker: Option<StreamWorker>,
    active_device: Option<cpal::DeviceId>,
}



impl AudioCapturePipeline {
    pub fn new(config: AudioCaptureConfig) -> Self {
        let denoise_state = DenoiseState::new();
        let encoder = match AudioEncoder::new() {
            Ok(enc) => Some(enc),
            Err(e) => {
                tracing::error!("Failed to initialize AudioEncoder: {e}");
                None
            }
        };

        Self {
            config: Arc::new(RwLock::new(config)),
            is_running: Arc::new(AtomicBool::new(false)),
            is_muted: Arc::new(AtomicBool::new(false)),
            gate: Arc::new(TransmissionGate::default()),
            mic_level: Arc::new(AtomicU32::new(f32_to_atomic(0.0))),
            mic_test_level: Arc::new(AtomicU32::new(f32_to_atomic(0.0))),
            is_mic_test: Arc::new(AtomicBool::new(false)),
            packet_seq: Arc::new(AtomicU64::new(0)),
            hangover_frames: Arc::new(AtomicU32::new(0)),
            denoise_state: Arc::new(Mutex::new(denoise_state)),
            encoder: Arc::new(Mutex::new(encoder)),
            packet_sender: Arc::new(RwLock::new(None)),
            loopback_sender: Arc::new(RwLock::new(None)),
            local_node_id: Arc::new(RwLock::new("local_node".to_string())),
            stream: None,
            worker: None,
            active_device: None,
        }
    }

    pub fn set_local_node_id(&self, node_id: String) {
        let mut id = self.local_node_id.write().unwrap();
        *id = node_id;
    }

    pub fn get_local_node_id(&self) -> String {
        let id = self.local_node_id.read().unwrap();
        id.clone()
    }

    pub fn set_packet_sender(&self, sender: Option<AudioPacketSender>) {
        let mut ps = self.packet_sender.write().unwrap();
        *ps = sender;
    }

    pub fn set_loopback_sender(&self, sender: Option<AudioLoopbackSender>) {
        let mut ls = self.loopback_sender.write().unwrap();
        *ls = sender;
    }

    pub fn set_mic_test(&self, enabled: bool) {
        self.is_mic_test.store(enabled, Ordering::Release);
    }

    pub fn is_mic_test(&self) -> bool {
        self.is_mic_test.load(Ordering::Acquire)
    }

    pub fn get_test_mic_level(&self) -> f32 {
        atomic_to_f32(self.mic_test_level.load(Ordering::Acquire))
    }

    pub fn set_muted(&self, muted: bool) {
        self.is_muted.store(muted, Ordering::Release);
        if muted {
            self.gate.set_held(false);
            self.mic_level.store(f32_to_atomic(0.0), Ordering::Release);
        }
    }

    pub fn is_muted(&self) -> bool {
        self.is_muted.load(Ordering::Acquire)
    }

    pub(super) fn set_activation_mode(&self, mode: ActivationMode) {
        self.gate.set_mode(mode);
        self.hangover_frames.store(0, Ordering::Release);
    }

    pub(super) fn set_push_to_talk_held(&self, held: bool) {
        self.gate.set_held(held && !self.is_muted());
    }

    pub fn set_gain(&self, gain: f32) {
        let mut conf = self.config.write().unwrap();
        conf.input_gain = gain.clamp(0.0, 2.0);
    }

    pub fn get_gain(&self) -> f32 {
        let conf = self.config.read().unwrap();
        conf.input_gain
    }

    pub fn set_vad_threshold(&self, threshold: f32) {
        let mut conf = self.config.write().unwrap();
        conf.voice_activation_threshold = threshold.clamp(0.0, 1.0);
    }

    pub fn get_mic_level(&self) -> f32 {
        atomic_to_f32(self.mic_level.load(Ordering::Acquire))
    }

    pub fn is_running(&self) -> bool {
        self.is_running.load(Ordering::Acquire)
    }

    pub fn set_noise_suppression(&self, enabled: bool) {
        let mut conf = self.config.write().unwrap();
        conf.enable_noise_suppression = enabled;
    }

    #[cfg(test)]
    fn process_frame_dsp(
        &self,
        raw_pcm: &[f32; OPUS_FRAME_SAMPLES],
    ) -> Result<Option<(u64, Vec<u8>)>, String> {
        self.clone_dsp_handles().process_frame(raw_pcm, self.gate.stamp(), false)
    }

    /// Starts microphone capture from the chosen device (or system default).
    pub fn start(&mut self, device_name: Option<&str>) -> Result<(), String> {
        self.stop();
        let device = select_device(Direction::Input, device_name)?;
        let default_config = device.default_input_config()
            .map_err(|error| format!("Failed to get default input config: {error}"))?;
        let running = Arc::new(AtomicBool::new(true));
        let format = default_config.sample_format();
        let stream_config: cpal::StreamConfig = default_config.into();
        let (stream, worker) = match format {
            cpal::SampleFormat::F32 => self.build_stream::<f32>(&device, stream_config, &running),
            cpal::SampleFormat::I16 => self.build_stream::<i16>(&device, stream_config, &running),
            cpal::SampleFormat::U16 => self.build_stream::<u16>(&device, stream_config, &running),
            cpal::SampleFormat::I32 => self.build_stream::<i32>(&device, stream_config, &running),
            other => Err(format!("Unsupported audio sample format: {other:?}")),
        }?;
        stream.play().map_err(|error| format!("Failed to start input stream: {error}"))?;
        self.active_device = device.id().ok();
        self.is_running = running;
        self.stream = Some(stream);
        self.worker = Some(worker);
        Ok(())
    }

    fn build_stream<T>(
        &self, device: &cpal::Device, config: cpal::StreamConfig, running: &Arc<AtomicBool>,
    ) -> Result<(cpal::Stream, StreamWorker), String>
    where
        T: cpal::SizedSample,
        f32: cpal::FromSample<T>,
    {
        let channels = usize::from(config.channels);
        if channels == 0 {
            return Err("Input device reports zero channels".to_string());
        }
        let mut resampler = MonoResampler::new(config.sample_rate, OPUS_SAMPLE_RATE)?;
        let mut dsp = self.clone_dsp_handles();
        let gate = self.gate.clone();
        let mut callback_stamp = gate.stamp();
        let mut input_cursor = 0;
        let mut frame_cursor = 0;
        let mut opus_frame = [0.0; OPUS_FRAME_SAMPLES];
        let (mut producer, mut consumer) =
            HeapRb::<([f32; OPUS_FRAME_SAMPLES], TransmissionStamp)>::new(4).split();
        let worker = StreamWorker::spawn("voxp2p-encoder", move |stop| {
            while !stop.load(Ordering::Acquire) {
                if let Some((frame, stamp)) = consumer.try_pop() {
                    let _ = dsp.process_frame(&frame, stamp, true);
                } else {
                    std::thread::park();
                }
            }
        })?;
        let wake = worker.thread();
        let callback_running = running.clone();
        let error_running = running.clone();
        let stream = device.build_input_stream(
            config,
            move |data: &[T], _| {
                use cpal::Sample;
                if !callback_running.load(Ordering::Acquire) {
                    return;
                }
                let stamp = gate.stamp();
                if stamp != callback_stamp {
                    callback_stamp = stamp;
                    input_cursor = 0;
                    frame_cursor = 0;
                    resampler.reset();
                    // This device buffer may include samples recorded before the key press.
                    if stamp.mode() == ActivationMode::PushToTalk && stamp.permits_audio() {
                        return;
                    }
                }
                for frame in data.chunks_exact(channels) {
                    let sum: f32 = frame.iter().map(|sample| f32::from_sample(*sample)).sum();
                    resampler.input[input_cursor] = sum / channels as f32;
                    input_cursor += 1;
                    if input_cursor < resampler.input.len() {
                        continue;
                    }
                    input_cursor = 0;
                    let Ok(converted) = resampler.process() else {
                        callback_running.store(false, Ordering::Release);
                        return;
                    };
                    for &sample in converted {
                        opus_frame[frame_cursor] = sample;
                        frame_cursor += 1;
                        if frame_cursor == opus_frame.len() {
                            if producer.try_push((opus_frame, stamp)).is_ok() {
                                wake.unpark();
                            }
                            frame_cursor = 0;
                        }
                    }
                }
            },
            move |error| {
                if needs_restart(error.kind()) {
                    error_running.store(false, Ordering::Release);
                }
            },
            None,
        ).map_err(|error| format!("Failed to build input stream: {error}"))?;
        Ok((stream, worker))
    }

    pub(super) fn recover_stream(&mut self, check_device: bool) -> Result<(), String> {
        let name = self.config.read().map_err(|err| err.to_string())?.device_id.clone();
        if !self.is_running()
            || (check_device && device_changed(Direction::Input, name.as_deref(), self.active_device.as_ref()))
        {
            self.start(name.as_deref())?;
        }
        Ok(())
    }

    pub fn stop(&mut self) {
        self.is_running.store(false, Ordering::Release);
        self.stream = None;
        self.worker = None;
        self.active_device = None;
        self.mic_level.store(f32_to_atomic(0.0), Ordering::Release);
        self.mic_test_level.store(f32_to_atomic(0.0), Ordering::Release);
    }

    fn clone_dsp_handles(&self) -> DspHandles {
        DspHandles {
            config: self.config.clone(),
            is_muted: self.is_muted.clone(),
            gate: self.gate.clone(),
            last_stamp: None,
            mic_level: self.mic_level.clone(),
            mic_test_level: self.mic_test_level.clone(),
            is_mic_test: self.is_mic_test.clone(),
            packet_seq: self.packet_seq.clone(),
            hangover_frames: self.hangover_frames.clone(),
            denoise_state: self.denoise_state.clone(),
            encoder: self.encoder.clone(),
            packet_sender: self.packet_sender.clone(),
            loopback_sender: self.loopback_sender.clone(),
        }
    }
}

/// Lightweight handle cloneable for real-time CPAL callback closure.
struct DspHandles {
    config: Arc<RwLock<AudioCaptureConfig>>,
    is_muted: Arc<AtomicBool>,
    gate: Arc<TransmissionGate>,
    last_stamp: Option<TransmissionStamp>,
    mic_level: Arc<AtomicU32>,
    mic_test_level: Arc<AtomicU32>,
    is_mic_test: Arc<AtomicBool>,
    packet_seq: Arc<AtomicU64>,
    hangover_frames: Arc<AtomicU32>,
    denoise_state: Arc<Mutex<Box<DenoiseState<'static>>>>,
    encoder: Arc<Mutex<Option<AudioEncoder>>>,
    packet_sender: Arc<RwLock<Option<AudioPacketSender>>>,
    loopback_sender: Arc<RwLock<Option<AudioLoopbackSender>>>,
}

impl DspHandles {
    fn process_frame(
        &mut self, raw_pcm: &[f32; OPUS_FRAME_SAMPLES], stamp: TransmissionStamp, require_sender: bool,
    ) -> Result<Option<(u64, Vec<u8>)>, String> {
        let (gain, vad_threshold, enable_ns) = {
            let conf = self.config.read().unwrap();
            (conf.input_gain, conf.voice_activation_threshold, conf.enable_noise_suppression)
        };
        let is_muted = self.is_muted.load(Ordering::Acquire);
        let push_to_talk = stamp.mode() == ActivationMode::PushToTalk;
        let first_held_frame = push_to_talk && self.gate.permits(stamp) && self.last_stamp != Some(stamp);
        self.last_stamp = Some(stamp);

        let mut gained_pcm = [0.0f32; OPUS_FRAME_SAMPLES];
        for (i, sample) in raw_pcm.iter().enumerate() {
            gained_pcm[i] = sample * gain;
        }

        let (denoised_frame, vad_prob) = if enable_ns {
            let mut denoiser = match self.denoise_state.lock() {
                Ok(d) => d,
                Err(_) => return Ok(None),
            };
            if first_held_frame {
                *denoiser = DenoiseState::new();
            }
            denoise_frame(&mut denoiser, &gained_pcm)
        } else {
            (gained_pcm, 1.0)
        };


        let rms = compute_rms_level(&denoised_frame);
        self.mic_test_level.store(f32_to_atomic(rms), Ordering::Release);

        if self.is_mic_test.load(Ordering::Acquire)
            && let Some(ref sender) = *self.loopback_sender.read().unwrap()
        {
            sender(&denoised_frame);
        }

        if is_muted {
            self.mic_level.store(f32_to_atomic(0.0), Ordering::Release);
            return Ok(None);
        }

        self.mic_level.store(f32_to_atomic(rms), Ordering::Release);

        let should_transmit = if push_to_talk {
            self.hangover_frames.store(0, Ordering::Release);
            self.gate.permits(stamp)
        } else if is_speech(vad_prob, rms, vad_threshold, enable_ns) {
            self.hangover_frames
                .store(VAD_HANGOVER_FRAMES, Ordering::Release);
            true
        } else {
            let rem = self.hangover_frames.load(Ordering::Acquire);
            if rem > 0 {
                self.hangover_frames.store(rem - 1, Ordering::Release);
                true
            } else {
                false
            }
        };

        let sender = self.packet_sender.read().ok().and_then(|sender| sender.clone());
        let permit = TransmitPermit {
            gate: self.gate.clone(),
            stamp,
            is_muted: self.is_muted.clone(),
        };
        if !should_transmit || !permit.is_valid() || (require_sender && sender.is_none()) {
            return Ok(None);
        }

        let mut encoder_guard = match self.encoder.lock() {
            Ok(e) => e,
            Err(_) => return Ok(None),
        };
        let encoder = match encoder_guard.as_mut() {
            Some(enc) => enc,
            None => return Ok(None),
        };
        if first_held_frame {
            encoder.reset()?;
        }
        let opus_data = encoder.encode(&denoised_frame)?;
        if !permit.is_valid() {
            return Ok(None);
        }
        let seq = self.packet_seq.fetch_add(1, Ordering::SeqCst) + 1;

        if let Some(sender) = sender {
            if require_sender {
                sender(seq, opus_data, permit);
                return Ok(None);
            }
            sender(seq, opus_data.clone(), permit);
        }

        Ok(Some((seq, opus_data)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn energy_vad_gates_silence_and_rnnoise_uses_its_own_probability() {
        assert!(!is_speech(1.0, 0.0, 0.0, false));
        assert!(!is_speech(1.0, 0.01, 0.5, false));
        assert!(is_speech(0.0, 0.1, 0.5, false));
        assert!(!is_speech(0.1, 0.9, 0.5, true));
        assert!(is_speech(0.8, 0.01, 0.5, true));
    }

    #[test]
    fn test_list_input_devices_not_empty() {
        let devices = list_input_devices();
        assert!(!devices.is_empty(), "Should return at least 1 device");
    }

    #[test]
    fn test_dsp_mute_suppresses_transmission() {
        let pipeline = AudioCapturePipeline::new(AudioCaptureConfig::default());
        pipeline.set_muted(true);

        let tone = [0.5f32; OPUS_FRAME_SAMPLES];
        let result = pipeline.process_frame_dsp(&tone).unwrap();

        assert!(
            result.is_none(),
            "Muted mic must not produce audio packets"
        );
        assert_eq!(pipeline.get_mic_level(), 0.0);
    }

    #[test]
    fn test_dsp_speech_produces_packet() {
        let pipeline = AudioCapturePipeline::new(AudioCaptureConfig {
            voice_activation_threshold: 0.1,
            ..Default::default()
        });

        // 440Hz test sine tone
        let mut tone = [0.0f32; OPUS_FRAME_SAMPLES];
        for (i, sample) in tone.iter_mut().enumerate() {
            let t = i as f32 / 48000.0;
            *sample = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.8;
        }

        let result = pipeline.process_frame_dsp(&tone).unwrap();
        assert!(
            result.is_some(),
            "Active speech tone must produce an Opus packet"
        );
        let (seq, packet) = result.unwrap();
        assert_eq!(seq, 1);
        assert!(!packet.is_empty());
        assert!(pipeline.get_mic_level() > 0.0);
    }

    #[test]
    fn test_dsp_mic_loopback_and_test_level() {
        let pipeline = AudioCapturePipeline::new(AudioCaptureConfig::default());
        let loopback_called = Arc::new(AtomicBool::new(false));
        let loopback_clone = loopback_called.clone();

        pipeline.set_loopback_sender(Some(Arc::new(move |_samples| {
            loopback_clone.store(true, Ordering::SeqCst);
        })));

        let tone = [0.4f32; OPUS_FRAME_SAMPLES];

        // Disabled mic test: sender not called
        let _ = pipeline.process_frame_dsp(&tone);
        assert!(!loopback_called.load(Ordering::SeqCst));
        assert!(pipeline.get_test_mic_level() > 0.0);

        // Enabled mic test: sender called
        pipeline.set_mic_test(true);
        let _ = pipeline.process_frame_dsp(&tone);
        assert!(loopback_called.load(Ordering::SeqCst));
    }

    #[test]
    fn push_to_talk_bypasses_vad_only_while_held_and_respects_mute() {
        let pipeline = AudioCapturePipeline::new(AudioCaptureConfig {
            enable_noise_suppression: false,
            ..Default::default()
        });
        pipeline.set_activation_mode(ActivationMode::PushToTalk);
        let silence = [0.0; OPUS_FRAME_SAMPLES];
        let idle = pipeline.gate.stamp();
        let mut dsp = pipeline.clone_dsp_handles();
        assert!(dsp.process_frame(&silence, idle, false).unwrap().is_none());
        pipeline.set_push_to_talk_held(true);
        let held = pipeline.gate.stamp();
        assert!(dsp.process_frame(&silence, idle, false).unwrap().is_none());
        assert!(dsp.process_frame(&silence, held, false).unwrap().is_some());
        pipeline.set_muted(true);
        assert!(dsp.process_frame(&silence, held, false).unwrap().is_none());
        pipeline.set_muted(false);
        pipeline.set_push_to_talk_held(false);
        assert!(dsp.process_frame(&silence, held, false).unwrap().is_none());
        pipeline.set_activation_mode(ActivationMode::VoiceActivation);
        assert!(dsp.process_frame(&silence, pipeline.gate.stamp(), false).unwrap().is_none());
    }
}
