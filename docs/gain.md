# Gain

`korg gain` (step 4 of `korg run`) writes ReplayGain tags with [rsgain](https://github.com/complexlogic/rsgain), so
players can play every album at the same loudness.

## Before the scan

rsgain scans entire folders and follows links. Before starting either scan, korg checks both libraries.
A linked folder, a broken link, a hidden audio file or an audio file with symbolic or hard links can block
the gain step. The error names the path. Check it before retrying. To finish the import without changing
gain tags, use `korg run --skip gain`. Earlier import steps may already have written files.

## What runs

```sh
rsgain easy -S <source>
rsgain easy -S -p opus <destination>
```

korg runs the scans one at a time. After ten minutes without output, korg stops that scan and reports an error.
The second command runs even if the first fails. Cancelling stops the active scan and skips any remaining scan.
Wait for korg to exit. The ReplayGain error in `<destination>/korg-report.json` names the library that stalled.
Retry with `korg gain --source "/path/to/source" --dest "/path/to/destination"` using your original folders.
If a rescan timed out or you cancelled it, add `--rescan-gain`. Old tags can make a normal retry skip an album.

`-S` skips folders whose tracks all have ReplayGain tags already. `--rescan-gain`
scans everything again, for example after changing the preset.

This needs rsgain 3.1 or newer and a preset named `opus` ([Requirements](../README.md#requirements)).
`korg doctor` checks both.

## Long paths and `korg restore-names`

Albums whose paths were too long for `opusenc` (see [encode](encode.md)) are renamed to short names in both
libraries for the rsgain run and renamed back afterwards. The renames are recorded in `renames.json` in the state
folder ([state](state.md)). korg restores them on Ctrl+C, on errors and on Unix termination signals.

After a crash the record stays, and the next run refuses to start until `korg restore-names` has put the names
back. Only one gain step runs at a time across all libraries. A second korg with the gain step stops before
changing music.
