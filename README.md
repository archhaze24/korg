# korg

Kirby's music organizer: a very opinionated CLI that turns a FLAC library tagged with
[MusicBrainz Picard](https://picard.musicbrainz.org) into a compact Opus library, with clean covers, synced lyrics
and ReplayGain. It also finds FLACs that were made from MP3 or AAC files.

Works on Linux, macOS and Windows.

## Opinions

korg does one workflow and has almost no settings. It fits if your library already looks like this, or you are
happy for it to:

- **The library is already tagged.** korg expects albums that went through Picard and never looks up or corrects
  tags itself: Picard matches releases and writes tags far better than korg could. Tag and file your albums
  in Picard first; korg takes the tags as they are.
- **The FLAC library is the master.** One folder per album. The Opus library mirrors its folder layout, and an album
  is encoded once.
- **Opus at 160 kbit/s VBR** for everything (`--bitrate` changes it). MP3s in the source are copied as they are.
  No other formats.
- **One cover per album**, a JPEG named `cover.jpg`, at most 2000 px on a side. PNG covers become JPEGs.
- **Synced lyrics only**, as `.lrc` files from LRCLIB. An `.lrc` file without timestamps is deleted and looked up
  again; lyrics inside the tags are left alone.
- **ReplayGain tags in both libraries**, written by rsgain.
- **korg writes to the source too**: it renames the cover file to `cover.jpg` and rewrites it in place, adds `.lrc`
  files and writes ReplayGain tags into the FLACs. Only `run --cd-quality` replaces source audio. In the Opus library only `korg check --fix` deletes
  tracks, those without a source track. Albums with paths too long for the tools are renamed for the duration of
  the gain step ([details](docs/gain.md)).
- **No config file**: flags, plus `KORG_SOURCE` and `KORG_DEST` for the two folders.

## Install

```sh
brew install archhaze24/tap/korg                                          # macOS, Linux
scoop bucket add archhaze24 https://github.com/archhaze24/scoop-bucket && scoop install korg   # Windows
npx @archhaze24/korg --help                                               # any, via npm
cargo install korg-cli                                                    # from source, Rust 1.89+
```

Prebuilt archives are on the [releases page](https://github.com/archhaze24/korg/releases).

## Requirements

korg calls two external tools. Homebrew installs them with the formula; with scoop, npm, cargo or an archive,
install them yourself:

- [`opusenc`](https://opus-codec.org/downloads/) (opus-tools)
- [`rsgain`](https://github.com/complexlogic/rsgain) 3.1 or newer, with a preset named `opus`

The gain step runs `rsgain easy -p opus`, so create `opus.ini` yourself in rsgain's presets folder:
`~/.config/rsgain/presets/` (Linux), `~/Library/rsgain/presets/` (macOS), `%USERPROFILE%\.rsgain\presets\` (Windows).
With this, Opus files get R128 tags (the loudness tags Opus players read):

```ini
[Opus]
OpusMode=s
```

Mode `s` stores the gains relative to -23 LUFS, as the Opus tag standard (RFC 7845) defines them. Mode `r` writes the
same tags relative to -18 LUFS: players that follow the standard then play Opus files 5 dB louder than the FLAC
originals. If your `opus.ini` says `OpusMode=r`, change it and run `korg gain --rescan-gain` once with your usual
`-s` and `-d`: it measures every album again and rewrites only the loudness tags.

In a folder that mixes Opus and MP3, rsgain ignores `[Opus]` and writes plain ReplayGain tags. Write `[Global]`
instead of `[Opus]` to get R128 tags there too.

`korg doctor` checks the tools, the rsgain version and the preset.

## Usage

```sh
korg run -s ~/Music/flac -d ~/Music/opus         # all four steps (default folders: ./toencode -> ./encoded)
korg run --dry-run                               # show what would happen
korg run --skip lyrics,gain                      # leave steps out
korg covers | lyrics | encode | gain             # one step only
korg check [--fix]                               # compare the Opus library with the source
korg fakes                                       # find FLACs made from MP3, AAC or Vorbis, and fake hi-res
korg restore-names                               # undo renames after a crash
korg doctor                                      # check opusenc, rsgain and the preset
```

All commands but `restore-names` and `doctor` take `-s` and `-d` (or `KORG_SOURCE` and `KORG_DEST`). Try `korg run --dry-run` first on a real
library. `-j` sets parallel jobs (default: CPU cores minus 2), `-v` prints every checked file. Piped into `tee` or a file,
korg prints plain lines, with the progress of long steps every 15 seconds. A second korg started
on the same folders stops with an error; don't edit the source in Picard meanwhile. Hidden files and folders (such
as macOS `._*` files or Syncthing's `.stversions`) are ignored.

### Convert source FLACs to 16-bit/44.1 kHz

Back up the source first. This optional step permanently replaces higher-resolution FLACs before import,
including tracks already in the Opus library. Install FFmpeg (`brew install ffmpeg` on macOS).
Preview the list with `korg run --cd-quality --dry-run -v -s ~/Music/flac -d ~/Music/opus`.
Remove `--dry-run` to convert and run the usual import. Omit `--cd-quality` to leave source audio alone.

korg skips files already at 16-bit/44.1 kHz or below either threshold. It keeps tags and embedded pictures,
checks each temporary file before replacement and leaves completed conversions in place on cancellation.
Embedded cue sheets and application blocks stop conversion of that file. Existing Opus tracks stay in place.
After a real run, korg skips reading FLAC headers for files that need no conversion while their path, size
and modification time stay the same. A preview reads this cache without updating it.

## How it works

`korg run` does four steps, in this order:

1. [**covers**](docs/covers.md): one clean, resized `cover.jpg` per album.
2. [**lyrics**](docs/lyrics.md): synced lyrics from [LRCLIB](https://lrclib.net) as `.lrc` files.
3. [**encode**](docs/encode.md): FLAC to Opus, MP3 copied, covers, `.lrc` and booklets copied along. Only new or
   unfinished albums are encoded.
4. [**gain**](docs/gain.md): ReplayGain for both libraries, only for albums without it.

Separate commands:

- [**check**](docs/check.md): finds retagged, replaced, missing and extra tracks in albums already encoded, and fixes
  them with `--fix`. Source and destination can be your whole libraries: a run after adding one album touches only
  that album.
- [**fakes**](docs/fakes.md): finds FLACs made from lossy files by the frame grid the encoder leaves behind, and
  fake hi-res. `--mark-ok` hides tracks you checked and found real.
- [**state**](docs/state.md): what korg remembers between runs, and where.

## Exit codes

`0` ok, `1` some files failed (see `<dest>/korg-report.json`), `2` bad arguments or setup, `130` interrupted.
Output goes to stderr; `NO_COLOR` is respected.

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

`tests/e2e.rs` needs `opusenc`, `rsgain`, `flac` and `lame` in `PATH` and skips itself without them. Set `KORG_E2E_REQUIRE=1` to fail if any are missing.

## License

MIT
