# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions follow
[Semantic Versioning](https://semver.org/). The release workflow publishes the section of the
tag as the GitHub release notes.

## [Unreleased]

### Added

- `korg fakes` finds FLACs made from MP3, AAC or Ogg Vorbis files by the frame grid the encoder leaves behind, also at 320 kbit/s, V0 and AAC 256 kbit/s; a sharp treble cutoff between 11 and 19 kHz without a grid is reported as a weaker sign. It also finds fake hi-res files (24-bit with only 16 bits used, or upsampled from 44.1 or 48 kHz) and names the suspect tracks. It only reports, and keeps its results so the next run decodes only new and changed files. `korg fakes --mark-ok PATH` hides tracks you checked and found real.
- `korg check` compares encoded albums with the source: missing tracks, new tags, new audio, changed MP3s, tracks and `.lrc` files without a source, and destination folders without a source album. `korg check --fix` copies tags without re-encoding, deletes tracks and `.lrc` files without a source, and marks albums so the next run encodes only their missing or changed tracks.
- `--bitrate KBPS` sets the Opus bitrate (default 160).
- Artwork embedded in a FLAC is shrunk in the Opus file by the rules for `cover.jpg` (a side over 2000 px, or over 1.5 MiB when that saves 10%). Embedded PNG artwork always becomes a JPEG (transparency turns white); formats other than JPEG and PNG stay as they are.
- A second korg started on the same source or destination stops with an error instead of racing the first one.

### Changed

- Output piped into a file or `tee` shows the progress of long steps as a plain line every 15 seconds; before, nothing showed until the step ended.
- Lyrics of tracks with several credited artists are found: the first credited artist is enough to match ("A feat. B" matches "A" or "A/B"), and LRCLIB is searched for it when the full credit finds nothing.
- The gain step scans only folders where some track has no ReplayGain tags yet (`rsgain -S`), so a run after adding one album no longer rewrites the tags of the whole library. `--rescan-gain` scans everything again. This needs rsgain 3.1 or newer, which `korg doctor` now checks.
- A track LRCLIB had no synced lyrics for is looked up again only after 7 days, so repeated runs no longer query LRCLIB for every such track. Change the wait with `--lyrics-retry-days N` (`0` looks every track up).
- A folder with several cover candidates uses `cover.*` and leaves the others alone instead of failing, so a `folder.jpg` from Windows Media Player no longer blocks the album.
- Resuming an unfinished album also deletes the temporary files a killed run left in it.
- The README now recommends `OpusMode=s` for the rsgain `opus` preset instead of `OpusMode=r`. Mode `r` stores R128 gains relative to -18 LUFS, so players that follow the Opus tag standard (-23 LUFS) play such files 5 dB too loud. korg itself is unchanged. To fix a library tagged with mode `r`: change `OpusMode` in your `opus.ini` and run `korg gain --rescan-gain` once with your usual `-s` and `-d`; it rewrites only the loudness tags.

### Fixed

- A cover copied to the destination as `Cover.JPG` (by `korg encode` before `korg covers` renamed it) is deleted when the next run copies the new `cover.jpg`, instead of staying as a second cover.
- A PNG saved as `cover.jpg` (or under another cover name) is converted to a real JPEG instead of failing on every run.
- Covers keep their color profile when cleaned or resized, so a cover in Display P3 or Adobe RGB is no longer shown with the wrong colors.
- Without network, or with LRCLIB down, the lyrics step no longer spends several seconds of retries on every track (hours on a large library). After 5 failed lookups in a row it skips the remaining tracks with one error; the next run looks them up.
- Albums with paths too long for rsgain are renamed to short names during the gain step and back afterwards, and all libraries share the record of those renames. Two runs on different libraries could therefore rename each other's albums back in the middle of a scan. Now a second run with the gain step stops at once, without changing anything, while another one is in it, and `korg restore-names` and `korg doctor` leave a running gain step alone.
- An album that was not finished (Ctrl+C, a crash or a failed track) is no longer skipped by the next run because its destination folder exists. Its folder holds a `.korg-incomplete` file until every track is there, and the next run encodes only the missing tracks. Albums left unfinished by earlier versions have no such file: `korg check --fix` finds and marks them.
- Tracks stopped by Ctrl+C are no longer reported as encode errors.
- Ctrl+C while rsgain scans the source no longer goes on to scan the destination, and is not reported as an error.
- Hidden files and folders are ignored. Before, macOS `._*.flac` files and old versions in Syncthing's `.stversions` were treated as tracks.
- `korg covers`, `korg lyrics` and `korg gain` no longer print encode counters in the summary, and a folder with several cover candidates now names them.

## [0.2.0] - 2026-11-15

### Changed

- An LRCLIB request that gets no answer within 8 seconds now fails at once, without retries (it used to wait 20 seconds and report a confusing JSON error). Change the limit with `--lyrics-timeout SECS`. The next run looks the track up again.

## [0.1.0] - 2026-11-14

### Added

- First version: `korg run` (covers, synced lyrics, FLAC to Opus, ReplayGain) and the single-step commands `covers`, `lyrics`, `encode` and `gain`, plus `doctor`, `restore-names` and `--dry-run`.
- Colored, progress-bar output that falls back to plain lines when it is not a terminal; `NO_COLOR` is honored.
