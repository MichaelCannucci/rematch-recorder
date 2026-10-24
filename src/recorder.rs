//! Runs gpu-screen-recorder as a child process for the duration of a match.

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

use crate::config::Config;

const STOP_TIMEOUT: Duration = Duration::from_secs(15);

pub struct Recorder {
    child: Child,
    pub path: PathBuf,
    pub started: Instant,
}

pub const PORTAL: &str = "portal";

pub fn command(cfg: &Config, capture: &str, output: &Path) -> Command {
    let mut cmd = Command::new(&cfg.recorder);
    cmd.args(["-w", capture]);
    if capture == PORTAL {
        // Reuse the window picked earlier instead of prompting every match.
        cmd.args(["-restore-portal-session", "yes", "-portal-session-token-filepath"])
            .arg(&cfg.portal_token);
    }
    cmd.args(["-f", &cfg.fps.to_string()])
        .args(["-k", &cfg.codec])
        .args(["-q", &cfg.quality])
        .args(["-fm", &cfg.frame_rate_mode])
        .args(["-ac", &cfg.audio_codec])
        .args(["-c", "mkv"])
        .args(["-cursor", "no"])
        .args(["-v", "no"]);
    for source in &cfg.audio {
        cmd.args(["-a", source]);
    }
    cmd.args(&cfg.extra_args).arg("-o").arg(output);
    cmd
}

impl Recorder {
    pub fn start(cfg: &Config, capture: &str, output: &Path) -> Result<Recorder> {
        for dir in [output.parent(), cfg.portal_token.parent()].into_iter().flatten() {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let child = command(cfg, capture, output)
            .stdin(Stdio::null())
            // Own process group: a Ctrl+C in the terminal reaches only the
            // daemon, which then stops the recorder cleanly exactly once.
            .process_group(0)
            .spawn()
            .with_context(|| format!("starting {}", cfg.recorder))?;
        Ok(Recorder { child, path: output.to_path_buf(), started: Instant::now() })
    }

    /// Window capture writes nothing until the portal hands over the window.
    pub fn has_output(&self) -> bool {
        self.path.exists()
    }

    /// Gives up on a recorder that never started (e.g. stuck on the portal's
    /// window picker); there is no file worth finalizing.
    pub fn abandon(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_file(&self.path);
    }

    /// `Some(status)` if the recorder already exited on its own.
    pub fn exited(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    /// Asks the recorder to finish the file (SIGINT), killing it if it hangs.
    /// Returns how long it recorded.
    pub fn stop(mut self) -> Duration {
        let elapsed = self.started.elapsed();
        if self.exited().is_some() {
            return elapsed;
        }
        let pid = Pid::from_raw(self.child.id() as i32);
        if let Err(e) = kill(pid, Signal::SIGINT) {
            log::warn!("signalling recorder: {e}");
        }
        let deadline = Instant::now() + STOP_TIMEOUT;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        log::warn!("recorder exited with {status}");
                    }
                    break;
                }
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(100)),
                _ => {
                    log::error!("recorder didn't stop within {STOP_TIMEOUT:?}; killing it");
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break;
                }
            }
        }
        elapsed
    }
}

/// One-time setup for window capture: lets the user choose the game window in
/// the portal's picker and saves that choice, so matches never prompt.
pub fn pick_window(cfg: &Config) -> Result<()> {
    if !crate::daemon::game_running(&cfg.game_process) {
        bail!("start Rematch first so its window can be picked");
    }
    // A saved choice would be restored silently, so drop it to get the picker.
    let _ = fs::remove_file(&cfg.portal_token);
    let probe = std::env::temp_dir().join(format!("rematch-recorder-pick-{}.mkv", std::process::id()));
    println!("Choose the Rematch window (not a monitor) in the screen-share dialog...");
    let mut rec = Recorder::start(cfg, PORTAL, &probe)?;
    let deadline = Instant::now() + Duration::from_secs(120);
    while !rec.has_output() && rec.exited().is_none() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(200));
    }
    if !rec.has_output() {
        rec.abandon();
        bail!("no window was picked");
    }
    rec.stop();
    let _ = fs::remove_file(&probe);
    if !cfg.portal_token.exists() {
        bail!("the portal didn't hand out a restore token; is allow_token_by_default set in xdph.conf?");
    }
    println!("Saved to {}. Recordings will capture that window from now on.", cfg.portal_token.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_expected_command() {
        let cfg = Config { extra_args: vec!["-bm".into(), "qp".into()], ..Config::default() };
        let args = |capture| {
            let cmd = command(&cfg, capture, Path::new("/tmp/x.mkv"));
            assert_eq!(cmd.get_program(), "gpu-screen-recorder");
            cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>().join(" ")
        };
        assert_eq!(
            args("DP-1"),
            "-w DP-1 -f 60 -k av1 -q very_high -fm cfr -ac opus -c mkv -cursor no -v no -a default_output -bm qp -o /tmp/x.mkv"
        );
        let portal = args(PORTAL);
        assert!(portal.starts_with("-w portal -restore-portal-session yes -portal-session-token-filepath /"));
        assert!(portal.contains("rematch-recorder/portal-token -f 60"));
    }
}
