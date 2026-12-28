//! Keyboard command catalog and shortcut validation for the desktop palette.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Command {
    pub id: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub keywords: &'static str,
}

pub const COMMANDS: &[Command] = &[
    Command {
        id: "settings",
        title: "Open Settings",
        description: "Search application preferences",
        keywords: "configuration options preferences",
    },
    Command {
        id: "downloads",
        title: "Open Downloads",
        description: "Add links and manage the queue",
        keywords: "home queue",
    },
    Command {
        id: "library",
        title: "Open Library",
        description: "Review completed downloads",
        keywords: "history files",
    },
    Command {
        id: "subscriptions",
        title: "Open Subscriptions",
        description: "Review saved playlists",
        keywords: "creator channel playlist",
    },
    Command {
        id: "inbox",
        title: "Open Inbox",
        description: "Review saved links and rules",
        keywords: "clipboard queue",
    },
    Command {
        id: "sessions",
        title: "Open Sessions",
        description: "Organize queued downloads",
        keywords: "groups presets",
    },
];

pub fn search(query: &str) -> Vec<&'static Command> {
    let words = query.split_whitespace().map(str::to_lowercase).collect::<Vec<_>>();
    COMMANDS
        .iter()
        .filter(|command| {
            let haystack =
                format!("{} {} {}", command.title, command.description, command.keywords)
                    .to_lowercase();
            words.iter().all(|word| haystack.contains(word))
        })
        .collect()
}

/// A portable shortcut description. Only modified ASCII letters are accepted to
/// avoid intercepting normal typing. The host handles matching against key events.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaletteShortcut {
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
    pub key: char,
}

impl Default for PaletteShortcut {
    fn default() -> Self {
        Self { control: true, alt: false, shift: false, key: 'K' }
    }
}

impl PaletteShortcut {
    pub fn from_settings(control: bool, alt: bool, shift: bool, key: &str) -> Result<Self, String> {
        let key = key.trim().to_ascii_uppercase();
        let mut chars = key.chars();
        let key =
            chars.next().filter(char::is_ascii_uppercase).ok_or("Enter one letter from A to Z.")?;
        if chars.next().is_some() {
            return Err("Enter one letter from A to Z.".into());
        }
        let shortcut = Self { control, alt, shift, key };
        shortcut.validate()?;
        Ok(shortcut)
    }

    pub fn validate(&self) -> Result<(), String> {
        if !(self.control || self.alt) || !self.key.is_ascii_uppercase() {
            return Err("Use Ctrl or Alt with an uppercase ASCII letter.".into());
        }
        // Reserve standard editing and system shortcuts used by the window.
        if (self.control && !self.alt && !self.shift && "ACVXYZ".contains(self.key))
            || (self.alt && !self.control && self.key == 'F')
        {
            return Err("That shortcut is reserved for standard editing or menus.".into());
        }
        Ok(())
    }

    pub fn matches(&self, text: &str, control: bool, alt: bool, shift: bool) -> bool {
        self.validate().is_ok()
            && self.control == control
            && self.alt == alt
            && self.shift == shift
            && text.chars().count() == 1
            && text.chars().next().is_some_and(|key| key.eq_ignore_ascii_case(&self.key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_matches_all_terms_without_case_sensitivity() {
        assert_eq!(search("saved INBOX")[0].id, "inbox");
        assert!(search("unrelated query").is_empty());
        assert_eq!(search("").len(), COMMANDS.len());
    }

    #[test]
    fn shortcut_requires_modifiers_and_rejects_reserved_keys() {
        let shortcut = PaletteShortcut::default();
        assert!(shortcut.matches("k", true, false, false));
        assert!(!shortcut.matches("k", false, false, false));
        assert!(PaletteShortcut { key: 'C', ..shortcut.clone() }.validate().is_err());
        assert!(PaletteShortcut { control: false, ..shortcut }.validate().is_err());
    }
}
