pub mod audio;
#[cfg(desktop)]
mod audio_shortcuts;
mod diagnostics;
mod native_language;
pub mod ipc;
pub mod network;
pub mod storage;

#[cfg(desktop)]
const TRAY_ID: &str = "main-tray";

#[cfg(desktop)]
struct TrayMenu {
    open: tauri::menu::MenuItem<tauri::Wry>,
    mute: tauri::menu::MenuItem<tauri::Wry>,
    disconnect: tauri::menu::MenuItem<tauri::Wry>,
    quit: tauri::menu::MenuItem<tauri::Wry>,
}

#[cfg(desktop)]
fn refresh_tray_labels(app: &tauri::AppHandle) {
    let Some(menu) = app.try_state::<TrayMenu>() else { return };
    let language = app.state::<NativeLanguage>().current();
    let labels = native_language::tray_labels(language.as_deref());
    let muted = app.state::<Arc<AudioManager>>().is_muted();
    let mute = if muted { labels.unmute } else { labels.mute };
    for (item, label) in [
        (&menu.open, labels.open), (&menu.mute, mute),
        (&menu.disconnect, labels.disconnect), (&menu.quit, labels.quit),
    ] {
        if let Err(error) = item.set_text(label) {
            tracing::warn!(%error, "Could not update a tray menu label");
        }
    }
}

fn apply_muted(app: &tauri::AppHandle, audio: &AudioManager, muted: bool) {
    audio.set_mute(muted);
    #[cfg(desktop)]
    refresh_tray_labels(app);
    let _ = app.emit(ipc::events::EVENT_MUTE_TOGGLED, muted);
}

fn apply_deafened(app: &tauri::AppHandle, audio: &AudioManager, deafened: bool) {
    audio.set_deafen(deafened);
    let _ = app.emit(ipc::events::EVENT_DEAFEN_TOGGLED, deafened);
}

#[cfg(desktop)]
fn setup_system_tray(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    use tauri::tray::{TrayIconBuilder, TrayIconEvent, MouseButton};
    use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
    use tauri::Manager;

    let language = app.state::<NativeLanguage>().current();
    let labels = native_language::tray_labels(language.as_deref());
    let open_item = MenuItem::with_id(app, "open", labels.open, true, None::<&str>)?;
    let sep1 = PredefinedMenuItem::separator(app)?;
    let mute_item = MenuItem::with_id(app, "toggle_mute", labels.mute, true, None::<&str>)?;
    let disconnect_item = MenuItem::with_id(app, "disconnect_call", labels.disconnect, true, None::<&str>)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let quit_item = MenuItem::with_id(app, "quit", labels.quit, true, None::<&str>)?;

    let menu = Menu::with_items(
        app,
        &[&open_item, &sep1, &mute_item, &disconnect_item, &sep2, &quit_item],
    )?;

    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(move |app, event| {
            match event.id().as_ref() {
                "open" => {
                    if let Some(window) = app.get_webview_window("main") {
                        let _ = window.show();
                        let _ = window.unminimize();
                        let _ = window.set_focus();
                    }
                }
                "toggle_mute" => {
                    if let Some(audio_manager) = app.try_state::<Arc<AudioManager>>() {
                        apply_muted(app, &audio_manager, !audio_manager.is_muted());
                    }
                }
                "disconnect_call" => {
                    if let Some(room_manager) = app.try_state::<RoomManager>() {
                        let rm = room_manager.inner().clone();
                        tauri::async_runtime::spawn(async move {
                            rm.leave_room().await;
                        });
                    }
                }
                "quit" => {
                    app.exit(0);
                }
                _ => {}
            }
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } = event {
                let app = tray.app_handle();
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.show();
                    let _ = window.unminimize();
                    let _ = window.set_focus();
                }
            }
        });

    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }

    builder.build(app)?;
    app.manage(TrayMenu { open: open_item, mute: mute_item, disconnect: disconnect_item, quit: quit_item });

    Ok(())
}

use std::sync::Arc;
use tauri::{Emitter, Manager};
use audio::AudioManager;
use native_language::NativeLanguage;
use ipc::commands::{
    add_contact,
    attach_file,
    attach_file_bytes,
    delete_contact,
    dismiss_dm_contact_request,
    delete_message,
    download_attachment,
    edit_message,
    ensure_audio_started,
    get_attachment_preview,
    get_contacts,
    get_dm_contact_requests,
    get_messages,
    get_my_profile,
    get_network_status,
    get_node_status,
    get_room_state,
    get_room_ticket,
    get_saved_themes,
    get_undelivered_messages,
    import_from_sync_qr,
    join_room,
    leave_room,
    list_audio_devices,
    list_audio_input_devices,
    list_audio_output_devices,
    request_mic_permission,
    request_android_camera_permission,
    save_theme,
    send_direct_message,
    send_message,
    send_room_message,
    set_deafen,
    set_input_device,
    set_master_volume,
    set_meter_active,
    set_mic_test,
    set_microphone_gain,
    set_mute,
    set_output_device,
    set_peer_volume,
    set_rnnoise,
    set_vad_threshold,
    start_device_sync_host,
    stop_device_sync_host,
    start_direct_call,
    transfer_host,
    update_profile,
    update_profile_avatar,
    get_avatar,
    get_app_settings,
    set_app_setting,
    start_call_foreground_service,
    stop_call_foreground_service,
};

use network::device_sync::DeviceSyncManager;
use network::file_transfer::FileTransferManager;
use network::node::NodeManager;
use network::room::RoomManager;
use storage::db::Database;
use storage::settings::AppSetting;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    diagnostics::init();

    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init());

    #[cfg(desktop)]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.show();
            let _ = window.unminimize();
            let _ = window.set_focus();
        }
    }));

    #[cfg(desktop)]
    let builder = builder.on_window_event(|window, event| {
        if let tauri::WindowEvent::CloseRequested { api, .. } = event
            && window.label() == "main"
            && window.app_handle().tray_by_id(TRAY_ID).is_some()
        {
            match window.hide() {
                Ok(()) => api.prevent_close(),
                Err(error) => tracing::warn!(%error, "Could not hide the main window"),
            }
        }
    });

    #[cfg(any(target_os = "android", target_os = "ios"))]
    let builder = builder.plugin(tauri_plugin_barcode_scanner::init());

    let context = tauri::generate_context!();
    #[cfg(desktop)]
    let (context, windows) = {
        let mut context = context;
        // Handle desktop WebView creation failures in our startup dialog.
        let windows = context.config_mut().app.windows.iter_mut()
            .filter(|window| window.create)
            .map(|window| {
                let config = window.clone();
                window.create = false;
                config
            })
            .collect::<Vec<_>>();
        (context, windows)
    };

    let result = builder
        .setup(move |app| {
            let result = setup_application(app).and_then(|()| {
                #[cfg(desktop)]
                {
                    if let Err(error) = app.handle().plugin(tauri_plugin_global_shortcut::Builder::new().build()) {
                        tracing::warn!(%error, "Global audio shortcuts are unavailable");
                    } else {
                        audio_shortcuts::start(app.handle());
                    }
                    for window in &windows {
                        tauri::WebviewWindowBuilder::from_config(app, window)
                            .and_then(|builder| builder.build())
                            .map_err(|error| format!("Could not open the application window: {error}"))?;
                    }
                    if let Err(error) = setup_system_tray(app) {
                        tracing::warn!(%error, "Could not set up the system tray");
                    }
                }
                Ok(())
            });
            if let Err(error) = result {
                show_startup_error(app.handle(), &*error);
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_my_profile,
            update_profile,
            add_contact,
            dismiss_dm_contact_request,
            get_dm_contact_requests,
            get_node_status,
            get_network_status,
            get_contacts,
            get_undelivered_messages,
            list_audio_devices,
            list_audio_input_devices,
            list_audio_output_devices,
            set_input_device,
            set_output_device,
            set_mute,
            set_deafen,
            set_peer_volume,
            set_microphone_gain,
            set_master_volume,
            set_mic_test,
            set_meter_active,
            set_vad_threshold,
            transfer_host,
            get_room_state,
            get_room_ticket,
            join_room,
            leave_room,
            start_direct_call,
            attach_file,
            attach_file_bytes,
            download_attachment,
            get_attachment_preview,
            send_room_message,
            send_direct_message,
            send_message,
            get_messages,
            set_rnnoise,
            save_theme,
            get_saved_themes,
            start_device_sync_host,
            stop_device_sync_host,
            import_from_sync_qr,
            update_profile_avatar,
            get_avatar,
            get_app_settings,
            set_app_setting,
            #[cfg(desktop)]
            audio_shortcuts::get_audio_shortcuts,
            #[cfg(desktop)]
            audio_shortcuts::set_audio_shortcut,
            #[cfg(desktop)]
            audio_shortcuts::set_audio_shortcut_capture,
            #[cfg(desktop)]
            audio_shortcuts::set_audio_activation_mode,
            edit_message,
            delete_message,
            delete_contact,
            start_call_foreground_service,
            stop_call_foreground_service,
            ensure_audio_started,
            request_mic_permission,
            request_android_camera_permission
        ])
        .run(context);

    if let Err(error) = result {
        let message = diagnostics::startup_error_message(&error);
        #[cfg(desktop)]
        {
            rfd::MessageDialog::new()
                .set_title("VoxP2P could not start")
                .set_description(&message)
                .set_level(rfd::MessageLevel::Error)
                .show();
            std::process::exit(1);
        }
        #[cfg(not(desktop))]
        let _ = message;
    }
}

fn show_startup_error(app: &tauri::AppHandle, error: &dyn std::fmt::Display) {
    use tauri_plugin_dialog::{DialogExt, MessageDialogKind};

    let message = diagnostics::startup_error_message(error);
    let dialog = app.dialog().message(message)
        .title("VoxP2P could not start")
        .kind(MessageDialogKind::Error);
    let app = app.clone();
    dialog.show(move |_| app.exit(1));
}

fn setup_application(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let app_data_dir = app.path().app_data_dir()
        .map_err(|error| format!("Could not locate the application data directory: {error}"))?;
    diagnostics::init_file(&app_data_dir);
    tracing::info!(directory = %app_data_dir.display(), "Starting VoxP2P");
    std::fs::create_dir_all(&app_data_dir).map_err(|error| {
        format!("Could not create the application data directory {}: {error}", app_data_dir.display())
    })?;

    let db_path = app_data_dir.join("voxp2p.db");
    if Database::has_plaintext_header(&db_path)
        .map_err(|error| format!("Could not read the database at {}: {error}", db_path.display()))?
    {
        return Err(format!(
            "This build requires a new encrypted database. Move the old development database \
             and its sidecars out of {} before restarting.",
            app_data_dir.display()
        ).into());
    }
    let db_key = crate::storage::keystore::load_or_create_db_key()
        .map_err(|e| format!("Cannot unlock local database: {e}"))?;
    let db = Database::open_encrypted(&db_path, &db_key).map_err(|e| {
        format!(
            "Failed to open encrypted database at {} (wrong key or corrupted file): {e}",
            db_path.display()
        )
    })?;
    let node_manager = NodeManager::new(db.clone(), app_data_dir.clone())
        .map_err(|e| format!("Failed to initialize node identity: {e}"))?;
    let room_manager = RoomManager::new(
        node_manager.clone(),
        db.clone(),
        Some(app.handle().clone()),
    );

    let audio_manager = AudioManager::new(db.clone(), Some(app.handle().clone()));
    #[cfg(desktop)]
    if let Ok(Some(mode)) = db.get_setting(audio_shortcuts::MODE_SETTING)
        && let Some(mode) = audio::ActivationMode::from_setting(&mode)
    {
        audio_manager.set_activation_mode(mode);
    }
    let ft_manager = FileTransferManager::with_callbacks(
        db.clone(),
        app_data_dir.clone(),
        Some({
            let app_handle = app.handle().clone();
            Arc::new(move |p: &crate::ipc::events::TransferProgressPayload| {
                use tauri::Emitter;
                let _ = app_handle.emit(crate::ipc::events::EVENT_TRANSFER_PROGRESS, p);
            })
        }),
        Some({
            let app_handle = app.handle().clone();
            Arc::new(move |m: &crate::storage::models::Message| {
                use tauri::Emitter;
                let _ = app_handle.emit(
                    crate::ipc::events::EVENT_CHAT_MESSAGE,
                    crate::ipc::events::ChatMessagePayload {
                        message: m.clone(),
                    },
                );
            })
        }),
        Some(app.handle().clone()),
    );

    let (_, initial_node_id) = node_manager.get_identity_sync();
    ft_manager.set_local_node_id_sync(&initial_node_id);
    audio_manager.set_local_node_id(&initial_node_id);

    let native_language = NativeLanguage::default();
    // Load saved settings before starting network/audio pipelines.
    if let Ok(settings) = db.get_all_settings() {
        for (key, value) in settings {
            match AppSetting::parse(&key, &value) {
                Ok(AppSetting::RnNoise(enabled)) => audio_manager.set_rnnoise(enabled),
                Ok(AppSetting::VadThreshold(threshold)) => audio_manager.set_vad_threshold(threshold),
                Ok(AppSetting::Language(code)) => native_language.set(code),
                Ok(AppSetting::InputDevice(Some(name))) => {
                    if let Err(error) = audio_manager.set_input_device(Some(name)) {
                        tracing::warn!("Failed to apply saved input device: {error}");
                    }
                }
                Ok(AppSetting::OutputDevice(Some(name))) => {
                    if let Err(error) = audio_manager.set_output_device(Some(name)) {
                        tracing::warn!("Failed to apply saved output device: {error}");
                    }
                }
                _ => {}
            }
        }
    }

    if let Err(e) = audio_manager.start() {
        tracing::warn!("Audio pipeline start failed: {e}");
    } else {
        tracing::info!("Audio pipeline started");
    }

    let dm_handler = ft_manager.create_dm_handler();
    let audio_handler = room_manager.create_audio_handler();

    let nm_clone = node_manager.clone();
    let ft_clone = ft_manager.clone();
    let rm_clone = room_manager.clone();
    let am_clone = audio_manager.clone();
    let app_handle_for_node = app.handle().clone();
    tauri::async_runtime::spawn(async move {
        nm_clone.set_app_handle(app_handle_for_node).await;
        ft_clone.set_memory_lookup(nm_clone.get_memory_lookup().await).await;
        rm_clone.set_audio_manager(am_clone).await;
        {
            let ft_avatar = ft_clone.clone();
            rm_clone
                .set_avatar_cb(Arc::new(move |peer_id, hash| {
                    let ft = ft_avatar.clone();
                    let pid = peer_id.to_string();
                    let h = hash.to_string();
                    tauri::async_runtime::spawn(async move {
                        ft.handle_avatar_handshake(&pid, &h).await;
                    });
                }))
                .await;
        }

        // Register DM and audio handlers before starting the node and router.
        if let Err(e) = nm_clone.start_with_handlers(dm_handler, audio_handler).await {
            tracing::warn!("Background P2P node start failed: {e}");
        } else if let (Some(ep), Some(store)) = (
            nm_clone.get_endpoint().await,
            nm_clone.get_blobs_store().await,
        ) {
            let node_id = nm_clone.get_node_id().await;
            tracing::info!("Background P2P node started (node_id={node_id})");
            ft_clone.set_endpoint_and_store(ep, store, node_id).await;
            // Start outbox watcher only after endpoint, blobs_store, and real local_node_id are ready
            ft_clone.start_offline_queue_watcher();
        }
    });

    let sync_manager = DeviceSyncManager::new(
        node_manager.clone(),
        db.clone(),
        app_data_dir.clone(),
        ft_manager.clone(),
        audio_manager.clone(),
        Some(app.handle().clone()),
        node_manager.get_sync_handler(),
    );

    app.manage(db);
    app.manage(native_language);
    app.manage(node_manager);
    app.manage(room_manager);
    app.manage(audio_manager);
    #[cfg(desktop)]
    app.manage(audio_shortcuts::AudioShortcuts::default());
    app.manage(ft_manager);
    app.manage(sync_manager);
    Ok(())
}
