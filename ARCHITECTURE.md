# VoxP2P architecture

VoxP2P ships a Svelte 5 and TypeScript interface in Tauri 2 on Windows, Linux, macOS, and Android. Rust handles networking, audio, and local storage. Tauri IPC carries commands, chat events, and audio meters. Call audio stays in the Rust pipeline.

## Network and identity

- [NodeManager](src-tauri/src/network/node.rs) initializes iroh 1.4.1 with `presets::N0`, `MemoryLookup`, and LAN mDNS when available. It registers the message, room, attachment, audio, and pairing protocols on the same endpoint. Connection and relay status are reported asynchronously to the UI.
- The n0 preset publishes and looks up peer addressing information via DNS/Pkarr and configures public QUIC relays. Peers prefer direct paths, including NAT traversal. An iroh relay forwards encrypted QUIC traffic and handles transport metadata. The system routes the underlying sockets.
- [LAN mDNS](src-tauri/src/network/mdns.rs) advertises `_voxp2p._udp.local.` with the public Node ID, socket addresses, and a relay URL when available. Nearby devices can read those records. The app starts the service automatically when supported and has no in-app disable switch. If startup fails, the other lookup paths remain available.
- Each endpoint's identity is an Ed25519 Node ID. Direct-message handlers derive sender identity from the authenticated QUIC connection. Direct audio accepts the remote endpoint as its source. In private calls, the ticket binds the caller and recipient. QR pairing verifies the host identity carried in the ticket and uses a one-time token to authorize the transfer.

## Rooms, messaging, and voice

- [Rooms](src-tauri/src/network/room.rs) use iroh-gossip. The lobby topic is public. Private rooms and 1-on-1 calls derive their topics from a random secret included in the invitation. Gossip messages are signed and checked for topic, signer, freshness, and replay. QUIC encrypts individual peer links. Gossip payloads do not have a separate group encryption layer.
- Hosts send a heartbeat about every 700 ms. Heartbeats carry a host term and roster digest. Peers request signed presence proofs to reconcile missing members. Explicit departures and approximately 10-second presence and host timeouts drive roster updates and host migration. Host election uses the lowest eligible Node ID, and the current host can sign a manual transfer.
- [Direct messages](src-tauri/src/network/file_transfer.rs) normalize the conversation ID to the other device's Node ID. Incoming messages also take their sender ID from the authenticated connection. Edits and deletions require the original author and matching conversation. The endpoint, blob store, and local identity are ready before the outbox starts. Durable DM operations use a SQLite outbox, per-peer workers, exponential backoff, and matching acknowledgements. The DM handler reuses connections and serves multiple streams concurrently. Room messages and attachment announcements use gossip. The frontend deduplicates messages by ID.
- [Audio capture](src-tauri/src/audio/capture.rs) uses CPAL and resamples to 48 kHz mono. Voice gating uses RNNoise speech probability when noise suppression is on and signal level otherwise. Opus encodes 20 ms frames with a 32 kb/s target. The app has no acoustic echo cancellation or network-adaptive encoder bitrate.
- Audio travels in QUIC datagrams. A group room host may forward encoded audio and can read the Opus payloads it forwards. This application-level forwarding is distinct from an iroh transport relay. The [per-peer jitter buffer](src-tauri/src/audio/mixer.rs) reorders packets, adapts the playout delay, and uses Opus packet-loss concealment before volume scaling and mixing.

## Storage and pairing

| Data | Current storage and behavior |
| --- | --- |
| Profiles, contacts, messages, settings, and outbox | `voxp2p.db` uses `rusqlite` with bundled SQLCipher and vendored OpenSSL. Startup sets the key and queries `sqlite_master` to validate it. A failed key or database open stops setup. The DB uses WAL and numbered schema migrations. History pages use a `(timestamp, id)` cursor, and async commands dispatch queries to the blocking pool. |
| Database key | The independently generated 32-byte key is stored in Windows Credential Manager, macOS Keychain, or Linux Secret Service. On Android an AES-GCM key held by Android Keystore wraps it, and private SharedPreferences hold the wrapped value. |
| Node secret | The Ed25519 secret key lives in the encrypted profile row. QR pairing can import that identity intentionally. |
| Attachments and other files | The app loads `FsStore` from `<app_data_dir>/blobs`. Imported attachments and cached downloads are pinned so they survive restart. Startup reports an error if the store fails to open. `MemStore` is used by tests. These files are outside SQLCipher, as are avatar image files under `avatars/`, saved download files, and `themes.json`. |

[Device pairing](src-tauri/src/network/device_sync.rs) exports a structured bundle containing the identity, profile avatar when available, contacts, approved DM contacts, and chat messages. The host checks a one-use token in the QR code or `p2psync://` string. The token expires after 120 seconds and derives the ChaCha20-Poly1305 bundle key. The receiving device verifies the imported identity, replaces its local profile, merges history in one database transaction, and rebinds the endpoint. The bundle carries attachment metadata in the messages. Blob contents remain in the file transfer system.

## Android build and runtime

The minimum is **Android 10 / API 29**. APK builds in GitHub Actions are paused. The [archived workflow](.github/disabled-workflows/android.yml) uses JDK 17, Android SDK Platform 37.0, Build Tools 36.0.0, NDK 29.0.14206865, and the ARM64, ARMv7, and x86_64 Rust targets. The native project in `src-tauri/gen/android` contains the keystore and call service code.

Set `ANDROID_HOME` to your SDK directory and `NDK_HOME` to the installed NDK. Example for Windows PowerShell:

```powershell
$env:ANDROID_HOME = "$env:LOCALAPPDATA\Android\Sdk"
$env:NDK_HOME = "$env:ANDROID_HOME\ndk\29.0.14206865"
```

Use `npm run tauri android dev` with a connected device or emulator and `npm run tauri android build -- --apk --target aarch64` for an ARM64 APK. Build outputs are under `src-tauri/gen/android/app/build/outputs/apk/`.

The app requests microphone access when joining or calling, camera access when scanning a pairing code, and notification permission where Android requires it. Active calls use a microphone foreground service and partial wake lock. The Android manifest disables app backups and the extraction rules exclude database and preference data from cloud backup and device transfer.

### Android signing

Branch builds use debug signing. Release tags require three GitHub Actions repository secrets. Set `ANDROID_KEYSTORE_BASE64` to the Base64-encoded release keystore, `ANDROID_KEY_ALIAS` to its signing key alias and `ANDROID_KEYSTORE_PASSWORD` to the store password. Set `ANDROID_KEY_PASSWORD` only if the key password differs. Keep a separate secure backup of the keystore and password for future updates.

The workflow aligns native libraries for 16 KB pages before signing. It verifies the signature and alignment of each APK and checks that all three architectures are present before uploading.
