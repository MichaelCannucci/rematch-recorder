# rematch-recorder

Automatically records every **custom match** you play in Rematch (scrims and tournaments) so you can review them later. Ranked and quick-play games are ignored.

It's a small daemon that tails the game's Unreal Engine log. When a custom match begins, it starts [gpu-screen-recorder](https://git.dec05eba.com/gpu-screen-recorder/about/), and it stops when you leave the stadium. Each recording gets chapters (kickoff, every goal, restart, full time, stats), a PNG of the end-of-match scoreboard, and a JSON summary next to it. Nothing touches the game process, so EasyAntiCheat isn't involved.

```
~/Videos/Rematch/
  videos/2026-10-21/2026-10-21_22-08-48_Game-1_Geothermic_94x64_Night.mkv    chapters: Pre-match, Kickoff, Goal 1, Restart, …, Full time, Stats
  screenshots/2026-10-21/2026-10-21_22-08-48_Game-1_Geothermic_94x64_Night.png   Match Stats screen, full resolution
```

`Game-N` counts the matches of one custom game: the first is `Game-1`, and every rematch or reconnect after it adds one. Creating a new custom game starts over at 1, unless the new lobby shares at least 10 members with the previous one (a 5v5 group re-creating its lobby), in which case the count carries on. Matches deleted for being under `min_duration_secs` give their number back. The JSON summary (`{map, game, started_at, duration_secs, completed, goals, markers[…], scoreboard}`) is optional (`sidecar = true`) and lands next to the video.

## Setup

```sh
sudo pacman -S gpu-screen-recorder         # also gives gsr-kms-server the capability it needs for monitor capture
cargo install --path .
mkdir -p ~/.config/systemd/user
cp contrib/rematch-recorder.service ~/.config/systemd/user/
systemctl --user enable --now rematch-recorder
journalctl --user -u rematch-recorder -f    # watch it work
```

### Window capture (Hyprland)

Recordings capture only the game window through the screen-share portal. Your bar, notifications, other windows and workspace switches don't show up. With no saved choice, the portal's share dialog pops up as soon as Rematch's window appears (checked every 2 seconds through `hyprctl`; or at the first custom match if that was missed); choose the Rematch window and the choice is saved as a restore token in `~/.config/rematch-recorder/portal-token`. The portal matches it by window class, so later matches (and game restarts) record without prompting. It needs `allow_token_by_default = true` under `screencopy` in `~/.config/hypr/xdph.conf`.

For a game on a hidden workspace to keep recording at full frame rate, Hyprland needs two settings, and both are required (measured with the game hidden behind an idle workspace):

| Setting | Why |
|---|---|
| `render_unfocused = true` window rule for games, plus `misc.render_unfocused_fps = 60` | Hyprland otherwise holds back a hidden window's new frames, so the game stops updating. |
| `debug.vfr = false` | Window capture copies frames only when the monitor redraws. With `vfr` on, an idle visible workspace means 9–39 fps instead of 60. |

If window capture hasn't started within `portal_timeout_secs` (for example the dialog was dismissed or ignored), the recorder switches to `fallback_capture` (the whole monitor) and sends a notification. The next match asks again.

To install a new build: `cargo install --path . && systemctl --user restart rematch-recorder`.

## Commands

| | |
|---|---|
| `rematch-recorder run` | The daemon (what the service runs). |
| `rematch-recorder scan [--chapters] <logs…>` | Replays old logs and lists the custom matches that would have been recorded. Good for checking detection after a game patch. |
| `rematch-recorder pause [2h\|90m\|1h30m]` | Stops recording custom matches for a while (no duration means until `resume`), e.g. while labbing. A match being recorded is stopped and kept. When the time runs out, recording picks up at the **next** match, so you don't get half a lab session. |
| `rematch-recorder resume` | Ends a pause early. A custom match already in progress is recorded from that point. |
| `rematch-recorder status` | Shows whether recording is paused and for how long. |
| `rematch-recorder config` | Prints the effective config and the log path it resolved. |

## Configuration

Optional: `~/.config/rematch-recorder/config.toml`. Every key has a default, and unknown keys are rejected.

```toml
# log_path = "…/Runtime.log"        # auto-discovered via Steam's libraryfolders.vdf
output_dir = "~/Videos/Rematch"
capture = "portal"                   # just the game window; or a monitor, e.g. "DP-1"
fallback_capture = "DP-1"            # gpu-screen-recorder --list-capture-options
portal_timeout_secs = 30
fps = 60
codec = "av1"                        # hevc / h264 if AV1 shows edge artifacts
quality = "very_high"
frame_rate_mode = "cfr"
audio = ["default_output"]           # add "default_input" for your mic as a 2nd track
audio_codec = "opus"
extra_args = []                      # passed straight to gpu-screen-recorder
min_duration_secs = 30               # shorter recordings are deleted
min_players = 10                     # skip custom games whose lobby launches with fewer people (0 = record all)
max_duration_secs = 3600
chapters = true                      # needs ffmpeg (lossless remux)
scoreboard = true                    # PNG of the Match Stats screen, cut from the recording
scoreboard_delay_ms = 2000           # after the stats screen opens (it animates in for ~1s)
sidecar = true
notify = true                        # notify-send on start/save
```

## How detection works

Log: `<steam library>/steamapps/compatdata/2138720/pfx/drive_c/users/steamuser/AppData/Local/Runtime/Saved/Logs/Runtime.log`. The game rotates it to `Runtime-backup-*.log` on every launch, and the tailer follows the rotation.

I checked these markers against 68 real stadium loads (31 custom, 37 matchmade):

| Log line | Meaning |
|---|---|
| `LogLoad: LoadMap: <server>/Game/Maps/MainMaps/<Area>/<Map>?…` | A stadium loaded (any mode). Only the map name is kept; the query string holds a JWT and an encryption token. |
| `LogSlcpSos: Display: NotifySessionJoined: custom match …` | **Start recording.** Logged about 0.4 s after the load for every custom match, including rematches and reconnects. A rematch or reconnect says "Assuming reconnec or rematch" in the same line, and a new custom game doesn't, which is how the game number is counted. Never logged for matchmade games. |
| `CustomMatchAllocationNotification: success { … kind: CustomMatch }` | The host launched the match. The lobby is counted here for `min_players`, since players drop out of the lobby party one by one as they load into the server, and counting at `NotifySessionJoined` misses whoever loaded faster than you. |
| `LogNet: Browse: …` | **Stop.** The client is leaving the stadium, either for the menu or for the next rematch server. |
| `NotifySessionLeft: custom match`, `Match found`, `LogExit: Preparing to exit.` | Also stop. |
| `LogSCGameFlow: Display: GameFlow : …` | Chapter markers (kickoff, `PostGoal`, replay→`Match.Synchro`, `EndMatchWhistle`, `MatchStats.RematchCountdown`). |

Signals that look useful but aren't: `GameFlow.States.MatchEnd.Default CustomMatch` is logged at the end of *every* match, including ranked. The party's `kind: CustomMatch` turns into `Squad` after a rematch.

The scoreboard screenshot is a frame from the recording, taken 2 s after `MatchStats.RematchCountdown`, or 0.5 s before the end if you click "Back home" sooner. Pulling it from the video means it can't miss an early exit the way a live timer could. Matches that never reach the stats screen get no screenshot.

The daemon also stops a recording if the game process disappears (crash), if the log is replaced (game restarted), or at `max_duration_secs`. If it starts while a custom match is already under way, it begins recording immediately and the sidecar gets `"late_start": true`.
