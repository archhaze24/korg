//! Command line interface.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::encode::DEFAULT_BITRATE;
use crate::gain;
use crate::lyrics::Lrclib;
use crate::pipeline::{Options, Outcome, Pipeline, Steps, mark_fakes};
use crate::tools;
use crate::ui::Ui;

#[derive(Parser)]
#[command(name = "korg", version, about = "Kirby's music organizer: covers, synced lyrics, FLAC -> Opus, ReplayGain")]
pub struct Cli {
    /// Publish v1 JSON progress and accept cancellation in a private job directory
    #[arg(long, value_name = "DIR")]
    pub machine_v1: Option<PathBuf>,
    /// Print every file that is checked, not only changes
    #[arg(short, long, global = true)]
    pub verbose: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Fetch missing synced lyrics for a tagged track or its album
    Fetch(crate::fetch::Fetch),
    /// Run all steps: covers, lyrics, encode, ReplayGain
    Run(RunArgs),
    /// Step 1 only: clean and resize cover.jpg files in the source library
    Covers(CommonArgs),
    /// Step 2 only: download synced .lrc files next to the source tracks
    Lyrics(CommonArgs),
    /// Step 3 only: FLAC -> Opus, copy MP3, then copy covers, .lrc and booklets
    Encode(CommonArgs),
    /// Step 4 only: ReplayGain for both libraries with rsgain
    Gain(CommonArgs),
    /// Compare encoded albums with the source: missing, retagged, re-ripped and extra tracks
    Check(CheckArgs),
    /// Find FLACs made from MP3 or other lossy files, and fake hi-res (upsampled or padded)
    Fakes(FakesArgs),
    /// Undo path shortening left behind by an interrupted ReplayGain run
    RestoreNames,
    /// Check that opusenc and rsgain are installed and configured
    Doctor(ToolArgs),
}

#[derive(Args, Clone)]
pub struct ToolArgs {
    /// Path to opusenc (default: search PATH)
    #[arg(long, env = "KORG_OPUSENC", value_name = "PATH")]
    pub opusenc: Option<PathBuf>,

    /// Path to rsgain (default: search PATH)
    #[arg(long, env = "KORG_RSGAIN", value_name = "PATH")]
    pub rsgain: Option<PathBuf>,
}

#[derive(Args, Clone)]
pub struct CommonArgs {
    /// FLAC/MP3 library tagged with MusicBrainz Picard
    #[arg(short, long, env = "KORG_SOURCE", default_value = "toencode", value_name = "DIR")]
    pub source: PathBuf,

    /// Output library for Opus files
    #[arg(short, long, env = "KORG_DEST", default_value = "encoded", value_name = "DIR")]
    pub dest: PathBuf,

    /// Parallel jobs: encodes per album, tracks analyzed by `fakes` [default: CPU cores - 2]
    #[arg(short, long, value_name = "N")]
    pub jobs: Option<usize>,

    /// Opus bitrate in kbit/s (VBR). Albums already in the destination are not re-encoded
    #[arg(long, default_value_t = DEFAULT_BITRATE, value_name = "KBPS", value_parser = clap::value_parser!(u32).range(6..=256))]
    pub bitrate: u32,

    /// Keep an Opus file whose duration differs from the FLAC by more than 0.1 s (warn instead of fail)
    #[arg(long)]
    pub allow_duration_mismatch: bool,

    /// Recompute ReplayGain for every album, not only for albums without gain tags
    #[arg(long)]
    pub rescan_gain: bool,

    /// Look up a track LRCLIB had no synced lyrics for again after this many days (0: every run)
    #[arg(long, default_value_t = 7, value_name = "DAYS")]
    pub lyrics_retry_days: u64,

    /// Give up on an LRCLIB request after this many seconds
    #[arg(long, default_value_t = 8, value_name = "SECS")]
    pub lyrics_timeout: u64,

    /// Show what would happen without changing anything
    #[arg(short = 'n', long)]
    pub dry_run: bool,

    #[command(flatten)]
    pub tools: ToolArgs,
}

#[derive(Args, Clone)]
pub struct RunArgs {
    /// Permanently replace higher-resolution source FLACs with 16-bit/44.1 kHz copies before import.
    /// Includes previously imported albums. Skips files below either threshold. Back up Source first. Requires ffmpeg.
    #[arg(long)]
    pub cd_quality: bool,

    #[command(flatten)]
    pub common: CommonArgs,

    /// Steps to leave out (comma separated). Covers, lyrics and booklets are still copied when `encode` is skipped
    #[arg(long, value_enum, value_delimiter = ',', value_name = "STEP")]
    pub skip: Vec<Step>,
}

#[derive(Args, Clone)]
pub struct CheckArgs {
    #[command(flatten)]
    pub common: CommonArgs,

    /// Update the destination: copy new tags, delete tracks without a source, and mark albums
    /// with missing or re-ripped tracks so the next run encodes just those
    #[arg(long)]
    pub fix: bool,
}

#[derive(Args, Clone)]
pub struct FakesArgs {
    #[command(flatten)]
    pub common: CommonArgs,

    /// Mark the tracks of these albums or files as real after checking them, so they are no longer
    /// reported (paths relative to the source). Nothing is analyzed in this run
    #[arg(long, value_name = "PATH", num_args = 1.., conflicts_with = "unmark")]
    pub mark_ok: Vec<PathBuf>,

    /// Remove the --mark-ok mark from these albums or files
    #[arg(long, value_name = "PATH", num_args = 1..)]
    pub unmark: Vec<PathBuf>,
}

#[derive(ValueEnum, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Step {
    Covers,
    Lyrics,
    Encode,
    Gain,
}

fn default_jobs() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(2).max(1))
}

fn options(common: CommonArgs, steps: Steps, fix: bool) -> Options {
    Options {
        fix,
        source: common.source,
        dest: common.dest,
        steps,
        jobs: common.jobs.unwrap_or_else(default_jobs),
        allow_duration_mismatch: common.allow_duration_mismatch,
        rescan_gain: common.rescan_gain,
        lyrics_retry_days: common.lyrics_retry_days,
        bitrate: common.bitrate,
        dry_run: common.dry_run,
        opusenc: common.tools.opusenc,
        rsgain: common.tools.rsgain,
    }
}

fn steps_for(command: &Command) -> Option<Steps> {
    let only = |f: fn(&mut Steps)| {
        let mut steps = Steps::none();
        f(&mut steps);
        Some(steps)
    };
    match command {
        Command::Run(args) => {
            let mut steps = Steps::all();
            steps.cd_quality = args.cd_quality;
            for step in &args.skip {
                match step {
                    Step::Covers => steps.covers = false,
                    Step::Lyrics => steps.lyrics = false,
                    Step::Encode => steps.encode = false,
                    Step::Gain => steps.gain = false,
                }
            }
            Some(steps)
        }
        Command::Covers(_) => only(|s| s.covers = true),
        Command::Lyrics(_) => only(|s| s.lyrics = true),
        Command::Encode(_) => only(|s| {
            s.encode = true;
            s.assets = true;
        }),
        Command::Gain(_) => only(|s| s.gain = true),
        Command::Check(_) => only(|s| s.check = true),
        Command::Fakes(_) => only(|s| s.fakes = true),
        Command::RestoreNames | Command::Doctor(_) | Command::Fetch(_) => None,
    }
}

pub fn execute(cli: Cli) -> Result<ExitCode> {
    let ui = Ui::with_job(cli.verbose, cli.machine_v1.as_deref())?;
    let result = execute_command(&ui, cli.command);
    ui.finish(&result)?;
    result
}

fn execute_command(ui: &Ui, command: Command) -> Result<ExitCode> {
    match command {
        Command::Fetch(args) => crate::fetch::run(args, ui, &Lrclib::new(crate::lyrics::DEFAULT_TIMEOUT)),
        Command::RestoreNames => {
            let journal = gain::journal_path();
            let Some(_lock) = gain::lock_journal(&journal)? else {
                anyhow::bail!(
                    "A korg run is still in its ReplayGain step and restores the names itself when it ends: nothing to do"
                );
            };
            if journal.exists() {
                gain::restore_names(&journal)?;
                ui.ok("Original names restored.");
            } else {
                ui.info("No pending renames.");
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Doctor(tools) => {
            let ready = tools::doctor(ui, tools.opusenc.as_deref(), tools.rsgain.as_deref());
            ui.event("result", if ready { "Tools and preset ready" } else { "Check tools and preset" });
            Ok(if ready { ExitCode::SUCCESS } else { ExitCode::FAILURE })
        }
        Command::Fakes(args) if !(args.mark_ok.is_empty() && args.unmark.is_empty()) => {
            let real = !args.mark_ok.is_empty();
            let targets = if real { args.mark_ok } else { args.unmark };
            let marks = gain::journal_path().with_file_name("fakes-ok.json");
            mark_fakes(ui, &args.common.source, &targets, real, &marks)?;
            Ok(ExitCode::SUCCESS)
        }
        command => {
            let steps = steps_for(&command).expect("pipeline command");
            let (common, fix) = match command {
                Command::Run(args) => (args.common, false),
                Command::Check(args) => (args.common, args.fix),
                Command::Fakes(args) => (args.common, false),
                Command::Covers(c) | Command::Lyrics(c) | Command::Encode(c) | Command::Gain(c) => (c, false),
                Command::RestoreNames | Command::Doctor(_) | Command::Fetch(_) => unreachable!(),
            };
            let cancel = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&cancel);
            // Only raise a flag: the pipeline restores renamed folders before exiting.
            ctrlc::set_handler(move || flag.store(true, Ordering::SeqCst))?;
            let api = Lrclib::new(Duration::from_secs(common.lyrics_timeout.max(1)));
            let pipeline = Pipeline::new(ui, &cancel, &api, gain::journal_path());
            let outcome = pipeline.run(&options(common, steps, fix))?;
            Ok(match outcome {
                Outcome::Clean => ExitCode::SUCCESS,
                Outcome::Errors => ExitCode::FAILURE,
                Outcome::Cancelled => ExitCode::from(130),
            })
        }
    }
}
