use rusqlite::{Connection, Result, TransactionBehavior};

type Migration = (i64, fn(&Connection) -> Result<()>);

const MIGRATIONS: &[Migration] = &[
    (1, initial_schema),
    (2, dm_outbox),
    (3, message_indexes),
    (4, remove_vpn_setting),
];

pub(super) fn migrate(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let latest = MIGRATIONS.last().map_or(0, |(version, _)| *version);
    if current > latest {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
            Some(format!("Database schema {current} is newer than supported schema {latest}")),
        ));
    }
    for (version, migrate) in MIGRATIONS {
        if *version > current {
            migrate(&tx)?;
            tx.pragma_update(None, "user_version", version)?;
        }
    }
    tx.commit()
}

fn initial_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS local_profile (
             node_id TEXT PRIMARY KEY, secret_key_bytes BLOB NOT NULL,
             nickname TEXT NOT NULL, avatar_hash TEXT
         );
         CREATE TABLE IF NOT EXISTS contacts (
             node_id TEXT PRIMARY KEY, nickname TEXT NOT NULL, avatar_path TEXT,
             custom_volume REAL DEFAULT 1.0, last_seen INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS messages (
             id TEXT PRIMARY KEY, chat_id TEXT NOT NULL, sender_id TEXT NOT NULL,
             content TEXT NOT NULL, attachment_hash TEXT, attachment_name TEXT,
             timestamp INTEGER NOT NULL, delivered INTEGER DEFAULT 0, is_edited INTEGER DEFAULT 0
         );
         CREATE TABLE IF NOT EXISTS app_settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS dm_contact_state (
             node_id TEXT PRIMARY KEY, state INTEGER NOT NULL CHECK(state IN (-1, 0, 1))
         );
         CREATE INDEX IF NOT EXISTS idx_messages_chat_ts ON messages(chat_id, timestamp);
         CREATE INDEX IF NOT EXISTS idx_messages_undelivered ON messages(delivered, chat_id);",
    )
}

fn dm_outbox(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pending_ops (
             seq INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT NOT NULL UNIQUE,
             peer_id TEXT NOT NULL, author_id TEXT NOT NULL, payload TEXT NOT NULL,
             message_id TEXT, expires_at_ms INTEGER
         );
         CREATE INDEX IF NOT EXISTS idx_pending_ops_peer ON pending_ops(author_id, peer_id, seq);
         CREATE TABLE IF NOT EXISTS dm_op_receipts (
             peer_id TEXT NOT NULL, op_id TEXT NOT NULL, expires_at_ms INTEGER,
             PRIMARY KEY(peer_id, op_id)
         );
         CREATE TABLE IF NOT EXISTS dm_delete_tombstones (
             peer_id TEXT NOT NULL, message_id TEXT NOT NULL,
             PRIMARY KEY(peer_id, message_id)
         );",
    )
}

fn message_indexes(conn: &Connection) -> Result<()> {
    // Some development databases predate is_edited. Inspect the schema before altering it.
    let has_is_edited: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('messages') WHERE name = 'is_edited')",
        [],
        |row| row.get(0),
    )?;
    if !has_is_edited {
        conn.execute_batch("ALTER TABLE messages ADD COLUMN is_edited INTEGER DEFAULT 0;")?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_messages_chat_ts_id ON messages(chat_id, timestamp, id);
         DROP INDEX IF EXISTS idx_messages_chat_ts;
         CREATE INDEX IF NOT EXISTS idx_messages_undelivered ON messages(delivered, chat_id);
         CREATE INDEX IF NOT EXISTS idx_messages_outbox ON messages(sender_id, delivered, chat_id, timestamp);",
    )
}

fn remove_vpn_setting(conn: &Connection) -> Result<()> {
    conn.execute("DELETE FROM app_settings WHERE key = 'bypass_vpn'", [])?;
    Ok(())
}
