const APP_COMMANDS: &[&str] = &[
    "get_my_profile",
    "update_profile",
    "add_contact",
    "dismiss_dm_contact_request",
    "get_dm_contact_requests",
    "get_node_status",
    "get_network_status",
    "get_contacts",
    "get_undelivered_messages",
    "list_audio_devices",
    "list_audio_input_devices",
    "list_audio_output_devices",
    "set_input_device",
    "set_output_device",
    "set_mute",
    "set_deafen",
    "set_peer_volume",
    "set_microphone_gain",
    "set_master_volume",
    "set_mic_test",
    "set_meter_active",
    "set_vad_threshold",
    "transfer_host",
    "get_room_state",
    "get_room_ticket",
    "join_room",
    "leave_room",
    "start_direct_call",
    "attach_file",
    "attach_file_bytes",
    "download_attachment",
    "get_attachment_preview",
    "send_room_message",
    "send_direct_message",
    "send_message",
    "get_messages",
    "set_rnnoise",
    "save_theme",
    "get_saved_themes",
    "start_device_sync_host",
    "stop_device_sync_host",
    "import_from_sync_qr",
    "update_profile_avatar",
    "get_avatar",
    "get_app_settings",
    "set_app_setting",
    "get_audio_shortcuts",
    "set_audio_shortcut",
    "set_audio_shortcut_capture",
    "set_audio_activation_mode",
    "edit_message",
    "delete_message",
    "delete_contact",
    "start_call_foreground_service",
    "stop_call_foreground_service",
    "ensure_audio_started",
    "request_mic_permission",
    "request_android_camera_permission",
];

fn main() {
    let attributes = tauri_build::Attributes::new().app_manifest(
        tauri_build::AppManifest::new().commands(APP_COMMANDS),
    );
    tauri_build::try_build(attributes).expect("failed to run tauri-build");

    // Delay-load comctl32.dll on Windows so `--lib` test binaries (which do not receive
    // tauri-build's `rustc-link-arg-bins` Common Controls v6 manifest) can start cleanly.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rustc-link-arg=/DELAYLOAD:comctl32.dll");
        println!("cargo:rustc-link-lib=delayimp");
    }
}
