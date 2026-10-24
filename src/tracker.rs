//! Pure state machine deciding when a custom match recording starts and stops.
//! It never touches processes or files, so the daemon and `scan` share it.

use chrono::NaiveDateTime;
use serde::Serialize;

use crate::events::{Event, EventKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerKind {
    Kickoff,
    Goal(u32),
    Restart,
    FullTime,
    Stats,
}

impl MarkerKind {
    pub fn label(self) -> String {
        match self {
            MarkerKind::Kickoff => "Kickoff".into(),
            MarkerKind::Goal(n) => format!("Goal {n}"),
            MarkerKind::Restart => "Restart".into(),
            MarkerKind::FullTime => "Full time".into(),
            MarkerKind::Stats => "Stats".into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    // Decided by the tracker from the log.
    LeftStadium,
    SessionLeft,
    MatchmakingStarted,
    NewMap,
    GameExit,
    // Decided by the daemon.
    GameNotRunning,
    LogRotated,
    MaxDuration,
    RecorderDied,
    Paused,
    Shutdown,
    EndOfLog,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Start { map: String, ts: NaiveDateTime },
    Marker { kind: MarkerKind, ts: NaiveDateTime },
    Stop { reason: StopReason, ts: NaiveDateTime },
}

#[derive(Debug, Default)]
pub struct Tracker {
    /// Stadium loaded but not yet confirmed as a custom match.
    pending_map: Option<String>,
    /// `Some` while a custom match is being recorded.
    recording: Option<Recording>,
}

#[derive(Debug)]
struct Recording {
    map: String,
    goals: u32,
}

impl Tracker {
    pub fn handle(&mut self, ev: &Event) -> Vec<Action> {
        let mut out = Vec::new();
        let ts = ev.ts;
        match &ev.kind {
            EventKind::StadiumLoaded { map } => {
                // A map load while recording means we missed the exit; close it out.
                self.stop(StopReason::NewMap, ts, &mut out);
                self.pending_map = Some(map.clone());
            }
            EventKind::CustomSessionJoined => {
                if self.recording.is_none()
                    && let Some(map) = self.pending_map.take()
                {
                    out.push(Action::Start { map: map.clone(), ts });
                    self.recording = Some(Recording { map, goals: 0 });
                }
            }
            // In a rematch the "left" notice for the previous match arrives
            // after the next stadium has loaded, so it must not clear
            // `pending_map`.
            EventKind::CustomSessionLeft => self.stop(StopReason::SessionLeft, ts, &mut out),
            EventKind::Travel => {
                self.pending_map = None;
                self.stop(StopReason::LeftStadium, ts, &mut out);
            }
            EventKind::MatchFound => {
                self.pending_map = None;
                self.stop(StopReason::MatchmakingStarted, ts, &mut out);
            }
            EventKind::GameExit => {
                self.pending_map = None;
                self.stop(StopReason::GameExit, ts, &mut out);
            }
            EventKind::Kickoff => self.mark(MarkerKind::Kickoff, ts, &mut out),
            EventKind::Restart => self.mark(MarkerKind::Restart, ts, &mut out),
            EventKind::FullTime => self.mark(MarkerKind::FullTime, ts, &mut out),
            EventKind::Stats => self.mark(MarkerKind::Stats, ts, &mut out),
            EventKind::Goal => {
                if let Some(rec) = &mut self.recording {
                    rec.goals += 1;
                    out.push(Action::Marker { kind: MarkerKind::Goal(rec.goals), ts });
                }
            }
        }
        out
    }

    pub fn current_map(&self) -> Option<&str> {
        self.recording.as_ref().map(|r| r.map.as_str())
    }

    /// Forget any in-progress match, e.g. after the daemon stopped the
    /// recording on its own or the log was replaced.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    fn mark(&self, kind: MarkerKind, ts: NaiveDateTime, out: &mut Vec<Action>) {
        if self.recording.is_some() {
            out.push(Action::Marker { kind, ts });
        }
    }

    fn stop(&mut self, reason: StopReason, ts: NaiveDateTime, out: &mut Vec<Action>) {
        if self.recording.take().is_some() {
            out.push(Action::Stop { reason, ts });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::parse_line;

    fn run(lines: &[&str]) -> Vec<Action> {
        let mut t = Tracker::default();
        lines
            .iter()
            .filter_map(|l| parse_line(l))
            .flat_map(|ev| t.handle(&ev))
            .collect()
    }

    fn summary(actions: &[Action]) -> Vec<String> {
        actions
            .iter()
            .map(|a| match a {
                Action::Start { map, .. } => format!("start {map}"),
                Action::Marker { kind, .. } => kind.label(),
                Action::Stop { reason, .. } => format!("stop {reason:?}"),
            })
            .collect()
    }

    const ALLOC: &str = "[2026.10.21-02.08.28:591][ 97]LogSlcpSos: Display: CustomMatchAllocationNotification: success  { a }";
    const BROWSE_SERVER: &str = "[2026.10.21-02.08.28:596][ 98]LogNet: Browse: 203.0.113.10:7777/Game/Maps/InitialBlankMap";
    const LOAD_GEO: &str = "[2026.10.21-02.08.48:113][503]LogLoad: LoadMap: 203.0.113.10:7777/Game/Maps/MainMaps/Geothermic/StadiumGeothermic_94x64_Night_Main";
    const JOINED: &str = "[2026.10.21-02.08.48:655][505]LogSlcpSos: Display: NotifySessionJoined: custom match successfully notified { a }";
    const KICKOFF: &str = "[2026.10.21-02.08.59:332][893]LogSCGameFlow: Display: GameFlow : GameFlow.States.CheckMissingPlayerToStart, GameFlow.States.Match.Synchro Next";
    const GOAL: &str = "[2026.10.21-02.10.39:808][996]LogSCGameFlow: Display: GameFlow : GameFlow.States.Match, GameFlow.States.Celebration.FreeRun PostGoal";
    const RESTART: &str = "[2026.10.21-02.10.58:000][100]LogSCGameFlow: Display: GameFlow : GameFlow.States.Replay, GameFlow.States.Match.Synchro Next";
    const FULL_TIME: &str = "[2026.10.21-02.16.25:294][508]LogSCGameFlow: Display: GameFlow : GameFlow.States.Match, GameFlow.States.EndMatchWhistle MatchEnded";
    const STATS: &str = "[2026.10.21-02.16.32:301][135]LogSCGameFlow: Display: GameFlow : GameFlow.States.VictoryMoods.Default, GameFlow.States.MatchStats.RematchCountdown Next";
    const BROWSE_MENU: &str = "[2026.10.21-02.16.52:225][889]LogNet: Browse: /Game/Maps/MainMenuMap";
    const LEFT: &str = "[2026.10.21-02.16.52:247][889]LogSlcpSos: Display: NotifySessionLeft: custom match successfully notified { a }";

    #[test]
    fn lobby_match_stats_menu() {
        let actions = run(&[ALLOC, BROWSE_SERVER, LOAD_GEO, JOINED, KICKOFF, GOAL, RESTART, GOAL, RESTART, FULL_TIME, STATS, BROWSE_MENU, LEFT]);
        assert_eq!(
            summary(&actions),
            [
                "start Geothermic_94x64_Night", "Kickoff", "Goal 1", "Restart", "Goal 2", "Restart",
                "Full time", "Stats", "stop LeftStadium",
            ]
        );
    }

    #[test]
    fn rematch_from_stats_screen() {
        // From the real log: Browse to the new server happens while still on
        // the stats screen, and NotifySessionLeft only lands after the next
        // stadium has loaded.
        let actions = run(&[
            LOAD_GEO, JOINED, KICKOFF, FULL_TIME, STATS,
            "[2026.10.21-02.26.49:629][ 40]LogSlcpSos: Display: CustomMatchAllocationNotification: success  { a }",
            "[2026.10.21-02.26.49:637][ 41]LogNet: Browse: 203.0.113.10:7777/Game/Maps/InitialBlankMap",
            "[2026.10.21-02.27.03:024][255]LogLoad: LoadMap: 203.0.113.10:7777/Game/Maps/MainMaps/Coliseum/StadiumColiseum_94x64_Day_Main",
            "[2026.10.21-02.27.03:043][255]LogSlcpSos: Display: NotifySessionLeft: custom match successfully notified { a }",
            "[2026.10.21-02.27.03:547][257]LogSlcpSos: Display: NotifySessionJoined: custom match server joined without active custom match party or rematch data. Assuming reconnec or rematch { a }",
        ]);
        assert_eq!(
            summary(&actions),
            ["start Geothermic_94x64_Night", "Kickoff", "Full time", "Stats", "stop LeftStadium", "start Coliseum_94x64_Day"]
        );
    }

    #[test]
    fn matchmade_game_is_never_recorded() {
        let actions = run(&[
            "[2026.10.21-03.25.11:839][100]LogSlcpSos: Display: Match found { a }",
            "[2026.10.21-03.25.11:900][101]LogNet: Browse: 203.0.113.10:7777/Game/Maps/InitialBlankMap",
            "[2026.10.21-03.25.42:841][102]LogLoad: LoadMap: 203.0.113.10:7777/Game/Maps/MainMaps/Wind/StadiumWind_94x64_Night_Main",
            KICKOFF, GOAL, FULL_TIME, STATS, BROWSE_MENU,
        ]);
        assert!(actions.is_empty(), "{actions:?}");
    }

    #[test]
    fn custom_reconnect_without_allocation() {
        let actions = run(&[
            "[2026.10.21-02.56.26:563][100]LogLoad: LoadMap: 203.0.113.10:7777/Game/Maps/MainMaps/Hydraulic/StadiumHydraulic_94x64_Night_Main",
            "[2026.10.21-02.56.27:052][101]LogSlcpSos: Display: NotifySessionJoined: custom match server joined without active custom match party or rematch data. Assuming reconnec or rematch { a }",
            GOAL, BROWSE_MENU,
        ]);
        assert_eq!(summary(&actions), ["start Hydraulic_94x64_Night", "Goal 1", "stop LeftStadium"]);
    }

    #[test]
    fn early_leave_and_game_exit() {
        let actions = run(&[LOAD_GEO, JOINED, "[2026.10.21-02.09.00:000][1]LogExit: Preparing to exit."]);
        assert_eq!(summary(&actions), ["start Geothermic_94x64_Night", "stop GameExit"]);
    }

    #[test]
    fn markers_outside_a_recording_are_ignored() {
        assert!(run(&[KICKOFF, GOAL, FULL_TIME, JOINED, LEFT]).is_empty());
    }

    #[test]
    fn duplicate_join_does_not_restart() {
        let actions = run(&[LOAD_GEO, JOINED, JOINED, BROWSE_MENU]);
        assert_eq!(summary(&actions), ["start Geothermic_94x64_Night", "stop LeftStadium"]);
    }
}
