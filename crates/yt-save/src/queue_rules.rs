//! Ordered, opt-in queue automation. Evaluate after analysis and before saving a new job.
//! Each action field is filled by the first matching rule that supplies it.
use std::path::PathBuf;

use chrono::{DateTime, LocalResult, NaiveTime, TimeZone};
use serde::{Deserialize, Serialize};

use crate::model::{DownloadMode, normalized_host_key};

const MAX_RULES: usize = 64;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QueueRule {
    pub name: String,
    pub enabled: bool,
    /// All specified conditions must match. An absent value matches anything.
    pub mode: Option<DownloadMode>,
    pub host: Option<String>,
    pub include_subdomains: bool,
    pub playlist: Option<bool>,
    pub minimum_bytes: Option<u64>,
    /// Explicit user-configured absolute destination.
    pub destination: Option<PathBuf>,
    /// Local HH:MM on the next occurrence. Existing explicit schedules take precedence.
    pub schedule_at: Option<String>,
    /// Maximum simultaneous jobs for this host, applied as a cap on the global host limit.
    pub per_host_limit: Option<usize>,
}

pub struct RuleContext<'a> {
    pub url: &'a str,
    pub mode: DownloadMode,
    pub is_playlist: Option<bool>,
    pub estimated_bytes: Option<u64>,
    pub explicit_destination: bool,
    pub explicit_schedule: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueueDecision {
    pub destination: Option<PathBuf>,
    pub scheduled_at: Option<i64>,
    pub per_host_limit: Option<usize>,
    /// Names of rules that supplied at least one action.
    pub applied_rules: Vec<String>,
}

impl QueueRule {
    /// Normalize once on save/load. Reject invalid rules rather than silently changing intent.
    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty()
            || self.name.chars().count() > 80
            || self.name.chars().any(char::is_control)
        {
            return Err("Rule names must contain 1–80 visible characters.".into());
        }
        if let Some(host) = self.host.as_ref() {
            let canonical = normalized_host_key(&format!("https://{host}"));
            if canonical.as_ref() != Some(host) || host.contains(['/', ':', '@', '*', '?', '#']) {
                return Err(
                    "Use a lowercase hostname without a scheme, port, path, or wildcard.".into()
                );
            }
        } else if self.include_subdomains {
            return Err("Subdomain matching requires a hostname.".into());
        }
        if self.minimum_bytes == Some(0) {
            return Err("Minimum size must be positive.".into());
        }
        if self.destination.as_ref().is_some_and(|path| !path.is_absolute()) {
            return Err("Rule destinations must be absolute paths.".into());
        }
        if self.schedule_at.as_ref().is_some_and(|time| parse_time(time).is_none()) {
            return Err("Use a valid local HH:MM schedule time.".into());
        }
        if self.per_host_limit.is_some_and(|limit| !(1..=8).contains(&limit)) {
            return Err("Per-site concurrency must be between 1 and 8.".into());
        }
        if self.destination.is_none() && self.schedule_at.is_none() && self.per_host_limit.is_none()
        {
            return Err("A queue rule must have at least one action.".into());
        }
        Ok(())
    }

    fn matches(&self, context: &RuleContext<'_>, host: Option<&str>) -> bool {
        self.mode.is_none_or(|mode| mode == context.mode)
            && self.playlist.is_none_or(|value| context.is_playlist == Some(value))
            && self
                .minimum_bytes
                .is_none_or(|min| context.estimated_bytes.is_some_and(|n| n >= min))
            && self.host.as_deref().is_none_or(|rule_host| {
                host.is_some_and(|host| {
                    host == rule_host
                        || (self.include_subdomains
                            && host
                                .strip_suffix(rule_host)
                                .is_some_and(|prefix| prefix.ends_with('.')))
                })
            })
    }
}

pub fn validate_rules(rules: &[QueueRule]) -> Result<(), String> {
    if rules.len() > MAX_RULES {
        return Err("Use at most 64 queue rules.".into());
    }
    for (index, rule) in rules.iter().enumerate() {
        rule.validate().map_err(|error| format!("Rule {}: {error}", index + 1))?;
        if rules[..index]
            .iter()
            .any(|prior| prior.name.trim().eq_ignore_ascii_case(rule.name.trim()))
        {
            return Err("Queue rule names must be unique.".into());
        }
    }
    Ok(())
}

/// Manual destination and schedule choices win. Missing metadata never matches a condition.
pub fn evaluate<Tz: TimeZone>(
    rules: &[QueueRule],
    context: &RuleContext<'_>,
    now: DateTime<Tz>,
) -> Result<QueueDecision, String> {
    validate_rules(rules)?;
    let host = normalized_host_key(context.url);
    let mut decision = QueueDecision::default();
    for rule in rules.iter().filter(|rule| rule.enabled && rule.matches(context, host.as_deref())) {
        let mut applied = false;
        if !context.explicit_destination
            && decision.destination.is_none()
            && rule.destination.is_some()
        {
            decision.destination = rule.destination.clone();
            applied = true;
        }
        if !context.explicit_schedule
            && decision.scheduled_at.is_none()
            && let Some(time) = rule.schedule_at.as_deref()
        {
            decision.scheduled_at = Some(
                next_occurrence(time, &now).ok_or("Could not resolve the local schedule time.")?,
            );
            applied = true;
        }
        if decision.per_host_limit.is_none() && rule.per_host_limit.is_some() {
            decision.per_host_limit = rule.per_host_limit;
            applied = true;
        }
        if applied {
            decision.applied_rules.push(rule.name.clone());
        }
    }
    Ok(decision)
}

fn parse_time(value: &str) -> Option<NaiveTime> {
    let bytes = value.as_bytes();
    if bytes.len() != 5
        || bytes[2] != b':'
        || !bytes[..2].iter().chain(&bytes[3..]).all(u8::is_ascii_digit)
    {
        return None;
    }
    NaiveTime::from_hms_opt(
        u32::from(bytes[0] - b'0') * 10 + u32::from(bytes[1] - b'0'),
        u32::from(bytes[3] - b'0') * 10 + u32::from(bytes[4] - b'0'),
        0,
    )
}

fn next_occurrence<Tz: TimeZone>(time: &str, now: &DateTime<Tz>) -> Option<i64> {
    let time = parse_time(time)?;
    let date = now.date_naive();
    // A skipped daylight-saving time is resolved on the next valid day.
    for day in 0..=7 {
        let local = date.checked_add_days(chrono::Days::new(day))?.and_time(time);
        let candidates = now.timezone().from_local_datetime(&local);
        let timestamp = match candidates {
            LocalResult::Single(value) => Some(value.timestamp()),
            LocalResult::Ambiguous(a, b) => [a.timestamp(), b.timestamp()]
                .into_iter()
                .filter(|timestamp| *timestamp > now.timestamp())
                .min(),
            LocalResult::None => None,
        };
        if let Some(timestamp) = timestamp.filter(|timestamp| *timestamp > now.timestamp()) {
            return Some(timestamp);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, TimeZone};

    fn now() -> DateTime<FixedOffset> {
        FixedOffset::east_opt(0).unwrap().with_ymd_and_hms(2026, 10, 16, 23, 0, 0).unwrap()
    }

    fn context() -> RuleContext<'static> {
        RuleContext {
            url: "https://music.example.com/item",
            mode: DownloadMode::AudioOnly,
            is_playlist: Some(true),
            estimated_bytes: Some(1000),
            explicit_destination: false,
            explicit_schedule: false,
        }
    }

    #[test]
    fn rules_merge_actions_in_order_and_manual_choices_win() {
        let rules = vec![
            QueueRule {
                name: "Audio".into(),
                enabled: true,
                mode: Some(DownloadMode::AudioOnly),
                destination: Some(std::env::temp_dir().join("Music")),
                ..Default::default()
            },
            QueueRule {
                name: "Playlist".into(),
                enabled: true,
                playlist: Some(true),
                destination: Some(std::env::temp_dir().join("Playlists")),
                schedule_at: Some("22:00".into()),
                ..Default::default()
            },
            QueueRule {
                name: "Site".into(),
                enabled: true,
                host: Some("example.com".into()),
                include_subdomains: true,
                per_host_limit: Some(2),
                ..Default::default()
            },
        ];
        let decision = evaluate(&rules, &context(), now()).unwrap();
        assert_eq!(decision.destination, rules[0].destination);
        assert_eq!(decision.scheduled_at, Some(now().timestamp() + 23 * 3600));
        assert_eq!(decision.per_host_limit, Some(2));
        assert_eq!(decision.applied_rules, vec!["Audio", "Playlist", "Site"]);
        let manual =
            RuleContext { explicit_destination: true, explicit_schedule: true, ..context() };
        let decision = evaluate(&rules, &manual, now()).unwrap();
        assert_eq!(decision.destination, None);
        assert_eq!(decision.scheduled_at, None);
        assert_eq!(decision.per_host_limit, Some(2));
    }

    #[test]
    fn unknown_metadata_and_unrelated_hosts_never_match() {
        let rule = QueueRule {
            name: "Large site".into(),
            enabled: true,
            host: Some("example.com".into()),
            include_subdomains: true,
            minimum_bytes: Some(1000),
            per_host_limit: Some(1),
            ..Default::default()
        };
        let unknown = RuleContext { estimated_bytes: None, ..context() };
        assert!(
            evaluate(std::slice::from_ref(&rule), &unknown, now())
                .unwrap()
                .applied_rules
                .is_empty()
        );
        let unrelated = RuleContext { url: "https://notexample.com/a", ..context() };
        assert!(
            evaluate(std::slice::from_ref(&rule), &unrelated, now())
                .unwrap()
                .applied_rules
                .is_empty()
        );
        assert!(evaluate(&[rule], &context(), now()).unwrap().per_host_limit.is_some());
    }

    #[test]
    fn rejects_invalid_rules_and_duplicate_names() {
        let valid = QueueRule {
            name: "Limit".into(),
            enabled: true,
            per_host_limit: Some(1),
            ..Default::default()
        };
        assert!(validate_rules(&[valid.clone(), valid.clone()]).is_err());
        assert!(
            QueueRule { schedule_at: Some("24:00".into()), ..valid.clone() }.validate().is_err()
        );
        assert!(
            QueueRule { host: Some("*.example.com".into()), ..valid.clone() }.validate().is_err()
        );
        assert!(QueueRule { per_host_limit: Some(9), ..valid }.validate().is_err());
    }
}
