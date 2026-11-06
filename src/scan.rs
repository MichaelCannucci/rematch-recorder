//! `scan`: replay log files offline and report what would have been recorded.

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::NaiveDateTime;

use crate::config::Config;
use crate::events::{parse_line, split_prefix};
use crate::session::{Session, format_duration};
use crate::tracker::{Action, StopReason, Tracker};

pub struct Scanned {
    pub session: Session,
    pub end_ts: NaiveDateTime,
    pub reason: StopReason,
    /// People in the lobby when the game started, if the log said.
    pub players: Option<usize>,
}

impl Scanned {
    pub fn duration(&self) -> Duration {
        self.session.offset(self.end_ts)
    }
}

pub fn sessions_in<'a>(lines: impl IntoIterator<Item = &'a str>, min_duration: Duration) -> Vec<Scanned> {
    let mut tracker = Tracker::with_min_duration(min_duration);
    let mut current: Option<Session> = None;
    let mut players = None;
    let mut last_ts = None;
    let mut out = Vec::new();
    for line in lines {
        if current.is_some()
            && let Some((ts, _)) = split_prefix(line)
        {
            last_ts = Some(ts);
        }
        let Some(ev) = parse_line(line) else { continue };
        for action in tracker.handle(&ev) {
            match action {
                Action::Start { map, game, players: p, ts } => {
                    players = p;
                    current = Some(Session::new(map, game, ts, false));
                }
                Action::Marker { kind, ts } => {
                    if let Some(s) = &mut current {
                        s.mark(kind, ts);
                    }
                }
                Action::Stop { reason, ts } => {
                    if let Some(session) = current.take() {
                        out.push(Scanned { session, end_ts: ts, reason, players });
                    }
                }
            }
        }
    }
    if let Some(session) = current {
        let end_ts = last_ts.unwrap_or(session.start_ts);
        out.push(Scanned { session, end_ts, reason: StopReason::EndOfLog, players });
    }
    out
}

pub fn run(cfg: &Config, files: &[PathBuf], show_chapters: bool) -> Result<()> {
    let min = Duration::from_secs(cfg.min_duration_secs);
    let (mut total, mut kept) = (0, 0);
    for file in files {
        let bytes = fs::read(file).with_context(|| format!("reading {}", file.display()))?;
        let text = String::from_utf8_lossy(&bytes);
        let sessions = sessions_in(text.lines(), min);
        println!("{}: {} custom match(es)", file.display(), sessions.len());
        for s in &sessions {
            let duration = s.duration();
            let too_few = s.players.is_some_and(|n| n < cfg.min_players);
            let discard = duration < min || too_few;
            total += 1;
            kept += usize::from(!discard);
            println!(
                "  {}  game {:>2}  {:<26} {:>7}  {:>2} goals  {:<10}  ended: {:?}{}",
                s.session.start_ts.format("%Y-%m-%d %H:%M:%S UTC"),
                s.session.game,
                s.session.map,
                format_duration(duration),
                s.session.goals(),
                if s.session.completed() { "full time" } else { "incomplete" },
                s.reason,
                match (too_few, discard) {
                    (true, _) => format!("  (would skip: {} in lobby)", s.players.unwrap_or(0)),
                    (false, true) => "  (would discard)".to_string(),
                    _ => String::new(),
                },
            );
            if show_chapters && !discard {
                for c in s.session.chapters(duration) {
                    println!("        {:>7}  {}", format_duration(c.start), c.title);
                }
                if cfg.scoreboard
                    && let Some(at) =
                        s.session.scoreboard_at(duration, Duration::from_millis(cfg.scoreboard_delay_ms))
                {
                    println!("        {:>7}  [scoreboard screenshot]", format_duration(at));
                }
            }
        }
    }
    println!("total: {total} custom matches, {kept} would be kept");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CUSTOM: &str = include_str!("../tests/fixtures/custom_matches.log");
    const MATCHMADE: &str = include_str!("../tests/fixtures/matchmade.log");

    #[test]
    fn real_session_with_custom_and_matchmade_games() {
        let sessions = sessions_in(CUSTOM.lines(), Duration::ZERO);
        let maps: Vec<_> = sessions.iter().map(|s| s.session.map.as_str()).collect();
        // 11 custom matches, then six matchmade games that must not appear.
        assert_eq!(
            maps,
            [
                "Geothermic_94x64_Night", "Hydraulic_94x64_Night", "Coliseum_94x64_Day",
                "Hydraulic_94x64_Night", "Hydraulic_94x64_Night", "Hydraulic_94x64_Night",
                "Hydraulic_94x64_Night", "Hydraulic_94x64_Night", "Hydraulic_94x64_Night",
                "Coliseum_94x64_Day", "Hydraulic_94x64_Night",
            ]
        );
        let first = &sessions[0];
        assert!(first.session.completed());
        assert_eq!(first.reason, StopReason::LeftStadium);
        assert!(first.duration() > Duration::from_secs(7 * 60));
        // Leaving 7s after a rematch loaded.
        assert!(sessions[2].duration() < Duration::from_secs(10));
        assert!(!sessions[2].session.completed());
    }

    #[test]
    fn matchmade_only_log_records_nothing() {
        assert!(sessions_in(MATCHMADE.lines(), Duration::ZERO).is_empty());
    }
}
