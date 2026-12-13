use std::sync::Mutex;

#[derive(Default)]
pub struct NativeLanguage(Mutex<Option<String>>);

impl NativeLanguage {
    pub fn current(&self) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn set(&self, code: &str) {
        *self.0.lock().unwrap_or_else(|error| error.into_inner()) = Some(code.to_owned());
    }
}

#[cfg(desktop)]
pub(crate) struct TrayLabels {
    pub open: &'static str,
    pub mute: &'static str,
    pub unmute: &'static str,
    pub disconnect: &'static str,
    pub quit: &'static str,
}

#[cfg(desktop)]
pub(crate) fn tray_labels(language: Option<&str>) -> TrayLabels {
    let [open, mute, unmute, disconnect, quit] = match language {
        Some("de") => [
            "VoxP2P öffnen",
            "Mikrofon stummschalten",
            "Mikrofon einschalten",
            "Anruf verlassen",
            "Beenden",
        ],
        Some("es") => [
            "Abrir VoxP2P",
            "Silenciar micrófono",
            "Activar micrófono",
            "Salir de la llamada",
            "Salir",
        ],
        Some("fr") => [
            "Ouvrir VoxP2P",
            "Couper le micro",
            "Activer le micro",
            "Quitter l’appel",
            "Quitter VoxP2P",
        ],
        Some("ja") => [
            "VoxP2P を開く",
            "マイクをミュート",
            "マイクのミュートを解除",
            "通話から退出",
            "終了",
        ],
        Some("ru") => [
            "Открыть VoxP2P",
            "Выключить микрофон",
            "Включить микрофон",
            "Покинуть звонок",
            "Выход",
        ],
        Some("uk") => [
            "Відкрити VoxP2P",
            "Вимкнути мікрофон",
            "Увімкнути мікрофон",
            "Покинути дзвінок",
            "Вихід",
        ],
        _ => [
            "Open VoxP2P",
            "Mute Microphone",
            "Unmute Microphone",
            "Leave Call",
            "Quit",
        ],
    };
    TrayLabels {
        open,
        mute,
        unmute,
        disconnect,
        quit,
    }
}
