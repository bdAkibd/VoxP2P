use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ActivationMode {
    #[default]
    VoiceActivation,
    PushToTalk,
}

impl ActivationMode {
    pub(crate) fn from_setting(value: &str) -> Option<Self> {
        match value {
            "voice_activation" => Some(Self::VoiceActivation),
            "push_to_talk" => Some(Self::PushToTalk),
            _ => None,
        }
    }

    pub(crate) fn setting(self) -> &'static str {
        match self {
            Self::VoiceActivation => "voice_activation",
            Self::PushToTalk => "push_to_talk",
        }
    }
}

const PUSH_TO_TALK: u64 = 1;
const HELD: u64 = 2;
const FLAGS: u64 = PUSH_TO_TALK | HELD;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TransmissionStamp(u64);

impl TransmissionStamp {
    pub(super) fn mode(self) -> ActivationMode {
        if self.0 & PUSH_TO_TALK == 0 {
            ActivationMode::VoiceActivation
        } else {
            ActivationMode::PushToTalk
        }
    }

    pub(super) fn permits_audio(self) -> bool {
        self.mode() == ActivationMode::VoiceActivation || self.0 & HELD != 0
    }
}

#[derive(Default)]
pub(super) struct TransmissionGate(AtomicU64);

impl TransmissionGate {
    pub(super) fn stamp(&self) -> TransmissionStamp {
        TransmissionStamp(self.0.load(Ordering::Acquire))
    }

    pub(super) fn permits(&self, stamp: TransmissionStamp) -> bool {
        stamp.permits_audio() && self.stamp() == stamp
    }

    pub(super) fn set_mode(&self, mode: ActivationMode) {
        let flag = match mode {
            ActivationMode::VoiceActivation => 0,
            ActivationMode::PushToTalk => PUSH_TO_TALK,
        };
        self.update(|state| (state & PUSH_TO_TALK != flag).then_some(flag));
    }

    pub(super) fn set_held(&self, held: bool) {
        self.update(|state| {
            if state & PUSH_TO_TALK == 0 || (state & HELD != 0) == held {
                return None;
            }
            Some(PUSH_TO_TALK | if held { HELD } else { 0 })
        });
    }

    fn update(&self, next_flags: impl Fn(u64) -> Option<u64>) {
        let mut state = self.0.load(Ordering::Acquire);
        while let Some(flags) = next_flags(state) {
            // Give each press its own stamp so queuing cannot carry audio into a later press.
            let next = (state & !FLAGS).wrapping_add(FLAGS + 1) | flags;
            match self
                .0
                .compare_exchange_weak(state, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return,
                Err(current) => state = current,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalidates_held_and_queued_audio_on_release_and_mode_change() {
        let gate = TransmissionGate::default();
        let voice = gate.stamp();
        assert!(gate.permits(voice));
        gate.set_mode(ActivationMode::PushToTalk);
        let idle = gate.stamp();
        assert!(!gate.permits(voice));
        assert!(!gate.permits(idle));

        gate.set_held(true);
        let first = gate.stamp();
        assert!(gate.permits(first));
        gate.set_held(true);
        assert_eq!(gate.stamp(), first);
        assert!(!gate.permits(idle));
        gate.set_held(false);
        assert!(!gate.permits(first));
        gate.set_held(true);
        let second = gate.stamp();
        assert!(!gate.permits(first));
        assert!(gate.permits(second));

        gate.set_mode(ActivationMode::VoiceActivation);
        assert!(!gate.permits(second));
        gate.set_held(true);
        gate.set_mode(ActivationMode::PushToTalk);
        assert!(!gate.permits(gate.stamp()));
    }
}
