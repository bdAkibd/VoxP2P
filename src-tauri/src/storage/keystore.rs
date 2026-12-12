//! Provides the 256-bit master key that encrypts the local SQLCipher database.
//!
//! * Desktop: the key lives in the OS credential store (Windows Credential Manager,
//!   macOS Keychain, Linux Secret Service) through the `keyring` crate.
//! * Android: the key is wrapped by an AES-GCM key in the Android Keystore (see
//!   `SecureKeyStore.kt`) and the wrapped blob is kept in private SharedPreferences.

pub const DB_KEY_LEN: usize = 32;

#[cfg(not(target_os = "android"))]
const KEYCHAIN_SERVICE: &str = "com.voxp2p.app";
#[cfg(not(target_os = "android"))]
const KEYCHAIN_ACCOUNT: &str = "db-master-key";

/// Returns the database key, creating and storing a new random one on first launch.
/// Any failure is returned to the caller; there is no plaintext fallback.
pub fn load_or_create_db_key() -> Result<[u8; DB_KEY_LEN], String> {
    #[cfg(target_os = "android")]
    {
        crate::network::mobile_service::load_android_db_key()
    }
    #[cfg(not(target_os = "android"))]
    {
        load_or_create_desktop_key()
    }
}

#[cfg(any(not(target_os = "android"), test))]
fn random_key() -> [u8; DB_KEY_LEN] {
    iroh::SecretKey::generate().to_bytes()
}

#[cfg(not(target_os = "android"))]
fn load_or_create_desktop_key() -> Result<[u8; DB_KEY_LEN], String> {
    let entry = keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT)
        .map_err(|e| format!("OS credential store is unavailable: {e}"))?;
    read_or_create_key(&entry)
}

#[cfg(not(target_os = "android"))]
fn read_or_create_key(entry: &keyring::Entry) -> Result<[u8; DB_KEY_LEN], String> {
    match entry.get_password() {
        Ok(stored) => decode_hex_key(&stored),
        Err(keyring::Error::NoEntry) => {
            let key = random_key();
            let hex = data_encoding::HEXLOWER.encode(&key);
            entry
                .set_password(&hex)
                .map_err(|e| format!("Failed to store database key in OS credential store: {e}"))?;
            Ok(key)
        }
        Err(e) => Err(format!("Failed to read database key from OS credential store: {e}")),
    }
}

#[cfg(not(target_os = "android"))]
fn decode_hex_key(stored: &str) -> Result<[u8; DB_KEY_LEN], String> {
    let bytes = data_encoding::HEXLOWER
        .decode(stored.trim().as_bytes())
        .map_err(|e| format!("Stored database key is corrupted: {e}"))?;
    <[u8; DB_KEY_LEN]>::try_from(bytes.as_slice())
        .map_err(|_| "Stored database key has invalid length".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_keys_are_32_bytes_and_distinct() {
        let a = random_key();
        let b = random_key();
        assert_eq!(a.len(), DB_KEY_LEN);
        assert_ne!(a, b);
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn decode_hex_key_roundtrip_and_rejects_bad_input() {
        let key = random_key();
        let hex = data_encoding::HEXLOWER.encode(&key);
        assert_eq!(decode_hex_key(&hex).unwrap(), key);
        assert!(decode_hex_key("zz").is_err());
        assert!(decode_hex_key("abcd").is_err());
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires Windows Credential Manager in the current login session"]
    fn windows_credential_and_database_survive_process_restart() {
        use crate::network::node::NodeManager;
        use crate::storage::db::Database;
        use std::{fs, path::PathBuf, process::Command};

        const TEST_PATH: &str = "VOXP2P_KEYSTORE_SMOKE_PATH";
        const TEST_PHASE: &str = "VOXP2P_KEYSTORE_SMOKE_PHASE";
        const TEST_SERVICE: &str = "com.voxp2p.app.smoke-test";

        let account_for = |dir: &std::path::Path| {
            dir.file_name().unwrap().to_string_lossy().into_owned()
        };
        if let Some(dir) = std::env::var_os(TEST_PATH).map(PathBuf::from) {
            let entry = keyring::Entry::new(TEST_SERVICE, &account_for(&dir)).unwrap();
            let key = read_or_create_key(&entry).unwrap();
            let db = Database::open_encrypted(dir.join("voxp2p.db"), &key).unwrap();
            let node = NodeManager::new(db.clone(), dir.clone()).unwrap();
            let profile = db.get_local_profile().unwrap().unwrap();
            let node_id = node.identity_handle().read().unwrap().1.clone();
            assert_eq!(profile.node_id, node_id);
            assert!(!dir.join(".db_key").exists());
            if std::env::var(TEST_PHASE).as_deref() == Ok("create") {
                db.set_setting("test_original_node", &node_id).unwrap();
            } else {
                assert_eq!(
                    db.get_setting("test_original_node").unwrap().as_deref(),
                    Some(node_id.as_str()),
                );
            }
            return;
        }

        let dir = std::env::temp_dir().join(format!("voxp2p-smoke-{}", iroh::SecretKey::generate().public()));
        fs::create_dir(&dir).unwrap();
        let entry = keyring::Entry::new(TEST_SERVICE, &account_for(&dir)).unwrap();
        let exe = std::env::current_exe().unwrap();
        let run = |phase: &str| {
            Command::new(&exe)
                .args(["--ignored", "--exact", "storage::keystore::tests::windows_credential_and_database_survive_process_restart", "--nocapture"])
                .env(TEST_PATH, &dir)
                .env(TEST_PHASE, phase)
                .status()
        };
        let first = run("create");
        let second = run("reopen");
        let cleanup = entry.delete_credential();
        for file in ["voxp2p.db", "voxp2p.db-wal", "voxp2p.db-shm"] {
            let _ = fs::remove_file(dir.join(file));
        }
        fs::remove_dir(&dir).unwrap();
        assert!(first.unwrap().success(), "first launch failed");
        assert!(second.unwrap().success(), "restart failed");
        cleanup.unwrap();
    }
}
