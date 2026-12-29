# Encode

`korg encode` (step 3 of `korg run`) builds the Opus library: every FLAC becomes an Opus file, every MP3 is copied
as it is, and covers, `.lrc` files and `booklet.pdf` are copied along. Other files are not copied. The destination
mirrors the folder layout of the source.

## Encoding

- `opusenc` at 160 kbit/s VBR. `--bitrate KBPS` changes it; albums already encoded are not redone.
- Albums run one after another, the tracks of an album in parallel (`-j`, default: CPU cores minus 2).
- Tags and artwork are kept. ReplayGain and encoder tags are dropped (the gain step writes new ones).
- Embedded artwork that is too big is shrunk in the Opus file by the rules for `cover.jpg`
  ([covers](covers.md)). Embedded PNG artwork becomes a JPEG, except for the 32×32 PNG file icon.
  The encode step leaves source audio and tags alone.
- An Opus file whose duration differs from the FLAC by more than 0.1 s is an error.
  `--allow-duration-mismatch` makes it a warning.

## Which albums

An album is skipped when its destination folder contains a visible Opus or MP3 file and no
`.korg-incomplete` marker. Empty folders and folders with only artwork or lyrics still need encoding.
To encode an entire album again, move its old destination folder outside the library.

An interrupted or failed encode leaves the marker in place. The next run cleans up temporary encoder files
and fills the gaps. Use `--dry-run` to see which albums would resume.

Even for skipped albums, source covers, `.lrc` files and booklets replace different copies in the
destination. Keep any edits you want to preserve in the source.

[`korg check`](check.md) compares tags and durations. It can miss a replacement rip of the same length.

## Long paths

If `opusenc` says a path was not found, the track is copied to a short temporary path and encoded there. For the
gain step such albums are renamed to short names; see [gain](gain.md).
