use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chacha20poly1305::{aead::Aead, ChaCha20Poly1305, Key, KeyInit, Nonce};
use iroh::{
    endpoint::Connection,
    PublicKey, SecretKey,
};
use qrcode::render::svg;
use qrcode::QrCode;
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::audio::AudioManager;
use crate::network::file_transfer::FileTransferManager;
use crate::network::node::{NodeAddr, NodeManager};
use crate::storage::db::Database;
use crate::storage::models::{Contact, LocalProfile, Message};

pub const SYNC_ALPN: &[u8] = b"/p2pchat/sync/2";
pub const SYNC_TIMEOUT_SECS: u64 = 120;
const MAX_SYNC_TICKET_BYTES: usize = 512;
const MAX_SYNC_PAYLOAD_BYTES: usize = 100 * 1024 * 1024;
const SYNC_IO_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceSyncTicketPayload {
    pub ticket: String,
    pub qr_svg: String,
    pub expires_in_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncBundle {
    pub profile: LocalProfile,
    pub avatar_bytes: Option<Vec<u8>>,
    pub contacts: Vec<Contact>,
    pub approved_contacts: Vec<String>,
    pub messages: Vec<Message>,
    pub exported_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceSyncImportResult {
    pub node_id: String,
    pub nickname: String,
    pub contacts_imported: usize,
    pub messages_imported: usize,
}

/// Derives a 32-byte symmetric key from the one-time token using Blake3 KDF.
pub fn derive_sync_key(token: &str) -> [u8; 32] {
    blake3::derive_key("voxp2p-sync-encryption-v1", token.as_bytes())
}

const SYNC_NONCE_LEN: usize = 12;

/// Encrypts the sync bundle with ChaCha20-Poly1305 (AEAD).
/// Layout: [12-byte random nonce] + [ciphertext with 16-byte Poly1305 tag]
pub fn encrypt_sync_bundle(key: &[u8; 32], plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let random = SecretKey::generate().to_bytes();
    let nonce = &random[..SYNC_NONCE_LEN];

    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(nonce), plaintext)
        .map_err(|_| "Failed to encrypt sync bundle".to_string())?;

    let mut result = Vec::with_capacity(SYNC_NONCE_LEN + ciphertext.len());
    result.extend_from_slice(nonce);
    result.extend_from_slice(&ciphertext);
    Ok(result)
}

/// Decrypts and authenticates the sync bundle. Fails on a wrong key or any modification.
pub fn decrypt_sync_bundle(key: &[u8; 32], payload: &[u8]) -> Result<Vec<u8>, String> {
    if payload.len() < SYNC_NONCE_LEN + 16 {
        return Err("Payload too short for decryption".to_string());
    }
    let (nonce, ciphertext) = payload.split_at(SYNC_NONCE_LEN);

    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    cipher
        .decrypt(Nonce::from_slice(nonce), ciphertext)
        .map_err(|_| "Integrity check failed: invalid tag or wrong sync key".to_string())
}

/// Generates an SVG string representation of the QR code.
pub fn generate_qr_svg(content: &str) -> Result<String, String> {
    if content.len() > MAX_SYNC_TICKET_BYTES {
        return Err("Sync ticket is too large for a reliably scannable QR code".to_string());
    }
    let code = QrCode::new(content.as_bytes())
        .map_err(|e| format!("Failed to generate QR code: {e}"))?;
    let image = code
        .render::<svg::Color>()
        .min_dimensions(260, 260)
        .dark_color(svg::Color("#0f172a"))
        .light_color(svg::Color("#ffffff"))
        .build();
    Ok(image)
}

fn make_ticket(addr: &NodeAddr, token: &[u8; 32]) -> String {
    let relay = addr.relay_urls().next().map(ToString::to_string).unwrap_or_default();
    let ip = addr.ip_addrs().find(|addr| addr.is_ipv4()).or_else(|| addr.ip_addrs().next())
        .map(ToString::to_string).unwrap_or_default();
    format!(
        "p2psync://v2/{}/{}/{}/{}",
        URL_SAFE_NO_PAD.encode(addr.id.as_bytes()),
        URL_SAFE_NO_PAD.encode(token),
        URL_SAFE_NO_PAD.encode(relay),
        ip,
    )
}

fn parse_ticket(ticket: &str) -> Result<(NodeAddr, [u8; 32]), String> {
    let invalid = || "Invalid or unsupported sync ticket".to_string();
    let ticket = ticket.trim();
    if ticket.len() > MAX_SYNC_TICKET_BYTES {
        return Err(invalid());
    }
    let parts: Vec<_> = ticket.strip_prefix("p2psync://v2/").ok_or_else(invalid)?.split('/').collect();
    let [id, token, relay, ip] = parts.as_slice() else { return Err(invalid()) };
    let decode_key = |encoded: &str| -> Result<[u8; 32], String> {
        URL_SAFE_NO_PAD.decode(encoded).map_err(|_| invalid())?.try_into().map_err(|_| invalid())
    };
    let mut addr = NodeAddr::new(PublicKey::from_bytes(&decode_key(id)?).map_err(|_| invalid())?);
    if !relay.is_empty() {
        let relay = URL_SAFE_NO_PAD.decode(relay).map_err(|_| invalid())?;
        let relay = std::str::from_utf8(&relay).map_err(|_| invalid())?;
        if !(relay.starts_with("https://") || relay.starts_with("http://")) {
            return Err(invalid());
        }
        addr = addr.with_relay_url(relay.parse().map_err(|_| invalid())?);
    }
    if !ip.is_empty() {
        addr = addr.with_ip_addr(ip.parse().map_err(|_| invalid())?);
    }
    Ok((addr, decode_key(token)?))
}

/// Dynamic sync protocol handler registered on Iroh Router for `SYNC_ALPN`.
#[derive(Clone, Default)]
pub struct DynamicSyncHandler {
    inner: Arc<RwLock<Option<Arc<SyncHostSession>>>>,
}

impl std::fmt::Debug for DynamicSyncHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DynamicSyncHandler")
    }
}

impl iroh::protocol::ProtocolHandler for DynamicSyncHandler {
    fn accept(
        &self,
        connection: Connection,
    ) -> impl std::future::Future<Output = Result<(), iroh::protocol::AcceptError>> + Send {
        let inner = self.inner.clone();
        async move {
            let session_opt = {
                let guard = inner.read().await;
                guard.clone()
            };
            if let Some(session) = session_opt {
                let _ = tokio::time::timeout(SYNC_IO_TIMEOUT, session.handle_incoming_connection(connection)).await;
            }
            Ok(())
        }
    }
}

pub struct SyncHostSession {
    pub token: [u8; 32],
    pub key: [u8; 32],
    pub expires_at: Instant,
    pub db: Database,
    pub app_data_dir: PathBuf,
    pub app_handle: Option<tauri::AppHandle>,
    pub completed: AtomicBool,
}

impl SyncHostSession {
    pub async fn handle_incoming_connection(&self, connection: Connection) {
        if self.completed.load(Ordering::Acquire) {
            return;
        }

        let (mut send, mut recv) = match connection.accept_bi().await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("Failed to accept sync bi-stream: {e}");
                return;
            }
        };

        let mut token = [0; 32];
        if recv.read_exact(&mut token).await.is_err()
            || Instant::now() >= self.expires_at
            || token != self.token
            || self.completed.swap(true, Ordering::AcqRel)
        {
            let _ = send.finish();
            return;
        }

        let Ok((Some(local_profile), contacts, messages, approved_contacts)) = self.db.run(|db| {
            Ok((db.get_local_profile()?, db.get_contacts()?, db.get_all_messages()?, db.get_approved_dm_contacts()?))
        }).await else {
            tracing::warn!("Could not read the local profile and history for sync");
            return;
        };

        let avatar_bytes = if let Some(ref hash) = local_profile.avatar_hash {
            let p = crate::network::file_transfer::avatar_file_path(&self.app_data_dir, hash);
            tokio::fs::read(p).await.ok()
        } else {
            None
        };

        let bundle = SyncBundle {
            profile: local_profile.clone(),
            avatar_bytes,
            contacts,
            approved_contacts,
            messages,
            exported_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64,
        };

        let bundle_bytes = match serde_json::to_vec(&bundle) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!("Failed to serialize sync bundle: {e}");
                return;
            }
        };

        let encrypted = match encrypt_sync_bundle(&self.key, &bundle_bytes) {
            Ok(enc) => enc,
            Err(e) => {
                tracing::warn!("Failed to encrypt sync bundle: {e}");
                return;
            }
        };
        if encrypted.len() > MAX_SYNC_PAYLOAD_BYTES
            || send.write_all(&encrypted).await.is_err()
            || send.finish().is_err()
            || !matches!(send.stopped().await, Ok(None))
        {
            return;
        }

        if let Some(ref app) = self.app_handle {
            use tauri::Emitter;
            let _ = app.emit(
                crate::ipc::events::EVENT_SYNC_HOST_COMPLETED,
                crate::ipc::events::SyncHostCompletedPayload {
                    nickname: local_profile.nickname,
                    node_id: local_profile.node_id,
                    timestamp: SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs() as i64,
                },
            );
        }
    }
}

/// Central DeviceSyncManager coordinating one-time sync host sessions and client QR import.
#[derive(Clone)]
pub struct DeviceSyncManager {
    node_manager: NodeManager,
    db: Database,
    app_data_dir: PathBuf,
    ft_manager: Arc<FileTransferManager>,
    audio_manager: Arc<AudioManager>,
    app_handle: Option<tauri::AppHandle>,
    sync_handler: DynamicSyncHandler,
    import_lock: Arc<tokio::sync::Mutex<()>>,
}

impl DeviceSyncManager {
    pub fn new(
        node_manager: NodeManager,
        db: Database,
        app_data_dir: PathBuf,
        ft_manager: Arc<FileTransferManager>,
        audio_manager: Arc<AudioManager>,
        app_handle: Option<tauri::AppHandle>,
        sync_handler: DynamicSyncHandler,
    ) -> Self {
        Self {
            node_manager,
            db,
            app_data_dir,
            ft_manager,
            audio_manager,
            app_handle,
            sync_handler,
            import_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Generates a one-time symmetric key, registers an active host listener on `SYNC_ALPN` for 120s,
    /// Generates a compact invitation with the node ID, relay and optional direct address.
    pub async fn start_device_sync_host(&self) -> Result<DeviceSyncTicketPayload, String> {
        let node_addr = self
            .node_manager
            .get_node_addr()
            .await
            .ok_or_else(|| "Node endpoint not initialized or running".to_string())?;

        let token_bytes = SecretKey::generate().to_bytes();
        let key = derive_sync_key(&URL_SAFE_NO_PAD.encode(token_bytes));
        let sync_ticket = make_ticket(&node_addr, &token_bytes);
        let qr_svg = generate_qr_svg(&sync_ticket)?;

        let session = Arc::new(SyncHostSession {
            token: token_bytes,
            key,
            expires_at: Instant::now() + Duration::from_secs(SYNC_TIMEOUT_SECS),
            db: self.db.clone(),
            app_data_dir: self.app_data_dir.clone(),
            app_handle: self.app_handle.clone(),
            completed: AtomicBool::new(false),
        });

        if let Some(previous) = self.sync_handler.inner.write().await.replace(session.clone()) {
            previous.completed.store(true, Ordering::Release);
        }

        let handler_clone = self.sync_handler.inner.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(SYNC_TIMEOUT_SECS)).await;
            let mut guard = handler_clone.write().await;
            if let Some(ref current) = *guard
                && Arc::ptr_eq(current, &session)
            {
                *guard = None;
            }
        });

        Ok(DeviceSyncTicketPayload {
            ticket: sync_ticket,
            qr_svg,
            expires_in_secs: SYNC_TIMEOUT_SECS,
        })
    }

    pub async fn stop_device_sync_host(&self, ticket: &str) -> Result<(), String> {
        let (_, token) = parse_ticket(ticket)?;
        let mut active = self.sync_handler.inner.write().await;
        if active.as_ref().is_some_and(|session| session.token == token)
            && let Some(session) = active.take()
        {
            session.completed.store(true, Ordering::Release);
        }
        Ok(())
    }

    pub async fn import_from_sync_qr(
        &self,
        qr_string: &str,
    ) -> Result<DeviceSyncImportResult, String> {
        let _import = self.import_lock.try_lock().map_err(|_| "A sync import is already running".to_string())?;
        let (addr, token) = parse_ticket(qr_string)?;
        let key = derive_sync_key(&URL_SAFE_NO_PAD.encode(token));
        let remote_id = addr.id;
        let enc_payload = tokio::time::timeout(SYNC_IO_TIMEOUT, async {
            let endpoint = self.node_manager.get_endpoint().await.ok_or("Endpoint not initialized")?;
            let conn = endpoint.connect(addr, SYNC_ALPN).await
                .map_err(|e| format!("Failed to connect to sync host: {e}"))?;
            let (mut send, mut recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
            send.write_all(&token).await.map_err(|e| e.to_string())?;
            send.finish().map_err(|e| e.to_string())?;
            recv.read_to_end(MAX_SYNC_PAYLOAD_BYTES).await.map_err(|e| e.to_string())
        }).await.map_err(|_| "Sync host timed out".to_string())??;
        if enc_payload.is_empty() {
            return Err("The sync host rejected the request. Generate a fresh QR code and try again.".to_string());
        }
        let decrypted = decrypt_sync_bundle(&key, &enc_payload)?;
        let bundle: SyncBundle = serde_json::from_slice(&decrypted)
            .map_err(|e| format!("Failed to parse sync bundle: {e}"))?;

        // Reject identities whose secret key does not belong to the advertised node id
        let key_bytes: [u8; 32] = bundle
            .profile
            .secret_key_bytes
            .as_slice()
            .try_into()
            .map_err(|_| "Synced secret key has invalid length".to_string())?;
        let derived_node_id = SecretKey::from_bytes(&key_bytes).public().to_string();
        if derived_node_id != bundle.profile.node_id || remote_id.to_string() != derived_node_id {
            return Err("Synced identity does not match its node id".to_string());
        }

        // The avatar is content-addressed. A failed database import can leave an unused cache entry.
        if let (Some(hash), Some(bytes)) =
            (&bundle.profile.avatar_hash, &bundle.avatar_bytes)
        {
            if hash.parse::<iroh_blobs::Hash>().ok() != Some(iroh_blobs::Hash::new(bytes)) {
                return Err("Synced avatar does not match its hash".to_string());
            }
            let p = crate::network::file_transfer::avatar_file_path(&self.app_data_dir, hash);
            if let Some(parent) = p.parent() {
                tokio::fs::create_dir_all(parent).await.map_err(|e| e.to_string())?;
            }
            tokio::fs::write(p, bytes).await.map_err(|e| e.to_string())?;
        }

        let new_node_id = bundle.profile.node_id.clone();
        let new_nickname = bundle.profile.nickname.clone();
        let (contacts_imported, messages_imported) = self.db.run(move |db| {
            db.import_sync_data(Some(&bundle.profile), &bundle.contacts, &bundle.messages, &bundle.approved_contacts)
        }).await.map_err(|e| format!("Failed to import profile and history: {e}"))?;

        // 5. Reload NodeManager identity
        self.ft_manager.clear_transport(&new_node_id).await;
        let reload = self.node_manager.reload_identity().await;
        if let (Some(ep), Some(store)) = (
            self.node_manager.get_endpoint().await,
            self.node_manager.get_blobs_store().await,
        ) {
            self.ft_manager
                .set_endpoint_and_store(ep, store, new_node_id.clone())
                .await;
        }
        self.audio_manager.set_local_node_id(&new_node_id);

        // 6. Notify frontend
        if let Some(ref app) = self.app_handle {
            use tauri::Emitter;
            let _ = app.emit(
                crate::ipc::events::EVENT_SYNC_IMPORT_COMPLETED,
                crate::ipc::events::SyncImportCompletedPayload {
                    node_id: new_node_id.clone(),
                    nickname: new_nickname.clone(),
                    contacts_imported,
                    messages_imported,
                },
            );
        }

        reload.map_err(|error| format!("Profile and history were saved. Restart VoxP2P to reconnect: {error}"))?;
        Ok(DeviceSyncImportResult {
            node_id: new_node_id,
            nickname: new_nickname,
            contacts_imported,
            messages_imported,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sync_crypto_roundtrip() {
        let token = "test_one_time_token_1234567890abcdef";
        let key = derive_sync_key(token);

        let data = b"Hello VoxP2P sync payload test string with contacts and messages!";
        let encrypted = encrypt_sync_bundle(&key, data).unwrap();
        assert_ne!(&encrypted[SYNC_NONCE_LEN..], data);

        let decrypted = decrypt_sync_bundle(&key, &encrypted).unwrap();
        assert_eq!(decrypted, data);

        // Wrong key must fail decryption
        let wrong_key = derive_sync_key("wrong_token");
        assert!(decrypt_sync_bundle(&wrong_key, &encrypted).is_err());

        // Any modification of the ciphertext must be detected
        let mut tampered = encrypted.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        assert!(decrypt_sync_bundle(&key, &tampered).is_err());
    }

    #[test]
    fn test_qr_svg_generation() {
        let addr = NodeAddr::new(SecretKey::generate().public())
            .with_relay_url("https://relay.example.com/".parse().unwrap())
            .with_ip_addr("127.0.0.1:1234".parse().unwrap());
        let token = [24; 32];
        let ticket = make_ticket(&addr, &token);
        assert_eq!(parse_ticket(&ticket).unwrap(), (addr, token));
        assert!(parse_ticket(&format!("{ticket}/extra")).is_err());
        assert!(generate_qr_svg(&"x".repeat(MAX_SYNC_TICKET_BYTES + 1)).is_err());
        let svg = generate_qr_svg(&ticket).unwrap();
        assert!(svg.contains("<svg"));
        assert!(svg.contains("</svg>"));
    }

    #[tokio::test]
    async fn test_qr_import_uses_imported_identity_after_reopening_database() {
        use iroh::{Endpoint, RelayMode, endpoint::presets, protocol::Router};

        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().to_path_buf();
        let host_db = Database::new_in_memory().unwrap();
        let host = NodeManager::new(host_db.clone(), directory.join("host")).unwrap();
        let host_key = host.get_secret_key().await;
        let host_id = host_key.public().to_string();
        let approved = SecretKey::generate().public().to_string();
        host_db.accept_dm_contact(&approved).unwrap();
        host_db.insert_or_update_contact(&Contact {
            node_id: approved.clone(),
            nickname: "Sync contact".into(),
            avatar_path: None,
            custom_volume: 1.0,
            last_seen: 0,
        }).unwrap();
        host_db.insert_message(&Message {
            id: "sync-message".into(),
            chat_id: approved.clone(),
            sender_id: host_id.clone(),
            content: "Synced chat history".into(),
            attachment_hash: None,
            attachment_name: None,
            timestamp: 100,
            delivered: 1,
            is_edited: 0,
        }).unwrap();
        let handler = DynamicSyncHandler::default();
        let endpoint = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .secret_key(host_key)
            .bind_addr("127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap())
            .unwrap()
            .bind().await.unwrap();
        let addr = NodeAddr::new(endpoint.id()).with_ip_addr(
            endpoint.bound_sockets().into_iter()
                .find(|addr| addr.is_ipv4() && addr.ip().is_loopback()).unwrap(),
        );
        let router = Router::builder(endpoint).accept(SYNC_ALPN, handler.clone()).spawn();

        let path = directory.join("voxp2p.db");
        let token = [42; 32];
        let session = Arc::new(SyncHostSession {
            token,
            key: derive_sync_key(&URL_SAFE_NO_PAD.encode(token)),
            expires_at: Instant::now() + SYNC_IO_TIMEOUT,
            db: host_db,
            app_data_dir: directory.clone(),
            app_handle: None,
            completed: AtomicBool::new(false),
        });
        *handler.inner.write().await = Some(session.clone());

        let db_key = [21; 32];
        {
            let db = Database::open_encrypted(&path, &db_key).unwrap();
            let recipient = NodeManager::new(db.clone(), directory.clone()).unwrap();
            assert_ne!(recipient.get_node_id().await, host_id);
            recipient.start().await.unwrap();
            let files = FileTransferManager::new(db.clone(), directory.clone());
            let audio = AudioManager::with_callback(db.clone(), None);
            let manager = DeviceSyncManager::new(
                recipient.clone(), db.clone(), directory.clone(), files, audio, None,
                handler.clone(),
            );
            manager.stop_device_sync_host(&make_ticket(&addr, &[12; 32])).await.unwrap();
            assert!(!session.completed.load(Ordering::Acquire));
            let result = manager.import_from_sync_qr(&make_ticket(&addr, &token)).await.unwrap();
            assert_eq!(result.node_id, host_id);
            assert_eq!(result.contacts_imported, 1);
            assert_eq!(result.messages_imported, 1);
            assert!(session.completed.load(Ordering::Acquire));
            assert!(db.dm_contact_accepted(&approved).unwrap());
            assert_eq!(recipient.get_endpoint().await.unwrap().id().to_string(), host_id);
            manager.stop_device_sync_host(&make_ticket(&addr, &token)).await.unwrap();
            assert!(handler.inner.read().await.is_none());
            recipient.stop().await;
        }
        {
            let reopened = Database::open_encrypted(&path, &db_key).unwrap();
            assert_eq!(reopened.get_contact(&approved).unwrap().unwrap().nickname, "Sync contact");
            let message = reopened.get_message("sync-message").unwrap().unwrap();
            assert_eq!(message.chat_id, approved);
            assert_eq!(message.content, "Synced chat history");
            let restarted = NodeManager::new(reopened, directory.clone()).unwrap();
            assert_eq!(restarted.get_node_id().await, host_id);
        }
        router.shutdown().await.unwrap();
    }
}
