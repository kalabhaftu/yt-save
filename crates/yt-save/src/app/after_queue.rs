//! Opt-in actions after a queue drains.
use std::path::Path;

use super::power_action::PowerAction;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompletionSound {
    #[default]
    None,
    SystemDefault,
    SystemInformation,
    SystemWarning,
}

impl CompletionSound {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::None => "Off",
            Self::SystemDefault => "Windows default",
            Self::SystemInformation => "Windows information",
            Self::SystemWarning => "Windows warning",
        }
    }

    pub(super) fn from_label(label: &str) -> Option<Self> {
        match label {
            "Off" => Some(Self::None),
            "Windows default" => Some(Self::SystemDefault),
            "Windows information" => Some(Self::SystemInformation),
            "Windows warning" => Some(Self::SystemWarning),
            _ => None,
        }
    }

    fn play(self) -> Result<()> {
        if self == Self::None {
            return Ok(());
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Diagnostics::Debug::MessageBeep;
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                MB_ICONASTERISK, MB_ICONEXCLAMATION, MB_OK,
            };
            let sound = match self {
                Self::None | Self::SystemDefault => MB_OK,
                Self::SystemInformation => MB_ICONASTERISK,
                Self::SystemWarning => MB_ICONEXCLAMATION,
            };
            anyhow::ensure!(
                unsafe { MessageBeep(sound) } != 0,
                "Windows could not play the completion sound."
            );
            Ok(())
        }
        #[cfg(not(windows))]
        anyhow::bail!("Completion sounds require Windows.")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AfterQueueActions {
    pub show_notification: bool,
    pub open_destination: bool,
    /// Explicit opt-in. The dispatcher must recheck all outstanding work before exiting.
    #[serde(default)]
    pub exit_application: bool,
    pub sound: CompletionSound,
    /// System actions require confirmation for each occurrence.
    #[serde(default)]
    pub power_action: PowerAction,
}

/// Decide whether an exit request is safe to honor. The caller must obtain a
/// fresh queue/worker state immediately before entering normal shutdown.
pub(super) fn may_exit(
    actions: AfterQueueActions,
    completed_successfully: bool,
    outstanding_jobs: usize,
    active_workers: usize,
    shutdown_started: bool,
) -> bool {
    actions.exit_application
        && completed_successfully
        && outstanding_jobs == 0
        && active_workers == 0
        && !shutdown_started
}

/// Call only on a transition from outstanding work to an empty queue.
/// The caller provides the final successful job's destination and decides
/// whether an unsuccessful queue should trigger actions.
pub(super) fn execute(actions: AfterQueueActions, destination: Option<&Path>) -> Vec<String> {
    let mut errors = Vec::new();
    if actions.open_destination {
        match destination {
            Some(path) if path.is_dir() => {
                if let Err(error) =
                    super::open_folder(&path.to_path_buf()).context("Open destination")
                {
                    errors.push(format!("{error:#}"));
                }
            }
            _ => errors.push("The completed download destination is unavailable.".to_owned()),
        }
    }
    if let Err(error) = actions.sound.play() {
        errors.push(format!("{error:#}"));
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sound_labels_round_trip_and_defaults_are_silent() {
        for sound in [
            CompletionSound::None,
            CompletionSound::SystemDefault,
            CompletionSound::SystemInformation,
            CompletionSound::SystemWarning,
        ] {
            assert_eq!(CompletionSound::from_label(sound.label()), Some(sound));
        }
        assert!(CompletionSound::from_label("unknown").is_none());
        assert_eq!(AfterQueueActions::default().sound, CompletionSound::None);
        assert!(execute(AfterQueueActions::default(), None).is_empty());
    }

    #[test]
    fn exit_requires_explicit_opt_in_and_no_remaining_work() {
        let actions = AfterQueueActions { exit_application: true, ..Default::default() };
        assert!(!may_exit(AfterQueueActions::default(), true, 0, 0, false));
        assert!(may_exit(actions, true, 0, 0, false));
        assert!(!may_exit(actions, false, 0, 0, false));
        assert!(!may_exit(actions, true, 1, 0, false));
        assert!(!may_exit(actions, true, 0, 1, false));
        assert!(!may_exit(actions, true, 0, 0, true));
    }

    #[test]
    fn missing_destination_is_reported_without_opening_anything() {
        let actions = AfterQueueActions { open_destination: true, ..Default::default() };
        assert_eq!(execute(actions, None).len(), 1);
    }
}
