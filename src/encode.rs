//! Step 3: FLAC to Opus through `opusenc`.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::audio;
use crate::fsutil::{TEMP_PREFIX, copy_file};

/// Maximum accepted difference between source and output duration, in seconds.
pub const MAX_DURATION_DRIFT: f64 = 0.1;

/// Messages external tools print when they cannot open an input path (English and the
/// Russian Windows wording the library was first built on).
const NOT_FOUND: [&str; 6] = [
    "no such file or directory",
    "cannot find the file",
    "cannot find the path",
    "file not found",
    "path not found",
    "не удается найти указанный",
];

/// True only for a failed run whose error text says the input path was not found.
pub fn input_not_found(success: bool, stderr: &str) -> bool {
    if success {
        return false;
    }
    let message = stderr.to_lowercase();
    NOT_FOUND.iter().any(|text| message.contains(text))
}

#[derive(Debug)]
pub struct Encoded {
    /// The encode only worked after copying the input to a short temporary path.
    pub used_short_path: bool,
    /// Set when the duration drifted but `allow_duration_mismatch` kept the file.
    pub warning: Option<String>,
}

/// Default Opus bitrate in kbit/s (VBR target).
pub const DEFAULT_BITRATE: u32 = 160;

pub struct Encoder {
    pub opusenc: PathBuf,
    /// Target bitrate in kbit/s.
    pub bitrate: u32,
    /// Where short-path retries stage their copies; should be a short location.
    pub short_root: PathBuf,
    pub allow_duration_mismatch: bool,
}

struct Run {
    success: bool,
    stderr: String,
}

impl Encoder {
    fn run(&self, input: &Path, output: &Path, cancelled: &impl Fn() -> bool) -> Result<Run> {
        let mut cmd = crate::tools::command(&self.opusenc);
        cmd.args(["--quiet", "--bitrate", &self.bitrate.to_string(), "--vbr"]).arg(input).arg(output);
        let result = crate::tools::capture(&mut cmd, cancelled)?.context("Encoding cancelled")?;
        Ok(Run { success: result.status.success(), stderr: String::from_utf8_lossy(&result.stderr).into_owned() })
    }

    /// Encodes `src` to a new `dst`. An existing destination is never replaced.
    pub fn encode(&self, src: &Path, dst: &Path) -> Result<Encoded> {
        self.encode_cancellable(src, dst, || false)
    }

    pub(crate) fn encode_cancellable(&self, src: &Path, dst: &Path, cancelled: impl Fn() -> bool) -> Result<Encoded> {
        let parent = dst.parent().context("destination has no parent")?;
        fs::create_dir_all(parent)?;
        let work = tempfile::Builder::new().prefix(TEMP_PREFIX).tempdir_in(parent)?;
        let original_length = audio::duration(src)?;

        // Tags of the source stay as they are, even after earlier ReplayGain runs: the
        // encoder reads a gain-free temporary copy instead.
        let mut input = src.to_path_buf();
        if audio::flac_has_gain_tags(src)? {
            input = work.path().join("input.flac");
            copy_file(src, &input)?;
            audio::strip_flac_gain_tags(&input)?;
        }
        let mut output = work.path().join("output.opus");
        let mut run = self.run(&input, &output, &cancelled)?;
        let mut short_dir = None;
        let mut used_short_path = false;
        // Retry only after a real "not found" error and only when the input exists.
        if input_not_found(run.success, &run.stderr) && input.is_file() {
            let dir = tempfile::Builder::new().prefix(".enc-").tempdir_in(&self.short_root)?;
            let short_input = dir.path().join("in.flac");
            copy_file(&input, &short_input)?;
            output = dir.path().join("out.opus");
            run = self.run(&short_input, &output, &cancelled)?;
            used_short_path = true;
            short_dir = Some(dir);
        }
        if !run.success {
            bail!("{}: {}", src.display(), run.stderr.trim());
        }
        audio::clean_opus_tags(&output, &crate::cover::shrink_picture)?;
        let encoded_length = audio::duration(&output)?;
        let mut warning = None;
        if (encoded_length - original_length).abs() > MAX_DURATION_DRIFT {
            let message = format!(
                "Output duration mismatch: {}; FLAC={original_length:.6}s, Opus={encoded_length:.6}s, difference={:+.6}s",
                src.display(),
                encoded_length - original_length
            );
            if !self.allow_duration_mismatch {
                bail!(message);
            }
            warning = Some(message);
        }
        // Move onto the destination volume first, then replace atomically (the short
        // directory may live on another volume).
        if used_short_path {
            let staged = work.path().join("ready.opus");
            copy_file(&output, &staged)?;
            output = staged;
        }
        if cancelled() {
            bail!("Encoding cancelled");
        }
        tempfile::TempPath::try_from_path(output)?
            .persist_noclobber(dst)
            .map_err(|e| e.error)
            .with_context(|| format!("save {}", dst.display()))?;
        drop(short_dir);
        Ok(Encoded { used_short_path, warning })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_path_retry_only_for_not_found() {
        assert!(input_not_found(false, "Cannot open input file: No such file or directory"));
        assert!(input_not_found(false, "Не удается найти указанный файл."));
        assert!(input_not_found(false, "Не удается найти указанный путь."));
        assert!(!input_not_found(true, "No such file or directory"));
        for message in ["Permission denied", "Invalid FLAC stream", "Output duration mismatch"] {
            assert!(!input_not_found(false, message), "{message}");
        }
    }
}
