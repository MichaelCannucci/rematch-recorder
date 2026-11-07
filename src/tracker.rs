//! Pure state machine deciding when a custom match recording starts and stops.
//! It never touches processes or files, so the daemon and `scan` share it.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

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
    /// `players` is how many people the lobby had when the game started, if
    /// the log said (spectators are counted).
    Start { map: String, game: u32, players: Option<usize>, ts: NaiveDateTime },
    Marker { kind: MarkerKind, ts: NaiveDateTime },
    Stop { reason: StopReason, ts: NaiveDateTime },
}

/// A custom match is 5v5, so two lobbies sharing this many people are the
/// same group playing on. Spectators are extra IDs on top and can't break it.
const SAME_GROUP_PLAYERS: usize = 10;

#[derive(Debug, Default)]
pub struct Tracker {
    /// Stadium loaded but not yet confirmed as a custom match.
    pending_map: Option<String>,
    /// `Some` while a custom match is being recorded.
    recording: Option<Recording>,
    /// Matches joined so far in the current custom game; a fresh (non-rematch)
    /// join starts it over at 1.
    game: u32,
    /// Each custom-match lobby, by party id.
    lobbies: HashMap<String, Lobby>,
    /// Everyone seen in the lobby the current custom game started from.
    last_lobby: HashSet<String>,
    /// Lobby size when the current custom game started; rematches keep it.
    players: Option<usize>,
    /// Matches shorter than this are deleted, so they don't take a game number.
    min_duration: Duration,
}

#[derive(Debug, Default)]
struct Lobby {
    /// Everyone who was ever in it.
    seen: HashSet<String>,
    /// Who is in it now.
    present: HashSet<String>,
    /// How many were in it when the match launched. Players leave the lobby
    /// as they load into the server, so by the time we join it looks short.
    launched: Option<usize>,
}

#[derive(Debug)]
struct Recording {
    players: Option<usize>,
    map: String,
    game: u32,
    start: NaiveDateTime,
    goals: u32,
}

impl Tracker {
    pub fn with_min_duration(min_duration: Duration) -> Self {
        Tracker { min_duration, ..Tracker::default() }
    }

    pub fn handle(&mut self, ev: &Event) -> Vec<Action> {
        let mut out = Vec::new();
        let ts = ev.ts;
        match &ev.kind {
            EventKind::StadiumLoaded { map } => {
                // A map load while recording means we missed the exit; close it out.
                self.stop(StopReason::NewMap, ts, &mut out);
                self.pending_map = Some(map.clone());
            }
            EventKind::LobbyMember { party, member } => {
                let lobby = self.lobbies.entry(party.clone()).or_default();
                lobby.seen.insert(member.clone());
                lobby.present.insert(member.clone());
            }
            EventKind::LobbyMemberLeft { party, member } => {
                if let Some(lobby) = self.lobbies.get_mut(party) {
                    lobby.present.remove(member);
                }
            }
            EventKind::LobbyLaunched { party } => {
                if let Some(lobby) = self.lobbies.get_mut(party) {
                    lobby.launched = Some(lobby.present.len());
                }
            }
            EventKind::CustomSessionJoined { rematch, party } => {
                if self.recording.is_none()
                    && let Some(map) = self.pending_map.take()
                {
                    // A fresh lobby with the same ten players is still the same game.
                    let continues = *rematch || {
                        let lobby = self.lobbies.get(party);
                        let seen = lobby.map(|l| l.seen.clone()).unwrap_or_default();
                        let same = seen.intersection(&self.last_lobby).count() >= SAME_GROUP_PLAYERS;
                        self.last_lobby = seen;
                        // Rematches move to a party the log doesn't list, so
                        // they keep the size the lobby had.
                        self.players = lobby.map(|l| l.launched.unwrap_or(l.present.len())).filter(|&n| n > 0);
                        same
                    };
                    self.game = if continues { self.game + 1 } else { 1 };
                    let game = self.game;
                    let players = self.players;
                    out.push(Action::Start { map: map.clone(), game, players, ts });
                    self.recording = Some(Recording { map, game, players, start: ts, goals: 0 });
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

    /// Lobby size of the match being recorded, if known.
    pub fn current_players(&self) -> Option<usize> {
        self.recording.as_ref().and_then(|r| r.players)
    }

    /// Game number of the match being recorded.
    pub fn current_game(&self) -> Option<u32> {
        self.recording.as_ref().map(|r| r.game)
    }

    /// Forget any in-progress match, e.g. after the daemon stopped the
    /// recording on its own. The game count survives: the custom game goes on.
    pub fn reset(&mut self) {
        self.pending_map = None;
        self.recording = None;
    }

    fn mark(&self, kind: MarkerKind, ts: NaiveDateTime, out: &mut Vec<Action>) {
        if self.recording.is_some() {
            out.push(Action::Marker { kind, ts });
        }
    }

    fn stop(&mut self, reason: StopReason, ts: NaiveDateTime, out: &mut Vec<Action>) {
        if let Some(rec) = self.recording.take() {
            // The video of a too-short match is deleted; give its number back.
            if (ts - rec.start).to_std().unwrap_or_default() < self.min_duration {
                self.game = self.game.saturating_sub(1);
            }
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
                Action::Start { map, game, .. } => format!("start {map} #{game}"),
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
                "start Geothermic_94x64_Night #1", "Kickoff", "Goal 1", "Restart", "Goal 2", "Restart",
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
            ["start Geothermic_94x64_Night #1", "Kickoff", "Full time", "Stats", "stop LeftStadium", "start Coliseum_94x64_Day #2"]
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
        assert_eq!(summary(&actions), ["start Hydraulic_94x64_Night #1", "Goal 1", "stop LeftStadium"]);
    }

    #[test]
    fn game_number_counts_rematches_until_a_fresh_custom_game() {
        const REMATCH: &str = "[2026.10.21-02.27.03:547][257]LogSlcpSos: Display: NotifySessionJoined: custom match server joined without active custom match party or rematch data. Assuming reconnec or rematch { a }";
        let mut t = Tracker::default();
        let mut games = Vec::new();
        for line in [LOAD_GEO, JOINED, BROWSE_MENU, LOAD_GEO, REMATCH, BROWSE_MENU, LOAD_GEO, REMATCH, BROWSE_MENU, LOAD_GEO, JOINED] {
            for action in t.handle(&parse_line(line).unwrap()) {
                if let Action::Start { game, .. } = action {
                    games.push(game);
                }
            }
        }
        assert_eq!(games, [1, 2, 3, 1]);
    }

    #[test]
    fn deleted_short_match_gives_its_number_back() {
        let mut t = Tracker::with_min_duration(Duration::from_secs(30));
        let mut games = Vec::new();
        for line in [
            LOAD_GEO, JOINED, BROWSE_MENU,
            "[2026.10.21-02.30.00:000][1]LogLoad: LoadMap: 203.0.113.10:7777/Game/Maps/MainMaps/Wind/StadiumWind_94x64_Night_Main",
            "[2026.10.21-02.30.00:500][2]LogSlcpSos: Display: NotifySessionJoined: custom match server joined without active custom match party or rematch data. Assuming reconnec or rematch { a }",
            "[2026.10.21-02.30.13:000][3]LogNet: Browse: /Game/Maps/MainMenuMap",
            "[2026.10.21-02.30.20:000][4]LogLoad: LoadMap: 203.0.113.10:7777/Game/Maps/MainMaps/Wind/StadiumWind_94x64_Night_Main",
            "[2026.10.21-02.30.20:500][5]LogSlcpSos: Display: NotifySessionJoined: custom match server joined without active custom match party or rematch data. Assuming reconnec or rematch { a }",
        ] {
            for action in t.handle(&parse_line(line).unwrap()) {
                if let Action::Start { game, .. } = action {
                    games.push(game);
                }
            }
        }
        // The 13s match in the middle is deleted, so the next one reuses its number.
        assert_eq!(games, [1, 2, 2]);
    }

    #[test]
    fn fresh_lobby_with_the_same_ten_players_continues_the_game() {
        let member = |party: &str, n: u32| {
            format!("[2026.10.21-02.00.00:000][1]LogSlcpSos: Display: RetrievePartyMembersInfo: gathered data for player {{ partyId: {party}, kind: CustomMatch, memberID: p{n} }}")
        };
        let join = |party: &str| {
            format!("[2026.10.21-02.00.01:000][2]LogSlcpSos: Display: NotifySessionJoined: custom match successfully notified {{ partyId: {party}, kind: CustomMatch }}")
        };
        let mut t = Tracker::default();
        let mut games = Vec::new();
        // Lobby a: players 0-9 plus a spectator. Lobby b: the same ten and a
        // different spectator. Lobby c: only six of them.
        let lobbies = [("a", (0..11).collect::<Vec<_>>()), ("b", (0..10).chain([20]).collect()), ("c", (0..6).chain(30..40).collect())];
        for (party, members) in lobbies {
            let mut lines: Vec<String> = members.into_iter().map(|n| member(party, n)).collect();
            lines.extend([LOAD_GEO.to_string(), join(party), BROWSE_MENU.to_string()]);
            for line in lines {
                for action in t.handle(&parse_line(&line).unwrap()) {
                    if let Action::Start { game, .. } = action {
                        games.push(game);
                    }
                }
            }
        }
        assert_eq!(games, [1, 2, 1]);
    }

    #[test]
    fn lobby_size_counts_who_is_there_and_rematches_keep_it() {
        let line = |what: &str, party: &str, field: &str, n: u32| {
            format!("[2026.10.21-02.00.00:000][1]LogSlcpSos: Display: {what} {{ partyId: {party}, kind: CustomMatch, {field}: p{n} }}")
        };
        let join = "[2026.10.21-02.00.01:000][2]LogSlcpSos: Display: NotifySessionJoined: custom match successfully notified { partyId: a, kind: CustomMatch }";
        const REMATCH: &str = "[2026.10.21-02.30.00:500][2]LogSlcpSos: Display: NotifySessionJoined: custom match server joined without active custom match party or rematch data. Assuming reconnec or rematch { partyId: z }";
        let mut lines: Vec<String> = (0..8).map(|n| line("RetrievePartyMembersInfo: gathered data for player", "a", "memberID", n)).collect();
        lines.extend((8..12).map(|n| line("OnEosPartyMemberJoined", "a", "joiningUserId", n)));
        lines.extend((0..2).map(|n| line("OnEosPartyMemberExited", "a", "exitedUserId", n)));
        lines.extend([LOAD_GEO.to_string(), join.to_string(), BROWSE_MENU.to_string(), LOAD_GEO.to_string(), REMATCH.to_string()]);
        let mut t = Tracker::default();
        let mut sizes = Vec::new();
        for l in lines {
            for action in t.handle(&parse_line(&l).unwrap()) {
                if let Action::Start { players, .. } = action {
                    sizes.push(players);
                }
            }
        }
        assert_eq!(sizes, [Some(10), Some(10)]);
    }

    #[test]
    fn players_loading_in_ahead_of_us_still_count() {
        // From the real log: ten in the lobby, and three of them had left it
        // for the server by the time our own client joined.
        let line = |what: &str, field: &str, n: u32| {
            format!("[2026.11.07-02.05.00:000][1]LogSlcpSos: Display: {what} {{ partyId: a, kind: CustomMatch, {field}: p{n} }}")
        };
        let mut lines: Vec<String> = (0..10).map(|n| line("RetrievePartyMembersInfo: gathered data for player", "memberID", n)).collect();
        lines.push("[2026.11.07-02.05.59:073][2]LogSlcpSos: Display: CustomMatchAllocationNotification: success  { partyId: a, kind: CustomMatch }".into());
        lines.extend((1..4).map(|n| line("OnEosPartyMemberExited", "exitedUserId", n)));
        lines.extend([
            LOAD_GEO.to_string(),
            "[2026.11.07-02.06.13:311][3]LogSlcpSos: Display: NotifySessionJoined: custom match successfully notified { partyId: a, kind: CustomMatch }".into(),
        ]);
        let mut t = Tracker::default();
        let sizes: Vec<_> = lines
            .iter()
            .flat_map(|l| t.handle(&parse_line(l).unwrap()))
            .filter_map(|a| if let Action::Start { players, .. } = a { Some(players) } else { None })
            .collect();
        assert_eq!(sizes, [Some(10)]);
    }

    #[test]
    fn unknown_lobby_size_is_not_zero() {
        let mut t = Tracker::default();
        let sizes: Vec<_> = [LOAD_GEO, JOINED]
            .iter()
            .flat_map(|l| t.handle(&parse_line(l).unwrap()))
            .filter_map(|a| if let Action::Start { players, .. } = a { Some(players) } else { None })
            .collect();
        assert_eq!(sizes, [None]);
    }

    #[test]
    fn early_leave_and_game_exit() {
        let actions = run(&[LOAD_GEO, JOINED, "[2026.10.21-02.09.00:000][1]LogExit: Preparing to exit."]);
        assert_eq!(summary(&actions), ["start Geothermic_94x64_Night #1", "stop GameExit"]);
    }

    #[test]
    fn markers_outside_a_recording_are_ignored() {
        assert!(run(&[KICKOFF, GOAL, FULL_TIME, JOINED, LEFT]).is_empty());
    }

    #[test]
    fn duplicate_join_does_not_restart() {
        let actions = run(&[LOAD_GEO, JOINED, JOINED, BROWSE_MENU]);
        assert_eq!(summary(&actions), ["start Geothermic_94x64_Night #1", "stop LeftStadium"]);
    }
}
