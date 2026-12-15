# Gain

`korg gain` (step 4 of `korg run`) writes ReplayGain tags with [rsgain](https://github.com/complexlogic/rsgain), so
players can play every album at the same loudness.

## What runs

```sh
rsgain easy -S <source>
rsgain easy -S -p opus <destination>
```

korg avoids parallel scans because rsgain 3.8 can hang. After ten minutes without output, korg stops that scan
and reports an error. The second command runs even if the first fails. Cancelling stops both scans.
Wait for korg to exit. The ReplayGain error in `<destination>/korg-report.json` names the library that stalled.
Retry with `korg gain --source "/path/to/source" --dest "/path/to/destination"` using your original folders.
If a rescan timed out or you cancelled it, add `--rescan-gain`. Old tags can make a normal retry skip an album.

`-S` skips folders whose tracks all have ReplayGain tags already. `--rescan-gain`
scans everything again, for example after changing the preset.

This needs rsgain 3.1 or newer and a preset named `opus` ([Requirements](../README.md#requirements));
`korg doctor` checks both.

## Long paths and `korg restore-names`

Albums whose paths were too long for `opusenc` (see [encode](encode.md)) are renamed to short names in both
libraries for the rsgain run and renamed back afterwards. The renames are recorded in `renames.json` in the state
folder ([state](state.md)); Ctrl+C and errors restore them.

After a crash the record stays, and the next run refuses to start until `korg restore-names` has put the names
back. Only one gain step runs at a time, across all libraries: a second korg with the gain step stops at once
without changing anything.
