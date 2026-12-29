//! Locating, running and checking external tools.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, ensure};
use console::strip_ansi_codes;

use crate::gain;
use crate::ui::Ui;

fn install_hint(name: &str) -> &'static str {
    match name {
        "opusenc" => {
            "Install opus-tools (https://opus-codec.org/downloads/): `brew install opus-tools`, `apt install opus-tools`, or the Windows zip."
        }
        "rsgain" => {
            "Install rsgain (https://github.com/complexlogic/rsgain): `brew install rsgain`, your distro package, or the Windows release."
        }
        "ffmpeg" => "Install FFmpeg for --cd-quality or omit that flag to keep the original audio.",
        _ => "",
    }
}

/// Resolves a tool from an explicit path (flag or environment) or from `PATH`.
pub fn locate(name: &str, explicit: Option<&Path>) -> Result<PathBuf> {
    which::which(explicit.unwrap_or_else(|| Path::new(name))).map_err(|_| match explicit {
        Some(path) => anyhow!("{name} not found at {}", path.display()),
        None => anyhow!("`{name}` is not installed or not in PATH. {}", install_hint(name)),
    })
}

pub(crate) fn command(path: &Path) -> Command {
    let mut command = Command::new(path);
    command.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::io::IsTerminal;
        use std::os::windows::process::CommandExt;

        // Avoid opening a console for each tool in a GUI. Keep Ctrl+C in an existing terminal.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        if !io::stdin().is_terminal() && !io::stdout().is_terminal() && !io::stderr().is_terminal() {
            command.creation_flags(CREATE_NO_WINDOW);
        }
    }
    command
}

/// Drain both descriptors even when the caller only wants a short diagnostic.
fn drain(mut pipe: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    pipe.by_ref().take(64 * 1024).read_to_end(&mut bytes)?;
    io::copy(&mut pipe, &mut io::sink())?;
    Ok(bytes)
}

/// Run a tool that only writes to temporary files. Reap it before those files go
/// away. ReplayGain writes to originals, so it has its own graceful stop in gain.rs.
pub(crate) fn capture(cmd: &mut Command, cancelled: impl Fn() -> bool) -> Result<Option<Output>> {
    if cancelled() {
        return Ok(None);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("start {}", Path::new(cmd.get_program()).display()))?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    std::thread::scope(|scope| {
        let out = scope.spawn(|| drain(stdout));
        let err = scope.spawn(|| drain(stderr));
        loop {
            if out.is_finished()
                && err.is_finished()
                && let Some(status) = child.try_wait()?
            {
                return Ok(Some(Output { status, stdout: out.join().unwrap()?, stderr: err.join().unwrap()? }));
            }
            if cancelled() {
                #[cfg(unix)]
                {
                    use nix::sys::signal::{Signal, killpg};
                    let _ = killpg(nix::unistd::Pid::from_raw(child.id() as i32), Signal::SIGKILL);
                }
                let _ = child.kill();
                child.wait()?;
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    })
}

fn probe(cmd: &mut Command) -> Result<Output> {
    let start = Instant::now();
    capture(cmd, || start.elapsed() >= Duration::from_secs(10))?.context("tool did not respond within 10 seconds")
}

fn version(path: &Path) -> Result<String> {
    let out = probe(command(path).arg("--version"))?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let line = strip_ansi_codes(text.lines().next().unwrap_or("")).trim().to_string();
    ensure!(out.status.success(), "{} --version exited with {}: {line}", path.display(), out.status);
    ensure!(!line.is_empty(), "{} --version returned no version", path.display());
    Ok(line)
}

fn check_tool(name: &str, explicit: Option<&Path>, ui: &Ui) -> Result<(PathBuf, String)> {
    let path = locate(name, explicit)?;
    let version = version(&path).with_context(|| format!("check {name}"))?;
    ui.ok(format!("{name}: {} ({version})", path.display()));
    Ok((path, version))
}

/// The first rsgain with `-S` (skip folders that already have gain tags) in Easy Mode.
const MIN_RSGAIN: (u32, u32) = (3, 1);

/// `(major, minor)` from the first line of `rsgain --version`, such as "rsgain 3.8 - using:".
fn rsgain_version(line: &str) -> Option<(u32, u32)> {
    let rest = line.split_whitespace().skip_while(|word| !word.eq_ignore_ascii_case("rsgain")).nth(1)?;
    let mut parts = rest.trim_start_matches('v').split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().and_then(|m| m.chars().take_while(char::is_ascii_digit).collect::<String>().parse().ok());
    Some((major, minor.unwrap_or(0)))
}

/// True when `rsgain` accepts `-p opus`. An empty scan folder is enough to find out.
fn opus_preset_installed(rsgain: &Path) -> Result<bool> {
    let dir = tempfile::tempdir()?;
    let out = probe(command(rsgain).args(["easy", "-q", "-p", "opus"]).arg(dir.path()))?;
    let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    Ok(out.status.success() && !text.contains("Could not locate preset"))
}

/// Prints what is installed and what is missing. Returns true when everything needed works.
pub fn doctor(ui: &Ui, opusenc: Option<&Path>, rsgain: Option<&Path>) -> bool {
    let mut healthy = true;
    if let Err(err) = check_tool("opusenc", opusenc, ui) {
        healthy = false;
        ui.error(format!("{err:#}"));
    }
    match check_tool("rsgain", rsgain, ui) {
        Ok((path, version)) => {
            if rsgain_version(&version).is_some_and(|v| v < MIN_RSGAIN) {
                healthy = false;
                ui.error(format!(
                    "rsgain {}.{} or newer is needed (the gain step uses `-S`): update rsgain",
                    MIN_RSGAIN.0, MIN_RSGAIN.1
                ));
            }
            match opus_preset_installed(&path) {
                Ok(true) => ui.ok("rsgain preset `opus` is installed"),
                Ok(false) => {
                    healthy = false;
                    ui.error(
                        "rsgain preset `opus` not found: create `opus.ini` in rsgain's presets folder (see README)",
                    );
                }
                Err(err) => {
                    healthy = false;
                    ui.error(format!("could not check the rsgain preset: {err:#}"));
                }
            }
        }
        Err(err) => {
            healthy = false;
            ui.error(format!("{err:#}"));
        }
    }
    match locate("ffmpeg", None) {
        Ok(path) => ui.info(format!("ffmpeg for --cd-quality: {}", path.display())),
        Err(_) => ui.info("FFmpeg is missing. Only --cd-quality needs it."),
    }
    let journal = gain::journal_path();
    if !journal.exists() {
        ui.ok("no pending renames");
    } else if matches!(gain::lock_journal(&journal), Ok(None)) {
        ui.info("a korg run is in its ReplayGain step; it restores its renamed albums when it ends");
    } else {
        healthy = false;
        ui.warn(format!("pending rename journal {}: run `korg restore-names`", journal.display()));
    }
    healthy
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rsgain_versions_are_read_from_the_banner() {
        assert_eq!(rsgain_version("rsgain 3.8 - using:"), Some((3, 8)));
        assert_eq!(rsgain_version("rsgain v3.0.1"), Some((3, 0)));
        assert_eq!(rsgain_version("rsgain 4"), Some((4, 0)));
        assert_eq!(rsgain_version("failed to run: not found"), None);
        assert!(rsgain_version("rsgain 3.0").unwrap() < MIN_RSGAIN);
        assert!(rsgain_version("rsgain 3.10").unwrap() > MIN_RSGAIN);
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_version_command_does_not_pass_doctor() {
        assert!(version(Path::new("/usr/bin/false")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn capture_drains_large_outputs_and_cancels_the_whole_wrapper() {
        let mut cmd = command(Path::new("sh"));
        cmd.args(["-c", "head -c 100000 /dev/zero; head -c 100000 /dev/zero >&2"]);
        let report = capture(&mut cmd, || false).unwrap().unwrap();
        assert!(report.status.success());
        assert_eq!((report.stdout.len(), report.stderr.len()), (65536, 65536));
        let start = Instant::now();
        let mut wrapper = command(Path::new("sh"));
        wrapper.args(["-c", "sleep 30 & wait"]);
        assert!(capture(&mut wrapper, || start.elapsed() >= Duration::from_millis(150)).unwrap().is_none());
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
