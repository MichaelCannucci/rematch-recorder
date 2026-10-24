//! Temporarily not recording (e.g. while labbing in customs). The pause is a
//! tiny state file that the CLI writes and the daemon polls, so it needs no IPC
//! and survives daemon restarts.

use std::fs;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local};

use crate::config::Config;

const INDEFINITE: &str = "indefinite";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pause {
    /// Until `resume`.
    Indefinite,
    Until(DateTime<Local>),
}

impl Pause {
    pub fn expired(&self, now: DateTime<Local>) -> bool {
        matches!(self, Pause::Until(t) if *t <= now)
    }

    /// "until 21:30", or with the day when it isn't today.
    pub fn describe(&self, now: DateTime<Local>) -> String {
        match self {
            Pause::Indefinite => "until `rematch-recorder resume`".into(),
            Pause::Until(t) if t.date_naive() == now.date_naive() => format!("until {}", t.format("%H:%M")),
            Pause::Until(t) => format!("until {}", t.format("%a %-d %b %H:%M")),
        }
    }
}

/// The current pause, or `None` if recording isn't paused. A missing or
/// unreadable file counts as not paused, so a bad file can't silently stop
/// recordings forever.
pub fn read(path: &Path) -> Option<Pause> {
    let text = fs::read_to_string(path).ok()?;
    let text = text.trim();
    if text == INDEFINITE {
        return Some(Pause::Indefinite);
    }
    DateTime::parse_from_rfc3339(text).ok().map(|t| Pause::Until(t.with_timezone(&Local)))
}

pub fn write(path: &Path, pause: Pause) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let text = match pause {
        Pause::Indefinite => INDEFINITE.to_string(),
        Pause::Until(t) => t.to_rfc3339(),
    };
    // Write then rename, so the daemon never reads a half-written file.
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, text + "\n").with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
}

/// Removes the pause; returns whether there was one.
pub fn clear(path: &Path) -> Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
    }
}

/// Parses durations like `2h`, `90m`, `1h30m` or `45s` (also `d` for days).
pub fn parse_duration(s: &str) -> Result<Duration> {
    let hint = || format!("expected a duration like 2h, 90m or 1h30m, got {s:?}");
    let mut total = 0u64;
    let mut digits = String::new();
    for c in s.trim().chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let unit = match c {
            'd' => 86_400,
            'h' => 3_600,
            'm' => 60,
            's' => 1,
            _ => bail!(hint()),
        };
        let n: u64 = digits.parse().with_context(hint)?;
        total = total.saturating_add(n.saturating_mul(unit));
        digits.clear();
    }
    if !digits.is_empty() || total == 0 {
        bail!(hint());
    }
    Ok(Duration::from_secs(total))
}

pub fn pause_cmd(cfg: &Config, duration: Option<&str>) -> Result<()> {
    let now = Local::now();
    let pause = match duration {
        Some(d) => Pause::Until(now + chrono::Duration::from_std(parse_duration(d)?)?),
        None => Pause::Indefinite,
    };
    write(&cfg.pause_file, pause)?;
    println!("Recording paused {}.", pause.describe(now));
    println!("A match being recorded right now is stopped and kept.");
    Ok(())
}

pub fn resume_cmd(cfg: &Config) -> Result<()> {
    if clear(&cfg.pause_file)? {
        println!("Recording resumed (including a custom match already in progress).");
    } else {
        println!("Recording wasn't paused.");
    }
    Ok(())
}

pub fn status_cmd(cfg: &Config) -> Result<()> {
    let now = Local::now();
    match read(&cfg.pause_file) {
        Some(Pause::Until(t)) if t > now => {
            let left = (t - now).to_std().unwrap_or_default();
            println!("Paused {} ({} left).", Pause::Until(t).describe(now), format_left(left));
        }
        Some(Pause::Indefinite) => println!("Paused {}.", Pause::Indefinite.describe(now)),
        _ => println!("Recording custom matches."),
    }
    Ok(())
}

/// `1h05m` / `12m` / `40s`.
fn format_left(d: Duration) -> String {
    let s = d.as_secs();
    match (s / 3600, s % 3600 / 60) {
        (0, 0) => format!("{s}s"),
        (0, m) => format!("{m}m"),
        (h, m) => format!("{h}h{m:02}m"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn time_left() {
        assert_eq!(format_left(Duration::from_secs(40)), "40s");
        assert_eq!(format_left(Duration::from_secs(12 * 60 + 5)), "12m");
        assert_eq!(format_left(Duration::from_secs(3600 + 5 * 60)), "1h05m");
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("2h").unwrap(), Duration::from_secs(7200));
        assert_eq!(parse_duration("90m").unwrap(), Duration::from_secs(5400));
        assert_eq!(parse_duration("1h30m").unwrap(), Duration::from_secs(5400));
        assert_eq!(parse_duration(" 45s ").unwrap(), Duration::from_secs(45));
        assert_eq!(parse_duration("1d").unwrap(), Duration::from_secs(86_400));
        for bad in ["", "90", "h", "2x", "0m", "1.5h", "-1h"] {
            assert!(parse_duration(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn file_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/paused");
        assert_eq!(read(&path), None);

        write(&path, Pause::Indefinite).unwrap();
        assert_eq!(read(&path), Some(Pause::Indefinite));

        let until = Local.with_ymd_and_hms(2026, 10, 22, 21, 30, 0).unwrap();
        write(&path, Pause::Until(until)).unwrap();
        assert_eq!(read(&path), Some(Pause::Until(until)));

        assert!(clear(&path).unwrap());
        assert!(!clear(&path).unwrap());
        assert_eq!(read(&path), None);

        fs::write(&path, "garbage").unwrap();
        assert_eq!(read(&path), None);
    }

    #[test]
    fn expiry_and_description() {
        let now = Local.with_ymd_and_hms(2026, 10, 22, 20, 0, 0).unwrap();
        let later = Pause::Until(now + chrono::Duration::minutes(90));
        assert!(!later.expired(now));
        assert!(later.expired(now + chrono::Duration::minutes(90)));
        assert!(!Pause::Indefinite.expired(now));
        assert_eq!(later.describe(now), "until 21:30");
        assert_eq!(
            Pause::Until(now + chrono::Duration::days(1)).describe(now),
            "until Fri 23 Oct 20:00"
        );
    }
}
