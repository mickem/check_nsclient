//! The daily limit on explanations an LLM profile may ask for (`llm login --daily-limit`).
//!
//! A monitoring system runs `execute-nagios --llm` for every failing service on every
//! check interval, so a flapping service or an outage across many hosts can turn into
//! thousands of paid model calls. The limit caps that per profile and per day.
//!
//! Every profile's count for the day lives in one small JSON file next to the
//! configuration. The file is locked while a count is read and written, so checks the
//! monitoring system runs in parallel cannot together go over the limit. A day is a UTC
//! day: the count resets at 00:00 UTC.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// The file the counts are kept in, next to the configuration file.
pub fn usage_file() -> anyhow::Result<PathBuf> {
    let config = confy::get_configuration_file_path(crate::constants::SERVICE_NAME, None)?;
    let dir = config
        .parent()
        .ok_or_else(|| anyhow::anyhow!("no directory for {}", config.display()))?;
    Ok(dir.join("llm-usage.json"))
}

/// A profile's limit, and where its count is kept.
#[derive(Debug, Clone, PartialEq)]
pub struct DailyLimit {
    pub profile: String,
    pub max: u32,
    pub file: PathBuf,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Usage {
    #[serde(flatten)]
    profiles: BTreeMap<String, DayCount>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DayCount {
    day: String,
    count: u32,
}

impl Usage {
    fn used(&self, profile: &str, today: &str) -> u32 {
        self.profiles
            .get(profile)
            .filter(|c| c.day == today)
            .map_or(0, |c| c.count)
    }
}

/// Take one of today's explanations for `limit.profile`, or say why there is none left.
///
/// Counted before the request is sent, so a request that fails counts too: the provider
/// may bill it, and a limit that a failing provider could not use up would not cap
/// anything. When the count cannot be read or written, no request is sent either: a cost
/// control that fails open does not control the cost.
pub fn take(limit: &DailyLimit, today: &str) -> Result<u32, String> {
    let failed = |e: std::io::Error| {
        format!(
            "could not count today's explanations in {}: {e}",
            limit.file.display()
        )
    };
    if let Some(dir) = limit.file.parent() {
        std::fs::create_dir_all(dir).map_err(failed)?;
    }
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&limit.file)
        .map_err(failed)?;
    // Held until `file` is dropped at the end of this function.
    file.lock().map_err(failed)?;
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(failed)?;
    let mut usage: Usage = match text.trim() {
        "" => Usage::default(),
        text => serde_json::from_str(text).map_err(|e| {
            format!(
                "could not read today's explanation count from {} ({e}); delete the file to start counting again",
                limit.file.display()
            )
        })?,
    };
    let used = usage.used(&limit.profile, today);
    if used >= limit.max {
        return Err(format!(
            "LLM profile '{}' has used its {} for today (the count resets at 00:00 UTC)",
            limit.profile,
            explanations(limit.max)
        ));
    }
    usage.profiles.insert(
        limit.profile.clone(),
        DayCount {
            day: today.to_string(),
            count: used + 1,
        },
    );
    let text = serde_json::to_string_pretty(&usage).map_err(|e| e.to_string())? + "\n";
    file.set_len(0).map_err(failed)?;
    file.seek(SeekFrom::Start(0)).map_err(failed)?;
    file.write_all(text.as_bytes()).map_err(failed)?;
    Ok(used + 1)
}

/// "1 explanation", "50 explanations".
pub fn explanations(n: u32) -> String {
    match n {
        1 => "1 explanation".to_string(),
        n => format!("{n} explanations"),
    }
}

/// How many explanations `profile` has used today, for `llm list`. Read without the lock:
/// it is only shown.
pub fn used_today(file: &Path, profile: &str, today: &str) -> u32 {
    std::fs::read_to_string(file)
        .ok()
        .and_then(|text| serde_json::from_str::<Usage>(&text).ok())
        .map_or(0, |usage| usage.used(profile, today))
}

/// Today's date in UTC, as `YYYY-MM-DD`.
pub fn today_utc() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    civil_date((secs / 86_400) as i64)
}

/// The calendar date `days` days after 1970-01-01 (Howard Hinnant's `civil_from_days`).
fn civil_date(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limit(dir: &tempfile::TempDir, profile: &str, max: u32) -> DailyLimit {
        DailyLimit {
            profile: profile.into(),
            max,
            file: dir.path().join("sub").join("llm-usage.json"),
        }
    }

    #[test]
    fn the_limit_is_per_profile_and_per_day() {
        let dir = tempfile::tempdir().unwrap();
        let claude = limit(&dir, "claude", 2);
        let local = limit(&dir, "local", 1);

        assert_eq!(take(&claude, "2026-12-13"), Ok(1));
        assert_eq!(take(&claude, "2026-12-13"), Ok(2));
        let err = take(&claude, "2026-12-13").unwrap_err();
        assert!(
            err.contains("LLM profile 'claude' has used its 2 explanations for today"),
            "{err}"
        );
        // Another profile counts on its own.
        assert_eq!(take(&local, "2026-12-13"), Ok(1));
        assert!(take(&local, "2026-12-13").is_err());
        assert_eq!(used_today(&claude.file, "claude", "2026-12-13"), 2);

        // A new day starts from zero.
        assert_eq!(used_today(&claude.file, "claude", "2026-12-14"), 0);
        assert_eq!(take(&claude, "2026-12-14"), Ok(1));
        // A lower limit takes effect at once.
        let lowered = limit(&dir, "claude", 1);
        assert!(take(&lowered, "2026-12-14").is_err());
    }

    #[test]
    fn parallel_checks_together_stay_within_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let claude = limit(&dir, "claude", 10);
        let taken: Vec<bool> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..25)
                .map(|_| s.spawn(|| take(&claude, "2026-12-13").is_ok()))
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(taken.iter().filter(|ok| **ok).count(), 10);
        assert_eq!(used_today(&claude.file, "claude", "2026-12-13"), 10);
    }

    #[test]
    fn an_unreadable_count_sends_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let claude = limit(&dir, "claude", 10);
        std::fs::create_dir_all(claude.file.parent().unwrap()).unwrap();
        std::fs::write(&claude.file, "not json").unwrap();
        let err = take(&claude, "2026-12-13").unwrap_err();
        assert!(err.contains("delete the file"), "{err}");
    }

    #[test]
    fn days_since_the_epoch_become_dates() {
        assert_eq!(civil_date(0), "1970-01-01");
        assert_eq!(civil_date(11_016), "2000-02-29");
        assert_eq!(civil_date(20_800), "2026-12-13");
        assert_eq!(civil_date(-1), "1969-12-31");
    }
}
