//! Named per-download bandwidth caps. Each queued job snapshots the selected cap.
use serde::{Deserialize, Serialize};

use crate::model::normalize_download_speed_limit;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BandwidthProfile {
    #[default]
    Unlimited,
    Balanced,
    SlowNetwork,
    Background,
    Custom,
}

impl BandwidthProfile {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unlimited => "Unlimited",
            Self::Balanced => "Balanced",
            Self::SlowNetwork => "Slow network",
            Self::Background => "Background",
            Self::Custom => "Custom",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        match label {
            "Unlimited" => Some(Self::Unlimited),
            "Balanced" => Some(Self::Balanced),
            "Slow network" => Some(Self::SlowNetwork),
            "Background" => Some(Self::Background),
            "Custom" => Some(Self::Custom),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BandwidthSettings {
    pub profile: BandwidthProfile,
    pub custom_bytes_per_second: u64,
}

impl BandwidthSettings {
    pub fn is_valid(self) -> bool {
        self.custom_bytes_per_second == normalize_download_speed_limit(self.custom_bytes_per_second)
    }

    pub fn bytes_per_second(self) -> u64 {
        match self.profile {
            BandwidthProfile::Unlimited => 0,
            BandwidthProfile::Balanced => 5_000_000,
            BandwidthProfile::SlowNetwork => 1_000_000,
            BandwidthProfile::Background => 500_000,
            BandwidthProfile::Custom => {
                normalize_download_speed_limit(self.custom_bytes_per_second)
            }
        }
    }

    /// Direct changes to the existing speed control are represented as Custom.
    pub fn reconcile_speed(self, speed: u64) -> Self {
        if self.bytes_per_second() == speed {
            self
        } else {
            Self { profile: BandwidthProfile::Custom, custom_bytes_per_second: speed }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_and_custom_speed_are_consistent() {
        let settings = BandwidthSettings {
            profile: BandwidthProfile::Balanced,
            custom_bytes_per_second: 2_000_000,
        };
        assert_eq!(settings.bytes_per_second(), 5_000_000);
        assert_eq!(settings.reconcile_speed(2_000_000).profile, BandwidthProfile::Custom);
        assert_eq!(
            BandwidthProfile::from_label("Slow network"),
            Some(BandwidthProfile::SlowNetwork)
        );
        assert!(!BandwidthSettings { custom_bytes_per_second: 123, ..settings }.is_valid());
    }
}
