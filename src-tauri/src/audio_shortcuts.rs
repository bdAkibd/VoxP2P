use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_global_shortcut::{
    GlobalShortcut, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState,
};
use tokio::sync::Mutex;

use crate::{
    AudioManager, apply_deafened, apply_muted, audio::ActivationMode, storage::db::Database,
};

const CAPTURED_SHORTCUT: &str = "audio://shortcut-captured";
pub(crate) const MODE_SETTING: &str = "audio_activation_mode";

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AudioAction {
    Microphone,
    Headphones,
    PushToTalk,
}

impl AudioAction {
    fn index(self) -> usize {
        self as usize
    }

    fn storage_key(self) -> &'static str {
        match self {
            Self::Microphone => "microphone_shortcut",
            Self::Headphones => "headphones_shortcut",
            Self::PushToTalk => "push_to_talk_shortcut",
        }
    }

    fn should_register(self, mode: ActivationMode) -> bool {
        self != Self::PushToTalk || mode == ActivationMode::PushToTalk
    }
}

const ACTIONS: [AudioAction; 3] = [
    AudioAction::Microphone,
    AudioAction::Headphones,
    AudioAction::PushToTalk,
];

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ShortcutError {
    Invalid,
    InUse,
    SaveFailed,
    Unavailable,
}

struct Registration {
    shortcut: Shortcut,
    enabled: Arc<AtomicBool>,
}

#[derive(Default)]
struct Binding {
    accelerator: Option<String>,
    registration: Option<Registration>,
}

#[derive(Default)]
struct Bindings {
    entries: [Binding; ACTIONS.len()],
    restored: bool,
    mode: ActivationMode,
}

#[derive(Default)]
pub(crate) struct AudioShortcuts {
    bindings: Mutex<Bindings>,
    capturing: AtomicBool,
}

#[derive(Serialize)]
struct ShortcutStatus {
    accelerator: Option<String>,
    active: bool,
}

#[derive(Serialize)]
pub(crate) struct AudioShortcutStatus {
    available: bool,
    mode: &'static str,
    microphone: ShortcutStatus,
    headphones: ShortcutStatus,
    push_to_talk: ShortcutStatus,
}

impl Bindings {
    fn status(&self, app: &AppHandle) -> AudioShortcutStatus {
        let for_action = |action: AudioAction| {
            let binding = &self.entries[action.index()];
            ShortcutStatus {
                accelerator: binding.accelerator.clone(),
                active: binding.registration.is_some(),
            }
        };
        AudioShortcutStatus {
            available: app.try_state::<GlobalShortcut<tauri::Wry>>().is_some(),
            mode: self.mode.setting(),
            microphone: for_action(AudioAction::Microphone),
            headphones: for_action(AudioAction::Headphones),
            push_to_talk: for_action(AudioAction::PushToTalk),
        }
    }

    async fn restore(&mut self, app: &AppHandle, db: &Database) -> Result<(), ShortcutError> {
        if self.restored {
            return Ok(());
        }
        let settings = db.background().get_all_settings().await.map_err(|error| {
            tracing::warn!(%error, "Could not load audio shortcuts");
            ShortcutError::SaveFailed
        })?;
        self.mode = settings
            .get(MODE_SETTING)
            .and_then(|mode| ActivationMode::from_setting(mode))
            .unwrap_or_default();
        for action in ACTIONS {
            let Some(accelerator) = settings
                .get(action.storage_key())
                .filter(|value| !value.is_empty())
            else {
                continue;
            };
            let entry = &mut self.entries[action.index()];
            entry.accelerator = Some(accelerator.clone());
            if action.should_register(self.mode)
                && let Ok(shortcut) = parse_shortcut(action, accelerator)
                && let Ok(registration) = register(app, action, shortcut)
            {
                registration.enabled.store(true, Ordering::Release);
                entry.registration = Some(registration);
            }
        }
        self.restored = true;
        Ok(())
    }
}

fn parse_shortcut(action: AudioAction, accelerator: &str) -> Result<Shortcut, ShortcutError> {
    if accelerator.len() > 80 {
        return Err(ShortcutError::Invalid);
    }
    let shortcut: Shortcut = accelerator.parse().map_err(|_| ShortcutError::Invalid)?;
    let global_modifiers = Modifiers::CONTROL | Modifiers::ALT | Modifiers::SUPER;
    let function_key = shortcut
        .key
        .to_string()
        .strip_prefix('F')
        .and_then(|number| number.parse::<u8>().ok())
        .is_some_and(|number| (1..=12).contains(&number));
    if action != AudioAction::PushToTalk
        && !shortcut.mods.intersects(global_modifiers)
        && !function_key
    {
        return Err(ShortcutError::Invalid);
    }
    Ok(shortcut)
}

fn register(
    app: &AppHandle,
    action: AudioAction,
    shortcut: Shortcut,
) -> Result<Registration, ShortcutError> {
    if app.try_state::<GlobalShortcut<tauri::Wry>>().is_none() {
        return Err(ShortcutError::Unavailable);
    }
    let enabled = Arc::new(AtomicBool::new(false));
    let handler_enabled = Arc::clone(&enabled);
    app.global_shortcut()
        .on_shortcut(shortcut, move |app, shortcut, event| {
            if !handler_enabled.load(Ordering::Acquire) {
                return;
            }
            let audio = app.state::<Arc<AudioManager>>();
            if event.state == ShortcutState::Released {
                if action == AudioAction::PushToTalk {
                    audio.set_push_to_talk_held(false);
                }
                return;
            }
            if app
                .state::<AudioShortcuts>()
                .capturing
                .load(Ordering::Acquire)
                && let Some(window) = app.get_webview_window("main")
                && window.is_focused().unwrap_or(false)
            {
                let _ = window.emit(CAPTURED_SHORTCUT, shortcut.into_string());
                return;
            }
            match action {
                AudioAction::Microphone => apply_muted(app, &audio, !audio.is_muted()),
                AudioAction::Headphones => apply_deafened(app, &audio, !audio.is_deafened()),
                AudioAction::PushToTalk => audio.set_push_to_talk_held(true),
            }
        })
        .map_err(|error| {
            tracing::warn!(%error, %shortcut, "Could not register audio shortcut");
            ShortcutError::InUse
        })?;
    Ok(Registration { shortcut, enabled })
}

fn unregister(app: &AppHandle, registration: &Registration) -> Result<(), ShortcutError> {
    app.global_shortcut().unregister(registration.shortcut).map_err(|error| {
        tracing::warn!(%error, shortcut = %registration.shortcut, "Could not unregister audio shortcut");
        ShortcutError::Unavailable
    })?;
    registration.enabled.store(false, Ordering::Release);
    Ok(())
}

pub(crate) fn start(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let _ = get_audio_shortcuts(app.clone(), app.state(), app.state()).await;
    });
}

#[tauri::command]
pub(crate) async fn get_audio_shortcuts(
    app: AppHandle,
    state: State<'_, AudioShortcuts>,
    db: State<'_, Database>,
) -> Result<AudioShortcutStatus, ShortcutError> {
    let mut bindings = state.bindings.lock().await;
    bindings.restore(&app, &db).await?;
    Ok(bindings.status(&app))
}

#[tauri::command]
pub(crate) async fn set_audio_shortcut(
    app: AppHandle,
    state: State<'_, AudioShortcuts>,
    db: State<'_, Database>,
    action: AudioAction,
    accelerator: Option<String>,
) -> Result<AudioShortcutStatus, ShortcutError> {
    let shortcut = accelerator
        .as_deref()
        .map(|value| parse_shortcut(action, value))
        .transpose()?;
    let mut bindings = state.bindings.lock().await;
    bindings.restore(&app, &db).await?;
    let index = action.index();
    if let Some(shortcut) = shortcut {
        if ACTIONS.into_iter().any(|other| {
            other != action
                && bindings.entries[other.index()]
                    .accelerator
                    .as_deref()
                    .and_then(|value| parse_shortcut(other, value).ok())
                    == Some(shortcut)
        }) {
            return Err(ShortcutError::InUse);
        }
        if bindings.entries[index]
            .registration
            .as_ref()
            .is_some_and(|entry| entry.shortcut == shortcut)
        {
            return Ok(bindings.status(&app));
        }
    }

    let should_register = action.should_register(bindings.mode);
    let entry = &mut bindings.entries[index];
    let mut new_registration = shortcut
        .map(|shortcut| register(&app, action, shortcut))
        .transpose()?;
    if !should_register && let Some(candidate) = new_registration.take() {
        unregister(&app, &candidate)?;
    }
    if let Some(old) = &entry.registration
        && let Err(error) = unregister(&app, old)
    {
        if let Some(new) = &new_registration {
            let _ = unregister(&app, new);
        }
        return Err(error);
    }
    let old_registration = entry.registration.take();
    if action == AudioAction::PushToTalk {
        app.state::<Arc<AudioManager>>()
            .set_push_to_talk_held(false);
    }
    let canonical = shortcut.map(Shortcut::into_string);
    if let Err(error) = db
        .background()
        .set_setting(action.storage_key(), canonical.as_deref().unwrap_or(""))
        .await
    {
        tracing::warn!(%error, "Could not save audio shortcut");
        if let Some(new) = &new_registration {
            let _ = unregister(&app, new);
        }
        if let Some(old) = old_registration
            && let Ok(restored) = register(&app, action, old.shortcut)
        {
            restored.enabled.store(true, Ordering::Release);
            entry.registration = Some(restored);
        }
        return Err(ShortcutError::SaveFailed);
    }

    if let Some(new) = &new_registration {
        new.enabled.store(true, Ordering::Release);
    }
    *entry = Binding {
        accelerator: canonical,
        registration: new_registration,
    };
    Ok(bindings.status(&app))
}

#[tauri::command]
pub(crate) fn set_audio_shortcut_capture(
    state: State<'_, AudioShortcuts>,
    audio: State<'_, Arc<AudioManager>>,
    active: bool,
) {
    state.capturing.store(active, Ordering::Release);
    if active {
        audio.set_push_to_talk_held(false);
    }
}

#[tauri::command]
pub(crate) async fn set_audio_activation_mode(
    app: AppHandle,
    state: State<'_, AudioShortcuts>,
    db: State<'_, Database>,
    audio: State<'_, Arc<AudioManager>>,
    mode: String,
) -> Result<AudioShortcutStatus, ShortcutError> {
    let mode = ActivationMode::from_setting(&mode).ok_or(ShortcutError::Invalid)?;
    let mut bindings = state.bindings.lock().await;
    bindings.restore(&app, &db).await?;
    if bindings.mode != mode {
        db.background()
            .set_setting(MODE_SETTING, mode.setting())
            .await
            .map_err(|error| {
                tracing::warn!(%error, "Could not save audio activation mode");
                ShortcutError::SaveFailed
            })?;
        audio.set_activation_mode(mode);
        bindings.mode = mode;
        let action = AudioAction::PushToTalk;
        let entry = &mut bindings.entries[action.index()];
        if action.should_register(mode) {
            if let Some(accelerator) = &entry.accelerator
                && let Ok(shortcut) = parse_shortcut(action, accelerator)
                && let Ok(registration) = register(&app, action, shortcut)
            {
                registration.enabled.store(true, Ordering::Release);
                entry.registration = Some(registration);
            }
        } else if let Some(registration) = entry.registration.take() {
            registration.enabled.store(false, Ordering::Release);
            let _ = unregister(&app, &registration);
        }
    }
    Ok(bindings.status(&app))
}
