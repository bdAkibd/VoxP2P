use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use rusqlite::{params, Connection, OptionalExtension, Result};
use crate::storage::models::{Contact, DmOperation, LocalProfile, Message};

pub(crate) enum IncomingOperation {
    Applied,
    AlreadyHandled,
    Unauthorized,
}

#[derive(Clone)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
    async_access: Arc<tokio::sync::Semaphore>,
}

fn access_error(code: i32, message: impl Into<String>) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), Some(message.into()))
}

/// Applies the raw key with `PRAGMA key = "x'<hex>'"` and verifies it with a real read.
/// SQLCipher only checks the key when pages are read, so the probe query is mandatory.
fn apply_sqlcipher_key(conn: &Connection, key: &[u8; 32]) -> Result<()> {
    let hex = data_encoding::HEXLOWER.encode(key);
    conn.execute_batch(&format!("PRAGMA key = \"x'{hex}'\";"))?;
    conn.query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get::<_, i64>(0))?;
    Ok(())
}

impl Database {
    /// Detects the standard header left by development builds that used plain SQLite.
    pub fn has_plaintext_header(path: &Path) -> std::io::Result<bool> {
        use std::{fs::File, io::{ErrorKind, Read}};

        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        let mut header = [0; 16];
        match file.read_exact(&mut header) {
            Ok(()) => Ok(&header == b"SQLite format 3\0"),
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub fn new_in_memory() -> Result<Self> {
        Self::from_connection(Connection::open_in_memory()?)
    }

    /// Opens an encrypted database and verifies WAL before making it available.
    pub fn open_encrypted<P: AsRef<Path>>(path: P, key: &[u8; 32]) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        apply_sqlcipher_key(&conn, key)?;
        let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(access_error(rusqlite::ffi::SQLITE_ERROR, format!("Expected WAL journal mode, got {mode}")));
        }
        Self::from_connection(conn)
    }

    fn from_connection(mut conn: Connection) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;")?;
        super::migrations::migrate(&mut conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            async_access: Arc::new(tokio::sync::Semaphore::new(1)),
        })
    }

    fn connection(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn.lock().map_err(|_| access_error(rusqlite::ffi::SQLITE_ABORT, "Database lock poisoned"))
    }

    pub(crate) async fn run<T, F>(&self, query: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Self) -> Result<T> + Send + 'static,
    {
        // Queue asynchronous callers before they occupy blocking-pool threads.
        let permit = self.async_access.clone().acquire_owned().await
            .map_err(|error| access_error(rusqlite::ffi::SQLITE_ABORT, error.to_string()))?;
        let db = self.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            query(&db)
        }).await.map_err(|error| access_error(rusqlite::ffi::SQLITE_ABORT, error.to_string()))?
    }

    // --- Local Profile CRUD ---

    pub fn get_local_profile(&self) -> Result<Option<LocalProfile>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT node_id, secret_key_bytes, nickname, avatar_hash FROM local_profile ORDER BY rowid DESC LIMIT 1",
        )?;
        let profile = stmt
            .query_row([], |row| {
                Ok(LocalProfile {
                    node_id: row.get(0)?,
                    secret_key_bytes: row.get(1)?,
                    nickname: row.get(2)?,
                    avatar_hash: row.get(3)?,
                })
            })
            .optional()?;
        Ok(profile)
    }

    pub fn save_local_profile(&self, profile: &LocalProfile) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            "INSERT OR REPLACE INTO local_profile (node_id, secret_key_bytes, nickname, avatar_hash)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                profile.node_id,
                profile.secret_key_bytes,
                profile.nickname,
                profile.avatar_hash
            ],
        )?;
        Ok(())
    }

    /// Replaces the single local identity row atomically, so no stale identity survives an import.
    pub fn replace_local_profile(&self, profile: &LocalProfile) -> Result<()> {
        self.import_sync_data(Some(profile), &[], &[], &[])?;
        Ok(())
    }

    /// Commits the identity and history together. Local records win on conflicts.
    pub fn import_sync_data(
        &self,
        profile: Option<&LocalProfile>,
        contacts: &[Contact],
        messages: &[Message],
        approved_contacts: &[String],
    ) -> Result<(usize, usize)> {
        let mut conn = self.connection()?;
        let tx = conn.transaction()?;
        if let Some(profile) = profile {
            tx.execute("DELETE FROM local_profile", [])?;
            tx.execute(
                "INSERT INTO local_profile (node_id, secret_key_bytes, nickname, avatar_hash)
                 VALUES (?1, ?2, ?3, ?4)",
                params![profile.node_id, profile.secret_key_bytes, profile.nickname, profile.avatar_hash],
            )?;
        }
        let mut contacts_imported = 0;
        {
            let mut insert = tx.prepare(
                "INSERT INTO contacts (node_id, nickname, avatar_path, custom_volume, last_seen)
                 VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(node_id) DO NOTHING",
            )?;
            for contact in contacts {
                contacts_imported += insert.execute(params![
                    contact.node_id, contact.nickname, contact.avatar_path, contact.custom_volume, contact.last_seen
                ])?;
            }
        }
        let mut messages_imported = 0;
        for message in messages {
            messages_imported += usize::from(Self::insert_missing_message(&tx, message)?);
        }
        {
            let mut approve = tx.prepare(
                "INSERT INTO dm_contact_state (node_id, state)
                 SELECT node_id, 1 FROM contacts WHERE node_id = ?1
                 ON CONFLICT(node_id) DO NOTHING",
            )?;
            for node_id in approved_contacts {
                approve.execute([node_id])?;
            }
        }
        tx.commit()?;
        Ok((contacts_imported, messages_imported))
    }

    pub fn update_profile(&self, nickname: &str, avatar_hash: Option<&str>) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            "UPDATE local_profile SET nickname = ?1, avatar_hash = ?2",
            params![nickname, avatar_hash],
        )?;
        Ok(())
    }

    // --- Contacts CRUD ---

    pub fn insert_or_update_contact(&self, contact: &Contact) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            "INSERT OR REPLACE INTO contacts (node_id, nickname, avatar_path, custom_volume, last_seen)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                contact.node_id,
                contact.nickname,
                contact.avatar_path,
                contact.custom_volume,
                contact.last_seen
            ],
        )?;
        Ok(())
    }

    /// Handles profile handshake from a peer: auto-updates or creates a contact entry in SQLite.
    /// Preserves user custom volume setting if the contact already exists.
    pub fn handle_profile_handshake(
        &self,
        peer_node_id: &str,
        nickname: &str,
        avatar_hash: Option<&str>,
    ) -> Result<Contact> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        let existing = self.get_contact(peer_node_id)?;
        let custom_volume = existing.as_ref().map(|c| c.custom_volume).unwrap_or(1.0);

        let final_nickname = if nickname.trim().is_empty() {
            if let Some(ref ex) = existing {
                ex.nickname.clone()
            } else {
                let short_id: String = peer_node_id.chars().take(4).collect();
                format!("Peer_{}", short_id)
            }
        } else {
            nickname.trim().to_string()
        };

        let final_avatar = if avatar_hash.is_some() {
            avatar_hash.map(|s| s.to_string())
        } else if let Some(ref ex) = existing {
            ex.avatar_path.clone()
        } else {
            None
        };

        let contact = Contact {
            node_id: peer_node_id.to_string(),
            nickname: final_nickname,
            avatar_path: final_avatar,
            custom_volume,
            last_seen: now,
        };

        self.insert_or_update_contact(&contact)?;
        Ok(contact)
    }

    pub fn get_contacts(&self) -> Result<Vec<Contact>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT node_id, nickname, avatar_path, custom_volume, last_seen
             FROM contacts
             ORDER BY nickname ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(Contact {
                node_id: row.get(0)?,
                nickname: row.get(1)?,
                avatar_path: row.get(2)?,
                custom_volume: row.get(3)?,
                last_seen: row.get(4)?,
            })
        })?;

        let mut contacts = Vec::new();
        for contact in rows {
            contacts.push(contact?);
        }
        Ok(contacts)
    }

    pub fn get_contact(&self, node_id: &str) -> Result<Option<Contact>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT node_id, nickname, avatar_path, custom_volume, last_seen
             FROM contacts
             WHERE node_id = ?1",
        )?;
        let contact = stmt
            .query_row(params![node_id], |row| {
                Ok(Contact {
                    node_id: row.get(0)?,
                    nickname: row.get(1)?,
                    avatar_path: row.get(2)?,
                    custom_volume: row.get(3)?,
                    last_seen: row.get(4)?,
                })
            })
            .optional()?;
        Ok(contact)
    }

    pub fn delete_contact(&self, node_id: &str) -> Result<()> {
        let mut conn = self.connection()?;
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM contacts WHERE node_id = ?1", params![node_id])?;
        tx.execute("DELETE FROM dm_contact_state WHERE node_id = ?1 AND state = 1", params![node_id])?;
        tx.execute("DELETE FROM pending_ops WHERE peer_id = ?1", params![node_id])?;
        tx.execute("DELETE FROM messages WHERE chat_id = ?1 AND delivered = 0", params![node_id])?;
        tx.commit()
    }

    pub fn accept_dm_contact(&self, node_id: &str) -> Result<bool> {
        let mut conn = self.connection()?;
        let tx = conn.transaction()?;
        let nickname = format!("Peer_{}", node_id.chars().take(4).collect::<String>());
        tx.execute(
            "INSERT INTO contacts (node_id, nickname, last_seen) VALUES (?1, ?2, 0)
             ON CONFLICT(node_id) DO NOTHING",
            params![node_id, nickname],
        )?;
        let changed = tx.execute(
            "INSERT INTO dm_contact_state (node_id, state) VALUES (?1, 1)
             ON CONFLICT(node_id) DO UPDATE SET state = 1 WHERE dm_contact_state.state != 1",
            params![node_id],
        )?;
        tx.commit()?;
        Ok(changed != 0)
    }

    pub fn dm_contact_accepted(&self, node_id: &str) -> Result<bool> {
        let conn = self.connection()?;
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM dm_contact_state WHERE node_id = ?1 AND state = 1)",
            params![node_id],
            |row| row.get(0),
        )
    }

    pub fn record_dm_contact_request(&self, node_id: &str) -> Result<bool> {
        let conn = self.connection()?;
        let inserted = conn.execute(
            "INSERT INTO dm_contact_state (node_id, state)
             SELECT ?1, 0 WHERE
               NOT EXISTS(SELECT 1 FROM app_settings WHERE key = 'dm_contacts_only' AND value = 'true')
               AND (SELECT count(*) FROM dm_contact_state WHERE state = 0) < 128
             ON CONFLICT(node_id) DO NOTHING",
            params![node_id],
        )?;
        Ok(inserted != 0)
    }

    pub fn get_dm_contact_requests(&self) -> Result<Vec<String>> {
        self.get_dm_contact_ids_by_state(0)
    }

    pub fn get_approved_dm_contacts(&self) -> Result<Vec<String>> {
        self.get_dm_contact_ids_by_state(1)
    }

    fn get_dm_contact_ids_by_state(&self, state: i32) -> Result<Vec<String>> {
        let conn = self.connection()?;
        let mut query = conn.prepare("SELECT node_id FROM dm_contact_state WHERE state = ?1 ORDER BY rowid")?;
        query.query_map([state], |row| row.get(0))?.collect()
    }

    pub fn dismiss_dm_contact_request(&self, node_id: &str) -> Result<()> {
        let conn = self.connection()?;
        conn.execute("UPDATE dm_contact_state SET state = -1 WHERE node_id = ?1 AND state = 0", params![node_id])?;
        Ok(())
    }

    pub fn update_contact_volume(&self, node_id: &str, volume: f64) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            "UPDATE contacts SET custom_volume = ?1 WHERE node_id = ?2",
            params![volume, node_id],
        )?;
        Ok(())
    }

    pub fn update_contact_last_seen(&self, node_id: &str, timestamp: i64) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            "UPDATE contacts SET last_seen = ?1 WHERE node_id = ?2",
            params![timestamp, node_id],
        )?;
        Ok(())
    }

    // --- Messages CRUD ---

    pub fn insert_message(&self, message: &Message) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            "INSERT OR REPLACE INTO messages (id, chat_id, sender_id, content, attachment_hash, attachment_name, timestamp, delivered, is_edited)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                message.id,
                message.chat_id,
                message.sender_id,
                message.content,
                message.attachment_hash,
                message.attachment_name,
                message.timestamp,
                message.delivered,
                message.is_edited
            ],
        )?;
        Ok(())
    }

    /// Inserts a message only if its `id` does not already exist (`INSERT OR IGNORE`),
    /// preserving local state such as `is_edited` on duplicate deliveries.
    /// Returns `true` if a new row was inserted, `false` if it already existed.
    pub fn insert_message_if_absent(&self, message: &Message) -> Result<bool> {
        let conn = self.connection()?;
        Self::insert_missing_message(&conn, message)
    }

    /// Returns None for an ID already owned by a different chat/author.
    pub(crate) fn receive_dm_message(&self, message: &Message) -> Result<Option<bool>> {
        let conn = self.connection()?;
        let tx = conn.unchecked_transaction()?;
        let deleted: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM dm_delete_tombstones WHERE peer_id = ?1 AND message_id = ?2)",
            params![message.sender_id, message.id], |row| row.get(0),
        )?;
        let result = if deleted {
            Some(false)
        } else if Self::insert_missing_message(&tx, message)? {
            Some(true)
        } else {
            tx.query_row(
                "SELECT 0 FROM messages WHERE id = ?1 AND sender_id = ?2 AND chat_id = ?3",
                params![message.id, message.sender_id, message.chat_id], |row| row.get(0),
            ).optional()?
        };
        tx.commit()?;
        Ok(result)
    }

    pub(crate) fn queue_dm_operation(
        &self, id: &str, peer: &str, author: &str, operation: &DmOperation,
    ) -> Result<bool> {
        let payload = serde_json::to_string(operation)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let conn = self.connection()?;
        let tx = conn.unchecked_transaction()?;
        match operation {
            DmOperation::Edit { message_id, new_content } => {
                if tx.execute(
                    "UPDATE messages SET content = ?1, is_edited = 1
                     WHERE id = ?2 AND chat_id = ?3 AND sender_id = ?4",
                    params![new_content, message_id, peer, author],
                )? == 0 {
                    return Ok(false);
                }
            }
            DmOperation::Delete { message_id } => {
                if tx.execute("DELETE FROM messages WHERE id = ?1 AND chat_id = ?2 AND sender_id = ?3",
                    params![message_id, peer, author],
                )? == 0 {
                    return Ok(false);
                }
                tx.execute(
                    "DELETE FROM pending_ops WHERE author_id = ?1 AND peer_id = ?2 AND message_id = ?3",
                    params![author, peer, message_id],
                )?;
            }
            DmOperation::Ring { .. } => {
                tx.execute("DELETE FROM pending_ops WHERE author_id = ?1 AND peer_id = ?2 AND expires_at_ms IS NOT NULL",
                    params![author, peer],
                )?;
            }
        }
        tx.execute(
            "INSERT INTO pending_ops(id, peer_id, author_id, payload, message_id, expires_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, peer, author, payload, operation.message_id(), operation.expires_at_ms()],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub(crate) fn receive_dm_operation(&self, peer: &str, id: &str, operation: &DmOperation) -> Result<IncomingOperation> {
        let conn = self.connection()?;
        let tx = conn.unchecked_transaction()?;
        if tx.execute(
            "INSERT INTO dm_op_receipts(peer_id, op_id, expires_at_ms) VALUES (?1, ?2, ?3)
             ON CONFLICT(peer_id, op_id) DO NOTHING",
            params![peer, id, operation.expires_at_ms()],
        )? == 0 {
            return Ok(IncomingOperation::AlreadyHandled);
        }
        if let Some(message_id) = operation.message_id() {
            let owner = tx.query_row("SELECT sender_id, chat_id FROM messages WHERE id = ?1",
                params![message_id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            ).optional()?;
            if owner.as_ref().is_some_and(|(author, chat)| author != peer || chat != peer) {
                return Ok(IncomingOperation::Unauthorized);
            }
            match operation {
                DmOperation::Edit { new_content, .. } => {
                    tx.execute("UPDATE messages SET content = ?1, is_edited = 1 WHERE id = ?2",
                        params![new_content, message_id])?;
                }
                DmOperation::Delete { .. } => {
                    tx.execute("DELETE FROM messages WHERE id = ?1", params![message_id])?;
                    tx.execute("INSERT OR IGNORE INTO dm_delete_tombstones (peer_id, message_id) VALUES (?1, ?2)",
                        params![peer, message_id])?;
                }
                DmOperation::Ring { .. } => {}
            }
            if owner.is_none() {
                tx.commit()?;
                return Ok(IncomingOperation::AlreadyHandled);
            }
        }
        tx.commit()?;
        Ok(IncomingOperation::Applied)
    }

    pub(crate) fn outbox_peers(&self, author: &str, now: i64) -> Result<Vec<String>> {
        let conn = self.connection()?;
        conn.execute("DELETE FROM pending_ops WHERE expires_at_ms <= ?1", params![now])?;
        conn.execute("DELETE FROM dm_op_receipts WHERE expires_at_ms <= ?1", params![now])?;
        let mut stmt = conn.prepare(
            "SELECT peer_id FROM pending_ops WHERE author_id = ?1
             UNION SELECT chat_id FROM messages WHERE sender_id = ?1 AND delivered = 0",
        )?;
        stmt.query_map(params![author], |row| row.get(0))?.collect()
    }

    pub(crate) fn next_dm_operation(&self, peer: &str, author: &str) -> Result<Option<(String, String)>> {
        let conn = self.connection()?;
        conn.query_row(
            "SELECT id, payload FROM pending_ops
             WHERE peer_id = ?1 AND author_id = ?2 AND (
                 message_id IS NULL OR NOT EXISTS (
                     SELECT 1 FROM messages WHERE id = pending_ops.message_id AND delivered = 0
                 )
             )
             ORDER BY expires_at_ms IS NULL, seq LIMIT 1",
            params![peer, author], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()
    }

    pub(crate) fn finish_dm_operation(&self, id: &str) -> Result<()> {
        let conn = self.connection()?;
        conn.execute("DELETE FROM pending_ops WHERE id = ?1", params![id])?;
        Ok(())
    }

    fn insert_missing_message(conn: &Connection, message: &Message) -> Result<bool> {
        let rows = conn.execute(
            "INSERT INTO messages (id, chat_id, sender_id, content, attachment_hash, attachment_name, timestamp, delivered, is_edited)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) ON CONFLICT(id) DO NOTHING",
            params![
                message.id,
                message.chat_id,
                message.sender_id,
                message.content,
                message.attachment_hash,
                message.attachment_name,
                message.timestamp,
                message.delivered,
                message.is_edited
            ],
        )?;
        Ok(rows > 0)
    }

    pub fn get_messages_for_chat(&self, chat_id: &str, limit: usize) -> Result<Vec<Message>> {
        self.get_messages_page(chat_id, limit, None, None)
    }

    pub fn get_messages_page(
        &self, chat_id: &str, limit: usize, before_timestamp: Option<i64>, before_id: Option<&str>,
    ) -> Result<Vec<Message>> {
        let conn = self.connection()?;
        let predicate = match (before_timestamp, before_id) {
            (Some(_), Some(_)) => "AND (timestamp, id) < (?3, ?4)",
            (Some(_), None) => "AND timestamp < ?3",
            _ => "",
        };
        let mut stmt = conn.prepare(&format!(
            "SELECT id, chat_id, sender_id, content, attachment_hash, attachment_name,
                    timestamp, delivered, is_edited FROM messages
             WHERE chat_id = ?1 {predicate}
             ORDER BY timestamp DESC, id DESC LIMIT ?2"
        ))?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let args = params![chat_id, limit, before_timestamp, before_id];
        let rows = stmt.query_map(&args[..stmt.parameter_count()], |row| {
            Ok(Message {
                id: row.get(0)?,
                chat_id: row.get(1)?,
                sender_id: row.get(2)?,
                content: row.get(3)?,
                attachment_hash: row.get(4)?,
                attachment_name: row.get(5)?,
                timestamp: row.get(6)?,
                delivered: row.get(7)?,
                is_edited: row.get::<_, Option<i32>>(8)?.unwrap_or(0),
            })
        })?;

        let mut messages = Vec::new();
        for msg in rows {
            messages.push(msg?);
        }
        messages.reverse();
        Ok(messages)
    }

    pub fn get_message(&self, message_id: &str) -> Result<Option<Message>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, sender_id, content, attachment_hash, attachment_name, timestamp, delivered, is_edited
             FROM messages
             WHERE id = ?1",
        )?;
        let msg = stmt
            .query_row(params![message_id], |row| {
                Ok(Message {
                    id: row.get(0)?,
                    chat_id: row.get(1)?,
                    sender_id: row.get(2)?,
                    content: row.get(3)?,
                    attachment_hash: row.get(4)?,
                    attachment_name: row.get(5)?,
                    timestamp: row.get(6)?,
                    delivered: row.get(7)?,
                    is_edited: row.get::<_, Option<i32>>(8)?.unwrap_or(0),
                })
            })
            .optional()?;
        Ok(msg)
    }

    pub(crate) fn edit_authored_message(&self, id: &str, chat: &str, author: &str, content: &str) -> Result<bool> {
        Ok(self.connection()?.execute(
            "UPDATE messages SET content = ?4, is_edited = 1 WHERE id = ?1 AND chat_id = ?2 AND sender_id = ?3",
            params![id, chat, author, content],
        )? != 0)
    }

    pub(crate) fn delete_authored_message(&self, id: &str, chat: &str, author: &str) -> Result<bool> {
        Ok(self.connection()?.execute(
            "DELETE FROM messages WHERE id = ?1 AND chat_id = ?2 AND sender_id = ?3",
            params![id, chat, author],
        )? != 0)
    }

    pub fn mark_message_delivered(&self, message_id: &str) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            "UPDATE messages SET delivered = 1 WHERE id = ?1",
            params![message_id],
        )?;
        Ok(())
    }

    pub(crate) fn mark_outgoing_dm_delivered(&self, id: &str, peer: &str, author: &str) -> Result<bool> {
        let conn = self.connection()?;
        Ok(conn.execute(
            "UPDATE messages SET delivered = 1 WHERE id = ?1 AND chat_id = ?2 AND sender_id = ?3 AND delivered = 0",
            params![id, peer, author],
        )? != 0)
    }

    pub(crate) fn next_undelivered_dm(&self, peer: &str, author: &str) -> Result<Option<Message>> {
        let conn = self.connection()?;
        conn.query_row(
            "SELECT id, chat_id, sender_id, content, attachment_hash, attachment_name, timestamp, delivered, is_edited
             FROM messages WHERE delivered = 0 AND chat_id = ?1 AND sender_id = ?2
             ORDER BY timestamp, rowid LIMIT 1",
            params![peer, author],
            |row| Ok(Message {
                id: row.get(0)?,
                chat_id: row.get(1)?,
                sender_id: row.get(2)?,
                content: row.get(3)?,
                attachment_hash: row.get(4)?,
                attachment_name: row.get(5)?,
                timestamp: row.get(6)?,
                delivered: row.get(7)?,
                is_edited: row.get::<_, Option<i32>>(8)?.unwrap_or(0),
            }),
        ).optional()
    }

    /// Fetches all messages across all chats/contacts (for device backup/sync).
    pub fn get_all_messages(&self) -> Result<Vec<Message>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, sender_id, content, attachment_hash, attachment_name, timestamp, delivered, is_edited
             FROM messages
             ORDER BY timestamp ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(Message {
                id: row.get(0)?,
                chat_id: row.get(1)?,
                sender_id: row.get(2)?,
                content: row.get(3)?,
                attachment_hash: row.get(4)?,
                attachment_name: row.get(5)?,
                timestamp: row.get(6)?,
                delivered: row.get(7)?,
                is_edited: row.get::<_, Option<i32>>(8)?.unwrap_or(0),
            })
        })?;

        let mut messages = Vec::new();
        for msg in rows {
            messages.push(msg?);
        }
        Ok(messages)
    }

    /// Fetches all undelivered messages across all chats/contacts.
    pub fn get_all_undelivered_messages(&self) -> Result<Vec<Message>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, sender_id, content, attachment_hash, attachment_name, timestamp, delivered, is_edited
             FROM messages
             WHERE delivered = 0
             ORDER BY timestamp ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(Message {
                id: row.get(0)?,
                chat_id: row.get(1)?,
                sender_id: row.get(2)?,
                content: row.get(3)?,
                attachment_hash: row.get(4)?,
                attachment_name: row.get(5)?,
                timestamp: row.get(6)?,
                delivered: row.get(7)?,
                is_edited: row.get::<_, Option<i32>>(8)?.unwrap_or(0),
            })
        })?;

        let mut messages = Vec::new();
        for msg in rows {
            messages.push(msg?);
        }
        Ok(messages)
    }

    /// Fetches all undelivered messages queued for a given contact / node_id.
    pub fn get_undelivered_messages(&self, node_id: &str) -> Result<Vec<Message>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, sender_id, content, attachment_hash, attachment_name, timestamp, delivered, is_edited
             FROM messages
             WHERE delivered = 0 AND chat_id = ?1
             ORDER BY timestamp ASC",
        )?;
        let rows = stmt.query_map(params![node_id], |row| {
            Ok(Message {
                id: row.get(0)?,
                chat_id: row.get(1)?,
                sender_id: row.get(2)?,
                content: row.get(3)?,
                attachment_hash: row.get(4)?,
                attachment_name: row.get(5)?,
                timestamp: row.get(6)?,
                delivered: row.get(7)?,
                is_edited: row.get::<_, Option<i32>>(8)?.unwrap_or(0),
            })
        })?;

        let mut messages = Vec::new();
        for msg in rows {
            messages.push(msg?);
        }
        Ok(messages)
    }

    pub fn delete_message(&self, message_id: &str) -> Result<()> {
        let conn = self.connection()?;
        conn.execute("DELETE FROM messages WHERE id = ?1", params![message_id])?;
        Ok(())
    }

    // --- App Settings CRUD ---

    pub fn get_setting(&self, key: &str) -> Result<Option<String>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare("SELECT value FROM app_settings WHERE key = ?1")?;
        let mut rows = stmt.query([key])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row.get(0)?))
        } else {
            Ok(None)
        }
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            "INSERT INTO app_settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [key, value],
        )?;
        Ok(())
    }

    pub fn get_all_settings(&self) -> Result<HashMap<String, String>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare("SELECT key, value FROM app_settings")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let mut map = HashMap::new();
        for r in rows {
            let (k, v) = r?;
            map.insert(k, v);
        }
        Ok(map)
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_profile_crud() {
        let db = Database::new_in_memory().expect("db init failed");
        assert!(db.get_local_profile().unwrap().is_none());

        let profile = LocalProfile {
            node_id: "test_node_id_1234".to_string(),
            secret_key_bytes: vec![1u8; 32],
            nickname: "Alice".to_string(),
            avatar_hash: Some("hash123".to_string()),
        };

        db.save_local_profile(&profile).unwrap();
        let loaded = db.get_local_profile().unwrap().expect("profile should exist");
        assert_eq!(loaded.node_id, "test_node_id_1234");
        assert_eq!(loaded.nickname, "Alice");
        assert_eq!(loaded.avatar_hash, Some("hash123".to_string()));

        db.update_profile("Alice_Updated", None).unwrap();
        let updated = db.get_local_profile().unwrap().unwrap();
        assert_eq!(updated.nickname, "Alice_Updated");
        assert_eq!(updated.avatar_hash, None);
    }

    #[test]
    fn test_encrypted_db_requires_matching_key() {
        let dir = std::env::temp_dir().join(format!(
            "voxp2p_db_enc_test_{}",
            iroh::SecretKey::generate().public()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("enc.db");
        let key = [7u8; 32];
        let wrong = [8u8; 32];

        {
            let db = Database::open_encrypted(&path, &key).unwrap();
            db.set_setting("probe", "secret-value").unwrap();
        }
        assert!(!Database::has_plaintext_header(&path).unwrap());

        let legacy_path = dir.join("legacy.db");
        let legacy = rusqlite::Connection::open(&legacy_path).unwrap();
        legacy.execute_batch("CREATE TABLE probe (value TEXT);").unwrap();
        drop(legacy);
        assert!(Database::has_plaintext_header(&legacy_path).unwrap());
        let original = std::fs::read(&legacy_path).unwrap();
        assert!(Database::open_encrypted(&legacy_path, &key).is_err());
        assert_eq!(std::fs::read(&legacy_path).unwrap(), original);

        // Plain SQLite must not be able to read an encrypted file
        let plain = rusqlite::Connection::open(&path).unwrap();
        assert!(plain
            .query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get::<_, i64>(0))
            .is_err());
        drop(plain);

        // Wrong key is rejected at open time, not later
        assert!(Database::open_encrypted(&path, &wrong).is_err());

        // Correct key reads the stored data back
        let reopened = Database::open_encrypted(&path, &key).unwrap();
        assert_eq!(
            reopened.get_setting("probe").unwrap(),
            Some("secret-value".to_string())
        );

        drop(reopened);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_replace_local_profile_leaves_single_identity() {
        let db = Database::new_in_memory().expect("db init failed");
        let old = LocalProfile {
            node_id: "old_node".to_string(),
            secret_key_bytes: vec![1u8; 32],
            nickname: "Old".to_string(),
            avatar_hash: None,
        };
        db.save_local_profile(&old).unwrap();

        let new = LocalProfile {
            node_id: "new_node".to_string(),
            secret_key_bytes: vec![2u8; 32],
            nickname: "New".to_string(),
            avatar_hash: None,
        };
        db.replace_local_profile(&new).unwrap();

        let loaded = db.get_local_profile().unwrap().unwrap();
        assert_eq!(loaded.node_id, "new_node");
        let count: i64 = db
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM local_profile", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn test_contacts_crud() {
        let db = Database::new_in_memory().expect("db init failed");
        let contact = Contact {
            node_id: "peer_node_abc".to_string(),
            nickname: "Bob".to_string(),
            avatar_path: None,
            custom_volume: 1.0,
            last_seen: 12345678,
        };

        db.insert_or_update_contact(&contact).unwrap();
        let contacts = db.get_contacts().unwrap();
        assert_eq!(contacts.len(), 1);
        assert_eq!(contacts[0].nickname, "Bob");

        db.update_contact_volume("peer_node_abc", 1.5).unwrap();
        let updated = db.get_contact("peer_node_abc").unwrap().unwrap();
        assert_eq!(updated.custom_volume, 1.5);

        db.delete_contact("peer_node_abc").unwrap();
        assert!(db.get_contact("peer_node_abc").unwrap().is_none());
    }

    #[test]
    fn test_outbox_persists_operations_deduplicates_retries_and_clears_deleted_contacts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.db");
        let key = [29; 32];
        let mut message = Message {
            id: "message".to_string(), chat_id: "bob".to_string(), sender_id: "alice".to_string(),
            content: "original".to_string(), attachment_hash: None, attachment_name: None,
            timestamp: 1, delivered: 0, is_edited: 0,
        };
        let edit = DmOperation::Edit { message_id: message.id.clone(), new_content: "edited".to_string() };
        {
            let db = Database::open_encrypted(&path, &key).unwrap();
            db.insert_message(&message).unwrap();
            assert!(db.queue_dm_operation("edit1", "bob", "alice", &edit).unwrap());
            assert!(db.next_dm_operation("bob", "alice").unwrap().is_none());
            assert_eq!(db.next_undelivered_dm("bob", "alice").unwrap().unwrap().content, "edited");
            assert!(db.mark_outgoing_dm_delivered("message", "bob", "alice").unwrap());
        }
        let db = Database::open_encrypted(&path, &key).unwrap();
        assert_eq!(db.outbox_peers("alice", 0).unwrap(), vec!["bob"]);
        assert_eq!(db.next_dm_operation("bob", "alice").unwrap().unwrap().0, "edit1");

        let receiver = Database::new_in_memory().unwrap();
        message.chat_id = "alice".to_string();
        message.delivered = 1;
        assert_eq!(receiver.receive_dm_message(&message).unwrap(), Some(true));
        assert!(matches!(receiver.receive_dm_operation("alice", "edit1", &edit).unwrap(), IncomingOperation::Applied));
        let newer = DmOperation::Edit { message_id: message.id.clone(), new_content: "newer".to_string() };
        receiver.receive_dm_operation("alice", "edit2", &newer).unwrap();
        assert!(matches!(receiver.receive_dm_operation("alice", "edit1", &edit).unwrap(), IncomingOperation::AlreadyHandled));
        assert_eq!(receiver.get_message(&message.id).unwrap().unwrap().content, "newer");

        let deletion = DmOperation::Delete { message_id: message.id.clone() };
        assert!(matches!(receiver.receive_dm_operation("mallory", "delete1", &deletion).unwrap(),
            IncomingOperation::Unauthorized));
        assert!(db.queue_dm_operation("delete1", "bob", "alice", &deletion).unwrap());
        assert_eq!(db.next_dm_operation("bob", "alice").unwrap().unwrap().0, "delete1");
        assert!(matches!(receiver.receive_dm_operation("alice", "delete1", &deletion).unwrap(), IncomingOperation::Applied));
        assert!(matches!(receiver.receive_dm_operation("alice", "delete1", &deletion).unwrap(), IncomingOperation::AlreadyHandled));
        assert_eq!(receiver.receive_dm_message(&message).unwrap(), Some(false));
        assert!(receiver.get_message(&message.id).unwrap().is_none());

        message.id = "unsent".to_string();
        message.chat_id = "bob".to_string();
        message.delivered = 0;
        db.insert_message(&message).unwrap();
        db.delete_contact("bob").unwrap();
        assert!(db.outbox_peers("alice", 0).unwrap().is_empty());
        assert!(db.get_message("unsent").unwrap().is_none());
    }

    #[test]
    fn test_messages_crud_and_undelivered() {
        let db = Database::new_in_memory().expect("db init failed");
        let msg1 = Message {
            id: "msg_1".to_string(),
            chat_id: "peer_target".to_string(),
            sender_id: "my_node".to_string(),
            content: "Hello!".to_string(),
            attachment_hash: None,
            attachment_name: None,
            timestamp: 100,
            delivered: 0,
            is_edited: 0,
        };
        let msg2 = Message {
            id: "msg_2".to_string(),
            chat_id: "peer_target".to_string(),
            sender_id: "my_node".to_string(),
            content: "Are you there?".to_string(),
            attachment_hash: None,
            attachment_name: None,
            timestamp: 200,
            delivered: 0,
            is_edited: 0,
        };

        db.insert_message(&msg1).unwrap();
        db.insert_message(&msg2).unwrap();

        let undelivered = db.get_undelivered_messages("peer_target").unwrap();
        assert_eq!(undelivered.len(), 2);

        db.mark_message_delivered("msg_1").unwrap();
        let remaining_undelivered = db.get_undelivered_messages("peer_target").unwrap();
        assert_eq!(remaining_undelivered.len(), 1);
        assert_eq!(remaining_undelivered[0].id, "msg_2");

        assert!(!db.edit_authored_message("msg_1", "peer_target", "another_node", "Wrong author").unwrap());
        assert!(!db.edit_authored_message("msg_1", "another_chat", "my_node", "Wrong chat").unwrap());
        assert_eq!(db.get_message("msg_1").unwrap().unwrap().content, "Hello!");
        assert!(db.edit_authored_message("msg_1", "peer_target", "my_node", "Hello Edited!").unwrap());
        let fetched = db.get_message("msg_1").unwrap().expect("msg_1 not found");
        assert_eq!(fetched.content, "Hello Edited!");
        assert_eq!(fetched.is_edited, 1);

        // Test delete_message
        db.delete_message("msg_1").unwrap();
        assert!(db.get_message("msg_1").unwrap().is_none());
    }

    #[test]
    fn test_handle_profile_handshake() {
        let db = Database::new_in_memory().expect("db init failed");
        let contact = db
            .handle_profile_handshake("peer_handshake_1", "Charlie", Some("hash_avatar_1"))
            .unwrap();
        assert_eq!(contact.nickname, "Charlie");
        assert_eq!(contact.avatar_path, Some("hash_avatar_1".to_string()));
        assert_eq!(contact.custom_volume, 1.0);

        // Update custom volume
        db.update_contact_volume("peer_handshake_1", 1.8).unwrap();

        // Subsequent handshake from Charlie with updated avatar, should preserve custom volume 1.8
        let updated = db
            .handle_profile_handshake("peer_handshake_1", "Charlie_Renamed", Some("hash_avatar_2"))
            .unwrap();
        assert_eq!(updated.nickname, "Charlie_Renamed");
        assert_eq!(updated.avatar_path, Some("hash_avatar_2".to_string()));
        assert_eq!(updated.custom_volume, 1.8);

        // Handshake with empty nickname should preserve Charlie_Renamed
        let empty_nick = db
            .handle_profile_handshake("peer_handshake_1", "", Some("hash_avatar_3"))
            .unwrap();
        assert_eq!(empty_nick.nickname, "Charlie_Renamed");
        assert_eq!(empty_nick.avatar_path, Some("hash_avatar_3".to_string()));
    }

    #[test]
    fn test_app_settings_crud() {
        let db = Database::new_in_memory().expect("db init failed");
        assert_eq!(db.get_setting("dm_contacts_only").unwrap(), None);

        db.set_setting("dm_contacts_only", "true").unwrap();
        assert_eq!(db.get_setting("dm_contacts_only").unwrap(), Some("true".to_string()));

        db.set_setting("dm_contacts_only", "false").unwrap();
        assert_eq!(db.get_setting("dm_contacts_only").unwrap(), Some("false".to_string()));

        db.set_setting("rnnoise_enabled", "true").unwrap();
        db.set_setting("vad_threshold", "0.45").unwrap();

        let all = db.get_all_settings().unwrap();
        assert_eq!(all.get("dm_contacts_only"), Some(&"false".to_string()));
        assert_eq!(all.get("rnnoise_enabled"), Some(&"true".to_string()));
        assert_eq!(all.get("vad_threshold"), Some(&"0.45".to_string()));
    }

    #[test]
    fn test_numbered_migrations_upgrade_a_legacy_database_and_enable_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.db");
        let key = [29; 32];
        {
            let conn = Connection::open(&path).unwrap();
            apply_sqlcipher_key(&conn, &key).unwrap();
            conn.execute_batch(
                "CREATE TABLE messages (
                     id TEXT PRIMARY KEY, chat_id TEXT NOT NULL, sender_id TEXT NOT NULL,
                     content TEXT NOT NULL, attachment_hash TEXT, attachment_name TEXT,
                     timestamp INTEGER NOT NULL, delivered INTEGER DEFAULT 0
                 );
                 INSERT INTO messages (id, chat_id, sender_id, content, timestamp)
                 VALUES ('legacy', 'chat', 'local', 'keep this', 1);",
            ).unwrap();
        }
        let db = Database::open_encrypted(&path, &key).unwrap();
        let message = db.get_message("legacy").unwrap().unwrap();
        assert_eq!(message.content, "keep this");
        assert_eq!(message.is_edited, 0);
        {
            let conn = db.connection().unwrap();
            assert_eq!(conn.pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0)).unwrap(), "wal");
            assert_eq!(conn.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0)).unwrap(), 4);
            for (query, expected_index) in [
                ("SELECT * FROM messages WHERE chat_id = 'chat' AND (timestamp, id) < (42, 'x')
                  ORDER BY timestamp DESC, id DESC LIMIT 50", "idx_messages_chat_ts_id"),
                ("SELECT * FROM messages WHERE delivered = 0 AND chat_id = 'chat'", "idx_messages_undelivered"),
                ("SELECT * FROM messages WHERE delivered = 0 AND sender_id = 'local' AND chat_id = 'chat'
                  ORDER BY timestamp, rowid LIMIT 1", "idx_messages_outbox"),
            ] {
                let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {query}")).unwrap();
                let plan: Vec<String> = stmt.query_map([], |row| row.get(3)).unwrap()
                    .collect::<Result<_>>().unwrap();
                assert!(plan.iter().any(|entry| entry.contains(expected_index)), "{query}: {plan:?}");
            }
        }
        db.set_setting("bypass_vpn", "true").unwrap();
        db.set_setting("rnnoise_enabled", "false").unwrap();
        db.connection().unwrap().pragma_update(None, "user_version", 3).unwrap();
        drop(db);
        let reopened = Database::open_encrypted(&path, &key).unwrap();
        assert_eq!(reopened.get_messages_for_chat("chat", 10).unwrap().len(), 1);
        assert_eq!(reopened.get_setting("bypass_vpn").unwrap(), None);
        assert_eq!(reopened.get_setting("rnnoise_enabled").unwrap().as_deref(), Some("false"));
    }

    #[test]
    fn test_message_pages_use_timestamp_and_id_without_skips_or_overlap() {
        let db = Database::new_in_memory().unwrap();
        let mut msg = Message {
            id: String::new(), chat_id: "chat".to_string(), sender_id: "local".to_string(),
            content: String::new(), attachment_hash: None, attachment_name: None,
            timestamp: 0, delivered: 1, is_edited: 0,
        };
        for (id, timestamp) in [("d", 3), ("a", 1), ("e", 4), ("c", 3), ("b", 3)] {
            msg.id = id.to_string();
            msg.timestamp = timestamp;
            db.insert_message(&msg).unwrap();
        }
        let ids = |page: Vec<Message>| page.into_iter().map(|message| message.id).collect::<Vec<_>>();
        assert_eq!(ids(db.get_messages_page("chat", 2, None, None).unwrap()), ["d", "e"]);
        assert_eq!(ids(db.get_messages_page("chat", 2, Some(3), Some("d")).unwrap()), ["b", "c"]);
        assert_eq!(ids(db.get_messages_page("chat", 2, Some(3), Some("b")).unwrap()), ["a"]);
        assert_eq!(ids(db.get_messages_page("chat", 2, Some(3), None).unwrap()), ["a"]);
        assert!(db.get_messages_page("other", 2, Some(3), Some("d")).unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_blocking_queries_leave_the_async_executor_responsive() {
        let db = Database::new_in_memory().unwrap();
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (release, locked) = std::sync::mpsc::channel();
        let worker_db = db.clone();
        let running = tokio::spawn(async move {
            worker_db.run(move |db| {
                entered.send(()).unwrap();
                locked.recv_timeout(Duration::from_secs(2)).unwrap();
                db.get_all_settings()
            }).await
        });
        waiting.await.unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(40), db.background().get_contacts()).await.is_err());
        release.send(()).unwrap();
        assert!(running.await.unwrap().is_ok());
        assert!(db.background().get_contacts().await.is_ok());
    }

    #[test]
    fn test_get_messages_for_chat_returns_latest_in_asc_order() {
        let db = Database::new_in_memory().expect("db init failed");
        for i in 0..75 {
            let msg = Message {
                id: format!("msg_{i}"),
                chat_id: "peer_a".to_string(),
                sender_id: "peer_a".to_string(),
                content: format!("content_{i}"),
                attachment_hash: None,
                attachment_name: None,
                timestamp: 1000 + i as i64,
                delivered: 1,
                is_edited: 0,
            };
            db.insert_message(&msg).unwrap();
        }

        let msgs = db.get_messages_for_chat("peer_a", 50).unwrap();
        assert_eq!(msgs.len(), 50);
        assert_eq!(msgs[0].id, "msg_25");
        assert_eq!(msgs[0].timestamp, 1025);
        assert_eq!(msgs[49].id, "msg_74");
        assert_eq!(msgs[49].timestamp, 1074);
        for w in msgs.windows(2) {
            assert!(w[0].timestamp < w[1].timestamp);
        }
    }

    #[test]
    fn test_insert_message_if_absent_preserves_local_edits() {
        let db = Database::new_in_memory().expect("db init failed");
        let original = Message {
            id: "dup_msg_1".to_string(),
            chat_id: "peer_a".to_string(),
            sender_id: "peer_a".to_string(),
            content: "Original".to_string(),
            attachment_hash: None,
            attachment_name: None,
            timestamp: 1000,
            delivered: 1,
            is_edited: 0,
        };
        assert!(db.insert_message_if_absent(&original).unwrap());

        assert!(db.edit_authored_message("dup_msg_1", "peer_a", "peer_a", "Edited locally").unwrap());

        // Redelivery of the same message must be ignored and must not reset is_edited/content
        let redelivered = Message {
            content: "Original".to_string(),
            is_edited: 0,
            ..original
        };
        assert!(!db.insert_message_if_absent(&redelivered).unwrap());

        let stored = db.get_message("dup_msg_1").unwrap().unwrap();
        assert_eq!(stored.content, "Edited locally");
        assert_eq!(stored.is_edited, 1);
    }

    #[test]
    fn sync_import_rolls_back_every_row_on_error_and_preserves_local_edits() {
        let db = Database::new_in_memory().unwrap();
        let previous = LocalProfile {
            node_id: "current".into(), secret_key_bytes: vec![1; 32],
            nickname: "Current".into(), avatar_hash: None,
        };
        let incoming = LocalProfile {
            node_id: "imported".into(), secret_key_bytes: vec![2; 32],
            nickname: "Imported".into(), avatar_hash: None,
        };
        db.save_local_profile(&previous).unwrap();
        let contact = Contact {
            node_id: "contact".into(), nickname: "Contact".into(),
            avatar_path: None, custom_volume: 1.0, last_seen: 0,
        };
        let local = Message {
            id: "local".into(), chat_id: contact.node_id.clone(), sender_id: contact.node_id.clone(),
            content: "Local edit".into(), attachment_hash: None, attachment_name: None,
            timestamp: 0, delivered: 1, is_edited: 1,
        };
        db.insert_message(&local).unwrap();

        db.conn.lock().unwrap().execute_batch(
            "CREATE TRIGGER reject_import BEFORE INSERT ON messages
             WHEN new.id = 'fail' BEGIN SELECT RAISE(ABORT, 'test import failure'); END;",
        ).unwrap();
        let broken = Message { id: "fail".into(), ..local.clone() };
        assert!(db.import_sync_data(Some(&incoming), std::slice::from_ref(&contact), &[broken], &[]).is_err());
        assert_eq!(db.get_local_profile().unwrap().unwrap().node_id, previous.node_id);
        assert!(db.get_contacts().unwrap().is_empty());

        let stale_copy = Message { content: "Original".into(), is_edited: 0, ..local.clone() };
        assert_eq!(
            db.import_sync_data(Some(&incoming), &[contact], &[stale_copy], &[]).unwrap(),
            (1, 0),
        );
        assert_eq!(db.get_local_profile().unwrap().unwrap().node_id, incoming.node_id);
        assert_eq!(db.get_message(&local.id).unwrap().unwrap().content, "Local edit");
    }

    #[test]
    fn dm_requests_respect_contacts_only_and_dismissal() {
        let db = Database::new_in_memory().unwrap();
        db.set_setting("dm_contacts_only", "true").unwrap();
        assert!(!db.record_dm_contact_request("peer").unwrap());
        db.set_setting("dm_contacts_only", "false").unwrap();
        assert!(db.record_dm_contact_request("peer").unwrap());
        assert!(!db.record_dm_contact_request("peer").unwrap());
        db.dismiss_dm_contact_request("peer").unwrap();
        assert!(!db.record_dm_contact_request("peer").unwrap());
        assert!(db.get_dm_contact_requests().unwrap().is_empty());
        db.accept_dm_contact("peer").unwrap();
        assert!(db.dm_contact_accepted("peer").unwrap());
        db.delete_contact("peer").unwrap();
        assert!(!db.dm_contact_accepted("peer").unwrap());
    }
}
