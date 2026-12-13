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
use crate::network::node::{parse_node_id, NodeManager, NodeStatus, UserProfile};
use crate::network::room::{RoomGossipMessage, RoomManager, RoomState};
use crate::storage::db::Database;
use crate::storage::models::{Contact, DmOperation, Message};
use crate::storage::settings::{parse_device_name, AppSetting};
use base64::{Engine as _, engine::general_purpose::STANDARD};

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
pub async fn get_dm_contact_requests(db: State<'_, Database>) -> Result<Vec<String>, String> {
    db.background().get_dm_contact_requests().await.map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn dismiss_dm_contact_request(
    node_id: String,
    db: State<'_, Database>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    let node_id = parse_node_id(&node_id)?.to_string();
    db.background().dismiss_dm_contact_request(&node_id).await.map_err(|error| error.to_string())?;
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
pub async fn get_contacts(db: State<'_, Database>) -> Result<Vec<Contact>, String> {
    db.background().get_contacts().await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_undelivered_messages(
    node_id: String,
    db: State<'_, Database>,
) -> Result<Vec<Message>, String> {
    db.background().get_undelivered_messages(&node_id).await.map_err(|e| e.to_string())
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
    save_audio_device(audio_manager.inner().clone(), parse_device_name(&name)?, true).await
}

#[tauri::command]
pub async fn set_output_device(
    name: String,
    audio_manager: State<'_, Arc<AudioManager>>,
) -> Result<(), String> {
    save_audio_device(audio_manager.inner().clone(), parse_device_name(&name)?, false).await
}

async fn save_audio_device(
    audio_manager: Arc<AudioManager>,
    name: Option<&str>,
    input: bool,
) -> Result<(), String> {
    let name = name.map(str::to_owned);
    tokio::task::spawn_blocking(move || {
        let name = name.as_deref();
        let key = if input {
            audio_manager.set_input_device(name)?;
            "input_device"
        } else {
            audio_manager.set_output_device(name)?;
            "output_device"
        };
        audio_manager.db.set_setting(key, name.unwrap_or("default")).map_err(|error| error.to_string())
    })
    .await
    .map_err(|e| format!("Failed to set audio device: {e}"))?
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
pub async fn request_android_camera_permission() -> Result<bool, String> {
    tokio::task::spawn_blocking(crate::network::mobile_service::request_android_camera_permission)
        .await
        .map_err(|e| format!("Failed to request camera permission: {e}"))
}

#[tauri::command]
pub fn set_mute(
    muted: bool,
    audio_manager: State<'_, Arc<AudioManager>>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    audio_manager.set_mute(muted);
    #[cfg(desktop)]
    crate::refresh_tray_labels(&app);
    #[cfg(not(desktop))]
    let _ = app;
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
pub async fn set_peer_volume(
    node_id: String,
    volume: f32,
    audio_manager: State<'_, Arc<AudioManager>>,
) -> Result<(), String> {
    if !(0.0..=2.0).contains(&volume) {
        return Err("Volume out of range [0.0, 2.0]".to_string());
    }
    let audio = audio_manager.inner().clone();
    tokio::task::spawn_blocking(move || audio.set_peer_volume(&node_id, volume))
        .await.map_err(|error| error.to_string())?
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
    language: State<'_, crate::native_language::NativeLanguage>,
) -> Result<RoomState, String> {
    let recipient = parse_node_id(&recipient_node_id)?;
    let recipient_node_id = recipient.to_string();
    let session = room_manager.create_direct_call(recipient).await?;
    let state = session.state.read().await.clone();
    let ticket = state.ticket.clone().ok_or_else(|| "Call invitation is unavailable".to_string())?;
    if let Err(error) = ft_manager.queue_call_ring(&recipient_node_id, ticket, &session).await {
        room_manager.leave_room_if_current(&session).await;
        return Err(error);
    }

    crate::network::mobile_service::set_foreground_call_service(true, None, None, language.current().as_deref());

    Ok(state)
}

#[tauri::command]
pub async fn join_room(
    room_id: String,
    host_id: Option<String>,
    room_manager: State<'_, RoomManager>,
    language: State<'_, crate::native_language::NativeLanguage>,
) -> Result<RoomState, String> {
    let session = room_manager
        .create_or_join_room(&room_id, host_id.as_deref())
        .await?;
    let st = session.state.read().await;

    crate::network::mobile_service::set_foreground_call_service(true, None, None, language.current().as_deref());

    Ok(st.clone())
}

#[tauri::command]
pub async fn leave_room(room_manager: State<'_, RoomManager>) -> Result<(), String> {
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
                    tracing::warn!("Failed to broadcast attachment: {e}");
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
    let (meta, data) = decode_attachment_request(request.body())?;
    let resp = ft_manager
        .attach_file_bytes(&meta.filename, data, meta.chat_id.clone(), meta.text)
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

const MAX_ATTACHMENT_METADATA_BYTES: usize = 64 * 1024;
const MAX_ENCODED_ATTACHMENT_BYTES: usize =
    (4 + MAX_ATTACHMENT_METADATA_BYTES + MAX_INLINE_ATTACHMENT_BYTES).div_ceil(3) * 4;

fn decode_attachment_request(
    payload: &tauri::ipc::InvokeBody,
) -> Result<(AttachmentUpload, bytes::Bytes), String> {
    match payload {
        tauri::ipc::InvokeBody::Raw(body) => {
            let (metadata, data) = decode_attachment_upload(body)?;
            Ok((metadata, bytes::Bytes::copy_from_slice(data)))
        }
        tauri::ipc::InvokeBody::Json(body) => {
            let encoded = body.get("base64").and_then(serde_json::Value::as_str)
                .ok_or("Attachment upload requires binary data or a base64 string")?;
            if encoded.len() > MAX_ENCODED_ATTACHMENT_BYTES {
                return Err("Encoded attachment exceeds the upload limit".to_string());
            }
            let decoded = STANDARD.decode(encoded)
                .map_err(|_| "Invalid base64 attachment upload".to_string())?;
            let (metadata, data) = decode_attachment_upload(&decoded)?;
            let offset = decoded.len() - data.len();
            Ok((metadata, bytes::Bytes::from(decoded).slice(offset..)))
        }
    }
}

fn decode_attachment_upload(body: &[u8]) -> Result<(AttachmentUpload, &[u8]), String> {
    let (length, rest) = body.split_first_chunk::<4>()
        .ok_or_else(|| "Missing attachment metadata length".to_string())?;
    let length = u32::from_le_bytes(*length) as usize;
    if length > MAX_ATTACHMENT_METADATA_BYTES {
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
    let encoded = tauri::ipc::InvokeBody::Json(serde_json::json!({ "base64": STANDARD.encode(&body) }));
    let (meta, data) = decode_attachment_request(&encoded).unwrap();
    assert_eq!(meta.filename, "файл.png");
    assert_eq!(meta.text.as_deref(), Some("Текст"));
    assert_eq!(data.as_ref(), [0, 0x80, 0xff]);
    let malformed = tauri::ipc::InvokeBody::Json(serde_json::json!({ "base64": "%" }));
    assert!(decode_attachment_request(&malformed).is_err());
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
    let recipient_node_id = parse_node_id(&recipient_node_id)?.to_string();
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

    let recipient = parse_node_id(&chat_id).map_err(|_| {
        format!("Not connected to room '{chat_id}'. Join a room before sending messages.")
    })?.to_string();

    ft_manager
        .send_direct_message(&recipient, &content, attachment_hash, attachment_name)
        .await
}

#[tauri::command]
pub async fn get_messages(
    chat_id: String,
    limit: Option<usize>,
    before_timestamp: Option<i64>,
    before_id: Option<String>,
    db: State<'_, Database>,
) -> Result<Vec<Message>, String> {
    if before_id.is_some() && before_timestamp.is_none() {
        return Err("A message ID cursor requires before_timestamp".to_string());
    }
    let limit = limit.unwrap_or(50).min(200);
    db.run(move |db| db.get_messages_page(&chat_id, limit, before_timestamp, before_id.as_deref()))
        .await.map_err(|error| error.to_string())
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
    let msg = db.background()
        .get_message(&message_id).await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "Message not found".to_string())?;
    let local_id = room_manager.get_local_node_id().await;
    if msg.sender_id != local_id {
        return Err("Only the author can edit this message".to_string());
    }
    let active_room = room_manager.get_current_room().await.filter(|room| room.room_id == msg.chat_id);
    if active_room.is_none() && iroh::PublicKey::from_str(&msg.chat_id).is_ok() {
        ft_manager.queue_message_operation(&msg.chat_id, DmOperation::Edit {
            message_id: message_id.clone(), new_content: new_content.clone(),
        }).await?;
    } else {
        crate::network::room::validate_room_message(&new_content, None)?;
        let edited = db.background()
            .edit_authored_message(&message_id, &msg.chat_id, &local_id, &new_content)
            .await
            .map_err(|e| e.to_string())?;
        if !edited {
            return Err("Message is no longer available to edit".to_string());
        }
    }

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
    let msg_opt = db.background().get_message(&message_id).await.map_err(|e| e.to_string())?;
    let remote_message = msg_opt.as_ref().filter(|_| for_everyone);
    if let Some(msg) = remote_message {
        if msg.sender_id != room_manager.get_local_node_id().await {
            return Err("Only the author can delete this message for everyone".to_string());
        }
    }
    let active_room = if let Some(msg) = remote_message {
        room_manager.get_current_room().await.filter(|room| room.room_id == msg.chat_id)
    } else {
        None
    };
    if let Some(msg) = remote_message.filter(|msg| active_room.is_none() && iroh::PublicKey::from_str(&msg.chat_id).is_ok()) {
        ft_manager.queue_message_operation(&msg.chat_id, DmOperation::Delete { message_id: message_id.clone() }).await?;
    } else {
        db.background().delete_message(&message_id).await.map_err(|e| e.to_string())?;
    }

    use tauri::Emitter;
    let _ = app_handle.emit(
        crate::ipc::events::EVENT_CHAT_MESSAGE_DELETED,
        crate::ipc::events::MessageDeletedPayload {
            message_id: message_id.clone(),
        },
    );

    if let Some(room) = active_room {
        return room.broadcast_gossip(RoomGossipMessage::MessageDeleted { message_id }).await;
    }

    Ok(())
}

#[tauri::command]
pub async fn delete_contact(
    node_id: String,
    db: State<'_, Database>,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    let node_id = parse_node_id(&node_id)?.to_string();
    db.background().delete_contact(&node_id).await.map_err(|e| e.to_string())?;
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
pub async fn get_app_settings(db: State<'_, Database>) -> Result<HashMap<String, String>, String> {
    let mut settings = db.background().get_all_settings().await.map_err(|e| e.to_string())?;
    settings.retain(|key, value| AppSetting::parse(key, value).is_ok());
    Ok(settings)
}

#[tauri::command]
pub async fn set_app_setting(
    key: String,
    value: String,
    db: State<'_, Database>,
    audio_manager: State<'_, Arc<AudioManager>>,
    language: State<'_, crate::native_language::NativeLanguage>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    let setting = AppSetting::parse(&key, &value)?;
    match setting {
        AppSetting::InputDevice(name) => {
            return save_audio_device(audio_manager.inner().clone(), name, true).await;
        }
        AppSetting::OutputDevice(name) => {
            return save_audio_device(audio_manager.inner().clone(), name, false).await;
        }
        _ => {}
    }
    db.background().set_setting(&key, &value).await.map_err(|e| e.to_string())?;
    #[cfg(not(desktop))]
    let _ = app;

    match setting {
        AppSetting::RnNoise(enabled) => audio_manager.set_rnnoise(enabled),
        AppSetting::VadThreshold(threshold) => audio_manager.set_vad_threshold(threshold),
        AppSetting::Language(code) => {
            language.set(code);
            #[cfg(desktop)]
            crate::refresh_tray_labels(&app);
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
    language: State<'_, crate::native_language::NativeLanguage>,
) -> Result<(), String> {
    crate::network::mobile_service::set_foreground_call_service(
        true, title.as_deref(), text.as_deref(), language.current().as_deref(),
    );
    Ok(())
}

#[tauri::command]
pub async fn stop_call_foreground_service() -> Result<(), String> {
    crate::network::mobile_service::set_foreground_call_service(false, None, None, None);
    Ok(())
}
