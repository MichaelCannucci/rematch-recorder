//! The long-running service: tail the log, drive the tracker, run the recorder.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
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
    let mut daemon = Daemon {
        cfg: Arc::new(cfg),
        tailer: Tailer::new(log_path),
        tracker: Tracker::default(),
        active: None,
        finalizers: Vec::new(),
        read_error: false,
        pause: None,
        last_pause_check: Instant::now(),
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
}

struct Active {
    recorder: Recorder,
    session: Session,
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
        self.finalizers.retain(|h| !h.is_finished());
    }

    fn handle_item(&mut self, item: TailItem) {
        match item {
            TailItem::Rotated => {
                info!("game log was replaced (game restarted)");
                self.stop_recording(StopReason::LogRotated);
                self.tracker.reset();
            }
            TailItem::Line(line) => {
                let Some(ev) = parse_line(&line) else { return };
                for action in self.tracker.handle(&ev) {
                    match action {
                        Action::Start { map, .. } if self.pause.is_some() => {
                            info!("recording is paused; skipping custom match on {map}");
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

    fn start_recording(&mut self, map: String, late_start: bool) {
        self.stop_recording(StopReason::NewMap);
        // Log timestamps are UTC from the same system clock, so "now" lines
        // marker offsets up with the start of the video.
        let session = Session::new(map, Utc::now().naive_utc(), late_start);
        let started = session.started_at;
        let name = format!("{}_{}", started.format("%Y-%m-%d_%H-%M-%S"), session.map);
        let path = self.cfg.output_dir.join(&name).join(format!("{name}.mkv"));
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
        let Some(Active { recorder, session, .. }) = self.active.take() else { return };
        let path = recorder.path.clone();
        let duration = recorder.stop();
        info!("stopped recording after {} ({reason:?})", format_duration(duration));
        let cfg = Arc::clone(&self.cfg);
        self.finalizers
            .push(thread::spawn(move || finalize(&cfg, &session, &path, duration, reason)));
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
                if let Some(map) = self.tracker.current_map().map(str::to_owned) {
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

    /// Window capture didn't start: no saved window choice, or the picker is
    /// waiting for someone who is busy playing. Record the screen instead.
    fn fall_back_to_screen(&mut self) {
        let Some(Active { recorder, mut session, watch_game, .. }) = self.active.take() else { return };
        let path = recorder.path.clone();
        recorder.abandon();
        warn!(
            "window capture didn't start within {}s; recording {} instead (run `rematch-recorder pick-window` to choose the game window again)",
            self.cfg.portal_timeout_secs, self.cfg.fallback_capture
        );
        notify::send(
            self.cfg.notify,
            "Recording the whole screen",
            "Window capture didn't start. Run `rematch-recorder pick-window` to pick the game window again.",
        );
        match Recorder::start(&self.cfg, &self.cfg.fallback_capture, &path) {
            Ok(recorder) => {
                session.start_ts = Utc::now().naive_utc();
                self.active =
                    Some(Active { recorder, session, watch_game, last_game_check: Instant::now(), awaiting_portal: false });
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
