use cpal::traits::{DeviceTrait, HostTrait};

#[derive(Clone, Copy)]
pub(super) enum Direction {
    Input,
    Output,
}

pub(super) fn select_device(direction: Direction, name: Option<&str>) -> Result<cpal::Device, String> {
    let host = cpal::default_host();
    if let Some(name) = name {
        let devices = match direction {
            Direction::Input => host.input_devices(),
            Direction::Output => host.output_devices(),
        };
        if let Some(device) = devices.ok().and_then(|mut devices| {
            devices.find(|device| device.description().is_ok_and(|description| description.name() == name))
        }) {
            return Ok(device);
        }
    }
    match direction {
        Direction::Input => host.default_input_device().ok_or_else(|| "No default input device available".to_string()),
        Direction::Output => host.default_output_device().ok_or_else(|| "No default output device available".to_string()),
    }
}

pub(super) fn device_changed(direction: Direction, name: Option<&str>, active: Option<&cpal::DeviceId>) -> bool {
    select_device(direction, name).ok().and_then(|device| device.id().ok())
        .is_some_and(|id| active != Some(&id))
}

pub(super) fn needs_restart(kind: cpal::ErrorKind) -> bool {
    !matches!(kind, cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::RealtimeDenied | cpal::ErrorKind::Xrun)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpal::ErrorKind;

    #[test]
    fn invalidated_streams_are_rebuilt_but_backend_recovery_is_preserved() {
        assert!(needs_restart(ErrorKind::StreamInvalidated));
        assert!(needs_restart(ErrorKind::DeviceNotAvailable));
        assert!(!needs_restart(ErrorKind::DeviceChanged));
        assert!(!needs_restart(ErrorKind::Xrun));
    }
}
