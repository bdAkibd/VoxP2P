# VoxP2P 🎙️

<p align="center">
  <img src="static/app-icon.png" alt="VoxP2P Logo" width="128" height="128" />
</p>

VoxP2P is an open-source peer-to-peer voice and text messenger for Windows, Linux, macOS, and Android 10 or later. Each device generates an Ed25519 key pair. The public key is its Node ID, which you can share with contacts. No account, phone number, or email address is required.

## Network and privacy

- **Discovery and relays.** VoxP2P has no central account or message server. The default iroh configuration uses n0 DNS/Pkarr for peer discovery and n0 relays when a direct connection is unavailable. A relay carries encrypted QUIC traffic. Address lookup and relay services handle connection metadata.
- **LAN discovery.** When mDNS is available, the app automatically advertises its Node ID and socket addresses to devices on the local network. The announcement can include the relay URL. The current app has no mDNS toggle.
- **Direct conversations and rooms.** Direct messages and 1-on-1 voice use authenticated, encrypted QUIC connections between the two devices, including when routed through an iroh relay. Room text uses signed gossip over encrypted peer links. Private rooms require the invitation ticket, while the lobby uses a public topic. Room gossip has no separate group encryption, and the room host can read the encoded audio it forwards for other participants.
- **Local data.** SQLCipher encrypts the database, including contacts, chat history, queued messages, and the Ed25519 secret key. The 32-byte database key is held by the operating system's credential store on desktop. On Android it is wrapped with an Android Keystore AES-GCM key and kept in private app preferences. Attachment files, cached avatars, and theme files are outside the SQLCipher database.

## Features

- **Voice calls.** Opus encodes 20 ms mono frames at 48 kHz with a 32 kb/s bitrate target. The receiver adapts its jitter buffer and conceals lost frames. RNNoise reduces background noise. Acoustic echo cancellation and network-adaptive bitrate control are currently unavailable.
- **Messaging.** Direct messages and supported actions such as edits, deletions, and call invitations use a durable local outbox with independent retry schedules per contact. Delivery requires both devices to be reachable at the same time. Room messages are broadcast through the active room and stored locally when received.
- **Attachments.** Iroh-blobs verifies file integrity with BLAKE3. File-path uploads support up to 512 MiB and uploads through the WebView byte bridge support up to 64 MiB. Imported attachments and cached downloads survive app restarts in the filesystem blob store. A remote peer needs a reachable device serving the blob to download it.
- **Device pairing.** Generate a one-use QR code or copy its pairing string. After confirmation, the receiving device replaces its local identity and merges contacts and message history from an encrypted transfer. Attachment contents remain in the file transfer system.
- **Android calls.** A foreground service and partial wake lock support active calls while the app is in the background, subject to Android permissions and system limits.
- **Desktop.** Closing the window hides it in the tray. The tray provides microphone, disconnect, and quit controls, and a single-instance guard prevents duplicate desktop processes.

See [ARCHITECTURE.md](ARCHITECTURE.md) for implementation details.

## Building and development

Install Node.js 22 (22.12 or later), npm, and Rust stable via rustup.

| Platform | Build dependencies |
| --- | --- |
| Windows | Visual Studio C++ Build Tools, CMake (4.2 or newer for Visual Studio 2026), Strawberry Perl and NASM for vendored OpenSSL |
| Linux | `libwebkit2gtk-4.1-dev`, `libayatana-appindicator3-dev`, `libdbus-1-dev`, `librsvg2-dev`, `patchelf`, `libasound2-dev`, CMake and a C/C++ toolchain. A Secret Service session is required at runtime. |
| macOS | Xcode Command Line Tools |
| Android | JDK 17, Android SDK Platform 37.0, Build Tools 36.0.0 and NDK 29.0.14206865 |

```sh
git clone https://github.com/bdAkibd/VoxP2P.git
cd VoxP2P
npm ci
npm run tauri dev
```

Use `npm run tauri build` for desktop bundles in `src-tauri/target/release/bundle/`. Once the [Android SDK and NDK paths](ARCHITECTURE.md#android-build-and-runtime) are configured, use these commands.

```sh
rustup target add aarch64-linux-android armv7-linux-androideabi x86_64-linux-android
npm run tauri android build -- --apk --target aarch64 armv7 x86_64
```

Add `--split-per-abi` for separate APKs. Find the APKs under `src-tauri/gen/android/app/build/outputs/apk/`.

```sh
npm run check
npm run build
cargo check --locked --manifest-path src-tauri/Cargo.toml
cargo test --locked --manifest-path src-tauri/Cargo.toml --lib
```

[CI](.github/workflows/ci.yml) runs frontend and Rust checks. The [desktop release workflow](.github/workflows/release.yml) builds Windows, Linux, and universal macOS bundles. The [Android workflow](.github/workflows/android.yml) produces APK artifacts and signs Android release APKs for `v*` tags when signing secrets are configured.

Use the version in `package.json` for the tag, for example `v0.6.2`. Tauri reads the application version from this file. Keep the Cargo package version and both lockfiles in sync before tagging. See [Android signing](ARCHITECTURE.md#android-signing) for the required repository secrets.

---

## ⚖️ Disclaimer

This software is provided **"AS IS"**, strictly for research, educational, and privacy-evaluation purposes, without warranties of any kind, either express or implied, including but not limited to the implied warranties of merchantability, fitness for a particular purpose, and non-infringement.

The authors and contributors assume no liability for any direct, indirect, incidental, special, exemplary, or consequential damages (including loss of data, communications interruptions, or operational issues) arising from the use or inability to use this software. Users are solely responsible for ensuring compliance with applicable local telecommunication and privacy laws.
