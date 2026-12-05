# Where korg keeps its state

What is encoded is read from the libraries themselves: an album counts as done when its destination folder exists
without a `.korg-incomplete` file, and ReplayGain is in the tags of the tracks. After a run with errors,
`<destination>/korg-report.json` lists them; a run without errors deletes it.

Everything else is in a per-user folder: `~/Library/Application Support/korg` (macOS), `~/.local/state/korg`
(Linux), `%LOCALAPPDATA%\korg` (Windows).

- `fakes-ok.json`: tracks marked with `korg fakes --mark-ok`. The only file here worth a backup.
- `fakes-cache.json`: results of `korg fakes`; without it every FLAC is decoded again.
- `lyrics-misses.json`: tracks LRCLIB had no lyrics for; without it they are looked up again.
- `locks/`: keep two korgs off the same library; safe to delete while no korg runs.
- `renames.json`: albums renamed for long paths ([gain](gain.md)). It is left behind only by a crash: run
  `korg restore-names` before deleting it, or the albums keep their short names.
