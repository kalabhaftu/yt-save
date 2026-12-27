//! Optional Windows power policy for dispatching and pausing downloads.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BatteryPolicy {
    min_percent: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BatterySnapshot {
    Unknown,
    NoBattery,
    ExternalPower,
    Battery { percent: u8 },
}

impl BatteryPolicy {
    /// Zero disables the policy. A nonzero threshold must be between 5 and 100.
    pub(crate) fn from_percent(min_percent: u32) -> Result<Self, String> {
        if min_percent != 0 && !(5..=100).contains(&min_percent) {
            return Err("Battery threshold must be 0 or between 5 and 100 percent.".to_owned());
        }
        Ok(Self { min_percent })
    }

    pub(crate) fn min_percent(self) -> u32 {
        self.min_percent
    }

    pub(crate) fn enabled(self) -> bool {
        self.min_percent != 0
    }

    pub(crate) fn is_valid(self) -> bool {
        Self::from_percent(self.min_percent).is_ok()
    }

    /// Unknown power state holds work when the policy is enabled.
    pub(crate) fn allows(self, snapshot: &BatterySnapshot) -> Result<(), String> {
        if !self.is_valid() {
            return Err("Invalid battery policy.".to_owned());
        }
        if !self.enabled() {
            return Ok(());
        }
        match *snapshot {
            BatterySnapshot::Unknown => Err("Windows power status is unavailable.".to_owned()),
            BatterySnapshot::Battery { percent } if u32::from(percent) <= self.min_percent => {
                Err(format!(
                    "Battery is at {percent}%. Waiting for external power or a level above {}%.",
                    self.min_percent
                ))
            }
            BatterySnapshot::Battery { percent } if percent > 100 => {
                Err("Windows battery level is unavailable.".to_owned())
            }
            _ => Ok(()),
        }
    }
}

/// GetSystemPowerStatus is a short local OS call and does not access network services.
pub(crate) async fn battery_snapshot() -> BatterySnapshot {
    #[cfg(windows)]
    {
        tokio::task::spawn_blocking(|| {
            use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
            let mut status = SYSTEM_POWER_STATUS::default();
            if unsafe { GetSystemPowerStatus(&mut status) } == 0 {
                return BatterySnapshot::Unknown;
            }
            decode_power_status(status.ACLineStatus, status.BatteryFlag, status.BatteryLifePercent)
        })
        .await
        .unwrap_or(BatterySnapshot::Unknown)
    }
    #[cfg(not(windows))]
    {
        BatterySnapshot::Unknown
    }
}

fn decode_power_status(ac: u8, flags: u8, percent: u8) -> BatterySnapshot {
    // BatteryFlag 255 means unknown, and must not be interpreted as no battery.
    if flags != 255 && flags & 128 != 0 {
        BatterySnapshot::NoBattery
    } else if ac == 1 || (flags != 255 && flags & 8 != 0) {
        BatterySnapshot::ExternalPower
    } else if ac == 0 && flags != 255 && percent <= 100 {
        BatterySnapshot::Battery { percent }
    } else {
        BatterySnapshot::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_holds_at_threshold_and_allows_external_power() {
        assert!(BatteryPolicy::from_percent(4).is_err());
        assert!(BatteryPolicy::from_percent(101).is_err());
        let policy = BatteryPolicy::from_percent(20).unwrap();
        assert!(policy.allows(&BatterySnapshot::Battery { percent: 20 }).is_err());
        assert!(policy.allows(&BatterySnapshot::Battery { percent: 21 }).is_ok());
        assert!(policy.allows(&BatterySnapshot::ExternalPower).is_ok());
        assert!(policy.allows(&BatterySnapshot::NoBattery).is_ok());
        assert!(policy.allows(&BatterySnapshot::Unknown).is_err());
        assert!(BatteryPolicy::default().allows(&BatterySnapshot::Unknown).is_ok());
    }

    #[test]
    fn windows_unknown_values_do_not_imply_no_battery() {
        assert_eq!(decode_power_status(255, 255, 255), BatterySnapshot::Unknown);
        assert_eq!(decode_power_status(0, 128, 255), BatterySnapshot::NoBattery);
        assert_eq!(decode_power_status(1, 255, 255), BatterySnapshot::ExternalPower);
        assert_eq!(decode_power_status(255, 8, 15), BatterySnapshot::ExternalPower);
        assert_eq!(decode_power_status(0, 1, 15), BatterySnapshot::Battery { percent: 15 });
        assert_eq!(decode_power_status(0, 1, 255), BatterySnapshot::Unknown);
    }
}
