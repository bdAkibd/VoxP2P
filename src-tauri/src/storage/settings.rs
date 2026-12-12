const SUPPORTED_LOCALES: &[&str] = &["en", "uk", "ru", "de", "fr", "es", "ja"];
const MAX_DEVICE_NAME_BYTES: usize = 512;

#[derive(Debug, PartialEq)]
pub(crate) enum AppSetting<'a> {
    DmContactsOnly(bool),
    RnNoise(bool),
    VadThreshold(f32),
    Language(&'a str),
    InputDevice(Option<&'a str>),
    OutputDevice(Option<&'a str>),
}

impl<'a> AppSetting<'a> {
    pub fn parse(key: &str, value: &'a str) -> Result<Self, String> {
        let boolean = || match value {
            "true" => Ok(true),
            "false" => Ok(false),
            _ => Err(format!("{key} must be true or false")),
        };
        match key {
            "dm_contacts_only" => Ok(Self::DmContactsOnly(boolean()?)),
            "rnnoise_enabled" => Ok(Self::RnNoise(boolean()?)),
            "vad_threshold" => {
                let threshold = value
                    .parse::<f32>()
                    .map_err(|_| "Invalid VAD threshold".to_string())?;
                if !(0.0..=1.0).contains(&threshold) {
                    return Err("VAD threshold must be between 0 and 1".to_string());
                }
                Ok(Self::VadThreshold(threshold))
            }
            "app_language" if SUPPORTED_LOCALES.contains(&value) => Ok(Self::Language(value)),
            "app_language" => Err("Unsupported application language".to_string()),
            "input_device" => Ok(Self::InputDevice(parse_device_name(value)?)),
            "output_device" => Ok(Self::OutputDevice(parse_device_name(value)?)),
            _ => Err("Unknown application setting".to_string()),
        }
    }
}

pub(crate) fn parse_device_name(name: &str) -> Result<Option<&str>, String> {
    if name == "default" || name.is_empty() {
        return Ok(None);
    }
    // Keep driver names verbatim. Saved devices may be temporarily unplugged.
    if name.len() > MAX_DEVICE_NAME_BYTES
        || name.chars().any(char::is_control)
        || name.trim().is_empty()
    {
        return Err("Invalid audio device name".to_string());
    }
    Ok(Some(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_setting_keys_and_values() {
        for key in ["rnnoise_enabled", "dm_contacts_only"] {
            assert!(AppSetting::parse(key, "true").is_ok());
            assert!(AppSetting::parse(key, "false").is_ok());
            for value in ["1", "TRUE", " true"] {
                assert!(AppSetting::parse(key, value).is_err());
            }
        }
        for value in ["0", "0.45", "1"] {
            assert!(AppSetting::parse("vad_threshold", value).is_ok());
        }
        for value in ["-0.01", "1.01", "NaN", "inf", "1e90", ""] {
            assert!(AppSetting::parse("vad_threshold", value).is_err());
        }
        assert!(AppSetting::parse("bypass_vpn", "true").is_err());
        assert!(AppSetting::parse("unknown_key", "anything").is_err());
        assert_eq!(
            AppSetting::parse("app_language", "ru"),
            Ok(AppSetting::Language("ru"))
        );
        assert!(AppSetting::parse("app_language", "xx").is_err());
        assert_eq!(
            AppSetting::parse("input_device", "default"),
            Ok(AppSetting::InputDevice(None))
        );
        assert_eq!(
            AppSetting::parse("output_device", "Аудио USB"),
            Ok(AppSetting::OutputDevice(Some("Аудио USB")))
        );
        assert!(AppSetting::parse("input_device", "USB\0Device").is_err());
        assert!(AppSetting::parse("output_device", &"ю".repeat(257)).is_err());
    }
}
