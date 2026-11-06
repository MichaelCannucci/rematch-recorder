//! One recorded (or, for `scan`, would-be-recorded) custom match: its markers
//! and how they become chapters and a JSON sidecar.

use std::time::Duration;

use chrono::{DateTime, Local, NaiveDateTime};
use serde::Serialize;

use crate::tracker::{MarkerKind, StopReason};

#[derive(Debug, Clone)]
pub struct Session {
    pub map: String,
    /// Which match of the custom game this is (rematches count up from 1).
    pub game: u32,
    /// Log timestamp of the start; marker offsets are measured from here.
    pub start_ts: NaiveDateTime,
    pub started_at: DateTime<Local>,
    pub markers: Vec<(MarkerKind, NaiveDateTime)>,
    /// Recording began mid-match because the daemon (re)started during it.
    pub late_start: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Chapter {
    pub title: String,
    pub start: Duration,
    pub end: Duration,
}

#[derive(Debug, Serialize)]
pub struct Sidecar<'a> {
    pub map: &'a str,
    pub game: u32,
    pub started_at: String,
    pub duration_secs: f64,
    pub completed: bool,
    pub goals: u32,
    pub end_reason: StopReason,
    pub late_start: bool,
    pub markers: Vec<SidecarMarker>,
    /// Path of the end-of-match scoreboard screenshot, if one was taken.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scoreboard: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SidecarMarker {
    pub label: String,
    pub offset_secs: f64,
}

impl Session {
    pub fn new(map: String, game: u32, start_ts: NaiveDateTime, late_start: bool) -> Self {
        Session { map, game, start_ts, started_at: Local::now(), markers: Vec::new(), late_start }
    }

    pub fn mark(&mut self, kind: MarkerKind, ts: NaiveDateTime) {
        self.markers.push((kind, ts));
    }

    pub fn goals(&self) -> u32 {
        self.markers.iter().filter(|(k, _)| matches!(k, MarkerKind::Goal(_))).count() as u32
    }

    /// The final whistle was seen, i.e. nobody left before the end.
    pub fn completed(&self) -> bool {
        self.markers.iter().any(|(k, _)| *k == MarkerKind::FullTime)
    }

    pub fn offset(&self, ts: NaiveDateTime) -> Duration {
        (ts - self.start_ts).to_std().unwrap_or_default()
    }

    /// Chapters covering `[0, duration]`, starting with the pre-match section.
    /// Markers beyond the end of the video are dropped.
    pub fn chapters(&self, duration: Duration) -> Vec<Chapter> {
        let mut starts = vec![("Pre-match".to_string(), Duration::ZERO)];
        for (kind, ts) in &self.markers {
            let at = self.offset(*ts);
            if at < duration {
                starts.push((kind.label(), at));
            }
        }
        starts
            .iter()
            .enumerate()
            .map(|(i, (title, start))| Chapter {
                title: title.clone(),
                start: *start,
                end: starts.get(i + 1).map_or(duration, |next| next.1),
            })
            .filter(|c| c.end > c.start)
            .collect()
    }

    pub fn sidecar(&self, duration: Duration, end_reason: StopReason) -> Sidecar<'_> {
        Sidecar {
            map: &self.map,
            game: self.game,
            started_at: self.started_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
            duration_secs: round_ms(duration),
            completed: self.completed(),
            goals: self.goals(),
            end_reason,
            late_start: self.late_start,
            markers: self
                .markers
                .iter()
                .map(|(k, ts)| SidecarMarker { label: k.label(), offset_secs: round_ms(self.offset(*ts)) })
                .collect(),
            scoreboard: None,
        }
    }

    /// Where in the video to grab the scoreboard: `delay` after the stats
    /// screen opens (it takes about a second to animate in), or just before
    /// the video ends if the player left sooner than that.
    pub fn scoreboard_at(&self, duration: Duration, delay: Duration) -> Option<Duration> {
        let (_, ts) = self.markers.iter().find(|(k, _)| *k == MarkerKind::Stats)?;
        let opened = self.offset(*ts);
        if opened >= duration {
            return None;
        }
        let last_frame = duration.saturating_sub(SCOREBOARD_END_MARGIN);
        Some((opened + delay).min(last_frame).max(opened))
    }
}

/// Leaving the stadium is logged as the screen starts changing, so stay a bit
/// clear of the very end of the video.
const SCOREBOARD_END_MARGIN: Duration = Duration::from_millis(500);

fn round_ms(d: Duration) -> f64 {
    (d.as_secs_f64() * 1000.0).round() / 1000.0
}

/// Renders chapters in ffmpeg's FFMETADATA1 format.
pub fn ffmetadata(chapters: &[Chapter]) -> String {
    let mut out = String::from(";FFMETADATA1\n");
    for c in chapters {
        out.push_str(&format!(
            "\n[CHAPTER]\nTIMEBASE=1/1000\nSTART={}\nEND={}\ntitle={}\n",
            c.start.as_millis(),
            c.end.as_millis(),
            escape_ffmetadata(&c.title)
        ));
    }
    out
}

fn escape_ffmetadata(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '=' | ';' | '#' | '\\' | '\n') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `8m05s` style.
pub fn format_duration(d: Duration) -> String {
    let s = d.as_secs();
    format!("{}m{:02}s", s / 60, s % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%H:%M:%S%.3f %Y-%m-%d").unwrap()
    }

    fn sample() -> Session {
        let mut s = Session::new("Hydraulic_94x64_Night".into(), 1, ts("02:00:00.000 2026-10-21"), false);
        s.mark(MarkerKind::Kickoff, ts("02:00:10.500 2026-10-21"));
        s.mark(MarkerKind::Goal(1), ts("02:01:00.000 2026-10-21"));
        s.mark(MarkerKind::FullTime, ts("02:08:00.000 2026-10-21"));
        s
    }

    #[test]
    fn chapters_are_contiguous_and_clipped() {
        let chapters = sample().chapters(Duration::from_secs(300));
        let titles: Vec<_> = chapters.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(titles, ["Pre-match", "Kickoff", "Goal 1"]);
        assert_eq!(chapters[1].start, Duration::from_millis(10_500));
        assert_eq!(chapters[1].end, Duration::from_secs(60));
        assert_eq!(chapters[2].end, Duration::from_secs(300));
    }

    #[test]
    fn scoreboard_timing() {
        let delay = Duration::from_secs(2);
        let mut s = sample();
        // No stats screen (e.g. left before full time): no screenshot.
        assert_eq!(s.scoreboard_at(Duration::from_secs(600), delay), None);

        s.mark(MarkerKind::Stats, ts("02:08:07.000 2026-10-21"));
        // Normal case: two seconds after the stats screen opened at 487s.
        assert_eq!(s.scoreboard_at(Duration::from_secs(600), delay), Some(Duration::from_secs(489)));
        // Left after 1.5s: last frame before leaving.
        assert_eq!(s.scoreboard_at(Duration::from_millis(488_500), delay), Some(Duration::from_secs(488)));
        // Left almost instantly: never earlier than the screen opening.
        assert_eq!(s.scoreboard_at(Duration::from_millis(487_200), delay), Some(Duration::from_secs(487)));
        // Stats marker after the video ended.
        assert_eq!(s.scoreboard_at(Duration::from_secs(400), delay), None);
    }

    #[test]
    fn ffmetadata_format() {
        let meta = ffmetadata(&sample().chapters(Duration::from_secs(600)));
        assert!(meta.starts_with(";FFMETADATA1\n"));
        assert!(meta.contains("[CHAPTER]\nTIMEBASE=1/1000\nSTART=10500\nEND=60000\ntitle=Kickoff\n"));
        assert_eq!(escape_ffmetadata("a=b;c"), "a\\=b\\;c");
    }

    #[test]
    fn sidecar_summary() {
        let s = sample();
        let car = s.sidecar(Duration::from_millis(500_123), StopReason::LeftStadium);
        assert!(car.completed);
        assert_eq!(car.goals, 1);
        assert_eq!(car.duration_secs, 500.123);
        let json = serde_json::to_string(&car).unwrap();
        assert!(json.contains("\"end_reason\":\"left_stadium\""));
        assert!(json.contains("{\"label\":\"Goal 1\",\"offset_secs\":60.0}"));
    }
}
