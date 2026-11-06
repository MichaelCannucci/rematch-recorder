//! The long-running service: tail the log, drive the tracker, run the recorder.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::{Local, Utc};
use log::{debug, error, info, warn};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};

use crate::config::Config;
use crate::events::parse_line;
use crate::finalize::finalize;
use crate::notify;
use crate::pause::{self, Pause};
use crate::recorder::{PORTAL, Recorder};
use crate::session::{Session, format_duration};
use crate::tail::{TailItem, Tailer};
use crate::tracker::{Action, StopReason, Tracker};

const GAME_CHECK_INTERVAL: Duration = Duration::from_secs(5);
const PAUSE_CHECK_INTERVAL: Duration = Duration::from_secs(1);
/// How often to look for the game's window once its process is up.
const PRIME_POLL: Duration = Duration::from_secs(2);
/// Without `hyprctl` to see the window, wait this long after the process starts.
const PRIME_BLIND_DELAY: Duration = Duration::from_secs(30);
/// How long the window picker may sit unanswered before we stop asking.
const PORTAL_HINT: &str = "The screen-share portal returned an error; see the journal. Restarting xdg-desktop-portal usually fixes it.";
const PRIME_TIMEOUT: Duration = Duration::from_secs(120);

pub fn run(cfg: Config) -> Result<()> {
    let log_path = cfg.resolve_log_path()?;
    info!("watching {}", log_path.display());
    info!("saving recordings to {}", cfg.output_dir.display());
    if !on_path(&cfg.recorder) {
        error!("{} not found on PATH; recordings will fail until it is installed", cfg.recorder);
    }
    if cfg.chapters && !on_path("ffmpeg") {
        warn!("ffmpeg not found on PATH; recordings will have no chapters");
    }

    let shutdown = Arc::new(AtomicBool::new(false));
    for sig in [SIGTERM, SIGINT, SIGHUP] {
        signal_hook::flag::register(sig, Arc::clone(&shutdown))?;
    }

    let poll = Duration::from_millis(cfg.poll_ms.max(50));
    let min_duration_secs = cfg.min_duration_secs;
    let mut daemon = Daemon {
        cfg: Arc::new(cfg),
        tailer: Tailer::new(log_path),
        tracker: Tracker::with_min_duration(Duration::from_secs(min_duration_secs)),
        active: None,
        finalizers: Vec::new(),
        read_error: false,
        pause: None,
        last_pause_check: Instant::now(),
        primer: None,
        game_seen_since: None,
        primed: false,
        last_prime_check: Instant::now(),
    };
    daemon.pause = daemon.current_pause();
    if let Some(p) = daemon.pause {
        info!("recording is paused {}", p.describe(Local::now()));
    }
    daemon.catch_up()?;
    while !shutdown.load(Ordering::Relaxed) {
        daemon.tick();
        thread::sleep(poll);
    }
    info!("shutting down");
    daemon.drop_primer();
    daemon.stop_recording(StopReason::Shutdown);
    for handle in daemon.finalizers {
        let _ = handle.join();
    }
    Ok(())
}

struct Daemon {
    cfg: Arc<Config>,
    tailer: Tailer,
    tracker: Tracker,
    active: Option<Active>,
    finalizers: Vec<JoinHandle<()>>,
    read_error: bool,
    pause: Option<Pause>,
    last_pause_check: Instant,
    /// Throwaway recorder that only exists to show the portal's window picker
    /// (and save the choice) before the first match instead of during it.
    primer: Option<Recorder>,
    /// Since when the game process has been running without a break.
    game_seen_since: Option<Instant>,
    /// The picker was already offered during this run of the game.
    primed: bool,
    last_prime_check: Instant,
}

struct Active {
    recorder: Recorder,
    session: Session,
    /// Where the end-of-match scoreboard PNG goes.
    screenshot: PathBuf,
    /// Only watch for the game exiting if we could see it when recording began,
    /// so a renamed executable can't make every recording stop after 5s.
    watch_game: bool,
    last_game_check: Instant,
    /// Window capture hasn't produced a file yet (portal still negotiating).
    awaiting_portal: bool,
}

impl Daemon {
    /// Replays what is already in the log so a restart mid-match picks up recording.
    fn catch_up(&mut self) -> Result<()> {
        let lines = self
            .tailer
            .open_existing()
            .with_context(|| format!("reading {}", self.tailer.path().display()))?;
        for line in &lines {
            if let Some(ev) = parse_line(line) {
                self.tracker.handle(&ev);
            }
        }
        let Some(map) = self.tracker.current_map().map(str::to_owned) else { return Ok(()) };
        if self.pause.is_some() {
            info!("custom match in progress on {map}, but recording is paused");
        } else if self.too_few_players(self.tracker.current_players()) {
            self.skip_small_lobby(&map, self.tracker.current_players());
        } else if game_running(&self.cfg.game_process) {
            info!("custom match already in progress on {map}; recording from now");
            self.start_recording(map, true);
        } else {
            self.tracker.reset();
        }
        Ok(())
    }

    fn tick(&mut self) {
        self.check_pause();
        match self.tailer.poll() {
            Ok(items) => {
                self.read_error = false;
                for item in items {
                    self.handle_item(item);
                }
            }
            Err(e) if !self.read_error => {
                warn!("reading {}: {e}", self.tailer.path().display());
                self.read_error = true;
            }
            Err(_) => {}
        }
        self.check_watchdogs();
        self.check_primer();
        self.finalizers.retain(|h| !h.is_finished());
    }

    fn handle_item(&mut self, item: TailItem) {
        match item {
            TailItem::Rotated => {
                info!("game log was replaced (game restarted)");
                self.stop_recording(StopReason::LogRotated);
                self.tracker = Tracker::with_min_duration(Duration::from_secs(self.cfg.min_duration_secs));
            }
            TailItem::Line(line) => {
                let Some(ev) = parse_line(&line) else { return };
                for action in self.tracker.handle(&ev) {
                    match action {
                        Action::Start { map, .. } if self.pause.is_some() => {
                            info!("recording is paused; skipping custom match on {map}");
                        }
                        Action::Start { map, players, .. } if self.too_few_players(players) => {
                            self.skip_small_lobby(&map, players);
                        }
                        Action::Start { map, .. } => self.start_recording(map, false),
                        Action::Marker { kind, ts } => {
                            if let Some(active) = &mut self.active {
                                debug!("marker: {}", kind.label());
                                active.session.mark(kind, ts);
                            }
                        }
                        Action::Stop { reason, .. } => self.stop_recording(reason),
                    }
                }
            }
        }
    }

    /// Fewer people in the lobby than a full game needs (`None` = unknown, record).
    fn too_few_players(&self, players: Option<usize>) -> bool {
        players.is_some_and(|n| n < self.cfg.min_players)
    }

    fn skip_small_lobby(&self, map: &str, players: Option<usize>) {
        let n = players.unwrap_or(0);
        info!("lobby has {n} of {} players; skipping custom match on {map}", self.cfg.min_players);
        notify::send(
            self.cfg.notify,
            "Skipping custom match",
            &format!("{n} in the lobby, {} needed", self.cfg.min_players),
        );
    }

    fn start_recording(&mut self, map: String, late_start: bool) {
        // Two pickers at once would confuse the portal; the match takes over.
        self.drop_primer();
        self.primed = true;
        self.stop_recording(StopReason::NewMap);
        // Log timestamps are UTC from the same system clock, so "now" lines
        // marker offsets up with the start of the video.
        let game = self.tracker.current_game().unwrap_or(1);
        let session = Session::new(map, game, Utc::now().naive_utc(), late_start);
        let started = session.started_at;
        let name = format!("{}_Game-{}_{}", started.format("%Y-%m-%d_%H-%M-%S"), session.game, session.map);
        let day = started.format("%Y-%m-%d").to_string();
        let path = self.cfg.output_dir.join("videos").join(&day).join(format!("{name}.mkv"));
        let screenshot = self.cfg.output_dir.join("screenshots").join(&day).join(format!("{name}.png"));
        match Recorder::start(&self.cfg, &self.cfg.capture, &path) {
            Ok(recorder) => {
                let watch_game = game_running(&self.cfg.game_process);
                if !watch_game {
                    warn!("{} not found in /proc; crash detection is off for this match", self.cfg.game_process);
                }
                info!("recording custom match on {} -> {}", session.map, path.display());
                notify::send(self.cfg.notify, "Recording custom match", &session.map);
                self.active = Some(Active {
                    recorder,
                    session,
                    screenshot,
                    watch_game,
                    last_game_check: Instant::now(),
                    awaiting_portal: self.cfg.capture == PORTAL,
                });
            }
            Err(e) => {
                error!("{e:#}");
                notify::send(self.cfg.notify, "Rematch recording failed to start", &format!("{e:#}"));
                self.tracker.reset();
            }
        }
    }

    fn stop_recording(&mut self, reason: StopReason) {
        let Some(Active { recorder, session, screenshot, .. }) = self.active.take() else { return };
        let path = recorder.path.clone();
        let duration = recorder.stop();
        info!("stopped recording after {} ({reason:?})", format_duration(duration));
        let cfg = Arc::clone(&self.cfg);
        self.finalizers
            .push(thread::spawn(move || finalize(&cfg, &session, &path, &screenshot, duration, reason)));
    }

    fn check_watchdogs(&mut self) {
        let Some(active) = &mut self.active else { return };
        if active.awaiting_portal {
            if active.recorder.has_output() {
                active.awaiting_portal = false;
            } else if active.recorder.exited().is_some()
                || active.recorder.started.elapsed() >= Duration::from_secs(self.cfg.portal_timeout_secs)
            {
                self.fall_back_to_screen();
                return;
            } else {
                return;
            }
        }
        let reason = if let Some(status) = active.recorder.exited() {
            error!("recorder exited unexpectedly ({status})");
            notify::send(self.cfg.notify, "Rematch recording stopped", "gpu-screen-recorder exited unexpectedly; check the journal.");
            Some(StopReason::RecorderDied)
        } else if active.recorder.started.elapsed() >= Duration::from_secs(self.cfg.max_duration_secs) {
            warn!("hit max_duration_secs ({}s)", self.cfg.max_duration_secs);
            Some(StopReason::MaxDuration)
        } else if active.watch_game && active.last_game_check.elapsed() >= GAME_CHECK_INTERVAL {
            active.last_game_check = Instant::now();
            (!game_running(&self.cfg.game_process)).then(|| {
                warn!("game process is gone (crash?)");
                StopReason::GameNotRunning
            })
        } else {
            None
        };
        if let Some(reason) = reason {
            self.stop_recording(reason);
            self.tracker.reset();
        }
    }

    /// The pause file, cleared (with a notification) once its time is up.
    fn current_pause(&mut self) -> Option<Pause> {
        let p = pause::read(&self.cfg.pause_file)?;
        if !p.expired(Local::now()) {
            return Some(p);
        }
        let _ = pause::clear(&self.cfg.pause_file);
        info!("pause is over; recording again from the next custom match");
        notify::send(self.cfg.notify, "Rematch recording resumed", "Custom matches will be recorded again, starting with the next one.");
        None
    }

    fn check_pause(&mut self) {
        if self.last_pause_check.elapsed() < PAUSE_CHECK_INTERVAL {
            return;
        }
        self.last_pause_check = Instant::now();
        let file_existed = self.cfg.pause_file.exists();
        let current = self.current_pause();
        let now = Local::now();
        match (self.pause, current) {
            (None, Some(p)) => {
                info!("recording paused {}", p.describe(now));
                notify::send(self.cfg.notify, "Rematch recording paused", &format!("Custom matches won't be recorded {}.", p.describe(now)));
                self.pause = current;
                self.stop_recording(StopReason::Paused);
            }
            // Resumed by hand (file removed): record the rest of a match in
            // progress, since a scrim may have started early.
            (Some(_), None) if !file_existed => {
                self.pause = None;
                info!("recording resumed");
                notify::send(self.cfg.notify, "Rematch recording resumed", "Custom matches will be recorded again.");
                if let Some(map) = self.tracker.current_map().map(str::to_owned)
                    && !self.too_few_players(self.tracker.current_players())
                {
                    self.start_recording(map, true);
                }
            }
            // Ran out on its own: wait for the next match rather than record
            // the rest of whatever is being labbed right now.
            (Some(_), None) => self.pause = None,
            (Some(old), Some(new)) if old != new => {
                info!("recording paused {}", new.describe(now));
                self.pause = current;
            }
            _ => {}
        }
    }

    fn drop_primer(&mut self) {
        if let Some(primer) = self.primer.take() {
            let path = primer.path.clone();
            primer.abandon();
            let _ = fs::remove_file(path);
        }
    }

    /// With no saved window choice, shows the portal's picker once the game is
    /// up, so the first match isn't missing its start while someone answers.
    fn check_primer(&mut self) {
        if self.cfg.capture != PORTAL {
            return;
        }
        if let Some(primer) = &mut self.primer {
            if primer.has_output() {
                // Picked: the token is saved, the footage isn't wanted.
                if let Some(primer) = self.primer.take() {
                    let path = primer.path.clone();
                    primer.stop();
                    let _ = fs::remove_file(path);
                }
                info!("game window chosen; custom matches will record it");
            } else if primer.exited().is_some() {
                // Almost always the portal itself failing, not a dismissed dialog.
                warn!("window picker failed to open; will ask again at the next custom match");
                notify::send(self.cfg.notify, "Window picker failed to open", PORTAL_HINT);
                self.drop_primer();
            } else if primer.started.elapsed() >= PRIME_TIMEOUT {
                warn!("no game window was picked; will ask again at the next custom match");
                notify::send(self.cfg.notify, "No game window picked", "Rematch will be asked again at the next custom match.");
                self.drop_primer();
            }
            return;
        }
        if self.last_prime_check.elapsed() < PRIME_POLL {
            return;
        }
        self.last_prime_check = Instant::now();
        if !game_running(&self.cfg.game_process) {
            self.game_seen_since = None;
            self.primed = false;
            return;
        }
        if self.primed || self.active.is_some() || self.cfg.portal_token.exists() {
            return;
        }
        let ready = match game_window_mapped(&self.cfg.game_process) {
            Some(mapped) => mapped,
            None => self.game_seen_since.get_or_insert_with(Instant::now).elapsed() >= PRIME_BLIND_DELAY,
        };
        if !ready {
            return;
        }
        self.primed = true;
        let probe = env::temp_dir().join(format!("rematch-recorder-pick-{}.mkv", std::process::id()));
        match Recorder::start(&self.cfg, PORTAL, &probe) {
            Ok(recorder) => {
                info!("no saved game window; asking which window to record");
                notify::send(self.cfg.notify, "Rematch recorder", "Choose the Rematch window in the share dialog.");
                self.primer = Some(recorder);
            }
            Err(e) => error!("{e:#}"),
        }
    }

    /// Window capture didn't start: the picker was dismissed or is waiting for
    /// someone who is busy playing. Record the screen instead.
    fn fall_back_to_screen(&mut self) {
        let Some(Active { mut recorder, mut session, screenshot, watch_game, .. }) = self.active.take() else { return };
        let path = recorder.path.clone();
        let failed = recorder.exited().is_some();
        recorder.abandon();
        if failed {
            warn!("window capture failed to start; recording {} instead", self.cfg.fallback_capture);
            notify::send(self.cfg.notify, "Recording the whole screen", PORTAL_HINT);
        } else {
            warn!(
                "window capture didn't start within {}s; recording {} instead",
                self.cfg.portal_timeout_secs, self.cfg.fallback_capture
            );
            notify::send(
                self.cfg.notify,
                "Recording the whole screen",
                "No game window was picked in time. The next match will ask again.",
            );
        }
        match Recorder::start(&self.cfg, &self.cfg.fallback_capture, &path) {
            Ok(recorder) => {
                session.start_ts = Utc::now().naive_utc();
                self.active =
                    Some(Active { recorder, session, screenshot, watch_game, last_game_check: Instant::now(), awaiting_portal: false });
            }
            Err(e) => {
                error!("{e:#}");
                self.tracker.reset();
            }
        }
    }
}

/// Whether any process has an argument naming `exe` (Unix or Wine path).
/// Whole-argument matching keeps shells and editors that merely mention the
/// name in a longer command string from counting.
pub fn game_running(exe: &str) -> bool {
    let Ok(entries) = fs::read_dir("/proc") else { return false };
    entries
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit())))
        .any(|e| fs::read(e.path().join("cmdline")).is_ok_and(|cmdline| cmdline_names(&cmdline, exe)))
}

/// Whether the game has a mapped window, per `hyprctl clients`; `None` when
/// that can't be asked (not Hyprland).
fn game_window_mapped(exe: &str) -> Option<bool> {
    let out = Command::new("hyprctl").args(["clients", "-j"]).output().ok().filter(|o| o.status.success())?;
    let clients: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    Some(clients.as_array()?.iter().any(|c| {
        c["mapped"].as_bool().unwrap_or(true)
            && c["pid"]
                .as_u64()
                .and_then(|pid| fs::read(format!("/proc/{pid}/cmdline")).ok())
                .is_some_and(|cmdline| cmdline_names(&cmdline, exe))
    }))
}

fn cmdline_names(cmdline: &[u8], exe: &str) -> bool {
    cmdline
        .split(|&b| b == 0)
        .any(|arg| arg.rsplit(|&b| b == b'/' || b == b'\\').next() == Some(exe.as_bytes()))
}

fn on_path(bin: &str) -> bool {
    if bin.contains('/') {
        return Path::new(bin).is_file();
    }
    env::var_os("PATH").is_some_and(|paths| env::split_paths(&paths).any(|d: PathBuf| d.join(bin).is_file()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_whole_executable_arguments_only() {
        let exe = "RuntimeClient-Win64-Shipping.exe";
        assert!(cmdline_names(b"C:\\Games\\Rematch\\Runtime\\Binaries\\Win64\\RuntimeClient-Win64-Shipping.exe\0-slcpini=steam\0", exe));
        assert!(cmdline_names(b"/mnt/Data/Rematch/RuntimeClient-Win64-Shipping.exe\0", exe));
        assert!(!cmdline_names(b"bash\0-c\0pgrep RuntimeClient-Win64-Shipping.exe\0", exe));
        assert!(!cmdline_names(b"", exe));
    }
}
