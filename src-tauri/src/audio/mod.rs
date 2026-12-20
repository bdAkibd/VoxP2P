pub mod capture;
pub mod codec;
pub mod mixer;
pub mod playback;
mod activation;
mod resample;
mod stream;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

pub use capture::*;
pub(crate) use activation::ActivationMode;
pub use codec::*;
pub use mixer::*;
pub use playback::*;

use serde::{Deserialize, Serialize};

use crate::ipc::events::EVENT_AUDIO_LEVELS;
use crate::network::room::AudioPacket;
use crate::storage::db::Database;

pub type AudioLevelsCallback = Arc<dyn Fn(&HashMap<String, f32>) + Send + Sync>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioDevicesResponse {
    pub input_devices: Vec<AudioDeviceInfo>,
    pub output_devices: Vec<AudioDeviceInfo>,
}

/// Central audio manager coordinating microphone capture, per-peer mixing,
/// hardware playback, throttled 50ms volume levels emission, and 30ms local input meter.
pub struct AudioManager {
    pub capture: Arc<Mutex<AudioCapturePipeline>>,
    pub playback: Arc<Mutex<AudioPlaybackPipeline>>,
    pub mixer: Arc<AudioMixer>,
    pub db: Database,
    levels_callback: Option<AudioLevelsCallback>,
    local_level_callback: Option<Arc<dyn Fn(f32, f32) + Send + Sync>>,
    app_handle: Option<tauri::AppHandle>,
    is_running: Arc<AtomicBool>,
    recovery_generation: AtomicU64,
    levels_cancel: Arc<AtomicBool>,
    is_mic_test_active: Arc<AtomicBool>,
    is_meter_active: Arc<AtomicBool>,
    is_room_active: Arc<AtomicBool>,
    local_node_id: Arc<RwLock<String>>,
}

impl AudioManager {
    pub fn new(db: Database, app_handle: Option<tauri::AppHandle>) -> Arc<Self> {
        let levels_cb: Option<AudioLevelsCallback> = app_handle.as_ref().map(|app| {
            let app_handle = app.clone();
            let cb: AudioLevelsCallback = Arc::new(move |levels: &HashMap<String, f32>| {
                use tauri::Emitter;
                let _ = app_handle.emit(EVENT_AUDIO_LEVELS, levels);
            });
            cb
        });
        Self::with_options(db, levels_cb, None, app_handle)
    }

    pub fn with_callback(
        db: Database,
        levels_cb: Option<AudioLevelsCallback>,
    ) -> Arc<Self> {
        Self::with_options(db, levels_cb, None, None)
    }

    pub fn with_options(
        db: Database,
        levels_cb: Option<AudioLevelsCallback>,
        local_level_cb: Option<Arc<dyn Fn(f32, f32) + Send + Sync>>,
        app_handle: Option<tauri::AppHandle>,
    ) -> Arc<Self> {
        let capture_pipeline = AudioCapturePipeline::new(AudioCaptureConfig::default());
        let mixer = Arc::new(AudioMixer::new());

        let mixer_loopback = mixer.clone();
        capture_pipeline.set_loopback_sender(Some(Arc::new(move |samples: &[f32]| {
            mixer_loopback.push_loopback_samples(samples);
        })));

        let playback_pipeline =
            AudioPlaybackPipeline::new(AudioPlaybackConfig::default(), mixer.clone());

        Arc::new(Self {
            capture: Arc::new(Mutex::new(capture_pipeline)),
            playback: Arc::new(Mutex::new(playback_pipeline)),
            mixer,
            db,
            levels_callback: levels_cb,
            local_level_callback: local_level_cb,
            app_handle,
            is_running: Arc::new(AtomicBool::new(false)),
            recovery_generation: AtomicU64::new(0),
            levels_cancel: Arc::new(AtomicBool::new(false)),
            is_mic_test_active: Arc::new(AtomicBool::new(false)),
            is_meter_active: Arc::new(AtomicBool::new(false)),
            is_room_active: Arc::new(AtomicBool::new(false)),
            local_node_id: Arc::new(RwLock::new("local_node".to_string())),
        })
    }

    pub fn set_local_node_id(&self, node_id: &str) {
        {
            let mut id = self.local_node_id.write().unwrap();
            *id = node_id.to_string();
        }
        if let Ok(cap) = self.capture.lock() {
            cap.set_local_node_id(node_id.to_string());
        }
    }

    pub fn get_local_node_id(&self) -> String {
        let id = self.local_node_id.read().unwrap();
        id.clone()
    }

    pub fn set_packet_sender(&self, sender: Option<AudioPacketSender>) {
        if let Ok(cap) = self.capture.lock() {
            self.is_room_active.store(sender.is_some(), Ordering::Release);
            cap.set_packet_sender(sender);
        }
        self.refresh_stream_demand();
    }

    fn wants_playback(&self) -> bool {
        self.is_room_active.load(Ordering::Acquire) || self.is_mic_test_active.load(Ordering::Acquire)
    }

    fn wants_capture(&self) -> bool {
        self.wants_playback() || self.is_meter_active.load(Ordering::Acquire)
    }

    fn refresh_stream_demand(&self) {
        let generation = self.recovery_generation.load(Ordering::Acquire);
        for error in self.recover_streams(false, generation).into_iter().flatten() {
            tracing::warn!("Audio device: {error}");
        }
    }

    /// Starts stream recovery and level reporting. Hardware starts on demand.
    pub fn start(self: &Arc<Self>) -> Result<(), String> {
        if self.is_running.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let generation = self.recovery_generation.fetch_add(1, Ordering::AcqRel) + 1;
        for error in self.recover_streams(false, generation).into_iter().flatten() {
            tracing::warn!("Audio startup: {error}");
        }

        self.levels_cancel.store(false, Ordering::Release);
        self.spawn_levels_task();
        self.spawn_local_level_task();
        self.spawn_stream_recovery(generation);
        Ok(())
    }

    /// Retries unavailable streams, including after Android grants microphone permission.
    pub fn ensure_streams_started(self: &Arc<Self>) -> Result<(), String> {
        if !self.is_running.load(Ordering::Acquire) {
            return self.start();
        }

        let generation = self.recovery_generation.load(Ordering::Acquire);
        for error in self.recover_streams(false, generation).into_iter().flatten() {
            tracing::warn!("Audio restart: {error}");
        }
        Ok(())
    }

    fn recover_streams(&self, check_device: bool, generation: u64) -> [Option<String>; 2] {
        let active = || self.is_running.load(Ordering::Acquire)
            && self.recovery_generation.load(Ordering::Acquire) == generation;
        let capture_error = self.capture.lock().ok().and_then(|mut capture| {
            if !active() {
                return None;
            }
            if self.wants_capture() {
                capture.recover_stream(check_device).err()
            } else {
                capture.stop();
                None
            }
        });
        let playback_error = self.playback.lock().ok().and_then(|mut playback| {
            if !active() {
                return None;
            }
            if self.wants_playback() {
                playback.recover_stream(check_device).err()
            } else {
                playback.stop();
                None
            }
        });
        [capture_error, playback_error]
    }

    fn spawn_stream_recovery(self: &Arc<Self>, generation: u64) {
        let manager = Arc::downgrade(self);
        let task = async move {
            let mut last_errors = [None, None];
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let Some(manager) = manager.upgrade() else { break };
                if !manager.is_running.load(Ordering::Acquire)
                    || manager.recovery_generation.load(Ordering::Acquire) != generation
                {
                    break;
                }
                let Ok(errors) = tokio::task::spawn_blocking(move || manager.recover_streams(true, generation)).await else {
                    break;
                };
                for (previous, current) in last_errors.iter_mut().zip(errors) {
                    if *previous != current {
                        if let Some(error) = &current {
                            tracing::warn!("Audio recovery: {error}");
                        }
                        *previous = current;
                    }
                }
            }
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(task);
        } else {
            tauri::async_runtime::spawn(task);
        }
    }

    /// Spawns background Tokio task that samples RMS volume levels every 50ms and emits `audio://levels`.
    fn spawn_levels_task(self: &Arc<Self>) {
        let levels_cancel = self.levels_cancel.clone();
        let capture = self.capture.clone();
        let mixer = self.mixer.clone();
        let local_node_id = self.local_node_id.clone();
        let levels_cb = self.levels_callback.clone();
        let is_room = self.is_room_active.clone();
        let is_meter = self.is_meter_active.clone();

        let task_fn = async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_millis(50));
            while !levels_cancel.load(Ordering::Acquire) {
                interval.tick().await;
                if !is_room.load(Ordering::Acquire) && !is_meter.load(Ordering::Acquire) {
                    continue;
                }

                let mut levels_map = HashMap::new();

                // 1. Local microphone volume level
                let local_id = {
                    let id = local_node_id.read().unwrap();
                    id.clone()
                };
                let mic_level = if let Ok(cap) = capture.lock() {
                    cap.get_mic_level()
                } else {
                    0.0
                };
                levels_map.insert(local_id, mic_level);

                // 2. Active peer volume levels from mixer
                let peer_levels = mixer.get_peer_levels();
                for (node_id, level) in peer_levels {
                    levels_map.insert(node_id, level);
                }

                // 3. Emit via callback closure if provided
                if let Some(ref cb) = levels_cb {
                    cb(&levels_map);
                }
            }
        };

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(task_fn);
        } else {
            tauri::async_runtime::spawn(task_fn);
        }
    }

    /// Spawns background Tokio task running every 30ms that samples local microphone RMS,
    /// converts to dB and percent, and emits `audio://local-input-level`.
    fn spawn_local_level_task(self: &Arc<Self>) {
        let cancel = self.levels_cancel.clone();
        let capture = self.capture.clone();
        let is_mic_test = self.is_mic_test_active.clone();
        let is_meter = self.is_meter_active.clone();
        let app_handle = self.app_handle.clone();
        let local_cb = self.local_level_callback.clone();

        let task_fn = async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_millis(30));
            while !cancel.load(Ordering::Acquire) {
                interval.tick().await;

                if is_mic_test.load(Ordering::Acquire) || is_meter.load(Ordering::Acquire) {
                    let rms = if let Ok(cap) = capture.lock() {
                        cap.get_test_mic_level()
                    } else {
                        0.0
                    };

                    let db = if rms > 1e-5 {
                        (20.0 * rms.log10()).max(-60.0)
                    } else {
                        -60.0
                    };
                    let percent = ((db + 60.0) / 60.0 * 100.0).clamp(0.0, 100.0);

                    if let Some(ref cb) = local_cb {
                        cb(db, percent);
                    }

                    if let Some(ref app) = app_handle {
                        use tauri::Emitter;
                        let _ = app.emit(
                            crate::ipc::events::EVENT_LOCAL_INPUT_LEVEL,
                            crate::ipc::events::LocalInputLevelPayload { db, percent },
                        );
                    }
                }
            }
        };

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(task_fn);
        } else {
            tauri::async_runtime::spawn(task_fn);
        }
    }


    pub fn stop(&self) {
        tracing::info!("Stopping AudioManager");
        self.is_running.store(false, Ordering::Release);
        self.levels_cancel.store(true, Ordering::Release);

        if let Ok(mut cap) = self.capture.lock() {
            cap.stop();
        }
        if let Ok(mut play) = self.playback.lock() {
            play.stop();
        }
    }

    pub fn set_input_device(&self, name: Option<&str>) -> Result<(), String> {
        let mut cap = self
            .capture
            .lock()
            .map_err(|e| format!("Capture lock poisoned: {e}"))?;
        let changed = cap.config.read().map_err(|error| error.to_string())?.device_id.as_deref() != name;
        if self.is_running.load(Ordering::Acquire) && self.wants_capture()
            && (changed || !cap.is_running())
            && let Err(error) = cap.start(name)
        {
            let _ = cap.recover_stream(false);
            return Err(error);
        }
        cap.config.write().map_err(|error| error.to_string())?.device_id = name.map(str::to_owned);
        Ok(())
    }

    pub fn set_output_device(&self, name: Option<&str>) -> Result<(), String> {
        let mut play = self
            .playback
            .lock()
            .map_err(|e| format!("Playback lock poisoned: {e}"))?;
        let changed = play.config.read().map_err(|error| error.to_string())?.device_id.as_deref() != name;
        if self.is_running.load(Ordering::Acquire) && self.wants_playback()
            && (changed || !play.is_running())
            && let Err(error) = play.start(name)
        {
            let _ = play.recover_stream(false);
            return Err(error);
        }
        play.config.write().map_err(|error| error.to_string())?.device_id = name.map(str::to_owned);
        Ok(())
    }

    pub fn set_mute(&self, muted: bool) {
        if let Ok(cap) = self.capture.lock() {
            cap.set_muted(muted);
        }
    }

    pub fn is_muted(&self) -> bool {
        if let Ok(cap) = self.capture.lock() {
            cap.is_muted()
        } else {
            false
        }
    }

    pub(crate) fn set_activation_mode(&self, mode: ActivationMode) {
        if let Ok(capture) = self.capture.lock() {
            capture.set_activation_mode(mode);
        }
    }

    pub(crate) fn set_push_to_talk_held(&self, held: bool) {
        if let Ok(capture) = self.capture.lock() {
            capture.set_push_to_talk_held(held);
        }
    }

    pub fn set_deafen(&self, deafened: bool) {
        if let Ok(play) = self.playback.lock() {
            play.set_deafened(deafened);
        }
        self.mixer.set_deafened(deafened);
    }

    pub fn is_deafened(&self) -> bool {
        self.mixer.is_deafened()
    }

    pub fn set_peer_volume(&self, node_id: &str, volume: f32) -> Result<(), String> {
        let clamped = volume.clamp(0.0, 2.0);
        self.mixer.add_or_update_peer(node_id, clamped)?;

        // Persist to contacts SQLite database table
        if let Err(e) = self.db.update_contact_volume(node_id, clamped as f64) {
            tracing::warn!("Failed to persist contact volume to database: {e}");
        }

        Ok(())
    }

    pub fn get_peer_volume(&self, node_id: &str) -> Option<f32> {
        self.mixer.get_peer_volume(node_id)
    }

    pub fn remove_room_peer(&self, node_id: &str) {
        self.mixer.remove_peer(node_id);
    }

    pub fn clear_room_audio(&self) {
        self.mixer.clear_peers();
    }

    pub fn set_master_volume(&self, volume: f32) {
        if let Ok(play) = self.playback.lock() {
            play.set_volume(volume);
        }
        self.mixer.set_master_volume(volume);
    }

    pub fn get_master_volume(&self) -> f32 {
        self.mixer.get_master_volume()
    }

    pub fn set_microphone_gain(&self, gain: f32) {
        if let Ok(cap) = self.capture.lock() {
            cap.set_gain(gain);
        }
    }

    pub fn set_rnnoise(&self, enabled: bool) {
        if let Ok(cap) = self.capture.lock() {
            cap.set_noise_suppression(enabled);
        }
    }

    pub fn set_mic_test(&self, enabled: bool) {
        self.mixer.set_mic_test(enabled);
        if let Ok(cap) = self.capture.lock() {
            cap.set_mic_test(enabled);
        }
        self.is_mic_test_active.store(enabled, Ordering::Release);
        self.refresh_stream_demand();
    }

    pub fn is_mic_test_active(&self) -> bool {
        self.is_mic_test_active.load(Ordering::Acquire)
    }

    pub fn set_meter_active(&self, active: bool) {
        self.is_meter_active.store(active, Ordering::Release);
        self.refresh_stream_demand();
    }

    pub fn is_meter_active(&self) -> bool {
        self.is_meter_active.load(Ordering::Acquire)
    }

    pub fn set_vad_threshold(&self, threshold: f32) {
        if let Ok(cap) = self.capture.lock() {
            cap.set_vad_threshold(threshold);
        }
    }

    pub fn get_vad_threshold(&self) -> f32 {
        if let Ok(cap) = self.capture.lock() {
            cap.config.read().unwrap().voice_activation_threshold
        } else {
            0.45
        }
    }

    pub fn list_devices(&self) -> AudioDevicesResponse {
        AudioDevicesResponse {
            input_devices: list_input_devices(),
            output_devices: list_output_devices(),
        }
    }

    pub(crate) async fn initial_peer_volume(&self, peer_id: &str) -> Option<f32> {
        if self.mixer.get_peer_volume(peer_id).is_some() {
            return None;
        }
        let contact = self.db.background().get_contact(peer_id).await.ok().flatten();
        Some(contact.map_or(1.0, |contact| contact.custom_volume as f32))
    }

    pub(crate) fn handle_incoming_audio_packet(&self, packet: &AudioPacket, initial_volume: Option<f32>) -> Result<(), String> {
        if let Some(volume) = initial_volume {
            self.mixer.ensure_peer(&packet.sender_id, volume)?;
        }
        self.mixer.handle_audio_packet(packet)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn test_audio_manager_mute_deafen_and_peer_volume() {
        let db = Database::new_in_memory().unwrap();
        // Insert contact
        let contact = crate::storage::models::Contact {
            node_id: "peer_vol_test".to_string(),
            nickname: "Alice".to_string(),
            avatar_path: None,
            custom_volume: 1.0,
            last_seen: 0,
        };
        db.insert_or_update_contact(&contact).unwrap();

        let mgr = AudioManager::with_callback(db.clone(), None);

        // Initial states
        assert!(!mgr.is_muted());
        assert!(!mgr.is_deafened());

        // Toggle mute
        mgr.set_mute(true);
        assert!(mgr.is_muted());
        mgr.set_mute(false);
        assert!(!mgr.is_muted());

        // Toggle deafen
        mgr.set_deafen(true);
        assert!(mgr.is_deafened());
        mgr.set_deafen(false);
        assert!(!mgr.is_deafened());

        // Set peer volume and verify persistence to DB
        mgr.set_peer_volume("peer_vol_test", 1.6).unwrap();
        assert_eq!(mgr.get_peer_volume("peer_vol_test"), Some(1.6));

        let updated_contact = db.get_contact("peer_vol_test").unwrap().unwrap();
        assert!((updated_contact.custom_volume - 1.6).abs() < 1e-4);
    }


    #[test]
    fn test_audio_manager_devices_listing() {
        let db = Database::new_in_memory().unwrap();
        let mgr = AudioManager::with_callback(db, None);
        let devices = mgr.list_devices();
        assert!(!devices.input_devices.is_empty());
        assert!(!devices.output_devices.is_empty());
    }

    #[test]
    fn audio_device_response_contains_only_canonical_fields() {
        let response = AudioDevicesResponse {
            input_devices: Vec::new(),
            output_devices: Vec::new(),
        };
        assert_eq!(
            serde_json::to_value(response).unwrap(),
            serde_json::json!({ "input_devices": [], "output_devices": [] }),
        );
    }

    #[test]
    fn test_levels_callback_trigger() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async {
            let db = Database::new_in_memory().unwrap();
            let called = Arc::new(AtomicUsize::new(0));
            let called_clone = called.clone();

            let levels_cb: AudioLevelsCallback = Arc::new(move |levels| {
                if levels.contains_key("my_node") {
                    called_clone.fetch_add(1, Ordering::SeqCst);
                }
            });

            let mgr = AudioManager::with_callback(db, Some(levels_cb));
            mgr.set_local_node_id("my_node");
            mgr.spawn_levels_task();

            tokio::time::sleep(std::time::Duration::from_millis(70)).await;
            assert_eq!(called.load(Ordering::SeqCst), 0);
            assert!(!mgr.wants_capture());
            assert!(!mgr.wants_playback());
            mgr.set_meter_active(true);
            assert!(mgr.wants_capture());
            assert!(!mgr.wants_playback());
            tokio::time::sleep(std::time::Duration::from_millis(130)).await;

            mgr.stop();
            assert!(
                called.load(Ordering::SeqCst) >= 1,
                "Levels callback should fire at least once"
            );
        });
    }

    #[test]
    fn test_local_level_callback_and_mic_test() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async {
            let db = Database::new_in_memory().unwrap();
            let called = Arc::new(AtomicUsize::new(0));
            let called_clone = called.clone();

            let local_cb = Arc::new(move |_db: f32, _percent: f32| {
                called_clone.fetch_add(1, Ordering::SeqCst);
            });

            let mgr = AudioManager::with_options(db, None, Some(local_cb), None);
            mgr.set_mic_test(true);
            assert!(mgr.is_mic_test_active());

            mgr.spawn_local_level_task();

            // Wait 100ms (at least 2 ticks of 30ms)
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;

            mgr.stop();
            assert!(
                called.load(Ordering::SeqCst) >= 1,
                "Local input meter callback should fire when mic test is enabled"
            );
        });
    }

}
