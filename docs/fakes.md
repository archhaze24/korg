# Fakes: FLACs made from lossy files

`korg fakes` looks for FLACs in the source that were made from MP3, AAC or Ogg Vorbis files. korg decodes a minute
of each FLAC (after the first 5 seconds) and lists the albums with such tracks, naming the tracks when only some of
the album is affected. It changes nothing and may run next to a `korg run`.

```text
▲ Some Artist/2019 - Album
  12 of 12 tracks decoded from MP3 (cut off at 16.0-16.4 kHz, like a 128 kbit/s MP3)

▲ Other Artist/2003 - Record
  2 of 10 tracks decoded from AAC
  1 of 10 tracks cut off at 15.8 kHz like a 128 kbit/s MP3, without a frame grid (a weaker sign: maybe a real low-passed master)
  ├─ 04 - Song.flac     AAC frame grid
  ├─ 07 - Other.flac    AAC frame grid, cut off at 16.4 kHz
  └─ 09 - Outro.flac    cut off at 15.8 kHz, no frame grid
```

## The frame grid

These encoders cut the audio into frames of fixed length (576 samples for MP3, 1024 for AAC and Vorbis) and drop
many frequencies in each frame; decoding does not bring them back. korg runs the same analysis over the FLAC at every
possible frame position: at the encoder's own position the dropped frequencies show up as near silence, and genuine
audio has no such position.

A hit says `decoded from MP3` (or AAC, Vorbis) and is close to proof: replace such tracks with a lossless copy from
another source. It finds MP3 at 320 kbit/s or LAME's best VBR setting (V0) and AAC at 256 kbit/s, which sound and
look like the original in a spectrogram.

## The treble cutoff

An MP3 encoder cuts off the treble sharply (near 16 kHz at 128 kbit/s, 19 kHz at 192 kbit/s), while a real
recording fades out gradually. A cliff between 11 and 19 kHz without a frame grid is reported as a weaker sign, with
a guess of the bitrate: a transcode that was resampled or edited after decoding, or a genuine master with a steep
low-pass.

Open such a track in a spectrogram viewer (Spek shows one as soon as a file is dropped on it) before deleting it: a
transcode shows a flat, hard top edge at the reported frequency all through the track, a real recording thins out
unevenly. Cutoffs above 19 kHz (where many real masters end) and below 11 kHz (quiet or dark tracks without treble)
are ignored.

## Not found

- Opus: it fills the frequencies it drops instead of leaving them empty.
- Transcodes resampled to another rate or speed after decoding, unless they keep a cutoff.
- Some quiet tracks encoded at high bitrates.

## Fake hi-res

Not lossy, but no better than CD: 24-bit files whose last 8 bits are always empty (16-bit audio padded), and
88.2-192 kHz files with nothing above about 30 kHz (upsampled from 44.1 or 48 kHz).

## Hiding what you checked

After checking a hit that is real, hide it from later runs. Paths are relative to the source folder (`-s` or
`KORG_SOURCE`); a folder marks the tracks it holds now.

```sh
korg fakes --mark-ok "Artist/2001 - Album"
korg fakes --mark-ok "Artist/2001 - Album/03 - Track.flac"
korg fakes --unmark "Artist/2001 - Album"         # report it again
```

A mark belongs to the audio, not the file name: it stays through retagging, renaming and moving, and ends when the
track is replaced with a new rip.

## Speed

The first run takes about half a second of CPU time per track, spread over the cores (`-j`): some 10-15 minutes for
10,000 tracks on 8 cores. The results are kept, so the next `korg fakes` decodes only files that are new, moved, or
changed in size or modification time (retagging changes it too). On a library that has not changed it takes
seconds.
