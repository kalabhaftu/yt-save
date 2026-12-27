//! Windows connection cost and profile policy for queue scheduling.
use serde::{Deserialize, Serialize};

const MAX_PROFILES: usize = 32;
const MAX_PROFILE_CHARS: usize = 128;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkPolicy {
    avoid_metered: bool,
    preferred_profiles: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NetworkSnapshot {
    Unknown,
    Offline,
    Connected { profile: String, cost: NetworkCost },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkCost {
    Unknown,
    Unrestricted,
    Metered,
}

impl NetworkPolicy {
    pub fn from_inputs(avoid_metered: bool, preferred_profiles: &str) -> Result<Self, String> {
        let mut profiles = Vec::<String>::new();
        for profile in preferred_profiles.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            if profile.chars().count() > MAX_PROFILE_CHARS || profile.chars().any(char::is_control)
            {
                return Err("Network profile names must be at most 128 characters without control characters.".to_owned());
            }
            if !profiles.iter().any(|p| p.eq_ignore_ascii_case(profile)) {
                profiles.push(profile.to_owned());
            }
        }
        if profiles.len() > MAX_PROFILES {
            return Err("Choose at most 32 network profiles.".to_owned());
        }
        Ok(Self { avoid_metered, preferred_profiles: profiles })
    }

    pub fn is_valid(&self) -> bool {
        Self::from_inputs(self.avoid_metered, &self.preferred_profiles.join(","))
            .is_ok_and(|normalized| normalized == *self)
    }

    pub fn avoid_metered(&self) -> bool {
        self.avoid_metered
    }
    pub fn preferred_profiles(&self) -> String {
        self.preferred_profiles.join(", ")
    }
    pub fn enabled(&self) -> bool {
        self.avoid_metered || !self.preferred_profiles.is_empty()
    }

    /// Unknown signals hold the queue when a corresponding restriction is enabled.
    pub fn allows(&self, snapshot: &NetworkSnapshot) -> Result<(), String> {
        if !self.enabled() {
            return Ok(());
        }
        let (profile, cost) = match snapshot {
            NetworkSnapshot::Unknown => {
                return Err("Windows network state is unavailable.".to_owned());
            }
            NetworkSnapshot::Offline => {
                return Err("Windows reports no Internet connection.".to_owned());
            }
            NetworkSnapshot::Connected { profile, cost } => (profile, cost),
        };
        if self.avoid_metered {
            match cost {
                NetworkCost::Unknown => {
                    return Err("Windows has not reported the connection cost.".to_owned());
                }
                NetworkCost::Metered => {
                    return Err("The current connection is metered or restricted.".to_owned());
                }
                NetworkCost::Unrestricted => {}
            }
        }
        if !self.preferred_profiles.is_empty()
            && !self.preferred_profiles.iter().any(|name| name.eq_ignore_ascii_case(profile))
        {
            return Err(
                "The current Windows network profile is not on the preferred list.".to_owned()
            );
        }
        Ok(())
    }
}

/// Query Windows off the UI thread. A stuck OS call occupies at most one blocking worker.
pub async fn network_snapshot() -> NetworkSnapshot {
    #[cfg(windows)]
    {
        use std::sync::{Arc, OnceLock};
        use tokio::sync::Semaphore;
        static QUERY_SLOT: OnceLock<Arc<Semaphore>> = OnceLock::new();
        let slot = QUERY_SLOT.get_or_init(|| Arc::new(Semaphore::new(1))).clone();
        let Ok(permit) = slot.try_acquire_owned() else { return NetworkSnapshot::Unknown };
        let query = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            windows_snapshot()
        });
        tokio::time::timeout(std::time::Duration::from_secs(3), query)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(NetworkSnapshot::Unknown)
    }
    #[cfg(not(windows))]
    {
        NetworkSnapshot::Unknown
    }
}

#[cfg(windows)]
fn windows_snapshot() -> NetworkSnapshot {
    use windows::Networking::Connectivity::{
        NetworkConnectivityLevel, NetworkCostType, NetworkInformation,
    };
    use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { RoUninitialize() };
        }
    }
    // Do not uninitialize a worker whose apartment we did not initialize.
    if unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_err() {
        return NetworkSnapshot::Unknown;
    }
    let _apartment = Apartment;
    let query = || -> windows::core::Result<NetworkSnapshot> {
        let profile = match NetworkInformation::GetInternetConnectionProfile() {
            Ok(profile) => profile,
            Err(_) => return Ok(NetworkSnapshot::Unknown),
        };
        let connectivity = profile.GetNetworkConnectivityLevel()?;
        if connectivity == NetworkConnectivityLevel::None
            || connectivity == NetworkConnectivityLevel::LocalAccess
        {
            return Ok(NetworkSnapshot::Offline);
        }
        if connectivity != NetworkConnectivityLevel::InternetAccess {
            return Ok(NetworkSnapshot::Unknown);
        }
        let name = profile.ProfileName()?.to_string_lossy();
        let cost = match profile.GetConnectionCost() {
            Ok(cost) => {
                let kind = cost.NetworkCostType()?;
                if cost.Roaming()?
                    || cost.OverDataLimit()?
                    || cost.BackgroundDataUsageRestricted()?
                {
                    NetworkCost::Metered
                } else if kind == NetworkCostType::Unrestricted {
                    NetworkCost::Unrestricted
                } else if kind == NetworkCostType::Fixed || kind == NetworkCostType::Variable {
                    NetworkCost::Metered
                } else {
                    NetworkCost::Unknown
                }
            }
            Err(_) => NetworkCost::Unknown,
        };
        Ok(NetworkSnapshot::Connected { profile: name, cost })
    };
    query().unwrap_or(NetworkSnapshot::Unknown)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_respects_cost_and_profile_and_fails_closed_on_unknown() {
        let policy = NetworkPolicy::from_inputs(true, " Home, Office, home ").unwrap();
        assert_eq!(policy.preferred_profiles(), "Home, Office");
        assert!(policy.allows(&NetworkSnapshot::Unknown).is_err());
        assert!(policy.allows(&NetworkSnapshot::Offline).is_err());
        for (name, cost, allowed) in [
            ("home", NetworkCost::Unrestricted, true),
            ("Home", NetworkCost::Metered, false),
            ("Home", NetworkCost::Unknown, false),
            ("Other", NetworkCost::Unrestricted, false),
        ] {
            assert_eq!(
                policy
                    .allows(&NetworkSnapshot::Connected { profile: name.to_owned(), cost })
                    .is_ok(),
                allowed
            );
        }
        assert!(NetworkPolicy::default().allows(&NetworkSnapshot::Unknown).is_ok());
    }

    #[test]
    fn rejects_invalid_persisted_profiles() {
        let invalid: NetworkPolicy =
            serde_json::from_str(r#"{"avoid_metered":false,"preferred_profiles":["Home","home"]}"#)
                .unwrap();
        assert!(!invalid.is_valid());
        assert!(NetworkPolicy::from_inputs(true, "a\nb").is_err());
        assert!(NetworkPolicy::from_inputs(true, &"x".repeat(129)).is_err());
    }
}
