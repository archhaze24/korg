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
use crate::pipeline::{Options, Outcome, Pipeline, Steps, update_marks};
use crate::tools;
use crate::ui::Ui;

#[derive(Parser)]
#[command(name = "korg", version, about = "Kirby's music organizer: covers, synced lyrics, FLAC -> Opus, ReplayGain")]
#[command(mut_subcommands(step_help))]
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

// Existing scripts pass the same options to several steps. Keep accepting
// those arguments, but only advertise the ones a step uses.
fn step_help(command: clap::Command) -> clap::Command {
    let name = command.get_name().to_owned();
    if !matches!(name.as_str(), "covers" | "lyrics" | "encode" | "gain" | "check" | "fakes") {
        return command;
    }
    command.mut_args(|arg| {
        let visible = match arg.get_id().as_str() {
            "dest" => matches!(name.as_str(), "encode" | "gain" | "check"),
            "jobs" => matches!(name.as_str(), "encode" | "fakes"),
            "bitrate" | "allow_duration_mismatch" | "opusenc" => name == "encode",
            "lyrics_retry_days" | "lyrics_timeout" => name == "lyrics",
            "rescan_gain" | "rsgain" => name == "gain",
            _ => true,
        };
        arg.hide(!visible)
    })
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
    /// Compare encoded albums with the source for missing tracks, extra files and changed tags or durations
    Check(CheckArgs),
    /// Check FLACs for signs of lossy encoding, upsampling or unused bits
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

    /// Tracks to process in parallel [default: CPU cores minus 2, at least 1]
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

    /// Preview offline without saving changes
    #[arg(short = 'n', long)]
    pub dry_run: bool,

    #[command(flatten)]
    pub tools: ToolArgs,
}

#[derive(Args, Clone)]
pub struct RunArgs {
    /// Permanently replace higher-resolution source FLACs with 16-bit/44.1 kHz copies before import.
    /// Includes previously imported albums. Skips files below either threshold. Back up the source first. Requires FFmpeg.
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

    /// Update tags and MP3 copies. Delete extra tracks, stale .lrc files and Opus files whose
    /// duration changed. Run korg encode afterwards to fill the gaps
    #[arg(long)]
    pub fix: bool,
}

#[derive(Args, Clone)]
pub struct FakesArgs {
    #[command(flatten)]
    pub common: CommonArgs,

    /// Hide reviewed FLACs by audio checksum. Give files or folders relative to the source.
    /// Use --dry-run to preview the marks without saving them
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

fn exit_code(outcome: Outcome) -> ExitCode {
    match outcome {
        Outcome::Clean => ExitCode::SUCCESS,
        Outcome::Errors => ExitCode::FAILURE,
        Outcome::Cancelled => ExitCode::from(130),
    }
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
            update_marks(ui, &args.common.source, &targets, real, &marks, args.common.dry_run).map(exit_code)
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
            pipeline.run(&options(common, steps, fix)).map(exit_code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn step_help_only_lists_relevant_options_but_still_accepts_shared_arguments() {
        let mut cli = Cli::command();
        for (command, visible, hidden) in [
            ("fakes", "--mark-ok", "--bitrate"),
            ("covers", "--dry-run", "--dest"),
            ("check", "--fix", "--jobs"),
            ("gain", "--rescan-gain", "--opusenc"),
            ("lyrics", "--lyrics-timeout", "--rsgain"),
            ("encode", "--bitrate", "--lyrics-retry-days"),
        ] {
            let help = cli.find_subcommand_mut(command).unwrap().render_long_help().to_string();
            assert!(help.contains(visible) && !help.contains(hidden), "{help}");
        }
        assert!(Cli::try_parse_from(["korg", "fakes", "-d", "unused", "--bitrate", "160"]).is_ok());
        assert!(Cli::try_parse_from(["korg", "run", "--skip", "covers,gain", "--cd-quality"]).is_ok());
    }
}
