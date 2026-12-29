//! Terminal output: step headers, status lines and progress bars.
//!
//! Everything goes to stderr. Colors follow `NO_COLOR` and TTY detection (via `console`),
//! and without a TTY progress bars are hidden while status lines still print.

use std::io::Write;
use std::time::Duration;

use console::{Emoji, Term, style};
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};

pub struct Ui {
    pub(crate) job: Option<crate::machine::Job>,
    multi: MultiProgress,
    tty: bool,
    verbose: bool,
}

impl Ui {
    pub fn new(verbose: bool) -> Self {
        let tty = Term::stderr().is_term();
        let multi = MultiProgress::with_draw_target(ProgressDrawTarget::stderr_with_hz(15));
        Self { multi, tty, verbose, job: None }
    }

    pub(crate) fn with_job(verbose: bool, dir: Option<&std::path::Path>) -> anyhow::Result<Self> {
        let mut ui = Self::new(verbose);
        ui.job = dir.map(crate::machine::Job::start).transpose()?;
        Ok(ui)
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.job.as_ref().is_some_and(crate::machine::Job::cancelled)
    }

    pub(crate) fn event(&self, kind: &str, message: impl AsRef<str>) {
        if let Some(job) = &self.job {
            job.event(kind, message.as_ref());
        }
    }

    pub(crate) fn finish(&self, result: &anyhow::Result<std::process::ExitCode>) -> anyhow::Result<()> {
        if let Some(job) = &self.job {
            job.finish(result)?;
        }
        Ok(())
    }

    pub fn verbose(&self) -> bool {
        self.verbose
    }

    fn emit(&self, line: String) {
        if self.tty {
            let _ = self.multi.println(line);
        } else {
            // A closed log pipe must not interrupt restoration of album names.
            let _ = writeln!(std::io::stderr().lock(), "{line}");
        }
    }

    pub fn step(&self, number: usize, total: usize, title: &str) {
        self.event("stage", format!("{number}/{total} {title}"));
        self.emit(format!("\n{} {}", style(format!("[{number}/{total}]")).cyan().bold(), style(title).bold()));
    }

    pub fn ok(&self, message: impl AsRef<str>) {
        self.event("result", &message);
        self.emit(format!("  {} {}", style(Emoji("✔", "+")).green(), message.as_ref()));
    }

    pub fn warn(&self, message: impl AsRef<str>) {
        self.event("warning", &message);
        self.emit(format!("  {} {}", style(Emoji("▲", "!")).yellow(), message.as_ref()));
    }

    /// A finding about one thing (`title`), set off by an empty line: `notes` below it, then
    /// `branches` as a tree of name and detail, the details lined up.
    pub fn warn_tree(&self, title: &str, notes: &[String], branches: &[(String, String)]) {
        if self.job.is_some() {
            self.event("warning", format!("{title}: {}", notes.join(" · ")));
        }
        self.emit(String::new());
        self.emit(format!("  {} {}", style(Emoji("▲", "!")).yellow(), style(title).bold()));
        for note in notes {
            self.emit(format!("    {note}"));
        }
        let width = branches.iter().map(|(name, _)| name.chars().count()).max().unwrap_or(0).min(60);
        for (i, (name, detail)) in branches.iter().enumerate() {
            let glyph = if i + 1 == branches.len() { Emoji("└─", "`-") } else { Emoji("├─", "|-") };
            self.emit(format!("    {} {name:<width$}  {}", style(glyph).dim(), style(detail).dim()));
        }
    }

    pub fn error(&self, message: impl AsRef<str>) {
        self.event("error", &message);
        self.emit(format!("  {} {}", style(Emoji("✘", "x")).red().bold(), message.as_ref()));
    }

    /// Neutral status line.
    pub fn info(&self, message: impl AsRef<str>) {
        self.event("info", &message);
        self.emit(format!("  {} {}", style(Emoji("•", "-")).dim(), style(message.as_ref()).dim()));
    }

    /// Shown only with `--verbose`.
    pub fn detail(&self, message: impl AsRef<str>) {
        if self.verbose {
            self.info(message);
        }
    }

    pub fn plain(&self, message: impl AsRef<str>) {
        self.emit(message.as_ref().to_string());
    }

    pub fn bar(&self, len: u64, label: &str) -> ProgressBar {
        let bar = self.multi.add(ProgressBar::new(len));
        bar.set_style(
            ProgressStyle::with_template("  {spinner:.cyan} {prefix:<9} [{bar:30.cyan/blue}] {pos}/{len}  {wide_msg}")
                .expect("valid template")
                .progress_chars("=> "),
        );
        bar.set_prefix(label.to_string());
        if self.tty {
            bar.enable_steady_tick(Duration::from_millis(120));
        } else {
            report_progress(&bar, label.to_string());
        }
        bar
    }

    /// Runs `f` with the progress bars paused, for child processes that print to the terminal.
    pub fn suspend<R>(&self, f: impl FnOnce() -> R) -> R {
        self.multi.suspend(f)
    }
}

/// How often a hidden bar prints its position.
const PLAIN_PROGRESS_EVERY: Duration = Duration::from_secs(15);

/// Without a terminal the bar is hidden; print a plain progress line now and then instead, so
/// that output piped through `tee` or into a log still shows that a long step is moving.
fn report_progress(bar: &ProgressBar, label: String) {
    let weak = bar.downgrade();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(PLAIN_PROGRESS_EVERY);
            let Some(bar) = weak.upgrade() else { break };
            if bar.is_finished() {
                break;
            }
            let (pos, len) = (bar.position(), bar.length().unwrap_or(0));
            let _ = writeln!(std::io::stderr().lock(), "  {label}: {pos}/{len}");
        }
    });
}
