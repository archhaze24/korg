# korg

Kirby's music organizer turns a tagged FLAC library into a smaller Opus library on Linux, macOS and Windows.
It also copies MP3s, resizes covers, fetches synced lyrics and writes ReplayGain tags. You can scan FLACs
for signs of earlier lossy encoding without importing them.

## Before you start

Tag the music in [MusicBrainz Picard](https://picard.musicbrainz.org) and put each album in its own folder.
korg uses those tags and mirrors the folder layout. Keep the two libraries in separate folders, outside each other.

Back up the source. A normal import can rewrite covers, remove untimed `.lrc` files, download lyrics and
write gain tags in both libraries. Only [`run --cd-quality`](#convert-source-flacs-to-16-bit441-khz)
replaces source audio. [`check --fix`](docs/check.md) can delete destination tracks and lyrics.

## Install

This page describes `main`. The latest release, [0.2.0](https://github.com/archhaze24/korg/releases/tag/v0.2.0),
predates `check`, `fakes`, `fetch` and `--cd-quality`. To use these commands, install the current code
with Rust 1.89 or newer. From a checkout, run `cargo install --locked --path . --force`. Without a checkout, run

```sh
cargo install --locked --git https://github.com/archhaze24/korg.git --force
```

`--force` replaces Cargo's existing korg binary. Both builds can print `0.2.0`.
Check that `korg fakes --help` works. If your shell still finds the release first, use
`~/.cargo/bin/korg` directly or `%USERPROFILE%\.cargo\bin\korg.exe` on Windows.

For a released build, choose one of these commands or download a [prebuilt archive](https://github.com/archhaze24/korg/releases).

```sh
brew install archhaze24/tap/korg                          # macOS or Linux
scoop bucket add archhaze24 https://github.com/archhaze24/scoop-bucket && scoop install korg  # Windows
npx @archhaze24/korg --help                               # run once via npm
cargo install --locked korg-cli                           # build from crates.io
```

## Requirements

For a full import, install the tools below. The Homebrew formula includes both. `check` and `fakes` run without them.

- [`opusenc`](https://opus-codec.org/downloads/) (opus-tools)
- [`rsgain`](https://github.com/complexlogic/rsgain) 3.1 or newer, with a preset named `opus`

Create `opus.ini` in the rsgain presets folder for your system.
`~/.config/rsgain/presets/` (Linux), `~/Library/rsgain/presets/` (macOS), `%USERPROFILE%\.rsgain\presets\` (Windows).
Use the following settings for Opus loudness tags.

```ini
[Opus]
OpusMode=s
```

Mode `s` stores the gains relative to -23 LUFS, as the Opus tag standard (RFC 7845) defines them. Mode `r` writes the
same tags relative to -18 LUFS: players that follow the standard then play Opus files 5 dB louder than the FLAC
originals. If your `opus.ini` says `OpusMode=r`, change it and run `korg gain --rescan-gain` once with your usual
`-s` and `-d`. This measures each album again and rewrites the loudness tags.

In a folder that mixes Opus and MP3, rsgain ignores `[Opus]` and writes plain ReplayGain tags.
If your player needs R128 tags for Opus, replace `[Opus]` with `[Global]` in this preset.

`korg doctor` checks the tools, the rsgain version and the preset. It also reports whether it found FFmpeg.

## Usage

Preview an import first. The preview never contacts LRCLIB. Replace the example paths with your library folders.

```sh
korg run --dry-run -s ~/Music/flac -d ~/Music/opus
```

Remove `--dry-run` to import. To leave out steps, add `--skip lyrics,gain` or run a single command
such as `korg encode`. Without `-s` and `-d`, korg uses `KORG_SOURCE` and `KORG_DEST` or defaults to
`./toencode` and `./encoded`. Use `-v` for file details and `-j N` to limit parallel work.

### Import steps

1. [Covers](docs/covers.md) cleans the source cover and saves it as `cover.jpg`, up to 2000 px on a side.
2. [Lyrics](docs/lyrics.md) sends track metadata to [LRCLIB](https://lrclib.net) to find timed `.lrc` files.
3. [Encode](docs/encode.md) converts FLAC to Opus at 160 kbit/s VBR and copies MP3 files.
   `--bitrate KBPS` changes the bitrate. Only new and unfinished albums get encoded. Covers, lyrics and
   booklets are copied even with `--skip encode`.
4. [Gain](docs/gain.md) measures albums with missing ReplayGain tags. Hidden audio, linked folders and
   linked tracks can block this step. Use `--skip gain` to import without it.

Avoid editing either library during a run. korg blocks another writer on the same folders or their subfolders.
If a crash leaves temporary album names, run `korg restore-names`.

### Check existing music

```sh
korg check -v -s ~/Music/flac -d ~/Music/opus
korg fakes -s ~/Music/flac
```

[Check](docs/check.md) compares already encoded albums with the source. Review the report before using
`--fix`. [Fakes](docs/fakes.md) flags possible transcodes, upsampling and unused bits. It never changes
music. See [state files](docs/state.md) for what korg remembers between runs.

### Convert source FLACs to 16-bit/44.1 kHz

Back up the source first. This optional step permanently replaces higher-resolution FLACs before import,
including tracks already in the Opus library. Install FFmpeg (`brew install ffmpeg` on macOS).
Preview the list with `korg run --cd-quality --dry-run -v -s ~/Music/flac -d ~/Music/opus`.
Remove `--dry-run` to convert and run the usual import. Omit `--cd-quality` to leave source audio alone.

korg skips files already at 16-bit/44.1 kHz or below either threshold. It keeps tags and embedded pictures,
checks the source audio checksum when present and verifies each converted file before replacement.
Cancelling leaves completed conversions in place.
Embedded cue sheets and application blocks stop conversion of that file. Existing Opus tracks stay in place.
After a real run, korg skips reading FLAC headers for files that need no conversion while their path, size
and modification time stay the same. A preview reads this cache without updating it.

## Exit codes and app integration

korg exits with `0` on success, `1` on processing errors, `2` on invalid arguments or setup failures and
`130` on cancellation. Reported differences or suspect tracks alone do not cause failure.
Human output goes to stderr. [Running korg from another app](docs/machine.md) covers `--machine-v1`,
cancellation and `fetch` for a single track or album.

## Development

Keep the default `target/` warm for incremental builds. Dev and test builds keep line tables for korg backtraces and omit dependency debuginfo. Set `CARGO_PROFILE_DEV_DEBUG=2` when you need full debug info for korg.

Use `cargo test --locked --lib` for unit tests while iterating. The full local gate uses `cargo-nextest`.

```sh
cargo fmt --check &&
  cargo clippy --locked --all-targets -- -D warnings &&
  cargo nextest run --locked --no-fail-fast &&
  cargo test --locked --doc
```

Without Nextest, use `cargo test --locked` for both test steps. Nextest runs unit and integration tests concurrently, and Cargo runs doctests separately.

The full Linux integration suite uses `opusenc`, `opusdec`, `flac`, `metaflac`, `lame`, `ffmpeg` and
`rsgain`. Set `KORG_E2E_REQUIRE=1` to fail on missing tools. Run the offline package tests on Linux or
macOS with `node --test npm/build.test.mjs`. They use Node 18+, Python 3, Bash, tar and unzip.

## License

MIT
