use std::process::{Command, Stdio};
use std::thread;

/// Best-effort desktop notification. Runs on its own thread because
/// notify-send can block for a long time when no notification daemon answers.
pub fn send(enabled: bool, summary: &str, body: &str) {
    if !enabled {
        return;
    }
    let mut cmd = Command::new("notify-send");
    cmd.args(["--app-name=Rematch Recorder", "--icon=media-record", summary, body])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    thread::spawn(move || {
        if let Err(e) = cmd.status() {
            log::debug!("notify-send: {e}");
        }
    });
}
