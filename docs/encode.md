# Encode

`korg encode` (step 3 of `korg run`) builds the Opus library: every FLAC becomes an Opus file, every MP3 is copied
as it is, and covers, `.lrc` files and `booklet.pdf` are copied along. Other files are not copied. The destination
mirrors the folder layout of the source.

## Encoding

- `opusenc` at 160 kbit/s VBR. `--bitrate KBPS` changes it; albums already encoded are not redone.
- Albums run one after another, the tracks of an album in parallel (`-j`, default: CPU cores minus 2).
- Tags and artwork are kept. ReplayGain and encoder tags are dropped (the gain step writes new ones).
- Embedded artwork that is too big is shrunk in the Opus file by the rules for `cover.jpg`
  ([covers](covers.md)), and embedded PNG artwork becomes a JPEG. The FLAC itself is never modified.
- An Opus file whose duration differs from the FLAC by more than 0.1 s is an error.
  `--allow-duration-mismatch` makes it a warning.

## Which albums

An album is skipped when its folder already exists in the destination; nothing else is checked. Delete the folder
to encode the album again.

The exception is an album that was not finished (Ctrl+C, a crash or a failed track). Its folder holds a
`.korg-incomplete` file until every track is there, and the next run encodes only the missing tracks and deletes
the temporary files a killed run left. `--dry-run` lists such albums.

Covers, `.lrc` files and booklets are copied for every album, skipped ones too.

Changes to albums that are already encoded (retagged or replaced tracks) are found by [`korg check`](check.md).

## Long paths

If `opusenc` says a path was not found, the track is copied to a short temporary path and encoded there. For the
gain step such albums are renamed to short names; see [gain](gain.md).
