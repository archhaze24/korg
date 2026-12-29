# Check a FLAC library for signs of earlier compression

```sh
korg fakes -s ~/Music/flac
korg fakes -s ~/Music/flac -v
```

The first command lists suspect albums. The second shows measurements for each track. Neither changes music.
korg names individual tracks when the results in a folder differ or a track could not be read.

```text
  ▲ Artist/Album
    2 of 9 tracks with an MP3 frame grid
    1 of 9 tracks cut off at 16.0 kHz. A mastering filter can do this too.
    ├─ 01.flac  MP3 frame grid
    ├─ 02.flac  MP3 frame grid
    └─ 07.flac  cut off at 16.0 kHz, no frame grid
```

## What the results mean

- **Frame grid.** MP3, AAC and Vorbis encoders process short, regularly spaced blocks. Some frequencies drop
  out at those boundaries. korg checks whether that pattern repeats at the same offset in different parts of
  the track. It can survive decoding to FLAC even at high bitrates. If an MP3 grid and an AAC or Vorbis grid
  both appear, korg lists the stronger match first. The order cannot tell you which codec came first.
- **Cutoff without a grid.** A sharp drop from 11 kHz up to 19 kHz can come from an encoder or a filter used
  in mastering. A spectrogram can show where the treble stops,
  but cannot establish why.
- **Possible upsampling.** Above 48 kHz, a sharp cutoff at 19 kHz or higher but below 30 kHz can indicate
  conversion from a lower sample rate. The recording itself may have little treble.
- **Unused bits.** A 24-bit file with eight zero bits at the bottom of every sample may come from
  16-bit audio. This alone says nothing about lossy compression.

Compare with another copy of the same master before replacing a track. A clean result can miss quiet passages,
high bitrates and audio that was resampled or edited after decoding. korg has no grid test for Opus.

## Hide tracks you checked

Paths are relative to the source. A folder selects all FLACs in it and its subfolders at the time of the command.

```sh
korg fakes -s ~/Music/flac --mark-ok "Artist/Album/01.flac"
korg fakes -s ~/Music/flac --unmark "Artist/Album/01.flac"
```

The mark follows the FLAC audio checksum through renames and tag changes. Copies with the same checksum
share a mark. korg warns about files without a checksum and skips them, saving the other marks.
Use `--dry-run` to see these warnings before saving.

## What korg reads

korg analyzes up to 60 seconds per track. It skips the first five seconds when the declared duration exceeds
25 seconds. Above 48 kHz or with too little audio, `-v` shows `frame grid not tested`.
`frame grid none` means the test ran and found no match. A scan does not verify the entire file.

An ordinary scan saves the results in the [state folder](state.md). Later scans reuse them while the path,
size and modification time match. A change to the analysis algorithm can also trigger a new scan.
`--dry-run` reads the cache and leaves both the cache and your marks unchanged.
