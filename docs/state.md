# Where korg keeps its state

An album counts as encoded when its destination folder has an Opus or MP3 file and no
`.korg-incomplete` marker. Names starting with a dot are ignored. ReplayGain lives in the audio tags.

A run that writes to the destination lists errors in `<destination>/korg-report.json`.
The next successful run that writes there removes the report. Previews and read-only checks leave it alone.

## Per-user files

Look in `~/Library/Application Support/korg` on macOS, `$XDG_STATE_HOME/korg` on Linux
(default `~/.local/state/korg`) or `%LOCALAPPDATA%\korg` on Windows.

- `fakes-ok.json` stores the tracks you marked with `korg fakes --mark-ok`. Back it up to keep those decisions.
- `fakes-cache.json` stores FLAC analyses. Removing it makes the next scan decode every FLAC again.
- `cd-skip-v1.json` lists FLACs that need no conversion with `run --cd-quality`.
- `lyrics-misses.json` records tracks for which LRCLIB had no synced lyrics.
- `locks/` prevents concurrent writes to the same library or one of its subfolders. The operating system releases
  locks when the process exits. Lock files can remain on disk.
- `renames.json` records temporary [ReplayGain renames](gain.md). If a run crashes, leave this file in place
  and run `korg restore-names` to recover the original names.
