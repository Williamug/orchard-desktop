//! What the user chose in the menu, kept in the app's configuration folder.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use chrono::{DateTime, Days, Local, TimeZone};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

/// In hours, with their names in the menu
pub const INTERVALS: [(u64, &str); 3] = [(6, "Every 6 hours"), (24, "Once a day"), (168, "Once a week")];
/// When a snooze ends, on its last day
const MORNING: u32 = 9;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub notifications: bool,
    pub check_hours: u64,
    /// Seconds since 1970. No notifications about new problems before then
    pub snoozed_until: Option<i64>,
    /// Projects with new problems found during the snooze, by path. Orchard reports a problem as new only once, so
    /// without these they would never be announced
    pub missed: BTreeMap<String, String>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { notifications: true, check_hours: INTERVALS[0].0, snoozed_until: None, missed: BTreeMap::new() }
    }
}

impl Settings {
    fn file(app: &AppHandle) -> Option<PathBuf> {
        app.path().app_config_dir().ok().map(|dir| dir.join("settings.json"))
    }

    pub fn load(app: &AppHandle) -> Self {
        Self::file(app)
            .and_then(|file| std::fs::read_to_string(file).ok())
            .and_then(|contents| serde_json::from_str(&contents).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, app: &AppHandle) {
        if let Some(file) = Self::file(app) {
            let _ = file.parent().map(std::fs::create_dir_all);
            let _ = std::fs::write(file, serde_json::to_string_pretty(self).unwrap_or_default());
        }
    }

    pub fn check_every(&self) -> Duration {
        Duration::from_secs(self.check_hours.max(1).saturating_mul(60 * 60))
    }

    pub fn snooze<Tz: TimeZone>(&mut self, now: DateTime<Tz>, days: u64) {
        self.snoozed_until = Some(morning_after(now, days));
    }

    /// The end of a snooze whose time has come, or that the user stops. Returns the projects to announce, if any.
    pub fn end_snooze(&mut self) -> Vec<(String, String)> {
        self.snoozed_until = None;
        std::mem::take(&mut self.missed).into_iter().collect()
    }

    /// "Snoozed until 17 Dec, 09:00"
    pub fn snooze_label(&self) -> Option<String> {
        let until = Local.timestamp_opt(self.snoozed_until?, 0).single()?;
        Some(format!("Snoozed until {}", until.format("%-d %b, %H:%M")))
    }
}

fn morning_after<Tz: TimeZone>(now: DateTime<Tz>, days: u64) -> i64 {
    let zone = now.timezone();
    now.date_naive()
        .checked_add_days(Days::new(days))
        .and_then(|day| day.and_hms_opt(MORNING, 0, 0))
        .and_then(|time| zone.from_local_datetime(&time).earliest())
        .map(|time| time.timestamp())
        .unwrap_or_else(|| now.timestamp() + days as i64 * 24 * 60 * 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    #[test]
    fn reads_settings_of_earlier_versions() {
        let settings: Settings = serde_json::from_str(r#"{"notifications": false}"#).unwrap();
        assert!(!settings.notifications);
        assert_eq!(settings.check_every(), Duration::from_secs(6 * 60 * 60));
        assert_eq!(settings.snoozed_until, None);
    }

    #[test]
    fn snooze_ends_in_the_morning() {
        let zone = FixedOffset::east_opt(3 * 60 * 60).unwrap();
        let night = zone.with_ymd_and_hms(2026, 12, 31, 23, 30, 0).unwrap();
        let mut settings = Settings::default();
        settings.snooze(night, 1);
        assert_eq!(settings.snoozed_until, Some(zone.with_ymd_and_hms(2027, 1, 1, 9, 0, 0).unwrap().timestamp()));
        settings.snooze(night, 7);
        assert_eq!(settings.snoozed_until, Some(zone.with_ymd_and_hms(2027, 1, 7, 9, 0, 0).unwrap().timestamp()));
    }

    #[test]
    fn ending_a_snooze_hands_over_what_was_missed_once() {
        let mut settings = Settings { snoozed_until: Some(1), ..Settings::default() };
        settings.missed.insert("/sites/shop".into(), "shop".into());
        assert_eq!(settings.end_snooze(), vec![("/sites/shop".to_string(), "shop".to_string())]);
        assert_eq!(settings.snoozed_until, None);
        assert!(settings.end_snooze().is_empty());
    }
}
