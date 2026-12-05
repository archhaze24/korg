# Covers

`korg covers` (step 1 of `korg run`) leaves one clean `cover.jpg` in every album folder of the source.

## Which file

`cover.jpg`, `cover.jpeg`, `front.jpg` and `folder.jpg` (any case) are cover candidates. The one found is renamed
to `cover.jpg`. With several candidates in one folder, `cover.*` wins and the others (such as a `folder.jpg` left by
Windows Media Player) stay as they are. Without a `cover.*` among several candidates, the folder is reported and
skipped.

## What happens to it

- A PNG saved under one of these names is converted to a real JPEG.
- A side over 2000 px or an EXIF rotation: resized and re-encoded (quality 90, progressive).
- A file over 1.5 MiB: re-encoded only if that makes it at least 10% smaller.
- Anything else only loses its metadata (EXIF, comments). The color profile is kept, so covers in Display P3 or
  Adobe RGB keep their colors.

## Embedded artwork

Artwork inside the FLAC files is left alone in the source. The encode step shrinks it in the Opus files by the same
rules, and embedded PNG artwork becomes a JPEG there (transparency turns white). See [encode](encode.md).

## In the destination

The encode step copies `cover.jpg` into the destination album folder on every run, also for albums that are
already encoded. An older copy under another spelling (such as `Cover.JPG`) is deleted there.
