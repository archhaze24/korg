# korg

Kirby's music organizer. Turns a FLAC library tagged with MusicBrainz Picard into a small Opus library.

One `korg run` does four steps:

1. **covers**: resize and clean `cover.jpg`
2. **lyrics**: download synced lyrics from [LRCLIB](https://lrclib.net) as `.lrc` files
3. **encode**: FLAC to Opus (160 kbit/s VBR), MP3 is copied, covers, `.lrc` and booklets are copied along
4. **gain**: ReplayGain for both libraries

Works on Linux, macOS and Windows.

## Install

```sh
brew install archhaze24/tap/korg                                          # macOS, Linux
scoop bucket add archhaze24 https://github.com/archhaze24/scoop-bucket && scoop install korg   # Windows
npx @archhaze24/korg --help                                               # any, via npm
cargo install korg-cli                                                    # from source, Rust 1.89+
```

Prebuilt archives are on the [releases page](https://github.com/archhaze24/korg/releases).

korg calls two external tools, so install them too (Homebrew installs them with the formula):

- [`opusenc`](https://opus-codec.org/downloads/) (opus-tools)
- [`rsgain`](https://github.com/complexlogic/rsgain) 3.1 or newer, with a preset named `opus`

The gain step runs `rsgain easy -p opus`, so create `opus.ini` in rsgain's presets folder:
`~/.config/rsgain/presets/` (Linux), `~/Library/rsgain/presets/` (macOS), `%USERPROFILE%\.rsgain\presets\` (Windows).
This is enough to get R128 tags in Opus files:

```ini
[Opus]
OpusMode=r
```

rsgain ignores `[Opus]` in a folder that mixes Opus and MP3 and writes plain ReplayGain tags there. Use
`[Global]` instead of `[Opus]` if you want R128 everywhere.

`korg doctor` checks the tools, the rsgain version and the preset.

## Usage

```sh
korg run                                         # ./toencode -> ./encoded
korg run -s ~/Music/toencode -d ~/Music/encoded
korg run --skip lyrics,gain                      # leave steps out
korg run --dry-run                               # show what would happen
korg covers | lyrics | encode | gain             # one step only
korg check [--fix]                               # compare the Opus library with the source
korg fakes                                       # find FLACs made from MP3, AAC or Vorbis, and fake hi-res
korg restore-names                               # undo renames after a crash
```

Source and destination can also come from `KORG_SOURCE` and `KORG_DEST`. `-j` sets parallel jobs (encodes per
album, tracks analyzed by `fakes`; default: CPU cores minus 2), `--bitrate` the Opus bitrate in kbit/s (default 160; albums already encoded are not
redone; delete their destination folders and the next run redoes them), `-v` prints every checked file.

A second korg started on the same folders stops with an error. Don't edit the source in Picard meanwhile. Hidden files and folders
(names starting with a dot, such as macOS `._*` files or Syncthing's `.stversions`) are ignored.

## What the steps do

**covers.** `cover.jpg`, `cover.jpeg`, `front.jpg` and `folder.jpg` (any case) become `cover.jpg`; a PNG saved
under one of these names is converted to a real JPEG. A side over 2000 px
or an EXIF rotation means resize and re-encode (quality 90, progressive); a file over 1.5 MiB is re-encoded only if
that makes it 10% smaller. Everything else just loses its metadata (EXIF, comments), except the color profile.
With several candidates in one folder, `cover.*` wins and the others (such as a `folder.jpg` left by Windows Media
Player) stay as they are; without a `cover.*` the folder is reported and skipped.

**lyrics.** For each FLAC/MP3, LRCLIB is asked by title, artist, album and duration, then by title and artist only.
A match needs the same title and artist (ignoring case and punctuation; the first credited artist is enough, so
"A feat. B" matches "A") and a duration within 2 s; the closest
duration wins, the album only breaks ties. Only lyrics with timestamps are saved. An existing `.lrc` with
timestamps is kept, one without is deleted and searched again. To replace lyrics, delete the `.lrc`. A track LRCLIB
had nothing for is looked up again after 7 days (`--lyrics-retry-days N`, `0` for every run), so repeated runs
stay fast but still pick up lyrics added later.

**encode.** Albums run one after another, tracks inside an album in parallel. Tags and artwork are kept; ReplayGain
and encoder tags are dropped, embedded artwork that is too big is shrunk in the Opus file by the rules for
`cover.jpg`, embedded PNG artwork always becomes a JPEG, and the FLAC is never modified. A duration that differs
by more than 0.1 s is an error (`--allow-duration-mismatch` makes it a warning). The destination mirrors the
source folder layout. An album is skipped if its folder already exists in the destination, nothing else is
checked: delete the folder to redo it. The exception is an album that was not finished (Ctrl+C, a crash or a failed track): its folder holds a
`.korg-incomplete` file, the next run encodes only its missing tracks, and `--dry-run` lists such albums. Covers,
`.lrc` and `booklet.pdf` are copied for every album, skipped ones too; other files are not copied.

**gain.** `rsgain easy -m MAX -S <source>`, then `rsgain easy -m MAX -S -p opus <dest>`. The second runs even if the
first fails. `-S` skips folders whose tracks all have ReplayGain tags, so only new albums are scanned and the rest of
the library is not touched. `--rescan-gain` scans everything again, for example after changing the preset.

## Keeping one library

Source and destination can be your whole FLAC and Opus libraries. A run after adding an album encodes only that
album, scans ReplayGain only there, and leaves every other file untouched.

Changes to tracks of albums that are already encoded are not picked up by `korg run` (covers and lyrics are,
they are copied on every run). After retagging or replacing tracks, run `korg check --fix`, then `korg run`.

`korg check` only reports, and changes nothing. It reads the tags of every track in both libraries and lists tracks
missing in the destination, destination tracks without a source track ("extra"; a track renamed in Picard shows
up as one missing and one extra), FLACs with new audio (the duration differs by more than 0.1 s from the Opus
file; a new rip of the same length is not noticed, delete its Opus file) or new tags, MP3s changed since they
were copied, and `.lrc` files whose source `.lrc` is gone. `korg check --fix` copies new tags into the Opus files
without re-encoding (their ReplayGain stays valid), deletes the extra tracks and such `.lrc` files, and marks
albums with missing tracks or new audio as unfinished (the `.korg-incomplete` file from **encode**), so the next
`korg run` encodes just those tracks. A renamed album folder
is a new album to korg: it is encoded again, and `korg check` reports the old destination folder as having no
source album. Delete such folders by hand; korg never does.

## Fake FLACs

`korg fakes` looks for FLACs in the source that were made from MP3, AAC or Ogg Vorbis files. korg decodes a minute
of each FLAC (after the first 5 seconds) and lists the albums with such tracks, naming the tracks when only some of
the album is affected. It changes nothing and may run next to a `korg run`.

The main test is the codec's frame grid. These encoders cut the audio into frames of fixed length (576 samples for
MP3, 1024 for AAC and Vorbis) and drop many frequencies in each frame; decoding does not bring them back. korg runs
the same analysis over the FLAC at every possible frame position: at the encoder's own position the dropped
frequencies show up as near silence, and genuine audio has no such position. A hit says `decoded from MP3` (or AAC,
Vorbis) and is close to proof: replace such tracks with a lossless copy from another source. It finds MP3 at 320
kbit/s or LAME's best VBR setting (V0) and AAC at 256 kbit/s, which sound and look like the original in a
spectrogram.

The second test is the treble cutoff. An MP3 encoder cuts off the treble sharply (near 16 kHz at 128 kbit/s, 19 kHz
at 192 kbit/s), while a real recording fades out gradually. A cliff between 11 and 19 kHz without a frame grid is
reported as a weaker sign, with a guess of the bitrate: a transcode that was resampled or edited after decoding, or a
genuine master with a steep low-pass. Open such a track in a spectrogram viewer (Spek shows one as soon as a file is
dropped on it) before deleting it: a transcode shows a flat, hard top edge at the reported frequency all through the
track, a real recording thins out unevenly. Cutoffs above 19 kHz (where many real masters end) and below 11 kHz
(quiet or dark tracks without treble) are ignored.

Not found: Opus (it fills the frequencies it drops instead of leaving them empty); transcodes resampled to another
rate or speed after decoding, unless they keep a cutoff; and some quiet tracks encoded at high bitrates.

It also reports fake hi-res, which is not lossy but no better than CD: 24-bit files whose last 8 bits are always
empty (16-bit audio padded), and 88.2-192 kHz files with nothing above about 30 kHz (upsampled from 44.1 or 48 kHz).

After checking a hit that is real, hide it from later runs (paths are relative to the source folder, `-s` or
`KORG_SOURCE`; a folder marks the tracks it holds now):

```sh
korg fakes --mark-ok "Artist/2001 - Album"
korg fakes --mark-ok "Artist/2001 - Album/03 - Track.flac"
korg fakes --unmark "Artist/2001 - Album"         # report it again
```

A mark belongs to the audio, not the file name: it stays through retagging, renaming and moving, and ends when the
track is replaced with a new rip.

The first run takes about half a second of CPU time per track, spread over the cores (`-j`): some 10-15 minutes for
10,000 tracks on 8 cores. The results are kept,
so the next `korg fakes` decodes only files that are new, moved, or changed in size or modification time (retagging
changes it too). On a library that has not changed it takes seconds.

## Where korg keeps its state

What is encoded is read from the libraries themselves: an album counts as done when its destination folder exists
without a `.korg-incomplete` file, and ReplayGain is in the tags of the tracks. Everything else is in a per-user
folder: `~/Library/Application Support/korg` (macOS), `~/.local/state/korg` (Linux), `%LOCALAPPDATA%\korg`
(Windows):

- `fakes-ok.json`: tracks marked with `korg fakes --mark-ok`. The only file here worth a backup.
- `fakes-cache.json`: results of `korg fakes`; without it every FLAC is decoded again.
- `lyrics-misses.json`: tracks LRCLIB had no lyrics for; without it they are looked up again.
- `locks/`: keep two korgs off the same library; safe to delete while no korg runs.
- `renames.json`: albums renamed for long paths (see below). It is left behind only by a crash: run
  `korg restore-names` before deleting it, or the albums keep their short names.

## Long paths

If `opusenc` says a path was not found, the track is copied to a short temporary path and encoded there. Such
albums are renamed to short names in both libraries for the rsgain run and renamed back. The renames are
journaled; Ctrl+C and errors restore them. After a crash the next run refuses to start until `korg restore-names`.

## Exit codes

`0` ok, `1` some files failed (see `<dest>/korg-report.json`), `2` bad arguments or setup, `130` interrupted.
Output goes to stderr; `NO_COLOR` is respected.

## Development

Keep the default `target/` warm for incremental builds and use a separate build directory for each parallel checkout. Dev and test builds keep line tables for korg backtraces and omit dependency debuginfo. Set `CARGO_PROFILE_DEV_DEBUG=2` when you need full debug info for korg.

Use `cargo test --locked --lib` for unit tests while iterating. The full local gate uses `cargo-nextest`.

```sh
cargo fmt --check &&
  cargo clippy --locked --all-targets -- -D warnings &&
  cargo nextest run --locked --no-fail-fast &&
  cargo test --locked --doc
```

Without Nextest, use `cargo test --locked` for both test steps. Nextest runs unit and integration tests concurrently, and Cargo runs doctests separately.

`tests/e2e.rs` needs `opusenc`, `rsgain`, `flac` and `lame` in `PATH` and skips itself without them. Set `KORG_E2E_REQUIRE=1` to fail if any are missing.

## License

MIT
