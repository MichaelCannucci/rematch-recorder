//! Turns raw Rematch (Unreal Engine) log lines into the handful of events the
//! recorder cares about.
//!
//! Lines look like `[2026.10.21-02.08.48:505][503]LogCategory: message`, with
//! UTC timestamps. Everything here is plain substring matching on markers that
//! were verified against real logs; see the README for the evidence.

use chrono::NaiveDateTime;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    /// The client loaded a stadium map. Emitted for every mode, custom or not.
    StadiumLoaded { map: String },
    /// The server session just joined belongs to a custom match. Matchmade
    /// games never log this, which makes it the signal for "record this".
    /// `rematch` is false for the first match of a custom game and true for
    /// every rematch or reconnect after it. `party` is the lobby the players
    /// gathered in (empty if the line doesn't say).
    CustomSessionJoined { rematch: bool, party: String },
    /// Someone is in the custom-match lobby `party`. Spectators are members
    /// too; the log doesn't tell them apart from players.
    LobbyMember { party: String, member: String },
    /// Someone left the custom-match lobby `party`.
    LobbyMemberLeft { party: String, member: String },
    /// The host launched the match from lobby `party`. Players drop out of the
    /// lobby as they load into the server from here on, not because they left.
    LobbyLaunched { party: String },
    /// The client left a custom match session.
    CustomSessionLeft,
    /// The client started travelling to another map or server.
    Travel,
    /// Matchmaking found a (non-custom) match.
    MatchFound,
    Kickoff,
    Goal,
    /// Play resumes after a goal replay.
    Restart,
    FullTime,
    /// The post-match stats screen opened.
    Stats,
    /// The game process is shutting down.
    GameExit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub ts: NaiveDateTime,
    pub kind: EventKind,
}

const GAME_FLOW: &str = "LogSCGameFlow: Display: GameFlow : ";
const LOAD_MAP: &str = "LogLoad: LoadMap: ";
const BROWSE: &str = "LogNet: Browse: ";
const SOS: &str = "LogSlcpSos: Display: ";
const STADIUM_DIR: &str = "/Game/Maps/MainMaps/";

pub fn parse_line(line: &str) -> Option<Event> {
    let line = line
        .trim_start_matches('\u{feff}')
        .trim_end_matches(['\r', '\n']);
    let (ts, body) = split_prefix(line)?;
    let kind = classify(body)?;
    Some(Event { ts, kind })
}

/// Parses the log timestamp and returns it along with the message body.
pub fn split_prefix(line: &str) -> Option<(NaiveDateTime, &str)> {
    let rest = line.strip_prefix('[')?;
    let (ts, rest) = rest.split_once(']')?;
    let (_frame, body) = rest.strip_prefix('[')?.split_once(']')?;
    let ts = NaiveDateTime::parse_from_str(ts, "%Y.%m.%d-%H.%M.%S:%3f").ok()?;
    Some((ts, body))
}

/// Value of the first `name: value` pair in a `{ name: value, … }` message.
fn field<'a>(msg: &'a str, name: &str) -> Option<&'a str> {
    let rest = &msg[msg.find(&format!("{name}: "))? + name.len() + 2..];
    let value = rest.split([',', ' ', '}']).next()?;
    (!value.is_empty()).then_some(value)
}

fn classify(body: &str) -> Option<EventKind> {
    if let Some(transition) = body.strip_prefix(GAME_FLOW) {
        return classify_game_flow(transition);
    }
    if let Some(url) = body.strip_prefix(LOAD_MAP) {
        return stadium_name(url).map(|map| EventKind::StadiumLoaded { map });
    }
    if body.starts_with(BROWSE) {
        return Some(EventKind::Travel);
    }
    if let Some(msg) = body.strip_prefix(SOS) {
        if msg.starts_with("NotifySessionJoined: custom match") {
            return Some(EventKind::CustomSessionJoined {
                rematch: msg.contains("Assuming reconnec"),
                party: field(msg, "partyId").unwrap_or_default().to_owned(),
            });
        }
        if msg.contains("kind: CustomMatch") {
            let lobby = |id| Some((field(msg, "partyId")?.to_owned(), field(msg, id)?.to_owned()));
            if msg.starts_with("RetrievePartyMembersInfo: gathered data for player") {
                return lobby("memberID").map(|(party, member)| EventKind::LobbyMember { party, member });
            }
            if msg.starts_with("OnEosPartyMemberJoined") {
                return lobby("joiningUserId").map(|(party, member)| EventKind::LobbyMember { party, member });
            }
            if msg.starts_with("OnEosPartyMemberExited") {
                return lobby("exitedUserId").map(|(party, member)| EventKind::LobbyMemberLeft { party, member });
            }
            if msg.starts_with("CustomMatchAllocationNotification: success") {
                return field(msg, "partyId").map(|party| EventKind::LobbyLaunched { party: party.to_owned() });
            }
        }
        if msg.starts_with("NotifySessionLeft: custom match") {
            return Some(EventKind::CustomSessionLeft);
        }
        if msg.starts_with("Match found") {
            return Some(EventKind::MatchFound);
        }
        return None;
    }
    if body.starts_with("LogExit: Preparing to exit.") {
        return Some(EventKind::GameExit);
    }
    None
}

/// Game flow lines read `<from>, <to> <trigger>`. State names contain spaces
/// ("Menu Main", "In Match Menu"), so match whole known prefixes instead of
/// splitting on whitespace.
fn classify_game_flow(transition: &str) -> Option<EventKind> {
    let (from, to) = transition.split_once(", ")?;
    let kind = match from {
        "GameFlow.States.CheckMissingPlayerToStart" if to.starts_with("GameFlow.States.Match.Synchro ") => {
            EventKind::Kickoff
        }
        "GameFlow.States.Replay" if to.starts_with("GameFlow.States.Match.Synchro ") => EventKind::Restart,
        _ if to == "GameFlow.States.Celebration.FreeRun PostGoal" => EventKind::Goal,
        _ if to.starts_with("GameFlow.States.EndMatchWhistle ") => EventKind::FullTime,
        _ if to.starts_with("GameFlow.States.MatchStats.RematchCountdown ") => EventKind::Stats,
        _ => return None,
    };
    Some(kind)
}

/// Extracts a readable map name from a LoadMap URL, or `None` for non-stadium
/// maps. Remote URLs carry an encryption token and a JWT in the query string,
/// so everything from `?` onwards is discarded before anything else happens.
fn stadium_name(url: &str) -> Option<String> {
    let path = url.split('?').next()?;
    let (_, rest) = path.split_once(STADIUM_DIR)?;
    let asset = rest.rsplit('/').next()?;
    let name = asset.strip_suffix("_Main").unwrap_or(asset);
    let name = name
        .strip_prefix("Stadium_")
        .or_else(|| name.strip_prefix("Stadium"))
        .filter(|n| !n.is_empty())
        .unwrap_or(name);
    let clean: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .collect();
    (!clean.is_empty()).then_some(clean)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(line: &str) -> Option<EventKind> {
        parse_line(line).map(|e| e.kind)
    }

    #[test]
    fn parses_timestamp_and_strips_bom_and_crlf() {
        let ev = parse_line(
            "\u{feff}[2026.10.21-02.08.48:655][505]LogSlcpSos: Display: NotifySessionJoined: custom match successfully notified { system: customMatch }\r\n",
        )
        .unwrap();
        assert_eq!(ev.kind, EventKind::CustomSessionJoined { rematch: false, party: String::new() });
        assert_eq!(ev.ts.to_string(), "2026-10-21 02:08:48.655");
    }

    #[test]
    fn stadium_map_drops_query_string() {
        let line = "[2026.10.21-02.08.48:113][503]LogLoad: LoadMap: 54.115.182.17:7779/Game/Maps/MainMaps/Geothermic/StadiumGeothermic_94x64_Night_Main?EncryptionToken=01c5e4a4?sos-player-id=STEAM_1?sos-player-jwt=eyJhbGci";
        assert_eq!(
            kind(line),
            Some(EventKind::StadiumLoaded { map: "Geothermic_94x64_Night".into() })
        );
    }

    #[test]
    fn map_name_variants() {
        let name = |p: &str| stadium_name(&format!("1.2.3.4:7777/Game/Maps/MainMaps/{p}?x=y"));
        assert_eq!(name("S2_T5_Stadium_01/Stadium_SuperGoal_94_x64_Day_Main").as_deref(), Some("SuperGoal_94_x64_Day"));
        assert_eq!(name("S2_T5_Stadium_02/S2_T5_Stadium_02").as_deref(), Some("S2_T5_Stadium_02"));
        assert_eq!(stadium_name("/Game/Maps/MainMenuMap"), None);
        assert_eq!(stadium_name("/Game/Maps/Workshops/Workshop_WhackAMole_Main"), None);
    }

    #[test]
    fn session_and_matchmaking_markers() {
        assert_eq!(
            kind("[2026.10.21-02.17.09:498][775]LogSlcpSos: Display: NotifySessionJoined: custom match server joined without active custom match party or rematch data. Assuming reconnec or rematch { a: b }"),
            Some(EventKind::CustomSessionJoined { rematch: true, party: String::new() })
        );
        assert_eq!(
            kind("[2026.10.21-02.17.09:498][775]LogSlcpSos: Display: NotifySessionJoined: custom match successfully notified { currentState: InParty, partyId: ab12, kind: CustomMatch, leaderID: c3 }"),
            Some(EventKind::CustomSessionJoined { rematch: false, party: "ab12".into() })
        );
        assert_eq!(
            kind("[2026.10.21-02.17.09:498][775]LogSlcpSos: Display: RetrievePartyMembersInfo: gathered data for player { currentState: InParty, partyId: ab12, kind: CustomMatch, leaderID: c3, memberID: d4, function: X, firstParty: STEAM }"),
            Some(EventKind::LobbyMember { party: "ab12".into(), member: "d4".into() })
        );
        assert_eq!(
            kind("[2026.10.21-02.17.09:498][775]LogSlcpSos: Display: OnEosPartyMemberExited { partyId: ab12, kind: CustomMatch, exitedUserId: d4, localUserId: e5 }"),
            Some(EventKind::LobbyMemberLeft { party: "ab12".into(), member: "d4".into() })
        );
        assert_eq!(
            kind("[2026.10.21-02.17.09:498][775]LogSlcpSos: Display: RetrievePartyMembersInfo: gathered data for player { partyId: ab12, kind: Squad, memberID: d4 }"),
            None
        );
        assert_eq!(
            kind("[2026.11.07-02.05.59:073][328]LogSlcpSos: Display: CustomMatchAllocationNotification: success  { currentState: InParty, partyId: ab12, kind: CustomMatch, leaderID: c3, state: JoiningGame }"),
            Some(EventKind::LobbyLaunched { party: "ab12".into() })
        );
        // A rematch is allocated from a squad, not a lobby.
        assert_eq!(
            kind("[2026.11.07-02.14.17:923][736]LogSlcpSos: Display: CustomMatchAllocationNotification: success  { currentState: InParty, partyId: ab12, kind: Squad, leaderID: c3 }"),
            None
        );
        assert_eq!(
            kind("[2026.10.21-02.16.52:247][889]LogSlcpSos: Display: NotifySessionLeft: custom match successfully notified { a: b }"),
            Some(EventKind::CustomSessionLeft)
        );
        assert_eq!(
            kind("[2026.10.20-20.19.30:097][519]LogSlcpSos: Display: Match found { system: SOSRedPointAuth }"),
            Some(EventKind::MatchFound)
        );
        assert_eq!(
            kind("[2026.10.21-02.16.52:225][889]LogNet: Browse: /Game/Maps/MainMenuMap"),
            Some(EventKind::Travel)
        );
        assert_eq!(
            kind("[2026.10.21-01.29.17:062][544]LogExit: Preparing to exit."),
            Some(EventKind::GameExit)
        );
        // Net driver shutdowns also log under LogExit but happen on every leave.
        assert_eq!(
            kind("[2026.10.21-02.16.52:237][889]LogExit: Name:GameNetDriver Def:GameNetDriver EOSNetDriver_1 shut down"),
            None
        );
    }

    #[test]
    fn game_flow_markers() {
        let gf = |t: &str| kind(&format!("[2026.10.21-02.10.39:808][996]LogSCGameFlow: Display: GameFlow : {t}"));
        assert_eq!(gf("GameFlow.States.CheckMissingPlayerToStart, GameFlow.States.Match.Synchro Next"), Some(EventKind::Kickoff));
        assert_eq!(gf("GameFlow.States.Match, GameFlow.States.Celebration.FreeRun PostGoal"), Some(EventKind::Goal));
        assert_eq!(gf("GameFlow.States.Replay, GameFlow.States.Match.Synchro Next"), Some(EventKind::Restart));
        assert_eq!(gf("GameFlow.States.Match, GameFlow.States.EndMatchWhistle MatchEnded"), Some(EventKind::FullTime));
        assert_eq!(gf("GameFlow.States.Match.Synchro, GameFlow.States.EndMatchWhistle MatchEnded"), Some(EventKind::FullTime));
        assert_eq!(gf("GameFlow.States.VictoryMoods.Default, GameFlow.States.MatchStats.RematchCountdown Next"), Some(EventKind::Stats));
        // Reconnecting mid-celebration is not a new goal.
        assert_eq!(gf("GameFlow.States.PostClientTravel.GoToMatchState, GameFlow.States.Match.Synchro PostGoal"), None);
        // Labelled "CustomMatch" for every mode, so it is deliberately ignored.
        assert_eq!(gf("GameFlow.States.MatchEnd, GameFlow.States.MatchEnd.Default CustomMatch"), None);
        assert_eq!(gf("GameFlow.States.In Match Menu.Idle, GameFlow.States.In Match Menu.PlayerScore Score"), None);
    }

    #[test]
    fn ignores_noise() {
        assert_eq!(kind("LogPakFile: Initializing PakPlatformFile"), None);
        assert_eq!(kind("[garbage][1]LogNet: Browse: x"), None);
        assert_eq!(kind(""), None);
    }
}
