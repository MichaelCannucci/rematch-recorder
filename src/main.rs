mod config;
mod daemon;
mod events;
mod finalize;
mod notify;
mod pause;
mod recorder;
mod scan;
mod session;
mod tail;
mod tracker;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::config::Config;

/// Automatically records Rematch custom matches (scrims, tournaments) by
/// watching the game's log. Ranked and quick-play games are ignored.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Config file [default: ~/.config/rematch-recorder/config.toml]
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Watch the game log and record custom matches (the default).
    Run,
    /// Replay log files and list the custom matches that would be recorded.
    Scan {
        /// Also print each match's chapters.
        #[arg(long)]
        chapters: bool,
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Stop recording custom matches for a while, e.g. while labbing.
    Pause {
        /// How long, e.g. 2h, 90m or 1h30m. Omit to pause until `resume`.
        duration: Option<String>,
    },
    /// Record custom matches again (right away if one is in progress).
    Resume,
    /// Show whether recording is paused.
    Status,
    /// Choose the game window to record (once; Rematch must be running).
    PickWindow,
    /// Print the effective configuration.
    Config,
}

fn main() -> Result<()> {
    let mut logger = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"));
    if std::env::var_os("JOURNAL_STREAM").is_some() {
        // journald already timestamps every line.
        logger.format_timestamp(None);
    }
    logger.init();

    let cli = Cli::parse();
    let cfg = Config::load(cli.config.as_deref())?;
    match cli.command.unwrap_or(Cmd::Run) {
        Cmd::Run => daemon::run(cfg),
        Cmd::Scan { chapters, files } => scan::run(&cfg, &files, chapters),
        Cmd::Pause { duration } => pause::pause_cmd(&cfg, duration.as_deref()),
        Cmd::Resume => pause::resume_cmd(&cfg),
        Cmd::Status => pause::status_cmd(&cfg),
        Cmd::PickWindow => recorder::pick_window(&cfg),
        Cmd::Config => {
            print!("{}", toml::to_string_pretty(&cfg)?);
            match cfg.resolve_log_path() {
                Ok(p) => println!("# resolved log_path: {}", p.display()),
                Err(e) => println!("# log_path: {e}"),
            }
            Ok(())
        }
    }
}
