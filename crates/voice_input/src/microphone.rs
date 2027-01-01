//! Whether there is a microphone that Solo may use, told without opening it.

use std::sync::Arc;

use anyhow::Result;

use crate::{InputDevice, Notice, input_devices};

/// Where Windows keeps whether programs may use the microphone.
#[cfg(target_os = "windows")]
const CONSENT_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone";

/// Looks for what keeps the microphone from being used.
#[derive(Clone)]
pub struct MicrophoneCheck {
    pub list: Arc<dyn Fn() -> Result<Vec<InputDevice>> + Send + Sync>,
    /// Whether Windows doesn't let desktop programs use the microphone.
    pub denied: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl MicrophoneCheck {
    pub fn production() -> Self {
        Self {
            list: Arc::new(input_devices),
            denied: Arc::new(denied_by_windows),
        }
    }

    /// Lists the devices anew, which is slow: call it off the main thread.
    pub(crate) fn problem(&self) -> Option<Notice> {
        match (self.list)() {
            Ok(microphones) if microphones.is_empty() => return Some(Notice::NoMicrophone),
            Ok(_) => {}
            // There may be one all the same: opening it will tell.
            Err(error) => log::warn!("voice input: can't list the microphones: {error:#}"),
        }
        (self.denied)().then_some(Notice::MicrophoneNotAllowed)
    }
}

/// The permission is kept in three places: for the whole computer, for the
/// user, and for the user's desktop programs. Turned off in any of them, the
/// microphone can't be used.
#[cfg(target_os = "windows")]
fn denied_by_windows() -> bool {
    use windows_registry::{CURRENT_USER, LOCAL_MACHINE};

    let desktop_programs = format!(r"{CONSENT_KEY}\NonPackaged");
    let values = [
        (LOCAL_MACHINE, CONSENT_KEY),
        (CURRENT_USER, CONSENT_KEY),
        (CURRENT_USER, desktop_programs.as_str()),
    ]
    .map(|(root, path)| root.open(path).and_then(|key| key.get_string("Value")).ok());
    any_denied(&values)
}

#[cfg(not(target_os = "windows"))]
fn denied_by_windows() -> bool {
    false
}

/// Whether one of the permission's values says no. A missing one says
/// nothing.
#[cfg(any(test, target_os = "windows"))]
fn any_denied(values: &[Option<String>]) -> bool {
    values
        .iter()
        .flatten()
        .any(|value| value.eq_ignore_ascii_case("deny"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(microphones: usize, denied: bool) -> MicrophoneCheck {
        MicrophoneCheck {
            list: Arc::new(move || {
                Ok((0..microphones)
                    .map(|ix| InputDevice {
                        id: format!("microphone-{ix}"),
                        name: format!("Microphone {ix}"),
                    })
                    .collect())
            }),
            denied: Arc::new(move || denied),
        }
    }

    #[test]
    fn test_what_keeps_the_microphone_from_being_used() {
        assert_eq!(check(0, false).problem(), Some(Notice::NoMicrophone));
        // Without a microphone the permission doesn't matter yet.
        assert_eq!(check(0, true).problem(), Some(Notice::NoMicrophone));
        assert_eq!(check(2, true).problem(), Some(Notice::MicrophoneNotAllowed));
        assert_eq!(check(1, false).problem(), None);
    }

    #[test]
    fn test_microphones_that_cannot_be_listed_may_be_there() {
        let unlisted = |denied| MicrophoneCheck {
            list: Arc::new(|| Err(anyhow::anyhow!("the audio service doesn't answer"))),
            ..check(1, denied)
        };
        assert_eq!(unlisted(false).problem(), None);
        assert_eq!(unlisted(true).problem(), Some(Notice::MicrophoneNotAllowed));
    }

    #[test]
    fn test_one_deny_is_enough() {
        let values = |values: [Option<&str>; 3]| values.map(|value| value.map(str::to_string));
        let allowed = [Some("Allow"), Some("Allow"), Some("Allow")];
        assert!(!any_denied(&values(allowed)));
        assert!(!any_denied(&values([Some("Allow"), None, None])));
        assert!(!any_denied(&values([None, None, None])));
        for place in 0..3 {
            let mut denied = allowed;
            denied[place] = Some("Deny");
            assert!(any_denied(&values(denied)), "{denied:?}");
        }
    }
}
