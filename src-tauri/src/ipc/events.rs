use serde::{Deserialize, Serialize};
use crate::storage::models::ChatMessage;

pub const EVENT_AUDIO_LEVELS: &str = "audio://levels";
pub const EVENT_LOCAL_INPUT_LEVEL: &str = "audio://local-input-level";

pub const EVENT_CHAT_MESSAGE: &str = "voxp2p://chat-message";
pub const EVENT_CHAT_MESSAGE_DELIVERED: &str = "chat://message-delivered";
pub const EVENT_CHAT_MESSAGE_EDITED: &str = "chat://message-edited";
pub const EVENT_CHAT_MESSAGE_DELETED: &str = "chat://message-deleted";
pub const EVENT_CALL_INCOMING_RING: &str = "call://incoming-ring";
pub const EVENT_TRANSFER_PROGRESS: &str = "transfer://progress";
pub const EVENT_HOST_CHANGED: &str = "room://host-changed";
pub const EVENT_PEERS_UPDATED: &str = "room://peers-updated";
pub const EVENT_SYNC_HOST_COMPLETED: &str = "sync://host-completed";
pub const EVENT_SYNC_IMPORT_COMPLETED: &str = "sync://import-completed";
pub const EVENT_NODE_STATUS_CHANGED: &str = "node://status-changed";
pub const EVENT_MUTE_TOGGLED: &str = "audio://mute-toggled";
pub const EVENT_DEAFEN_TOGGLED: &str = "audio://deafen-toggled";
pub const EVENT_ROOM_LEFT: &str = "room://left";
pub const EVENT_PROFILE_UPDATED: &str = "profile://updated";
pub const EVENT_CONTACTS_UPDATED: &str = "contacts://updated";
pub const EVENT_DM_CONTACT_REQUESTS_UPDATED: &str = "dm-contact-requests://updated";
pub const EVENT_AVATAR_DOWNLOADED: &str = "avatar://downloaded";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalInputLevelPayload {
    pub db: f32,
    pub percent: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessagePayload {
    pub message: ChatMessage,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageDeliveredPayload {
    pub message_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageEditedPayload {
    pub message_id: String,
    pub new_content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageDeletedPayload {
    pub message_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectCallRingPayload {
    pub caller_id: String,
    pub room_ticket: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferProgressPayload {
    pub hash: String,
    pub percent: f32,
    pub bytes_downloaded: u64,
    pub total_bytes: u64,
    pub is_complete: bool,
}


#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostChangedPayload {
    pub room_id: String,
    pub old_host_id: String,
    pub new_host_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncHostCompletedPayload {
    pub nickname: String,
    pub node_id: String,
    pub timestamp: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncImportCompletedPayload {
    pub node_id: String,
    pub nickname: String,
    pub contacts_imported: usize,
    pub messages_imported: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayStatusInfo {
    pub url: String,
    pub is_connected: bool,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NodeNetworkStatus {
    pub status: String,
    pub is_online: bool,
    pub relay_connected: bool,
    pub home_relay_url: Option<String>,
    pub direct_addrs: Vec<String>,
    pub relays: Vec<RelayStatusInfo>,
    pub last_error: Option<String>,
}

impl Default for NodeNetworkStatus {
    fn default() -> Self {
        Self {
            status: "Stopped".to_string(),
            is_online: false,
            relay_connected: false,
            home_relay_url: None,
            direct_addrs: Vec::new(),
            relays: Vec::new(),
            last_error: None,
        }
    }
}
