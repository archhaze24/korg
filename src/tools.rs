//! Locating and checking the external tools: `opusenc` and `rsgain`.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Result, anyhow};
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
        _ => "",
    }
}

/// Resolves a tool from an explicit path (flag or environment) or from `PATH`.
pub fn locate(name: &str, explicit: Option<&Path>) -> Result<PathBuf> {
    let lookup = explicit.map_or_else(|| name.to_string(), |p| p.display().to_string());
    which::which(&lookup).map_err(|_| match explicit {
        Some(path) => anyhow!("{name} not found at {}", path.display()),
        None => anyhow!("`{name}` is not installed or not in PATH. {}", install_hint(name)),
    })
}

fn first_line(command: &mut Command) -> String {
    match command.output() {
        Ok(out) => {
            let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            strip_ansi_codes(text.lines().next().unwrap_or("")).trim().to_string()
        }
        Err(err) => format!("failed to run: {err}"),
    }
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
    let out = Command::new(rsgain).args(["easy", "-q", "-m", "MAX", "-p", "opus"]).arg(dir.path()).output()?;
    let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    Ok(out.status.success() && !text.contains("Could not locate preset"))
}

/// Prints what is installed and what is missing. Returns true when everything needed works.
pub fn doctor(ui: &Ui, opusenc: Option<&Path>, rsgain: Option<&Path>) -> bool {
    let mut healthy = true;
    match locate("opusenc", opusenc) {
        Ok(path) => {
            ui.ok(format!("opusenc: {} ({})", path.display(), first_line(Command::new(&path).arg("--version"))))
        }
        Err(err) => {
            healthy = false;
            ui.error(format!("{err}"));
        }
    }
    match locate("rsgain", rsgain) {
        Ok(path) => {
            let version = first_line(Command::new(&path).arg("--version"));
            ui.ok(format!("rsgain: {} ({version})", path.display()));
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
                Err(err) => ui.warn(format!("could not check the rsgain preset: {err}")),
            }
        }
        Err(err) => {
            healthy = false;
            ui.error(format!("{err}"));
        }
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
}
