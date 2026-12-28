use chrono::Timelike;
use serde::{Deserialize, Serialize};

/// A daily local-time window for starting queued downloads. Running jobs are allowed to finish.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueWindow {
    enabled: bool,
    start_minute: u16,
    end_minute: u16,
    #[serde(default)]
    pause_active: bool,
}

impl Default for QueueWindow {
    fn default() -> Self {
        Self { enabled: false, start_minute: 22 * 60, end_minute: 7 * 60, pause_active: false }
    }
}

impl QueueWindow {
    pub fn from_inputs(enabled: bool, start: &str, end: &str) -> Result<Self, String> {
        let start_minute = parse_minute(start)?;
        let end_minute = parse_minute(end)?;
        if start_minute == end_minute {
            return Err("Start and end times must differ.".to_owned());
        }
        Ok(Self { enabled, start_minute, end_minute, pause_active: false })
    }

    pub fn with_pause_active(mut self, pause_active: bool) -> Self {
        self.pause_active = pause_active;
        self
    }

    pub fn pause_active(self) -> bool {
        self.enabled && self.pause_active
    }

    pub fn is_valid(self) -> bool {
        self.start_minute < 1440 && self.end_minute < 1440 && self.start_minute != self.end_minute
    }

    pub fn enabled(self) -> bool {
        self.enabled
    }

    pub fn start(self) -> String {
        format_minute(self.start_minute)
    }

    pub fn end(self) -> String {
        format_minute(self.end_minute)
    }

    pub fn allows_now(self) -> bool {
        let local = chrono::Local::now();
        self.allows_minute((local.hour() * 60 + local.minute()) as u16)
    }

    fn allows_minute(self, minute: u16) -> bool {
        if !self.enabled {
            return true;
        }
        if self.start_minute < self.end_minute {
            (self.start_minute..self.end_minute).contains(&minute)
        } else {
            minute >= self.start_minute || minute < self.end_minute
        }
    }
}

fn parse_minute(value: &str) -> Result<u16, String> {
    let value = value.trim();
    let bytes = value.as_bytes();
    if bytes.len() != 5
        || bytes[2] != b':'
        || !bytes[..2].iter().chain(&bytes[3..]).all(u8::is_ascii_digit)
    {
        return Err("Use 24-hour HH:MM times.".to_owned());
    }
    let hour = u16::from(bytes[0] - b'0') * 10 + u16::from(bytes[1] - b'0');
    let minute = u16::from(bytes[3] - b'0') * 10 + u16::from(bytes[4] - b'0');
    if hour > 23 || minute > 59 {
        return Err("Use 24-hour HH:MM times.".to_owned());
    }
    Ok(hour * 60 + minute)
}

fn format_minute(minute: u16) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_handle_boundaries_and_midnight() {
        let overnight = QueueWindow::from_inputs(true, "22:00", "07:00").unwrap();
        assert!(overnight.allows_minute(22 * 60));
        assert!(overnight.allows_minute(0));
        assert!(!overnight.allows_minute(7 * 60));
        let daytime = QueueWindow::from_inputs(true, "09:00", "17:00").unwrap();
        assert!(!daytime.allows_minute(8 * 60 + 59));
        assert!(daytime.allows_minute(9 * 60));
        assert!(!daytime.allows_minute(17 * 60));
        assert!(QueueWindow::default().allows_minute(0));
    }

    #[test]
    fn rejects_invalid_times_and_equal_endpoints() {
        for value in ["24:00", "12:60", "1:00", "xx:yy", "１２:００"] {
            assert!(QueueWindow::from_inputs(true, value, "07:00").is_err());
        }
        assert!(QueueWindow::from_inputs(true, "07:00", "07:00").is_err());
    }

    #[test]
    fn active_pause_is_opt_in_and_requires_enabled_window() {
        let window = QueueWindow::from_inputs(true, "22:00", "07:00").unwrap();
        assert!(!window.pause_active());
        assert!(window.with_pause_active(true).pause_active());
        let disabled = QueueWindow::from_inputs(false, "22:00", "07:00").unwrap();
        assert!(!disabled.with_pause_active(true).pause_active());
        let legacy: QueueWindow =
            serde_json::from_str(r#"{"enabled":true,"start_minute":1320,"end_minute":420}"#)
                .unwrap();
        assert!(!legacy.pause_active());
    }
}
