import type { LucideIcon } from "@lucide/svelte";

export interface UserProfile {
  node_id: string;
  nickname: string;
  avatar_hash?: string | null;
  avatar_data_url?: string | null;
}

export interface Contact {
  node_id: string;
  nickname: string;
  avatar_path?: string | null;
  custom_volume: number;
  last_seen: number;
}

export interface PeerInfo {
  node_id: string;
  nickname: string;
  avatar_hash?: string | null;
  join_timestamp: number;
  is_host: boolean;
  is_muted: boolean;
  is_deafened: boolean;
}

export interface RoomState {
  room_id: string;
  room_name: string;
  host_node_id: string;
  peers: PeerInfo[];
  ticket?: string | null;
}

export interface Message {
  id: string;
  chat_id: string;
  sender_id: string;
  content: string;
  attachment_hash?: string | null;
  attachment_name?: string | null;
  timestamp: number;
  delivered: number;
  is_edited?: number | boolean;
}

export interface ContextMenuItem {
  label: string;
  icon?: LucideIcon;
  action: () => void;
  danger?: boolean;
  disabled?: boolean;
  separator?: boolean;
}

export interface ChatMessagePayload {
  message: Message;
}

export interface MessageEditedPayload {
  message_id: string;
  new_content: string;
}

export interface MessageDeletedPayload {
  message_id: string;
}

export interface AudioDeviceInfo {
  id: string;
  name: string;
  is_default: boolean;
}

export interface AudioDevicesResponse {
  input_devices: AudioDeviceInfo[];
  output_devices: AudioDeviceInfo[];
}

export type AudioShortcutAction = "microphone" | "headphones" | "push_to_talk";
export type AudioActivationMode = "voice_activation" | "push_to_talk";

export type AudioShortcutStatus = { available: boolean; mode: AudioActivationMode } & Record<AudioShortcutAction, {
  accelerator: string | null;
  active: boolean;
}>;

export interface TransferProgressPayload {
  hash: string;
  percent: number;
  bytes_downloaded: number;
  total_bytes: number;
  is_complete: boolean;
}

export interface HostChangedPayload {
  room_id: string;
  old_host_id: string;
  new_host_id: string;
}

export interface AttachFileResponse {
  id: string;
  chat_id: string;
  text: string;
  attachment_hash: string;
  attachment_name: string;
  attachment_size: number;
  mime_type: string;
  ticket: string;
}

export interface DownloadAttachmentResult {
  saved_path: string;
  data_url?: string | null;
}

export interface DirectCallRingPayload {
  caller_id: string;
  room_ticket: string;
}

export interface MessageDeliveredPayload {
  message_id: string;
}

export interface LocalInputLevelPayload {
  db: number;
  percent: number;
}

export interface DeviceSyncTicketPayload {
  ticket: string;
  qr_svg: string;
  expires_in_secs: number;
}

export interface DeviceSyncImportResult {
  node_id: string;
  nickname: string;
  contacts_imported: number;
  messages_imported: number;
}

export interface SyncHostCompletedPayload {
  nickname: string;
  node_id: string;
  timestamp: number;
}

export interface SyncImportCompletedPayload {
  node_id: string;
  nickname: string;
  contacts_imported: number;
  messages_imported: number;
}

export interface RelayStatusInfo {
  url: string;
  is_connected: boolean;
  last_error?: string | null;
}

export interface NodeNetworkStatus {
  status: string;
  is_online: boolean;
  relay_connected: boolean;
  home_relay_url?: string | null;
  direct_addrs: string[];
  relays: RelayStatusInfo[];
  last_error?: string | null;
}
