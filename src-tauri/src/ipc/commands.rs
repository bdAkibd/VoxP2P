use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use tauri::State;
use crate::audio::{AudioDeviceInfo, AudioDevicesResponse, AudioManager};
use crate::network::device_sync::{
    DeviceSyncImportResult, DeviceSyncManager, DeviceSyncTicketPayload,
};
use crate::network::file_transfer::{
    AttachFileResponse, DeviceSyncTicket, DownloadAttachmentResult, FileTransferManager,
    ImportSyncResult, MAX_INLINE_ATTACHMENT_BYTES,
};
use crate::network::node::{NodeManager, NodeStatus, UserProfile};
use crate::network::room::{RoomGossipMessage, RoomManager, RoomState};
use crate::storage::db::Database;
use crate::storage::models::{Contact, Message};

#[tauri::command]
pub async fn get_my_profile(node_manager: State<'_, NodeManager>) -> Result<UserProfile, String> {
    Ok(node_manager.get_my_profile().await)
}

#[tauri::command]
pub async fn update_profile(
    nickname: String,
    avatar_path: Option<String>,
    node_manager: State<'_, NodeManager>,
    room_manager: State<'_, RoomManager>,
    ft_manager: State<'_, Arc<FileTransferManager>>,
    app_handle: tauri::AppHandle,
) -> Result<UserProfile, String> {
    let updated = node_manager.update_profile(nickname, avatar_path).await?;
    room_manager
        .broadcast_profile_handshake(&updated.nickname, updated.avatar_hash.as_deref())
        .await;
    ft_manager
        .broadcast_profile_handshake(&updated.nickname, updated.avatar_hash.as_deref())
        .await;

    use tauri::Emitter;
    let _ = app_handle.emit("profile://updated", &updated);

    Ok(updated)
}

#[tauri::command]
pub async fn update_profile_avatar(
    avatar_bytes: Vec<u8>,
    node_manager: State<'_, NodeManager>,
    room_manager: State<'_, RoomManager>,
    ft_manager: State<'_, Arc<FileTransferManager>>,
    app_handle: tauri::AppHandle,
) -> Result<UserProfile, String> {
    if avatar_bytes.is_empty() {
        return Err("Avatar bytes cannot be empty".to_string());
    }

    // 1. Save and import into iroh-blobs & avatars dir
    let avatar_hash = ft_manager.save_and_import_avatar(&avatar_bytes).await?;

    // 2. Update local profile in SQLite and NodeManager
    let updated = node_manager.update_avatar_hash(Some(avatar_hash.clone())).await?;

    // 3. Broadcast ProfileHandshake to active room peers
    room_manager
        .broadcast_profile_handshake(&updated.nickname, Some(&avatar_hash))
        .await;

    // 4. Broadcast ProfileHandshake to DM contacts
    ft_manager
        .broadcast_profile_handshake(&updated.nickname, Some(&avatar_hash))
        .await;

    // 5. Emit event to frontend
    use tauri::Emitter;
    let _ = app_handle.emit("profile://updated", &updated);

    Ok(updated)
}

#[tauri::command]
pub async fn get_avatar(
    avatar_hash: String,
    ft_manager: State<'_, Arc<FileTransferManager>>,
) -> Result<Option<String>, String> {
    Ok(ft_manager.get_avatar_data_url(&avatar_hash).await)
}

#[tauri::command]
pub async fn add_contact(
    node_id: String,
    node_manager: State<'_, NodeManager>,
    app: tauri::AppHandle,
) -> Result<Contact, String> {
    let contact = node_manager.add_contact(node_id).await?;
    use tauri::Emitter;
    let _ = app.emit("dm-contact-requests://updated", ());
    let _ = app.emit("contacts://updated", ());
    Ok(contact)
}

#[tauri::command]
pub fn get_dm_contact_requests(db: State<'_, Database>) -> Result<Vec<String>, String> {
    db.get_dm_contact_requests().map_err(|error| error.to_string())
}

#[tauri::command]
pub fn dismiss_dm_contact_request(
    node_id: String,
    db: State<'_, Database>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    db.dismiss_dm_contact_request(&node_id).map_err(|error| error.to_string())?;
    use tauri::Emitter;
    let _ = app.emit("dm-contact-requests://updated", ());
    Ok(())
}

#[tauri::command]
pub async fn get_node_status(node_manager: State<'_, NodeManager>) -> Result<NodeStatus, String> {
    Ok(node_manager.get_status().await)
}

#[tauri::command]
pub async fn get_network_status(
    node_manager: State<'_, NodeManager>,
) -> Result<crate::ipc::events::NodeNetworkStatus, String> {
    Ok(node_manager.get_network_status().await)
}

#[tauri::command]
pub fn get_contacts(db: State<'_, Database>) -> Result<Vec<Contact>, String> {
    db.get_contacts().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_undelivered_messages(
    node_id: String,
    db: State<'_, Database>,
) -> Result<Vec<Message>, String> {
    db.get_undelivered_messages(&node_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn list_audio_devices(
    audio_manager: State<'_, Arc<AudioManager>>,
) -> Result<AudioDevicesResponse, String> {
    let am = audio_manager.inner().clone();
    tokio::task::spawn_blocking(move || am.list_devices())
        .await
        .map_err(|e| format!("Failed to list audio devices: {e}"))
}

#[tauri::command]
pub async fn list_audio_input_devices(
    audio_manager: State<'_, Arc<AudioManager>>,
) -> Result<Vec<AudioDeviceInfo>, String> {
    let am = audio_manager.inner().clone();
    tokio::task::spawn_blocking(move || am.list_devices().input_devices)
        .await
        .map_err(|e| format!("Failed to list input devices: {e}"))
}

#[tauri::command]
pub async fn list_audio_output_devices(
    audio_manager: State<'_, Arc<AudioManager>>,
) -> Result<Vec<AudioDeviceInfo>, String> {
    let am = audio_manager.inner().clone();
    tokio::task::spawn_blocking(move || am.list_devices().output_devices)
        .await
        .map_err(|e| format!("Failed to list output devices: {e}"))
}

#[tauri::command]
pub async fn set_input_device(
    name: String,
    audio_manager: State<'_, Arc<AudioManager>>,
) -> Result<(), String> {
    let am = audio_manager.inner().clone();
    tokio::task::spawn_blocking(move || {
        let dev = if name.is_empty() || name == "default" {
            None
        } else {
            Some(name.as_str())
        };
        am.set_input_device(dev)?;
        am.db.set_setting("input_device", dev.unwrap_or("default")).map_err(|error| error.to_string())
    })
    .await
    .map_err(|e| format!("Failed to set input device: {e}"))?
}

#[tauri::command]
pub async fn set_output_device(
    name: String,
    audio_manager: State<'_, Arc<AudioManager>>,
) -> Result<(), String> {
    let am = audio_manager.inner().clone();
    tokio::task::spawn_blocking(move || {
        let dev = if name.is_empty() || name == "default" {
            None
        } else {
            Some(name.as_str())
        };
        am.set_output_device(dev)?;
        am.db.set_setting("output_device", dev.unwrap_or("default")).map_err(|error| error.to_string())
    })
    .await
    .map_err(|e| format!("Failed to set output device: {e}"))?
}

#[tauri::command]
pub async fn ensure_audio_started(
    audio_manager: State<'_, Arc<AudioManager>>,
) -> Result<(), String> {
    let am = audio_manager.inner().clone();
    tokio::task::spawn_blocking(move || am.ensure_streams_started())
        .await
        .map_err(|e| format!("Failed to reinitialize audio streams: {e}"))?
}

#[tauri::command]
pub async fn request_mic_permission(
    audio_manager: State<'_, Arc<AudioManager>>,
) -> Result<bool, String> {
    let am = audio_manager.inner().clone();
    tokio::task::spawn_blocking(move || {
        let granted = crate::network::mobile_service::request_android_mic_permission();
        if granted {
            let _ = am.ensure_streams_started();
        }
        granted
    })
    .await
    .map_err(|e| format!("Failed to request microphone permission: {e}"))
}

#[tauri::command]
pub fn set_mute(
    muted: bool,
    audio_manager: State<'_, Arc<AudioManager>>,
) -> Result<(), String> {
    audio_manager.set_mute(muted);
    Ok(())
}

#[tauri::command]
pub fn set_deafen(
    deafened: bool,
    audio_manager: State<'_, Arc<AudioManager>>,
) -> Result<(), String> {
    audio_manager.set_deafen(deafened);
    Ok(())
}

#[tauri::command]
pub fn set_peer_volume(
    node_id: String,
    volume: f32,
    audio_manager: State<'_, Arc<AudioManager>>,
) -> Result<(), String> {
    if !(0.0..=2.0).contains(&volume) {
        return Err("Volume out of range [0.0, 2.0]".to_string());
    }
    audio_manager.set_peer_volume(&node_id, volume)
}

#[tauri::command]
pub fn set_microphone_gain(
    gain: f32,
    audio_manager: State<'_, Arc<AudioManager>>,
) -> Result<(), String> {
    if !(0.0..=2.0).contains(&gain) {
        return Err("Gain out of range [0.0, 2.0]".to_string());
    }
    audio_manager.set_microphone_gain(gain);
    Ok(())
}

#[tauri::command]
pub fn set_master_volume(
    volume: f32,
    audio_manager: State<'_, Arc<AudioManager>>,
) -> Result<(), String> {
    if !(0.0..=2.0).contains(&volume) {
        return Err("Volume out of range [0.0, 2.0]".to_string());
    }
    audio_manager.set_master_volume(volume);
    Ok(())
}

#[tauri::command]
pub async fn set_mic_test(
    enabled: bool,
    audio_manager: State<'_, Arc<AudioManager>>,
) -> Result<(), String> {
    let am = audio_manager.inner().clone();
    tokio::task::spawn_blocking(move || {
        am.set_mic_test(enabled);
    })
    .await
    .map_err(|e| format!("Failed to toggle mic test: {e}"))?;
    Ok(())
}

#[tauri::command]
pub async fn set_meter_active(
    active: bool,
    audio_manager: State<'_, Arc<AudioManager>>,
) -> Result<(), String> {
    let am = audio_manager.inner().clone();
    tokio::task::spawn_blocking(move || {
        am.set_meter_active(active);
    })
    .await
    .map_err(|e| format!("Failed to set meter active: {e}"))?;
    Ok(())
}

#[tauri::command]
pub fn set_vad_threshold(
    threshold: f32,
    audio_manager: State<'_, Arc<AudioManager>>,
) -> Result<(), String> {
    if !(0.0..=1.0).contains(&threshold) {
        return Err("Threshold out of range [0.0, 1.0]".to_string());
    }
    audio_manager.set_vad_threshold(threshold);
    Ok(())
}


#[tauri::command]
pub async fn transfer_host(
    target_node_id: String,
    room_manager: State<'_, RoomManager>,
) -> Result<(), String> {
    room_manager.transfer_host(&target_node_id).await
}

#[tauri::command]
pub async fn get_room_state(
    room_manager: State<'_, RoomManager>,
) -> Result<Option<RoomState>, String> {
    room_manager.get_room_state().await
}

#[tauri::command]
pub async fn get_room_ticket(
    room_manager: State<'_, RoomManager>,
) -> Result<Option<String>, String> {
    Ok(room_manager.get_room_ticket().await)
}

#[tauri::command]
pub async fn start_direct_call(
    recipient_node_id: String,
    room_manager: State<'_, RoomManager>,
    ft_manager: State<'_, Arc<FileTransferManager>>,
    db: State<'_, Database>,
) -> Result<RoomState, String> {
    let recipient = iroh::PublicKey::from_str(&recipient_node_id)
        .map_err(|_| "Invalid recipient node ID".to_string())?;
    let recipient_node_id = recipient.to_string();
    let session = room_manager.create_direct_call(recipient).await?;
    let state = session.state.read().await.clone();
    let ticket = state.ticket.clone().ok_or_else(|| "Call invitation is unavailable".to_string())?;
    let ring = crate::network::file_transfer::DmPayload::DirectCallRing {
        caller_id: session.local_node_id.clone(),
        room_ticket: ticket.clone(),
    };
    let ft_manager = ft_manager.inner().clone();
    let manager = room_manager.inner().clone();
    let approved = db.dm_contact_accepted(&recipient_node_id).unwrap_or(false);
    tokio::spawn(async move {
        if !manager.get_current_room().await.is_some_and(|room| Arc::ptr_eq(&room, &session)) {
            return;
        }
        if let Err(err) = ft_manager.send_direct_call_ring(&recipient_node_id, ring).await {
            eprintln!("[Call] Could not ring {recipient_node_id}: {err}");
            if approved && manager.get_current_room().await.is_some_and(|room| Arc::ptr_eq(&room, &session)) {
                let invite = format!("📞 Incoming 1-on-1 Call: {ticket}");
                let _ = ft_manager.send_direct_message(&recipient_node_id, &invite, None, None).await;
            }
        }
    });

    crate::network::mobile_service::set_foreground_call_service(
        true,
        "VoxP2P",
        "Активный защищенный звонок",
    );

    Ok(state)
}

#[tauri::command]
pub async fn join_room(
    room_id: String,
    host_id: Option<String>,
    room_manager: State<'_, RoomManager>,
) -> Result<RoomState, String> {
    let session = room_manager
        .create_or_join_room(&room_id, host_id.as_deref())
        .await?;
    let st = session.state.read().await;

    crate::network::mobile_service::set_foreground_call_service(
        true,
        "VoxP2P",
        "Активный защищенный звонок",
    );

    Ok(st.clone())
}

#[tauri::command]
pub async fn leave_room(room_manager: State<'_, RoomManager>) -> Result<(), String> {
    crate::network::mobile_service::set_foreground_call_service(false, "", "");
    room_manager.leave_room().await;
    Ok(())
}

async fn maybe_broadcast_room_attachment(
    room_manager: &RoomManager,
    chat_id: &Option<String>,
    resp: &AttachFileResponse,
) {
    if let Some(target) = chat_id {
        if let Some(room) = room_manager.get_current_room().await {
            if &room.room_id == target {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as i64;
                let gossip_msg = RoomGossipMessage::ChatMessage {
                    message_id: resp.id.clone(),
                    sender_id: room.local_node_id.clone(),
                    content: resp.text.clone(),
                    attachment_hash: Some(resp.attachment_hash.clone()),
                    attachment_name: Some(resp.attachment_name.clone()),
                    timestamp: now,
                };
                if let Err(e) = room.broadcast_gossip(gossip_msg).await {
                    eprintln!("[VoxP2P] [Room] Failed to broadcast attachment: {e}");
                }
            }
        }
    }
}

#[tauri::command]
pub async fn attach_file(
    file_path: String,
    chat_id: Option<String>,
    text: Option<String>,
    ft_manager: State<'_, Arc<FileTransferManager>>,
    room_manager: State<'_, RoomManager>,
) -> Result<AttachFileResponse, String> {
    let resp = ft_manager.attach_file(&file_path, chat_id.clone(), text).await?;
    maybe_broadcast_room_attachment(&room_manager, &chat_id, &resp).await;
    Ok(resp)
}

#[tauri::command]
pub async fn attach_file_bytes(
    request: tauri::ipc::Request<'_>,
    ft_manager: State<'_, Arc<FileTransferManager>>,
    room_manager: State<'_, RoomManager>,
) -> Result<AttachFileResponse, String> {
    let tauri::ipc::InvokeBody::Raw(body) = request.body() else {
        return Err("Attachment upload requires a binary payload".to_string());
    };
    let (meta, data) = decode_attachment_upload(body)?;
    let resp = ft_manager
        .attach_file_bytes(&meta.filename, bytes::Bytes::copy_from_slice(data), meta.chat_id.clone(), meta.text)
        .await?;
    maybe_broadcast_room_attachment(&room_manager, &meta.chat_id, &resp).await;
    Ok(resp)
}

#[derive(serde::Deserialize)]
struct AttachmentUpload {
    filename: String,
    chat_id: Option<String>,
    text: Option<String>,
}

fn decode_attachment_upload(body: &[u8]) -> Result<(AttachmentUpload, &[u8]), String> {
    const MAX_METADATA_BYTES: usize = 64 * 1024;
    let (length, rest) = body.split_first_chunk::<4>()
        .ok_or_else(|| "Missing attachment metadata length".to_string())?;
    let length = u32::from_le_bytes(*length) as usize;
    if length > MAX_METADATA_BYTES {
        return Err("Attachment metadata exceeds the size limit".to_string());
    }
    let (metadata, data) = rest.split_at_checked(length)
        .ok_or_else(|| "Truncated attachment metadata".to_string())?;
    if data.len() > MAX_INLINE_ATTACHMENT_BYTES {
        return Err("Attachment exceeds the 64 MiB limit for binary uploads".to_string());
    }
    let metadata = serde_json::from_slice(metadata).map_err(|error| error.to_string())?;
    Ok((metadata, data))
}

#[cfg(test)]
#[test]
fn binary_attachment_upload_keeps_utf8_metadata_and_raw_bytes() {
    let metadata = r#"{"filename":"файл.png","chat_id":"group","text":"Текст"}"#.as_bytes();
    let mut body = (metadata.len() as u32).to_le_bytes().to_vec();
    body.extend_from_slice(metadata);
    body.extend_from_slice(&[0, 0x80, 0xff]);
    let (meta, data) = decode_attachment_upload(&body).unwrap();
    assert_eq!(meta.filename, "файл.png");
    assert_eq!(meta.text.as_deref(), Some("Текст"));
    assert_eq!(data, [0, 0x80, 0xff]);
    assert!(decode_attachment_upload(&body[..5]).is_err());
}

#[tauri::command]
pub async fn download_attachment(
    node_id: String,
    blob_hash: String,
    save_path: Option<String>,
    filename: Option<String>,
    ft_manager: State<'_, Arc<FileTransferManager>>,
) -> Result<DownloadAttachmentResult, String> {
    ft_manager
        .download_attachment(
            &node_id,
            &blob_hash,
            save_path.as_deref().unwrap_or(""),
            filename.as_deref(),
        )
        .await
}

#[tauri::command]
pub async fn get_attachment_preview(
    attachment_hash: String,
    attachment_name: Option<String>,
    ft_manager: State<'_, Arc<FileTransferManager>>,
) -> Result<Option<String>, String> {
    Ok(ft_manager
        .get_attachment_preview(&attachment_hash, attachment_name.as_deref())
        .await)
}

#[tauri::command]
pub async fn send_room_message(
    content: String,
    attachment_hash: Option<String>,
    attachment_name: Option<String>,
    room_manager: State<'_, RoomManager>,
) -> Result<Message, String> {
    room_manager
        .send_room_chat(content, attachment_hash, attachment_name)
        .await
}

#[tauri::command]
pub async fn send_direct_message(
    recipient_node_id: String,
    content: String,
    attachment_hash: Option<String>,
    attachment_name: Option<String>,
    ft_manager: State<'_, Arc<FileTransferManager>>,
) -> Result<Message, String> {
    ft_manager
        .send_direct_message(
            &recipient_node_id,
            &content,
            attachment_hash,
            attachment_name,
        )
        .await
}

#[tauri::command]
pub async fn send_message(
    chat_id: String,
    content: String,
    attachment_hash: Option<String>,
    attachment_name: Option<String>,
    room_manager: State<'_, RoomManager>,
    ft_manager: State<'_, Arc<FileTransferManager>>,
) -> Result<Message, String> {
    let current_room_opt = room_manager.get_current_room().await;
    if let Some(room) = current_room_opt {
        if room.room_id == chat_id {
            return room.send_room_chat(content, attachment_hash, attachment_name).await;
        }
    }

    if iroh::PublicKey::from_str(&chat_id).is_err() {
        return Err(format!(
            "Not connected to room '{chat_id}'. Join a room before sending messages."
        ));
    }

    ft_manager
        .send_direct_message(&chat_id, &content, attachment_hash, attachment_name)
        .await
}

#[tauri::command]
pub fn get_messages(
    chat_id: String,
    limit: Option<usize>,
    db: State<'_, Database>,
) -> Result<Vec<Message>, String> {
    db.get_messages_for_chat(&chat_id, limit.unwrap_or(50))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn edit_message(
    message_id: String,
    new_content: String,
    db: State<'_, Database>,
    room_manager: State<'_, RoomManager>,
    ft_manager: State<'_, Arc<FileTransferManager>>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    let msg = db
        .get_message(&message_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "Message not found".to_string())?;
    if msg.sender_id != room_manager.get_local_node_id().await {
        return Err("Only the author can edit this message".to_string());
    }
    let active_room = room_manager.get_current_room().await.filter(|room| room.room_id == msg.chat_id);
    if active_room.is_some() {
        crate::network::room::validate_room_message(&new_content, None)?;
    }

    db.edit_message(&message_id, &new_content)
        .map_err(|e| e.to_string())?;

    use tauri::Emitter;
    let _ = app_handle.emit(
        crate::ipc::events::EVENT_CHAT_MESSAGE_EDITED,
        crate::ipc::events::MessageEditedPayload {
            message_id: message_id.clone(),
            new_content: new_content.clone(),
        },
    );

    // If chat_id matches active room, broadcast gossip
    if let Some(room) = active_room {
        return room.broadcast_gossip(RoomGossipMessage::MessageEdited { message_id, new_content }).await;
    }

    // Otherwise send DmPayload::MessageEdited over DM_ALPN
    let recipient_id = if msg.sender_id == msg.chat_id {
        msg.sender_id
    } else {
        msg.chat_id
    };
    let payload = crate::network::file_transfer::DmPayload::MessageEdited {
        message_id,
        new_content,
    };
    let _ = ft_manager.send_dm_payload(&recipient_id, payload).await;

    Ok(())
}

#[tauri::command]
pub async fn delete_message(
    message_id: String,
    for_everyone: Option<bool>,
    db: State<'_, Database>,
    room_manager: State<'_, RoomManager>,
    ft_manager: State<'_, Arc<FileTransferManager>>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    let for_everyone = for_everyone.unwrap_or(false);
    let msg_opt = db.get_message(&message_id).map_err(|e| e.to_string())?;
    if for_everyone {
        if let Some(msg) = &msg_opt {
            if msg.sender_id != room_manager.get_local_node_id().await {
                return Err("Only the author can delete this message for everyone".to_string());
            }
        }
    }

    db.delete_message(&message_id).map_err(|e| e.to_string())?;

    use tauri::Emitter;
    let _ = app_handle.emit(
        crate::ipc::events::EVENT_CHAT_MESSAGE_DELETED,
        crate::ipc::events::MessageDeletedPayload {
            message_id: message_id.clone(),
        },
    );

    if for_everyone {
        if let Some(msg) = msg_opt {
            let current_room_opt = room_manager.get_current_room().await;
            if let Some(room) = current_room_opt {
                if room.room_id == msg.chat_id {
                    return room.broadcast_gossip(RoomGossipMessage::MessageDeleted { message_id }).await;
                }
            }

            let recipient_id = if msg.sender_id == msg.chat_id {
                msg.sender_id
            } else {
                msg.chat_id
            };
            let payload = crate::network::file_transfer::DmPayload::MessageDeleted {
                message_id,
            };
            let _ = ft_manager.send_dm_payload(&recipient_id, payload).await;
        }
    }

    Ok(())
}

#[tauri::command]
pub async fn delete_contact(
    node_id: String,
    db: State<'_, Database>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    db.delete_contact(&node_id).map_err(|e| e.to_string())?;
    use tauri::Emitter;
    let _ = app_handle.emit("contacts://updated", ());
    Ok(())
}

#[tauri::command]
pub fn set_rnnoise(
    enabled: bool,
    audio_manager: State<'_, Arc<AudioManager>>,
) -> Result<(), String> {
    audio_manager.set_rnnoise(enabled);
    Ok(())
}

#[tauri::command]
pub async fn set_bypass_vpn(
    bypass: bool,
    node_manager: State<'_, NodeManager>,
) -> Result<(), String> {
    node_manager.set_bypass_vpn(bypass).await;
    Ok(())
}

#[tauri::command]
pub fn get_app_settings(db: State<'_, Database>) -> Result<HashMap<String, String>, String> {
    db.get_all_settings().map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn set_app_setting(
    key: String,
    value: String,
    db: State<'_, Database>,
    node_manager: State<'_, NodeManager>,
    audio_manager: State<'_, Arc<AudioManager>>,
) -> Result<(), String> {
    if key == "dm_contacts_only" && !matches!(value.as_str(), "true" | "false") {
        return Err("Invalid contacts-only setting".to_string());
    }
    db.set_setting(&key, &value).map_err(|e| e.to_string())?;

    match key.as_str() {
        "bypass_vpn" => {
            let bypass = value == "true";
            node_manager.set_bypass_vpn(bypass).await;
        }
        "rnnoise_enabled" => {
            let enabled = value == "true";
            audio_manager.set_rnnoise(enabled);
        }
        "vad_threshold" => {
            if let Ok(thresh) = value.parse::<f32>() {
                audio_manager.set_vad_threshold(thresh);
            }
        }
        "input_device" => {
            let dev = if value.is_empty() || value == "default" {
                None
            } else {
                Some(value.as_str())
            };
            let _ = audio_manager.set_input_device(dev);
        }
        "output_device" => {
            let dev = if value.is_empty() || value == "default" {
                None
            } else {
                Some(value.as_str())
            };
            let _ = audio_manager.set_output_device(dev);
        }
        _ => {}
    }

    Ok(())
}

#[tauri::command]
pub async fn save_theme(
    theme_name: String,
    theme_json: String,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    use tauri::Manager;
    let app_data_dir = app_handle
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| std::path::PathBuf::from("."));
    std::fs::create_dir_all(&app_data_dir).map_err(|e| e.to_string())?;
    let themes_file = app_data_dir.join("themes.json");

    let mut map: std::collections::HashMap<String, serde_json::Value> = if themes_file.exists() {
        let data = std::fs::read_to_string(&themes_file).unwrap_or_else(|_| "{}".to_string());
        serde_json::from_str(&data).unwrap_or_default()
    } else {
        std::collections::HashMap::new()
    };

    let val: serde_json::Value =
        serde_json::from_str(&theme_json).map_err(|e| format!("Invalid theme JSON: {e}"))?;
    map.insert(theme_name, val);

    let serialized = serde_json::to_string_pretty(&map).map_err(|e| e.to_string())?;
    std::fs::write(&themes_file, serialized).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn get_saved_themes(app_handle: tauri::AppHandle) -> Result<String, String> {
    use tauri::Manager;
    let app_data_dir = app_handle
        .path()
        .app_data_dir()
        .unwrap_or_else(|_| std::path::PathBuf::from("."));
    let themes_file = app_data_dir.join("themes.json");
    if themes_file.exists() {
        std::fs::read_to_string(&themes_file).map_err(|e| e.to_string())
    } else {
        Ok("{}".to_string())
    }
}

#[tauri::command]
pub async fn sync_devices(
    ft_manager: State<'_, Arc<FileTransferManager>>,
) -> Result<DeviceSyncTicket, String> {
    ft_manager.sync_devices().await
}

#[tauri::command]
pub async fn import_sync_ticket(
    ticket: String,
    confirmed: bool,
    ft_manager: State<'_, Arc<FileTransferManager>>,
) -> Result<ImportSyncResult, String> {
    if !confirmed {
        return Err("Confirm the history import first".to_string());
    }
    ft_manager.import_sync_ticket(&ticket).await
}

#[tauri::command]
pub async fn start_device_sync_host(
    sync_manager: State<'_, DeviceSyncManager>,
) -> Result<DeviceSyncTicketPayload, String> {
    sync_manager.start_device_sync_host().await
}

#[tauri::command]
pub async fn stop_device_sync_host(
    ticket: String,
    sync_manager: State<'_, DeviceSyncManager>,
) -> Result<(), String> {
    sync_manager.stop_device_sync_host(&ticket).await
}

#[tauri::command]
pub async fn import_from_sync_qr(
    qr_string: String,
    confirmed: bool,
    sync_manager: State<'_, DeviceSyncManager>,
    room_manager: State<'_, RoomManager>,
) -> Result<DeviceSyncImportResult, String> {
    if !confirmed {
        return Err("Confirm the account import first".to_string());
    }
    let result = sync_manager.import_from_sync_qr(&qr_string).await;
    room_manager.leave_room_if_identity_changed().await;
    result
}

#[tauri::command]
pub async fn start_call_foreground_service(
    title: Option<String>,
    text: Option<String>,
) -> Result<(), String> {
    let t = title.unwrap_or_else(|| "VoxP2P".to_string());
    let txt = text.unwrap_or_else(|| "Активный защищенный звонок".to_string());
    crate::network::mobile_service::set_foreground_call_service(true, &t, &txt);
    Ok(())
}

#[tauri::command]
pub async fn stop_call_foreground_service() -> Result<(), String> {
    crate::network::mobile_service::set_foreground_call_service(false, "", "");
    Ok(())
}
