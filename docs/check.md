# Keep an existing Opus library in sync

`korg run` skips finished albums. After retagging, replacing or renaming tracks, compare the two
libraries. This command gives the same preview as `check --fix --dry-run`.

```sh
korg check -s ~/Music/flac -d ~/Music/opus -v
```

Review the file list and back up the destination. To apply the repairs below, repeat the command with
`--fix`. Then run `korg encode -s ~/Music/flac -d ~/Music/opus` to fill the gaps and copy covers,
lyrics and booklets without editing the source.

Removing tracks leaves the old album gain on the remaining tracks. To update loudness tags after changing
the track list, run `korg gain --rescan-gain -s ~/Music/flac -d ~/Music/opus`. This rescans both libraries.

## What `--fix` changes

- **FLAC tags changed.** korg updates Opus comments and keeps existing gain tags and pictures.
- **Duration changed by more than 0.1 seconds.** korg removes the old Opus file and marks the album for encoding.
  A new rip of the same length can go unnoticed. To force a fresh encode, move the old Opus file outside the
  library before running `check --fix`.
- **MP3 is more than two seconds newer than its copy.** korg replaces the copy and clears its gain tags so
  the next gain scan measures the album again.
- **Tracks missing.** korg marks the album [unfinished](encode.md#which-albums). The next import fills the gaps.
- **Extra tracks or lyrics.** Within a matched album, korg deletes destination tracks and `.lrc` files
  that have no corresponding source. A renamed track can appear as one extra and one missing track.

Only a source folder containing a visible FLAC or MP3 file directly inside it counts as an album.
Emptying or renaming that folder leaves the old destination album intact. After a rename the next
import adds the new folder. Check the old copy before removing it.

If two albums resolve to the same destination folder, korg stops before repairs. Give them distinct names
in the source. korg also refuses to repair albums through symbolic links.
