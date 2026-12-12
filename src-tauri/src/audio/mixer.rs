use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use ringbuf::traits::*;
use ringbuf::HeapRb;
use serde::{Deserialize, Serialize};

use super::codec::{AudioDecoder, OPUS_FRAME_SAMPLES, OPUS_FRAME_SIZE_MS};
use crate::network::room::AudioPacket;

pub const LOOPBACK_BUFFER_CAPACITY: usize = OPUS_FRAME_SAMPLES * 10; // 9600 samples (200ms)
pub const MAX_MIXER_PEERS: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerVolumeLevel {
    pub node_id: String,
    pub volume_level: f32, // RMS level in [0.0, 1.0]
}

/// Helper to store f32 in AtomicU32
fn f32_to_atomic(val: f32) -> u32 {
    val.to_bits()
}

fn atomic_to_f32(atomic: u32) -> f32 {
    f32::from_bits(atomic)
}

/// Computes the Root-Mean-Square (RMS) volume level of a PCM audio buffer.
pub fn compute_rms_level(buffer: &[f32]) -> f32 {
    if buffer.is_empty() {
        return 0.0;
    }
    let sum_sq: f32 = buffer.iter().map(|&s| s * s).sum();
    (sum_sq / buffer.len() as f32).sqrt().min(1.0)
}

/// Jitter buffer and dedicated Opus decoder for a single remote peer.
pub struct PeerJitterBuffer {
    pub node_id: String,
    volume: AtomicU32,
    is_muted: AtomicBool,
    playout: Mutex<PeerPlayout>,
}

const FRAME_TIME: Duration = Duration::from_millis(OPUS_FRAME_SIZE_MS as u64);
const MIN_DELAY_FRAMES: usize = 2;
const MAX_DELAY_FRAMES: usize = 6;
const MAX_PENDING_FRAMES: usize = 12;

struct PeerPlayout {
    decoder: AudioDecoder,
    session: Option<u64>,
    pending: HashMap<u32, Vec<u8>>,
    last_arrival: Option<(u32, Instant)>,
    first_arrival: Option<Instant>,
    jitter_ms: f64,
    next_seq: Option<u32>,
    last_played: Option<u32>,
    frame: [f32; OPUS_FRAME_SAMPLES],
    cursor: usize,
}

fn sequence_distance(a: u32, b: u32) -> i32 {
    a.wrapping_sub(b) as i32
}

impl PeerPlayout {
    fn reset_queue(&mut self) {
        self.pending.clear();
        self.first_arrival = None;
        self.last_arrival = None;
        self.next_seq = None;
        self.cursor = OPUS_FRAME_SAMPLES;
    }

    fn delay_frames(&self) -> usize {
        (MIN_DELAY_FRAMES + (4.0 * self.jitter_ms / FRAME_TIME.as_millis() as f64).ceil() as usize)
            .min(MAX_DELAY_FRAMES)
    }

    fn enqueue(&mut self, session: u64, seq: u32, opus: &[u8], now: Instant) -> Result<(), String> {
        if self.session.is_some_and(|current| session < current) {
            return Ok(());
        }
        if self.session != Some(session) {
            self.decoder.reset()?;
            self.reset_queue();
            self.last_played = None;
            self.jitter_ms = 0.0;
            self.session = Some(session);
        }
        if self.pending.contains_key(&seq)
            || self.last_played.is_some_and(|last| sequence_distance(seq, last) <= 0)
        {
            return Ok(());
        }

        if let Some((prev_seq, prev_time)) = self.last_arrival {
            let distance = sequence_distance(seq, prev_seq);
            let elapsed = now.saturating_duration_since(prev_time);
            if distance < -(MAX_PENDING_FRAMES as i32) {
                return Ok(());
            }
            if distance > 0 {
                if distance as usize > MAX_PENDING_FRAMES
                    || self.pending.len() >= MAX_PENDING_FRAMES
                {
                    self.reset_queue();
                    self.decoder.reset()?;
                } else if elapsed < FRAME_TIME * MAX_PENDING_FRAMES as u32 {
                    let actual_ms = elapsed.as_secs_f64() * 1000.0;
                    let nominal_ms = f64::from(distance) * FRAME_TIME.as_millis() as f64;
                    self.jitter_ms += ((actual_ms - nominal_ms).abs() - self.jitter_ms) / 16.0;
                }
                self.last_arrival = Some((seq, now));
            }
        } else {
            self.last_arrival = Some((seq, now));
        }
        if self.pending.len() < MAX_PENDING_FRAMES {
            self.pending.insert(seq, opus.to_vec());
            self.first_arrival.get_or_insert(now);
        }
        Ok(())
    }

    fn decode_next(&mut self, now: Instant) -> bool {
        if self.pending.is_empty() {
            self.next_seq = None;
            self.first_arrival = None;
            return false;
        }
        let seq = if let Some(seq) = self.next_seq {
            seq
        } else {
            let Some(first) = self.first_arrival else { return false };
            if now.saturating_duration_since(first) < FRAME_TIME * self.delay_frames() as u32 {
                return false;
            }
            // All queued sequences are within a short window, including across u32 wrap.
            *self.pending.keys().reduce(|a, b| {
                if sequence_distance(*a, *b) <= 0 { a } else { b }
            }).expect("playout queue is nonempty")
        };
        let packet = self.pending.remove(&seq);
        self.frame.fill(0.0);
        let decoded = self.decoder.decode(packet.as_deref(), &mut self.frame, false);
        if decoded.is_err() && packet.is_some() {
            let _ = self.decoder.decode(None, &mut self.frame, false);
        }
        self.last_played = Some(seq);
        self.next_seq = Some(seq.wrapping_add(1));
        self.cursor = 0;
        true
    }
}

impl PeerJitterBuffer {
    pub fn new(node_id: &str, initial_volume: f32) -> Result<Self, String> {
        Ok(Self {
            node_id: node_id.to_string(),
            volume: AtomicU32::new(f32_to_atomic(initial_volume.clamp(0.0, 2.0))),
            is_muted: AtomicBool::new(false),
            playout: Mutex::new(PeerPlayout {
                decoder: AudioDecoder::new()?,
                session: None,
                pending: HashMap::with_capacity(MAX_PENDING_FRAMES),
                last_arrival: None,
                first_arrival: None,
                jitter_ms: 0.0,
                next_seq: None,
                last_played: None,
                frame: [0.0; OPUS_FRAME_SAMPLES],
                cursor: OPUS_FRAME_SAMPLES,
            }),
        })
    }

    pub fn set_volume(&self, volume: f32) {
        self.volume
            .store(f32_to_atomic(volume.clamp(0.0, 2.0)), Ordering::Release);
    }

    pub fn get_volume(&self) -> f32 {
        atomic_to_f32(self.volume.load(Ordering::Acquire))
    }

    pub fn set_muted(&self, muted: bool) {
        self.is_muted.store(muted, Ordering::Release);
    }

    pub fn is_muted(&self) -> bool {
        self.is_muted.load(Ordering::Acquire)
    }

    pub fn handle_packet(&self, session: u64, seq: u64, opus_data: &[u8]) -> Result<(), String> {
        self.playout.lock().map_err(|error| error.to_string())?
            .enqueue(session, seq as u32, opus_data, Instant::now())
    }

    pub fn pull_samples(&self, out: &mut [f32]) -> f32 {
        self.pull_samples_at(out, Instant::now())
    }

    fn pull_samples_at(&self, mut out: &mut [f32], now: Instant) -> f32 {
        out.fill(0.0);
        let Ok(mut playout) = self.playout.lock() else { return 0.0 };
        let total = out.len();
        let mut energy = 0.0;
        while !out.is_empty() {
            if playout.cursor == OPUS_FRAME_SAMPLES && !playout.decode_next(now) {
                break;
            }
            let count = out.len().min(OPUS_FRAME_SAMPLES - playout.cursor);
            let samples = &playout.frame[playout.cursor..playout.cursor + count];
            out[..count].copy_from_slice(samples);
            energy += samples.iter().map(|sample| sample * sample).sum::<f32>();
            playout.cursor += count;
            out = &mut out[count..];
        }
        if total == 0 { 0.0 } else { (energy / total as f32).sqrt().min(1.0) }
    }

    pub fn clear(&self) {
        if let Ok(mut playout) = self.playout.lock() {
            playout.reset_queue();
        }
    }
}

/// Multi-peer PCM audio mixer with per-peer jitter buffering, volume multipliers, and soft clipping.
pub struct AudioMixer {
    peers: Arc<RwLock<HashMap<String, Arc<PeerJitterBuffer>>>>,
    latest_peer_levels: Arc<RwLock<HashMap<String, f32>>>,
    master_volume: AtomicU32,
    is_deafened: AtomicBool,
    is_mic_test_enabled: Arc<AtomicBool>,
    loopback_producer: Mutex<ringbuf::HeapProd<f32>>,
    loopback_consumer: Mutex<ringbuf::HeapCons<f32>>,
}

impl Default for AudioMixer {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioMixer {
    pub fn new() -> Self {
        let rb = HeapRb::<f32>::new(LOOPBACK_BUFFER_CAPACITY);
        let (loopback_producer, loopback_consumer) = rb.split();

        Self {
            peers: Arc::new(RwLock::new(HashMap::new())),
            latest_peer_levels: Arc::new(RwLock::new(HashMap::new())),
            master_volume: AtomicU32::new(f32_to_atomic(1.0)),
            is_deafened: AtomicBool::new(false),
            is_mic_test_enabled: Arc::new(AtomicBool::new(false)),
            loopback_producer: Mutex::new(loopback_producer),
            loopback_consumer: Mutex::new(loopback_consumer),
        }
    }

    pub fn set_mic_test(&self, enabled: bool) {
        self.is_mic_test_enabled.store(enabled, Ordering::Release);
        if !enabled {
            if let Ok(mut cons) = self.loopback_consumer.lock() {
                cons.clear();
            }
        }
    }

    pub fn is_mic_test_enabled(&self) -> bool {
        self.is_mic_test_enabled.load(Ordering::Acquire)
    }

    pub fn push_loopback_samples(&self, samples: &[f32]) {
        if !self.is_mic_test_enabled() {
            return;
        }
        if let Ok(mut prod) = self.loopback_producer.lock() {
            if prod.vacant_len() < samples.len() {
                if let Ok(mut cons) = self.loopback_consumer.lock() {
                    let overflow = samples.len().saturating_sub(prod.vacant_len());
                    let _ = cons.skip(overflow);
                }
            }
            let _ = prod.push_slice(samples);
        }
    }

    pub fn get_peer_levels(&self) -> HashMap<String, f32> {
        let levels = self.latest_peer_levels.read().unwrap();
        levels.clone()
    }


    pub fn set_master_volume(&self, volume: f32) {
        self.master_volume
            .store(f32_to_atomic(volume.clamp(0.0, 2.0)), Ordering::Release);
    }

    pub fn get_master_volume(&self) -> f32 {
        atomic_to_f32(self.master_volume.load(Ordering::Acquire))
    }

    pub fn set_deafened(&self, deafened: bool) {
        self.is_deafened.store(deafened, Ordering::Release);
    }

    pub fn is_deafened(&self) -> bool {
        self.is_deafened.load(Ordering::Acquire)
    }

    pub fn add_or_update_peer(
        &self,
        node_id: &str,
        initial_volume: f32,
    ) -> Result<Arc<PeerJitterBuffer>, String> {
        let peer = self.ensure_peer(node_id, initial_volume)?;
        peer.set_volume(initial_volume);
        Ok(peer)
    }

    pub(crate) fn ensure_peer(&self, node_id: &str, initial_volume: f32) -> Result<Arc<PeerJitterBuffer>, String> {
        let mut peers = self.peers.write().map_err(|error| error.to_string())?;
        if let Some(peer) = peers.get(node_id) {
            return Ok(peer.clone());
        }
        if peers.len() >= MAX_MIXER_PEERS {
            return Err(format!("mixer peer limit of {MAX_MIXER_PEERS} reached"));
        }
        let peer = Arc::new(PeerJitterBuffer::new(node_id, initial_volume)?);
        peers.insert(node_id.to_string(), peer.clone());
        Ok(peer)
    }

    pub fn remove_peer(&self, node_id: &str) {
        self.peers.write().unwrap().remove(node_id);
        self.latest_peer_levels.write().unwrap().remove(node_id);
    }

    pub fn clear_peers(&self) {
        self.peers.write().unwrap().clear();
        self.latest_peer_levels.write().unwrap().clear();
    }

    pub fn set_peer_volume(&self, node_id: &str, volume: f32) {
        let peers = self.peers.read().unwrap();
        if let Some(peer) = peers.get(node_id) {
            peer.set_volume(volume);
        }
    }

    pub fn get_peer_volume(&self, node_id: &str) -> Option<f32> {
        let peers = self.peers.read().unwrap();
        peers.get(node_id).map(|p| p.get_volume())
    }

    pub fn set_peer_muted(&self, node_id: &str, muted: bool) {
        let peers = self.peers.read().unwrap();
        if let Some(peer) = peers.get(node_id) {
            peer.set_muted(muted);
        }
    }

    /// Handles an incoming network audio packet, automatically routing to the peer's jitter buffer.
    pub fn handle_audio_packet(&self, packet: &AudioPacket) -> Result<(), String> {
        let peer = {
            let peers = self.peers.read().unwrap();
            peers.get(&packet.sender_id).cloned()
        };

        let peer = match peer {
            Some(p) => p,
            None => self.add_or_update_peer(&packet.sender_id, 1.0)?,
        };

        peer.handle_packet(packet.session, packet.seq, &packet.opus_data)
    }

    /// Mixes all active peers' PCM buffers into `output` with soft-clipping protection.
    /// Updates `peer_levels` with RMS volume levels for speaking rings.
    pub fn mix_output(&self, output: &mut [f32], peer_levels: &mut HashMap<String, f32>) {
        if self.is_deafened() {
            output.fill(0.0);
            // Drain buffers so latency does not build up while deafened
            let peers = self.peers.read().unwrap();
            for (node_id, peer) in peers.iter() {
                peer.clear();
                peer_levels.insert(node_id.clone(), 0.0);
            }
            if let Ok(mut cons) = self.loopback_consumer.lock() {
                cons.clear();
            }
            return;
        }

        output.fill(0.0);
        let master_gain = self.get_master_volume();

        // Snapshot peers to minimize read-lock duration
        let peer_list: Vec<Arc<PeerJitterBuffer>> = {
            let peers = self.peers.read().unwrap();
            peers.values().cloned().collect()
        };

        let mut scratch = vec![0.0f32; output.len()];

        for peer in peer_list {
            let rms = peer.pull_samples(&mut scratch);
            peer_levels.insert(peer.node_id.clone(), rms);

            if !peer.is_muted() {
                let peer_gain = peer.get_volume() * master_gain;
                for i in 0..output.len() {
                    output[i] += scratch[i] * peer_gain;
                }
            }
        }

        // Mix in microphone loopback test samples if enabled
        if self.is_mic_test_enabled() {
            let mut loopback_scratch = vec![0.0f32; output.len()];
            if let Ok(mut cons) = self.loopback_consumer.lock() {
                let read = cons.pop_slice(&mut loopback_scratch);
                for i in 0..read {
                    output[i] += loopback_scratch[i] * master_gain;
                }
            }
        }

        // Apply tanh soft clipping to prevent harsh digital distortion
        for sample in output.iter_mut() {
            *sample = sample.tanh();
        }

        if let Ok(mut latest) = self.latest_peer_levels.write() {
            *latest = peer_levels.clone();
        }
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::codec::AudioEncoder;

    #[test]
    fn test_peer_volume_and_mute() {
        let peer = PeerJitterBuffer::new("peer1", 1.0).unwrap();
        assert_eq!(peer.get_volume(), 1.0);
        assert!(!peer.is_muted());

        peer.set_volume(1.75);
        assert_eq!(peer.get_volume(), 1.75);

        peer.set_volume(2.5); // clamps to 2.0
        assert_eq!(peer.get_volume(), 2.0);

        peer.set_muted(true);
        assert!(peer.is_muted());
    }

    #[test]
    fn test_mixer_output_and_soft_clipping() {
        let mixer = AudioMixer::new();
        let peer_a = mixer.add_or_update_peer("peer_a", 1.0).unwrap();
        let peer_b = mixer.add_or_update_peer("peer_b", 1.5).unwrap();

        let mut encoder = AudioEncoder::new().unwrap();

        // Synthesize test tone
        let test_pcm = [0.8f32; OPUS_FRAME_SAMPLES];
        let opus_data = encoder.encode(&test_pcm).unwrap();

        // Handle packets
        let arrived = Instant::now() - Duration::from_millis(130);
        for peer in [peer_a, peer_b] {
            peer.playout.lock().unwrap().enqueue(1, 1, &opus_data, arrived).unwrap();
        }

        let mut output = [0.0f32; OPUS_FRAME_SAMPLES];
        let mut peer_levels = HashMap::new();

        mixer.mix_output(&mut output, &mut peer_levels);

        assert!(peer_levels.contains_key("peer_a"));
        assert!(peer_levels.contains_key("peer_b"));
        assert!(peer_levels["peer_a"] > 0.0);
        assert!(peer_levels["peer_b"] > 0.0);

        // Verify soft-clipping: all samples must remain within [-1.0, 1.0]
        for s in output.iter() {
            assert!(s.abs() <= 1.0, "Sample exceeded 1.0: {s}");
        }
    }

    #[test]
    fn test_plc_on_missing_packets() {
        let peer = PeerJitterBuffer::new("peer_plc", 1.0).unwrap();
        let mut encoder = AudioEncoder::new().unwrap();

        let test_pcm = [0.5f32; OPUS_FRAME_SAMPLES];
        let opus_data = encoder.encode(&test_pcm).unwrap();

        let now = Instant::now();
        peer.playout.lock().unwrap().enqueue(1, 1, &opus_data, now).unwrap();
        peer.playout.lock().unwrap().enqueue(1, 4, &opus_data, now + FRAME_TIME * 3).unwrap();

        let mut out = [0.0f32; OPUS_FRAME_SAMPLES * 3];
        let rms = peer.pull_samples_at(&mut out, now + FRAME_TIME * 4);
        assert!(rms > 0.0);
        assert_eq!(peer.playout.lock().unwrap().last_played, Some(3));
    }

    #[test]
    fn jitter_reorders_wraps_and_resets_for_a_new_session() {
        let peer = PeerJitterBuffer::new("peer", 1.0).unwrap();
        let mut encoder = AudioEncoder::new().unwrap();
        let packets: Vec<_> = (0..3).map(|phase| {
            let pcm = std::array::from_fn(|i| (i as f32 * 0.13 + phase as f32).sin() * 0.2);
            encoder.encode(&pcm).unwrap()
        }).collect();
        let now = Instant::now();
        {
            let mut queue = peer.playout.lock().unwrap();
            queue.enqueue(1, u32::MAX, &packets[1], now).unwrap();
            queue.enqueue(1, u32::MAX - 1, &packets[0], now + Duration::from_millis(10)).unwrap();
            queue.enqueue(1, 0, &packets[2], now + FRAME_TIME).unwrap();
        }
        let mut samples = [0.0; OPUS_FRAME_SAMPLES];
        assert_eq!(peer.pull_samples_at(&mut samples, now + FRAME_TIME), 0.0);
        let mut decoder = AudioDecoder::new().unwrap();
        for (index, packet) in packets.iter().enumerate() {
            peer.pull_samples_at(&mut samples, now + FRAME_TIME * (3 + index as u32));
            let mut expected = [0.0; OPUS_FRAME_SAMPLES];
            decoder.decode(Some(packet), &mut expected, false).unwrap();
            assert_eq!(samples, expected);
        }
        let mut queue = peer.playout.lock().unwrap();
        queue.enqueue(2, 0, &packets[0], now + FRAME_TIME * 6).unwrap();
        queue.enqueue(1, 1, &packets[1], now + FRAME_TIME * 6).unwrap();
        assert_eq!(queue.pending.keys().copied().collect::<Vec<_>>(), vec![0]);
        assert_eq!(queue.last_played, None);
        assert_eq!(queue.delay_frames(), MIN_DELAY_FRAMES);
        queue.enqueue(2, 1, &packets[1], now + FRAME_TIME * 15).unwrap();
        assert!(queue.delay_frames() > MIN_DELAY_FRAMES);
        assert!(queue.delay_frames() <= MAX_DELAY_FRAMES);
    }

    #[test]
    fn test_deafened_produces_silence() {
        let mixer = AudioMixer::new();
        let peer = mixer.add_or_update_peer("peer_deaf", 1.0).unwrap();
        let mut encoder = AudioEncoder::new().unwrap();
        let test_pcm = [0.5f32; OPUS_FRAME_SAMPLES];
        let opus_data = encoder.encode(&test_pcm).unwrap();
        peer.handle_packet(1, 1, &opus_data).unwrap();

        mixer.set_deafened(true);
        let mut output = [1.0f32; OPUS_FRAME_SAMPLES];
        let mut peer_levels = HashMap::new();
        mixer.mix_output(&mut output, &mut peer_levels);

        for s in output.iter() {
            assert_eq!(*s, 0.0);
        }
        assert_eq!(peer_levels["peer_deaf"], 0.0);
    }

    #[test]
    fn test_loopback_mixing() {
        let mixer = AudioMixer::new();
        assert!(!mixer.is_mic_test_enabled());

        let test_pcm = [0.3f32; OPUS_FRAME_SAMPLES];
        // When disabled, push does nothing
        mixer.push_loopback_samples(&test_pcm);

        let mut output = [0.0f32; OPUS_FRAME_SAMPLES];
        let mut peer_levels = HashMap::new();
        mixer.mix_output(&mut output, &mut peer_levels);
        assert_eq!(output[0], 0.0);

        // When enabled, push samples and mix
        mixer.set_mic_test(true);
        assert!(mixer.is_mic_test_enabled());
        mixer.push_loopback_samples(&test_pcm);

        mixer.mix_output(&mut output, &mut peer_levels);
        assert!(output[0] > 0.0);

        // Disabling clears buffer
        mixer.set_mic_test(false);
        assert!(!mixer.is_mic_test_enabled());
        mixer.mix_output(&mut output, &mut peer_levels);
        assert_eq!(output[0], 0.0);
    }
}
