use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use bao_tree::io::BaoContentItem;
use iroh::endpoint::Connection;
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::{Endpoint, EndpointAddr, PublicKey};
use iroh_blobs::api::{Store, blobs::BlobStatus};
use iroh_blobs::ticket::BlobTicket;
use iroh_blobs::{BlobFormat, Hash, HashAndFormat};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::ipc::events::TransferProgressPayload;
pub use crate::network::room::ChatMessageCallback;
use crate::network::room::RoomSession;
use crate::storage::db::{Database, IncomingOperation};
use crate::storage::models::{DmOperation, Message};

pub const DM_ALPN: &[u8] = b"/p2pchat/dm/1";
pub const DIRECT_MESSAGE_ALPN: &[u8] = DM_ALPN;

static MSG_ID_SEQ: AtomicU64 = AtomicU64::new(0);
pub(crate) const MAX_ATTACHMENT_BYTES: u64 = 512 * 1024 * 1024;
pub(crate) const MAX_INLINE_ATTACHMENT_BYTES: usize = 64 * 1024 * 1024;
const MAX_PREVIEW_BYTES: u64 = 20 * 1024 * 1024;
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(300);
const ENCRYPTED_SYNC_TICKET_PREFIX: &str = "voxp2p-sync:";

async fn pin_blob(store: &Store, category: &str, hash: Hash) -> Result<(), String> {
    store.tags().set(format!("{category}/{}", hash.to_hex()), HashAndFormat::raw(hash))
        .await.map_err(|error| error.to_string())
}

/// Returns a monotonically increasing sequence number to keep burst message IDs collision-free.
pub fn next_message_seq() -> u64 {
    MSG_ID_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Sanitizes an avatar hash into a bare hex/hash filename stem.
pub fn sanitize_avatar_hash(avatar_hash: &str) -> String {
    let clean = avatar_hash.replace('\\', "/");
    clean
        .split('/')
        .last()
        .unwrap_or(avatar_hash)
        .trim_end_matches(".png")
        .to_string()
}

/// Returns the canonical avatar path `<app_data_dir>/avatars/<hash>.png`.
pub fn avatar_file_path(app_data_dir: &Path, avatar_hash: &str) -> PathBuf {
    let hash_part = sanitize_avatar_hash(avatar_hash);
    app_data_dir.join("avatars").join(format!("{hash_part}.png"))
}

pub type TransferProgressCallback = Arc<dyn Fn(&TransferProgressPayload) + Send + Sync>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlobTransferProgress {
    pub hash: String,
    pub filename: String,
    pub total_bytes: u64,
    pub transferred_bytes: u64,
    pub is_complete: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachFileResponse {
    pub id: String,
    pub chat_id: String,
    pub text: String,
    pub attachment_hash: String,
    pub attachment_name: String,
    pub attachment_size: u64,
    pub mime_type: String,
    pub ticket: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadAttachmentResult {
    pub saved_path: String,
    pub data_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceSyncTicket {
    pub ticket: String,
    pub blob_hash: String,
    pub contacts_count: usize,
    pub messages_count: usize,
    pub exported_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceSyncPackage {
    pub source_node_id: String,
    pub contacts: Vec<crate::storage::models::Contact>,
    pub messages: Vec<crate::storage::models::Message>,
    pub exported_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportSyncResult {
    pub contacts_imported: usize,
    pub messages_imported: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum DmPayload {
    OutboxOperation {
        operation_id: String,
        operation: DmOperation,
    },
    #[serde(alias = "Message")]
    DirectMessage {
        #[serde(flatten)]
        message: Message,
    },
    #[serde(alias = "Ack")]
    DeliveryAck {
        message_id: String,
    },
    ProfileHandshake {
        #[serde(default)]
        node_id: Option<String>,
        nickname: String,
        avatar_hash: Option<String>,
    },
    DirectCallRing {
        caller_id: String,
        room_ticket: String,
    },
    MessageEdited {
        message_id: String,
        new_content: String,
    },
    MessageDeleted {
        message_id: String,
    },
}

pub type DirectMessageEnvelope = DmPayload;

fn matches_delivery_ack(reply: &DmPayload, expected_id: &str) -> bool {
    matches!(reply, DmPayload::DeliveryAck { message_id } if message_id == expected_id)
}

/// Upper bound for a single framed DM payload. Attachments travel as blobs, never inside a frame.
pub const MAX_DM_FRAME_BYTES: usize = 256 * 1024;
const MAX_INCOMING_DM_CONNECTIONS: usize = 64;
const MAX_INCOMING_DM_CONNECTIONS_PER_PEER: usize = 4;
const MAX_DM_STREAMS_PER_CONNECTION: usize = 8;
const MAX_DM_STREAMS_PER_PEER_PER_SECOND: u16 = 32;
const DM_STREAM_TIMEOUT: Duration = Duration::from_secs(8);
const DM_CONNECTION_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Writes a 4-byte big-endian length prefix followed by the JSON-encoded payload.
pub async fn write_framed_payload<T: Serialize>(
    send: &mut iroh::endpoint::SendStream,
    payload: &T,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let data = serde_json::to_vec(payload)?;
    if data.len() > MAX_DM_FRAME_BYTES {
        return Err("DM frame exceeds the 256 KiB limit".into());
    }
    let len = (data.len() as u32).to_be_bytes();
    send.write_all(&len).await?;
    send.write_all(&data).await?;
    send.finish()?;
    Ok(())
}

/// Reads a 4-byte big-endian length prefix followed by the framed JSON payload.
/// Falls back to raw JSON stream reading if raw JSON (starting with '{') is received.
pub async fn read_framed_payload(
    recv: &mut iroh::endpoint::RecvStream,
) -> Result<DmPayload, Box<dyn std::error::Error + Send + Sync>> {
    let mut prefix = [0u8; 4];
    recv.read_exact(&mut prefix).await?;
    if prefix[0] == b'{' {
        let rest = recv.read_to_end(65536).await?;
        let mut full = prefix.to_vec();
        full.extend_from_slice(&rest);
        let payload = serde_json::from_slice::<DmPayload>(&full)?;
        return Ok(payload);
    }
    let len = u32::from_be_bytes(prefix) as usize;
    if len > MAX_DM_FRAME_BYTES {
        return Err(format!("DM frame of {len} bytes exceeds limit").into());
    }
    let buf = recv.read_to_end(len).await?;
    if buf.len() != len {
        return Err("Incomplete DM frame".into());
    }
    let payload = serde_json::from_slice::<DmPayload>(&buf)?;
    Ok(payload)
}

/// Sanitizes an attachment filename to a safe single-segment basename.
pub fn sanitize_attachment_filename(name: &str) -> String {
    let clean = name.replace('\\', "/");
    let candidate = clean
        .split('/')
        .next_back()
        .unwrap_or("")
        .trim();
    let safe: String = candidate.chars().map(|ch| {
        if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*') { '_' } else { ch }
    }).collect();
    let safe = safe.trim_end_matches([' ', '.']);
    if safe.is_empty() {
        "attachment.bin".to_string()
    } else if safe.len() > 140 {
        let suffix = safe.rsplit_once('.').map(|(_, ext)| ext)
            .filter(|ext| !ext.is_empty() && ext.len() <= 16);
        if let Some(ext) = suffix {
            format!("{}.{}", &safe[..safe.floor_char_boundary(139 - ext.len())], ext)
        } else {
            safe[..safe.floor_char_boundary(140)].to_string()
        }
    } else {
        safe.to_string()
    }
}

/// Encodes image/attachment bytes into a Base64 Data URL, sniffing magic bytes first
/// and falling back to the filename extension MIME type.
pub fn bytes_to_data_url(bytes: &[u8], filename: Option<&str>) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
    let mime = if bytes.starts_with(b"\x89PNG") {
        "image/png".to_string()
    } else if bytes.starts_with(b"RIFF") && bytes.len() >= 12 && &bytes[8..12] == b"WEBP" {
        "image/webp".to_string()
    } else if bytes.starts_with(b"\xFF\xD8\xFF") {
        "image/jpeg".to_string()
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "image/gif".to_string()
    } else if let Some(name) = filename {
        detect_mime_type(name)
    } else {
        "image/png".to_string()
    };
    format!("data:{mime};base64,{b64}")
}

/// Detects standard MIME types based on file extension.
pub fn detect_mime_type(filename: &str) -> String {
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "opus" => "audio/opus",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "json" => "application/json",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
    .to_string()
}

/// Helper to reliably download an avatar blob from a peer with up to 4 retries and backoff.
pub async fn download_avatar_blob(
    endpoint: Arc<RwLock<Option<Endpoint>>>,
    blobs_store: Arc<RwLock<Option<Store>>>,
    db: Database,
    app_handle: Arc<RwLock<Option<tauri::AppHandle>>>,
    app_data_dir: PathBuf,
    peer_id: String,
    avatar_hash: String,
) {
    let hash_part = sanitize_avatar_hash(&avatar_hash);
    if hash_part.is_empty() {
        return;
    }

    let avatar_file = avatar_file_path(&app_data_dir, &hash_part);
    let avatars_dir = app_data_dir.join("avatars");

    // If file already exists locally, ensure it is in blobs_store and DB is updated
    if avatar_file.exists() {
        if let Ok(bytes) = tokio::fs::read(&avatar_file).await {
            if let Some(store) = blobs_store.read().await.clone()
                && let Ok(tag) = store.add_bytes(bytes).temp_tag().await
            {
                let _ = pin_blob(&store, "avatars", tag.hash()).await;
            }
        }
        let _ = db.background().handle_profile_handshake(&peer_id, "", Some(&hash_part)).await;
        if let Some(ref app) = *app_handle.read().await {
            use tauri::Emitter;
            let _ = app.emit("contacts://updated", ());
            let _ = app.emit("avatar://downloaded", &hash_part);
        }
        return;
    }

    let Ok(target_pk) = PublicKey::from_str(&peer_id) else { return };
    let Ok(hash_obj) = Hash::from_str(&hash_part) else { return };
    let addr = EndpointAddr::new(target_pk);

    for attempt in 1..=4 {
        let ep_opt = endpoint.read().await.clone();
        let store_opt = blobs_store.read().await.clone();
        if let (Some(ep), Some(store)) = (ep_opt, store_opt) {
            match ep.connect(addr.clone(), iroh_blobs::ALPN).await {
                Ok(conn) => {
                    match iroh_blobs::get::request::get_blob(conn, hash_obj).bytes_and_stats().await {
                        Ok((downloaded, _)) => {
                            if let Ok(tag) = store.add_bytes(downloaded.clone()).temp_tag().await {
                                let _ = pin_blob(&store, "avatars", tag.hash()).await;
                            }
                            let _ = tokio::fs::create_dir_all(&avatars_dir).await;
                            let _ = tokio::fs::write(&avatar_file, &downloaded).await;
                            let _ = db.background().handle_profile_handshake(&peer_id, "", Some(&hash_part)).await;
                            if let Some(ref app) = *app_handle.read().await {
                                use tauri::Emitter;
                                let _ = app.emit("contacts://updated", ());
                                let _ = app.emit("avatar://downloaded", &hash_part);
                            }
                            return;
                        }
                        Err(e) => {
                            tracing::warn!("Download get_blob attempt {attempt} failed for {hash_part}: {e}");
                        }
                    }
                }
                Err(e) => {
                    tracing::debug!("Connect attempt {attempt} failed for {hash_part}: {e}");
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(800 * attempt)).await;
    }
}

const DM_CONNECT_TIMEOUT: Duration = Duration::from_millis(12_000);
const DM_ACK_TIMEOUT: Duration = Duration::from_millis(4_000);
const RING_LIFETIME_MS: i64 = 45_000;
const MAX_OUTBOX_WORKERS: usize = 32;

fn outbox_now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as i64
}

/// Per-peer exponential backoff state with a monotonic epoch counter.
/// The epoch prevents an in-flight failed connection attempt from overwriting
/// a newer backoff reset (e.g. from `send_direct_message` or an incoming connection).
#[derive(Debug, Clone, Default)]
pub struct PeerBackoffState {
    pub next_try: Option<Instant>,
    pub failures: u32,
    pub epoch: u64,
}

async fn reset_peer_backoff(
    peer_backoff: &RwLock<HashMap<String, PeerBackoffState>>,
    peer_id: &str,
) {
    let mut guard = peer_backoff.write().await;
    let entry = guard.entry(peer_id.to_string()).or_default();
    entry.next_try = None;
    entry.failures = 0;
    entry.epoch = entry.epoch.wrapping_add(1);
}

async fn get_peer_backoff_epoch(
    peer_backoff: &RwLock<HashMap<String, PeerBackoffState>>,
    peer_id: &str,
) -> u64 {
    peer_backoff
        .read()
        .await
        .get(peer_id)
        .map(|s| s.epoch)
        .unwrap_or(0)
}

async fn record_peer_backoff_failure(
    peer_backoff: &RwLock<HashMap<String, PeerBackoffState>>,
    peer_id: &str,
    attempt_epoch: u64,
) -> Option<(u32, u64)> {
    let mut guard = peer_backoff.write().await;
    let entry = guard.entry(peer_id.to_string()).or_default();
    if entry.epoch != attempt_epoch {
        return None;
    }
    entry.failures = entry.failures.saturating_add(1);
    let delay_secs = match entry.failures {
        1 => 5,
        2 => 10,
        3 => 20,
        4 => 45,
        5 => 90,
        _ => 180,
    };
    entry.next_try = Some(Instant::now() + Duration::from_secs(delay_secs));
    Some((entry.failures, delay_secs))
}

/// Protocol handler for accepting 1-on-1 direct messages over QUIC.
struct DmStreamWindow {
    started_at: Instant,
    counts: HashMap<String, u16>,
}

struct DmInboundLimits {
    connections: tokio::sync::Semaphore,
    peer_connections: tokio::sync::Mutex<HashMap<String, std::sync::Weak<tokio::sync::Semaphore>>>,
    streams: tokio::sync::Mutex<DmStreamWindow>,
}

#[derive(Clone)]
pub struct DirectMessageHandler {
    db: Database,
    chat_cb: Option<ChatMessageCallback>,
    app_handle: Arc<RwLock<Option<tauri::AppHandle>>>,
    app_data_dir: PathBuf,
    endpoint: Arc<RwLock<Option<Endpoint>>>,
    blobs_store: Arc<RwLock<Option<Store>>>,
    outbox_notify: Arc<tokio::sync::Notify>,
    peer_backoff: Arc<RwLock<HashMap<String, PeerBackoffState>>>,
    local_node_id: Arc<RwLock<String>>,
    limits: Arc<DmInboundLimits>,
}

impl fmt::Debug for DirectMessageHandler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DirectMessageHandler")
    }
}

impl DirectMessageHandler {
    /// Processes a single decoded DM payload using the TLS-authenticated `peer_id`
    /// (`connection.remote_id()`) and returns an optional response payload for the same stream.
    pub(crate) async fn handle_incoming_payload(
        &self,
        peer_id: &str,
        payload: DmPayload,
    ) -> Option<DmPayload> {
        if !matches!(&payload, DmPayload::DeliveryAck { .. })
            && !self.db.background().dm_contact_accepted(peer_id).await.unwrap_or(false)
        {
            if matches!(&payload, DmPayload::DirectMessage { .. } | DmPayload::DirectCallRing { .. }
                | DmPayload::OutboxOperation { operation: DmOperation::Ring { .. }, .. })
                && self.db.background().record_dm_contact_request(peer_id).await.unwrap_or(false)
                && let Some(app) = &*self.app_handle.read().await
            {
                use tauri::Emitter;
                let _ = app.emit("dm-contact-requests://updated", ());
            }
            return None;
        }
        match payload {
            DmPayload::DirectMessage { mut message } => {
                // Normalize sender_id and chat_id to the cryptographically authenticated peer_id
                message.sender_id = peer_id.to_string();
                message.chat_id = peer_id.to_string();
                message.delivered = 1;

                let inserted = self.db.background().receive_dm_message(&message).await.ok()??;

                // Peer is confirmed online: reset backoff and wake outbox flush immediately
                reset_peer_backoff(&self.peer_backoff, peer_id).await;
                self.outbox_notify.notify_one();

                if inserted {
                    if let Some(ref cb) = self.chat_cb {
                        cb(&message);
                    } else if let Some(ref app) = *self.app_handle.read().await {
                        use tauri::Emitter;
                        let _ = app.emit(
                            crate::ipc::events::EVENT_CHAT_MESSAGE,
                            crate::ipc::events::ChatMessagePayload {
                                message: message.clone(),
                            },
                        );
                    }
                }

                Some(DmPayload::DeliveryAck {
                    message_id: message.id,
                })
            }
            DmPayload::DeliveryAck { message_id } => {
                let local_id = self.local_node_id.read().await.clone();
                if !self.db.background().mark_outgoing_dm_delivered(&message_id, peer_id, &local_id).await.ok()? {
                    return None;
                }
                self.outbox_notify.notify_one();
                if let Some(ref app) = *self.app_handle.read().await {
                    use tauri::Emitter;
                    let _ = app.emit(
                        crate::ipc::events::EVENT_CHAT_MESSAGE_DELIVERED,
                        crate::ipc::events::MessageDeliveredPayload {
                            message_id: message_id.clone(),
                        },
                    );
                }
                None
            }
            DmPayload::ProfileHandshake {
                node_id,
                nickname,
                avatar_hash,
            } => {
                if let Some(ref claimed) = node_id {
                    if !claimed.is_empty() && claimed != peer_id {
                        tracing::debug!(
                            "Ignoring ProfileHandshake with mismatched node_id: claimed={claimed}, remote_id={peer_id}"
                        );
                        return None;
                    }
                }

                // Peer is active: reset backoff and trigger instant outbox flush
                reset_peer_backoff(&self.peer_backoff, peer_id).await;
                self.outbox_notify.notify_one();

                let _ = self.db.background().handle_profile_handshake(
                    peer_id,
                    &nickname,
                    avatar_hash.as_deref(),
                ).await;

                // Reply with our own ProfileHandshake on the same bi-stream
                let reply = if let Ok(Some(local_profile)) = self.db.background().get_local_profile().await {
                    Some(DmPayload::ProfileHandshake {
                        node_id: Some(local_profile.node_id),
                        nickname: local_profile.nickname,
                        avatar_hash: local_profile.avatar_hash,
                    })
                } else {
                    None
                };

                if let Some(ref hash) = avatar_hash {
                    let ep = self.endpoint.clone();
                    let bs = self.blobs_store.clone();
                    let d = self.db.clone();
                    let ah = self.app_handle.clone();
                    let ad = self.app_data_dir.clone();
                    let pid = peer_id.to_string();
                    let h = hash.clone();
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        handle.spawn(async move {
                            download_avatar_blob(ep, bs, d, ah, ad, pid, h).await;
                        });
                    } else {
                        tauri::async_runtime::spawn(async move {
                            download_avatar_blob(ep, bs, d, ah, ad, pid, h).await;
                        });
                    }
                }
                if let Some(ref app) = *self.app_handle.read().await {
                    use tauri::Emitter;
                    let _ = app.emit("contacts://updated", ());
                }
                reply
            }
            DmPayload::DirectCallRing {
                caller_id,
                room_ticket,
            } => {
                if !caller_id.is_empty() && caller_id != peer_id {
                    tracing::debug!(
                        "Ignoring DirectCallRing with mismatched caller_id: claimed={caller_id}, remote_id={peer_id}"
                    );
                    return None;
                }

                let invitation = crate::network::room::RoomTicket::from_ticket_string(&room_ticket).ok()?;
                if !invitation.matches_direct_call(peer_id, &self.local_node_id.read().await) {
                    return None;
                }

                reset_peer_backoff(&self.peer_backoff, peer_id).await;
                self.outbox_notify.notify_one();
                if let Some(ref app) = *self.app_handle.read().await {
                    use tauri::Emitter;
                    let _ = app.emit(
                        crate::ipc::events::EVENT_CALL_INCOMING_RING,
                        crate::ipc::events::DirectCallRingPayload {
                            caller_id: peer_id.to_string(),
                            room_ticket,
                        },
                    );
                }
                Some(DmPayload::DeliveryAck {
                    message_id: "ring".to_string(),
                })
            }
            DmPayload::OutboxOperation { operation_id, operation } => {
                if PublicKey::from_str(&operation_id).is_err() {
                    return None;
                }
                if let DmOperation::Ring { room_ticket, expires_at_ms } = &operation {
                    let now = outbox_now_ms();
                    if *expires_at_ms <= now || *expires_at_ms > now + RING_LIFETIME_MS * 2 {
                        return None;
                    }
                    let invitation = crate::network::room::RoomTicket::from_ticket_string(room_ticket).ok()?;
                    if !invitation.matches_direct_call(peer_id, &self.local_node_id.read().await) {
                        return None;
                    }
                }
                match self.db.background().receive_dm_operation(peer_id, &operation_id, &operation).await.ok()? {
                    IncomingOperation::Unauthorized => return None,
                    IncomingOperation::AlreadyHandled => {}
                    IncomingOperation::Applied => {
                        if let Some(app) = &*self.app_handle.read().await {
                            use crate::ipc::events::*;
                            use tauri::Emitter;
                            match operation {
                                DmOperation::Edit { message_id, new_content } => {
                                    let _ = app.emit(EVENT_CHAT_MESSAGE_EDITED, MessageEditedPayload { message_id, new_content });
                                }
                                DmOperation::Delete { message_id } => {
                                    let _ = app.emit(EVENT_CHAT_MESSAGE_DELETED, MessageDeletedPayload { message_id });
                                }
                                DmOperation::Ring { room_ticket, .. } => {
                                    let _ = app.emit(EVENT_CALL_INCOMING_RING, DirectCallRingPayload {
                                        caller_id: peer_id.to_string(), room_ticket,
                                    });
                                }
                            }
                        }
                    }
                }
                Some(DmPayload::DeliveryAck { message_id: operation_id })
            }
            DmPayload::MessageEdited {
                message_id,
                new_content,
            } => {
                if let Some(msg) = self.db.background().get_message(&message_id).await.ok()? {
                    if msg.sender_id == peer_id && msg.chat_id == peer_id {
                        if !self.db.background().edit_authored_message(&message_id, peer_id, peer_id, &new_content).await.ok()? {
                            return None;
                        }
                        if let Some(ref app) = *self.app_handle.read().await {
                            use tauri::Emitter;
                            let _ = app.emit(
                                crate::ipc::events::EVENT_CHAT_MESSAGE_EDITED,
                                crate::ipc::events::MessageEditedPayload {
                                    message_id: message_id.clone(),
                                    new_content,
                                },
                            );
                        }
                    } else {
                        tracing::debug!(
                            "Rejected MessageEdited for {message_id}: sender_id={} != remote_id={peer_id}",
                            msg.sender_id
                        );
                        return None;
                    }
                } else {
                    return None;
                }
                Some(DmPayload::DeliveryAck { message_id })
            }
            DmPayload::MessageDeleted { message_id } => {
                if let Some(msg) = self.db.background().get_message(&message_id).await.ok()? {
                    if msg.sender_id == peer_id && msg.chat_id == peer_id {
                        if !self.db.background().delete_authored_message(&message_id, peer_id, peer_id).await.ok()? {
                            return Some(DmPayload::DeliveryAck { message_id });
                        }
                        if let Some(ref app) = *self.app_handle.read().await {
                            use tauri::Emitter;
                            let _ = app.emit(
                                crate::ipc::events::EVENT_CHAT_MESSAGE_DELETED,
                                crate::ipc::events::MessageDeletedPayload {
                                    message_id: message_id.clone(),
                                },
                            );
                        }
                    } else {
                        tracing::debug!(
                            "Rejected MessageDeleted for {message_id}: sender_id={} != remote_id={peer_id}",
                            msg.sender_id
                        );
                        return None;
                    }
                }
                Some(DmPayload::DeliveryAck { message_id })
            }
        }
    }
}

impl ProtocolHandler for DirectMessageHandler {
    fn accept(
        &self,
        connection: Connection,
    ) -> impl Future<Output = Result<(), AcceptError>> + Send {
        let handler = self.clone();

        async move {
            let Ok(_connection_slot) = handler.limits.connections.try_acquire() else {
                connection.close(0u32.into(), b"DM connection limit");
                return Ok(());
            };
            let peer_id = connection.remote_id().to_string();
            let peer_slots = {
                let mut peers = handler.limits.peer_connections.lock().await;
                peers.retain(|_, slots| slots.strong_count() > 0);
                if let Some(slots) = peers.get(&peer_id).and_then(std::sync::Weak::upgrade) {
                    slots
                } else {
                    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_INCOMING_DM_CONNECTIONS_PER_PEER));
                    peers.insert(peer_id.clone(), Arc::downgrade(&slots));
                    slots
                }
            };
            let Ok(_peer_slot) = peer_slots.try_acquire_owned() else {
                connection.close(0u32.into(), b"DM peer connection limit");
                return Ok(());
            };
            let streams = Arc::new(tokio::sync::Semaphore::new(MAX_DM_STREAMS_PER_CONNECTION));

            loop {
                match tokio::time::timeout(DM_CONNECTION_IDLE_TIMEOUT, connection.accept_bi()).await {
                    Ok(Ok((mut send, mut recv))) => {
                        let Ok(slot) = streams.clone().try_acquire_owned() else { continue };
                        let allowed = {
                            let mut window = handler.limits.streams.lock().await;
                            if window.started_at.elapsed() >= Duration::from_secs(1) {
                                window.started_at = Instant::now();
                                window.counts.clear();
                            }
                            if window.counts.len() >= 1024 && !window.counts.contains_key(&peer_id) {
                                false
                            } else {
                                let count = window.counts.entry(peer_id.clone()).or_default();
                                *count = count.saturating_add(1);
                                *count <= MAX_DM_STREAMS_PER_PEER_PER_SECOND
                            }
                        };
                        if !allowed { continue; }
                        let h = handler.clone();
                        let pid = peer_id.clone();
                        let task = async move {
                            let _slot = slot;
                            let _ = tokio::time::timeout(DM_STREAM_TIMEOUT, async {
                                match read_framed_payload(&mut recv).await {
                                    Ok(payload) => {
                                        if let Some(reply) = h.handle_incoming_payload(&pid, payload).await {
                                            if let Err(e) = write_framed_payload(&mut send, &reply).await {
                                                tracing::warn!("Failed to write reply to {pid}: {e}");
                                            }
                                        } else {
                                            let _ = send.finish();
                                        }
                                    }
                                    Err(e) => tracing::warn!("Failed to read framed payload from {pid}: {e}"),
                                }
                            }).await;
                        };

                        if let Ok(rt) = tokio::runtime::Handle::try_current() {
                            rt.spawn(task);
                        } else {
                            tauri::async_runtime::spawn(task);
                        }
                    }
                    _ => break,
                }
            }
            Ok(())
        }
    }
}


/// Central manager for P2P file/media transfers via `iroh-blobs`, 1-on-1 direct messaging,
/// offline queue syncing, and peer avatar caching.
pub struct FileTransferManager {
    endpoint: Arc<RwLock<Option<Endpoint>>>,
    blobs_store: Arc<RwLock<Option<Store>>>,
    pub db: Database,
    app_data_dir: PathBuf,
    local_node_id: Arc<RwLock<String>>,
    transfers: Arc<RwLock<HashMap<String, BlobTransferProgress>>>,
    progress_cb: Option<TransferProgressCallback>,
    chat_cb: Option<ChatMessageCallback>,
    app_handle: Arc<RwLock<Option<tauri::AppHandle>>>,
    offline_watcher_cancel: Arc<AtomicBool>,
    offline_watcher_started: AtomicBool,
    live_rings: RwLock<HashMap<String, (Weak<RoomSession>, i64)>>,
    outbox_notify: Arc<tokio::sync::Notify>,
    peer_backoff: Arc<RwLock<HashMap<String, PeerBackoffState>>>,
    peer_locks: Arc<RwLock<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    dm_connections: Arc<RwLock<HashMap<String, Connection>>>,
    memory_lookup: Arc<RwLock<Option<iroh::address_lookup::memory::MemoryLookup>>>,
}

impl FileTransferManager {
    pub fn new(db: Database, app_data_dir: PathBuf) -> Arc<Self> {
        Self::with_callbacks(db, app_data_dir, None, None, None)
    }

    pub fn with_callbacks(
        db: Database,
        app_data_dir: PathBuf,
        progress_cb: Option<TransferProgressCallback>,
        chat_cb: Option<ChatMessageCallback>,
        app_handle: Option<tauri::AppHandle>,
    ) -> Arc<Self> {
        let avatars_dir = app_data_dir.join("avatars");
        std::fs::create_dir_all(&avatars_dir).ok();

        Arc::new(Self {
            endpoint: Arc::new(RwLock::new(None)),
            blobs_store: Arc::new(RwLock::new(None)),
            db,
            app_data_dir,
            local_node_id: Arc::new(RwLock::new("local_node".to_string())),
            transfers: Arc::new(RwLock::new(HashMap::new())),
            progress_cb,
            chat_cb,
            app_handle: Arc::new(RwLock::new(app_handle)),
            offline_watcher_cancel: Arc::new(AtomicBool::new(false)),
            offline_watcher_started: AtomicBool::new(false),
            live_rings: RwLock::new(HashMap::new()),
            outbox_notify: Arc::new(tokio::sync::Notify::new()),
            peer_backoff: Arc::new(RwLock::new(HashMap::new())),
            peer_locks: Arc::new(RwLock::new(HashMap::new())),
            dm_connections: Arc::new(RwLock::new(HashMap::new())),
            memory_lookup: Arc::new(RwLock::new(None)),
        })
    }

    pub async fn set_memory_lookup(&self, lookup: iroh::address_lookup::memory::MemoryLookup) {
        *self.memory_lookup.write().await = Some(lookup);
    }

    async fn record_peer_addr(&self, ep: &Endpoint, peer_id: PublicKey) {
        if let Some(ml) = self.memory_lookup.read().await.clone() {
            crate::network::node::record_connected_peer(ep, &ml, peer_id).await;
        }
    }

    pub async fn set_app_handle(&self, app_handle: tauri::AppHandle) {
        *self.app_handle.write().await = Some(app_handle);
    }

    pub fn set_local_node_id_sync(&self, local_node_id: &str) {
        if let Ok(mut guard) = self.local_node_id.try_write() {
            *guard = local_node_id.to_string();
        }
    }

    pub async fn set_endpoint_and_store(
        &self,
        endpoint: Endpoint,
        blobs_store: Store,
        local_node_id: String,
    ) {
        // Import avatars from installations that stored them only as files.
        let avatars_dir = self.app_data_dir.join("avatars");
        if let Ok(mut entries) = tokio::fs::read_dir(&avatars_dir).await {
            while let Ok(Some(entry)) = entries.next_entry().await {
                let path = entry.path();
                if entry.file_type().await.is_ok_and(|kind| kind.is_file())
                    && let Ok(tag) = blobs_store.add_path(&path).temp_tag().await
                {
                    let _ = pin_blob(&blobs_store, "avatars", tag.hash()).await;
                }
            }
        }

        *self.endpoint.write().await = Some(endpoint);
        *self.blobs_store.write().await = Some(blobs_store);
        *self.local_node_id.write().await = local_node_id;
        self.outbox_notify.notify_one();
    }

    pub fn create_dm_handler(&self) -> DirectMessageHandler {
        DirectMessageHandler {
            db: self.db.clone(),
            chat_cb: self.chat_cb.clone(),
            app_handle: self.app_handle.clone(),
            app_data_dir: self.app_data_dir.clone(),
            endpoint: self.endpoint.clone(),
            blobs_store: self.blobs_store.clone(),
            outbox_notify: self.outbox_notify.clone(),
            peer_backoff: self.peer_backoff.clone(),
            local_node_id: self.local_node_id.clone(),
            limits: Arc::new(DmInboundLimits {
                connections: tokio::sync::Semaphore::new(MAX_INCOMING_DM_CONNECTIONS),
                peer_connections: tokio::sync::Mutex::new(HashMap::new()),
                streams: tokio::sync::Mutex::new(DmStreamWindow {
                    started_at: Instant::now(),
                    counts: HashMap::new(),
                }),
            }),
        }
    }

    pub async fn clear_transport(&self, local_node_id: &str) {
        *self.local_node_id.write().await = local_node_id.to_string();
        *self.endpoint.write().await = None;
        *self.blobs_store.write().await = None;
        self.dm_connections.write().await.clear();
    }

    /// Imports a file from disk into local `iroh-blobs` store, computes Blake3 hash and ticket,
    /// and optionally creates/sends a chat message with the attachment.
    pub async fn attach_file(
        &self,
        file_path: &str,
        chat_id: Option<String>,
        text: Option<String>,
    ) -> Result<AttachFileResponse, String> {
        let path = tokio::fs::canonicalize(file_path).await.map_err(|error| error.to_string())?;
        let info = tokio::fs::metadata(&path).await.map_err(|error| error.to_string())?;
        if !info.is_file() {
            return Err("Attachment must be a regular file".to_string());
        }
        Self::check_attachment_size(info.len())?;
        let filename = sanitize_attachment_filename(path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("attachment.bin"));
        let store = self.attachment_store().await?;
        let tag = tokio::time::timeout(TRANSFER_TIMEOUT, store.add_path(path).temp_tag())
            .await.map_err(|_| "Attachment import timed out".to_string())?
            .map_err(|error| error.to_string())?;
        self.finish_attachment(&store, tag.hash(), filename, chat_id, text).await
    }

    /// Imports raw bytes into local `iroh-blobs` store, computes Blake3 hash and ticket,
    /// and creates/sends a chat message with the attachment (used on Android/mobile WebView
    /// where `<input type="file">` has no disk path).
    pub async fn attach_file_bytes(
        &self,
        filename: &str,
        file_bytes: impl Into<bytes::Bytes>,
        chat_id: Option<String>,
        text: Option<String>,
    ) -> Result<AttachFileResponse, String> {
        let file_bytes = file_bytes.into();
        Self::check_attachment_size(file_bytes.len() as u64)?;
        let store = self.attachment_store().await?;
        let tag = tokio::time::timeout(TRANSFER_TIMEOUT, store.add_bytes(file_bytes).temp_tag())
            .await.map_err(|_| "Attachment import timed out".to_string())?
            .map_err(|error| error.to_string())?;
        self.finish_attachment(&store, tag.hash(), sanitize_attachment_filename(filename), chat_id, text).await
    }

    fn check_attachment_size(size: u64) -> Result<(), String> {
        if size > MAX_ATTACHMENT_BYTES {
            return Err("Attachment exceeds the 512 MiB limit".to_string());
        }
        Ok(())
    }

    async fn attachment_store(&self) -> Result<Store, String> {
        self.blobs_store.read().await.clone().ok_or_else(|| "Blobs store not initialized".to_string())
    }

    async fn finish_attachment(
        &self, store: &Store, hash: Hash, filename: String, chat_id: Option<String>, text: Option<String>,
    ) -> Result<AttachFileResponse, String> {
        let BlobStatus::Complete { size } = store.blobs().status(hash).await.map_err(|error| error.to_string())? else {
            return Err("Attachment import is incomplete".to_string());
        };
        Self::check_attachment_size(size)?;
        pin_blob(store, "attachments", hash).await?;
        let mime = detect_mime_type(&filename);
        let hash_str = hash.to_string();
        tracing::debug!("Imported attachment into blob storage");

        // Generate ticket
        let endpoint_opt = self.endpoint.read().await.clone();
        let ticket_str = if let Some(endpoint) = endpoint_opt {
            let addr = endpoint.addr();
            let ticket = BlobTicket::new(addr, hash, BlobFormat::Raw);
            ticket.to_string()
        } else {
            hash_str.clone()
        };

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let local_id = self.local_node_id.read().await.clone();
        let target_chat = chat_id.unwrap_or_else(|| "default_chat".to_string());
        let msg_id = format!("msg_{}_{}_{}", local_id, now, next_message_seq());
        let message_text = text.unwrap_or_default();

        let msg = Message {
            id: msg_id.clone(),
            chat_id: target_chat.clone(),
            sender_id: local_id,
            content: message_text.clone(),
            attachment_hash: Some(hash_str.clone()),
            attachment_name: Some(filename.clone()),
            timestamp: now,
            delivered: 0,
            is_edited: 0,
        };

        // Save in local SQLite DB
        self.db.background().insert_message(&msg).await.map_err(|error| error.to_string())?;

        // If registered, invoke chat callback
        if let Some(ref cb) = self.chat_cb {
            cb(&msg);
        }

        // Trigger immediate outbox sync if direct recipient
        if PublicKey::from_str(&target_chat).is_ok() {
            self.outbox_notify.notify_one();
        }

        Ok(AttachFileResponse {
            id: msg_id,
            chat_id: target_chat,
            text: message_text,
            attachment_hash: hash_str,
            attachment_name: filename,
            attachment_size: size,
            mime_type: mime,
            ticket: ticket_str,
        })
    }

    /// Sends a 1-on-1 direct message via Briar-style outbox.
    /// Inserts into SQLite with `delivered = 0` (NEVER set `delivered = 1` before receiving a network `DeliveryAck`!)
    /// and immediately wakes up the outbox sync worker.
    pub async fn send_direct_message(
        &self,
        recipient_node_id: &str,
        content: &str,
        attachment_hash: Option<String>,
        attachment_name: Option<String>,
    ) -> Result<Message, String> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let local_id = self.local_node_id.read().await.clone();
        let msg_id = format!("dm_{}_{}_{}", local_id, now, next_message_seq());

        let msg = Message {
            id: msg_id,
            chat_id: recipient_node_id.to_string(),
            sender_id: local_id,
            content: content.to_string(),
            attachment_hash,
            attachment_name,
            timestamp: now,
            delivered: 0,
            is_edited: 0,
        };

        let frame = DmPayload::DirectMessage { message: msg.clone() };
        if serde_json::to_vec(&frame).map_err(|error| error.to_string())?.len() > MAX_DM_FRAME_BYTES {
            return Err("DM frame exceeds the 256 KiB limit".to_string());
        }
        // An explicitly initiated conversation can receive a reply.
        if self.db.background().accept_dm_contact(recipient_node_id).await.map_err(|e| e.to_string())?
            && let Some(app) = &*self.app_handle.read().await
        {
            use tauri::Emitter;
            let _ = app.emit("dm-contact-requests://updated", ());
            let _ = app.emit("contacts://updated", ());
        }
        // Insert into SQLite with delivered = 0
        self.db.background().insert_message(&msg).await.map_err(|e| e.to_string())?;

        if let Some(ref cb) = self.chat_cb {
            cb(&msg);
        }

        // Trigger the outbox sync worker immediately
        self.outbox_notify.notify_one();

        Ok(msg)
    }

    async fn get_peer_lock(&self, recipient_node_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        if let Some(lock) = self.peer_locks.read().await.get(recipient_node_id).cloned() {
            return lock;
        }
        let mut guard = self.peer_locks.write().await;
        guard
            .entry(recipient_node_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    async fn invalidate_dm_connection(&self, recipient_node_id: &str) {
        self.dm_connections.write().await.remove(recipient_node_id);
    }

    /// Returns a pooled `DM_ALPN` connection for `recipient_node_id` or establishes a new one.
    /// The boolean in the returned tuple is `true` if a new connection was created.
    async fn get_or_connect_dm(&self, recipient_node_id: &str) -> Result<(Connection, bool), String> {
        let cached = self.dm_connections.read().await.get(recipient_node_id).cloned();
        if let Some(conn) = cached {
            if conn.close_reason().is_none() {
                return Ok((conn, false));
            }
            self.dm_connections.write().await.remove(recipient_node_id);
        }

        let endpoint = match &*self.endpoint.read().await {
            Some(ep) => ep.clone(),
            None => return Err("Endpoint not ready".into()),
        };

        let target_pk = PublicKey::from_str(recipient_node_id).map_err(|e| e.to_string())?;
        let addr = EndpointAddr::new(target_pk);

        let conn = tokio::time::timeout(DM_CONNECT_TIMEOUT, endpoint.connect(addr, DM_ALPN))
            .await
            .map_err(|_| {
                format!(
                    "Connection timed out after {}ms for {recipient_node_id}",
                    DM_CONNECT_TIMEOUT.as_millis()
                )
            })?
            .map_err(|e| format!("Failed to connect to {recipient_node_id}: {e}"))?;

        self.dm_connections
            .write()
            .await
            .insert(recipient_node_id.to_string(), conn.clone());
        self.record_peer_addr(&endpoint, target_pk).await;

        Ok((conn, true))
    }

    async fn send_profile_handshake_on_conn(&self, conn: &Connection) {
        let Ok(Some(local_profile)) = self.db.background().get_local_profile().await else {
            return;
        };
        let remote_nid = conn.remote_id().to_string();
        let (mut hs_send, mut hs_recv) = match conn.open_bi().await {
            Ok(bi) => bi,
            Err(e) => {
                tracing::warn!("ProfileHandshake open_bi failed for {remote_nid}: {e}");
                return;
            }
        };

        let handshake_payload = DmPayload::ProfileHandshake {
            node_id: Some(local_profile.node_id),
            nickname: local_profile.nickname,
            avatar_hash: local_profile.avatar_hash,
        };
        if let Err(e) = write_framed_payload(&mut hs_send, &handshake_payload).await {
            tracing::warn!("ProfileHandshake write failed for {remote_nid}: {e}");
            return;
        }

        if let Ok(Ok(DmPayload::ProfileHandshake {
            node_id,
            nickname,
            avatar_hash,
        })) = tokio::time::timeout(Duration::from_millis(2000), read_framed_payload(&mut hs_recv)).await
        {
            let claimed_ok = node_id
                .as_deref()
                .map(|c| c.is_empty() || c == remote_nid)
                .unwrap_or(true);
            if claimed_ok {
                let _ = self.db.background().handle_profile_handshake(
                    &remote_nid,
                    &nickname,
                    avatar_hash.as_deref(),
                ).await;
                if let Some(ref hash) = avatar_hash {
                    let ep = self.endpoint.clone();
                    let bs = self.blobs_store.clone();
                    let d = self.db.clone();
                    let ah = self.app_handle.clone();
                    let ad = self.app_data_dir.clone();
                    let pid = remote_nid.clone();
                    let h = hash.clone();
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        handle.spawn(async move {
                            download_avatar_blob(ep, bs, d, ah, ad, pid, h).await;
                        });
                    } else {
                        tauri::async_runtime::spawn(async move {
                            download_avatar_blob(ep, bs, d, ah, ad, pid, h).await;
                        });
                    }
                }
                if let Some(ref app) = *self.app_handle.read().await {
                    use tauri::Emitter;
                    let _ = app.emit("contacts://updated", ());
                }
            }
        }
    }

    async fn send_payload_on_conn(
        &self,
        conn: &Connection,
        recipient_node_id: &str,
        payload: &DmPayload,
    ) -> Result<(), String> {
        if conn.remote_id().to_string() != recipient_node_id {
            return Err("DM connection is authenticated as a different peer".to_string());
        }
        let expected_id = match payload {
            DmPayload::DirectMessage { message } => message.id.as_str(),
            DmPayload::MessageEdited { message_id, .. } | DmPayload::MessageDeleted { message_id } => message_id,
            DmPayload::DirectCallRing { .. } => "ring",
            DmPayload::OutboxOperation { operation_id, .. } => operation_id,
            _ => return Err("This DM payload does not expect a delivery acknowledgement".to_string()),
        };
        let exchange = async {
            let (mut send, mut recv) = conn.open_bi().await.map_err(|error| error.to_string())?;
            write_framed_payload(&mut send, payload).await.map_err(|error| error.to_string())?;
            read_framed_payload(&mut recv).await.map_err(|error| error.to_string())
        };
        match tokio::time::timeout(DM_ACK_TIMEOUT, exchange).await {
            Ok(Ok(reply)) if matches_delivery_ack(&reply, expected_id) => Ok(()),
            Ok(Ok(_)) => Err(format!("Unexpected acknowledgement from {recipient_node_id}")),
            Ok(Err(e)) => Err(format!("Ack read failed for {recipient_node_id}: {e}")),
            Err(_) => Err(format!("Ack timed out for {recipient_node_id}")),
        }
    }

    /// Sends a direct control payload (e.g. MessageEdited, MessageDeleted, DirectCallRing) over `DM_ALPN`,
    /// reusing the pooled connection and waiting for peer acknowledgement before returning.
    pub async fn send_dm_payload(
        &self,
        recipient_node_id: &str,
        payload: DmPayload,
    ) -> Result<(), String> {
        let (conn, is_new) = self.get_or_connect_dm(recipient_node_id).await.map_err(|e| {
            tracing::warn!("send_dm_payload connect error: {e}");
            e
        })?;
        if is_new {
            let _ = tokio::time::timeout(DM_ACK_TIMEOUT, self.send_profile_handshake_on_conn(&conn)).await;
        }

        match self
            .send_payload_on_conn(&conn, recipient_node_id, &payload)
            .await
        {
            Ok(()) => Ok(()),
            Err(first_err) => {
                self.invalidate_dm_connection(recipient_node_id).await;
                if !is_new {
                    let (fresh_conn, _) =
                        self.get_or_connect_dm(recipient_node_id).await.map_err(|e| {
                            tracing::warn!("send_dm_payload reconnect error: {e}");
                            e
                        })?;
                    let _ = tokio::time::timeout(DM_ACK_TIMEOUT, self.send_profile_handshake_on_conn(&fresh_conn)).await;
                    if let Err(retry_err) = self
                        .send_payload_on_conn(&fresh_conn, recipient_node_id, &payload)
                        .await
                    {
                        self.invalidate_dm_connection(recipient_node_id).await;
                        tracing::warn!("send_dm_payload retry failed for {recipient_node_id}: {retry_err}");
                        return Err(retry_err);
                    }
                    return Ok(());
                }
                tracing::warn!("send_dm_payload failed for {recipient_node_id}: {first_err}");
                Err(first_err)
            }
        }
    }

    pub(crate) async fn queue_message_operation(
        &self, peer: &str, operation: DmOperation,
    ) -> Result<(), String> {
        let id = iroh::SecretKey::generate().public().to_string();
        let author = self.local_node_id.read().await;
        let payload = DmPayload::OutboxOperation { operation_id: id.clone(), operation: operation.clone() };
        if serde_json::to_vec(&payload).map_err(|error| error.to_string())?.len() > MAX_DM_FRAME_BYTES {
            return Err("DM operation exceeds the 256 KiB frame limit".to_string());
        }
        if !self.db.background().queue_dm_operation(&id, peer, &author, &operation).await.map_err(|error| error.to_string())? {
            return Err("Message is no longer available to change".to_string());
        }
        self.outbox_notify.notify_one();
        Ok(())
    }

    pub(crate) async fn queue_call_ring(
        &self, peer: &str, ticket: String, room: &Arc<RoomSession>,
    ) -> Result<(), String> {
        let id = iroh::SecretKey::generate().public().to_string();
        let expires_at_ms = outbox_now_ms() + RING_LIFETIME_MS;
        let operation = DmOperation::Ring { room_ticket: ticket, expires_at_ms };
        let mut rings = self.live_rings.write().await;
        if room.is_closing() {
            return Err("The call has already ended".to_string());
        }
        self.db.background().queue_dm_operation(&id, peer, &room.local_node_id, &operation).await
            .map_err(|error| error.to_string())?;
        rings.insert(id, (Arc::downgrade(room), expires_at_ms));
        drop(rings);
        self.outbox_notify.notify_one();
        Ok(())
    }

    /// Sends the next queued operations for one peer. A single worker owns its ordering.
    pub async fn flush_undelivered_messages(&self, peer: &str) -> Result<usize, String> {
        let peer_mutex = self.get_peer_lock(peer).await;
        let _guard = peer_mutex.lock().await;
        let author = self.local_node_id.read().await.clone();
        let mut delivered = 0;
        for _ in 0..16 {
            if *self.local_node_id.read().await != author {
                break;
            }
            if self.peer_backoff.read().await.get(peer).and_then(|state| state.next_try)
                .is_some_and(|next| Instant::now() < next)
            {
                break;
            }
            let epoch = get_peer_backoff_epoch(&self.peer_backoff, peer).await;
            match self.flush_peer_item(peer, &author).await {
                Ok(None) => break,
                Ok(Some(is_message)) => {
                    delivered += usize::from(is_message);
                    reset_peer_backoff(&self.peer_backoff, peer).await;
                }
                Err(error) => {
                    if let Some((failures, delay)) = record_peer_backoff_failure(&self.peer_backoff, peer, epoch).await {
                        tracing::warn!("Outbox failure for {peer} (attempt={failures}, retry in {delay}s): {error}");
                    }
                    return Err(error);
                }
            }
        }
        Ok(delivered)
    }

    async fn flush_peer_item(&self, peer: &str, author: &str) -> Result<Option<bool>, String> {
        if let Some((id, json)) = self.db.background().next_dm_operation(peer, author).await.map_err(|error| error.to_string())? {
            let operation: DmOperation = serde_json::from_str(&json).map_err(|error| error.to_string())?;
            if let DmOperation::Ring { expires_at_ms, .. } = &operation {
                let active = self.live_rings.read().await.get(&id)
                    .and_then(|(room, _)| room.upgrade()).is_some_and(|room| !room.is_closing());
                if *expires_at_ms <= outbox_now_ms() || !active {
                    self.db.background().finish_dm_operation(&id).await.map_err(|error| error.to_string())?;
                    self.live_rings.write().await.remove(&id);
                    return Ok(Some(false));
                }
            }
            let payload = DmPayload::OutboxOperation { operation_id: id.clone(), operation };
            self.send_dm_payload(peer, payload).await?;
            self.db.background().finish_dm_operation(&id).await.map_err(|error| error.to_string())?;
            self.live_rings.write().await.remove(&id);
            Ok(Some(false))
        } else {
            let Some(message) = self.db.background().next_undelivered_dm(peer, author).await.map_err(|error| error.to_string())? else { return Ok(None) };
            let payload = DmPayload::DirectMessage { message: message.clone() };
            self.send_dm_payload(peer, payload).await?;
            if !self.db.background().mark_outgoing_dm_delivered(&message.id, peer, author).await.map_err(|error| error.to_string())? {
                return Ok(Some(false));
            }
            if let Some(app) = &*self.app_handle.read().await {
                use tauri::Emitter;
                let _ = app.emit(
                    crate::ipc::events::EVENT_CHAT_MESSAGE_DELIVERED,
                    crate::ipc::events::MessageDeliveredPayload { message_id: message.id.clone() },
                );
            }
            if let Some(ref cb) = self.chat_cb {
                // An edit may have been committed while the original message was in flight.
                if let Ok(Some(current)) = self.db.background().get_message(&message.id).await {
                    cb(&current);
                }
            }
            Ok(Some(true))
        }
    }

    /// Dispatches due peers independently. A completed worker frees its own slot immediately.
    pub fn start_offline_queue_watcher(self: &Arc<Self>) {
        if self.offline_watcher_started.swap(true, Ordering::AcqRel) {
            return;
        }
        self.offline_watcher_cancel.store(false, Ordering::Release);
        let this = self.clone();
        let task = async move {
            let mut workers = tokio::task::JoinSet::new();
            let mut active = HashMap::new();
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            while !this.offline_watcher_cancel.load(Ordering::Acquire) {
                tokio::select! {
                    _ = interval.tick() => {}
                    _ = this.outbox_notify.notified() => {}
                    result = workers.join_next_with_id(), if !active.is_empty() => {
                        if let Some(result) = result {
                            let id = match result {
                                Ok((id, ())) => id,
                                Err(error) => error.id(),
                            };
                            active.remove(&id);
                        }
                    }
                }
                if this.offline_watcher_cancel.load(Ordering::Acquire) {
                    break;
                }

                let now = outbox_now_ms();
                this.live_rings.write().await.retain(|_, (room, expiry)| {
                    *expiry > now && room.upgrade().is_some_and(|room| !room.is_closing())
                });
                let author = this.local_node_id.read().await.clone();
                let peers = match this.db.background().outbox_peers(&author, now).await {
                    Ok(peers) => peers,
                    Err(error) => {
                        tracing::warn!("Could not query outbox: {error}");
                        continue;
                    }
                };
                if this.endpoint.read().await.is_none() {
                    continue;
                }

                let backoff = this.peer_backoff.read().await;
                let busy: HashSet<_> = active.values().collect();
                let now = Instant::now();
                let due: Vec<_> = peers.into_iter().filter(|peer| {
                    !busy.contains(peer) && PublicKey::from_str(peer).is_ok()
                        && backoff.get(peer).and_then(|state| state.next_try).is_none_or(|next| now >= next)
                }).take(MAX_OUTBOX_WORKERS.saturating_sub(active.len())).collect();
                drop(backoff);
                for peer in due {
                    let worker = this.clone();
                    let recipient = peer.clone();
                    let handle = workers.spawn(async move {
                        let _ = worker.flush_undelivered_messages(&recipient).await;
                    });
                    active.insert(handle.id(), peer);
                }
            }
            workers.shutdown().await;
            this.offline_watcher_started.store(false, Ordering::Release);
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(task);
        } else {
            tauri::async_runtime::spawn(task);
        }
    }

    /// Resolves a download destination path.
    /// Empty or relative paths (such as `./downloads/...`) are always mapped to
    /// `<app_data_dir>/downloads/<filename>` so Android's read-only `/` CWD is never used.
    pub fn resolve_download_path(
        &self,
        save_path: &str,
        blob_hash: &str,
        filename: Option<&str>,
    ) -> PathBuf {
        let trimmed = save_path.trim();
        if !trimmed.is_empty() && Path::new(trimmed).is_absolute() {
            return PathBuf::from(trimmed);
        }

        let safe_name = if let Some(name) = filename.filter(|n| !n.trim().is_empty()) {
            sanitize_attachment_filename(name)
        } else if !trimmed.is_empty() && trimmed != "." && trimmed != "./downloads" && trimmed != "downloads" {
            sanitize_attachment_filename(trimmed)
        } else {
            sanitize_attachment_filename(blob_hash)
        };

        let hash_part = sanitize_attachment_filename(blob_hash);
        let stored_name = if safe_name == hash_part {
            safe_name
        } else {
            format!("{hash_part}_{safe_name}")
        };
        self.app_data_dir.join("downloads").join(stored_name)
    }

    /// Streams an attachment to a temporary file and publishes it after verification.
    pub async fn download_attachment(
        &self,
        node_id: &str,
        blob_hash: &str,
        save_path: &str,
        filename: Option<&str>,
    ) -> Result<DownloadAttachmentResult, String> {
        let hash = Hash::from_str(blob_hash).map_err(|error| format!("Invalid blob hash: {error}"))?;
        let canonical_hash = hash.to_hex();
        let target_path = self.resolve_download_path(save_path, &canonical_hash, filename);
        let store = self.attachment_store().await?;
        self.emit_progress(blob_hash, 0.0, 0, 0, false).await;

        let size = tokio::time::timeout(TRANSFER_TIMEOUT, self.save_attachment(
            &store, node_id, hash, blob_hash, &target_path,
        )).await.map_err(|_| "Attachment download timed out".to_string())??;

        self.emit_progress(blob_hash, 100.0, size, size, true).await;
        let name = target_path.file_name().and_then(|name| name.to_str());
        let data_url = if name.is_some_and(|name| detect_mime_type(name).starts_with("image/")) {
            self.get_attachment_preview(blob_hash, name).await
        } else {
            None
        };
        Ok(DownloadAttachmentResult {
            saved_path: target_path.to_string_lossy().to_string(),
            data_url,
        })
    }

    async fn save_attachment(
        &self, store: &Store, node_id: &str, hash: Hash, progress_id: &str, target: &Path,
    ) -> Result<u64, String> {
        let parent = target.parent().ok_or_else(|| "Invalid attachment destination".to_string())?;
        tokio::fs::create_dir_all(parent).await.map_err(|error| error.to_string())?;
        let status = store.blobs().status(hash).await.map_err(|error| error.to_string())?;
        let temp = tempfile::Builder::new().prefix(".voxp2p-").tempfile_in(parent)
            .map_err(|error| format!("Cannot create temporary attachment: {error}"))?;
        let mut file = tokio::fs::File::from_std(temp.reopen().map_err(|error| error.to_string())?);
        let (size, fetched) = if let BlobStatus::Complete { size } = status {
            Self::check_attachment_size(size)?;
            let mut reader = store.blobs().reader(hash);
            let mut buffer = vec![0; 64 * 1024];
            let mut written = 0;
            let mut hasher = blake3::Hasher::new();
            let mut last_update = Instant::now();
            loop {
                let read = reader.read(&mut buffer).await.map_err(|error| error.to_string())?;
                if read == 0 { break; }
                written += read as u64;
                if written > size {
                    return Err("Attachment data exceeds the stored size".to_string());
                }
                hasher.update(&buffer[..read]);
                file.write_all(&buffer[..read]).await.map_err(|error| error.to_string())?;
                self.report_transfer_bytes(progress_id, written, size, &mut last_update).await;
            }
            if written != size || hasher.finalize().as_bytes() != hash.as_bytes() {
                return Err("Stored attachment failed integrity verification".to_string());
            }
            (size, false)
        } else {
            (self.receive_attachment(node_id, hash, progress_id, &mut file).await?, true)
        };
        file.sync_all().await.map_err(|error| error.to_string())?;
        drop(file);

        let imported = if fetched {
            // Copy the verified file into the store before publishing the download.
            let tag = store.add_path(temp.path()).temp_tag().await.map_err(|error| error.to_string())?;
            if tag.hash() != hash {
                return Err("Downloaded attachment failed integrity verification".to_string());
            }
            Some(tag)
        } else {
            None
        };
        pin_blob(store, "attachments", hash).await?;
        drop(imported);

        if let Err(error) = temp.persist_noclobber(target) {
            if error.error.kind() != std::io::ErrorKind::AlreadyExists
                || !Self::matches_saved_attachment(target, hash, size).await
            {
                return Err(format!("Cannot save attachment: {}", error.error));
            }
        }
        Ok(size)
    }

    async fn receive_attachment(
        &self, node_id: &str, hash: Hash, progress_id: &str, file: &mut tokio::fs::File,
    ) -> Result<u64, String> {
        use iroh_blobs::{get::fsm, protocol::GetRequest};

        let endpoint = self.endpoint.read().await.clone()
            .ok_or_else(|| "Endpoint not initialized".to_string())?;
        let peer = PublicKey::from_str(node_id).map_err(|error| format!("Invalid peer ID: {error}"))?;
        let conn = endpoint.connect(EndpointAddr::new(peer), iroh_blobs::ALPN).await
            .map_err(|error| format!("Cannot connect to the attachment sender: {error}"))?;
        let connected = fsm::start(conn, GetRequest::blob(hash), Default::default()).next().await
            .map_err(|error| error.to_string())?;
        let fsm::ConnectedNext::StartRoot(root) = connected.next().await.map_err(|error| error.to_string())? else {
            return Err("Invalid attachment response".to_string());
        };
        let (mut content, size) = root.next().next().await.map_err(|error| error.to_string())?;
        Self::check_attachment_size(size)?;
        self.emit_progress(progress_id, 0.0, 0, size, false).await;
        let mut written = 0;
        let mut last_update = Instant::now();
        let end = loop {
            match content.next().await {
                fsm::BlobContentNext::More((next, item)) => {
                    if let BaoContentItem::Leaf(leaf) = item.map_err(|error| error.to_string())? {
                        let after = written + leaf.data.len() as u64;
                        if leaf.offset != written || after > size {
                            return Err("Invalid attachment chunk".to_string());
                        }
                        file.write_all(&leaf.data).await.map_err(|error| error.to_string())?;
                        written = after;
                        self.report_transfer_bytes(progress_id, written, size, &mut last_update).await;
                    }
                    content = next;
                }
                fsm::BlobContentNext::Done(end) => break end,
            }
        };
        let fsm::EndBlobNext::Closing(closing) = end.next() else {
            return Err("Unexpected attachment response".to_string());
        };
        closing.next().await.map_err(|error| error.to_string())?;
        if written != size {
            return Err("Attachment download ended early".to_string());
        }
        Ok(written)
    }

    async fn report_transfer_bytes(&self, hash: &str, written: u64, size: u64, last_update: &mut Instant) {
        if written == size || last_update.elapsed() >= Duration::from_millis(100) {
            let percent = if size == 0 { 0.0 } else { (100.0 * written as f64 / size as f64).min(99.9) as f32 };
            self.emit_progress(hash, percent, written, size, false).await;
            *last_update = Instant::now();
        }
    }

    async fn matches_saved_attachment(path: &Path, hash: Hash, size: u64) -> bool {
        let Ok(file) = tokio::fs::File::open(path).await else { return false };
        if !file.metadata().await.is_ok_and(|info| info.is_file() && info.len() == size) {
            return false;
        }
        let mut reader = file.take(size + 1);
        let mut hasher = blake3::Hasher::new();
        let mut buffer = vec![0; 64 * 1024];
        while let Ok(read) = reader.read(&mut buffer).await {
            if read == 0 {
                return hasher.finalize().as_bytes() == hash.as_bytes();
            }
            hasher.update(&buffer[..read]);
        }
        false
    }

    /// Returns only previews whose bytes match the attachment's hash.
    pub async fn get_attachment_preview(
        &self,
        attachment_hash: &str,
        attachment_name: Option<&str>,
    ) -> Option<String> {
        let hash = Hash::from_str(attachment_hash.trim()).ok()?;

        if let Some(store) = self.blobs_store.read().await.clone()
            && let Ok(BlobStatus::Complete { size }) = store.blobs().status(hash).await
            && size <= MAX_PREVIEW_BYTES
            && let Ok(bytes) = store.blobs().get_bytes(hash).await
            && Hash::new(&bytes) == hash
        {
            return Some(bytes_to_data_url(&bytes, attachment_name));
        }

        let canonical = hash.to_hex();
        let mut candidates = vec![self.resolve_download_path("", &canonical, attachment_name)];
        let directory = self.app_data_dir.join("downloads");
        if let Some(name) = attachment_name {
            // Older clients saved downloads by filename alone.
            candidates.push(directory.join(sanitize_attachment_filename(name)));
        }
        candidates.push(directory.join(hash.to_string()));
        for path in candidates {
            let Ok(file) = tokio::fs::File::open(path).await else { continue };
            if !file.metadata().await.is_ok_and(|info| info.is_file()) {
                continue;
            }
            let mut bytes = Vec::new();
            if file.take(MAX_PREVIEW_BYTES + 1).read_to_end(&mut bytes).await.is_ok()
                && bytes.len() as u64 <= MAX_PREVIEW_BYTES
                && Hash::new(&bytes) == hash
            {
                return Some(bytes_to_data_url(&bytes, attachment_name));
            }
        }
        None
    }

    /// Automatically fetches and caches peer avatars when an avatar_hash is received during handshake.
    pub async fn handle_avatar_handshake(&self, peer_node_id: &str, avatar_hash: &str) {
        let ep = self.endpoint.clone();
        let bs = self.blobs_store.clone();
        let d = self.db.clone();
        let ah = self.app_handle.clone();
        let ad = self.app_data_dir.clone();
        let pid = peer_node_id.to_string();
        let h = avatar_hash.to_string();
        download_avatar_blob(ep, bs, d, ah, ad, pid, h).await;
    }

    /// Saves an avatar image into local `avatars` directory and imports it into `iroh-blobs`,
    /// returning the BLAKE3 hash string.
    pub async fn save_and_import_avatar(&self, avatar_bytes: &[u8]) -> Result<String, String> {
        let blobs_store = {
            let guard = self.blobs_store.read().await;
            guard
                .clone()
                .ok_or_else(|| "Blobs store not initialized".to_string())?
        };

        // 1. Add to iroh-blobs store
        let tag = blobs_store
            .add_bytes(avatar_bytes.to_vec())
            .temp_tag()
            .await
            .map_err(|e| format!("Failed to import avatar blob into store: {e}"))?;
        let hash_str = tag.hash().to_string();
        pin_blob(&blobs_store, "avatars", tag.hash()).await?;

        // 2. Save file to app_data_dir/avatars/<hash>.png
        let avatars_dir = self.app_data_dir.join("avatars");
        tokio::fs::create_dir_all(&avatars_dir)
            .await
            .map_err(|e| format!("Failed to create avatars dir: {e}"))?;
        let avatar_path = avatar_file_path(&self.app_data_dir, &hash_str);
        tokio::fs::write(&avatar_path, avatar_bytes)
            .await
            .map_err(|e| format!("Failed to save avatar image: {e}"))?;

        Ok(hash_str)
    }

    /// Retrieves an avatar image by its BLAKE3 hash from disk or `iroh-blobs` store,
    /// returning a Base64 Data URL (`data:image/png;base64,...`) for instant rendering.
    pub async fn get_avatar_data_url(&self, avatar_hash: &str) -> Option<String> {
        let hash_part = sanitize_avatar_hash(avatar_hash);
        let avatar_path = avatar_file_path(&self.app_data_dir, &hash_part);

        let bytes = if avatar_path.exists() {
            tokio::fs::read(&avatar_path).await.ok()
        } else if let Some(store) = self.blobs_store.read().await.clone() {
            if let Ok(hash) = Hash::from_str(&hash_part) {
                if let Ok(b) = store.blobs().get_bytes(hash).await {
                    let _ = tokio::fs::write(&avatar_path, &b).await;
                    Some(b.to_vec())
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        bytes.map(|b| bytes_to_data_url(&b, None))
    }

    /// Broadcasts an updated profile (nickname and/or avatar_hash) to all contacts via 1-on-1 DM handshake.
    pub async fn broadcast_profile_handshake(
        self: &Arc<Self>,
        nickname: &str,
        avatar_hash: Option<&str>,
    ) {
        let contacts = match self.db.background().get_contacts().await {
            Ok(c) => c,
            Err(_) => return,
        };
        if contacts.is_empty() {
            return;
        }

        let local_id = self.local_node_id.read().await.clone();
        let payload = DmPayload::ProfileHandshake {
            node_id: Some(local_id),
            nickname: nickname.to_string(),
            avatar_hash: avatar_hash.map(|s| s.to_string()),
        };

        let endpoint_opt = self.endpoint.read().await.clone();
        let Some(endpoint) = endpoint_opt else { return };

        for contact in contacts {
            if let Ok(pk) = PublicKey::from_str(&contact.node_id) {
                let ep = endpoint.clone();
                let p = payload.clone();
                let self_clone = self.clone();
                tauri::async_runtime::spawn(async move {
                    let addr = EndpointAddr::new(pk);
                    if let Ok(conn_res) = tokio::time::timeout(Duration::from_secs(3), ep.connect(addr, DM_ALPN)).await {
                        if let Ok(conn) = conn_res {
                            if let Ok((mut send, mut recv)) = conn.open_bi().await {
                                if write_framed_payload(&mut send, &p).await.is_ok() {
                                    if let Ok(Ok(DmPayload::ProfileHandshake { node_id, nickname, avatar_hash })) =
                                        tokio::time::timeout(Duration::from_millis(2000), read_framed_payload(&mut recv)).await
                                    {
                                        let remote_nid = conn.remote_id().to_string();
                                        let claimed_ok = node_id
                                            .as_deref()
                                            .map(|c| c.is_empty() || c == remote_nid)
                                            .unwrap_or(true);
                                        if claimed_ok {
                                            let _ = self_clone.db.background().handle_profile_handshake(&remote_nid, &nickname, avatar_hash.as_deref()).await;
                                            if let Some(ref h) = avatar_hash {
                                                self_clone.handle_avatar_handshake(&remote_nid, h).await;
                                            }
                                            if let Some(ref app) = *self_clone.app_handle.read().await {
                                                use tauri::Emitter;
                                                let _ = app.emit("contacts://updated", ());
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                });
            }
        }
    }

    async fn emit_progress(
        &self,
        hash: &str,
        percent: f32,
        bytes_downloaded: u64,
        total_bytes: u64,
        is_complete: bool,
    ) {
        let progress = TransferProgressPayload {
            hash: hash.to_string(),
            percent,
            bytes_downloaded,
            total_bytes,
            is_complete,
        };

        let mut transfers = self.transfers.write().await;
        transfers.insert(
            hash.to_string(),
            BlobTransferProgress {
                hash: hash.to_string(),
                filename: hash.to_string(),
                total_bytes,
                transferred_bytes: bytes_downloaded,
                is_complete,
            },
        );

        if let Some(ref cb) = self.progress_cb {
            cb(&progress);
        }
    }

    /// Exports contacts and chat history into an encrypted blob in iroh-blobs,
    /// generating a pairing ticket so a mobile or second device can synchronize history.
    pub async fn sync_devices(&self) -> Result<DeviceSyncTicket, String> {
        let (contacts, messages) = self.db.run(|db| Ok((db.get_contacts()?, db.get_all_messages()?)))
            .await.map_err(|e| e.to_string())?;
        let local_id = self.local_node_id.read().await.clone();
        let exported_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;

        let package = DeviceSyncPackage {
            source_node_id: local_id,
            contacts: contacts.clone(),
            messages: messages.clone(),
            exported_at,
        };

        let json_bytes = serde_json::to_vec(&package).map_err(|e| e.to_string())?;
        let key = iroh::SecretKey::generate().to_bytes();
        let ciphertext = crate::network::device_sync::encrypt_sync_bundle(&key, &json_bytes)?;

        let blobs_store = {
            let guard = self.blobs_store.read().await;
            guard
                .clone()
                .ok_or_else(|| "Blobs store not initialized".to_string())?
        };

        let tag = blobs_store
            .add_bytes(ciphertext)
            .temp_tag()
            .await
            .map_err(|e| format!("Failed to import sync blob into store: {e}"))?;
        let hash = tag.hash();
        let hash_str = hash.to_string();

        let endpoint_opt = self.endpoint.read().await.clone();
        let ticket_str = if let Some(endpoint) = endpoint_opt {
            let addr = endpoint.addr();
            let ticket = BlobTicket::new(addr, hash, BlobFormat::Raw);
            ticket.to_string()
        } else {
            hash_str.clone()
        };

        Ok(DeviceSyncTicket {
            ticket: format!("{ENCRYPTED_SYNC_TICKET_PREFIX}{}:{ticket_str}",
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key)),
            blob_hash: hash_str,
            contacts_count: contacts.len(),
            messages_count: messages.len(),
            exported_at,
        })
    }

    /// Imports contacts and chat messages from a pairing ticket or raw sync package JSON.
    pub async fn import_sync_ticket(&self, ticket_str: &str) -> Result<ImportSyncResult, String> {
        let package: DeviceSyncPackage = if ticket_str.trim().starts_with('{') {
            serde_json::from_str(ticket_str).map_err(|e| format!("Invalid sync package JSON: {e}"))?
        } else {
            let (ticket_str, key) = if let Some(rest) = ticket_str.trim().strip_prefix(ENCRYPTED_SYNC_TICKET_PREFIX) {
                let (encoded_key, ticket) = rest.split_once(':')
                    .ok_or_else(|| "Invalid encrypted sync ticket".to_string())?;
                let key: [u8; 32] = base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(encoded_key).map_err(|_| "Invalid sync key encoding".to_string())?
                    .try_into().map_err(|_| "Invalid sync key size".to_string())?;
                (ticket, Some(key))
            } else {
                (ticket_str.trim(), None)
            };
            let ticket = BlobTicket::from_str(ticket_str)
                .map_err(|e| format!("Invalid sync blob ticket: {e}"))?;

            let endpoint = self
                .endpoint
                .read()
                .await
                .clone()
                .ok_or_else(|| "Endpoint not initialized".to_string())?;

            if let Some(ml) = self.memory_lookup.read().await.clone() {
                ml.add_endpoint_info(ticket.addr().clone());
            }

            let conn = endpoint
                .connect(ticket.addr().clone(), iroh_blobs::ALPN)
                .await
                .map_err(|e| format!("Failed to connect for sync import: {e}"))?;

            let (bytes, _) = iroh_blobs::get::request::get_blob(conn, ticket.hash())
                .bytes_and_stats()
                .await
                .map_err(|e| format!("Failed to download sync blob: {e}"))?;

            let decoded = match key {
                Some(key) => crate::network::device_sync::decrypt_sync_bundle(&key, &bytes)?,
                None => bytes.to_vec(),
            };
            serde_json::from_slice(&decoded).map_err(|e| format!("Failed to deserialize sync package: {e}"))?
        };

        let (contacts_imported, messages_imported) = self.db.run(move |db| {
            db.import_sync_data(None, &package.contacts, &package.messages, &[])
        }).await.map_err(|error| error.to_string())?;

        Ok(ImportSyncResult {
            contacts_imported,
            messages_imported,
        })
    }

    pub fn stop(&self) {
        self.offline_watcher_cancel.store(true, Ordering::Release);
        self.outbox_notify.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh_blobs::store::mem::MemStore;

    #[tokio::test]
    async fn test_attachment_survives_process_restart_and_peer_download() {
        use iroh::{RelayMode, address_lookup::memory::MemoryLookup, endpoint::presets, protocol::Router};
        use iroh_blobs::{BlobsProtocol, store::fs::FsStore};

        const CHILD_DIRECTORY: &str = "VOXP2P_ATTACHMENT_RESTART_TEST_DIRECTORY";
        const TEST_NAME: &str = "network::file_transfer::tests::test_attachment_survives_process_restart_and_peer_download";
        const DB_KEY: [u8; 32] = [31; 32];
        if let Some(directory) = std::env::var_os(CHILD_DIRECTORY).map(PathBuf::from) {
            let db = Database::open_encrypted(directory.join("voxp2p.db"), &DB_KEY).unwrap();
            let store = FsStore::load(directory.join("blobs")).await.unwrap();
            let files = FileTransferManager::new(db, directory.clone());
            *files.blobs_store.write().await = Some(store.as_ref().clone());
            files.attach_file(directory.join("photo.png").to_str().unwrap(), None, None).await.unwrap();
            store.shutdown().await.unwrap();
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let mut contents = vec![37u8; 256 * 1024];
        contents[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        let hash = Hash::new(&contents);
        std::fs::write(directory.join("photo.png"), &contents).unwrap();
        let child = tokio::task::spawn_blocking({
            let directory = directory.to_owned();
            move || std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST_NAME, "--nocapture"])
                .env(CHILD_DIRECTORY, directory)
                .output()
                .unwrap()
        }).await.unwrap();
        assert!(child.status.success(), "{}", String::from_utf8_lossy(&child.stderr));
        std::fs::remove_file(directory.join("photo.png")).unwrap();

        let db = Database::open_encrypted(directory.join("voxp2p.db"), &DB_KEY).unwrap();
        let message = db.get_all_messages().unwrap().pop().unwrap();
        let hash_text = message.attachment_hash.unwrap();
        assert_eq!(Hash::from_str(&hash_text).unwrap(), hash);
        let reopened = FsStore::load(directory.join("blobs")).await.unwrap();
        let source = FileTransferManager::new(db, directory.to_owned());
        *source.blobs_store.write().await = Some(reopened.as_ref().clone());
        assert_eq!(source.get_attachment_preview(&hash_text, Some("photo.png")).await,
            Some(bytes_to_data_url(&contents, Some("photo.png"))));

        let publisher = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .bind_addr("127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()).unwrap()
            .bind().await.unwrap();
        let publisher_id = publisher.id();
        let address = publisher.bound_sockets().into_iter()
            .find(|address| address.is_ipv4() && address.ip().is_loopback()).unwrap();
        let router = Router::builder(publisher)
            .accept(iroh_blobs::ALPN, BlobsProtocol::new(&reopened, None)).spawn();

        let lookup = MemoryLookup::new();
        lookup.set_endpoint_info(EndpointAddr::new(publisher_id).with_ip_addr(address));
        let receiver = Endpoint::builder(presets::Minimal)
            .address_lookup(lookup)
            .relay_mode(RelayMode::Disabled)
            .bind_addr("127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()).unwrap()
            .bind().await.unwrap();
        let receiver_dir = directory.join("receiver");
        let received_store = FsStore::load(receiver_dir.join("blobs")).await.unwrap();
        let progress = Arc::new(std::sync::Mutex::new(Vec::new()));
        let events = progress.clone();
        let files = FileTransferManager::with_callbacks(
            Database::new_in_memory().unwrap(), receiver_dir.clone(),
            Some(Arc::new(move |event| events.lock().unwrap().push(event.clone()))), None, None,
        );
        files.set_endpoint_and_store(receiver.clone(), received_store.as_ref().clone(), receiver.id().to_string()).await;
        let saved = tokio::time::timeout(Duration::from_secs(30), files.download_attachment(
            &publisher_id.to_string(), &hash_text, "", Some("photo.png"),
        )).await.unwrap().unwrap();
        assert!(Path::new(&saved.saved_path).file_name().unwrap().to_string_lossy().starts_with(&hash.to_hex()));
        assert_eq!(std::fs::read(&saved.saved_path).unwrap(), contents);
        let events = progress.lock().unwrap().clone();
        assert!(events.iter().any(|event| !event.is_complete && event.bytes_downloaded > 0));
        let last = events.last().unwrap();
        assert!(last.is_complete);
        assert_eq!(last.bytes_downloaded, contents.len() as u64);

        files.clear_transport("").await;
        received_store.shutdown().await.unwrap();
        router.shutdown().await.unwrap();
        receiver.close().await;
        std::fs::remove_file(&saved.saved_path).unwrap();
        let restored = FsStore::load(receiver_dir.join("blobs")).await.unwrap();
        *files.blobs_store.write().await = Some(restored.as_ref().clone());
        let saved_again = files.download_attachment("offline", &hash_text, "", Some("photo.png")).await.unwrap();
        assert_eq!(std::fs::read(saved_again.saved_path).unwrap(), contents);
        restored.shutdown().await.unwrap();
    }

    #[test]
    fn test_hash_and_ticket() {
        let pk = PublicKey::from_bytes(&[1u8; 32]).unwrap();
        let addr = EndpointAddr::new(pk);
        let hash = Hash::from_bytes([0u8; 32]);
        let ticket = BlobTicket::new(addr, hash, BlobFormat::Raw);
        let ticket_str = ticket.to_string();
        let parsed = BlobTicket::from_str(&ticket_str).unwrap();
        assert_eq!(parsed.hash(), hash);
    }

    #[test]
    fn test_detect_mime_type() {
        assert_eq!(detect_mime_type("photo.png"), "image/png");
        assert_eq!(detect_mime_type("song.mp3"), "audio/mpeg");
        assert_eq!(detect_mime_type("doc.pdf"), "application/pdf");
        assert_eq!(detect_mime_type("archive.zip"), "application/zip");
        assert_eq!(detect_mime_type("data.bin"), "application/octet-stream");
    }

    #[tokio::test]
    async fn test_attach_file_imports_into_blobs_store() {
        let db = Database::new_in_memory().unwrap();
        let temp_dir = std::env::temp_dir().join("voxp2p_test_attach");
        tokio::fs::create_dir_all(&temp_dir).await.unwrap();
        let test_file = temp_dir.join("test_note.txt");
        tokio::fs::write(&test_file, b"Hello VoxP2P File Transfer")
            .await
            .unwrap();

        let ft = FileTransferManager::new(db.clone(), temp_dir.clone());
        let blobs_store = MemStore::new();

        *ft.blobs_store.write().await = Some(blobs_store.as_ref().clone());

        let res = ft
            .attach_file(&test_file.to_string_lossy(), Some("chat_123".to_string()), None)
            .await
            .unwrap();

        assert_eq!(res.attachment_name, "test_note.txt");
        assert_eq!(res.mime_type, "text/plain");
        assert_eq!(res.attachment_size, 26);
        assert!(!res.attachment_hash.is_empty());

        // Verify stored in DB
        let msgs = db.get_messages_for_chat("chat_123", 10).unwrap();
        assert_eq!(msgs.len(), 1);
        assert!(msgs[0].content.is_empty());
        assert_eq!(msgs[0].attachment_hash, Some(res.attachment_hash.clone()));
        assert_eq!(msgs[0].attachment_name.as_deref(), Some("test_note.txt"));

        // Cleanup
        tokio::fs::remove_dir_all(&temp_dir).await.ok();
    }

    #[tokio::test]
    async fn test_offline_queue_and_flush() {
        let db = Database::new_in_memory().unwrap();
        let temp_dir = std::env::temp_dir().join("voxp2p_test_offline");
        let ft = FileTransferManager::new(db.clone(), temp_dir);

        // Send DM when recipient is offline (no endpoint running)
        let msg = ft
            .send_direct_message("recipient_offline_node", "Offline message text", None, None)
            .await
            .unwrap();

        // Message should be saved with delivered = 0
        assert_eq!(msg.delivered, 0);

        let undelivered = db.get_undelivered_messages("recipient_offline_node").unwrap();
        assert_eq!(undelivered.len(), 1);
        assert_eq!(undelivered[0].content, "Offline message text");

        // Manually mark delivered via simulated Ack
        db.mark_message_delivered(&msg.id).unwrap();
        let remaining = db.get_undelivered_messages("recipient_offline_node").unwrap();
        assert_eq!(remaining.len(), 0);
    }

    #[tokio::test]
    async fn test_device_sync_export_and_import() {
        let db = Database::new_in_memory().unwrap();
        let temp_dir = std::env::temp_dir().join("voxp2p_test_sync");
        let ft = FileTransferManager::new(db.clone(), temp_dir);
        let blobs_store = MemStore::new();
        *ft.blobs_store.write().await = Some(blobs_store.as_ref().clone());

        // Insert contact and message
        let contact = crate::storage::models::Contact {
            node_id: "test_node_id_12345".to_string(),
            nickname: "TestContact".to_string(),
            avatar_path: None,
            custom_volume: 1.0,
            last_seen: 100,
        };
        db.insert_or_update_contact(&contact).unwrap();

        let msg = Message {
            id: "msg_sync_1".to_string(),
            chat_id: "test_node_id_12345".to_string(),
            sender_id: "local_node".to_string(),
            content: "Sync test content".to_string(),
            attachment_hash: None,
            attachment_name: None,
            timestamp: 200,
            delivered: 1,
            is_edited: 0,
        };
        db.insert_message(&msg).unwrap();

        // 1. Export sync package ticket
        let sync_ticket = ft.sync_devices().await.unwrap();
        assert_eq!(sync_ticket.contacts_count, 1);
        assert_eq!(sync_ticket.messages_count, 1);
        assert!(!sync_ticket.ticket.is_empty());

        // 2. Import into a fresh new second DB
        let db2 = Database::new_in_memory().unwrap();
        let temp_dir2 = std::env::temp_dir().join("voxp2p_test_sync2");
        let ft2 = FileTransferManager::new(db2.clone(), temp_dir2);

        let package = DeviceSyncPackage {
            source_node_id: "local_node".to_string(),
            contacts: vec![contact],
            messages: vec![msg],
            exported_at: 300,
        };
        let raw_json = serde_json::to_string(&package).unwrap();

        let import_res = ft2.import_sync_ticket(&raw_json).await.unwrap();
        assert_eq!(import_res.contacts_imported, 1);
        assert_eq!(import_res.messages_imported, 1);

        // Verify in db2
        let imported_contacts = db2.get_contacts().unwrap();
        assert_eq!(imported_contacts.len(), 1);
        assert_eq!(imported_contacts[0].nickname, "TestContact");

        let imported_msgs = db2.get_messages_for_chat("test_node_id_12345", 10).unwrap();
        assert_eq!(imported_msgs.len(), 1);
        assert_eq!(imported_msgs[0].content, "Sync test content");
    }

    #[tokio::test]
    async fn test_incoming_dm_requires_approval_and_normalizes_sender() {
        let peer_a_id = "peer_a_authenticated_node_id".to_string();
        let peer_b_id = "peer_b_local_node_id".to_string();

        let db_b = Database::new_in_memory().unwrap();
        let temp_dir_b = std::env::temp_dir().join("voxp2p_test_incoming_dm_b");
        let ft_b = FileTransferManager::new(db_b.clone(), temp_dir_b.clone());
        let handler_b = ft_b.create_dm_handler();

        // Peer A sends a DM where chat_id on the wire was B's NodeId and sender_id was spoofed
        let wire_msg = Message {
            id: "dm_a_to_b_1".to_string(),
            chat_id: peer_b_id.clone(),
            sender_id: "spoofed_sender".to_string(),
            content: "Hello B from A!".to_string(),
            attachment_hash: None,
            attachment_name: None,
            timestamp: 12345,
            delivered: 0,
            is_edited: 0,
        };

        // A room may know the profile without having approved private messages.
        db_b.handle_profile_handshake(&peer_a_id, "A", None).unwrap();
        let pending_reply = handler_b
            .handle_incoming_payload(&peer_a_id, DmPayload::DirectMessage { message: wire_msg.clone() })
            .await;
        assert!(pending_reply.is_none());
        assert!(db_b.get_message(&wire_msg.id).unwrap().is_none());
        assert_eq!(db_b.get_dm_contact_requests().unwrap(), vec![peer_a_id.clone()]);
        db_b.accept_dm_contact(&peer_a_id).unwrap();
        assert!(db_b.get_dm_contact_requests().unwrap().is_empty());

        let reply = handler_b
            .handle_incoming_payload(
                &peer_a_id,
                DmPayload::DirectMessage { message: wire_msg.clone() },
            )
            .await;

        match reply {
            Some(DmPayload::DeliveryAck { message_id }) => {
                assert_eq!(message_id, "dm_a_to_b_1");
            }
            other => panic!("Expected DeliveryAck, got {other:?}"),
        }

        // Stored message on B must have chat_id == A and sender_id == A
        let stored = db_b.get_messages_for_chat(&peer_a_id, 50).unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].chat_id, peer_a_id);
        assert_eq!(stored[0].sender_id, peer_a_id);
        assert_eq!(stored[0].delivered, 1);
        assert_eq!(stored[0].content, "Hello B from A!");

        // Must NOT be stored under peer_b_id
        assert!(db_b.get_messages_for_chat(&peer_b_id, 50).unwrap().is_empty());

        // The approved contact is available to the chat.
        let contact_a = db_b.get_contact(&peer_a_id).unwrap();
        assert!(contact_a.is_some());

        // An approved but different peer cannot edit or delete A's message.
        db_b.accept_dm_contact("peer_c_attacker").unwrap();
        handler_b
            .handle_incoming_payload(
                "peer_c_attacker",
                DmPayload::MessageEdited {
                    message_id: "dm_a_to_b_1".to_string(),
                    new_content: "Hacked!".to_string(),
                },
            )
            .await;
        assert_eq!(
            db_b.get_message("dm_a_to_b_1").unwrap().unwrap().content,
            "Hello B from A!"
        );

        handler_b
            .handle_incoming_payload(
                "peer_c_attacker",
                DmPayload::MessageDeleted {
                    message_id: "dm_a_to_b_1".to_string(),
                },
            )
            .await;
        assert!(db_b.get_message("dm_a_to_b_1").unwrap().is_some());

        // Authorized edit from peer A succeeds, and redelivery must not overwrite is_edited
        handler_b
            .handle_incoming_payload(
                &peer_a_id,
                DmPayload::MessageEdited {
                    message_id: "dm_a_to_b_1".to_string(),
                    new_content: "Edited by A".to_string(),
                },
            )
            .await;
        let _ = handler_b
            .handle_incoming_payload(
                &peer_a_id,
                DmPayload::DirectMessage { message: wire_msg },
            )
            .await;
        let after_redelivery = db_b.get_message("dm_a_to_b_1").unwrap().unwrap();
        assert_eq!(after_redelivery.content, "Edited by A");
        assert_eq!(after_redelivery.is_edited, 1);

        tokio::fs::remove_dir_all(&temp_dir_b).await.ok();
    }

    #[tokio::test]
    async fn test_burst_dm_ids_are_unique() {
        let db = Database::new_in_memory().unwrap();
        let temp_dir = std::env::temp_dir().join("voxp2p_test_burst_ids");
        let ft = FileTransferManager::new(db, temp_dir.clone());
        let mut ids = std::collections::HashSet::new();
        for _ in 0..20 {
            let msg = ft
                .send_direct_message("peer_x", "burst", None, None)
                .await
                .unwrap();
            assert!(ids.insert(msg.id), "duplicate message ID generated in burst");
        }
        tokio::fs::remove_dir_all(&temp_dir).await.ok();
    }

    #[tokio::test]
    async fn test_dm_end_to_end_online_offline_and_control_frames() {
        use iroh::address_lookup::memory::MemoryLookup;
        use iroh::endpoint::presets;
        use iroh::protocol::Router;
        use iroh::SecretKey;

        let sk_a = SecretKey::generate();
        let sk_b = SecretKey::generate();
        let id_a = sk_a.public().to_string();
        let id_b = sk_b.public().to_string();

        let lookup_a = MemoryLookup::new();
        let lookup_b = MemoryLookup::new();

        let temp_a = std::env::temp_dir().join(format!("voxp2p_test_dm_a_{}", next_message_seq()));
        let temp_b = std::env::temp_dir().join(format!("voxp2p_test_dm_b_{}", next_message_seq()));

        let db_a = Database::new_in_memory().unwrap();
        let db_b = Database::new_in_memory().unwrap();

        let ft_a = FileTransferManager::new(db_a.clone(), temp_a.clone());
        let ft_b = FileTransferManager::new(db_b.clone(), temp_b.clone());

        let ep_a = Endpoint::builder(presets::Minimal)
            .secret_key(sk_a.clone())
            .address_lookup(lookup_a.clone())
            .bind()
            .await
            .unwrap();
        ft_a.set_endpoint_and_store(ep_a.clone(), MemStore::new().as_ref().clone(), id_a.clone())
            .await;
        let router_a = Router::builder(ep_a.clone())
            .accept(DM_ALPN, ft_a.create_dm_handler())
            .spawn();
        ft_a.start_offline_queue_watcher();

        // 1. Offline send: B is not started yet -> message stays queued with delivered == 0
        let offline_msg = ft_a
            .send_direct_message(&id_b, "Queued while B is offline", None, None)
            .await
            .unwrap();
        assert_eq!(offline_msg.delivered, 0);
        assert_eq!(offline_msg.chat_id, id_b);

        tokio::time::sleep(Duration::from_millis(300)).await;
        let still_pending = db_a.get_undelivered_messages(&id_b).unwrap();
        assert_eq!(still_pending.len(), 1);
        assert_eq!(still_pending[0].delivered, 0);

        // 2. Start B's Endpoint and exchange MemoryLookup addresses
        let ep_b = Endpoint::builder(presets::Minimal)
            .secret_key(sk_b)
            .address_lookup(lookup_b.clone())
            .bind()
            .await
            .unwrap();
        ft_b.set_endpoint_and_store(ep_b.clone(), MemStore::new().as_ref().clone(), id_b.clone())
            .await;
        let router_b = Router::builder(ep_b.clone())
            .accept(DM_ALPN, ft_b.create_dm_handler())
            .spawn();
        ft_b.start_offline_queue_watcher();

        lookup_a.add_endpoint_info(ep_b.addr());
        lookup_b.add_endpoint_info(ep_a.addr());

        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while db_b.get_dm_contact_requests().unwrap().is_empty() {
            assert!(tokio::time::Instant::now() < deadline, "Expected a DM contact request");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(db_b.get_message(&offline_msg.id).unwrap().is_none());
        assert_eq!(db_a.get_message(&offline_msg.id).unwrap().unwrap().delivered, 0);
        db_b.accept_dm_contact(&id_a).unwrap();

        // Wait for A's outbox watcher to automatically deliver the offline message once backoff expires
        let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
        loop {
            let a_msg = db_a.get_message(&offline_msg.id).unwrap().unwrap();
            let b_msgs = db_b.get_messages_for_chat(&id_a, 50).unwrap();
            if a_msg.delivered == 1 && b_msgs.iter().any(|m| m.id == offline_msg.id) {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!(
                    "Timed out waiting for offline DM delivery: a_delivered={}, b_count={}",
                    a_msg.delivered,
                    b_msgs.len()
                );
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // 3. Mutual online DM (A -> B and B -> A)
        let msg_ab = ft_a
            .send_direct_message(&id_b, "Online A to B", None, None)
            .await
            .unwrap();
        let msg_ba = ft_b
            .send_direct_message(&id_a, "Online B to A", None, None)
            .await
            .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let a_ab = db_a.get_message(&msg_ab.id).unwrap().unwrap();
            let b_ba = db_b.get_message(&msg_ba.id).unwrap().unwrap();
            let b_has_ab = db_b.get_message(&msg_ab.id).unwrap();
            let a_has_ba = db_a.get_message(&msg_ba.id).unwrap();
            if a_ab.delivered == 1
                && b_ba.delivered == 1
                && b_has_ab.is_some()
                && a_has_ba.is_some()
            {
                assert_eq!(a_ab.chat_id, id_b);
                assert_eq!(b_has_ab.unwrap().chat_id, id_a);
                assert_eq!(b_ba.chat_id, id_a);
                assert_eq!(a_has_ba.unwrap().chat_id, id_b);
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("Timed out waiting for mutual online DM delivery");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        #[derive(Debug)]
        struct DelayedWrongAck(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);

        impl ProtocolHandler for DelayedWrongAck {
            async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
                let (mut send, mut recv) = conn.accept_bi().await.map_err(AcceptError::from_err)?;
                read_framed_payload(&mut recv).await.map_err(AcceptError::from_boxed)?;
                self.0.notify_one();
                self.1.notified().await;
                write_framed_payload(&mut send, &DmPayload::DeliveryAck { message_id: "wrong".to_string() })
                    .await.map_err(AcceptError::from_boxed)?;
                let _ = send.stopped().await;
                Ok(())
            }
        }

        let stalled = Endpoint::builder(presets::Minimal).bind().await.unwrap();
        let stalled_id = stalled.id().to_string();
        lookup_a.add_endpoint_info(stalled.addr());
        let stalled_started = Arc::new(tokio::sync::Notify::new());
        let release_stalled = Arc::new(tokio::sync::Notify::new());
        let stalled_router = Router::builder(stalled).accept(DM_ALPN,
            DelayedWrongAck(stalled_started.clone(), release_stalled.clone()),
        ).spawn();
        let stalled_msg = ft_a.send_direct_message(&stalled_id, "Stalled", None, None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), stalled_started.notified()).await.unwrap();

        // A newly queued edit to B is delivered while the other peer still withholds its ACK.
        ft_a.queue_message_operation(&id_b,
            DmOperation::Edit {
                message_id: msg_ab.id.clone(),
                new_content: "Online A to B (edited)".to_string(),
            },
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while db_b.get_message(&msg_ab.id).unwrap().unwrap().is_edited != 1 {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }).await.expect("B should receive the edit while the other peer is stalled");
        release_stalled.notify_one();
        tokio::time::timeout(Duration::from_secs(4), async {
            while ft_a.peer_backoff.read().await.get(&stalled_id).and_then(|state| state.next_try).is_none() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }).await.expect("Wrong ACK must put this peer into backoff");
        assert_eq!(db_a.get_message(&stalled_msg.id).unwrap().unwrap().delivered, 0);

        let edited_on_b = db_b.get_message(&msg_ab.id).unwrap().unwrap();
        assert_eq!(edited_on_b.content, "Online A to B (edited)");
        assert_eq!(edited_on_b.is_edited, 1);

        ft_a.queue_message_operation(
            &id_b,
            DmOperation::Delete {
                message_id: msg_ab.id.clone(),
            },
        )
        .await
        .unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            while db_b.get_message(&msg_ab.id).unwrap().is_some() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }).await.unwrap();

        let room = RoomSession::new("call_test".to_string(), id_a.clone(), sk_a,
            id_a.clone(), db_a.clone(), None, None);
        let invitation_json = serde_json::json!({
            "topic": {"Private": {"secret": vec![3; 32]}},
            "name": "Direct call",
            "direct_call": {"caller": ep_a.id(), "recipient": ep_b.id()},
            "bootstrap_nodes": [ep_a.addr()],
        });
        let ticket = crate::network::room::RoomTicket::from_ticket_string(&invitation_json.to_string())
            .unwrap().to_ticket_string().unwrap();
        ft_a.queue_call_ring(&id_b, ticket, &room).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while db_a.next_dm_operation(&id_b, &id_a).unwrap().is_some() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }).await.expect("Valid ring must be acknowledged");
        room.close().await;

        // Cleanup
        ft_a.stop();
        ft_b.stop();
        stalled_router.shutdown().await.unwrap();
        let _ = router_a.shutdown().await;
        let _ = router_b.shutdown().await;
        tokio::fs::remove_dir_all(&temp_a).await.ok();
        tokio::fs::remove_dir_all(&temp_b).await.ok();
    }

    #[tokio::test]
    async fn test_attach_file_bytes_and_preview() {
        let temp_dir = std::env::temp_dir().join("voxp2p_test_attach_bytes");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let db = Database::new_in_memory().unwrap();
        let ft = FileTransferManager::new(db.clone(), temp_dir.clone());
        let store = MemStore::new();
        let ep = iroh::Endpoint::builder(iroh::endpoint::presets::N0)
            .bind()
            .await
            .unwrap();
        let node_id = ep.id().to_string();
        ft.set_endpoint_and_store(ep.clone(), store.as_ref().clone(), node_id)
            .await;

        let png_bytes = b"\x89PNG\r\n\x1a\nfake_png_data".to_vec();
        let resp = ft
            .attach_file_bytes(
                "subdir/photo.png",
                png_bytes.clone(),
                Some("chat_1".to_string()),
                Some("Shared file: photo.png".to_string()),
            )
            .await
            .unwrap();

        assert_eq!(resp.attachment_name, "photo.png");
        assert_eq!(resp.attachment_size, png_bytes.len() as u64);
        assert_eq!(resp.mime_type, "image/png");
        let message = db.get_message(&resp.id).unwrap().unwrap();
        assert_eq!(message.content, "Shared file: photo.png");

        let preview = ft
            .get_attachment_preview(&resp.attachment_hash, Some(&resp.attachment_name))
            .await
            .expect("preview should exist in blobs_store");
        assert!(preview.starts_with("data:image/png;base64,"));

        // Verify disk fallback in <app_data_dir>/downloads/<filename>
        let ft_disk = FileTransferManager::new(db, temp_dir.clone());
        let downloads_dir = temp_dir.join("downloads");
        std::fs::create_dir_all(&downloads_dir).unwrap();
        std::fs::write(downloads_dir.join("photo.png"), &png_bytes).unwrap();

        let disk_preview = ft_disk
            .get_attachment_preview(&resp.attachment_hash, Some("photo.png"))
            .await
            .expect("preview should fall back to app_data_dir/downloads");
        assert_eq!(disk_preview, preview);
        std::fs::write(downloads_dir.join("photo.png"), b"different contents").unwrap();
        assert!(ft_disk.get_attachment_preview(&resp.attachment_hash, Some("photo.png")).await.is_none());

        let _ = ep.close().await;
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_resolve_download_path_avoids_cwd_relative() {
        let temp_dir = std::env::temp_dir().join("voxp2p_test_dl_path");
        let db = Database::new_in_memory().unwrap();
        let ft = FileTransferManager::new(db, temp_dir.clone());

        assert_eq!(
            ft.resolve_download_path("./downloads/pic.png", "abc123", Some("pic.png")),
            temp_dir.join("downloads").join("abc123_pic.png")
        );
        assert_eq!(
            ft.resolve_download_path("", "abc123", Some("folder/doc.pdf")),
            temp_dir.join("downloads").join("abc123_doc.pdf")
        );
        assert_eq!(
            ft.resolve_download_path("", "abc123", None),
            temp_dir.join("downloads").join("abc123")
        );

        let abs = temp_dir.join("custom").join("file.bin");
        assert_eq!(
            ft.resolve_download_path(abs.to_str().unwrap(), "abc123", Some("ignored.bin")),
            abs
        );
    }

    #[test]
    fn delivery_ack_must_match_the_requested_operation() {
        let ack = DmPayload::DeliveryAck { message_id: "message-a".into() };
        assert!(matches_delivery_ack(&ack, "message-a"));
        assert!(!matches_delivery_ack(&ack, "message-b"));
        let edit = DmPayload::MessageEdited {
            message_id: "message-a".into(),
            new_content: "edit".into(),
        };
        assert!(!matches_delivery_ack(&edit, "message-a"));
    }
}
