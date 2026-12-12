use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use serde::{Deserialize, Serialize};
use ringbuf::{HeapRb, traits::*};

use super::capture::AudioDeviceInfo;
use super::mixer::AudioMixer;
use super::codec::OPUS_SAMPLE_RATE;
use super::resample::MonoResampler;
use super::stream::{Direction, StreamWorker, device_changed, needs_restart, select_device};


#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioPlaybackConfig {
    pub device_id: Option<String>,
    pub master_volume: f32,
    pub is_deafened: bool,
}

impl Default for AudioPlaybackConfig {
    fn default() -> Self {
        Self {
            device_id: None,
            master_volume: 1.0,
            is_deafened: false,
        }
    }
}

/// Lists all available playback (speaker/headphone) output devices on the system.
pub fn list_output_devices() -> Vec<AudioDeviceInfo> {
    let mut result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let host = cpal::default_host();
        let default_name = host
            .default_output_device()
            .and_then(|d| d.description().map(|desc| desc.name().to_string()).ok());
        let mut devices_list = Vec::new();

        if let Ok(devices) = host.output_devices() {
            for (idx, dev) in devices.enumerate() {
                let name = dev
                    .description()
                    .map(|desc| desc.name().to_string())
                    .unwrap_or_else(|_| format!("Speaker {}", idx + 1));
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
        eprintln!("[VoxP2P] Panic caught while enumerating output devices");
        Vec::new()
    });

    if result.is_empty() {
        result.push(AudioDeviceInfo {
            id: "default_out".to_string(),
            name: "Default System Speaker".to_string(),
            is_default: true,
        });
    }

    result
}

/// Audio playback pipeline managing CPAL output stream and AudioMixer pull.
pub struct AudioPlaybackPipeline {
    pub config: Arc<RwLock<AudioPlaybackConfig>>,
    pub mixer: Arc<AudioMixer>,
    is_running: Arc<AtomicBool>,
    stream: Option<cpal::Stream>,
    worker: Option<StreamWorker>,
    active_device: Option<cpal::DeviceId>,
}

impl AudioPlaybackPipeline {
    pub fn new(config: AudioPlaybackConfig, mixer: Arc<AudioMixer>) -> Self {
        Self {
            config: Arc::new(RwLock::new(config)),
            mixer,
            is_running: Arc::new(AtomicBool::new(false)),
            stream: None,
            worker: None,
            active_device: None,
        }
    }

    pub fn set_volume(&self, volume: f32) {
        let mut conf = self.config.write().unwrap();
        conf.master_volume = volume.clamp(0.0, 2.0);
        self.mixer.set_master_volume(conf.master_volume);
    }

    pub fn get_volume(&self) -> f32 {
        self.mixer.get_master_volume()
    }

    pub fn set_deafened(&self, deafened: bool) {
        let mut conf = self.config.write().unwrap();
        conf.is_deafened = deafened;
        self.mixer.set_deafened(deafened);
    }

    pub fn is_deafened(&self) -> bool {
        self.mixer.is_deafened()
    }

    pub fn is_running(&self) -> bool {
        self.is_running.load(Ordering::Acquire)
    }

    /// Starts playback stream on the specified output device (or system default).
    pub fn start(&mut self, device_name: Option<&str>) -> Result<(), String> {
        self.stop();
        let device = select_device(Direction::Output, device_name)?;
        let default_config = device.default_output_config()
            .map_err(|error| format!("Failed to get default output config: {error}"))?;
        let running = Arc::new(AtomicBool::new(true));
        let format = default_config.sample_format();
        let stream_config: cpal::StreamConfig = default_config.into();
        let (stream, worker) = match format {
            cpal::SampleFormat::F32 => self.build_stream::<f32>(&device, stream_config, &running),
            cpal::SampleFormat::I16 => self.build_stream::<i16>(&device, stream_config, &running),
            cpal::SampleFormat::U16 => self.build_stream::<u16>(&device, stream_config, &running),
            cpal::SampleFormat::I32 => self.build_stream::<i32>(&device, stream_config, &running),
            other => Err(format!("Unsupported playback sample format: {other:?}")),
        }?;
        stream.play().map_err(|error| format!("Failed to start playback stream: {error}"))?;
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
        T: cpal::SizedSample + cpal::FromSample<f32>,
    {
        let channels = usize::from(config.channels);
        if channels == 0 {
            return Err("Output device reports zero channels".to_string());
        }
        let mut resampler = MonoResampler::new(OPUS_SAMPLE_RATE, config.sample_rate)?;
        let mixer = self.mixer.clone();
        let period = (config.sample_rate as usize / 200).max(1);
        let target = Arc::new(AtomicUsize::new(period * 4));
        let worker_target = target.clone();
        let (mut producer, mut consumer) = HeapRb::new(period * 40).split();
        let worker_mixer = mixer.clone();
        let worker_running = running.clone();
        let worker = StreamWorker::spawn("voxp2p-mixer", move |stop| {
            let mut peer_levels = HashMap::new();
            let mut was_deafened = false;
            while !stop.load(Ordering::Acquire) && worker_running.load(Ordering::Acquire) {
                if producer.occupied_len() >= worker_target.load(Ordering::Relaxed) {
                    std::thread::park();
                    continue;
                }
                let deafened = worker_mixer.is_deafened();
                if deafened != was_deafened {
                    resampler.reset();
                    was_deafened = deafened;
                }
                peer_levels.clear();
                worker_mixer.mix_output(&mut resampler.input, &mut peer_levels);
                let Ok(samples) = resampler.process() else {
                    worker_running.store(false, Ordering::Release);
                    break;
                };
                producer.push_slice(samples);
            }
        })?;
        let wake = worker.thread();
        let callback_running = running.clone();
        let error_running = running.clone();
        let stream = device.build_output_stream(
            config,
            move |data: &mut [T], _| {
                target.fetch_max((data.len() / channels + period).min(period * 38), Ordering::Relaxed);
                if !callback_running.load(Ordering::Acquire) {
                    data.fill(T::EQUILIBRIUM);
                    return;
                }
                let deafened = mixer.is_deafened();
                if deafened {
                    consumer.clear();
                    data.fill(T::EQUILIBRIUM);
                    wake.unpark();
                    return;
                }
                let mut frames = data.chunks_exact_mut(channels);
                for frame in frames.by_ref() {
                    let sample = consumer.try_pop().unwrap_or(0.0);
                    // CPAL integer conversions use the half-open normalized PCM range.
                    frame.fill(T::from_sample(sample.clamp(-1.0, 1.0 - f32::EPSILON / 2.0)));
                }
                frames.into_remainder().fill(T::EQUILIBRIUM);
                wake.unpark();
            },
            move |error| {
                if needs_restart(error.kind()) {
                    error_running.store(false, Ordering::Release);
                }
            },
            None,
        ).map_err(|error| format!("Failed to build playback stream: {error}"))?;
        Ok((stream, worker))
    }

    pub(super) fn recover_stream(&mut self, check_device: bool) -> Result<(), String> {
        let name = self.config.read().map_err(|err| err.to_string())?.device_id.clone();
        if !self.is_running()
            || (check_device && device_changed(Direction::Output, name.as_deref(), self.active_device.as_ref()))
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_list_output_devices_not_empty() {
        let devices = list_output_devices();
        assert!(!devices.is_empty(), "Should return at least 1 output device");
    }

    #[test]
    fn test_playback_volume_and_deafen_flags() {
        let mixer = Arc::new(AudioMixer::new());
        let pipeline = AudioPlaybackPipeline::new(AudioPlaybackConfig::default(), mixer.clone());

        assert_eq!(pipeline.get_volume(), 1.0);
        assert!(!pipeline.is_deafened());

        pipeline.set_volume(1.8);
        assert_eq!(pipeline.get_volume(), 1.8);
        assert_eq!(mixer.get_master_volume(), 1.8);

        pipeline.set_deafened(true);
        assert!(pipeline.is_deafened());
        assert!(mixer.is_deafened());
    }
}
