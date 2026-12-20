import { EVENTS } from "./events";
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type {
  UserProfile,
  Contact,
  RoomState,
  Message,
  AudioDevicesResponse,
  AudioShortcutAction,
  AudioShortcutStatus,
  AudioActivationMode,
  ChatMessagePayload,
  TransferProgressPayload,
  HostChangedPayload,
  AttachFileResponse,
  DownloadAttachmentResult,
  DirectCallRingPayload,
  MessageDeliveredPayload,
  LocalInputLevelPayload,
  DeviceSyncTicketPayload,
  DeviceSyncImportResult,
  SyncHostCompletedPayload,
  SyncImportCompletedPayload,
  MessageEditedPayload,
  MessageDeletedPayload,
  NodeNetworkStatus,
} from "./types";

export const api = {
  async getMyProfile(): Promise<UserProfile> {
    return await invoke<UserProfile>("get_my_profile");
  },

  async updateProfile(nickname: string, avatarPath?: string | null): Promise<UserProfile> {
    return await invoke<UserProfile>("update_profile", {
      nickname,
      avatarPath: avatarPath ?? null,
    });
  },

  async updateProfileAvatar(avatarBytes: number[] | Uint8Array): Promise<UserProfile> {
    const bytesArray = Array.from(avatarBytes);
    return await invoke<UserProfile>("update_profile_avatar", { avatarBytes: bytesArray });
  },

  async getAvatar(avatarHash: string): Promise<string | null> {
    return await invoke<string | null>("get_avatar", { avatarHash });
  },

  async addContact(nodeId: string): Promise<Contact> {
    return await invoke<Contact>("add_contact", { nodeId });
  },

  async getNodeStatus(): Promise<any> {
    return await invoke("get_node_status");
  },

  async getNetworkStatus(): Promise<NodeNetworkStatus> {
    return await invoke<NodeNetworkStatus>("get_network_status");
  },

  async getContacts(): Promise<Contact[]> {
    return await invoke<Contact[]>("get_contacts");
  },

  async getUndeliveredMessages(nodeId: string): Promise<Message[]> {
    return await invoke<Message[]>("get_undelivered_messages", { nodeId });
  },

  async listAudioDevices(): Promise<AudioDevicesResponse> {
    return await invoke<AudioDevicesResponse>("list_audio_devices");
  },

  async setInputDevice(name: string): Promise<void> {
    return await invoke("set_input_device", { name });
  },

  async setOutputDevice(name: string): Promise<void> {
    return await invoke("set_output_device", { name });
  },

  async setMute(muted: boolean): Promise<void> {
    return await invoke("set_mute", { muted });
  },

  async setDeafen(deafened: boolean): Promise<void> {
    return await invoke("set_deafen", { deafened });
  },

  getAudioShortcuts(): Promise<AudioShortcutStatus> {
    return invoke("get_audio_shortcuts");
  },

  setAudioShortcut(action: AudioShortcutAction, accelerator: string | null): Promise<AudioShortcutStatus> {
    return invoke("set_audio_shortcut", { action, accelerator });
  },

  setAudioActivationMode(mode: AudioActivationMode): Promise<AudioShortcutStatus> {
    return invoke("set_audio_activation_mode", { mode });
  },

  setAudioShortcutCapture(active: boolean): Promise<void> {
    return invoke("set_audio_shortcut_capture", { active });
  },

  onAudioShortcutCaptured(callback: (accelerator: string) => void): Promise<UnlistenFn> {
    return listen<string>(EVENTS.audioShortcutCaptured, (event) => callback(event.payload));
  },

  async setPeerVolume(nodeId: string, volume: number): Promise<void> {
    return await invoke("set_peer_volume", { nodeId, volume });
  },

  async setMicrophoneGain(gain: number): Promise<void> {
    return await invoke("set_microphone_gain", { gain });
  },

  async setMasterVolume(volume: number): Promise<void> {
    return await invoke("set_master_volume", { volume });
  },

  async setRNNoise(enabled: boolean): Promise<void> {
    return await invoke("set_rnnoise", { enabled });
  },

  async setMicTest(enabled: boolean): Promise<void> {
    return await invoke("set_mic_test", { enabled });
  },

  async setMeterActive(active: boolean): Promise<void> {
    return await invoke("set_meter_active", { active });
  },

  async setVadThreshold(threshold: number): Promise<void> {
    return await invoke("set_vad_threshold", { threshold });
  },

  async getAppSettings(): Promise<Record<string, string>> {
    return await invoke<Record<string, string>>("get_app_settings");
  },

  async setAppSetting(key: string, value: string): Promise<void> {
    return await invoke("set_app_setting", { key, value });
  },

  async transferHost(targetNodeId: string): Promise<void> {
    return await invoke("transfer_host", { targetNodeId });
  },

  async getRoomState(): Promise<RoomState | null> {
    return await invoke<RoomState | null>("get_room_state");
  },

  async getRoomTicket(): Promise<string | null> {
    return await invoke<string | null>("get_room_ticket");
  },

  async startDirectCall(recipientNodeId: string): Promise<RoomState> {
    return await invoke<RoomState>("start_direct_call", { recipientNodeId });
  },

  async joinRoom(roomId: string, hostId?: string | null): Promise<RoomState> {
    return await invoke<RoomState>("join_room", {
      roomId,
      hostId: hostId ?? null,
    });
  },

  async leaveRoom(): Promise<void> {
    return await invoke("leave_room");
  },

  async attachFile(
    filePath: string,
    chatId?: string | null,
    text?: string | null
  ): Promise<AttachFileResponse> {
    return await invoke<AttachFileResponse>("attach_file", {
      filePath,
      chatId: chatId ?? null,
      text: text ?? null,
    });
  },

  async attachFileBytes(
    filename: string,
    bytes: Uint8Array<ArrayBuffer>,
    chatId?: string | null,
    text?: string | null
  ): Promise<AttachFileResponse> {
    const metadata = new TextEncoder().encode(JSON.stringify({
      filename,
      chat_id: chatId ?? null,
      text: text ?? null,
    }));
    const header = new Uint8Array(4);
    new DataView(header.buffer).setUint32(0, metadata.length, true);
    if (typeof navigator !== "undefined" && /android/i.test(navigator.userAgent)) {
      // Android's IPC bridge accepts JSON, so send the same binary envelope as base64.
      const base64 = await new Promise<string>((resolve, reject) => {
        const reader = new FileReader();
        reader.onload = () => {
          if (typeof reader.result === "string") {
            resolve(reader.result.slice(reader.result.indexOf(",") + 1));
          } else {
            reject(new Error("Could not encode the attachment"));
          }
        };
        reader.onerror = () => reject(reader.error ?? new Error("Could not encode the attachment"));
        reader.readAsDataURL(new Blob([header, metadata, bytes]));
      });
      return await invoke<AttachFileResponse>("attach_file_bytes", { base64 });
    }
    const payload = new Uint8Array(header.length + metadata.length + bytes.length);
    payload.set(header);
    payload.set(metadata, header.length);
    payload.set(bytes, header.length + metadata.length);
    return await invoke<AttachFileResponse>("attach_file_bytes", payload);
  },

  async downloadAttachment(
    nodeId: string,
    blobHash: string,
    savePath?: string | null,
    filename?: string | null
  ): Promise<DownloadAttachmentResult> {
    return await invoke<DownloadAttachmentResult>("download_attachment", {
      nodeId,
      blobHash,
      savePath: savePath ?? null,
      filename: filename ?? null,
    });
  },

  async getAttachmentPreview(
    attachmentHash: string,
    attachmentName?: string | null
  ): Promise<string | null> {
    return await invoke<string | null>("get_attachment_preview", {
      attachmentHash,
      attachmentName: attachmentName ?? null,
    });
  },

  async sendRoomMessage(
    content: string,
    attachmentHash?: string | null,
    attachmentName?: string | null
  ): Promise<Message> {
    return await invoke<Message>("send_room_message", {
      content,
      attachmentHash: attachmentHash ?? null,
      attachmentName: attachmentName ?? null,
    });
  },

  async sendDirectMessage(
    recipientNodeId: string,
    content: string,
    attachmentHash?: string | null,
    attachmentName?: string | null
  ): Promise<Message> {
    return await invoke<Message>("send_direct_message", {
      recipientNodeId,
      content,
      attachmentHash: attachmentHash ?? null,
      attachmentName: attachmentName ?? null,
    });
  },

  async sendMessage(
    chatId: string,
    content: string,
    attachmentHash?: string | null,
    attachmentName?: string | null
  ): Promise<Message> {
    return await invoke<Message>("send_message", {
      chatId,
      content,
      attachmentHash: attachmentHash ?? null,
      attachmentName: attachmentName ?? null,
    });
  },

  async getMessages(chatId: string, limit: number = 50, beforeTimestamp?: number, beforeId?: string): Promise<Message[]> {
    return await invoke<Message[]>("get_messages", {
      chatId,
      limit,
      beforeTimestamp,
      beforeId,
    });
  },

  async startDeviceSyncHost(): Promise<DeviceSyncTicketPayload> {
    return await invoke<DeviceSyncTicketPayload>("start_device_sync_host");
  },

  stopDeviceSyncHost(ticket: string): Promise<void> {
    return invoke("stop_device_sync_host", { ticket });
  },

  async importFromSyncQr(qrString: string, confirmed: boolean): Promise<DeviceSyncImportResult> {
    return await invoke<DeviceSyncImportResult>("import_from_sync_qr", { qrString, confirmed });
  },

  getDmContactRequests(): Promise<string[]> {
    return invoke("get_dm_contact_requests");
  },

  dismissDmContactRequest(nodeId: string): Promise<void> {
    return invoke("dismiss_dm_contact_request", { nodeId });
  },

  onDmContactRequestsUpdated(callback: () => void): Promise<UnlistenFn> {
    return listen(EVENTS.dmContactRequestsUpdated, callback);
  },

  async deleteContact(nodeId: string): Promise<void> {
    return await invoke("delete_contact", { nodeId });
  },

  async editMessage(messageId: string, newContent: string): Promise<void> {
    return await invoke("edit_message", { messageId, newContent });
  },

  async deleteMessage(messageId: string, forEveryone: boolean = false): Promise<void> {
    return await invoke("delete_message", { messageId, forEveryone });
  },

  async startCallForegroundService(title?: string, text?: string): Promise<void> {
    return await invoke("start_call_foreground_service", { title, text });
  },

  async stopCallForegroundService(): Promise<void> {
    return await invoke("stop_call_foreground_service");
  },

  async ensureAudioStarted(): Promise<void> {
    return await invoke("ensure_audio_started");
  },

  async requestMicPermission(): Promise<boolean> {
    const isAndroid =
      typeof navigator !== "undefined" && /android/i.test(navigator.userAgent);
    try {
      // On Android, request native RECORD_AUDIO via Rust/JNI and restart Oboe/cpal
      // streams directly so WebView getUserMedia never captures the microphone.
      return await invoke<boolean>("request_mic_permission");
    } catch (invokeErr) {
      if (isAndroid) {
        console.warn("Native Android microphone permission request failed:", invokeErr);
        return false;
      }
      try {
        if (typeof navigator !== "undefined" && navigator.mediaDevices?.getUserMedia) {
          const stream = await navigator.mediaDevices.getUserMedia({ audio: true });
          stream.getTracks().forEach((t) => t.stop());
          return true;
        }
        return true;
      } catch (err) {
        console.warn("Microphone permission denied:", err);
        return false;
      }
    }
  },

  async requestCameraPermission(): Promise<boolean> {
    if (typeof navigator !== "undefined" && /android/i.test(navigator.userAgent)) {
      return await invoke<boolean>("request_android_camera_permission");
    }

    try {
      const { checkPermissions, requestPermissions } = await import("@tauri-apps/plugin-barcode-scanner");
      let perm = await checkPermissions();
      if (perm === "granted") return true;
      perm = await requestPermissions();
      return perm === "granted";
    } catch {
      try {
        if (typeof navigator !== "undefined" && navigator.mediaDevices?.getUserMedia) {
          const stream = await navigator.mediaDevices.getUserMedia({ video: true });
          stream.getTracks().forEach((t) => t.stop());
          return true;
        }
      } catch (err) {
        console.warn("Camera permission denied:", err);
        return false;
      }
      return false;
    }
  },

  // Event Listeners
  onAudioLevels(callback: (levels: Record<string, number>) => void): Promise<UnlistenFn> {
    return listen<Record<string, number>>(EVENTS.audioLevels, (event) => {
      callback(event.payload);
    });
  },

  onHostChanged(callback: (payload: HostChangedPayload) => void): Promise<UnlistenFn> {
    return listen<HostChangedPayload>(EVENTS.hostChanged, (event) => {
      callback(event.payload);
    });
  },

  onPeersUpdated(callback: (payload: RoomState) => void): Promise<UnlistenFn> {
    return listen<RoomState>(EVENTS.peersUpdated, (event) => {
      callback(event.payload);
    });
  },

  onChatMessage(callback: (msg: Message) => void): Promise<UnlistenFn> {
    return listen<ChatMessagePayload>(EVENTS.chatMessage, (event) => {
      callback(event.payload.message);
    });
  },

  onNodeStatusChanged(callback: (status: NodeNetworkStatus) => void): Promise<UnlistenFn> {
    return listen<NodeNetworkStatus>(EVENTS.nodeStatusChanged, (event) => {
      callback(event.payload);
    });
  },

  onChatMessageDelivered(callback: (payload: MessageDeliveredPayload) => void): Promise<UnlistenFn> {
    return listen<MessageDeliveredPayload>(EVENTS.chatMessageDelivered, (event) => {
      callback(event.payload);
    });
  },

  onIncomingCall(callback: (payload: DirectCallRingPayload) => void): Promise<UnlistenFn> {
    return listen<DirectCallRingPayload>(EVENTS.incomingCall, (event) => {
      callback(event.payload);
    });
  },

  onTransferProgress(callback: (payload: TransferProgressPayload) => void): Promise<UnlistenFn> {
    return listen<TransferProgressPayload>(EVENTS.transferProgress, (event) => {
      callback(event.payload);
    });
  },

  onLocalInputLevel(callback: (payload: LocalInputLevelPayload) => void): Promise<UnlistenFn> {
    return listen<LocalInputLevelPayload>(EVENTS.localInputLevel, (event) => {
      callback(event.payload);
    });
  },

  onSyncHostCompleted(callback: (payload: SyncHostCompletedPayload) => void): Promise<UnlistenFn> {
    return listen<SyncHostCompletedPayload>(EVENTS.syncHostCompleted, (event) => {
      callback(event.payload);
    });
  },

  onSyncImportCompleted(callback: (payload: SyncImportCompletedPayload) => void): Promise<UnlistenFn> {
    return listen<SyncImportCompletedPayload>(EVENTS.syncImportCompleted, (event) => {
      callback(event.payload);
    });
  },

  onProfileUpdated(callback: (p: UserProfile) => void): Promise<UnlistenFn> {
    return listen<UserProfile>(EVENTS.profileUpdated, (event) => {
      callback(event.payload);
    });
  },

  onContactsUpdated(callback: () => void): Promise<UnlistenFn> {
    return listen(EVENTS.contactsUpdated, () => {
      callback();
    });
  },

  onChatMessageEdited(callback: (payload: MessageEditedPayload) => void): Promise<UnlistenFn> {
    return listen<MessageEditedPayload>(EVENTS.chatMessageEdited, (event) => {
      callback(event.payload);
    });
  },

  onChatMessageDeleted(callback: (payload: MessageDeletedPayload) => void): Promise<UnlistenFn> {
    return listen<MessageDeletedPayload>(EVENTS.chatMessageDeleted, (event) => {
      callback(event.payload);
    });
  },

  onMuteToggled(callback: (isMuted: boolean) => void): Promise<UnlistenFn> {
    return listen<boolean>(EVENTS.muteToggled, (event) => {
      callback(event.payload);
    });
  },

  onDeafenToggled(callback: (isDeafened: boolean) => void): Promise<UnlistenFn> {
    return listen<boolean>(EVENTS.deafenToggled, (event) => {
      callback(event.payload);
    });
  },

  onRoomLeft(callback: () => void): Promise<UnlistenFn> {
    return listen(EVENTS.roomLeft, () => {
      callback();
    });
  },
};
