use std::collections::{BTreeMap, HashMap, HashSet};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::sync::{broadcast, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use serde::{Deserialize, Serialize};

use bytes::Bytes;
use futures::StreamExt;
use base64::Engine;
use iroh::endpoint::Connection;
use iroh::{EndpointAddr, PublicKey, SecretKey, Signature};
use iroh_gossip::api::{Event, GossipReceiver, GossipSender};
use iroh_gossip::proto::TopicId;

use crate::audio::{AudioManager, AudioPacketSender};
use crate::ipc::events::{HostChangedPayload, EVENT_HOST_CHANGED, EVENT_PEERS_UPDATED};
use crate::network::node::{NodeAddr, NodeManager};
use crate::storage::db::Database;
use crate::storage::models::{Contact, Message};

pub const AUDIO_ALPN: &[u8] = b"/p2pchat/audio/3";
const AUDIO_WIRE_VERSION: u8 = 3;
const MAX_OPUS_PACKET_BYTES: usize = 1275;
const AUDIO_FIXED_HEADER_BYTES: usize = 2 + 32 + 8 + 4;
const MAX_AUDIO_DATAGRAM_BYTES: usize = AUDIO_FIXED_HEADER_BYTES + 32 + MAX_OPUS_PACKET_BYTES;
const MAX_AUDIO_PACKETS_PER_SECOND: u16 = 100;
const HOST_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(10);
const PRESENCE_INTERVAL: Duration = Duration::from_secs(2);
const ROSTER_REQUEST_INTERVAL: Duration = Duration::from_secs(4);
const ROSTER_MISMATCH_GRACE: Duration = Duration::from_secs(3);
const ROSTER_PROOF_MAX_BYTES: usize = 4096;
const PRESENCE_TIMEOUT: Duration = Duration::from_secs(10);
const DEPARTURE_RETENTION: Duration = Duration::from_millis(2 * GOSSIP_CLOCK_SKEW_MS);
static LAST_JOIN_TIMESTAMP: AtomicU64 = AtomicU64::new(0);

// ============================================================================
// 0. Room Ticket (Compound Bootstrap Structure)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
enum RoomTopic {
    Lobby,
    Private { secret: [u8; 32] },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct DirectCall {
    caller: PublicKey,
    recipient: PublicKey,
}

/// Invitation carrying the private topic secret and bootstrap addresses.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoomTicket {
    topic: RoomTopic,
    name: String,
    direct_call: Option<DirectCall>,
    pub bootstrap_nodes: Vec<NodeAddr>,
}

impl RoomTicket {
    fn new(name: &str, direct_call: Option<DirectCall>) -> Self {
        let topic = if name == "lobby" && direct_call.is_none() {
            RoomTopic::Lobby
        } else {
            RoomTopic::Private { secret: SecretKey::generate().to_bytes() }
        };
        Self {
            topic,
            name: name.to_string(),
            direct_call,
            bootstrap_nodes: Vec::new(),
        }
    }

    fn topic_id(&self) -> [u8; 32] {
        match &self.topic {
            RoomTopic::Lobby => default_gossip_topic("lobby"),
            RoomTopic::Private { secret } => {
                blake3::derive_key("VoxP2P private room gossip topic v1", secret)
            }
        }
    }

    fn room_id(&self) -> String {
        match &self.topic {
            RoomTopic::Lobby => "lobby".to_string(),
            RoomTopic::Private { .. } => {
                let prefix = if self.direct_call.is_some() { "call" } else { "room" };
                format!("{prefix}_{}", data_encoding::HEXLOWER.encode(&self.topic_id()[..16]))
            }
        }
    }

    pub(crate) fn matches_direct_call(&self, caller: &str, recipient: &str) -> bool {
        matches!(&self.topic, RoomTopic::Private { .. })
            && self.direct_call.as_ref().is_some_and(|call| {
                call.caller != call.recipient
                    && call.caller.to_string() == caller
                    && call.recipient.to_string() == recipient
                    && self.bootstrap_nodes.first().is_some_and(|addr| addr.id == call.caller)
            })
    }

    pub fn to_ticket_string(&self) -> Result<String, String> {
        let json_bytes = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        let encoded = data_encoding::BASE32_NOPAD.encode(&json_bytes);
        Ok(format!("ticket_{}", encoded))
    }

    pub fn from_ticket_string(s: &str) -> Result<Self, String> {
        let clean = s.trim();
        let payload = clean.strip_prefix("ticket_").unwrap_or(clean);

        // 1. Try base32 decode (standard for ticket_...)
        if let Ok(bytes) = data_encoding::BASE32_NOPAD.decode(payload.as_bytes()) {
            if let Ok(ticket) = serde_json::from_slice::<Self>(&bytes) {
                return Ok(ticket);
            }
        }

        // 2. Try URL-safe base64 decode
        if let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload) {
            if let Ok(ticket) = serde_json::from_slice::<Self>(&bytes) {
                return Ok(ticket);
            }
        }

        // 3. Try standard base64 decode
        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(payload) {
            if let Ok(ticket) = serde_json::from_slice::<Self>(&bytes) {
                return Ok(ticket);
            }
        }

        // 4. Try raw JSON string
        if let Ok(ticket) = serde_json::from_str::<Self>(payload) {
            return Ok(ticket);
        }

        Err("Invalid room invitation ticket".to_string())
    }
}

impl FromStr for RoomTicket {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_ticket_string(s)
    }
}


// ============================================================================
// 1. Gossip Control Messages & Handshake
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProfileHandshake {
    pub nickname: String,
    pub avatar_hash: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerJoinedMessage {
    pub node_id: String,
    pub nickname: String,
    pub avatar_hash: Option<String>,
    pub join_timestamp: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HeartbeatMessage {
    pub host_id: String,
    pub timestamp: u64,
    pub peer_list: Vec<String>,
    #[serde(default)]
    pub peers: Vec<PeerInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TransferHostMessage {
    pub new_host_id: String,
    pub signature: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerStateUpdateMessage {
    pub node_id: String,
    pub is_muted: bool,
    pub is_deafened: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayRequestMessage {
    pub from_node: String,
    pub target_node: String,
}

/// Serializable gossip control messages for room management.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type")]
pub enum RoomGossipMessage {
    PeerJoined {
        node_id: String,
        nickname: String,
        avatar_hash: Option<String>,
        join_timestamp: u64,
        #[serde(default)]
        is_muted: bool,
        #[serde(default)]
        is_deafened: bool,
    },
    PeerLeft {
        join_timestamp: u64,
        next_host_id: Option<PublicKey>,
        #[serde(default)]
        host_term: Option<u64>,
    },
    Heartbeat {
        host_id: String,
        timestamp: u64,
        #[serde(default)]
        term: u64,
        #[serde(default)]
        roster_hash: Option<[u8; 32]>,
    },
    RosterRequest {
        host_id: String,
        term: u64,
        known_members: Vec<PublicKey>,
    },
    RosterSnapshot {
        recipient: String,
        term: u64,
        members: Vec<PublicKey>,
        proofs: Vec<String>,
    },
    TransferHost {
        new_host_id: String,
        #[serde(default)]
        term: u64,
    },
    PeerStateUpdate {
        node_id: String,
        is_muted: bool,
        is_deafened: bool,
    },
    RelayRequest {
        from_node: String,
        target_node: String,
    },
    ProfileHandshake {
        #[serde(default)]
        node_id: String,
        nickname: String,
        avatar_hash: Option<String>,
    },
    ChatMessage {
        message_id: String,
        sender_id: String,
        content: String,
        attachment_hash: Option<String>,
        attachment_name: Option<String>,
        timestamp: i64,
    },
    MessageEdited {
        message_id: String,
        new_content: String,
    },
    MessageDeleted {
        message_id: String,
    },
}


impl RoomGossipMessage {
    pub fn to_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(self)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, serde_json::Error> {
        serde_json::from_slice(bytes)
    }
}

const GOSSIP_SIGNING_DOMAIN: &[u8] = b"voxp2p/room-gossip/v2";
const GOSSIP_CLOCK_SKEW_MS: u64 = 60_000;
const MAX_GOSSIP_NONCES: usize = 32_768;
const MAX_ROOM_PEERS: usize = 64;
const MAX_ROOM_CONTENT_BYTES: usize = 16 * 1024;
const MAX_ATTACHMENT_NAME_BYTES: usize = 255;
pub const MAX_GOSSIP_ENVELOPE_BYTES: usize = 64 * 1024;

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub(crate) fn validate_room_message(content: &str, attachment_name: Option<&str>) -> Result<(), String> {
    if content.len() > MAX_ROOM_CONTENT_BYTES {
        return Err("room message content is too large".to_string());
    }
    if attachment_name.is_some_and(|name| name.len() > MAX_ATTACHMENT_NAME_BYTES) {
        return Err("room attachment name is too large".to_string());
    }
    Ok(())
}

/// Topic for rooms that are not joined by ticket. Both sides derive the same value from the name.
pub fn default_gossip_topic(room_id: &str) -> [u8; 32] {
    *iroh_blobs::Hash::new(room_id.as_bytes()).as_bytes()
}

/// The topic is shared by both sides of a call even when their display room IDs differ.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SignedGossipEnvelope {
    from: String,
    timestamp: u64,
    nonce: [u8; 16],
    payload: String,
    sig: String,
}

fn gossip_signing_input(
    topic: &[u8; 32],
    timestamp: u64,
    nonce: &[u8; 16],
    payload: &[u8],
) -> Vec<u8> {
    let mut input = Vec::with_capacity(GOSSIP_SIGNING_DOMAIN.len() + 56 + payload.len());
    input.extend_from_slice(GOSSIP_SIGNING_DOMAIN);
    input.extend_from_slice(topic);
    input.extend_from_slice(&timestamp.to_be_bytes());
    input.extend_from_slice(nonce);
    input.extend_from_slice(payload);
    input
}

#[derive(Default)]
struct GossipReplayCache {
    expirations: HashMap<(PublicKey, [u8; 16]), u64>,
    last_cleanup: u64,
}

impl GossipReplayCache {
    fn admit(&mut self, from: PublicKey, timestamp: u64, nonce: [u8; 16], now: u64) -> Result<(), String> {
        if now.abs_diff(timestamp) > GOSSIP_CLOCK_SKEW_MS {
            return Err("gossip timestamp is outside the freshness window".to_string());
        }
        if now.abs_diff(self.last_cleanup) >= 1_000 {
            self.expirations.retain(|_, expiry| *expiry >= now);
            self.last_cleanup = now;
        }
        if self.expirations.contains_key(&(from, nonce)) {
            return Err("replayed gossip message".to_string());
        }
        if self.expirations.len() >= MAX_GOSSIP_NONCES {
            return Err("gossip replay cache is full".to_string());
        }
        self.expirations
            .insert((from, nonce), timestamp.saturating_add(GOSSIP_CLOCK_SKEW_MS));
        Ok(())
    }
}

/// Signs a room gossip message with the local node key and serializes the envelope.
pub fn seal_gossip(
    secret_key: &SecretKey,
    topic: &[u8; 32],
    msg: &RoomGossipMessage,
) -> Result<Bytes, String> {
    let payload = msg.to_bytes().map_err(|e| e.to_string())?;
    let timestamp = unix_millis();
    let mut nonce = [0; 16];
    nonce.copy_from_slice(&SecretKey::generate().to_bytes()[..16]);
    let sig = secret_key.sign(&gossip_signing_input(topic, timestamp, &nonce, &payload));
    let envelope = SignedGossipEnvelope {
        from: secret_key.public().to_string(),
        timestamp,
        nonce,
        payload: base64::engine::general_purpose::STANDARD.encode(&payload),
        sig: base64::engine::general_purpose::STANDARD.encode(sig.to_bytes()),
    };
    let bytes = serde_json::to_vec(&envelope).map_err(|e| e.to_string())?;
    if bytes.len() > MAX_GOSSIP_ENVELOPE_BYTES {
        return Err(format!("gossip message too large: {} bytes", bytes.len()));
    }
    Ok(Bytes::from(bytes))
}

/// Verifies a signed room gossip envelope and returns the authenticated sender together with the message.
fn open_gossip(
    topic: &[u8; 32],
    raw: &[u8],
    now: u64,
    replay: &mut GossipReplayCache,
) -> Result<(PublicKey, RoomGossipMessage, u64), String> {
    if raw.len() > MAX_GOSSIP_ENVELOPE_BYTES {
        return Err("gossip envelope exceeds size limit".to_string());
    }
    let envelope: SignedGossipEnvelope =
        serde_json::from_slice(raw).map_err(|e| format!("malformed gossip envelope: {e}"))?;
    let from = PublicKey::from_str(&envelope.from)
        .map_err(|e| format!("invalid gossip sender key: {e}"))?;
    let payload = base64::engine::general_purpose::STANDARD
        .decode(&envelope.payload)
        .map_err(|e| format!("invalid gossip payload encoding: {e}"))?;
    let sig_bytes = base64::engine::general_purpose::STANDARD
        .decode(&envelope.sig)
        .map_err(|e| format!("invalid gossip signature encoding: {e}"))?;
    let sig = Signature::try_from(sig_bytes.as_slice())
        .map_err(|_| "invalid gossip signature format".to_string())?;
    if now.abs_diff(envelope.timestamp) > GOSSIP_CLOCK_SKEW_MS {
        return Err("gossip timestamp is outside the freshness window".to_string());
    }
    from.verify(&gossip_signing_input(topic, envelope.timestamp, &envelope.nonce, &payload), &sig)
        .map_err(|e| format!("gossip signature verification failed: {e}"))?;
    let msg = RoomGossipMessage::from_bytes(&payload)
        .map_err(|e| format!("malformed gossip payload: {e}"))?;
    replay.admit(from, envelope.timestamp, envelope.nonce, now)?;
    Ok((from, msg, envelope.timestamp))
}

// ============================================================================
// 2. Audio Datagram Packets & Symmetric NAT Relay Envelopes
// ============================================================================

/// Audio frame traveling via QUIC Unreliable Datagrams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPacket {
    pub sender_id: String,
    pub session: u64,
    pub seq: u64,
    pub opus_data: Vec<u8>,
}

impl AudioPacket {
    pub fn new(sender_id: String, seq: u64, opus_data: Vec<u8>) -> Self {
        Self {
            sender_id,
            session: 0,
            seq,
            opus_data,
        }
    }

}

/// A relay request carries its destination. The host replaces it with the authenticated origin
/// when forwarding. Only the current host can send forwarded frames to another member.
#[derive(Clone, Copy)]
enum AudioRoute {
    Direct,
    RelayRequest(PublicKey),
    Forwarded(PublicKey),
}

struct AudioRateLimit {
    window_start: Instant,
    counts: HashMap<(PublicKey, Option<PublicKey>), u16>,
}

impl AudioRateLimit {
    fn admit(&mut self, now: Instant, origin: PublicKey, target: Option<PublicKey>) -> bool {
        if now.duration_since(self.window_start) >= Duration::from_secs(1) {
            self.window_start = now;
            self.counts.clear();
        }
        let count = self.counts.entry((origin, target)).or_default();
        if *count >= MAX_AUDIO_PACKETS_PER_SECOND {
            return false;
        }
        *count += 1;
        true
    }
}

fn encode_audio_datagram(
    topic: &[u8; 32],
    route: AudioRoute,
    session: u64,
    seq: u64,
    opus: &[u8],
) -> Result<Vec<u8>, String> {
    if opus.is_empty() || opus.len() > MAX_OPUS_PACKET_BYTES {
        return Err("invalid Opus packet size".to_string());
    }
    // The local counter is wider than the wire counter. Only the low bits are transmitted.
    let (kind, key) = match route {
        AudioRoute::Direct => (0, None),
        AudioRoute::RelayRequest(target) => (1, Some(target)),
        AudioRoute::Forwarded(origin) => (2, Some(origin)),
    };
    let mut bytes = Vec::with_capacity(AUDIO_FIXED_HEADER_BYTES + key.map_or(0, |_| 32) + opus.len());
    bytes.extend_from_slice(&[AUDIO_WIRE_VERSION, kind]);
    bytes.extend_from_slice(topic);
    bytes.extend_from_slice(&session.to_be_bytes());
    bytes.extend_from_slice(&(seq as u32).to_be_bytes());
    if let Some(key) = key {
        bytes.extend_from_slice(key.as_bytes());
    }
    bytes.extend_from_slice(opus);
    Ok(bytes)
}

fn decode_audio_datagram<'a>(
    topic: &[u8; 32],
    bytes: &'a [u8],
) -> Result<(AudioRoute, u64, u64, &'a [u8]), String> {
    let invalid = || "invalid audio datagram".to_string();
    if bytes.len() > MAX_AUDIO_DATAGRAM_BYTES {
        return Err(invalid());
    }
    let (header, payload) = bytes.split_at_checked(AUDIO_FIXED_HEADER_BYTES).ok_or_else(invalid)?;
    if header[0] != AUDIO_WIRE_VERSION || &header[2..34] != topic {
        return Err(invalid());
    }
    let session = u64::from_be_bytes(header[34..42].try_into().map_err(|_| invalid())?);
    let seq = u32::from_be_bytes(header[42..].try_into().map_err(|_| invalid())?) as u64;
    let (route, opus) = match header[1] {
        0 => (AudioRoute::Direct, payload),
        1 | 2 => {
            let (key_bytes, opus) = payload.split_at_checked(32).ok_or_else(invalid)?;
            let key = PublicKey::from_bytes(key_bytes.try_into().map_err(|_| invalid())?)
                .map_err(|_| invalid())?;
            let route = if header[1] == 1 { AudioRoute::RelayRequest(key) } else { AudioRoute::Forwarded(key) };
            (route, opus)
        }
        _ => return Err(invalid()),
    };
    if opus.is_empty() || opus.len() > MAX_OPUS_PACKET_BYTES {
        return Err(invalid());
    }
    Ok((route, session, seq, opus))
}

// ============================================================================
// 3. Room Peer & State Machine (Deterministic Ordering)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerInfo {
    pub node_id: String,
    pub nickname: String,
    pub avatar_hash: Option<String>,
    pub join_timestamp: u64,
    pub is_host: bool,
    #[serde(default)]
    pub is_muted: bool,
    #[serde(default)]
    pub is_deafened: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoomState {
    pub room_id: String,
    #[serde(default)]
    pub room_name: String,
    pub host_node_id: String,
    #[serde(skip)]
    host_term: u64,
    #[serde(skip)]
    last_host_heartbeat: Option<u64>,
    #[serde(skip)]
    roster_request: Option<(String, u64, Instant)>,
    #[serde(skip)]
    roster_mismatch: Option<([u8; 32], Instant)>,
    /// Active peers deterministically ordered by (join_timestamp, node_id).
    pub peers: Vec<PeerInfo>,
    #[serde(skip)]
    presence: HashMap<String, PeerPresence>,
    pub heartbeat_timeout_ms: u64,
    #[serde(default)]
    pub ticket: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PeerPresence {
    joined_at: u64,
    last_seen: Instant,
    last_announcement: u64,
    inactive_since: Option<Instant>,
    left: bool,
    proof: Option<String>,
    last_roster_reply: Option<Instant>,
}

impl RoomState {
    pub fn new(room_id: String, host_node_id: String) -> Self {
        Self {
            room_name: room_id.clone(),
            room_id,
            host_node_id,
            host_term: 0,
            last_host_heartbeat: None,
            roster_request: None,
            roster_mismatch: None,
            peers: Vec::new(),
            presence: HashMap::new(),
            heartbeat_timeout_ms: HOST_HEARTBEAT_TIMEOUT.as_millis() as u64,
            ticket: None,
        }
    }

    pub fn add_or_update_peer(&mut self, peer: PeerInfo) {
        if let Some(existing) = self.peers.iter_mut().find(|p| p.node_id == peer.node_id) {
            *existing = peer;
        } else {
            self.peers.push(peer);
        }
        self.sort_peers();
    }

    pub fn remove_peer(&mut self, node_id: &str) {
        self.peers.retain(|p| p.node_id != node_id);
    }

    /// Sorts peers deterministically by (join_timestamp, node_id).
    pub fn sort_peers(&mut self) {
        self.peers.sort_by(|a, b| {
            a.join_timestamp
                .cmp(&b.join_timestamp)
                .then_with(|| a.node_id.cmp(&b.node_id))
        });
    }

    /// Converts active peers into a deterministic BTreeMap ordered by (join_timestamp, node_id).
    pub fn as_deterministic_map(&self) -> BTreeMap<(u64, String), PeerInfo> {
        let mut map = BTreeMap::new();
        for peer in &self.peers {
            map.insert((peer.join_timestamp, peer.node_id.clone()), peer.clone());
        }
        map
    }

    /// Picks the same replacement on peers with the same membership, regardless of join timing.
    pub fn compute_next_host(&self) -> Option<String> {
        self.peers.iter().map(|peer| &peer.node_id).min().cloned()
    }

    pub fn set_host(&mut self, new_host_id: String) {
        self.host_node_id = new_host_id.clone();
        for peer in self.peers.iter_mut() {
            peer.is_host = peer.node_id == new_host_id;
        }
    }

    fn set_host_term(&mut self, host_id: String, term: u64) {
        self.set_host(host_id);
        self.host_term = term;
        self.last_host_heartbeat = None;
        self.roster_request = None;
        self.roster_mismatch = None;
    }

    fn roster(&self) -> Vec<PublicKey> {
        let mut members: Vec<_> = self.peers.iter()
            .filter_map(|peer| peer.node_id.parse::<PublicKey>().ok())
            .collect();
        members.sort_unstable_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
        members
    }

    fn roster_hash(&self) -> [u8; 32] {
        let mut hash = blake3::Hasher::new();
        for id in self.roster() {
            hash.update(id.as_bytes());
        }
        *hash.finalize().as_bytes()
    }

    pub fn is_host(&self, node_id: &str) -> bool {
        self.host_node_id == node_id
    }

    pub fn get_peer(&self, node_id: &str) -> Option<&PeerInfo> {
        self.peers.iter().find(|p| p.node_id == node_id)
    }

    pub fn get_peer_mut(&mut self, node_id: &str) -> Option<&mut PeerInfo> {
        self.peers.iter_mut().find(|p| p.node_id == node_id)
    }
}

// ============================================================================
// 4. Room Session Runtime
// ============================================================================

pub type HostChangedCallback = Arc<dyn Fn(&HostChangedPayload) + Send + Sync>;
pub type ChatMessageCallback = Arc<dyn Fn(&Message) + Send + Sync>;
pub type ChatMessageEditedCallback = Arc<dyn Fn(&str, &str) + Send + Sync>;
pub type ChatMessageDeletedCallback = Arc<dyn Fn(&str) + Send + Sync>;
pub type PeersUpdatedCallback = Arc<dyn Fn(&RoomState) + Send + Sync>;
pub type AvatarHandshakeCallback = Arc<dyn Fn(&str, &str) + Send + Sync>;
pub type PeerJoinedCallback = Arc<dyn Fn(&str) + Send + Sync>;

pub struct RoomSession {
    pub room_id: String,
    pub gossip_topic: [u8; 32],
    pub local_node_id: String,
    pub secret_key: SecretKey,
    pub state: Arc<RwLock<RoomState>>,
    pub last_heartbeat_received: Arc<RwLock<Instant>>,
    pub has_received_heartbeat: Arc<AtomicBool>,
    pub last_heartbeat_sent: Arc<RwLock<Instant>>,
    pub broadcast_tx: broadcast::Sender<RoomGossipMessage>,
    pub forwarded_datagram_tx: broadcast::Sender<(String, Vec<u8>)>,
    pub relay_targets: Arc<RwLock<HashSet<String>>>,
    pub db: Database,
    pub host_changed_cb: Option<HostChangedCallback>,
    pub chat_message_cb: Option<ChatMessageCallback>,
    pub chat_edit_cb: Option<ChatMessageEditedCallback>,
    pub chat_delete_cb: Option<ChatMessageDeletedCallback>,
    pub peers_updated_cb: Option<PeersUpdatedCallback>,
    pub peer_joined_cb: Option<PeerJoinedCallback>,
    pub avatar_cb: Arc<RwLock<Option<AvatarHandshakeCallback>>>,
    pub gossip_sender: Arc<Mutex<Option<GossipSender>>>,
    pub join_timestamp: u64,
    pub local_nickname: Arc<RwLock<String>>,
    pub local_avatar_hash: Arc<RwLock<Option<String>>>,
    direct_call: OnceLock<DirectCall>,
    playback: OnceLock<Arc<AudioManager>>,
    closing: AtomicBool,
    audio_rate_limit: Mutex<AudioRateLimit>,
    gossip_neighbors: Arc<RwLock<Option<HashSet<PublicKey>>>>,
    cancel_tx: broadcast::Sender<()>,
    heartbeat_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    gossip_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl RoomSession {
    pub fn new(
        room_id: String,
        local_node_id: String,
        secret_key: SecretKey,
        initial_host_id: String,
        db: Database,
        host_changed_cb: Option<HostChangedCallback>,
        chat_message_cb: Option<ChatMessageCallback>,
    ) -> Arc<Self> {
        Self::with_all_callbacks(
            room_id,
            local_node_id,
            secret_key,
            initial_host_id,
            db,
            host_changed_cb,
            chat_message_cb,
            None,
            None,
            None,
            None,
        )
    }

    pub fn with_callbacks(
        room_id: String,
        local_node_id: String,
        secret_key: SecretKey,
        initial_host_id: String,
        db: Database,
        host_changed_cb: Option<HostChangedCallback>,
        chat_message_cb: Option<ChatMessageCallback>,
        peers_updated_cb: Option<PeersUpdatedCallback>,
    ) -> Arc<Self> {
        Self::with_all_callbacks(
            room_id,
            local_node_id,
            secret_key,
            initial_host_id,
            db,
            host_changed_cb,
            chat_message_cb,
            peers_updated_cb,
            None,
            None,
            None,
        )
    }

    pub fn with_all_callbacks(
        room_id: String,
        local_node_id: String,
        secret_key: SecretKey,
        initial_host_id: String,
        db: Database,
        host_changed_cb: Option<HostChangedCallback>,
        chat_message_cb: Option<ChatMessageCallback>,
        peers_updated_cb: Option<PeersUpdatedCallback>,
        peer_joined_cb: Option<PeerJoinedCallback>,
        chat_edit_cb: Option<ChatMessageEditedCallback>,
        chat_delete_cb: Option<ChatMessageDeletedCallback>,
    ) -> Arc<Self> {
        let gossip_topic = default_gossip_topic(&room_id);
        Self::with_topic_and_callbacks(
            gossip_topic,
            room_id,
            local_node_id,
            secret_key,
            initial_host_id,
            db,
            host_changed_cb,
            chat_message_cb,
            peers_updated_cb,
            peer_joined_cb,
            chat_edit_cb,
            chat_delete_cb,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_topic_and_callbacks(
        gossip_topic: [u8; 32],
        room_id: String,
        local_node_id: String,
        secret_key: SecretKey,
        initial_host_id: String,
        db: Database,
        host_changed_cb: Option<HostChangedCallback>,
        chat_message_cb: Option<ChatMessageCallback>,
        peers_updated_cb: Option<PeersUpdatedCallback>,
        peer_joined_cb: Option<PeerJoinedCallback>,
        chat_edit_cb: Option<ChatMessageEditedCallback>,
        chat_delete_cb: Option<ChatMessageDeletedCallback>,
    ) -> Arc<Self> {
        let (broadcast_tx, _) = broadcast::channel(256);
        let (forwarded_datagram_tx, _) = broadcast::channel(1024);
        let (cancel_tx, _) = broadcast::channel(1);

        let initial_state = RoomState::new(room_id.clone(), initial_host_id);
        let state = Arc::new(RwLock::new(initial_state));
        let last_heartbeat_received = Arc::new(RwLock::new(Instant::now()));
        let has_received_heartbeat = Arc::new(AtomicBool::new(false));
        let last_heartbeat_sent = Arc::new(RwLock::new(Instant::now()));
        let relay_targets = Arc::new(RwLock::new(HashSet::new()));
        let gossip_sender = Arc::new(Mutex::new(None));
        let now = unix_millis();
        let previous = LAST_JOIN_TIMESTAMP
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
                Some(now.max(last.saturating_add(1)))
            })
            .expect("join timestamp update always succeeds");
        let join_timestamp = now.max(previous.saturating_add(1));

        let session = Arc::new(Self {
            room_id: room_id.clone(),
            gossip_topic,
            local_node_id: local_node_id.clone(),
            secret_key,
            state: state.clone(),
            last_heartbeat_received: last_heartbeat_received.clone(),
            has_received_heartbeat: has_received_heartbeat.clone(),
            last_heartbeat_sent: last_heartbeat_sent.clone(),
            broadcast_tx: broadcast_tx.clone(),
            forwarded_datagram_tx,
            relay_targets,
            db,
            host_changed_cb: host_changed_cb.clone(),
            chat_message_cb,
            chat_edit_cb,
            chat_delete_cb,
            peers_updated_cb: peers_updated_cb.clone(),
            peer_joined_cb,
            avatar_cb: Arc::new(RwLock::new(None)),
            gossip_sender: gossip_sender.clone(),
            join_timestamp,
            local_nickname: Arc::new(RwLock::new("Me".to_string())),
            local_avatar_hash: Arc::new(RwLock::new(None)),
            direct_call: OnceLock::new(),
            playback: OnceLock::new(),
            closing: AtomicBool::new(false),
            audio_rate_limit: Mutex::new(AudioRateLimit {
                window_start: Instant::now(),
                counts: HashMap::new(),
            }),
            gossip_neighbors: Arc::new(RwLock::new(None)),
            cancel_tx: cancel_tx.clone(),
            heartbeat_task: Mutex::new(None),
            gossip_task: Mutex::new(None),
        });

        // Spawn background heartbeat and host-migration task if within a tokio runtime
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let task = handle.spawn(Self::run_background_loop(
                Arc::downgrade(&session),
                cancel_tx.subscribe(),
            ));

            let s_clone = session.clone();
            handle.spawn(async move {
                *s_clone.heartbeat_task.lock().await = Some(task);
            });
        }

        session
    }

    async fn run_background_loop(
        session: std::sync::Weak<Self>,
        mut cancel_rx: broadcast::Receiver<()>,
    ) {
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        let mut last_announcement = Instant::now();
        loop {
            tokio::select! {
                _ = cancel_rx.recv() => break,
                _ = tick.tick() => {
                    let Some(session) = session.upgrade() else { break };
                    let now = Instant::now();
                    if now.duration_since(last_announcement) >= PRESENCE_INTERVAL {
                        session.announce_presence().await;
                        last_announcement = now;
                    }

                    session.expire_presence(now).await;
                    let mut last_sent = session.last_heartbeat_sent.write().await;
                    if now.saturating_duration_since(*last_sent) >= Duration::from_millis(700) {
                        let heartbeat = {
                            let state = session.state.read().await;
                            state.is_host(&session.local_node_id).then(|| RoomGossipMessage::Heartbeat {
                                host_id: session.local_node_id.clone(),
                                timestamp: unix_millis(),
                                term: state.host_term,
                                roster_hash: Some(state.roster_hash()),
                            })
                        };
                        if let Some(heartbeat) = heartbeat {
                            let _ = session.broadcast_gossip(heartbeat).await;
                            *last_sent = now;
                        }
                    }
                }
            }
        }
    }

    async fn presence_message(&self) -> RoomGossipMessage {
        let (is_muted, is_deafened) = self.playback.get()
            .map(|audio| (audio.is_muted(), audio.is_deafened()))
            .unwrap_or_default();
        RoomGossipMessage::PeerJoined {
            node_id: self.local_node_id.clone(),
            nickname: self.local_nickname.read().await.clone(),
            avatar_hash: self.local_avatar_hash.read().await.clone(),
            join_timestamp: self.join_timestamp,
            is_muted,
            is_deafened,
        }
    }

    async fn announce_presence(&self) {
        let _ = self.broadcast_gossip(self.presence_message().await).await;
    }

    async fn reply_to_roster_request(
        &self, recipient: String, term: u64, known_members: Vec<PublicKey>,
    ) -> Result<(), String> {
        if known_members.len() > MAX_ROOM_PEERS {
            return Err("Room roster request exceeds the size limit".to_string());
        }
        let (members, mut proofs) = {
            let mut state = self.state.write().await;
            if !state.is_host(&self.local_node_id) || state.host_term != term {
                return Ok(());
            }
            let Some(requester) = state.presence.get_mut(&recipient) else { return Ok(()) };
            if requester.inactive_since.is_some()
                || requester.last_roster_reply.is_some_and(|last| last.elapsed() < ROSTER_REQUEST_INTERVAL)
            {
                return Ok(());
            }
            requester.last_roster_reply = Some(Instant::now());
            let members = state.roster();
            let proofs = members.iter().filter(|member| !known_members.contains(member)).filter_map(|member| {
                let presence = state.presence.get(&member.to_string())?;
                (presence.inactive_since.is_none() && presence.last_seen.elapsed() < PRESENCE_TIMEOUT)
                    .then(|| presence.proof.clone()).flatten()
            }).collect::<Vec<_>>();
            (members, proofs)
        };
        let local = self.secret_key.public();
        if members.contains(&local) && !known_members.contains(&local) {
            let proof = seal_gossip(&self.secret_key, &self.gossip_topic, &self.presence_message().await)?;
            if proof.len() <= ROSTER_PROOF_MAX_BYTES {
                proofs.push(String::from_utf8(proof.to_vec()).map_err(|err| err.to_string())?);
            }
        }
        if proofs.is_empty() {
            return self.broadcast_gossip(RoomGossipMessage::RosterSnapshot {
                recipient, term, members, proofs,
            }).await;
        }
        for batch in proofs.chunks(5) {
            self.broadcast_gossip(RoomGossipMessage::RosterSnapshot {
                recipient: recipient.clone(),
                term,
                members: members.clone(),
                proofs: batch.to_vec(),
            }).await?;
        }
        Ok(())
    }

    async fn expire_presence(&self, now: Instant) {
        if self.closing.load(Ordering::Acquire) {
            return;
        }
        let neighbors = self.gossip_neighbors.read().await;
        let isolated = neighbors.as_ref().is_some_and(|peers| peers.is_empty());
        let direct_call = self.direct_call.get().is_some();

        let mut state = self.state.write().await;
        let old_host = state.host_node_id.clone();
        // An isolated guest keeps its group and its host. The host can still time
        // out guests, including in a two-member room after its only link goes away.
        if isolated && !direct_call && old_host != self.local_node_id {
            return;
        }
        let host_expired = !isolated && !direct_call && old_host != self.local_node_id
            && self.has_received_heartbeat.load(Ordering::Acquire)
            && state.presence.get(&old_host).is_none_or(|presence| {
                presence.inactive_since.is_some()
                    || now.saturating_duration_since(presence.last_seen) >= PRESENCE_TIMEOUT
            })
            && now.saturating_duration_since(*self.last_heartbeat_received.read().await)
                >= HOST_HEARTBEAT_TIMEOUT;
        let mut expired: HashSet<_> = state.presence.iter()
            .filter(|(id, presence)| {
                (direct_call || id.as_str() != old_host.as_str())
                    && presence.inactive_since.is_none()
                    && now.saturating_duration_since(presence.last_seen) >= PRESENCE_TIMEOUT
            })
            .map(|(id, _)| id.clone())
            .collect();
        if host_expired {
            expired.insert(old_host.clone());
        }
        state.presence.retain(|_, presence| presence.inactive_since.is_none_or(|since| {
            now.saturating_duration_since(since) < DEPARTURE_RETENTION
        }));
        if expired.is_empty() {
            return;
        }

        let original_len = state.peers.len();
        state.peers.retain(|peer| !expired.contains(&peer.node_id));
        for id in &expired {
            if let Some(presence) = state.presence.get_mut(id) {
                presence.inactive_since = Some(now);
            }
        }
        if host_expired {
            let next_host = state.compute_next_host().unwrap_or_else(|| self.local_node_id.clone());
            let term = state.host_term.saturating_add(1);
            state.set_host_term(next_host, term);
            *self.last_heartbeat_received.write().await = now;
        }
        let changed = host_expired || original_len != state.peers.len();
        drop(neighbors);
        if changed {
            self.peer_membership_changed(old_host, &state, &expired).await;
        }
    }

    async fn peer_membership_changed(
        &self,
        old_host: String,
        state: &RoomState,
        departed: &HashSet<String>,
    ) {
        self.relay_targets.write().await.retain(|id| !departed.contains(id));
        if let Some(audio) = self.playback.get() {
            for id in departed {
                audio.remove_room_peer(id);
            }
        }
        if old_host != state.host_node_id {
            Self::emit_host_changed(&self.host_changed_cb, &HostChangedPayload {
                room_id: self.room_id.clone(),
                old_host_id: old_host,
                new_host_id: state.host_node_id.clone(),
            });
        }
        Self::emit_peers_updated(&self.peers_updated_cb, state);
    }

    fn emit_host_changed(cb: &Option<HostChangedCallback>, payload: &HostChangedPayload) {
        if let Some(f) = cb {
            f(payload);
        }
    }

    fn emit_peers_updated(cb: &Option<PeersUpdatedCallback>, state: &RoomState) {
        if let Some(f) = cb {
            f(state);
        }
    }

    pub async fn set_local_profile(&self, nickname: String, avatar_hash: Option<String>) {
        *self.local_nickname.write().await = nickname;
        *self.local_avatar_hash.write().await = avatar_hash;
    }

    pub fn attach_gossip_receiver(self: &Arc<Self>, mut receiver: GossipReceiver) {
        let session = self.clone();
        let mut cancel_rx = self.cancel_tx.subscribe();
        let task = tokio::spawn(async move {
            let mut replay = GossipReplayCache::default();
            *session.gossip_neighbors.write().await = Some(HashSet::new());
            loop {
                tokio::select! {
                    _ = cancel_rx.recv() => break,
                    item = receiver.next() => {
                        match item {
                            Some(Ok(Event::Received(msg))) => {
                                match open_gossip(&session.gossip_topic, &msg.content, unix_millis(), &mut replay) {
                                    Ok((from, room_msg, sent_at)) => {
                                        let raw = std::str::from_utf8(&msg.content).ok();
                                        if let Err(e) = session.handle_verified_gossip(from, room_msg, sent_at, raw, false).await {
                                            eprintln!("[Room] Rejected gossip message from {from}: {e}");
                                        }
                                    }
                                    Err(e) => {
                                        eprintln!("[Room] Dropped unauthenticated gossip message: {e}");
                                    }
                                }
                            }
                            Some(Ok(Event::NeighborUp(nid))) => {
                                if let Some(neighbors) = session.gossip_neighbors.write().await.as_mut() {
                                    if neighbors.is_empty() {
                                        let now = Instant::now();
                                        let mut state = session.state.write().await;
                                        for presence in state.presence.values_mut().filter(|p| p.inactive_since.is_none()) {
                                            presence.last_seen = now;
                                        }
                                        *session.last_heartbeat_received.write().await = now;
                                    }
                                    neighbors.insert(nid);
                                }
                                session.announce_presence().await;
                            }
                            Some(Ok(Event::NeighborDown(nid))) => {
                                if let Some(neighbors) = session.gossip_neighbors.write().await.as_mut() {
                                    neighbors.remove(&nid);
                                }
                            }
                            Some(Err(e)) => {
                                eprintln!("Gossip receiver error: {e}");
                            }
                            None => break,
                            _ => {}
                        }
                    }
                }
            }
        });
        let s_clone = self.clone();
        tokio::spawn(async move {
            *s_clone.gossip_task.lock().await = Some(task);
        });
    }

    pub async fn broadcast_gossip(&self, msg: RoomGossipMessage) -> Result<(), String> {
        let sender = self.gossip_sender.lock().await;
        if self.closing.load(Ordering::Acquire) {
            return Err("Room session is closing".to_string());
        }
        self.send_gossip(sender.as_ref(), msg).await
    }

    async fn send_gossip(&self, sender: Option<&GossipSender>, msg: RoomGossipMessage) -> Result<(), String> {
        let bytes = seal_gossip(&self.secret_key, &self.gossip_topic, &msg)?;
        if let Some(sender) = sender {
            sender.broadcast(bytes).await.map_err(|e| e.to_string())?;
        }
        let _ = self.broadcast_tx.send(msg);
        Ok(())
    }

    /// Implements manual host transfer:
    /// 1. Verifies caller is current host.
    /// Broadcasts the new host in a signed room envelope before updating local state.
    pub async fn transfer_host(&self, target_node_id: &str) -> Result<(), String> {
        let mut state = self.state.write().await;

        // Verify caller is current host
        if state.host_node_id != self.local_node_id {
            return Err(format!(
                "Caller '{}' is not the current room host ('{}')",
                self.local_node_id, state.host_node_id
            ));
        }

        // Verify target exists in peers
        if !state.peers.iter().any(|p| p.node_id == target_node_id) {
            return Err(format!(
                "Target peer '{}' not found in active room peers",
                target_node_id
            ));
        }

        let msg = RoomGossipMessage::TransferHost {
            new_host_id: target_node_id.to_string(),
            term: state.host_term.saturating_add(1),
        };
        self.broadcast_gossip(msg).await?;

        // Update state immediately
        let old_host_id = state.host_node_id.clone();
        let term = state.host_term.saturating_add(1);
        state.set_host_term(target_node_id.to_string(), term);
        *self.last_heartbeat_received.write().await = Instant::now();
        let st_clone = state.clone();
        drop(state);

        // Emit room://host-changed & room://peers-updated Tauri events
        let payload = HostChangedPayload {
            room_id: st_clone.room_id.clone(),
            old_host_id,
            new_host_id: target_node_id.to_string(),
        };
        Self::emit_host_changed(&self.host_changed_cb, &payload);
        Self::emit_peers_updated(&self.peers_updated_cb, &st_clone);

        Ok(())
    }

    async fn handle_transfer_host(&self, from: &str, new_host_id: &str, term: u64) -> Result<(), String> {
        let mut state = self.state.write().await;
        let current_host_id = state.host_node_id.clone();

        if term <= state.host_term {
            return Ok(());
        }
        if current_host_id != from || term != state.host_term.saturating_add(1) {
            return Err("TransferHost must come from the current host".to_string());
        }
        if state.get_peer(new_host_id).is_none() {
            return Err("new host is not a room member".to_string());
        }

        state.set_host_term(new_host_id.to_string(), term);
        *self.last_heartbeat_received.write().await = Instant::now();
        let st_clone = state.clone();
        drop(state);

        let payload = HostChangedPayload {
            room_id: st_clone.room_id.clone(),
            old_host_id: current_host_id,
            new_host_id: new_host_id.to_string(),
        };
        Self::emit_host_changed(&self.host_changed_cb, &payload);
        Self::emit_peers_updated(&self.peers_updated_cb, &st_clone);

        Ok(())
    }

    /// Handles gossip control messages. `from` is the authenticated signer of the envelope;
    /// every message is only accepted when the identity it claims matches `from`.
    pub async fn handle_gossip_message(
        &self,
        from: PublicKey,
        msg: RoomGossipMessage,
    ) -> Result<(), String> {
        self.handle_gossip_message_at(from, msg, unix_millis()).await
    }

    async fn handle_gossip_message_at(
        &self,
        from: PublicKey,
        msg: RoomGossipMessage,
        sent_at: u64,
    ) -> Result<(), String> {
        self.handle_verified_gossip(from, msg, sent_at, None, false).await
    }

    async fn handle_verified_gossip(
        &self,
        from: PublicKey,
        msg: RoomGossipMessage,
        sent_at: u64,
        raw: Option<&str>,
        relayed: bool,
    ) -> Result<(), String> {
        if self.closing.load(Ordering::Acquire) {
            return Ok(());
        }
        if self.direct_call.get().is_some_and(|call| from != call.caller && from != call.recipient) {
            return Err("Gossip signer is outside this direct call".to_string());
        }
        let from_id = from.to_string();
        match msg {
            RoomGossipMessage::PeerJoined {
                node_id,
                nickname,
                avatar_hash,
                join_timestamp,
                is_muted,
                is_deafened,
            } => {
                if node_id != from_id {
                    return Err("PeerJoined node_id does not match signer".to_string());
                }
                if node_id == self.local_node_id {
                    return Ok(());
                }
                let (snapshot, first_announcement, profile_changed) = {
                    let mut state = self.state.write().await;
                    let previous_presence = state.presence.get(&node_id);
                    if previous_presence.is_some_and(|p| {
                        join_timestamp < p.joined_at || (join_timestamp == p.joined_at
                            && (p.left || sent_at < p.last_announcement
                                || (relayed && sent_at == p.last_announcement)
                                || (p.inactive_since.is_some() && sent_at == p.last_announcement)))
                    }) {
                        return Ok(());
                    }
                    let existing = state.get_peer(&node_id);
                    if (existing.is_none() && state.peers.len() >= MAX_ROOM_PEERS)
                        || (previous_presence.is_none() && state.presence.len() >= 4 * MAX_ROOM_PEERS)
                    {
                        return Err("room is full".to_string());
                    }
                    let first_announcement = previous_presence.is_none_or(|p| {
                        p.joined_at != join_timestamp || p.inactive_since.is_some()
                    });
                    let profile_changed = first_announcement || existing.is_none_or(|peer| {
                        peer.nickname != nickname || peer.avatar_hash != avatar_hash
                    });
                    let peer = PeerInfo {
                        node_id: node_id.clone(),
                        nickname: nickname.clone(),
                        avatar_hash: avatar_hash.clone(),
                        join_timestamp,
                        is_host: state.is_host(&node_id),
                        is_muted,
                        is_deafened,
                    };
                    let changed = existing != Some(&peer);
                    let last_roster_reply = previous_presence.and_then(|p| p.last_roster_reply);
                    let age = if relayed { Duration::from_millis(unix_millis().abs_diff(sent_at)) } else { Duration::ZERO };
                    state.presence.insert(node_id.clone(), PeerPresence {
                        joined_at: join_timestamp,
                        last_seen: Instant::now() - age,
                        last_announcement: sent_at,
                        inactive_since: None,
                        left: false,
                        proof: raw.filter(|raw| raw.len() <= ROSTER_PROOF_MAX_BYTES).map(str::to_owned),
                        last_roster_reply,
                    });
                    let snapshot = changed.then(|| {
                        state.add_or_update_peer(peer);
                        state.clone()
                    });
                    (snapshot, first_announcement, profile_changed)
                };

                if let Some(snapshot) = snapshot {
                    Self::emit_peers_updated(&self.peers_updated_cb, &snapshot);
                }
                if first_announcement && let Some(ref cb) = self.peer_joined_cb {
                    cb(&node_id);
                }
                if profile_changed {
                    self.db.background()
                        .handle_profile_handshake(&node_id, &nickname, avatar_hash.as_deref()).await
                        .map_err(|e| e.to_string())?;
                    if let Some(hash) = avatar_hash {
                        if let Some(cb) = self.avatar_cb.read().await.clone() {
                            cb(&node_id, &hash);
                        }
                    }
                }
            }
            RoomGossipMessage::PeerLeft { join_timestamp, next_host_id, host_term } => {
                if from_id == self.local_node_id {
                    return Ok(());
                }
                {
                    let mut state = self.state.write().await;
                    if state.presence.get(&from_id).is_some_and(|p| {
                        join_timestamp < p.joined_at || (join_timestamp == p.joined_at && p.left)
                    }) {
                        return Ok(());
                    }
                    let was_member = state.get_peer(&from_id).is_some();
                    let old_host = state.host_node_id.clone();
                    let was_host = from_id == old_host && host_term.unwrap_or(0) == state.host_term;
                    if !was_member && !was_host && state.presence.len() >= 4 * MAX_ROOM_PEERS {
                        return Ok(());
                    }
                    let now = Instant::now();
                    state.presence.insert(from_id.clone(), PeerPresence {
                        joined_at: join_timestamp,
                        last_seen: now,
                        last_announcement: sent_at,
                        inactive_since: Some(now),
                        left: true,
                        proof: None,
                        last_roster_reply: None,
                    });
                    state.remove_peer(&from_id);
                    if was_host && self.direct_call.get().is_none() {
                        let successor = next_host_id.map(|id| id.to_string())
                            .filter(|id| id != &from_id);
                        let next_host = successor
                            .or_else(|| state.compute_next_host())
                            .unwrap_or_else(|| self.local_node_id.clone());
                        let term = state.host_term.saturating_add(1);
                        state.set_host_term(next_host, term);
                        *self.last_heartbeat_received.write().await = now;
                    }
                    if !was_member && !was_host {
                        return Ok(());
                    }
                    self.peer_membership_changed(old_host, &state, &HashSet::from([from_id])).await;
                }
            }
            RoomGossipMessage::Heartbeat { host_id, term, roster_hash, .. } => {
                if host_id != from_id {
                    return Err("Heartbeat host_id does not match signer".to_string());
                }
                let (host_changed, request_roster) = {
                    let mut state = self.state.write().await;
                    if term < state.host_term || state.presence.get(&host_id).is_some_and(|p| p.left) {
                        return Ok(());
                    }
                    let now = Instant::now();
                    let host_changed = if host_id != state.host_node_id {
                        if self.direct_call.get().is_some() || !state.presence.get(&host_id)
                            .is_some_and(|p| p.inactive_since.is_none()
                                && now.saturating_duration_since(p.last_seen) < PRESENCE_TIMEOUT)
                        {
                            return Err("Competing host must be an active room member".to_string());
                        }
                        if term == state.host_term
                            && ((term == 0 && self.room_id != "lobby") || host_id > state.host_node_id)
                        {
                            return Ok(());
                        }
                        let previous = state.host_node_id.clone();
                        state.set_host_term(host_id.clone(), term);
                        Some((previous, state.clone()))
                    } else {
                        if term > state.host_term {
                            state.set_host_term(host_id.clone(), term);
                        }
                        if state.last_host_heartbeat.is_some_and(|last| sent_at <= last) {
                            return Ok(());
                        }
                        None
                    };
                    state.last_host_heartbeat = Some(sent_at);
                    *self.last_heartbeat_received.write().await = now;
                    self.has_received_heartbeat.store(true, Ordering::Release);
                    let mismatch = roster_hash.filter(|hash| *hash != state.roster_hash());
                    let mismatch_since = mismatch.map(|hash| {
                        match state.roster_mismatch {
                            Some((previous, since)) if previous == hash => since,
                            _ => now,
                        }
                    });
                    state.roster_mismatch = mismatch.zip(mismatch_since);
                    let request_roster = mismatch_since.is_some_and(|since| {
                        now.saturating_duration_since(since) >= ROSTER_MISMATCH_GRACE
                    }) && state.roster_request.as_ref().is_none_or(|(_, _, last)| {
                            now.saturating_duration_since(*last) >= ROSTER_REQUEST_INTERVAL
                        });
                    if request_roster {
                        state.roster_request = Some((host_id.clone(), term, now));
                    }
                    (host_changed, request_roster.then(|| state.roster()))
                };
                if let Some((old_host_id, snapshot)) = host_changed {
                    Self::emit_host_changed(&self.host_changed_cb, &HostChangedPayload {
                        room_id: self.room_id.clone(),
                        old_host_id,
                        new_host_id: host_id.clone(),
                    });
                    Self::emit_peers_updated(&self.peers_updated_cb, &snapshot);
                }
                if let Some(known_members) = request_roster {
                    self.broadcast_gossip(RoomGossipMessage::RosterRequest { host_id, term, known_members }).await?;
                }
            }
            RoomGossipMessage::RosterRequest { host_id, term, known_members } => {
                if host_id == self.local_node_id {
                    self.reply_to_roster_request(from_id, term, known_members).await?;
                }
            }
            RoomGossipMessage::RosterSnapshot { recipient, term, members, proofs } => {
                if recipient != self.local_node_id {
                    return Ok(());
                }
                if members.len() > MAX_ROOM_PEERS || proofs.len() > 5 {
                    return Err("Room roster response exceeds the size limit".to_string());
                }
                {
                    let state = self.state.read().await;
                    if state.host_node_id != from_id || state.host_term != term
                        || !state.roster_request.as_ref().is_some_and(|(host, requested_term, at)| {
                            host == &from_id && *requested_term == term && at.elapsed() < PRESENCE_TIMEOUT
                        })
                    {
                        return Ok(());
                    }
                }
                let members: HashSet<_> = members.into_iter().collect();
                let mut replay = GossipReplayCache::default();
                for proof in proofs {
                    let now = unix_millis();
                    if proof.len() > ROSTER_PROOF_MAX_BYTES {
                        continue;
                    }
                    if let Ok((signer, announcement @ RoomGossipMessage::PeerJoined { .. }, timestamp)) =
                        open_gossip(&self.gossip_topic, proof.as_bytes(), now, &mut replay)
                        && members.contains(&signer)
                        && now.abs_diff(timestamp) < PRESENCE_TIMEOUT.as_millis() as u64
                    {
                        Box::pin(self.handle_verified_gossip(signer, announcement, timestamp, Some(&proof), true)).await?;
                    }
                }
            }
            RoomGossipMessage::TransferHost { new_host_id, term } => {
                self.handle_transfer_host(&from_id, &new_host_id, term).await?;
            }
            RoomGossipMessage::PeerStateUpdate {
                node_id,
                is_muted,
                is_deafened,
            } => {
                if node_id != from_id {
                    return Err("PeerStateUpdate node_id does not match signer".to_string());
                }
                let st_clone = {
                    let mut state = self.state.write().await;
                    if let Some(peer) = state.get_peer_mut(&node_id) {
                        peer.is_muted = is_muted;
                        peer.is_deafened = is_deafened;
                    }
                    state.clone()
                };
                Self::emit_peers_updated(&self.peers_updated_cb, &st_clone);
            }
            RoomGossipMessage::RelayRequest {
                from_node: _,
                target_node: _,
            } => {
                // Relay route setup/handshake
            }
            RoomGossipMessage::ProfileHandshake {
                node_id,
                nickname,
                avatar_hash,
            } => {
                if !node_id.is_empty() && node_id != from_id {
                    return Err("ProfileHandshake node_id does not match signer".to_string());
                }
                if !node_id.is_empty() && node_id != self.local_node_id {
                    let st_clone = {
                        let mut state = self.state.write().await;
                        if let Some(peer) = state.get_peer_mut(&node_id) {
                            peer.nickname = nickname.clone();
                            peer.avatar_hash = avatar_hash.clone();
                        }
                        state.clone()
                    };
                    Self::emit_peers_updated(&self.peers_updated_cb, &st_clone);
                    let _ = self
                        .db.background()
                        .handle_profile_handshake(&node_id, &nickname, avatar_hash.as_deref()).await;
                    if let Some(ref hash) = avatar_hash {
                        let cb_opt = self.avatar_cb.read().await.clone();
                        if let Some(cb) = cb_opt {
                            cb(&node_id, hash);
                        }
                    }
                }
            }
            RoomGossipMessage::ChatMessage {
                message_id,
                sender_id,
                content,
                attachment_hash,
                attachment_name,
                timestamp,
            } => {
                if sender_id != from_id {
                    return Err("ChatMessage sender_id does not match signer".to_string());
                }
                if sender_id == self.local_node_id {
                    return Ok(());
                }
                if !self.is_room_member(&from_id).await {
                    return Err("ChatMessage must come from a room member".to_string());
                }
                validate_room_message(&content, attachment_name.as_deref())?;
                let msg = Message {
                    id: message_id,
                    chat_id: self.room_id.clone(),
                    sender_id,
                    content,
                    attachment_hash,
                    attachment_name,
                    timestamp,
                    delivered: 1,
                    is_edited: 0,
                };
                let inserted = self.db.background().insert_message_if_absent(&msg).await.map_err(|e| e.to_string())?;
                if !inserted && self.db.background().get_message(&msg.id).await.map_err(|e| e.to_string())?
                    .is_some_and(|existing| existing.chat_id != self.room_id)
                {
                    return Err("message ID already belongs to a different chat".to_string());
                }
                if inserted {
                    if let Some(ref cb) = self.chat_message_cb {
                        cb(&msg);
                    }
                }
            }
            RoomGossipMessage::MessageEdited { message_id, new_content } => {
                validate_room_message(&new_content, None)?;
                let target = self.db.background().get_message(&message_id).await.map_err(|e| e.to_string())?;
                match target {
                    Some(existing) if existing.sender_id == from_id && existing.chat_id == self.room_id => {}
                    Some(_) => return Err("MessageEdited signer is not the message author".to_string()),
                    None => return Ok(()),
                }
                if !self.db.background().edit_authored_message(&message_id, &self.room_id, &from_id, &new_content)
                    .await.map_err(|e| e.to_string())?
                {
                    return Ok(());
                }
                if let Some(ref cb) = self.chat_edit_cb {
                    cb(&message_id, &new_content);
                }
            }
            RoomGossipMessage::MessageDeleted { message_id } => {
                let target = self.db.background().get_message(&message_id).await.map_err(|e| e.to_string())?;
                match target {
                    Some(existing) if existing.sender_id == from_id && existing.chat_id == self.room_id => {}
                    Some(_) => return Err("MessageDeleted signer is not the message author".to_string()),
                    None => return Ok(()),
                }
                if !self.db.background().delete_authored_message(&message_id, &self.room_id, &from_id)
                    .await.map_err(|e| e.to_string())?
                {
                    return Ok(());
                }
                if let Some(ref cb) = self.chat_delete_cb {
                    cb(&message_id);
                }
            }
        }
        Ok(())
    }

    /// Sends a room chat message, saves it locally, and broadcasts it over the gossip channel.
    pub async fn send_room_chat(
        &self,
        content: String,
        attachment_hash: Option<String>,
        attachment_name: Option<String>,
    ) -> Result<Message, String> {
        validate_room_message(&content, attachment_name.as_deref())?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let id = format!(
            "msg_{}_{}_{}",
            self.local_node_id,
            now,
            crate::network::file_transfer::next_message_seq()
        );

        let msg = Message {
            id: id.clone(),
            chat_id: self.room_id.clone(),
            sender_id: self.local_node_id.clone(),
            content: content.clone(),
            attachment_hash: attachment_hash.clone(),
            attachment_name: attachment_name.clone(),
            timestamp: now,
            delivered: 0,
            is_edited: 0,
        };

        self.db.background().insert_message(&msg).await.map_err(|e| e.to_string())?;

        let gossip_msg = RoomGossipMessage::ChatMessage {
            message_id: id,
            sender_id: self.local_node_id.clone(),
            content,
            attachment_hash,
            attachment_name,
            timestamp: now,
        };

        self.broadcast_gossip(gossip_msg).await?;
        self.db.background().mark_message_delivered(&msg.id).await.map_err(|e| e.to_string())?;

        Ok(Message { delivered: 1, ..msg })
    }


    /// Accepts audio only from an authenticated member of the current room.
    pub async fn handle_incoming_datagram(
        &self,
        from_node: &str,
        raw_data: &[u8],
    ) -> Result<Option<AudioPacket>, String> {
        let state = self.state.read().await;
        if state.get_peer(from_node).is_none() {
            return Err(format!("audio datagram from non-member {from_node}"));
        }
        let from = PublicKey::from_str(from_node).map_err(|e| e.to_string())?;
        let (route, session, seq, opus) = decode_audio_datagram(&self.gossip_topic, raw_data)?;
        let (origin, target) = match route {
            AudioRoute::Direct => (from, None),
            AudioRoute::RelayRequest(target) => {
                if state.host_node_id != self.local_node_id
                    || target == from
                    || state.get_peer(&target.to_string()).is_none()
                {
                    return Err("invalid audio relay request".to_string());
                }
                (from, Some(target))
            }
            AudioRoute::Forwarded(origin) => {
                let origin_id = origin.to_string();
                if state.host_node_id != from_node
                    || origin_id == self.local_node_id
                    || state.get_peer(&origin_id).is_none()
                {
                    return Err("unauthorized forwarded audio".to_string());
                }
                (origin, None)
            }
        };
        if state.presence.get(&origin.to_string()).is_some_and(|presence| presence.joined_at != session) {
            return Err("Audio datagram belongs to a different sender session".to_string());
        }
        if !self.audio_rate_limit.lock().await.admit(Instant::now(), origin, target) {
            return Err("audio rate limit exceeded".to_string());
        }
        if let Some(target) = target.filter(|id| id.to_string() != self.local_node_id) {
            let frame = encode_audio_datagram(&self.gossip_topic, AudioRoute::Forwarded(origin), session, seq, opus)?;
            self.forwarded_datagram_tx
                .send((target.to_string(), frame))
                .map_err(|_| "audio forwarder is unavailable".to_string())?;
            return Ok(None);
        }
        Ok(Some(AudioPacket { sender_id: origin.to_string(), session, seq, opus_data: opus.to_vec() }))
    }

    pub async fn is_room_member(&self, node_id: &str) -> bool {
        self.state.read().await.get_peer(node_id).is_some()
    }

    /// Prepares a direct frame or a request to the current host for a failed direct route.
    pub async fn prepare_audio_datagram(
        &self,
        target_id: &str,
        seq: u64,
        opus_data: Vec<u8>,
    ) -> Result<(String, Vec<u8>), String> {
        let requires_relay = self.relay_targets.read().await.contains(target_id);
        let host_id = self.state.read().await.host_node_id.clone();
        let (destination, route) = if requires_relay && host_id != self.local_node_id && host_id != target_id {
            let target = PublicKey::from_str(target_id).map_err(|e| e.to_string())?;
            (host_id, AudioRoute::RelayRequest(target))
        } else {
            (target_id.to_string(), AudioRoute::Direct)
        };
        let bytes = encode_audio_datagram(&self.gossip_topic, route, self.join_timestamp, seq, &opus_data)?;
        Ok((destination, bytes))
    }

    /// Broadcasts an Opus audio frame to all remote peers in the room.
    /// Returns destination node IDs and prepared datagram bytes (either direct or relayed via Host).
    pub async fn broadcast_audio_frame(&self, seq: u64, opus_data: &[u8]) -> Vec<(String, Vec<u8>)> {
        let peers = {
            let st = self.state.read().await;
            st.peers.iter().map(|p| p.node_id.clone()).collect::<Vec<_>>()
        };

        let mut datagrams = Vec::new();
        for peer_id in peers {
            if peer_id == self.local_node_id {
                continue;
            }
            if let Ok(datagram) = self.prepare_audio_datagram(&peer_id, seq, opus_data.to_vec()).await {
                datagrams.push(datagram);
            }
        }
        datagrams
    }



    /// Evaluates direct connection status with 3-second timeout.
    /// If direct QUIC connection cannot be established within 3s, marks peer as requiring relay fallback.
    pub async fn evaluate_direct_connection<F, Fut>(&self, target_id: &str, connect_fn: F)
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<(), String>>,
    {
        match tokio::time::timeout(Duration::from_secs(3), connect_fn()).await {
            Ok(Ok(())) => {
                let mut relays = self.relay_targets.write().await;
                relays.remove(target_id);
            }
            _ => {
                // Timed out (> 3s) or failed: activate Symmetric NAT relay fallback
                let mut relays = self.relay_targets.write().await;
                relays.insert(target_id.to_string());
            }
        }
    }

    /// Marks a peer as requiring relay fallback or not.
    pub async fn set_peer_relay_fallback(&self, target_id: &str, needs_relay: bool) {
        let mut relays = self.relay_targets.write().await;
        if needs_relay {
            relays.insert(target_id.to_string());
        } else {
            relays.remove(target_id);
        }
    }

    /// Exchanges profile handshake: auto-updates local `contacts` SQLite table.
    pub fn handle_profile_handshake(
        &self,
        peer_node_id: &str,
        handshake: &ProfileHandshake,
    ) -> Result<Contact, String> {
        self.db
            .handle_profile_handshake(peer_node_id, &handshake.nickname, handshake.avatar_hash.as_deref())
            .map_err(|e| e.to_string())
    }

    pub async fn set_avatar_cb(&self, cb: AvatarHandshakeCallback) {
        *self.avatar_cb.write().await = Some(cb);
    }

    pub(crate) fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    async fn leave_and_close(&self) {
        if self.closing.load(Ordering::Acquire) {
            return;
        }
        let (next_host_id, host_term) = {
            let state = self.state.read().await;
            if state.is_host(&self.local_node_id) {
                let successor =
                state.peers.iter()
                    .filter(|peer| peer.node_id != self.local_node_id)
                    .map(|peer| &peer.node_id)
                    .min()
                    .and_then(|id| id.parse().ok());
                (successor, Some(state.host_term))
            } else {
                (None, None)
            }
        };
        let departure = RoomGossipMessage::PeerLeft {
            join_timestamp: self.join_timestamp,
            next_host_id,
            host_term,
        };
        for attempt in 0..3 {
            let send = async {
                let sender = self.gossip_sender.lock().await;
                self.send_gossip(sender.as_ref(), departure.clone()).await
            };
            match tokio::time::timeout(Duration::from_secs(1), send).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => eprintln!("[Room] Could not announce departure: {err}"),
                Err(_) => eprintln!("[Room] Timed out announcing departure"),
            }
            if attempt < 2 {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
        self.closing.store(true, Ordering::Release);
        self.close().await;
    }

    /// Closes the room session and terminates background tasks.
    pub async fn close(&self) {
        self.closing.store(true, Ordering::Release);
        let _ = self.cancel_tx.send(());
        let mut task_lock = self.heartbeat_task.lock().await;
        if let Some(task) = task_lock.take() {
            task.abort();
        }
        let mut g_lock = self.gossip_task.lock().await;
        if let Some(task) = g_lock.take() {
            task.abort();
        }
        self.gossip_sender.lock().await.take();
    }
}

impl Drop for RoomSession {
    fn drop(&mut self) {
        let _ = self.cancel_tx.send(());
    }
}

// ============================================================================
// 5. Room Manager & Audio Protocol Handler
// ============================================================================

#[derive(Clone)]
pub struct AudioProtocolHandler {
    room_manager: RoomManager,
}

impl AudioProtocolHandler {
    pub fn new(room_manager: RoomManager) -> Self {
        Self { room_manager }
    }
}

impl std::fmt::Debug for AudioProtocolHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AudioProtocolHandler")
    }
}

impl iroh::protocol::ProtocolHandler for AudioProtocolHandler {
    fn accept(
        &self,
        connection: Connection,
    ) -> impl std::future::Future<Output = Result<(), iroh::protocol::AcceptError>> + Send {
        let rm = self.room_manager.clone();
        async move {
            rm.register_audio_connection(connection).await;
            Ok(())
        }
    }
}

struct RoomManagerInner {
    pub current_room: Option<Arc<RoomSession>>,
    pub local_node_id: String,
    pub secret_key: SecretKey,
    pub avatar_cb: Option<AvatarHandshakeCallback>,
    pub audio_manager: Option<Arc<AudioManager>>,
}

#[derive(Clone)]
pub struct RoomManager {
    pub node_manager: Option<NodeManager>,
    /// Live identity shared with `NodeManager`; updated in place after a device sync import.
    identity: Option<Arc<std::sync::RwLock<(SecretKey, String)>>>,
    inner: Arc<RwLock<RoomManagerInner>>,
    audio_connections: Arc<RwLock<HashMap<String, Connection>>>,
    sent_audio_packets: Arc<AtomicU64>,
    recv_audio_packets: Arc<AtomicU64>,
    dropped_audio_packets: Arc<AtomicU64>,
    last_audio_log: Arc<RwLock<Instant>>,
    db: Database,
    app_handle: Option<tauri::AppHandle>,
}

impl RoomManager {
    pub fn new(
        node_manager: NodeManager,
        db: Database,
        app_handle: Option<tauri::AppHandle>,
    ) -> Self {
        let (secret_key, local_node_id) = node_manager.get_identity_sync();
        let identity = Some(node_manager.identity_handle());

        let inner = Arc::new(RwLock::new(RoomManagerInner {
            current_room: None,
            local_node_id,
            secret_key,
            avatar_cb: None,
            audio_manager: None,
        }));

        Self {
            node_manager: Some(node_manager),
            identity,
            inner,
            audio_connections: Arc::new(RwLock::new(HashMap::new())),
            sent_audio_packets: Arc::new(AtomicU64::new(0)),
            recv_audio_packets: Arc::new(AtomicU64::new(0)),
            dropped_audio_packets: Arc::new(AtomicU64::new(0)),
            last_audio_log: Arc::new(RwLock::new(Instant::now())),
            db,
            app_handle,
        }
    }

    pub fn new_standalone(
        local_node_id: String,
        secret_key: SecretKey,
        db: Database,
        app_handle: Option<tauri::AppHandle>,
    ) -> Self {
        let inner = Arc::new(RwLock::new(RoomManagerInner {
            current_room: None,
            local_node_id,
            secret_key,
            avatar_cb: None,
            audio_manager: None,
        }));

        Self {
            node_manager: None,
            identity: None,
            inner,
            audio_connections: Arc::new(RwLock::new(HashMap::new())),
            sent_audio_packets: Arc::new(AtomicU64::new(0)),
            recv_audio_packets: Arc::new(AtomicU64::new(0)),
            dropped_audio_packets: Arc::new(AtomicU64::new(0)),
            last_audio_log: Arc::new(RwLock::new(Instant::now())),
            db,
            app_handle,
        }
    }

    pub fn create_audio_handler(&self) -> AudioProtocolHandler {
        AudioProtocolHandler::new(self.clone())
    }

    pub async fn set_audio_manager(&self, am: Arc<AudioManager>) {
        let mut inner = self.inner.write().await;
        inner.audio_manager = Some(am);
    }

    pub async fn get_audio_manager(&self) -> Option<Arc<AudioManager>> {
        let inner = self.inner.read().await;
        inner.audio_manager.clone()
    }

    /// Returns the identity used for new rooms: the live shared identity when available.
    fn live_identity(&self) -> Option<(SecretKey, String)> {
        self.identity
            .as_ref()
            .and_then(|handle| handle.read().ok().map(|guard| guard.clone()))
    }

    pub async fn get_local_node_id(&self) -> String {
        if let Some((_, node_id)) = self.live_identity() {
            return node_id;
        }
        let inner = self.inner.read().await;
        inner.local_node_id.clone()
    }

    /// Closes the active room if the identity changed since it was joined, so no room keeps
    /// signing gossip with a key that peers no longer expect.
    pub async fn leave_room_if_identity_changed(&self) {
        let Some((_, live_id)) = self.live_identity() else { return };
        let stale = {
            let inner = self.inner.read().await;
            inner.local_node_id != live_id
        };
        if stale {
            self.leave_room().await;
        }
    }

    pub async fn register_audio_connection(&self, connection: Connection) {
        let inner = self.inner.read().await;
        if inner.current_room.is_none() {
            connection.close(0u32.into(), b"No active room");
            return;
        }
        let node_id = connection.remote_id().to_string();
        {
            let mut conns = self.audio_connections.write().await;
            conns.insert(node_id.clone(), connection.clone());
        }
        drop(inner);

        let rm = self.clone();
        tokio::spawn(async move {
            while let Ok(dgram) = connection.read_datagram().await {
                rm.handle_incoming_audio_datagram(&node_id, &dgram).await;
            }
            let mut conns = rm.audio_connections.write().await;
            if conns.get(&node_id).is_some_and(|active| active.stable_id() == connection.stable_id()) {
                conns.remove(&node_id);
            }
        });
    }

    pub async fn remove_audio_connection(&self, node_id: &str) {
        let mut conns = self.audio_connections.write().await;
        conns.remove(node_id);
    }

    async fn close_room_audio_connections(&self) {
        for (_, connection) in self.audio_connections.write().await.drain() {
            connection.close(0u32.into(), b"Room session ended");
        }
    }

    pub async fn handle_incoming_audio_datagram(&self, sender_id: &str, raw_data: &[u8]) {
        self.recv_audio_packets.fetch_add(1, Ordering::Relaxed);
        self.log_audio_stats_if_needed().await;

        let (room, audio) = {
            let inner = self.inner.read().await;
            let Some(room) = &inner.current_room else { return };
            (room.clone(), inner.audio_manager.clone())
        };

        match room.handle_incoming_datagram(sender_id, raw_data).await {
            Ok(Some(packet)) => {
                let Some(audio) = audio else { return };
                let initial_volume = audio.initial_peer_volume(&packet.sender_id).await;
                let inner = self.inner.read().await;
                if !inner.current_room.as_ref().is_some_and(|active| Arc::ptr_eq(active, &room)) {
                    return;
                }
                let state = room.state.read().await;
                if state.get_peer(&packet.sender_id).is_some()
                    && state.presence.get(&packet.sender_id).is_none_or(|presence| presence.joined_at == packet.session)
                {
                    let _ = audio.handle_incoming_audio_packet(&packet, initial_volume);
                }
            }
            Ok(None) => {}
            Err(_) => { self.dropped_audio_packets.fetch_add(1, Ordering::Relaxed); }
        }
    }

    async fn broadcast_audio(&self, room: &Arc<RoomSession>, seq: u64, opus_data: Vec<u8>) {
        let inner = self.inner.read().await;
        if !inner.current_room.as_ref().is_some_and(|active| Arc::ptr_eq(active, room)) {
            return;
        }

        let datagrams = room.broadcast_audio_frame(seq, &opus_data).await;
        if datagrams.is_empty() {
            return;
        }

        let conns = self.audio_connections.read().await;
        for (dest_id, bytes) in datagrams {
            self.send_audio_datagram(conns.get(&dest_id), bytes);
        }
        drop(conns);
        drop(inner);
        self.log_audio_stats_if_needed().await;
    }

    fn send_audio_datagram(&self, conn: Option<&Connection>, bytes: Vec<u8>) {
        let sent = conn.is_some_and(|conn| {
            conn.max_datagram_size().is_some_and(|max| bytes.len() <= max)
                && conn.send_datagram(Bytes::from(bytes)).is_ok()
        });
        let counter = if sent { &self.sent_audio_packets } else { &self.dropped_audio_packets };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub async fn log_audio_stats_if_needed(&self) {
        let now = Instant::now();
        let should_log = {
            let last = self.last_audio_log.read().await;
            now.duration_since(*last) >= Duration::from_secs(3)
        };

        if should_log {
            let mut last = self.last_audio_log.write().await;
            if now.duration_since(*last) >= Duration::from_secs(3) {
                *last = now;
                let sent = self.sent_audio_packets.load(Ordering::Relaxed);
                let recv = self.recv_audio_packets.load(Ordering::Relaxed);
                let dropped = self.dropped_audio_packets.load(Ordering::Relaxed);
                if sent > 0 || recv > 0 || dropped > 0 {
                    println!("[Audio Stats] Sent: {sent} | Received: {recv} | Dropped: {dropped}");
                }
            }
        }
    }

    pub async fn connect_peer_audio(&self, peer_node_id: &str) {
        if peer_node_id == self.get_local_node_id().await {
            return;
        }

        {
            let conns = self.audio_connections.read().await;
            if conns.contains_key(peer_node_id) {
                return;
            }
        }

        let endpoint = match self.node_manager.as_ref() {
            Some(nm) => match nm.get_endpoint().await {
                Some(ep) => ep,
                None => return,
            },
            None => return,
        };

        let target_pk = match PublicKey::from_str(peer_node_id) {
            Ok(pk) => pk,
            Err(_) => return,
        };

        let addr = EndpointAddr::new(target_pk);
        let connect_res = tokio::time::timeout(
            Duration::from_millis(3000),
            endpoint.connect(addr, AUDIO_ALPN),
        )
        .await;

        match connect_res {
            Ok(Ok(connection)) => {
                if let Some(ref nm) = self.node_manager {
                    nm.record_peer_connection(target_pk).await;
                }
                self.register_audio_connection(connection).await;
                if let Some(room) = self.get_current_room().await {
                    room.set_peer_relay_fallback(peer_node_id, false).await;
                }
            }
            _ => {
                if let Some(room) = self.get_current_room().await {
                    room.set_peer_relay_fallback(peer_node_id, true).await;
                }
            }
        }
    }

    pub async fn set_avatar_cb(&self, cb: AvatarHandshakeCallback) {
        let mut inner = self.inner.write().await;
        inner.avatar_cb = Some(cb);
    }

    pub async fn create_or_join_room(
        &self,
        room_id_or_ticket: &str,
        host_id: Option<&str>,
    ) -> Result<Arc<RoomSession>, String> {
        self.open_room(room_id_or_ticket, host_id, None).await
    }

    pub async fn create_direct_call(&self, recipient: PublicKey) -> Result<Arc<RoomSession>, String> {
        self.open_room("Direct call", None, Some(recipient)).await
    }

    async fn open_room(
        &self,
        room_id_or_ticket: &str,
        host_id: Option<&str>,
        call_recipient: Option<PublicKey>,
    ) -> Result<Arc<RoomSession>, String> {
        let input = room_id_or_ticket.trim();
        let parsed = if input.starts_with("ticket_") {
            Some(RoomTicket::from_ticket_string(input)?)
        } else {
            RoomTicket::from_ticket_string(input).ok()
        };
        let is_joining = parsed.is_some();
        let valid_name = |name: &str| {
            !name.is_empty() && name.len() <= 128 && name.trim() == name
                && PublicKey::from_str(name).is_err()
        };

        let mut inner = self.inner.write().await;
        if let Some((secret_key, local_node_id)) = self.live_identity() {
            inner.secret_key = secret_key;
            inner.local_node_id = local_node_id;
        }

        let ticket = if let Some(ticket) = parsed {
            if !valid_name(&ticket.name)
                || matches!(&ticket.topic, RoomTopic::Lobby) && ticket.name != "lobby"
                || (ticket.direct_call.is_none() && matches!(&ticket.topic, RoomTopic::Private { .. })
                    && ticket.name == "lobby")
            {
                return Err("Invalid room invitation ticket".to_string());
            }
            if let Some(call) = &ticket.direct_call {
                let caller = call.caller.to_string();
                if host_id.is_some_and(|host| host != caller)
                    || !ticket.matches_direct_call(&caller, &inner.local_node_id)
                {
                    return Err("Invitation belongs to a different direct call".to_string());
                }
            }
            ticket
        } else {
            if !valid_name(input) {
                return Err("Invalid room name".to_string());
            }
            let direct_call = call_recipient.map(|recipient| DirectCall {
                caller: inner.secret_key.public(),
                recipient,
            });
            if direct_call.as_ref().is_some_and(|call| call.caller == call.recipient) {
                return Err("Cannot call your own node".to_string());
            }
            if let Some(existing) = &inner.current_room {
                if existing.local_node_id == inner.local_node_id
                    && direct_call.is_none()
                    && existing.direct_call.get().is_none()
                    && existing.state.read().await.room_name == input
                {
                    return Ok(existing.clone());
                }
            }
            let mut ticket = RoomTicket::new(input, direct_call);
            if let Some(nm) = &self.node_manager {
                ticket.bootstrap_nodes.extend(nm.get_node_addr().await);
            }
            if ticket.direct_call.is_some() && self.node_manager.is_some()
                && ticket.bootstrap_nodes.is_empty()
            {
                return Err("Room networking is still starting".to_string());
            }
            ticket
        };

        let topic_id = ticket.topic_id();
        let room_id = ticket.room_id();
        let effective_host_id = if let Some(call) = &ticket.direct_call {
            call.caller.to_string()
        } else if let Some(host) = host_id {
            let host = PublicKey::from_str(host).map_err(|_| "Invalid room host ID".to_string())?;
            if is_joining && ticket.bootstrap_nodes.first().is_none_or(|addr| addr.id != host) {
                return Err("Invitation does not match the room host".to_string());
            }
            host.to_string()
        } else if is_joining {
            ticket.bootstrap_nodes.first().map(|addr| addr.id.to_string())
                .unwrap_or_else(|| inner.local_node_id.clone())
        } else {
            inner.local_node_id.clone()
        };

        if let Some(existing) = &inner.current_room {
            if existing.gossip_topic == topic_id && existing.local_node_id == inner.local_node_id {
                return Ok(existing.clone());
            }
        }

        let mut bootstrap_ids = Vec::new();
        let bootstrap_nodes = if is_joining { ticket.bootstrap_nodes.clone() } else { Vec::new() };
        if let Some(nm) = &self.node_manager {
            for node_addr in &bootstrap_nodes {
                nm.add_node_addr(node_addr.clone()).await;
                bootstrap_ids.push(node_addr.id);
            }
        }
        let generated_ticket_str = ticket.to_ticket_string()?;

        // Subscribe to iroh-gossip
        let (gossip_sender, gossip_receiver) = if let Some(ref nm) = self.node_manager {
            let gossip = nm.get_gossip().await.ok_or_else(|| "Room networking is still starting".to_string())?;
            let topic = gossip.subscribe(TopicId::from(topic_id), bootstrap_ids).await
                .map_err(|error| format!("Failed to subscribe to room: {error}"))?;
            let (sender, receiver) = topic.split();
            (Some(sender), Some(receiver))
        } else {
            (None, None)
        };

        if let Some(existing) = &inner.current_room {
            if let Some(audio) = &inner.audio_manager {
                audio.set_packet_sender(None);
            }
            existing.leave_and_close().await;
        }
        self.close_room_audio_connections().await;
        if let Some(audio) = &inner.audio_manager {
            audio.clear_room_audio();
        }

        let host_changed_cb = self.app_handle.as_ref().map(|app| {
            let app_handle = app.clone();
            let cb: HostChangedCallback = Arc::new(move |payload: &HostChangedPayload| {
                use tauri::Emitter;
                let _ = app_handle.emit(EVENT_HOST_CHANGED, payload);
            });
            cb
        });

        let chat_message_cb = self.app_handle.as_ref().map(|app| {
            let app_handle = app.clone();
            let cb: ChatMessageCallback = Arc::new(move |msg: &Message| {
                use tauri::Emitter;
                let _ = app_handle.emit(
                    crate::ipc::events::EVENT_CHAT_MESSAGE,
                    crate::ipc::events::ChatMessagePayload {
                        message: msg.clone(),
                    },
                );
            });
            cb
        });

        let peers_updated_cb = self.app_handle.as_ref().map(|app| {
            let app_handle = app.clone();
            let cb: PeersUpdatedCallback = Arc::new(move |st: &RoomState| {
                use tauri::Emitter;
                let _ = app_handle.emit(EVENT_PEERS_UPDATED, st);
            });
            cb
        });

        let rm_for_peer = self.clone();
        let peer_joined_cb: PeerJoinedCallback = Arc::new(move |peer_id: &str| {
            let rm = rm_for_peer.clone();
            let pid = peer_id.to_string();
            tokio::spawn(async move {
                rm.connect_peer_audio(&pid).await;
            });
        });

        let chat_edit_cb = self.app_handle.as_ref().map(|app| {
            let app_handle = app.clone();
            let cb: ChatMessageEditedCallback = Arc::new(move |msg_id: &str, new_content: &str| {
                use tauri::Emitter;
                let _ = app_handle.emit(
                    crate::ipc::events::EVENT_CHAT_MESSAGE_EDITED,
                    crate::ipc::events::MessageEditedPayload {
                        message_id: msg_id.to_string(),
                        new_content: new_content.to_string(),
                    },
                );
            });
            cb
        });

        let chat_delete_cb = self.app_handle.as_ref().map(|app| {
            let app_handle = app.clone();
            let cb: ChatMessageDeletedCallback = Arc::new(move |msg_id: &str| {
                use tauri::Emitter;
                let _ = app_handle.emit(
                    crate::ipc::events::EVENT_CHAT_MESSAGE_DELETED,
                    crate::ipc::events::MessageDeletedPayload {
                        message_id: msg_id.to_string(),
                    },
                );
            });
            cb
        });

        let session = RoomSession::with_topic_and_callbacks(
            topic_id,
            room_id.clone(),
            inner.local_node_id.clone(),
            inner.secret_key.clone(),
            effective_host_id.clone(),
            self.db.clone(),
            host_changed_cb,
            chat_message_cb,
            peers_updated_cb.clone(),
            Some(peer_joined_cb),
            chat_edit_cb,
            chat_delete_cb,
        );

        if let Some(s) = gossip_sender {
            *session.gossip_sender.lock().await = Some(s);
        }

        if let Some(call) = ticket.direct_call {
            let _ = session.direct_call.set(call);
        }
        if let Some(audio) = &inner.audio_manager {
            let _ = session.playback.set(audio.clone());
        }
        {
            let mut st = session.state.write().await;
            st.room_name = ticket.name;
            st.ticket = Some(generated_ticket_str);
        }

        // Fetch our user profile to set nickname & avatar
        let (nickname, avatar_hash) = if let Some(ref nm) = self.node_manager {
            let p = nm.get_my_profile().await;
            (p.nickname, p.avatar_hash)
        } else {
            ("Host".to_string(), None)
        };
        session.set_local_profile(nickname.clone(), avatar_hash.clone()).await;

        // Add the local peer and show the invitation host until their first announcement.
        let now_ts = session.join_timestamp;
        let is_me_host = inner.local_node_id == effective_host_id;

        {
            let mut st = session.state.write().await;
            st.add_or_update_peer(PeerInfo {
                node_id: inner.local_node_id.clone(),
                nickname: nickname.clone(),
                avatar_hash: avatar_hash.clone(),
                join_timestamp: now_ts,
                is_host: is_me_host,
                is_muted: false,
                is_deafened: false,
            });

            if !is_me_host {
                let host_contact = self.db.background().get_contact(&effective_host_id).await.ok().flatten();
                let host_nickname = host_contact
                    .as_ref()
                    .map(|c| c.nickname.clone())
                    .unwrap_or_else(|| {
                        let s = if effective_host_id.len() >= 4 {
                            &effective_host_id[..4]
                        } else {
                            &effective_host_id
                        };
                        format!("Host_{}", s)
                    });
                let host_avatar = host_contact.and_then(|c| c.avatar_path);

                st.add_or_update_peer(PeerInfo {
                    node_id: effective_host_id.clone(),
                    nickname: host_nickname,
                    avatar_hash: host_avatar,
                    join_timestamp: now_ts.saturating_sub(1000),
                    is_host: true,
                    is_muted: false,
                    is_deafened: false,
                });
            }
        }

        // Emit peers updated immediately so UI shows both host and joiner right away
        {
            let st = session.state.read().await;
            RoomSession::emit_peers_updated(&peers_updated_cb, &st);
        }

        // Wire packet sender from audio manager if available
        if let Some(ref am) = inner.audio_manager {
            let (send_frames, mut frames) = tokio::sync::mpsc::channel(4);
            let drops = self.dropped_audio_packets.clone();
            let packet_sender: AudioPacketSender = Arc::new(move |seq, opus_data| {
                if send_frames.try_send((seq, opus_data)).is_err() {
                    drops.fetch_add(1, Ordering::Relaxed);
                }
            });
            let room = session.clone();
            let manager = self.clone();
            let mut cancel = room.cancel_tx.subscribe();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        biased;
                        _ = cancel.recv() => break,
                        frame = frames.recv() => {
                            let Some((seq, opus)) = frame else { break };
                            manager.broadcast_audio(&room, seq, opus).await;
                        }
                    }
                }
            });
            am.set_packet_sender(Some(packet_sender));
        }

        // Host forwarding loop for relayed datagrams
        let mut fwd_rx = session.forwarded_datagram_tx.subscribe();
        let mut cancel = session.cancel_tx.subscribe();
        let manager = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.recv() => break,
                    frame = fwd_rx.recv() => match frame {
                        Ok((target_id, payload)) => {
                            let conns = manager.audio_connections.read().await;
                            manager.send_audio_datagram(conns.get(&target_id), payload);
                        }
                        Err(broadcast::error::RecvError::Lagged(count)) => {
                            manager.dropped_audio_packets.fetch_add(count, Ordering::Relaxed);
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        });

        // Connect peer audio in the background for host and bootstrap nodes
        let rm_conn = self.clone();
        let eff_host = effective_host_id.clone();
        let boot_nodes = bootstrap_nodes.clone();
        tokio::spawn(async move {
            if eff_host != rm_conn.get_local_node_id().await {
                rm_conn.connect_peer_audio(&eff_host).await;
            }
            for node_addr in boot_nodes {
                rm_conn.connect_peer_audio(&node_addr.id.to_string()).await;
            }
        });

        // Attach gossip receiver loop if available
        if let Some(recv) = gossip_receiver {
            session.attach_gossip_receiver(recv);
        }

        if let Some(ref cb) = inner.avatar_cb {
            session.set_avatar_cb(cb.clone()).await;
        }

        inner.current_room = Some(session.clone());
        let announce = session.clone();
        tokio::spawn(async move { announce.announce_presence().await });
        Ok(session)
    }

    pub async fn get_room_ticket(&self) -> Option<String> {
        let inner = self.inner.read().await;
        if let Some(room) = &inner.current_room {
            let st = room.state.read().await;
            st.ticket.clone()
        } else {
            None
        }
    }

    pub async fn get_current_room(&self) -> Option<Arc<RoomSession>> {
        let inner = self.inner.read().await;
        inner.current_room.clone()
    }

    pub async fn get_room_state(&self) -> Result<Option<RoomState>, String> {
        let inner = self.inner.read().await;
        if let Some(room) = &inner.current_room {
            let st = room.state.read().await;
            Ok(Some(st.clone()))
        } else {
            Ok(None)
        }
    }

    /// Tauri command implementation:
    /// Verifies caller is current host, signs target_node_id, broadcasts `TransferHost`,
    /// updates state immediately, and emits `room://host-changed`.
    pub async fn transfer_host(&self, target_node_id: &str) -> Result<(), String> {
        let room = {
            let inner = self.inner.read().await;
            inner
                .current_room
                .clone()
                .ok_or_else(|| "No active room session".to_string())?
        };

        room.transfer_host(target_node_id).await
    }

    pub async fn leave_room(&self) {
        self.leave_matching_room(None).await;
    }

    pub(crate) async fn leave_room_if_current(&self, room: &Arc<RoomSession>) {
        self.leave_matching_room(Some(room)).await;
    }

    async fn leave_matching_room(&self, expected: Option<&Arc<RoomSession>>) {
        let mut inner = self.inner.write().await;
        if expected.is_some_and(|room| !inner.current_room.as_ref().is_some_and(|current| Arc::ptr_eq(current, room))) {
            return;
        }
        crate::network::mobile_service::set_foreground_call_service(false, "", "");
        self.close_room_audio_connections().await;
        if let Some(audio) = &inner.audio_manager {
            audio.set_packet_sender(None);
            audio.clear_room_audio();
        }
        if let Some(room) = inner.current_room.take() {
            room.leave_and_close().await;
        }
        if let Some(ref app) = self.app_handle {
            use tauri::Emitter;
            let _ = app.emit("room://left", ());
        }
    }

    pub async fn send_room_chat(
        &self,
        content: String,
        attachment_hash: Option<String>,
        attachment_name: Option<String>,
    ) -> Result<Message, String> {
        let room = {
            let inner = self.inner.read().await;
            inner
                .current_room
                .clone()
                .ok_or_else(|| "No active room session".to_string())?
        };
        room.send_room_chat(content, attachment_hash, attachment_name).await
    }

    /// Broadcasts an Opus audio frame across all peers in the active room.
    pub async fn broadcast_audio_frame(&self, seq: u64, opus_data: &[u8]) -> Vec<(String, Vec<u8>)> {
        let room = {
            let inner = self.inner.read().await;
            inner.current_room.clone()
        };
        if let Some(r) = room {
            r.broadcast_audio_frame(seq, opus_data).await
        } else {
            Vec::new()
        }
    }

    /// Broadcasts an updated profile (nickname and/or avatar_hash) to all peers in the active room.
    pub async fn broadcast_profile_handshake(&self, nickname: &str, avatar_hash: Option<&str>) {
        let room = {
            let inner = self.inner.read().await;
            inner.current_room.clone()
        };
        if let Some(r) = room {
            r.set_local_profile(nickname.to_string(), avatar_hash.map(|s| s.to_string())).await;
            let msg = RoomGossipMessage::ProfileHandshake {
                node_id: r.local_node_id.clone(),
                nickname: nickname.to_string(),
                avatar_hash: avatar_hash.map(|s| s.to_string()),
            };
            let _ = r.broadcast_gossip(msg).await;
            // Also update our own peer info in room state and emit to UI
            let st_clone = {
                let mut state = r.state.write().await;
                if let Some(p) = state.get_peer_mut(&r.local_node_id) {
                    p.nickname = nickname.to_string();
                    p.avatar_hash = avatar_hash.map(|s| s.to_string());
                }
                state.clone()
            };
            RoomSession::emit_peers_updated(&r.peers_updated_cb, &st_clone);
        }
    }
}


// ============================================================================
// 6. Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_room_ticket_serialization_and_deserialization() {
        let sk = SecretKey::generate();
        let addr = iroh::EndpointAddr::new(sk.public());
        let mut ticket = RoomTicket::new("Friends", None);
        ticket.bootstrap_nodes.push(addr);
        let topic_bytes = ticket.topic_id();

        let ticket_str = ticket.to_ticket_string().unwrap();
        assert!(ticket_str.starts_with("ticket_"));

        let parsed = RoomTicket::from_ticket_string(&ticket_str).unwrap();
        assert_eq!(parsed.topic_id(), topic_bytes);
        assert_eq!(parsed.bootstrap_nodes.len(), 1);
        assert_eq!(parsed.bootstrap_nodes[0].id, sk.public());

        // Test FromStr implementation
        let parsed_from_str: RoomTicket = ticket_str.parse().unwrap();
        assert_eq!(parsed_from_str.topic_id(), topic_bytes);
    }

    #[test]
    fn test_private_room_topics_require_the_ticket_secret() {
        let first = RoomTicket::new("Friends", None);
        let second = RoomTicket::new("Friends", None);
        assert_ne!(first.topic_id(), second.topic_id());
        assert_ne!(first.topic_id(), default_gossip_topic("Friends"));
        assert_ne!(first.room_id(), second.room_id());
        assert_eq!(RoomTicket::new("lobby", None).topic_id(), default_gossip_topic("lobby"));
    }

    fn presence(peer: PublicKey, join_timestamp: u64) -> RoomGossipMessage {
        RoomGossipMessage::PeerJoined {
            node_id: peer.to_string(),
            nickname: "Guest".to_string(),
            avatar_hash: None,
            join_timestamp,
            is_muted: true,
            is_deafened: false,
        }
    }

    #[tokio::test]
    async fn test_peer_left_ignores_delayed_presence_and_old_departure_after_rejoin() {
        let local = SecretKey::generate();
        let local_id = local.public().to_string();
        let peer = SecretKey::generate().public();
        let peer_id = peer.to_string();
        let room = RoomSession::new("room_presence".to_string(), local_id.clone(), local, local_id,
            Database::new_in_memory().unwrap(), None, None);
        room.handle_gossip_message_at(peer, presence(peer, 1), 100).await.unwrap();
        let old_departure = RoomGossipMessage::PeerLeft {
            join_timestamp: 1, next_host_id: None, host_term: None,
        };
        room.handle_gossip_message_at(peer, old_departure.clone(), 110).await.unwrap();
        room.handle_gossip_message_at(peer, presence(peer, 1), 105).await.unwrap();
        assert!(!room.is_room_member(&peer_id).await);

        room.handle_gossip_message_at(peer, presence(peer, 2), 120).await.unwrap();
        room.handle_gossip_message_at(peer, old_departure, 110).await.unwrap();
        let state = room.state.read().await;
        let peer = state.get_peer(&peer_id).unwrap();
        assert_eq!(peer.join_timestamp, 2);
        assert!(peer.is_muted);
        drop(state);
        room.close().await;
    }

    #[tokio::test]
    async fn test_isolated_guest_defers_presence_timeout_and_accepts_fresh_presence() {
        let local = SecretKey::generate();
        let local_id = local.public().to_string();
        let peer = SecretKey::generate().public();
        let surviving_neighbor = SecretKey::generate().public();
        let peer_id = peer.to_string();
        let room = RoomSession::new("room_presence_timeout".to_string(), local_id, local,
            surviving_neighbor.to_string(), Database::new_in_memory().unwrap(), None, None);
        room.handle_gossip_message_at(peer, presence(peer, 1), 100).await.unwrap();
        let now = Instant::now();
        room.state.write().await.presence.get_mut(&peer_id).unwrap().last_seen = now - PRESENCE_TIMEOUT;
        *room.gossip_neighbors.write().await = Some(HashSet::new());
        room.expire_presence(now).await;
        assert!(room.is_room_member(&peer_id).await);

        *room.gossip_neighbors.write().await = Some(HashSet::from([surviving_neighbor]));
        room.expire_presence(now).await;
        assert!(!room.is_room_member(&peer_id).await);
        room.handle_gossip_message_at(peer, presence(peer, 1), 99).await.unwrap();
        assert!(!room.is_room_member(&peer_id).await);
        room.handle_gossip_message_at(peer, presence(peer, 1), 101).await.unwrap();
        assert!(room.is_room_member(&peer_id).await);
        room.close().await;
    }

    #[tokio::test]
    async fn test_host_expires_its_only_guest_after_last_link_drops() {
        let local = SecretKey::generate();
        let local_id = local.public().to_string();
        let guest = SecretKey::generate().public();
        let guest_id = guest.to_string();
        let room = RoomSession::new("room_presence_timeout".to_string(), local_id.clone(), local,
            local_id.clone(), Database::new_in_memory().unwrap(), None, None);
        room.handle_gossip_message_at(guest, presence(guest, 1), 100).await.unwrap();
        *room.gossip_neighbors.write().await = Some(HashSet::new());
        let now = Instant::now();
        room.state.write().await.presence.get_mut(&guest_id).unwrap().last_seen = now - PRESENCE_TIMEOUT;
        room.expire_presence(now).await;
        assert!(!room.is_room_member(&guest_id).await);
        assert_eq!(room.state.read().await.host_node_id, local_id);
        room.close().await;
    }

    #[test]
    fn test_room_manager_host_initial_peer_and_state() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let db = Database::new_in_memory().unwrap();
            let sk = SecretKey::generate();
            let local_id = sk.public().to_string();

            let mgr = RoomManager::new_standalone(local_id.clone(), sk, db, None);
            assert!(mgr.create_or_join_room("ticket_invalid", None).await.is_err());
            assert!(mgr.get_current_room().await.is_none());
            let session = mgr.create_or_join_room("lobby", None).await.unwrap();

            let st = session.state.read().await;
            assert_eq!(st.room_id, "lobby");
            assert_eq!(st.peers.len(), 1);
            assert_eq!(st.peers[0].node_id, local_id);
            assert!(st.peers[0].is_host);
            drop(st);

            mgr.leave_room().await;
        });
    }

    #[test]
    fn test_secret_key_sign_and_verify() {
        let sk = SecretKey::generate();
        let pk = sk.public();
        let msg = b"peer_target_node_1234";
        let sig = sk.sign(msg);
        let sig_bytes = sig.to_bytes().to_vec();

        let sig_parsed = Signature::try_from(sig_bytes.as_slice()).unwrap();
        pk.verify(msg, &sig_parsed).unwrap();
    }

    #[test]
    fn test_deterministic_peer_ordering() {
        let mut state = RoomState::new("room_alpha".to_string(), "host_init".to_string());

        let p1 = PeerInfo {
            node_id: "node_z".to_string(),
            nickname: "Zeta".to_string(),
            avatar_hash: None,
            join_timestamp: 200,
            is_host: false,
            is_muted: false,
            is_deafened: false,
        };
        let p2 = PeerInfo {
            node_id: "node_b".to_string(),
            nickname: "Beta".to_string(),
            avatar_hash: None,
            join_timestamp: 100,
            is_host: false,
            is_muted: false,
            is_deafened: false,
        };
        let p3 = PeerInfo {
            node_id: "node_a".to_string(),
            nickname: "Alpha".to_string(),
            avatar_hash: None,
            join_timestamp: 100,
            is_host: false,
            is_muted: false,
            is_deafened: false,
        };

        state.add_or_update_peer(p1);
        state.add_or_update_peer(p2);
        state.add_or_update_peer(p3);

        // Sorting is by (join_timestamp, node_id)
        // 100, "node_a" -> p3
        // 100, "node_b" -> p2
        // 200, "node_z" -> p1
        assert_eq!(state.peers[0].node_id, "node_a");
        assert_eq!(state.peers[1].node_id, "node_b");
        assert_eq!(state.peers[2].node_id, "node_z");

        // First peer is deterministically promoted
        assert_eq!(state.compute_next_host(), Some("node_a".to_string()));

        // Check BTreeMap deterministic representation
        let map = state.as_deterministic_map();
        let map_keys: Vec<_> = map.keys().cloned().collect();
        assert_eq!(
            map_keys,
            vec![
                (100, "node_a".to_string()),
                (100, "node_b".to_string()),
                (200, "node_z".to_string()),
            ]
        );
    }

    #[test]
    fn test_transfer_host_success_and_signature_verification() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let db = Database::new_in_memory().unwrap();
            let host_sk = SecretKey::generate();
            let host_id = host_sk.public().to_string();
            let target_sk = SecretKey::generate();
            let target_id = target_sk.public().to_string();

            let session = RoomSession::new(
                "room_test".to_string(),
                host_id.clone(),
                host_sk,
                host_id.clone(),
                db,
                None,
                None,
            );


            // Add target to peers
            session.state.write().await.add_or_update_peer(PeerInfo {
                node_id: target_id.clone(),
                nickname: "TargetPeer".to_string(),
                avatar_hash: None,
                join_timestamp: 50,
                is_host: false,
                is_muted: false,
                is_deafened: false,
            });

            // Successful transfer by host
            session.transfer_host(&target_id).await.unwrap();
            assert_eq!(session.state.read().await.host_node_id, target_id);

            session.close().await;
        });
    }

    #[test]
    fn test_transfer_host_fails_if_not_host() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let db = Database::new_in_memory().unwrap();
            let local_sk = SecretKey::generate();
            let local_id = local_sk.public().to_string();
            let other_host_id = SecretKey::generate().public().to_string();
            let target_id = SecretKey::generate().public().to_string();

            let session = RoomSession::new(
                "room_test".to_string(),
                local_id.clone(),
                local_sk,
                other_host_id, // someone else is host
                db,
                None,
                None,
            );


            session.state.write().await.add_or_update_peer(PeerInfo {
                node_id: target_id.clone(),
                nickname: "TargetPeer".to_string(),
                avatar_hash: None,
                join_timestamp: 50,
                is_host: false,
                is_muted: false,
                is_deafened: false,
            });

            let err = session.transfer_host(&target_id).await.unwrap_err();
            assert!(err.contains("not the current room host"));

            session.close().await;
        });
    }

    #[test]
    fn test_relay_fallback_and_host_packet_forwarding() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let db = Database::new_in_memory().unwrap();
            let host_sk = SecretKey::generate();
            let host_id = host_sk.public().to_string();
            let peer_a_sk = SecretKey::generate();
            let peer_a_id = peer_a_sk.public().to_string();
            let peer_b_sk = SecretKey::generate();
            let peer_b_id = peer_b_sk.public().to_string();

            // 1. Host session
            let host_session = RoomSession::new(
                "room_relay".to_string(),
                host_id.clone(),
                host_sk,
                host_id.clone(),
                db.clone(),
                None,
                None,
            );

            // 2. Peer A session
            let peer_a_session = RoomSession::new(
                "room_relay".to_string(),
                peer_a_id.clone(),
                peer_a_sk,
                host_id.clone(),
                db.clone(),
                None,
                None,
            );

            let peer_b_session = RoomSession::new(
                "room_relay".to_string(),
                peer_b_id.clone(),
                peer_b_sk,
                host_id.clone(),
                db.clone(),
                None,
                None,
            );

            let peer_a = PeerInfo {
                node_id: peer_a_id.clone(),
                nickname: "A".to_string(),
                avatar_hash: None,
                join_timestamp: 5,
                is_host: false,
                is_muted: false,
                is_deafened: false,
            };
            host_session.state.write().await.add_or_update_peer(peer_a.clone());
            peer_b_session.state.write().await.add_or_update_peer(peer_a);
            host_session.state.write().await.add_or_update_peer(PeerInfo {
                node_id: peer_b_id.clone(),
                nickname: "B".to_string(),
                avatar_hash: None,
                join_timestamp: 6,
                is_host: false,
                is_muted: false,
                is_deafened: false,
            });
            peer_b_session.state.write().await.add_or_update_peer(PeerInfo {
                node_id: host_id.clone(),
                nickname: "Host".to_string(),
                avatar_hash: None,
                join_timestamp: 4,
                is_host: true,
                is_muted: false,
                is_deafened: false,
            });

            // Peer A cannot reach Peer B directly (simulate fallback)
            peer_a_session.set_peer_relay_fallback(&peer_b_id, true).await;

            let opus_data = vec![0x12, 0x34, 0x56, 0x78];
            let (dest, datagram_bytes) = peer_a_session
                .prepare_audio_datagram(&peer_b_id, 1, opus_data.clone())
                .await
                .unwrap();

            // Destination is host because relay is needed
            assert_eq!(dest, host_id);

            // Host receives the datagram
            let mut forwarded_rx = host_session.forwarded_datagram_tx.subscribe();
            let host_result = host_session
                .handle_incoming_datagram(&peer_a_id, &datagram_bytes)
                .await
                .unwrap();

            assert!(host_result.is_none());

            // Host immediately forwards payload to Peer B
            let (forwarded_to, forwarded_payload) = forwarded_rx.recv().await.unwrap();
            assert_eq!(forwarded_to, peer_b_id);

            let decoded = peer_b_session.handle_incoming_datagram(&host_id, &forwarded_payload)
                .await.unwrap().unwrap();
            assert_eq!(decoded.sender_id, peer_a_id);
            assert_eq!(decoded.seq, 1);
            assert_eq!(decoded.session, peer_a_session.join_timestamp);
            assert_eq!(decoded.opus_data, opus_data);

            assert!(peer_b_session.handle_incoming_datagram(&peer_a_id, &forwarded_payload).await.is_err());
            let outsider = SecretKey::generate().public();
            let invalid_target = encode_audio_datagram(
                &host_session.gossip_topic, AudioRoute::RelayRequest(outsider), 1, 2, &opus_data,
            ).unwrap();
            assert!(host_session.handle_incoming_datagram(&peer_a_id, &invalid_target).await.is_err());
            assert!(forwarded_rx.try_recv().is_err());

            host_session.close().await;
            peer_a_session.close().await;
            peer_b_session.close().await;
        });
    }

    #[test]
    fn test_direct_connection_evaluation_timeout_activates_relay() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let db = Database::new_in_memory().unwrap();
            let sk = SecretKey::generate();
            let node_id = sk.public().to_string();

            let session = RoomSession::new(
                "room_eval".to_string(),
                node_id.clone(),
                sk,
                node_id.clone(),
                db,
                None,
                None,
            );


            // Simulate a connect call that takes longer than 3 seconds
            session
                .evaluate_direct_connection("target_unreachable", || async {
                    tokio::time::sleep(Duration::from_millis(3500)).await;
                    Ok(())
                })
                .await;

            // Since it timed out, relay should be active
            assert!(session.relay_targets.read().await.contains("target_unreachable"));

            // Simulate a fast connection (<3s)
            session
                .evaluate_direct_connection("target_reachable", || async {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Ok(())
                })
                .await;

            assert!(!session.relay_targets.read().await.contains("target_reachable"));

            session.close().await;
        });
    }

    #[test]
    fn test_profile_handshake_updates_db() {
        let db = Database::new_in_memory().unwrap();
        let sk = SecretKey::generate();
        let node_id = sk.public().to_string();

        let session = RoomSession::new(
            "room_handshake".to_string(),
            node_id.clone(),
            sk,
            node_id.clone(),
            db.clone(),
            None,
            None,
        );


        let handshake = ProfileHandshake {
            nickname: "Alice_Handshake".to_string(),
            avatar_hash: Some("avatar_hash_xyz".to_string()),
        };

        let contact = session
            .handle_profile_handshake("peer_alice", &handshake)
            .unwrap();
        assert_eq!(contact.nickname, "Alice_Handshake");
        assert_eq!(contact.avatar_path, Some("avatar_hash_xyz".to_string()));

        // Verify in DB directly
        let loaded = db.get_contact("peer_alice").unwrap().unwrap();
        assert_eq!(loaded.nickname, "Alice_Handshake");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            session.close().await;
        });
    }

    #[test]
    fn test_background_heartbeat_and_automatic_host_migration_on_timeout() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let db = Database::new_in_memory().unwrap();
            let host_id = "dead_host_node".to_string();
            let peer1_sk = SecretKey::generate();
            let peer1_id = peer1_sk.public().to_string();

            let changed_payloads = Arc::new(tokio::sync::Mutex::new(Vec::new()));
            let cp_clone = changed_payloads.clone();
            let cb: HostChangedCallback = Arc::new(move |payload: &HostChangedPayload| {
                let cp = cp_clone.clone();
                let p = payload.clone();
                tokio::spawn(async move {
                    cp.lock().await.push(p);
                });
            });

            let session = RoomSession::new(
                "room_auto_migration".to_string(),
                peer1_id.clone(),
                peer1_sk,
                host_id.clone(),
                db,
                Some(cb),
                None,
            );


            // Add dead host and peer 1
            session.state.write().await.add_or_update_peer(PeerInfo {
                node_id: host_id.clone(),
                nickname: "OldHost".to_string(),
                avatar_hash: None,
                join_timestamp: 10,
                is_host: true,
                is_muted: false,
                is_deafened: false,
            });
            session.state.write().await.add_or_update_peer(PeerInfo {
                node_id: peer1_id.clone(),
                nickname: "Peer1".to_string(),
                avatar_hash: None,
                join_timestamp: 20,
                is_host: false,
                is_muted: false,
                is_deafened: false,
            });

            // Simulate a host timeout after the guest received its first heartbeat.
            *session.last_heartbeat_received.write().await =
                Instant::now() - HOST_HEARTBEAT_TIMEOUT - Duration::from_millis(500);
            session.has_received_heartbeat.store(true, Ordering::Release);

            // Give background loop time to detect timeout and trigger migration
            tokio::time::sleep(Duration::from_millis(250)).await;

            let st = session.state.read().await;
            // Dead host must be removed
            assert!(st.get_peer(&host_id).is_none());
            // peer1 should now be deterministically promoted to host!
            assert_eq!(st.host_node_id, peer1_id);

            session.close().await;
        });
    }

    #[test]
    fn test_host_heartbeat_broadcast_every_700ms() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let db = Database::new_in_memory().unwrap();
            let host_sk = SecretKey::generate();
            let host_id = host_sk.public().to_string();

            let session = RoomSession::new(
                "room_hb".to_string(),
                host_id.clone(),
                host_sk,
                host_id.clone(),
                db,
                None,
                None,
            );

            let mut rx = session.broadcast_tx.subscribe();

            // Set last_heartbeat_sent to 800ms ago to trigger immediate broadcast
            *session.last_heartbeat_sent.write().await =
                Instant::now() - Duration::from_millis(800);

            // Wait for interval tick
            tokio::time::sleep(Duration::from_millis(200)).await;

            let msg = rx.recv().await.unwrap();
            match msg {
                RoomGossipMessage::Heartbeat { host_id: h_id, .. } => {
                    assert_eq!(h_id, host_id);
                }
                _ => panic!("Expected Heartbeat message"),
            }

            session.close().await;
        });
    }

    #[test]
    fn test_room_chat_messaging() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let db = Database::new_in_memory().unwrap();
            let sk = SecretKey::generate();
            let node_id = sk.public().to_string();

            let session = RoomSession::new(
                "room_chat_test".to_string(),
                node_id.clone(),
                sk,
                node_id.clone(),
                db.clone(),
                None,
                None,
            );

            let mut rx = session.broadcast_tx.subscribe();

            let msg = session
                .send_room_chat("Hello room!".to_string(), None, None)
                .await
                .unwrap();

            assert_eq!(msg.content, "Hello room!");
            assert_eq!(msg.chat_id, "room_chat_test");

            // Verify stored in DB
            let msgs = db.get_messages_for_chat("room_chat_test", 10).unwrap();
            assert_eq!(msgs.len(), 1);
            assert_eq!(msgs[0].content, "Hello room!");

            // Verify broadcast over gossip
            let gossip_msg = rx.recv().await.unwrap();
            match gossip_msg {
                RoomGossipMessage::ChatMessage { content, .. } => {
                    assert_eq!(content, "Hello room!");
                }
                _ => panic!("Expected ChatMessage variant"),
            }

            session.close().await;
        });
    }

    #[test]
    fn test_host_epoch_rejects_outsiders_and_resolves_competing_hosts() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let db = Database::new_in_memory().unwrap();
            let host_sk = SecretKey::generate();
            let host_id = host_sk.public().to_string();
            let my_sk = SecretKey::generate();
            let my_id = my_sk.public().to_string();

            let session = RoomSession::new(
                "room_merge_test".to_string(),
                my_id.clone(),
                my_sk,
                host_id.clone(),
                db,
                None,
                None,
            );

            let heartbeat = |signer: PublicKey, term| RoomGossipMessage::Heartbeat {
                host_id: signer.to_string(),
                timestamp: 1000,
                term,
                roster_hash: None,
            };
            let host_pk = host_sk.public();
            let other = SecretKey::generate().public();
            assert!(session.handle_gossip_message(other, heartbeat(other, 50)).await.is_err());
            session.handle_gossip_message(host_pk, heartbeat(host_pk, 0)).await.unwrap();
            session.handle_gossip_message(host_pk, presence(host_pk, 1)).await.unwrap();
            session.handle_gossip_message(other, presence(other, 1)).await.unwrap();

            session.handle_gossip_message(other, heartbeat(other, 2)).await.unwrap();
            session.handle_gossip_message(host_pk, heartbeat(host_pk, 1)).await.unwrap();
            assert_eq!(session.state.read().await.host_node_id, other.to_string());
            session.handle_gossip_message(host_pk, heartbeat(host_pk, 2)).await.unwrap();
            assert_eq!(session.state.read().await.host_node_id, host_id.clone().min(other.to_string()));
            session.handle_gossip_message(host_pk, heartbeat(host_pk, 3)).await.unwrap();
            assert_eq!(session.state.read().await.host_node_id, host_id);

            session.close().await;
        });
    }

    #[tokio::test]
    async fn test_roster_request_recovers_missing_signed_presence() {
        let host_key = SecretKey::generate();
        let guest_key = SecretKey::generate();
        let missing_key = SecretKey::generate();
        let host = host_key.public();
        let guest = guest_key.public();
        let missing = missing_key.public();
        let room_id = "roster_request".to_string();
        let host_room = RoomSession::new(room_id.clone(), host.to_string(), host_key.clone(),
            host.to_string(), Database::new_in_memory().unwrap(), None, None);
        let guest_room = RoomSession::new(room_id, guest.to_string(), guest_key,
            host.to_string(), Database::new_in_memory().unwrap(), None, None);
        let joined = presence(missing, 1);
        let proof = seal_gossip(&missing_key, &host_room.gossip_topic, &joined).unwrap();
        let (_, _, signed_at) = open_gossip(&host_room.gossip_topic, &proof, unix_millis(),
            &mut GossipReplayCache::default()).unwrap();
        host_room.handle_verified_gossip(missing, joined, signed_at,
            Some(std::str::from_utf8(&proof).unwrap()), false).await.unwrap();
        host_room.handle_gossip_message(guest, presence(guest, 1)).await.unwrap();

        let mut requests = guest_room.broadcast_tx.subscribe();
        let mut responses = host_room.broadcast_tx.subscribe();
        let host_hash = host_room.state.read().await.roster_hash();
        let heartbeat = RoomGossipMessage::Heartbeat {
            host_id: host.to_string(),
            timestamp: unix_millis(),
            term: 1,
            roster_hash: Some(host_hash),
        };
        guest_room.handle_gossip_message_at(host, heartbeat.clone(), 100).await.unwrap();
        assert!(requests.try_recv().is_err());
        guest_room.state.write().await.roster_mismatch =
            Some((host_hash, Instant::now() - ROSTER_MISMATCH_GRACE));
        guest_room.handle_gossip_message_at(host, heartbeat, 101).await.unwrap();
        let request = requests.try_recv().unwrap();
        assert!(matches!(request, RoomGossipMessage::RosterRequest { term: 1, .. }));
        host_room.state.write().await.set_host_term(host.to_string(), 1);
        host_room.handle_gossip_message(guest, request).await.unwrap();
        let response = responses.try_recv().unwrap();

        let forged_key = SecretKey::generate();
        let mut forged = response.clone();
        if let RoomGossipMessage::RosterSnapshot { proofs, .. } = &mut forged {
            proofs.clear();
            let proof = seal_gossip(&forged_key, &host_room.gossip_topic, &presence(missing, 1)).unwrap();
            proofs.push(String::from_utf8(proof.to_vec()).unwrap());
        }
        guest_room.handle_gossip_message(host, forged).await.unwrap();
        assert!(!guest_room.is_room_member(&missing.to_string()).await);

        guest_room.handle_gossip_message(host, response.clone()).await.unwrap();
        assert!(guest_room.is_room_member(&missing.to_string()).await);
        guest_room.handle_gossip_message(missing, RoomGossipMessage::PeerLeft {
            join_timestamp: 1, next_host_id: None, host_term: None,
        }).await.unwrap();
        guest_room.handle_gossip_message(host, response).await.unwrap();
        assert!(!guest_room.is_room_member(&missing.to_string()).await);
        guest_room.close().await;
        host_room.close().await;
    }

    #[test]
    fn test_direct_audio_sender_is_authenticated_connection_identity() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let db = Database::new_in_memory().unwrap();
            let sk = SecretKey::generate();
            let me = sk.public().to_string();
            let session = RoomSession::new("room_auth".to_string(), me.clone(), sk, me.clone(), db, None, None);

            let member_sk = SecretKey::generate();
            let member_id = member_sk.public().to_string();
            session.state.write().await.add_or_update_peer(PeerInfo {
                node_id: member_id.clone(),
                nickname: "M".to_string(),
                avatar_hash: None,
                join_timestamp: 5,
                is_host: false,
                is_muted: false,
                is_deafened: false,
            });

            let raw = encode_audio_datagram(&session.gossip_topic, AudioRoute::Direct, 4, 7, &[1, 2, 3])
                .unwrap();
            let decoded = session
                .handle_incoming_datagram(&member_id, &raw)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(decoded.sender_id, member_id);

            let stranger_id = SecretKey::generate().public().to_string();
            assert!(session.handle_incoming_datagram(&stranger_id, &raw).await.is_err());

            session.close().await;
        });
    }

    #[test]
    fn test_audio_packet_rate_limit_is_per_route_and_recovers() {
        let start = Instant::now();
        let mut limiter = AudioRateLimit { window_start: start, counts: HashMap::new() };
        let origin = SecretKey::generate().public();
        let target = SecretKey::generate().public();
        for _ in 0..MAX_AUDIO_PACKETS_PER_SECOND {
            assert!(limiter.admit(start, origin, Some(target)));
        }
        assert!(!limiter.admit(start, origin, Some(target)));
        assert!(limiter.admit(start, origin, None));
        assert!(limiter.admit(start + Duration::from_secs(1), origin, Some(target)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_twenty_room_members_exchange_signed_gossip() {
        use iroh::{address_lookup::memory::MemoryLookup, endpoint::presets, protocol::Router, Endpoint, RelayMode};
        use iroh_gossip::Gossip;

        let lookup = MemoryLookup::new();
        let topic = default_gossip_topic("room_twenty");
        let host_key = SecretKey::generate();
        let host_id = host_key.public();
        let participants = std::iter::once(host_key)
            .chain((1..20).map(|_| SecretKey::generate()));
        let mut rooms = Vec::new();
        let mut started = Vec::new();
        for key in participants {
            let id = key.public();
            let endpoint = Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Disabled)
                .secret_key(key.clone())
                .bind_addr(std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 0))
                .unwrap()
                .bind()
                .await
                .unwrap();
            endpoint.address_lookup().unwrap().add(lookup.clone());
            let loopback = endpoint.bound_sockets().into_iter()
                .find(|addr| addr.is_ipv4() && addr.ip().is_loopback())
                .unwrap();
            lookup.set_endpoint_info(EndpointAddr::new(id).with_ip_addr(loopback));
            let gossip = Gossip::builder()
                .max_message_size(MAX_GOSSIP_ENVELOPE_BYTES)
                .spawn(endpoint.clone());
            let router = Router::builder(endpoint)
                .accept(iroh_gossip::ALPN, gossip.clone())
                .spawn();
            let room = RoomSession::new(
                "room_twenty".to_string(),
                id.to_string(),
                key,
                host_id.to_string(),
                Database::new_in_memory().unwrap(),
                None,
                None,
            );
            room.state.write().await.add_or_update_peer(PeerInfo {
                node_id: id.to_string(),
                nickname: "Participant".to_string(),
                avatar_hash: None,
                join_timestamp: room.join_timestamp,
                is_host: id == host_id,
                is_muted: false,
                is_deafened: false,
            });
            let bootstrap = started.iter().rev().take(3).copied().collect();
            let (sender, receiver) = gossip.subscribe(topic.into(), bootstrap).await.unwrap().split();
            *room.gossip_sender.lock().await = Some(sender);
            room.attach_gossip_receiver(receiver);
            if id != host_id {
                tokio::time::timeout(Duration::from_secs(10), async {
                    while room.gossip_neighbors.read().await.as_ref()
                        .is_none_or(|neighbors| neighbors.is_empty())
                    {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }).await.expect("guest should join the local gossip mesh");
            }
            started.push(id);
            rooms.push((room, router));
        }

        let all_joined = tokio::time::timeout(Duration::from_secs(25), async {
            loop {
                let mut complete = true;
                for (room, _) in &rooms {
                    let state = room.state.read().await;
                    complete &= state.peers.len() == 20 && state.host_node_id == host_id.to_string();
                }
                if complete {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }).await;
        if all_joined.is_err() {
            let mut snapshots = Vec::new();
            for (room, _) in &rooms {
                let state = room.state.read().await;
                snapshots.push((state.peers.len(), state.host_node_id == host_id.to_string()));
            }
            panic!("expected 20 peers and the original host at every node: {snapshots:?}");
        }

        // Let the overlay finish rebalancing after the last join before testing steady-state delivery.
        tokio::time::sleep(Duration::from_secs(3)).await;
        let sent = rooms[1].0.send_room_chat("Hello from a guest".to_string(), None, None)
            .await.unwrap();
        tokio::time::timeout(Duration::from_secs(15), async {
            while rooms.iter().any(|(room, _)| room.db.get_message(&sent.id).unwrap().is_none()) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }).await.expect("the signed message should reach all participants");

        tokio::time::sleep(HOST_HEARTBEAT_TIMEOUT + Duration::from_secs(1)).await;
        for (room, _) in &rooms {
            let state = room.state.read().await;
            assert_eq!(state.peers.len(), 20);
            assert_eq!(state.host_node_id, host_id.to_string());
        }
        let successor = rooms[0].0.state.read().await.peers.iter()
            .filter(|peer| peer.node_id != host_id.to_string())
            .map(|peer| peer.node_id.clone())
            .min()
            .unwrap();
        rooms[0].0.leave_and_close().await;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let mut complete = true;
                for (room, _) in rooms.iter().skip(1) {
                    let state = room.state.read().await;
                    complete &= state.peers.len() == 19 && state.host_node_id == successor;
                }
                if complete {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }).await.expect("host departure should reach the mesh before the heartbeat timeout");

        for (room, router) in rooms {
            room.close().await;
            router.shutdown().await.unwrap();
        }
    }

    #[test]
    fn test_gossip_envelope_roundtrip_and_forgery_rejection() {
        let topic = default_gossip_topic("room_signed");
        let sender_sk = SecretKey::generate();
        let attacker_sk = SecretKey::generate();
        let msg = RoomGossipMessage::Heartbeat {
            host_id: sender_sk.public().to_string(),
            timestamp: 1,
            term: 1,
            roster_hash: None,
        };

        let sealed = seal_gossip(&sender_sk, &topic, &msg).unwrap();
        let now = unix_millis();
        let verify = |topic: &[u8; 32], raw: &[u8]| open_gossip(topic, raw, now, &mut GossipReplayCache::default());
        let (from, opened, _) = verify(&topic, sealed.as_ref()).unwrap();
        assert_eq!(from, sender_sk.public());
        assert_eq!(opened, msg);

        // Same envelope replayed into another topic must fail verification
        assert!(verify(&default_gossip_topic("other_room"), sealed.as_ref()).is_err());

        // Tampered payload must fail verification
        let mut envelope: SignedGossipEnvelope = serde_json::from_slice(&sealed).unwrap();
        let mut payload = base64::engine::general_purpose::STANDARD.decode(&envelope.payload).unwrap();
        let last = payload.len() - 2;
        payload[last] ^= 0x01;
        envelope.payload = base64::engine::general_purpose::STANDARD.encode(&payload);
        let tampered = serde_json::to_vec(&envelope).unwrap();
        assert!(verify(&topic, tampered.as_slice()).is_err());

        // Spoofed `from` with the attacker's signature must fail verification
        let forged = seal_gossip(&attacker_sk, &topic, &msg).unwrap();
        let mut forged_env: SignedGossipEnvelope = serde_json::from_slice(&forged).unwrap();
        forged_env.from = sender_sk.public().to_string();
        let forged_bytes = serde_json::to_vec(&forged_env).unwrap();
        assert!(verify(&topic, forged_bytes.as_slice()).is_err());
    }

    #[test]
    fn test_gossip_envelope_rejects_replay_and_stale_or_future_timestamps() {
        let secret = SecretKey::generate();
        let topic = default_gossip_topic("freshness_test");
        let msg = RoomGossipMessage::TransferHost { new_host_id: secret.public().to_string(), term: 1 };
        let sealed = seal_gossip(&secret, &topic, &msg).unwrap();
        let mut envelope: SignedGossipEnvelope = serde_json::from_slice(&sealed).unwrap();
        let sent_at = envelope.timestamp;
        let mut replay = GossipReplayCache::default();
        open_gossip(&topic, &sealed, sent_at, &mut replay).unwrap();
        assert!(open_gossip(&topic, &sealed, sent_at + 1, &mut replay).is_err());
        assert!(open_gossip(&topic, &sealed, sent_at + GOSSIP_CLOCK_SKEW_MS + 1, &mut replay).is_err());
        assert!(open_gossip(&topic, &sealed, sent_at - GOSSIP_CLOCK_SKEW_MS - 1, &mut replay).is_err());
        envelope.nonce[0] ^= 1;
        let tampered = serde_json::to_vec(&envelope).unwrap();
        assert!(open_gossip(&topic, &tampered, sent_at, &mut replay).is_err());
    }

    #[test]
    fn test_direct_call_ticket_binds_parties_and_topic() {
        let caller_sk = SecretKey::generate();
        let caller = caller_sk.public();
        let recipient = SecretKey::generate().public();
        let other = SecretKey::generate().public();
        let pair = DirectCall { caller, recipient };
        let mut ticket = RoomTicket::new("Direct call", Some(pair.clone()));
        ticket.bootstrap_nodes.push(EndpointAddr::new(caller));
        let parsed = RoomTicket::from_ticket_string(&ticket.to_ticket_string().unwrap()).unwrap();
        assert!(parsed.matches_direct_call(&caller.to_string(), &recipient.to_string()));
        assert!(!parsed.matches_direct_call(&caller.to_string(), &other.to_string()));
        assert!(!parsed.matches_direct_call(&recipient.to_string(), &caller.to_string()));
        assert_eq!(parsed.room_id(), ticket.room_id());
        let topic = ticket.topic_id();
        assert_ne!(topic, RoomTicket::new("Direct call", Some(pair)).topic_id());
        let msg = RoomGossipMessage::PeerStateUpdate {
            node_id: caller_sk.public().to_string(),
            is_muted: true,
            is_deafened: false,
        };
        let sealed = seal_gossip(&caller_sk, &topic, &msg).unwrap();
        let (from, opened, _) =
            open_gossip(&parsed.topic_id(), &sealed, unix_millis(), &mut GossipReplayCache::default()).unwrap();
        assert_eq!(from, caller_sk.public());
        assert_eq!(opened, msg);
    }

    #[test]
    fn test_join_room_prepopulates_host() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let db = Database::new_in_memory().unwrap();
            let my_sk = SecretKey::generate();
            let my_id = my_sk.public().to_string();
            let host_sk = SecretKey::generate();
            let host_id = host_sk.public().to_string();

            let mgr = RoomManager::new_standalone(my_id.clone(), my_sk, db, None);
            let session = mgr.create_or_join_room("room_prepop", Some(&host_id)).await.unwrap();

            let st = session.state.read().await;
            // Both local user AND host should be in state.peers
            assert_eq!(st.peers.len(), 2);
            assert!(st.peers.iter().any(|p| p.node_id == my_id && !p.is_host));
            assert!(st.peers.iter().any(|p| p.node_id == host_id && p.is_host));
            drop(st);

            mgr.leave_room().await;
        });
    }

    #[test]
    fn test_guest_preserves_host_during_join_and_local_network_loss() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let db = Database::new_in_memory().unwrap();
            let host_id = "connecting_host_node".to_string();
            let peer1_sk = SecretKey::generate();
            let peer1_id = peer1_sk.public().to_string();

            let session = RoomSession::new(
                "room_grace_window".to_string(),
                peer1_id.clone(),
                peer1_sk,
                host_id.clone(),
                db,
                None,
                None,
            );

            session.state.write().await.add_or_update_peer(PeerInfo {
                node_id: host_id.clone(),
                nickname: "Host".to_string(),
                avatar_hash: None,
                join_timestamp: 10,
                is_host: true,
                is_muted: false,
                is_deafened: false,
            });
            session.state.write().await.add_or_update_peer(PeerInfo {
                node_id: peer1_id.clone(),
                nickname: "Guest".to_string(),
                avatar_hash: None,
                join_timestamp: 20,
                is_host: false,
                is_muted: false,
                is_deafened: false,
            });

            // A guest cannot time out a host whose heartbeat it has never seen.
            *session.last_heartbeat_received.write().await =
                Instant::now() - HOST_HEARTBEAT_TIMEOUT - Duration::from_millis(500);

            tokio::time::sleep(Duration::from_millis(250)).await;

            let st = session.state.read().await;
            assert_eq!(st.host_node_id, host_id);
            assert!(st.get_peer(&host_id).is_some());
            drop(st);

            // Losing all local gossip links cannot prove that the established host went away.
            *session.gossip_neighbors.write().await = Some(HashSet::new());
            session.has_received_heartbeat.store(true, Ordering::Release);
            tokio::time::sleep(Duration::from_millis(250)).await;
            assert_eq!(session.state.read().await.host_node_id, host_id);

            session.close().await;
        });
    }
}

