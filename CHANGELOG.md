# Changelog

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).
Versions follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- `korg check` compares already encoded albums with the source. `--fix` updates tags and MP3 copies,
  deletes extra tracks, stale lyrics and Opus files whose duration changed, and marks gaps for the next import.
  Destination folders with no source album stay intact.
- `korg fakes` flags possible MP3, AAC or Vorbis transcodes, sharp treble cutoffs, upsampling and unused bits.
  `--mark-ok` hides reviewed tracks. `--dry-run` leaves the analysis cache and marks alone.
- `korg run --cd-quality` permanently converts eligible source FLACs to 16-bit/44.1 kHz with FFmpeg.
  This includes previously imported albums. Back up the source and preview with `--dry-run -v` first.
- `--machine-v1 DIR` publishes JSON progress and accepts cancellation. `fetch` retrieves missing synced lyrics
  for a track or album. `--file` selects an exact track when tags match multiple files.
- `--bitrate KBPS` sets the Opus bitrate. The default is 160.

### Changed

- korg resumes unfinished albums and encodes folders that contain only covers or lyrics.
  An older incomplete album without a marker may need `korg check --fix` first.
- ReplayGain skips folders whose tracks all have gain tags. `--rescan-gain` measures everything again.
  Install rsgain 3.1 or newer. The gain step stops a scan after ten minutes without output.
- Use `OpusMode=s` in the `opus` preset for R128 tags relative to -23 LUFS. If you used mode `r`,
  change the preset and run `korg gain --rescan-gain` once with your usual `-s` and `-d`.
- Lyrics lookup accepts the first credited artist, retries misses after seven days and stops after five
  consecutive service failures. `--lyrics-retry-days 0` retries misses on every run.
- korg shows progress every 15 seconds when output goes to a file or pipe.

### Fixed

- A second writer cannot work on the same library or one of its subfolders. Cancelling an import stops
  the current external tool and restores temporarily shortened album names.
- Imports and repairs reject linked output paths. The gain step checks both libraries for links and hidden
  audio before scanning. `check --fix` keeps lyrics that still have a source after a track changes format.
- `--cd-quality` checks the source audio checksum when present and verifies the replacement before saving.
- Covers retain their color profile and permissions. korg converts PNG covers saved as JPEGs, uses a single
  `cover.*` candidate when several covers exist and removes obsolete case variants in the destination.
  Large embedded pictures shrink in the Opus copy. PNG file icons stay intact.
- Windows GUI launches of the audio tools no longer open a console for each track.

## [0.2.0] - 2026-11-15

### Changed

- An LRCLIB request that gets no answer within 8 seconds now fails at once, without retries (it used to wait 20 seconds and report a confusing JSON error). Change the limit with `--lyrics-timeout SECS`. The next run looks the track up again.

## [0.1.0] - 2026-11-14

### Added

- First version: `korg run` (covers, synced lyrics, FLAC to Opus, ReplayGain) and the single-step commands `covers`, `lyrics`, `encode` and `gain`, plus `doctor`, `restore-names` and `--dry-run`.
- Colored, progress-bar output that falls back to plain lines when it is not a terminal; `NO_COLOR` is honored.
