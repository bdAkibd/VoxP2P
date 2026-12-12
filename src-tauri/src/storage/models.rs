use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalProfile {
    pub node_id: String,
    pub secret_key_bytes: Vec<u8>,
    pub nickname: String,
    pub avatar_hash: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Contact {
    pub node_id: String,
    pub nickname: String,
    pub avatar_path: Option<String>,
    pub custom_volume: f64,
    pub last_seen: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub id: String,
    pub chat_id: String,
    pub sender_id: String,
    pub content: String,
    pub attachment_hash: Option<String>,
    pub attachment_name: Option<String>,
    pub timestamp: i64,
    pub delivered: i32,
    #[serde(default)]
    pub is_edited: i32,
}

pub type ChatMessage = Message;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum DmOperation {
    Edit { message_id: String, new_content: String },
    Delete { message_id: String },
    Ring { room_ticket: String, expires_at_ms: i64 },
}

impl DmOperation {
    pub fn message_id(&self) -> Option<&str> {
        match self {
            Self::Edit { message_id, .. } | Self::Delete { message_id } => Some(message_id),
            Self::Ring { .. } => None,
        }
    }

    pub fn expires_at_ms(&self) -> Option<i64> {
        match self {
            Self::Ring { expires_at_ms, .. } => Some(*expires_at_ms),
            _ => None,
        }
    }
}
