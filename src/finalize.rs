//! Post-processing once gpu-screen-recorder has closed the file.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::config::Config;
use crate::notify;
use crate::session::{self, Session, format_duration};
use crate::tracker::StopReason;

pub fn finalize(cfg: &Config, session: &Session, video: &Path, duration: Duration, reason: StopReason) {
    if duration < Duration::from_secs(cfg.min_duration_secs) {
        log::info!(
            "discarding {} ({} is under the {}s minimum)",
            video.display(),
            format_duration(duration),
            cfg.min_duration_secs
        );
        if let Err(e) = fs::remove_file(video) {
            log::warn!("removing {}: {e}", video.display());
        }
        return;
    }
    if !video.exists() {
        log::error!("recorder produced no file at {}", video.display());
        notify::send(cfg.notify, "Rematch recording failed", "No video file was written; check the journal.");
        return;
    }

    if cfg.chapters {
        let chapters = session.chapters(duration);
        if chapters.len() > 1
            && let Err(e) = write_chapters(video, &session::ffmetadata(&chapters))
        {
            log::warn!("adding chapters to {}: {e:#}", video.display());
        }
    }
    let mut scoreboard = None;
    if cfg.scoreboard
        && let Some(at) = session.scoreboard_at(duration, Duration::from_millis(cfg.scoreboard_delay_ms))
    {
        let png = scoreboard_path(video);
        match grab_frame(video, at, &png) {
            Ok(()) => scoreboard = png.file_name().map(|n| n.to_string_lossy().into_owned()),
            Err(e) => log::warn!("scoreboard screenshot for {}: {e:#}", video.display()),
        }
    }
    if cfg.sidecar {
        let sidecar = video.with_extension("json");
        let mut car = session.sidecar(duration, reason);
        car.scoreboard = scoreboard;
        let json = serde_json::to_string_pretty(&car).expect("sidecar serializes");
        if let Err(e) = fs::write(&sidecar, json + "\n") {
            log::warn!("writing {}: {e}", sidecar.display());
        }
    }

    let goals = session.goals();
    let summary = format!(
        "{} · {} · {} goal{}",
        session.map,
        format_duration(duration),
        goals,
        if goals == 1 { "" } else { "s" }
    );
    log::info!("saved {} ({summary}, ended: {reason:?})", video.display());
    notify::send(cfg.notify, "Saved custom match", &summary);
}

/// Losslessly remuxes chapters into the video, replacing it only on success.
fn write_chapters(video: &Path, metadata: &str) -> Result<()> {
    let meta_path = sibling(video, "chapters.txt");
    let tmp_path = sibling(video, "tmp.mkv");
    fs::write(&meta_path, metadata).context("writing chapter metadata")?;
    let status = Command::new("ffmpeg")
        .args(["-nostdin", "-y", "-loglevel", "error", "-i"])
        .arg(video)
        .args(["-f", "ffmetadata", "-i"])
        .arg(&meta_path)
        .args(["-map", "0", "-map_metadata", "0", "-map_chapters", "1", "-c", "copy"])
        .arg(&tmp_path)
        .stdin(Stdio::null())
        .status()
        .context("running ffmpeg");
    let _ = fs::remove_file(&meta_path);
    match status {
        Ok(s) if s.success() => fs::rename(&tmp_path, video).context("replacing video"),
        Ok(s) => {
            let _ = fs::remove_file(&tmp_path);
            bail!("ffmpeg exited with {s}")
        }
        Err(e) => Err(e),
    }
}

/// Saves the frame at `at` as a full-resolution PNG.
fn grab_frame(video: &Path, at: Duration, png: &Path) -> Result<()> {
    let status = Command::new("ffmpeg")
        .args(["-nostdin", "-y", "-loglevel", "error", "-ss", &format!("{:.3}", at.as_secs_f64()), "-i"])
        .arg(video)
        .args(["-frames:v", "1", "-update", "1"])
        .arg(png)
        .stdin(Stdio::null())
        .status()
        .context("running ffmpeg")?;
    if !status.success() {
        bail!("ffmpeg exited with {status}");
    }
    if !png.exists() {
        bail!("no frame at {at:?}");
    }
    Ok(())
}

/// `dir/name.mkv` -> `dir/name_scoreboard.png`
fn scoreboard_path(video: &Path) -> PathBuf {
    let stem = video.file_stem().unwrap_or_default().to_string_lossy();
    video.with_file_name(format!("{stem}_scoreboard.png"))
}

/// `dir/name.mkv` -> `dir/name.<suffix>`, hidden so players don't list it.
fn sibling(video: &Path, suffix: &str) -> PathBuf {
    let stem = video.file_stem().unwrap_or_default().to_string_lossy();
    video.with_file_name(format!(".{stem}.{suffix}"))
}
