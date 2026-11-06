use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

const REMATCH_APP_ID: &str = "2138720";
const LOG_IN_PREFIX: &str =
    "pfx/drive_c/users/steamuser/AppData/Local/Runtime/Saved/Logs/Runtime.log";

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Rematch's `Runtime.log`. Found through the Steam libraries when unset.
    pub log_path: Option<PathBuf>,
    pub output_dir: PathBuf,
    pub recorder: String,
    /// gpu-screen-recorder `-w`: `portal` records just the game window (the
    /// portal's picker pops up the first time); a monitor name such as `DP-1` records the screen.
    pub capture: String,
    /// Used when window capture doesn't start, e.g. the picker was dismissed or ignored.
    pub fallback_capture: String,
    pub portal_timeout_secs: u64,
    /// Where the portal's saved window choice (restore token) is kept.
    pub portal_token: PathBuf,
    pub fps: u32,
    pub codec: String,
    pub quality: String,
    pub frame_rate_mode: String,
    /// One `-a` per entry; `default_output` is everything you hear.
    pub audio: Vec<String>,
    pub audio_codec: String,
    pub extra_args: Vec<String>,
    /// Recordings shorter than this are deleted (e.g. leaving in the locker room).
    pub min_duration_secs: u64,
    /// Custom games whose lobby starts with fewer people than this aren't
    /// recorded (10 is a full 5v5; spectators count). 0 records everything.
    pub min_players: usize,
    pub max_duration_secs: u64,
    pub chapters: bool,
    /// Save a PNG of the end-of-match scoreboard, taken from the recording.
    pub scoreboard: bool,
    /// How long after the stats screen opens to take it (it animates in).
    pub scoreboard_delay_ms: u64,
    pub sidecar: bool,
    pub notify: bool,
    pub poll_ms: u64,
    /// Matched against `/proc/*/cmdline` to notice the game going away.
    pub game_process: String,
    /// Written by `rematch-recorder pause`, read by the daemon.
    pub pause_file: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        let videos = dirs::video_dir()
            .or_else(|| dirs::home_dir().map(|h| h.join("Videos")))
            .unwrap_or_else(|| PathBuf::from("Videos"));
        Config {
            log_path: None,
            output_dir: videos.join("Rematch"),
            recorder: "gpu-screen-recorder".into(),
            capture: "portal".into(),
            fallback_capture: "DP-1".into(),
            portal_timeout_secs: 30,
            portal_token: dirs::config_dir()
                .unwrap_or_else(|| PathBuf::from(".config"))
                .join("rematch-recorder/portal-token"),
            fps: 60,
            codec: "av1".into(),
            quality: "very_high".into(),
            frame_rate_mode: "cfr".into(),
            audio: vec!["default_output".into()],
            audio_codec: "opus".into(),
            extra_args: Vec::new(),
            min_duration_secs: 30,
            min_players: 10,
            max_duration_secs: 3600,
            chapters: true,
            scoreboard: true,
            scoreboard_delay_ms: 2000,
            sidecar: true,
            notify: true,
            poll_ms: 250,
            game_process: "RuntimeClient-Win64-Shipping.exe".into(),
            pause_file: dirs::state_dir()
                .unwrap_or_else(|| PathBuf::from(".local/state"))
                .join("rematch-recorder/paused"),
        }
    }
}

impl Config {
    pub fn default_path() -> Option<PathBuf> {
        dirs::config_dir().map(|d| d.join("rematch-recorder/config.toml"))
    }

    /// Loads `path`, or the default location if it exists, or built-in defaults.
    pub fn load(path: Option<&Path>) -> Result<Config> {
        let path = match path {
            Some(p) => p.to_path_buf(),
            None => match Self::default_path() {
                Some(p) if p.exists() => p,
                _ => return Ok(Config::default()),
            },
        };
        let text = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let mut cfg: Config = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        cfg.output_dir = expand_tilde(&cfg.output_dir);
        cfg.log_path = cfg.log_path.as_deref().map(expand_tilde);
        cfg.portal_token = expand_tilde(&cfg.portal_token);
        cfg.pause_file = expand_tilde(&cfg.pause_file);
        Ok(cfg)
    }

    pub fn resolve_log_path(&self) -> Result<PathBuf> {
        if let Some(p) = &self.log_path {
            return Ok(p.clone());
        }
        for lib in steam_libraries() {
            let prefix = lib.join("steamapps/compatdata").join(REMATCH_APP_ID);
            if prefix.is_dir() {
                return Ok(prefix.join(LOG_IN_PREFIX));
            }
        }
        bail!("couldn't find Rematch's Proton prefix in any Steam library; set log_path in the config")
    }
}

fn expand_tilde(p: &Path) -> PathBuf {
    match (p.strip_prefix("~"), dirs::home_dir()) {
        (Ok(rest), Some(home)) => home.join(rest),
        _ => p.to_path_buf(),
    }
}

/// Steam root plus every `"path"` listed in `libraryfolders.vdf`.
fn steam_libraries() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else { return Vec::new() };
    let mut libs = Vec::new();
    for root in [home.join(".local/share/Steam"), home.join(".steam/steam")] {
        if let Ok(vdf) = fs::read_to_string(root.join("steamapps/libraryfolders.vdf")) {
            libs.extend(parse_library_paths(&vdf));
        }
        libs.push(root);
    }
    let mut seen = std::collections::HashSet::new();
    libs.retain(|p| seen.insert(p.clone()));
    libs
}

fn parse_library_paths(vdf: &str) -> Vec<PathBuf> {
    vdf.lines()
        .filter_map(|l| {
            let rest = l.trim().strip_prefix("\"path\"")?;
            let value = rest.trim().strip_prefix('"')?.strip_suffix('"')?;
            Some(PathBuf::from(value.replace("\\\\", "\\")))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_libraryfolders() {
        let vdf = "\"libraryfolders\"\n{\n\t\"0\"\n\t{\n\t\t\"path\"\t\t\"/home/u/.local/share/Steam\"\n\t\t\"label\"\t\t\"\"\n\t}\n\t\"1\"\n\t{\n\t\t\"path\"\t\t\"/mnt/Data/Games/Steam\"\n\t}\n}\n";
        assert_eq!(
            parse_library_paths(vdf),
            [PathBuf::from("/home/u/.local/share/Steam"), PathBuf::from("/mnt/Data/Games/Steam")]
        );
    }

    #[test]
    fn partial_config_keeps_defaults() {
        let cfg: Config = toml::from_str("fps = 120\ncodec = \"hevc\"\n").unwrap();
        assert_eq!(cfg.fps, 120);
        assert_eq!(cfg.codec, "hevc");
        assert_eq!(cfg.capture, "portal");
        assert!(toml::from_str::<Config>("typo_key = 1").is_err());
    }
}
