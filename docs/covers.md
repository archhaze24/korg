# Covers

`korg covers` (step 1 of `korg run`) leaves one clean `cover.jpg` in every album folder of the source.

## Which file

`cover.jpg`, `cover.jpeg`, `front.jpg` and `folder.jpg` (any case) are cover candidates. The one found is renamed
to `cover.jpg`. With several candidates, korg uses the only `cover.*` and leaves the others alone.
If both `cover.jpg` and `cover.jpeg` are present, or no single `cover.*` wins, korg reports the folder
and skips it.

## What happens to it

- A PNG saved under one of these names is converted to a real JPEG.
- A side over 2000 px or an EXIF rotation: resized and re-encoded (quality 90, progressive).
- A file over 1.5 MiB: re-encoded only if that makes it at least 10% smaller.
- Anything else only loses its metadata (EXIF, comments). The color profile is kept, so covers in Display P3 or
  Adobe RGB keep their colors.

## Embedded artwork

Artwork inside the FLAC files is left alone in the source. The encode step shrinks it in the Opus files by the same
rules. Embedded PNG artwork becomes a JPEG with white behind transparent areas. A 32×32 PNG file icon
stays a PNG. See [encode](encode.md).

## In the destination

The encode step copies `cover.jpg` into the destination album folder on every run, also for albums that are
already encoded. An older copy under another spelling (such as `Cover.JPG`) is deleted there.
